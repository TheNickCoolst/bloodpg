#!/usr/bin/env python3
"""No input may end or block the server: random statements and broken protocol messages.

  fuzz.py [--seconds N] [--workers N] [--seed N] [--only values|sql|bytes|wire|ddl] BINARY

Every worker runs its own server in memory on a free port and restarts it after a crash. Each different crash is
printed once with the input that led to it. Build with `blood build --symbols` to see source lines.
Needs only Python. Exit status 1 if the server ended, ran out of memory or did not answer within 10 s.
"""
import argparse, multiprocessing as mp, os, random, re, resource, socket, struct, subprocess, sys, tempfile, time

INTS = ['0', '1', '-1', '2', '7', '63', '64', '255', '32767', '32768', '2147483647', '-2147483648', '2147483648', '9223372036854775807', '(-9223372036854775807-1)', '1000000']
TEXTS = ["''", "'a'", "'abc'", "'äöü'", "'日本語テキスト'", "'😀x😀'", "' x '", "'%_%'", "'\\'", "'1'", "'-5'", "'1.5'", "'NaN'", "'Infinity'", "'2024-02-30'", "'2024-02-29'",
         "'{}'", "'{1,2}'", "'{a,\"b c\",NULL}'", "'{\"a\":[1,{\"b\":null}]}'", "'[]'", "'null'", "'true'", "'1 day'", "'infinity'", "'-infinity'", "'epoch'", "'a,b,,c'", "E'\\n\\t'", "'ß'", "'İ'"]
NUMS = ['0.0', '1.5', '-0.5', '99999999999999999999.999999', '1e30', '1e-30', '0.1', '1e308', "'NaN'::float8", "'Infinity'::float8", "'-Infinity'::float8", "'NaN'::numeric", '123456789012345678901234567890::numeric', '1.5::float8', '1::numeric(5,2)', "-0.0::float8"]
TIMES = ["date '2024-02-29'", "date '0001-01-01'", "date 'infinity'", "date '-infinity'", "timestamp '2024-01-31 23:59:59.999999'", "timestamp 'infinity'", "timestamptz '1970-01-01 00:00:00+14'", "timestamp '0001-01-01 00:00:00'", 'now()', 'current_date',
         "interval '1 month'", "interval '-100000 days'", "interval '1 year 2 mons 3 days 04:05:06.7'", "date '5874897-12-31'", "timestamp '294276-12-31 23:59:59'", "date '4713-01-01 BC'"]
OTHER = ['null', 'true', 'false', "array['a','b']", "array[1,2,3]", "'{}'::text[]", "'{\"a\":1}'::jsonb", "'[1,2]'::jsonb", "'\\xdeadbeef'::bytea", "''::bytea", "array[]::text[]", 'null::text', 'null::int', "'a'::uuid", 'gen_random_uuid()']
VALUES = [INTS, TEXTS, NUMS, TIMES, OTHER]
FUNCS = '''abs acos array_length array_lower array_to_string array_upper ascii asin atan atan2 bit_length btrim cbrt ceil ceiling char_length character_length chr
 coalesce concat concat_ws cos current_setting date_trunc div ends_with exp floor format_type gen_random_uuid greatest hashtext hashtextextended initcap jsonb_typeof json_typeof least left length ln log log10 lower lpad
 ltrim mod nullif octet_length pg_advisory_xact_lock pg_char_to_encoding pg_encoding_to_char pg_get_constraintdef pg_get_expr pg_get_indexdef pg_get_userbyid pg_relation_size pg_size_pretty pg_table_size
 pg_try_advisory_xact_lock pg_typeof pi pow power quote_ident quote_literal random repeat replace reverse right round rpad rtrim set_config sign sin split_part sqrt starts_with strpos substr substring tan to_hex
 trim trunc upper nextval currval setval to_regclass age to_char to_date to_timestamp md5 regexp_replace string_to_array unnest generate_series obj_description col_description nosuch'''.split()
OPS = ['+', '-', '*', '/', '%', '||', '=', '<>', '<', '>', '<=', '>=', 'like', 'ilike', 'not like', '~', '~*', '!~', '->', '->>', '@>', '<@', '^', '&', '|', '#', '<<', '>>', 'is distinct from', 'and', 'or', 'is not distinct from']
TYPES = ['int', 'smallint', 'bigint', 'text', 'varchar(3)', 'char(5)', 'numeric', 'numeric(10,2)', 'numeric(3,3)', 'float8', 'real', 'bool', 'date', 'timestamp', 'timestamptz', 'interval', 'jsonb', 'json', 'bytea', 'uuid', 'text[]', 'int[]', 'time', 'regclass', 'oid', 'timestamp(0)', 'varchar(0)', 'nosuch']
COLS = ['id', 'i', 'b', 's', 'n', 'f', 'd', 'ts', 'tz', 'j', 'bo', 'by']
SETUP = '''create table t(id int primary key, i int, b bigint, s text, n numeric(12,2), f float8, d date, ts timestamp, tz timestamptz, j jsonb, bo bool, by bytea);
create table u(id bigserial primary key, tid int, s varchar(20) unique, n int not null default 5);
create table p(a int, b text, c int, primary key(a,b));
create index t_i on t(i); create index t_sn on t(s,n); create unique index u_part on u(tid) where n > 5; create index t_ts on t(ts,id);
insert into t select g, g%7, g*1000000007::bigint, 'text '||(g%13), g*1.25, g/3.0, date '2024-01-01'+g, timestamp '2024-01-01 10:00:00', now(), '{"k":[1,2]}', g%2=0, null from generate_series(1,300) g;
insert into t values (1000, 2147483647, 9223372036854775807, '日本', -9999999999.99, 'NaN', 'infinity', '-infinity', 'infinity', 'null', null, '\\x00ff'), (1001,null,null,null,null,null,null,null,null,null,null,null), (-2147483648,-2147483648,-9223372036854775807-1,'',0,'Infinity','0001-01-01','0001-01-01','0001-01-01','[]',true,'');
insert into u(tid,s) select g, 's'||g from generate_series(1,50) g; insert into p select g%10, 'b'||g, g from generate_series(1,100) g;'''.split('\n')
CORPUS = ["select * from t where id=5", "select count(*),sum(i),avg(n),min(ts),max(s) from t group by i having count(*)>1 order by 1 desc nulls last limit 3 offset 1", "with a as (select id,s from t where i in (1,2,3)) select a.*,u.n from a left join u on u.tid=a.id where u.s like 's%' or a.id between 3 and 9",
          "insert into u(tid,s,n) values (1,'x',2),(2,'y',default) on conflict (s) do update set n=excluded.n+1 returning *", "update t set i=i+1, s=s||'x' where id=3 returning id,s", "delete from u where tid in (select id from t where i=3)", "select case when i>3 then 'a' else null end, coalesce(s,'-'), i::text, cast(n as int) from t",
          "select distinct on (i) i,s from t order by i,s desc", "select extract(year from ts), date_trunc('month',ts), ts+interval '1 day' from t", "create table if not exists z(a int check(a>0), b text references t(id), unique(a,b))", "alter table z add column c int default 3", "drop table if exists z cascade", "begin; savepoint a; rollback to a; commit",
          "select t.*, l.* from t cross join lateral (select n from u where u.tid=t.id limit 1) l", "select s,string_agg(s,',' order by s) from u group by s union all select 'a','b' order by 1", "select exists(select 1 from t where id=1), (select max(id) from t), array(select id from t limit 3)", "copy t(id,s) to stdout", "explain select 1", "set search_path to public; show all",
          "select $1::int + $2", "select n.nspname, c.relname from pg_catalog.pg_class c left join pg_catalog.pg_namespace n on n.oid=c.relnamespace where c.relkind in ('r','') and n.nspname !~ '^pg_toast' order by 1,2", "select \"I d\" from \"T\"", "truncate p", "select /* c /* n */ */ 1 -- x\n, $tag$ q $tag$, E'\\x41\\u00e4', U&'\\00e4', b'101', x'1F'", "select * from generate_series(1,5) g(x) where x>2 for update"]


def free_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


def msg(tag, body): return tag + struct.pack('>I', len(body) + 4) + body


class Lost(Exception): pass


class Client:
    def __init__(s, port, timeout=10):
        s.s = socket.create_connection(('127.0.0.1', port), timeout=timeout)
        s.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        s.buf, s.tx = b'', b'I'
        s.s.sendall(struct.pack('>II', 8 + 14, 196608) + b'user\0postgres\0')
        s.until_ready()

    def recv(s):
        got = s.s.recv(1 << 20)
        if not got: raise Lost()
        s.buf += got

    def until_ready(s):
        """Errors of the reply; stops at ReadyForQuery or when COPY data is wanted."""
        errors = []
        while True:
            at = 0
            while len(s.buf) - at >= 5:
                n = struct.unpack_from('>I', s.buf, at + 1)[0] + 1
                if len(s.buf) - at < n: break
                tag, body = s.buf[at:at + 1], s.buf[at + 5:at + n]
                at += n
                if tag == b'E': errors.append(body)
                if tag == b'G': s.s.sendall(msg(b'f', b'no\0'))
                if tag == b'Z':
                    s.buf, s.tx = s.buf[at:], body
                    return errors
            s.buf = s.buf[at:]
            s.recv()

    def query(s, sql):
        s.s.sendall(msg(b'Q', (sql if isinstance(sql, bytes) else sql.encode()) + b'\0'))
        return s.until_ready()

    def close(s): s.s.close()


class Server:
    def __init__(s, binary, args=()):
        s.binary, s.args = binary, args
        s.start()

    def start(s):
        s.port = free_port()
        s.log = tempfile.TemporaryFile()
        def limit(): resource.setrlimit(resource.RLIMIT_AS, (16 << 30, 16 << 30)); resource.setrlimit(resource.RLIMIT_CORE, (0, 0)); resource.setrlimit(resource.RLIMIT_CPU, (120, 120))
        s.p = subprocess.Popen([s.binary, '--port', str(s.port), *s.args], stdin=subprocess.DEVNULL, stdout=s.log, stderr=s.log, preexec_fn=limit)
        end = time.time() + 10
        while True:
            try: return socket.create_connection(('127.0.0.1', s.port), timeout=1).close()
            except OSError:
                if s.p.poll() is not None or time.time() > end: sys.exit('the server does not start: ' + s.text())
                time.sleep(0.01)

    def text(s):
        s.log.seek(0)
        return s.log.read().decode('utf8', 'replace')

    def crash(s):
        """What ended the server; None if it still runs."""
        # Crash reports take a moment to write; a server that still answers has not crashed.
        end = time.time() + 1
        while s.p.poll() is None:
            if time.time() > end: return None
            try: Client(s.port, 1).close(); return None
            except (OSError, Lost): time.sleep(0.02)
        code = s.p.returncode
        lines = [l for l in s.text().splitlines() if not l.startswith('bloodpg 0')]
        head = next((l for l in lines if 'trap' in l or 'crash' in l or 'failure' in l), f'exit status {code}')
        head = re.sub(r'addr=0x[0-9a-f]+|0x[0-9a-f]+', '', head)
        frames = [re.sub(r'_[0-9a-f]{20,}', '', f) for l in lines for f in re.findall(r'#\d+ bloodpg_bloodpg\.(\S+)', l)]
        return head + (' < ' + ' < '.join(dict.fromkeys(frames[:40])) if 'SIG' in head else '')

    def stop(s):
        """The way an operator without access to the process does it; running statements must not hold it up."""
        try:
            c = Client(s.port, 3)
            c.s.sendall(msg(b'Q', b'shutdown\0'))
            c.s.recv(4096)
        except (OSError, Lost): pass
        try: s.p.wait(timeout=6)
        except subprocess.TimeoutExpired:
            try: s.p.kill(); s.p.wait()
            except PermissionError: pass  # Some sandboxes forbid signals; the limit on CPU time ends it.
            return False
        return True


class Gen:
    def __init__(g, seed): g.r = random.Random(seed)
    def value(g, depth=0):
        r = g.r
        if depth < 3 and r.random() < 0.25:
            k = r.random()
            if k < 0.4: return g.call(depth + 1)
            if k < 0.8: return f'({g.value(depth + 1)} {r.choice(OPS)} {g.value(depth + 1)})'
            return f'({g.value(depth + 1)})::{r.choice(TYPES)}'
        return r.choice(r.choice(VALUES))
    def call(g, depth=0): return f"{g.r.choice(FUNCS)}({', '.join(g.value(depth) for _ in range(g.r.choice([0, 1, 1, 1, 2, 2, 2, 3, 3, 4])))})"
    def values(g):
        r, k = g.r, g.r.random()
        if k < 0.03: return r.choice([f"select setval('u_id_seq', {r.choice(INTS)}{r.choice(['', ', true', ', false'])})", "select nextval('u_id_seq'), currval('u_id_seq')", f'insert into u(id, s) values ({r.choice(INTS)}, null)', 'insert into u(tid) values (1), (2)', 'alter sequence u_id_seq restart'])
        if k < 0.45: return 'select ' + g.call()
        if k < 0.7: return f'select {g.value(2)} {r.choice(OPS)} {g.value(2)}'
        if k < 0.85: return f'select ({g.value(1)})::{r.choice(TYPES)}'
        if k < 0.9: return f'select extract({r.choice(["epoch", "year", "month", "dow", "doy", "week", "quarter", "century", "microseconds", "isodow", "x"])} from {r.choice(TIMES)})'
        if k < 0.95: return f'select {g.value()} in ({g.value()}, {g.value()}), {g.value()} between {g.value()} and {g.value()}, {g.value()} = any({g.value()})'
        return f'select case when {g.value()} then {g.value()} else {g.value()} end, {g.value()} is null'
    def expr(g, depth=0):
        r, k = g.r, g.r.random()
        if k < 0.35 or depth > 2: return r.choice(['', '', 't.']) + r.choice(COLS)
        if k < 0.6: return g.value(2)
        if k < 0.8: return f'({g.expr(depth + 1)} {r.choice(OPS)} {g.expr(depth + 1)})'
        if k < 0.9: return f'{r.choice(FUNCS)}({g.expr(depth + 1)}{"" if r.random() < 0.5 else ", " + g.expr(depth + 1)})'
        return f'({g.expr(depth + 1)})::{r.choice(TYPES)}'
    def cond(g):
        r, k = g.r, g.r.random()
        c = r.choice(COLS)
        if k < 0.4: return f"{c} {r.choice(['=', '<', '>', '<=', '>=', '<>'])} {g.value(2)}"
        if k < 0.5: return f'{c} is {r.choice(["", "not "])}null'
        if k < 0.6: return f'{c} in ({g.value(2)}, {g.value(2)}, {g.expr(2)})'
        if k < 0.7: return f'{c} between {g.value(2)} and {g.value(2)}'
        if k < 0.8: return f'{c} {r.choice(["", "not "])}in (select {r.choice(["tid", "id", "s", "n"])} from u where u.n = t.i)'
        if k < 0.9: return f'({g.cond()} {r.choice(["and", "or"])} {g.cond()})'
        return g.expr()
    def sql(g):
        r, k = g.r, g.r.random()
        where = f' where {g.cond()}' if r.random() < 0.7 else ''
        if k < 0.6:
            if r.random() < 0.4:
                keys = r.sample(COLS, r.choice([0, 1, 1, 2]))
                items = keys + [f"{r.choice(['count', 'sum', 'avg', 'min', 'max', 'string_agg', 'array_agg', 'bool_or', 'count(distinct ' + r.choice(COLS) + '), sum'])}({r.choice([g.expr(1), r.choice(COLS), '*'])})" for _ in range(r.choice([1, 2, 3]))]
                tail = (' group by ' + ', '.join(keys) if keys else '') + (f' having count(*) > {r.choice(INTS)}' if r.random() < 0.2 else '')
            else: items, tail = [g.expr() for _ in range(r.choice([1, 2, 3]))] + r.choice([[], ['*']]), ''
            join = r.choice(['', '', '', ' join u x on x.tid = t.id', ' left join u x on x.tid = t.i and x.n > 3', ' left join p x on x.a = t.i', ', p x', ' right join u x on x.tid = t.i', ' full join p x on x.a = t.i'])
            order = f" order by {r.choice(['1', '2', '99', '0'] + COLS)}{r.choice(['', ' desc', ' nulls first', ' desc nulls last'])}" if r.random() < 0.5 else ''
            lim = (f' limit {r.choice(INTS + ["null", "all"])}' if r.random() < 0.4 else '') + (f' offset {r.choice(INTS)}' if r.random() < 0.3 else '')
            return f"select {r.choice(['', '', '', 'distinct '])}{', '.join(items)} from t{join}{where}{tail}{order}{lim}"
        if k < 0.75: return f"update t set {r.choice(COLS)} = {g.expr()}, {r.choice(COLS)} = {g.expr()}{where}{r.choice(['', ' returning *', ' returning ' + g.expr()])}"
        if k < 0.9:
            cs = r.sample(COLS, r.choice([1, 2, 3, 5]))
            return f"insert into t({', '.join(cs)}) values ({', '.join(g.value(2) for _ in cs)}){r.choice(['', ' on conflict do nothing', ' on conflict (id) do update set ' + r.choice(COLS) + ' = ' + r.choice(['excluded.', 't.']) + r.choice(COLS), ' returning *'])}"
        if k < 0.95: return f"delete from t{where or ' where id > 100'}"
        return r.choice(['begin', 'begin read only', 'begin isolation level serializable', 'set transaction isolation level repeatable read', 'commit', 'rollback', 'savepoint a', 'rollback to a', 'release a', 'checkpoint', 'vacuum', 'analyze', 'truncate u'])
    def bytes(g):
        r = g.r
        q = bytearray(r.choice(CORPUS + SETUP[:3]).encode())
        for _ in range(r.choice([1, 1, 2, 3, 6])):
            k, at = r.random(), r.randrange(len(q) + 1)
            if k < 0.2: del q[at:]
            elif k < 0.4: del q[at:at + r.choice([1, 2, 5, 12])]
            elif k < 0.6: q[at:at] = bytes([r.choice(b'()[]{}\'"$\\;:,.*%-+/<>=0129eE\x01\x7f\x80\xc3\xe4\xff \n')]) * r.choice([1, 1, 2, 9])
            elif k < 0.8:
                o = r.choice(CORPUS).encode()
                a = r.randrange(len(o))
                q[at:at] = b' ' + o[a:a + r.choice([3, 8, 30])] + b' '
            elif k < 0.9: q[at:at] = b' ' + r.choice(r.choice(VALUES)).encode() + b' '
            else: q[at:at] = r.choice([b'(' * 3000, b'not ' * 3000, b'- ' * 3000, b'case when ' * 2000, b'(select ' * 2000, b'a.' * 500, b'1+' * 20000 + b'1', b'x' * 100000, b'1' * 70000, b'true and ' * 20000, b'[' * 2000, b"'a'||" * 20000 + b"'a'"])
            if not q: q = bytearray(b'select')
        return bytes(q).replace(b'\0', b' ')
    def ddl(g):
        """Statements that change what prepared statements and open snapshots of other sessions rely on."""
        r = g.r
        n = r.choice(['z1', 'z2'])
        return r.choice([f'create table {n}(a int primary key, b text, c numeric(5,2))', f'create table {n}(b text, a bigint)', f'drop table {n}', f'alter table {n} drop column b', f'alter table {n} add column d int default 7', f"alter table {n} rename column b to {r.choice('abcd')}",
                         f'create index {n}_{r.randrange(3)} on {n}({r.choice(["a", "b", "b,a", "a desc", "lower(b)"])})', f'drop index {n}_{r.randrange(3)}', f'truncate {n}', f'alter table {n} rename to {r.choice(["z1", "z2"])}', f'alter table {n} alter column b type varchar({r.randrange(1, 40)})', f'alter table {n} alter column a set not null',
                         f"insert into {n} select g, 'v'||g from generate_series({r.randrange(50)},{r.randrange(99)}) g", f'update {n} set a = a + 1', f'delete from {n} where a % 3 = 0', f'select * from {n} where a = {r.randrange(99)}', f'select b, count(*) from {n} group by b order by b', 'begin', 'commit', 'rollback', f"insert into {n}(a) values ({r.randrange(99)}) on conflict do nothing"])
    def wire(g):
        r = g.r
        def cstr(): return r.choice([b'', b'', b's1', b's2', b'nosuch']) + r.choice([b'\0'] * 9 + [b''])
        def u16(): return struct.pack('>H', r.choice([0, 0, 0, 1, 1, 2, 3, 200, 65535]))
        def parse(): return msg(b'P', cstr() + r.choice(CORPUS + [g.values(), 'select $1', 'select $1::int+$2::int', 'select * from t where id=$1', 'insert into p values($1,$2,$3)', 'select $3', 'select $65536', '', 'commit', 'begin', 'copy t from stdin', 'select a,b from z1 where a=$1']).encode() + b'\0' + r.choice([b'\0\0', b'\0\0', struct.pack('>HII', 2, r.choice([0, 23, 25, 1700, 1114, 1007, 3802, 17, 99999]), 20), u16()]))
        def bind():
            vals = b''
            n = r.choice([0, 1, 1, 2, 3])
            for _ in range(n): vals += r.choice([b'\xff\xff\xff\xff', struct.pack('>I', 1) + b'5', struct.pack('>I', 4) + r.randbytes(4), struct.pack('>I', 8) + r.randbytes(8), struct.pack('>I', 0), struct.pack('>I', 3) + b'\xff\xfe\x80', struct.pack('>IHHHH', 8, r.randrange(9), r.randrange(65536), r.randrange(65536), r.randrange(65536)), struct.pack('>IIIIII', 20, 1, 0, 23, r.choice([0, 1, 2 ** 31, 2 ** 32 - 1]), 1), struct.pack('>I', r.choice([9, 2 ** 31 - 1, 2 ** 31]))])
            f = r.choice([b'\0\0', b'\0\1\0\0', b'\0\1\0\1', u16()])
            return msg(b'B', cstr() + cstr() + f + struct.pack('>H', n) + vals + r.choice([b'\0\0', b'\0\1\0\1', u16(), b'']))
        out = b''
        for _ in range(r.choice([1, 2, 4, 6])):
            out += r.choice([parse, bind, bind, lambda: msg(b'D', r.choice([b'S', b'P', b'', b'x']) + cstr()), lambda: msg(b'E', cstr() + r.choice([b'\0\0\0\0', b'\0\0\0\1', b'\xff\xff\xff\xff', b''])), lambda: msg(b'C', r.choice([b'S', b'P', b'']) + cstr()),
                             lambda: msg(b'Q', g.values().encode() + r.choice([b'\0', b''])), lambda: msg(r.choice([b'd', b'c', b'f', b'F', b'p', b'H', b'\0', b'\xff']), r.randbytes(r.choice([0, 1, 9]))), lambda: msg(b'S', b'')])()
        return out


def broken_start(port, r):
    """Something that is not a valid start of a connection."""
    with socket.create_connection(('127.0.0.1', port), timeout=10) as s:
        s.sendall(r.choice([b'', b'\0', b'GET / HTTP/1.0\r\n\r\n', struct.pack('>II', 8, 80877103), struct.pack('>II', 8, 80877104), struct.pack('>IIII', 16, 80877102, r.randrange(2000), 1234567), struct.pack('>II', 4, 0), struct.pack('>II', 2 ** 32 - 1, 196608), struct.pack('>II', 12, 196608) + b'user',
                            struct.pack('>II', 9, 196608) + b'\0', struct.pack('>II', 30, 196608) + b'user\0\xff\xfe\0database\0x\0\0x', struct.pack('>II', 9, 131072) + b'\0', r.randbytes(40)]))
        s.shutdown(socket.SHUT_WR)
        s.settimeout(0.5)
        try:
            while s.recv(4096): pass
        except OSError: pass


def work(binary, seconds, seed, only, out):
    g = Gen(seed)
    srv = Server(binary)
    n, seen, end, c, k = 0, {}, time.time() + seconds, None, None
    prep = [f'create table z{i}(a int primary key, b text)' for i in (1, 2)] + SETUP
    def fresh():
        k = Client(srv.port)
        k.query("set statement_timeout = '5s'")
        return k
    def report(what, last):
        if what not in seen: seen[what] = last
    last = []
    try:
        while time.time() < end:
            try:
                if c is None:
                    c = [fresh() for _ in range(2)]
                    for s in prep: c[0].query(s)
                kind = only or g.r.choice(['values', 'values', 'sql', 'sql', 'bytes', 'wire', 'ddl'])
                k = g.r.choice(c)
                if kind == 'wire':
                    if g.r.random() < 0.05: last.append(('start', '')); broken_start(srv.port, g.r)
                    data = g.wire()
                    last.append((kind, data))
                    k.s.sendall(data + msg(b'c', b'') + msg(b'S', b''))
                    k.until_ready()
                    k.close()
                    c[c.index(k)] = fresh()
                else:
                    q = getattr(g, kind)()
                    last.append((kind, q))
                    k.query(q)
                    if g.r.random() < 0.02: k.query('rollback')
                n += 1
                del last[:-3]
            except (Lost, ConnectionError):
                why = srv.crash()
                if why is None and last and last[-1][0] == 'wire': c = [fresh() for _ in range(2)]; continue
                if why is None: report('connection closed, server still running', list(last))
                else: report(why, list(last)); srv.start()
                c, last = None, []
            except socket.timeout:
                # Waiting for a row that the other session has locked is fine.
                if c is None or all(x is k or x.tx == b'I' for x in c): report('no answer within 10 s: ' + str(last[-1][1])[:60], list(last))
                if not srv.stop(): report('shutdown takes longer than 6 s: ' + str(last[-1][1])[:60], list(last))
                srv.start()
                c, last = None, []
    finally:
        srv.stop()
        out.put((n, seen))


def main():
    p = argparse.ArgumentParser()
    p.add_argument('binary')
    p.add_argument('--seconds', type=int, default=40)
    p.add_argument('--workers', type=int, default=min(8, (os.cpu_count() or 2)))
    p.add_argument('--seed', type=int, default=int(time.time()))
    p.add_argument('--only')
    a = p.parse_args()
    out = mp.Queue()
    ps = [mp.Process(target=work, args=(os.path.abspath(a.binary), a.seconds, a.seed + i, a.only, out)) for i in range(a.workers)]
    for x in ps: x.start()
    total, seen, done = 0, {}, 0
    while done < len(ps):
        try: n, s = out.get(timeout=a.seconds + 60)
        except Exception: sys.exit('a worker did not finish')
        total, done = total + n, done + 1
        for k, v in s.items():
            if k not in seen or len(str(v[-1:])) < len(str(seen[k][-1:])): seen[k] = v
    for k in sorted(seen):
        print(k)
        for kind, q in seen[k][-2:]: print(f'    {kind}: {str(q)[:300]}')
    print(f'fuzz: {total} inputs, seed {a.seed}, {len(seen)} different failures', flush=True)
    return not seen


if __name__ == '__main__': sys.exit(0 if main() else 1)
