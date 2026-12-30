#!/usr/bin/env python3
"""Run the same statements on PostgreSQL and bloodpg: results must be equal, times are printed side by side.

  compare.py [--rows N] [--only TEXT] [--fresh] PORT [PORT]   ports of running servers; the first one is the reference

Results and times of the reference are kept in bench/data/compare-N.json; --fresh asks it again.

Everything happens in the schema `public` of the database `bench`; tables cmp_* are created if they are missing.
Needs psql (PG_BIN, default bench/ref-pg/.../bin).
"""
import argparse, json, os, re, subprocess, sys
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.environ.get('PG_BIN', ROOT + '/bench/ref-pg/postgresql-17.2.0-x86_64-unknown-linux-gnu/bin') + '/'
ENV = dict(os.environ, PGCONNECT_TIMEOUT='5', LD_LIBRARY_PATH=ROOT + '/bench/ref-pg/extra-lib/usr/lib/x86_64-linux-gnu')

SETUP = """
create table cmp_c(id int primary key, name text not null, region int, credit numeric(12,2), since date);
create table cmp_o(id int primary key, cust int not null, amt numeric(10,2), qty int, status text, created timestamp, note text);
create table cmp_l(o int not null, line int not null, sku text, price numeric(10,2), primary key(o, line));
insert into cmp_c select g, 'customer '||g, g%17, (g*37%100000)/100.0, date '2020-01-01'+(g%1500) from generate_series(1,ROWS/20) g;
insert into cmp_o select g, (g::bigint*7919%(ROWS/20))::int+1, (g::bigint*31337%1000000)/100.0, g%23, (array['new','paid','sent','done','void'])[g%5+1],
  timestamp '2024-01-01'+(g||' minutes')::interval, case when g%10=0 then null else 'note '||(g%1000) end from generate_series(1,ROWS) g;
insert into cmp_l select g/3+1, g%3, 'sku-'||(g::bigint*7919%5000), (g%9973)/100.0 from generate_series(0,ROWS-1) g;
create index cmp_o_cust on cmp_o(cust);
create index cmp_o_created on cmp_o(created);
create index cmp_o_st on cmp_o(status, amt);
create index cmp_c_name on cmp_c(name);
"""
# bloodpg has no arrays in generate_series subscripts and no interval type: its tables are copied from the reference.
TABLES = {'cmp_c': 'id', 'cmp_o': 'id', 'cmp_l': 'o, line'}

# name, statement; $K = a key in the middle, $C = a customer, $N = number of rows
QUERIES = [
    ('pk', "select * from cmp_o where id=$K"),
    ('pk_missing', "select * from cmp_o where id=-5"),
    ('pk_in', "select id,amt from cmp_o where id in ($K,3,77,1001,$K+1) order by id"),
    ('pk2', "select * from cmp_l where o=$C and line=1"),
    ('pk2_prefix', "select * from cmp_l where o=$C order by line"),
    ('sec', "select id,amt from cmp_o where cust=$C order by id"),
    ('sec_text', "select * from cmp_c where name='customer $C'"),
    ('sec_two', "select count(*),sum(amt) from cmp_o where status='paid' and amt between 100 and 110"),
    ('range_ts', "select count(*),sum(qty) from cmp_o where created>='2024-02-01' and created<'2024-02-03'"),
    ('page_first', "select id,created from cmp_o order by created desc limit 20"),
    ('page_key', "select id,created from cmp_o where created<'2024-03-01' order by created desc limit 20"),
    ('page_deep', "select id from cmp_o order by id limit 20 offset 50000"),
    ('page_filter', "select id,amt from cmp_o where status='paid' order by id desc limit 10"),
    ('top_unindexed', "select id,qty,amt from cmp_o order by qty desc, amt, id limit 10"),
    ('page_deep_ts', "select id,created from cmp_o where qty<>4 order by created desc limit 5 offset 20000"),
    ('page_deep_end', "select id from cmp_o order by id desc limit 9 offset $N-3"),
    ('page_date', "select since,id from cmp_c order by since,id limit 5 offset 1200"),
    ('page_status', "select id,amt from cmp_o where status='sent' order by amt desc,id limit 10"),
    ('page_cust', "select id from cmp_o where cust=$C order by created desc limit 3"),
    ('page_pair', "select * from cmp_l where o>$C order by o,line limit 7"),
    ('page_pair_desc', "select * from cmp_l where o<=$C order by o desc,line desc limit 7"),
    ('page_mixed', "select o,line from cmp_l order by o desc,line limit 7"),
    ('page_nulls', "select note,id from cmp_o order by note desc,id limit 4"),
    ('page_nulls_first', "select note,id from cmp_o order by note nulls first,id desc limit 4"),
    ('list_range', "select id,amt from cmp_o where status in ('paid','void') and amt<3 order by id"),
    ('max_where', "select max(id),min(amt) from cmp_o where cust=$C"),
    ('max_more', "select max(qty),min(cust),max(created),coalesce(max(id),0)+1 from cmp_o"),
    ('max_idx', "select max(created),min(created) from cmp_o"),
    ('max_pk', "select max(id) from cmp_o"),
    ('count', "select count(*) from cmp_o"),
    ('sum', "select sum(qty),avg(amt),min(amt),max(amt) from cmp_o"),
    ('sum_expr', "select sum(qty*amt),sum(case when status='paid' then 1 else 0 end) from cmp_o"),
    ('filter', "select count(*) from cmp_o where qty=7 and amt>500"),
    ('filter_or', "select count(*) from cmp_o where qty=7 or status='void' or amt<1"),
    ('null', "select count(*) from cmp_o where note is null"),
    ('like_prefix', "select count(*) from cmp_o where note like 'note 99%'"),
    ('like_mid', "select count(*) from cmp_o where note like '%77%'"),
    ('lower', "select count(*) from cmp_o where upper(status)='PAID'"),
    ('group_small', "select status,count(*),sum(amt) from cmp_o group by status order by status"),
    ('group_int', "select qty,count(*),avg(amt) from cmp_o group by qty order by qty"),
    ('group_many', "select cust,count(*),sum(amt) from cmp_o group by cust order by 3 desc,1 limit 10"),
    ('group_two', "select status,qty,count(*) from cmp_o group by status,qty order by 1,2"),
    ('group_day', "select date_trunc('day',created) d,sum(amt) from cmp_o group by 1 order by 1 limit 20"),
    ('group_shape', "select count(*),qty from cmp_o group by qty order by qty desc"),
    ('group_desc', "select qty,count(*) from cmp_o group by qty order by 1 desc"),
    ('group_int2', "select sum(id),cust from cmp_o group by cust order by 1,2 limit 5"),
    ('group_text', "select sku,count(*),sum(price) from cmp_l group by sku order by 3 desc,1 limit 10"),
    ('group_num', "select amt,count(*),max(id) from cmp_o group by amt order by 2 desc,1 limit 10"),
    ('group_expr', "select sum(n),count(*) from (select id%20000 g,note,count(*) n from cmp_o where qty<20 group by 1,2) q"),
    ('group_join', "select o.id%9000 g,sum(l.price) from cmp_o o join cmp_l l on l.o=o.id group by 1 order by 2 desc,1 limit 5"),
    ('distinct', "select count(distinct cust) from cmp_o"),
    ('distinct_rows', "select distinct status,qty from cmp_o order by 1,2"),
    ('join_one', "select o.id,c.name from cmp_o o join cmp_c c on c.id=o.cust where o.id=$K"),
    ('join_few', "select c.name,o.id,o.amt from cmp_c c join cmp_o o on o.cust=c.id where c.id=$C order by o.id"),
    ('join_three', "select c.name,o.id,l.sku,l.price from cmp_c c join cmp_o o on o.cust=c.id join cmp_l l on l.o=o.id where c.id=$C order by 2,3"),
    ('join_page', "select o.id,c.name from cmp_o o join cmp_c c on c.id=o.cust order by o.id desc limit 20"),
    ('join_page_rare', "select o.id,c.name from cmp_o o join cmp_c c on c.id=o.cust where c.region=3 and o.qty=5 order by o.id desc limit 20"),
    ('join_page_one', "select o.id,c.name from cmp_o o join cmp_c c on c.id=o.cust where c.id=$C order by o.id desc limit 20"),
    ('join_page_left', "select o.id,c.name from cmp_o o left join cmp_c c on c.id=o.cust and c.region=4 order by o.created limit 20"),
    ('join_all', "select c.region,count(*),sum(o.amt) from cmp_o o join cmp_c c on c.id=o.cust group by c.region order by 1"),
    ('join_left', "select count(*) from cmp_c c left join cmp_o o on o.cust=c.id and o.qty=3 where o.id is null"),
    ('join_big', "select count(*),sum(l.price) from cmp_o o join cmp_l l on l.o=o.id where o.status='paid'"),
    ('exists', "select count(*) from cmp_c c where exists (select 1 from cmp_o o where o.cust=c.id and o.amt>9990)"),
    ('not_exists', "select count(*) from cmp_c c where not exists (select 1 from cmp_o o where o.cust=c.id and o.qty=3)"),
    ('in_sub', "select count(*) from cmp_o where cust in (select id from cmp_c where region=3)"),
    ('not_in', "select count(*) from cmp_o where cust not in (select id from cmp_c where region<>3)"),
    ('scalar_sub', "select id,(select count(*) from cmp_o o where o.cust=c.id) n from cmp_c c where id between $C and $C+50 order by id"),
    ('scalar_all', "select sum(n) from (select (select count(*) from cmp_o o where o.cust=c.id) n from cmp_c c where region=5) q"),
    ('above_avg', "select count(*) from cmp_o where amt>(select avg(amt) from cmp_o)"),
    ('cte', "with t as (select cust,sum(amt) s from cmp_o group by cust) select count(*),max(s) from t where s>1000"),
    ('having', "select cust,count(*) from cmp_o group by cust having sum(qty)>250 order by 1 limit 20"),
    ('union', "select count(*) from (select cust from cmp_o where qty=1 union select id from cmp_c where region=2) q"),
    ('sort_all', "select sum(id) from (select id from cmp_o order by amt,id limit $N/2) q"),
    ('rows_50k', "select id,cust,amt,status,created from cmp_o where id<=50000 order by id"),
    ('string_agg', "select region,length(string_agg(name,',' order by id)) from cmp_c group by region order by 1"),
]
# Statements that change rows run once inside a transaction that is rolled back.
WRITES = [
    ('upd_one', "update cmp_o set amt=amt+1 where id=$K"),
    ('upd_10k', "update cmp_o set qty=qty+1 where id between 1000 and 10999"),
    ('upd_idx_10k', "update cmp_o set amt=amt+1 where id between 1000 and 10999"),
    ('upd_scan', "update cmp_o set note='x' where qty=7 and amt>9000"),
    ('upd_from', "update cmp_o o set note=c.name from cmp_c c where c.id=o.cust and c.region=3"),
    ('del_10k', "delete from cmp_o where id between 1000 and 10999"),
    ('del_sub', "delete from cmp_o where cust in (select id from cmp_c where region=3)"),
    ('ins_50k', "insert into cmp_l select o+$N*2,line,sku,price from cmp_l where o<=16667"),
    ('upsert', "insert into cmp_c select id,name,region,credit+1,since from cmp_c where id<=5000 on conflict (id) do update set credit=excluded.credit"),
]

def psql(port, sql, db='bench', check=True):
    r = subprocess.run([BIN + 'psql', '-X', '-q', '-h', '127.0.0.1', '-p', str(port), '-U', 'postgres', '-d', db, '-At'], env=ENV, input=sql, capture_output=True, text=True, timeout=60)
    if check and (r.returncode or 'ERROR' in r.stderr): sys.exit(f'port {port}: {r.stderr[:400]}')
    return r

def copy_table(src, dst, table, order):
    ddl = psql(src, f"select string_agg(quote_ident(attname)||' '||format_type(atttypid,atttypmod)||case when attnotnull then ' not null' else '' end,', ' order by attnum) from pg_attribute where attrelid='{table}'::regclass and attnum>0").stdout.strip()
    key = {'cmp_c': 'id', 'cmp_o': 'id', 'cmp_l': 'o, line'}[table]
    psql(dst, f'create table {table}({ddl}, primary key({key}));')
    a = subprocess.Popen([BIN + 'psql', '-X', '-q', '-h', '127.0.0.1', '-p', str(src), '-U', 'postgres', '-d', 'bench', '-c', f'copy (select * from {table} order by {order}) to stdout'], env=ENV, stdout=subprocess.PIPE)
    b = subprocess.run([BIN + 'psql', '-X', '-q', '-h', '127.0.0.1', '-p', str(dst), '-U', 'postgres', '-d', 'bench', '-c', f'copy {table} from stdin'], env=ENV, stdin=a.stdout, capture_output=True, text=True)
    if a.wait() or b.returncode: sys.exit(b.stderr)

def setup(ports, rows):
    ref = ports[0]
    if psql(ref, 'select count(*) from cmp_o', check=False).stdout.strip() != str(rows):
        psql(ref, 'drop table if exists cmp_c; drop table if exists cmp_o; drop table if exists cmp_l;')
        psql(ref, SETUP.replace('ROWS', str(rows)) + 'analyze cmp_c; analyze cmp_o; analyze cmp_l;')
    for port in ports[1:]:
        if psql(port, 'select count(*) from cmp_o', check=False).stdout.strip() == str(rows): continue
        psql(port, 'drop table if exists cmp_c; drop table if exists cmp_o; drop table if exists cmp_l;')
        for t, order in TABLES.items(): copy_table(ref, port, t, order)
        psql(port, '\n'.join(l for l in SETUP.splitlines() if l.startswith('create index')))

def run(port, sql, times, write):
    """Rows of the statement and the median time in ms."""
    body = sql + ';\n'
    if write:
        probe = 'select count(*),sum(id),sum(amt),sum(qty),count(note) from cmp_o; select count(*),sum(credit) from cmp_c; select count(*),sum(price) from cmp_l;\n'
        script = 'begin;\n\\timing on\n' + body + '\\timing off\n' + probe + 'rollback;\n' + ('begin;\n\\timing on\n' + body + '\\timing off\nrollback;\n') * 2
    else:
        first = psql(port, body + '\\timing on\n\\o /dev/null\n' + body, check=False)
        ms = re.findall(r'^Time: ([\d.]+) ms', first.stdout, re.M)
        # Slow statements vary less: repeat them less often.
        script = body + '\\timing on\n\\o /dev/null\n' + body * (times if not ms or float(ms[0]) < 50 else 3)
    r = psql(port, script, check=False)
    ms = sorted(float(m) for m in re.findall(r'^Time: ([\d.]+) ms', r.stdout, re.M))
    rows = re.sub(r'^Time: .*\n?', '', r.stdout, flags=re.M)
    if 'ERROR' in r.stderr: rows = 'ERROR ' + r.stderr.split('ERROR:')[1].split('\n')[0]
    return rows, ms[len(ms) // 2] if ms else 0.0

def main():
    p = argparse.ArgumentParser()
    p.add_argument('--rows', type=int, default=300000)
    p.add_argument('--only', default='')
    p.add_argument('--fresh', action='store_true')
    p.add_argument('ports', type=int, nargs='+')
    a = p.parse_args()
    setup(a.ports, a.rows)
    path = f'{ROOT}/bench/data/compare-{a.rows}.json'
    known = json.load(open(path)) if os.path.exists(path) and not a.fresh else {}
    wrong, sums = 0, [0.0] * len(a.ports)
    print(f'{"":15}' + ''.join(f'{port:>10}' for port in a.ports) + '   (ms)')
    for name, sql, write in [(n, q, False) for n, q in QUERIES] + [(n, q, True) for n, q in WRITES]:
        if a.only not in name: continue
        sql = sql.replace('$K', str(a.rows // 2)).replace('$C', str(a.rows // 60)).replace('$N', str(a.rows))
        if sql not in known: known[sql] = run(a.ports[0], sql, 7, write)
        got = [known[sql]] + [run(port, sql, 7, write) for port in a.ports[1:]]
        same = all(g[0] == got[0][0] for g in got)
        wrong += not same
        for i, g in enumerate(got): sums[i] += g[1]
        slow = '   slower' if len(got) > 1 and got[-1][1] > got[0][1] * 1.2 + 0.05 else ''
        print(f'{name:15}' + ''.join(f'{g[1]:10.3f}' for g in got) + slow + ('' if same else '   DIFFERENT'), flush=True)
        if not same:
            for port, g in zip(a.ports, got): print(f'    {port}: {g[0][:200]!r}')
    with open(path, 'w') as f: json.dump(known, f)
    print(f'{"sum":15}' + ''.join(f'{s:10.1f}' for s in sums) + f'\n{wrong} different')
    return wrong == 0

if __name__ == '__main__': sys.exit(0 if main() else 1)
