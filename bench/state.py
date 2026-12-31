#!/usr/bin/env python3
"""The same changes on PostgreSQL and bloodpg must leave the same data, also after a crash.

  state.py [--seconds N] [--workers N] [--seed N] PG_PORT BINARY

PG_PORT is a running PostgreSQL 17 with user postgres; everything happens in its databases
`bloodpg_state_N`, one for each worker. Every worker sends one random series of statements to both: rows, conflicts, transactions with
savepoints, COPY, changes of tables and indexes. It compares the outcome of every statement, and regularly all rows,
read by scan and by index. Now and then it takes the files of the running server as a crash would leave them,
starts another server on them and compares that as well. Needs only Python.
"""
import argparse, multiprocessing as mp, os, random, shutil, struct, sys, tempfile, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import server_test
from fuzz import msg
from server_test import Conn, Failed, Server


class Pair:
    def __init__(s, pg, port, w): s.pg, s.b = Conn(pg, database=f'bloodpg_state_{w}', timeout=30), Conn(port, timeout=30)
    def both(s, sql, copy=None):
        out = []
        for c in (s.pg, s.b):
            # A checkpoint of PostgreSQL proves nothing and needs signals, which some sandboxes forbid.
            if sql == 'checkpoint' and c is s.pg: out.append([]); continue
            try: out.append(sorted(copy_in(c, sql, copy) if copy is not None else c.q(sql), key=str))
            except Failed as e: out.append(e)
            except TimeoutError: raise Exception(f'no answer from {"PostgreSQL" if c is s.pg else "bloodpg"}: {sql[:200]}')
        return out


def copy_in(c, sql, data):
    c.send(sql)
    t, b = c.read()
    if t == b'E':
        c.reply()
        raise Failed(b)
    assert t == b'G', t
    c.s.sendall(msg(b'd', data.encode()) + msg(b'c', b''))
    return c.reply()


class Script:
    """Random statements that are valid for the current shape of the tables."""
    def __init__(g, r, w):
        g.r, g.a, g.b, g.w = r, f'st_a{w}', f'st_b{w}', w
        g.reset()
    def reset(g): g.extra, g.n, g.tx, g.saves = [], 0, False, []
    def setup(g):
        return [f'drop table if exists {g.a}', f'drop table if exists {g.b}',
                f"create table {g.a}(id int primary key, u int unique, k int, s text default 'new', n numeric(10,2), d date, ok bool not null default false)",
                f'create table {g.b}(id serial primary key, aid int, v varchar(10) not null, w int default 7, unique (aid, v))',
                f'create index {g.a}_k on {g.a}(k)', f'create index {g.a}_sn on {g.a}(s, n)', f'create unique index {g.a}_open on {g.a}(k) where ok']
    def id(g): return g.r.randrange(60)
    def val(g, c):
        r = g.r
        if r.random() < 0.12: return 'null'
        if c in ('id', 'u'): return str(g.id())
        if c == 'k': return str(r.randrange(12))
        if c == 's': return r.choice(["'a'", "'b'", "'Äö'", "''", "'long text that does not fit into the index'", "'long text that is almost the same'", "'x''y'"])
        if c == 'n': return r.choice(['0', '1.5', '-2.25', '99999999.99', '0.005', '100000000', "'1e3'"])
        if c == 'd': return r.choice(["'2024-02-29'", "'2023-12-31'", "'infinity'", "date '2024-01-01' + 5"])
        if c == 'ok': return r.choice(['true', 'false', 'default'])
        return str(r.randrange(-5, 5))
    def cond(g):
        r = g.r
        return r.choice([f'id = {g.id()}', f'id = {g.id()}', f'u = {g.id()}', f'k = {r.randrange(12)}', f'k between {r.randrange(6)} and {r.randrange(12)}', f"s = {g.val('s')}", 's is null', 'ok', f'id in ({g.id()}, {g.id()}, {g.id()})', f'n > {r.randrange(-3, 3)}', f'k = {r.randrange(12)} and not ok', f'id < {g.id()} and k is not null',
                         f'exists (select 1 from {g.b} x where x.aid = {g.a}.id and x.w > 5)', f'id in (select aid from {g.b})', f"d > '2024-01-01'", f's like \'long%\''])
    def next(g):
        """(statement, rows for COPY or None)"""
        if not g.tx and g.r.random() < 0.06: return g.message(), None
        return g.single()
    def message(g):
        """Several statements at once, which belong together, with or without a transaction block in between."""
        def some():
            out = []
            while len(out) < g.r.choice([1, 2, 3]):
                shape = list(g.extra), g.n
                q, rows = g.single()
                if rows is None and q.split()[0] in ('insert', 'update', 'delete', 'select'): out.append(q)
                # Not sent, so it did not happen.
                else: (g.extra, g.n), g.tx, g.saves = shape, False, []
            return out
        k = g.r.random()
        if k < 0.6: return '; '.join(some() + some())
        if k < 0.8: return '; '.join(some() + ['begin'] + some() + [g.r.choice(['commit', 'rollback'])] + some())
        q = '; '.join(some() + ['begin'] + some())
        g.tx = True
        return q
    def single(g):
        r, a, b, k = g.r, g.a, g.b, g.r.random()
        cols = ['id', 'u', 'k', 's', 'n', 'd', 'ok'] + g.extra
        ret = r.choice(['', '', ' returning *', ' returning id, k + 1, s'])
        if k < 0.24:
            cs = ['id'] + r.sample(cols[1:], r.randrange(1, len(cols)))
            rows = ', '.join('(' + ', '.join(g.val(c) for c in cs) + ')' for _ in range(r.choice([1, 1, 1, 2, 5])))
            tail = r.choice(['', '', ' on conflict do nothing', ' on conflict (id) do nothing', ' on conflict (u) do nothing', ' on conflict (id) do update set k = excluded.k, s = excluded.s', f' on conflict (id) do update set n = {a}.n + 1 where {a}.k > 3', ' on conflict (u) do update set d = excluded.d, ok = false'])
            return f"insert into {a}({', '.join(cs)}) values {rows}{tail}{ret}", None
        if k < 0.32: return f"insert into {b}(aid, v) values ({g.id()}, {r.choice(['chr(97 + ' + str(r.randrange(6)) + ')', repr('v' + str(g.id())), repr('far too long for it'), 'null'])}){r.choice(['', ' on conflict (aid, v) do update set w = ' + b + '.w + 1', ' on conflict do nothing'])}{r.choice(['', ' returning aid, v, w'])}", None
        if k < 0.52:
            c = r.choice(cols[2:])
            # PostgreSQL computes constants first and refuses one that does not fit even if no row is changed.
            v = '7.77' if c == 'n' else g.val(c)
            sets = r.choice([f'{c} = {v}', f'{c} = {v}', 'k = k + 1', 'n = n * 2, d = d + 1', "s = s || 'z'", 'ok = not ok', f'k = (select count(*) from {b}), s = null', f"k = case when n > 1 then 1 else k end, n = coalesce(n, 0) - 0.5"])
            return f'update {a} set {sets} where {g.cond()}{ret}', None
        # Only one row at a time: with several, the order in which they are changed decides about conflicts.
        if k < 0.58: return f'update {a} set {r.choice(["id", "u"])} = {g.id()} where id = {g.id()}{ret}', None
        if k < 0.61: return f'update {a} set s = x.v, k = x.w from {b} x where x.aid = {a}.id and x.v = \'{r.choice("abcdef0123")}\'', None
        if k < 0.68: return r.choice([f'delete from {a} where id', f'delete from {b} where aid']) + f' {r.choice(["=", "=", "<"])} {r.randrange(25)}', None
        if k < 0.70: return f'delete from {a} where {g.cond()}{ret}', None
        if k < 0.73: return f'insert into {b}(aid, v) select id, k::text from {a} where {g.cond()} and k is not null on conflict do nothing', None
        if k < 0.76:
            rows = ''.join('\t'.join(['\\N' if (v := g.val(c)) in ('null', 'default') and c not in ('id', 'ok') else {'id': str(g.id()), 'ok': r.choice('tf'), 'k': str(r.randrange(12)), 's': r.choice(['q', 'tab\\there', 'ü', '\\\\', ''])}[c] for c in ('id', 'k', 's', 'ok')]) + '\n' for _ in range(r.choice([1, 3, 8])))
            return f'copy {a}(id, k, s, ok) from stdin', rows
        if k < 0.90:
            if not g.tx: g.tx = True; return r.choice(['begin', 'begin', 'begin isolation level repeatable read']), None
            j = r.random()
            if j < 0.3 or not g.saves and j < 0.45: g.saves.append(f'p{len(g.saves)}'); return f'savepoint {g.saves[-1]}', None
            if j < 0.55 and g.saves: i = r.randrange(len(g.saves)); g.saves = g.saves[:i + 1]; return f'rollback to {g.saves[i]}', None
            if j < 0.62 and g.saves: i = r.randrange(len(g.saves)); x = g.saves[i]; g.saves = g.saves[:i]; return f'release {x}', None
            g.tx, g.saves = False, []
            return r.choice(['commit', 'commit', 'rollback']), None
        if g.tx: return f'select count(*), sum(k) from {a} where {g.cond()}', None
        j = r.random()
        if j < 0.25 and len(g.extra) < 3:
            g.n += 1; g.extra.append(f'e{g.n}')
            return f'alter table {a} add column e{g.n} int' + r.choice(['', ' default 4', ' not null default -1']), None
        if j < 0.4 and g.extra: return f'alter table {a} drop column {g.extra.pop(r.randrange(len(g.extra)))}', None
        if j < 0.5 and g.extra: g.n += 1; x = g.extra.pop(); g.extra.append(f'e{g.n}'); return f'alter table {a} rename column {x} to e{g.n}', None
        if j < 0.7: return r.choice([f'drop index if exists {a}_k', f'create index if not exists {a}_k on {a}(k)', f'drop index if exists {a}_open', f'create unique index if not exists {a}_open on {a}(k) where ok', f'create index if not exists {a}_d on {a}(d, k)', f'create unique index if not exists {a}_kn on {a}(k, n, id)']), None
        if j < 0.75: return f'truncate {r.choice([a, b])}', None
        return 'checkpoint', None
    def checks(g):
        r, a, b = g.r, g.a, g.b
        cols = ', '.join(['id', 'u', 'k', 's', 'n', 'd', 'ok'] + g.extra)
        return [f'select {cols} from {a}', f'select aid, v, w from {b}', f'select id from {a} where k = {r.randrange(12)}', f'select id from {a} where u = {g.id()}', f'select * from {a} where id = {g.id()}', f"select id from {a} where s = {g.val('s')}", f'select count(*), sum(k), min(n), max(d), count(u) from {a}', f'select id from {a} where k > {r.randrange(8)} and k < 11',
                f'select k, count(*) from {a} group by k', f'select x.id, y.v from {a} x join {b} y on y.aid = x.id', f'select id from {a} where s >= \'a\' and s < \'m\'', f'select max(k), min(k) from {a}', f'select id from {a} where ok and k = {r.randrange(12)}']


def crash_copy(data, to):
    """The files as they are at one moment."""
    while True:
        shutil.rmtree(to, ignore_errors=True)
        os.mkdir(to)
        look = lambda: sorted((e.name, e.inode()) for e in os.scandir(data) if not e.name.startswith('.'))
        before = look()
        try:
            for n, _ in before: os.link(f'{data}/{n}', f'{to}/.{n}')
        except FileNotFoundError: continue
        if look() != before: continue
        for n, _ in before: shutil.copyfile(f'{to}/.{n}', f'{to}/{n}'); os.unlink(f'{to}/.{n}')
        return


def work(pg, seed, w, seconds, out):
    r, wrong, n, crashes, order = random.Random(seed), {}, 0, 0, 0
    d = tempfile.mkdtemp(prefix='bloodpg-state-', dir=os.environ.get('STATE_DIR'))
    end = time.time() + seconds
    try:
        with Server('--data', d + '/db', '--backup-dir', d + '/b', '--archive', '--backup-keep', 3) as s:
            p, g, log = Pair(pg, s.port, w), Script(r, w), []
            def note(kind, sql, x, y):
                wrong.setdefault(kind, (seed, log[-12:], sql, str(x)[:300], str(y)[:300]))
            def fresh():
                p.both('rollback')
                g.reset()
                log.clear()
                for q in g.setup(): x, y = p.both(q); assert not isinstance(x, Failed) and not isinstance(y, Failed), (q, x, y)
            fresh()
            while time.time() < end:
                sql, rows = g.next()
                log.append(sql if rows is None else f'{sql} <- {rows!r}')
                x, y = p.both(sql, rows)
                n += 1
                bad = None
                # Changing several rows of a unique column can fail or not, depending on which one comes first: of two rows
                # that swap a value, PostgreSQL itself refuses one order and accepts the other. They are counted, because
                # many of them would be a mistake after all.
                if isinstance(x, Failed) != isinstance(y, Failed) and (x if isinstance(x, Failed) else y).code == '23505' and 'update st_a' in sql: order += 1; fresh(); continue
                if isinstance(x, Failed) != isinstance(y, Failed): bad = 'one fails: ' + (f'PostgreSQL {x.code}' if isinstance(x, Failed) else f'bloodpg {y.code}')
                elif isinstance(x, Failed):
                    # Of several mistakes in one statement either may be reported.
                    if x.code[:2] not in ('21', '22', '23') or y.code[:2] not in ('21', '22', '23'):
                        if x.code != y.code: bad = f'errors {x.code} and {y.code}'
                elif x != y: bad = 'result of ' + ' '.join(sql.split()[:1])
                elif p.pg.tx != p.b.tx: bad = f'state {p.pg.tx} and {p.b.tx}'
                if bad:
                    note(bad, sql, x, y)
                    fresh()
                    continue
                # A message that failed half-way may not have come to its BEGIN.
                if p.pg.tx == b'I': g.tx, g.saves = False, []
                # After an error the transaction only takes a rollback.
                if p.pg.tx == b'E': 
                    q = f'rollback to {g.saves[-1]}' if g.saves and r.random() < 0.6 else 'rollback'
                    if q == 'rollback': g.tx, g.saves = False, []
                    log.append(q)
                    p.both(q)
                if r.random() < 0.12:
                    for q in g.checks():
                        x, y = p.both(q)
                        if isinstance(x, Failed) or isinstance(y, Failed) or x != y: note('rows after ' + ' '.join(log[-1].split()[:2]) + ': ' + q.replace(g.a, 'a').replace(g.b, 'b')[:40], q, x, y); fresh(); break
                elif not g.tx and r.random() < 0.02:
                    # Either the files of the server as they are, or what the archive has a moment later.
                    crashes += 1
                    if r.random() < 0.3:
                        if r.random() < 0.3:
                            p.b.q('backup')
                        num = lambda x: int(x.split('/')[0], 16) << 32 | int(x.split('/')[1], 16)
                        at, give_up = num(p.b.one('select pg_current_wal_lsn()')), time.time() + 20
                        while num(p.b.one("select coalesce(last_archived_wal, '0/0') from pg_stat_archiver")) < at:
                            assert time.time() < give_up, s.text()
                            time.sleep(0.05)
                        shutil.rmtree(d + '/copy', ignore_errors=True)
                        t = server_test.tool('--restore', d + '/b', '--data', d + '/copy')
                        assert t.returncode == 0 and 'WARNING' not in t.stderr, t
                    else: crash_copy(d + '/db', d + '/copy')
                    with Server('--data', d + '/copy') as z:
                        c = Conn(z.port)
                        for q in g.checks():
                            x = sorted(p.pg.q(q), key=str)
                            try: y = sorted(c.q(q), key=str)
                            except Failed as e: y = e
                            if x != y: note('after a crash: ' + q.replace(g.a, 'a').replace(g.b, 'b')[:40], q, x, y); break
    except Exception as e:
        import traceback
        wrong.setdefault('exception ' + repr(e)[:260], (seed, log[-12:], '', traceback.format_exc()[-600:], ''))
    shutil.rmtree(d, ignore_errors=True)
    out.put((n, crashes, wrong, order))


def main():
    a = argparse.ArgumentParser()
    a.add_argument('pg', type=int)
    a.add_argument('binary')
    a.add_argument('--seconds', type=int, default=40)
    a.add_argument('--workers', type=int, default=8)
    a.add_argument('--seed', type=int, default=int(time.time()))
    a = a.parse_args()
    server_test.BINARY = os.path.abspath(a.binary)
    c = Conn(a.pg)
    # A database each: then PostgreSQL's sessions never wait for one another.
    for i in range(a.workers):
        if not c.q(f"select 1 from pg_database where datname = 'bloodpg_state_{i}'"): c.q(f"create database bloodpg_state_{i} template template0 locale_provider builtin builtin_locale 'C.UTF-8' locale 'C.UTF-8'")
    out = mp.Queue()
    ps = [mp.Process(target=work, args=(a.pg, a.seed + i, i, a.seconds, out)) for i in range(a.workers)]
    for p in ps: p.start()
    n, crashes, wrong, order = 0, 0, {}, 0
    for _ in ps:
        x = out.get(timeout=a.seconds + 60)
        n, crashes, wrong, order = n + x[0], crashes + x[1], {**x[2], **wrong}, order + x[3]
    for k in sorted(wrong):
        seed, log, sql, x, y = wrong[k]
        print(f'{k}   (seed {seed})')
        for q in log: print('      ' + q[:260])
        print(f'    -> {sql[:260]}\n    PostgreSQL {x}\n    bloodpg    {y}')
    many = order > 10 + n / 1000
    print(f'state: {n} statements, {crashes} crashes, seed {a.seed}: {len(wrong)} kinds of differences; {order} updates depended on the order of the rows' + (', which is too many' if many else ''))
    return not wrong and not many


if __name__ == '__main__': sys.exit(0 if main() else 1)
