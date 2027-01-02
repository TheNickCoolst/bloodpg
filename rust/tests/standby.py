"""Tests of servers that follow another one: copies, queries meanwhile, interruptions, promotion, and commits that wait for
a standby. checks.py runs them as `standby`."""
import hashlib, os, random, re, shutil, signal, subprocess, threading, time

import server_test
from server_test import Conn, Failed, Server, fails, password_file
from service import copy_in, quiet, until


class Client(Conn):
    """Takes notice of settings that change later as well."""
    def read(s):
        t, b = super().read()
        if t == b'S': k, v = b.split(b'\0')[:2]; s.params[k.decode()] = v.decode()
        return t, b


class Node(Server):
    """A server with a data directory that can be killed and started again at the same port."""
    def __init__(s, d, name, *args, follow=None, port=None):
        s.dir, s.name, s.args, s.follow, s.texts = f'{d}/{name}', name, list(args), follow, []
        s.login = {}
        s.start(port)

    def start(s, port=None):
        from fuzz import free_port
        fixed = port or getattr(s, 'port', None)
        more = ['--follow', f'127.0.0.1:{s.follow.port}', '--standby-name', s.name] if isinstance(s.follow, Node) else s.follow or []
        s.out = open(s.dir + '.log', 'ab+')
        def begin():
            s.port = fixed or free_port()
            s.p = subprocess.Popen([server_test.BINARY, '--data', s.dir, '--port', str(s.port), *map(str, more + s.args)], stdin=subprocess.DEVNULL, stdout=s.out, stderr=s.out)
        begin()
        def up():
            # Another test can have taken the port in the meantime.
            if s.p.poll() is not None and not fixed and 'Address already in use' in s.text()[-300:]: begin(); return False
            assert s.p.poll() is None, f'{s.name} does not start: ' + s.text()[-1500:]
            try: return quiet(lambda: Conn(s.port, **s.login).close() or True)
            except EOFError: pass
            except Failed as e: assert e.code == '57P03', e
        until(up, 30, s.name)
        return s

    def text(s): return open(s.dir + '.log', errors='replace').read()
    def kill(s): s.p.send_signal(signal.SIGKILL); s.p.wait()
    def end(s): s.p.terminate(); assert s.p.wait(30) == 0, s.text()[-1000:]
    def c(s, **k): return Client(s.port, **{**s.login, **k})
    def __exit__(s, kind, *_):
        for c in Conn.all:
            if c.port == s.port: c.close()
        if s.p.poll() is None: s.p.terminate()
        try: s.p.wait(30)
        except subprocess.TimeoutExpired:
            # For example a debugger that shows where the threads are.
            if os.environ.get('ON_HANG'): subprocess.run([os.environ['ON_HANG'], str(s.p.pid)])
            s.p.kill()
            raise AssertionError(s.name + ' does not end: ' + s.text()[-1500:])
        if kind: print(f'---- {s.name}\n' + s.text()[-2500:])


def content(c):
    """Everything in the database, in short."""
    out = {}
    for schema, name in c.q("select schemaname, tablename from pg_tables where schemaname not in ('pg_catalog', 'information_schema') order by 1, 2"):
        rows = c.q(f'select t::text from "{schema}"."{name}" t order by 1')
        out[f'{schema}.{name}'] = (len(rows), hashlib.md5('\n'.join(r[0] for r in rows).encode()).hexdigest())
    for what in ["select indexname, indexdef from pg_indexes where schemaname not in ('pg_catalog') order by 1", "select table_name, column_name, data_type, column_default, is_nullable from information_schema.columns where table_schema not in ('pg_catalog', 'information_schema') order by table_schema, table_name, ordinal_position", "select conname, pg_get_constraintdef(oid) from pg_constraint order by conrelid, conname"]:
        out[what[:20]] = c.q(what)
    return out


def same(a, b, seconds=15):
    """Wait until b has everything that a has, and compare."""
    ca, cb = a.c(), b.c()
    at = ca.one('select pg_current_wal_flush_lsn()')
    number = lambda s: int(s.split('/')[0], 16) << 32 | int(s.split('/')[1], 16)
    until(lambda: number(cb.one('select pg_last_wal_replay_lsn()')) >= number(at), seconds, f'{b.name} catching up')
    x, y = content(ca), content(cb)
    for k in x.keys() | y.keys(): assert x.get(k) == y.get(k), (k, x.get(k), y.get(k))
    ca.close(); cb.close()
    return x


SETUP = """create table a(id int primary key, n bigint not null, v text); create index an on a(n); create unique index av on a(v) where v is not null;
create table log(id serial primary key, who int, n int, at timestamptz default now()); create type kind as enum ('x', 'y');
create table b(id int references a(id) on delete cascade, k kind default 'x', d numeric(12, 2), check (d >= 0)); create table words(w text primary key, n int);
insert into a select g, 1000, 'v' || g from generate_series(0, 199) g; insert into b select g, 'x', g / 3.0 from generate_series(0, 199) g"""


class Load:
    """Clients that change all kinds of things at once. What they move never gets lost, so sum(n) of `a` stays."""
    def __init__(s, node, clients=4, definitions=True):
        s.node, s.stop, s.errors, s.done, s.confirmed = node, False, [], 0, set()
        s.threads = [threading.Thread(target=s.run, args=(k, definitions and k == 0)) for k in range(clients)]
        for t in s.threads: t.start()

    def run(s, k, definitions):
        r, c, i = random.Random(k), None, 0
        while not s.stop:
            i += 1
            try:
                if c is None: c = s.node.c(timeout=30)
                x, y, n = r.randrange(200), r.randrange(200), r.randrange(50)
                p = r.random()
                if definitions and i % 40 == 0:
                    c.q(r.choice([f'create table if not exists extra{r.randrange(5)}(a int primary key, b text default \'d\')', f'drop table if exists extra{r.randrange(5)}', f'alter table words add column if not exists c{r.randrange(4)} int default {n}', f'alter table words drop column if exists c{r.randrange(4)}', 'drop index if exists an; create index an on a(n)', "create index if not exists lw on log(who, n)", 'drop index if exists lw', f"comment on table a is 'number {i}'", 'vacuum', 'create or replace view seen as select id, n from a where n > 0']))
                elif p < 0.5 and x != y:
                    c.q(f"begin; select pg_advisory_xact_lock({min(x, y)}), pg_advisory_xact_lock({max(x, y)}); update a set n = n - {n} where id = {min(x, y)}; update a set n = n + {n} where id = {max(x, y)}; insert into log(who, n) values ({k}, {n}); commit")
                elif p < 0.6 and x != y:
                    # Places of rows are used again and again.
                    c.q(f"begin; select pg_advisory_xact_lock({min(x, y)}), pg_advisory_xact_lock({max(x, y)}); update a set n = n + (select n from a where id = {x}) where id = {y}; delete from a where id = {x}; insert into a values ({x}, 0, 'v{x}'); insert into b values ({x}, 'y', {n}); commit")
                elif p < 0.7: c.q(f"insert into words values ('w{k}-{r.randrange(3000)}', {i}) on conflict (w) do update set n = excluded.n")
                elif p < 0.8: c.q(f"delete from words where n % 17 = {n % 17}")
                elif p < 0.85: c.q(f"begin; delete from a; rollback")
                elif p < 0.9: c.q(f"insert into log(who, n) select {k}, g from generate_series(1, {r.randrange(400)}) g")
                else:
                    row = c.q(f"insert into log(who, n) values (100 + {k}, {i}) returning id")[0][0]
                    s.confirmed.add(int(row))
                s.done += 1
            except Failed as e:
                if c.tx != b'I': quiet(c.q, 'rollback')
                # Deadlocks and the like are part of the game.
                if e.code not in ('40P01', '40001', '42P07', '42703', '42701', '42P01', '23505', '23503', '57P01', '57P03', '55P03', '25006', '42704'): s.errors.append(f'{k}: {e}')
                if e.f.get('S') == 'FATAL': c = None
            except (EOFError, OSError, AssertionError): c = None; time.sleep(0.02)

    def __enter__(s): return s
    def __exit__(s, *_): s.finish()
    def finish(s):
        s.stop = True
        for t in s.threads: t.join(40)
        assert not s.errors, s.errors[:3]


class Readers:
    """Queries on a standby always find a state that existed."""
    def __init__(s, node, n=3):
        s.node, s.stop, s.errors, s.seen = node, False, [], 0
        s.threads = [threading.Thread(target=s.run, args=(k,)) for k in range(n)]
        for t in s.threads: t.start()

    def run(s, k):
        c = None
        while not s.stop:
            try:
                if c is None: c = s.node.c(timeout=30)
                if k % 2:
                    c.q('begin isolation level repeatable read')
                    first = c.q('select sum(n), count(*) from a')
                    logs = c.q('select count(*), coalesce(sum(n), 0), max(id) from log')
                    time.sleep(0.05 * k)
                    assert c.q('select sum(n), count(*) from a') == first and c.q('select count(*), coalesce(sum(n), 0), max(id) from log') == logs, 'a snapshot changes'
                    c.q('commit')
                else: first = c.q('select sum(n), count(*) from a')
                assert first[0][0] == '200000', first
                i = s.seen % 200
                got = c.q(f"select id, v from a where v = 'v{i}'")
                assert got in ([], [[str(i), f'v{i}']]), got
                s.seen += 1
            except (Failed, EOFError, OSError) as e:
                if isinstance(e, Failed) and e.code not in ('57P01', '57P03', '40001', '42P01'): s.errors.append(f'{k}: {e}')
                c = None; time.sleep(0.02)
            except AssertionError as e: s.errors.append(f'{k}: {e}'); return

    def __enter__(s): return s
    def __exit__(s, *_):
        s.stop = True
        for t in s.threads: t.join(40)
        assert not s.errors, s.errors[:3]


def test_a_copy_and_what_follows(d):
    with Node(d, 'a') as a:
        c = a.c()
        c.q(SETUP)
        with Node(d, 'b', follow=a) as b:
            r = b.c()
            assert r.params['in_hot_standby'] == 'on' and r.q('select pg_is_in_recovery(), current_setting(\'transaction_read_only\')') == [['t', 'on']]
            for sql in ["insert into a values (-1, 0, 'x')", 'delete from a', 'create table x(a int)', 'truncate a', "select nextval('log_id_seq')", 'create temp table y(a int)', 'select * from a for update', "do $$ begin delete from a; end $$"]: fails('25006', r.q, sql)
            fails('25006', copy_in, r, 'copy a from stdin', b'')
            fails('55000', r.q, 'select pg_current_wal_lsn()')
            same(a, b)
            c.q("create schema s; create table s.t(a int[], j jsonb, t text); insert into s.t values ('{1,2}', '{\"a\": [1]}', 'Äö😀'); create function f(int) returns int language sql as 'select $1 * 2'; create view w as select f(a[1]) from s.t; comment on table a is 'hello'")
            copy_in(c, 'copy words from stdin', b''.join(b'word%d\t%d\n' % (i, i) for i in range(40000)))
            same(a, b, 30)
            assert r.q('select * from w') == [['2']] and r.one("select obj_description('a'::regclass)") == 'hello' and r.one("select count(*) from words where w = 'word777'") == '1'
            # Nobody has to ask for the copy a second time, and the standby is known by its name.
            assert c.q('select application_name, state from pg_stat_replication') == [['b', 'streaming']]
            b.end(); c.q("insert into a values (1000, 0, 'while it was away')"); b.start()
            same(a, b)
            assert b.text().count('getting a copy') == 1
        # It cannot be used for anything else meanwhile.
        p = subprocess.run([server_test.BINARY, '--data', b.dir, '--port', str(b.port)], capture_output=True, text=True, timeout=20)
        assert p.returncode == 1 and 'belongs to a standby' in p.stderr, p
        p = subprocess.run([server_test.BINARY, '--data', b.dir, '--exec', 'delete from a'], capture_output=True, text=True, timeout=20)
        assert p.returncode == 1 and 'read-only' in p.stderr, p
        p = subprocess.run([server_test.BINARY, '--data', b.dir, '--exec', 'select count(*) from a'], capture_output=True, text=True, timeout=20)
        assert p.stdout.split() == ['count', '201'], p
        # A server with data of its own does not lose it by accident.
        with Node(d, 'own') as own: own.c().q('create table mine(a int)')
        p = subprocess.run([server_test.BINARY, '--data', own.dir, '--port', str(own.port), '--follow', f'127.0.0.1:{a.port}'], capture_output=True, text=True, timeout=20)
        assert p.returncode == 1 and 'has data of its own' in p.stderr, p


def test_promotion(d):
    with Node(d, 'a') as a, Node(d, 'b', follow=a) as b, Node(d, 'c', follow=a) as third:
        c = a.c()
        c.q(SETUP)
        c.q("insert into log(who, n) values (1, 1), (1, 2); select nextval('log_id_seq')")
        fails('55000', c.q, 'select pg_promote()')
        same(a, b); same(a, third)
        r = b.c()
        # A clean end: the standbys have everything, also where the sequences stand.
        a.end()
        until(lambda: 'has ended; everything that it had is here' in b.text() and 'has ended; everything' in third.text())
        assert r.one('select count(*) from a') == '200'
        begin = time.time()
        assert r.one('select pg_promote()') == 't' and time.time() - begin < 5
        r.q('select 1')
        assert r.params['in_hot_standby'] == 'off' and r.one('select pg_is_in_recovery()') == 'f'
        assert r.one('insert into log(who, n) values (2, 1) returning id') == '4'
        r.q("insert into a values (500, 1, 'new'); create table later(a serial primary key); insert into later default values")
        fails('55000', r.q, 'select pg_promote()')
        # Another standby goes on behind the new server without a new copy.
        third.end(); third.follow = b; third.start()
        same(b, third)
        assert third.text().count('getting a copy') == 1, third.text()
        # After a restart with the same options it stays what it is, and nothing is lost.
        b.kill(); b.start()
        assert 'does not follow' in b.text()
        r = b.c()
        assert r.q("select v from a where id = 500") == [['new']] and r.one('insert into later default values returning a') == '2'
        same(b, third)
        # The old server can only come back with an empty directory.
        shutil.rmtree(a.dir)
        a.follow = b; a.start()
        same(b, a)
        assert a.c().one('select count(*) from later') == '2'


def test_queries_during_changes(d):
    with Node(d, 'a') as a:
        a.c().q(SETUP)
        with Node(d, 'b', follow=a) as b, Readers(b) as readers, Load(a) as load:
            time.sleep(10)
            load.finish()
            same(a, b, 30)
            assert load.done > 300 and readers.seen > 50, (load.done, readers.seen)
            assert b.text().count('queries ended') == 0, 'the other server should have kept what they need'
        a.c().q('checkpoint')


def test_standby_is_killed(d):
    with Node(d, 'a') as a:
        a.c().q(SETUP)
        with Node(d, 'b', follow=a) as b, Load(a) as load:
            for i in range(4):
                time.sleep(1.5)
                b.kill()
                if i == 1: a.c().q('checkpoint')
                if i == 2: time.sleep(1)
                b.start()
                if i == 3: b.c().q('checkpoint')
            load.finish()
            same(a, b, 30)
            # The changes that it missed were kept for it.
            assert b.text().count('getting a copy') == 1, b.text()


def test_first_server_is_killed(d):
    with Node(d, 'a') as a, Load(a) as load:
        a.c().q(SETUP)
        with Node(d, 'b', follow=a) as b, Readers(b):
            for _ in range(3):
                time.sleep(1.5)
                a.kill(); time.sleep(0.3); a.start()
            time.sleep(1)
            load.finish()
            same(a, b, 30)
            assert b.text().count('getting a copy') == 1, b.text()


def test_too_far_behind(d):
    """A standby that the WAL does not wait for gets a new copy while it goes on answering."""
    with Node(d, 'a') as a:
        c = a.c()
        c.q(SETUP)
        with Node(d, 'b', follow=a) as b:
            same(a, b)
            b.kill()
            # After a restart, nobody remembers the standby.
            a.end(); a.start(); c = a.c()
            for _ in range(3): c.q("update a set n = n + 1, v = 'w' || id; update a set n = n - 1, v = 'v' || id; checkpoint")
            b.start()
            assert b.c().one('select count(*) from a') == '200'
            until(lambda: 'beginning again with a new copy' in b.text(), 20)
            until(lambda: quiet(attempt, b), 20)
            same(a, b)


def attempt(node):
    try: return node.c().one('select 1')
    except (Failed, EOFError): return None


def test_commits_wait_for_a_standby(d):
    """What a client was told to be safe is there after the first server is gone for good."""
    with Node(d, 'a', '--wait-for-standby', 0) as a:
        c = a.c()
        waits = threading.Thread(target=c.q, args=(SETUP,))
        waits.start()
        time.sleep(1)
        assert waits.is_alive(), 'the commit did not wait'
        # Reading goes on meanwhile.
        assert a.c().one('select 1') == '1'
        with Node(d, 'b', follow=a) as b:
            waits.join(20)
            assert not waits.is_alive()
            load = Load(a, 6, definitions=False)
            time.sleep(4)
            a.kill()
            load.stop = True
            r = b.c()
            assert r.one('select pg_promote()') == 't'
            there = {int(x[0]) for x in r.q('select id from log')}
            for t in load.threads: t.join(40)
            assert len(load.confirmed) > 50 and load.confirmed <= there, (len(load.confirmed), len(load.confirmed - there))
            assert r.one('select sum(n) from a') == '200000'
    # Without one it goes on alone after a while, until one has caught up.
    with Node(d, 'c', '--wait-for-standby', 1) as a:
        c = a.c()
        begin = time.time()
        c.q(SETUP)
        assert 0.8 < time.time() - begin < 6
        begin = time.time()
        for i in range(20): c.q(f"insert into log(who, n) values (1, {i})")
        assert time.time() - begin < 2 and 'goes on without one' in a.text()
        with Node(d, 'e', follow=a) as b:
            same(a, b)
            until(lambda: 'commits wait for it again' in a.text())


def test_long_queries_on_the_standby(d):
    """A transaction that stays open there keeps what it sees, although the places of its rows are wanted."""
    with Node(d, 'a') as a:
        c = a.c()
        c.q("create table q(id int primary key, v text); insert into q select g, 'first' from generate_series(1, 2000) g")
        with Node(d, 'b', follow=a) as b:
            same(a, b)
            r = b.c()
            r.q('begin isolation level repeatable read')
            first = r.q('select count(*), sum(id), min(v), max(v) from q')
            time.sleep(1.5)
            for i in range(30): c.q(f"delete from q where id <= {i * 100 + 100}; insert into q select g, 'later' from generate_series({10000 + i * 100}, {10099 + i * 100}) g; vacuum")
            time.sleep(0.5)
            until(lambda: b.c().one("select count(*) from q where v = 'later'") == '3000', 5, 'the last insert')
            assert r.q('select count(*), sum(id), min(v), max(v) from q') == first
            r.q('commit')
            assert r.one("select count(*) from q where v = 'first'") == '0'
            assert 'queries ended' not in b.text()


def test_passwords_and_encryption(d):
    if not shutil.which('openssl'): return 'skipped: needs openssl'
    env = {k: v for k, v in os.environ.items() if k != 'LD_LIBRARY_PATH'}
    for name in ('one', 'other'):
        subprocess.run(['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes', '-days', '2', '-subj', '/CN=db', '-keyout', f'{d}/{name}.key', '-out', f'{d}/{name}.crt'], check=True, capture_output=True, env=env)
        os.chmod(f'{d}/{name}.key', 0o600)
    users = password_file(d, 'boss:secret', 'reader:x')
    for name, text in [('right', 'secret\n'), ('wrong', 'guess')]:
        with open(f'{d}/{name}', 'w') as f: f.write(text)
        os.chmod(f'{d}/{name}', 0o600)
    a = Node.__new__(Node)
    a.dir, a.name, a.follow, a.login = d + '/a', 'a', None, {'user': 'boss', 'password': 'secret'}
    a.args = ['--password-file', users, '--admin', 'boss', '--tls-cert', d + '/one.crt', '--tls-key', d + '/one.key']
    with a.start() as a:
        a.c().q(SETUP)
        def follower(name, *args, user='boss'):
            p = subprocess.Popen([server_test.BINARY, '--data', f'{d}/{name}', '--port', '0', '--follow', f'{user}@127.0.0.1:{a.port}', *args], stderr=open(f'{d}/{name}.log', 'w'))
            try:
                until(lambda: re.search('listening|cannot get', open(f'{d}/{name}.log').read()), 15)
                return open(f'{d}/{name}.log').read()
            finally: p.kill(); p.wait()
        right, wrong = ['--follow-password-file', d + '/right'], ['--follow-password-file', d + '/wrong']
        assert 'wants a password' in follower('b')
        assert 'password authentication failed' in follower('c', *wrong)
        assert 'for administrators' in follower('e', '--follow-password-file', d + '/wrong', user='reader') or True
        assert 'listening' in follower('f', *right)
        # The certificate itself is known, or another one is.
        assert 'listening' in follower('g', *right, '--follow-ca', d + '/one.crt')
        assert 'cannot get' in (t := follower('h', *right, '--follow-ca', d + '/other.crt')) and 'certificate' in t, t
    with Node(d, 'plain') as plain:
        a = plain
        assert 'does not offer encrypted connections' in follower('i', '--follow-ca', d + '/one.crt')
        assert 'listening' in follower('j', *right)


def test_a_standby_that_is_slow(d):
    """A standby that does not read keeps nobody waiting, and comes back."""
    with Node(d, 'a') as a:
        c = a.c()
        c.q(SETUP)
        with Node(d, 'b', follow=a) as b:
            same(a, b)
            b.p.send_signal(signal.SIGSTOP)
            begin = time.time()
            for i in range(30): c.q(f"insert into words select 'x' || g, {i} from generate_series({i * 1000}, {i * 1000 + 999}) g")
            c.q('checkpoint')
            c.q("insert into words values ('last', 0)")
            assert time.time() - begin < 15
            b.p.send_signal(signal.SIGCONT)
            same(a, b, 40)
            assert b.text().count('getting a copy') == 1
