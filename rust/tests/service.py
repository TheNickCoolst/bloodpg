"""More tests of the server as a whole, for what bench/server_test.py does not know: messages of functions, cursors, LISTEN,
limits, statistics, metrics, a full disk, Unix sockets. checks.py runs them together with the others."""
import os, random, shutil, socket, stat, struct, subprocess, tempfile, threading, time, urllib.error, urllib.request

import server_test
from fuzz import free_port, msg
from server_test import Conn, Failed, Server, fails, password_file


def until(f, seconds=10, what='it'):
    """Wait until f() is true."""
    end = time.time() + seconds
    while True:
        r = f()
        if r: return r
        assert time.time() < end, f'{what} did not happen within {seconds} s'
        time.sleep(0.02)


def http(port, path):
    """Status and text."""
    try:
        with urllib.request.urlopen(f'http://127.0.0.1:{port}{path}', timeout=5) as r: return r.status, r.read().decode()
    except urllib.error.HTTPError as e: return e.code, e.read().decode()


def copy_in(c, sql, data):
    """COPY .. FROM STDIN with this data."""
    c.send(sql)
    while True:
        t, b = c.read()
        if t == b'E':
            e = Failed(b)
            while c.read()[0] != b'Z': pass
            raise e
        if t == b'G': break
    c.s.sendall(msg(b'd', data) + msg(b'c', b''))
    return c.reply()


def copy_out(c, sql):
    c.send(sql)
    out, err = b'', None
    while True:
        t, b = c.read()
        if t == b'd': out += b
        if t == b'E': err = Failed(b)
        if t == b'Z':
            if err: raise err
            return out


def test_messages_of_functions(d):
    with Server() as s:
        c = Conn(s.port)
        # They arrive while the function still runs, and before an error that follows.
        c.send("do $$ begin raise notice 'one'; perform pg_sleep(1.5); raise warning 'two'; raise exception 'three'; end $$")
        begin = time.time()
        t, b = c.read()
        assert t == b'N' and Failed(b).text == 'one' and time.time() - begin < 1, (t, b)
        c.notices.clear()
        fails('P0001', c.reply)
        assert c.notices == ['two']
        c.notices.clear()
        c.q("set client_min_messages = warning")
        c.q("do $$ begin raise notice 'a'; raise warning 'b'; raise info 'c'; end $$; create table if not exists t(a int); create table if not exists t(a int)")
        assert c.notices == ['b', 'c'], c.notices
        fails('22023', c.q, "set client_min_messages = loud")
        c.q('reset client_min_messages')
        # Results that came before a message stay before it.
        c.send("select 1; do $$ begin raise notice 'later'; end $$")
        seen = []
        while seen[-1:] != [b'Z']: seen.append(c.read()[0])
        assert seen.index(b'D') < seen.index(b'N'), seen
        # Messages of triggers during COPY.
        c.notices.clear()
        c.q("create function say() returns trigger language plpgsql as $$ begin raise notice 'row %', new.a; return new; end $$; create trigger x before insert on t for each row execute function say()")
        copy_in(c, 'copy t from stdin', b'1\n2\n')
        assert c.notices == ['row 1', 'row 2'] and c.one('select count(*) from t') == '2'


def test_functions_that_write_everywhere(d):
    with Server() as s:
        c = Conn(s.port)
        c.q("create table t(a int); create function f(x int) returns int language plpgsql as $$ begin insert into t values (x); return x; end $$")
        assert c.q('values (f(1)), (f(2))') == [['1'], ['2']]
        assert copy_out(c, 'copy (select f(3)) to stdout') == b'3\n'
        assert copy_out(c, 'copy (values (f(4))) to stdout') == b'4\n'
        c.q('begin; declare x cursor for select f(5); commit')
        assert c.prepared('values (f(6))') == [['6']]
        assert c.one("select string_agg(a::text, ',' order by a) from t") == '1,2,3,4,5,6'
        # All or nothing.
        fails('22012', c.q, 'values (f(7), 1/(f(0)*0))')
        assert c.one('select max(a) from t') == '6'


def test_cursors(d):
    with Server() as s:
        c = Conn(s.port)
        c.q('create table t as select g a from generate_series(1, 1000) g')
        c.q('begin')
        c.q('declare x scroll cursor for select a from t order by a')
        assert c.q('fetch 3 from x') == [['1'], ['2'], ['3']] and c.q('fetch prior from x') == [['2']]
        assert c.q('fetch last from x') == [['1000']] and c.q('fetch next from x') == [] and c.q('fetch absolute 5 from x') == [['5']]
        c.q('move forward all in x')
        assert c.q('fetch backward 2 from x') == [['1000'], ['999']]
        c.q('commit')
        fails('34000', c.q, 'fetch 1 from x')
        c.q('declare y cursor with hold for select a from t where a > 998')
        assert c.q('fetch all from y') == [['999'], ['1000']]
        c.q('close y')
        fails('34000', c.q, 'close y')
        # A portal that gives some rows at a time, as drivers use it.
        c.q('begin')
        c.s.sendall(msg(b'P', b'\0select a from t order by a\0\0\0') + msg(b'B', b'p\0\0' + b'\0' * 6) + msg(b'E', b'p\0' + struct.pack('>I', 400)) + msg(b'H', b''))
        def some():
            n = 0
            while True:
                t, b = c.read()
                n += t == b'D'
                if t in b'sCE': return n, t
        assert some() == (400, b's')
        c.s.sendall(msg(b'E', b'p\0' + struct.pack('>I', 400)) + msg(b'E', b'p\0' + struct.pack('>I', 400)) + msg(b'S', b''))
        assert some() == (400, b's') and some() == (200, b'C')
        c.reply()
        c.q('commit')


def test_listen(d):
    with Server() as s:
        a, b = Conn(s.port), Conn(s.port)
        a.q('listen news; listen "Other"')
        def note(c):
            t, x = c.read()
            assert t == b'A', (t, x)
            pid, rest = struct.unpack('>i', x[:4])[0], x[4:].split(b'\0')
            return pid, rest[0].decode(), rest[1].decode()
        # Without a statement of its own, the listener hears of it at once.
        b.q("notify news, 'hello'")
        assert note(a) == (b.pid, 'news', 'hello')
        b.q("begin; notify news, 'x'; notify news, 'x'; select pg_notify('Other', 'y')")
        a.s.settimeout(0.3)
        try: raise AssertionError(note(a))
        except TimeoutError: a.s.settimeout(20)
        b.q('commit')
        assert [note(a)[1:], note(a)[1:]] == [('news', 'x'), ('Other', 'y')]
        b.q("begin; notify news, 'never'; rollback")
        a.q('unlisten news')
        b.q("notify news, 'gone'; notify \"Other\", 'still'")
        assert note(a)[1:] == ('Other', 'still')
        # Inside of a transaction they wait for its end.
        a.q('listen news'); a.q('begin; select 1')
        b.q("notify news, 'z'")
        time.sleep(0.2)
        a.s.setblocking(False)
        try: raise AssertionError(a.s.recv(100))
        except BlockingIOError: a.s.setblocking(True)
        a.send('commit')
        seen = []
        while seen[-1:] != [b'Z']: seen.append(a.read()[0])
        assert b'A' in seen


def test_more_time_limits(d):
    with Server() as s:
        c, other = Conn(s.port), Conn(s.port)
        for setting, code, before in [('idle_session_timeout', '57P05', []), ('transaction_timeout', '25P04', ['begin', 'select 1']), ('idle_in_transaction_session_timeout', '25P03', ['begin'])]:
            c = Conn(s.port)
            c.q(f"set {setting} = '300ms'")
            for q in before: c.q(q)
            begin = time.time()
            t, b = c.read()
            assert t == b'E' and Failed(b).code == code and 0.2 < time.time() - begin < 2, (setting, t, b)
            try: raise AssertionError(c.read())
            except (EOFError, ConnectionError): pass
        # A transaction ends in the middle of a statement as well.
        c = Conn(s.port)
        c.q("create table t(a int); set transaction_timeout = '300ms'"); c.q('begin; insert into t values (1)')
        fails('25P04', c.q, 'select pg_sleep(10)')
        assert other.one('select count(*) from t') == '0'
        c = Conn(s.port, options='-c idle_session_timeout=200')
        time.sleep(0.5)
        try: c.q('select 1'); raise AssertionError('the session is still there')
        except (EOFError, ConnectionError, Failed): pass


def test_statistics(d):
    with Server('--password-file', password_file(d, 'boss:1', 'bob:2'), '--admin', 'boss') as s:
        s.login = {'user': 'boss', 'password': '1'}
        c, bob = Conn(s.port, 'boss', '1'), Conn(s.port, 'bob', '2')
        c.q('create table t(id int primary key, v text)')
        for i in range(20): c.q(f"insert into t values ({i}, 'x')")
        for i in range(10): c.prepared('SELECT v FROM t WHERE id = $1', str(i))
        for i in range(7): bob.q(f'select v from t where id = {i}  -- by hand')
        bob.q("select count(*) from t where v <> 'secret'; select 1")
        fails('22012', bob.q, 'select 1/0 from t')
        look = lambda c, text: c.q(f"select usename, calls, rows, query, total_exec_time >= max_exec_time and max_exec_time >= mean_exec_time and mean_exec_time >= min_exec_time and min_exec_time > 0 from pg_stat_statements s join pg_user u on usesysid = userid where query ilike '{text}' order by usename")
        # The same statement counts as one, whether its constants are in the text or come as parameters.
        assert look(c, 'insert into t %') == [['boss', '20', '20', 'insert into t values ($1, $2)', 't']]
        assert [r[:3] for r in look(c, 'select v from t %')] == [['bob', '7', '7'], ['boss', '10', '10']]
        assert look(c, 'select v from t %')[1][3] == 'SELECT v FROM t WHERE id = $1'
        assert [r[1:4] for r in look(c, 'select count(*) from t %')] == [['1', '1', 'select count(*) from t where v <> $1']]
        assert look(c, '%/%') == []
        # Others do not get to see the texts, neither here nor in pg_stat_activity.
        assert bob.one("select count(*) from pg_stat_statements where query like 'insert%'") == '0'
        assert bob.one("select count(*) > 0 from pg_stat_statements where query = '<insufficient privilege>' and queryid is null") == 't'
        assert bob.q("select distinct query from pg_stat_activity where usename = 'boss'") == [['<insufficient privilege>']]
        fails('42501', bob.q, 'select pg_stat_statements_reset()')
        # Connections that are gone count as well.
        bob.close()
        until(lambda: c.one("select count(*) from pg_stat_activity") == '1')
        assert [r[1] for r in look(c, 'select v from t %')] == ['7', '10']
        c.q("select pg_stat_statements_reset(0, 0, (select queryid from pg_stat_statements where query like 'insert into t%'))")
        assert look(c, 'insert into t %') == [] and len(look(c, 'select v from t %')) == 2
        c.q('select pg_stat_statements_reset()')
        assert look(c, 'select v from t %') == []
        assert c.one("select extversion from pg_extension where extname = 'pg_stat_statements'") == '1.11'
        row = c.q("select xact_commit, xact_rollback from pg_stat_database")[0]
        c.q('select 1'); c.q('begin'); c.q('select 1'); c.q('commit'); c.q('begin'); c.q('rollback'); fails('42P01', c.q, 'select * from nothing')
        now = c.q("select xact_commit, xact_rollback from pg_stat_database")[0]
        assert [int(n) - int(r) for n, r in zip(now, row)] == [3, 2], (row, now)


def test_metrics(d):
    port = free_port()
    with Server('--data', d + '/data', '--metrics', port) as s:
        c = Conn(s.port)
        c.q("create table \"a\"\"b\"(x int); insert into \"a\"\"b\" select generate_series(1, 5)"); c.q('begin')
        fails('42P01', Conn(s.port).q, 'select * from nothing')
        status, text = http(port, '/metrics')
        v = dict(l.rsplit(' ', 1) for l in text.splitlines() if not l.startswith('#'))
        assert status == 200 and v['bloodpg_table_rows{schema="public",table="a\\"b"}'] == '5', text
        assert v['bloodpg_connections{state="idle in transaction"}'] == '1' and v['bloodpg_errors_total'] == '1' and float(v['bloodpg_wal_syncs_total']) > 0
        assert float(v['bloodpg_disk_free_bytes']) > 0 and v['bloodpg_halted'] == '0' and float(v['bloodpg_resident_memory_bytes']) > 1e6
        for path, want in [('/healthz', 200), ('/ready', 200), ('/primary', 200), ('/standby', 503), ('/x', 404)]: assert http(port, path)[0] == want, path
        # Clients that say nothing do not keep others out for long.
        slow = [socket.create_connection(('127.0.0.1', port)) for _ in range(30)]
        until(lambda: quiet(http, port, '/healthz') == (200, 'ok\n'), 8)
        for x in slow: x.close()


def quiet(f, *a):
    try: return f(*a)
    except OSError: return None


def test_full_disk(d):
    """A disk without room stops changes, not the server, and nothing is lost."""
    small = ['unshare', '-rm', 'sh', '-c', f'mount -t tmpfs -o size=24m none {d}/small && exec "$@"', 'sh']
    os.mkdir(d + '/small')
    if subprocess.run([*small, 'true'], capture_output=True).returncode: return 'skipped: no file system of its own here'
    port, binary = free_port(), server_test.BINARY
    log = tempfile.TemporaryFile()
    # A helper in the same namespace takes the room and gives it back.
    helper = "while read -r line; do case $line in full) dd if=/dev/zero of=%s/small/fill bs=64k 2>/dev/null; dd if=/dev/zero of=%s/small/fill2 bs=1 2>/dev/null;; free) rm -f %s/small/fill %s/small/fill2;; esac; echo done; done" % ((d,) * 4)
    p = subprocess.Popen([*small, 'sh', '-c', f'"{binary}" --data {d}/small/data --port {port} 2>&1 & pid=$!; {helper}; kill -TERM $pid; wait $pid; "{binary}" --data {d}/small/data --exec "select count(*), sum(length(b)) from t"'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1)
    def tell(what):
        p.stdin.write(what + '\n'); p.stdin.flush()
        while True:
            line = p.stdout.readline()
            assert line, 'the server is gone'
            log.write(line.encode())
            if line == 'done\n': return
    try:
        until(lambda: quiet(socket.create_connection, ('127.0.0.1', port), 1))
        c, w = Conn(port, timeout=60), Conn(port, timeout=60)
        c.q('create table t(a int primary key, b text)')
        for i in range(50): c.q(f"insert into t values ({i}, repeat('x', 1000))")
        tell('full')
        # Small changes still fit into the room that was reserved; at some point one has to wait.
        done, state = [50], []
        def writer():
            try:
                for i in range(50, 5000):
                    w.q(f"insert into t values ({i}, repeat('x', 1000))")
                    done[0] = i + 1
                    if state == ['enough']: return
            except Exception as e: state.append(e)
        t = threading.Thread(target=writer)
        t.start()
        def stuck():
            n = done[0]
            time.sleep(0.5)
            return n == done[0]
        until(stuck, 30, 'a full disk')
        assert not [x for x in state if isinstance(x, Exception)], state
        at = done[0]
        # Reading goes on, and who begins a change now learns at once what is wrong.
        assert int(c.one('select count(*) from t')) == at
        e = fails('53100', c.q, 'insert into t values (-1)')
        assert 'no restart' in e.f['H']
        fails('53100', c.q, 'create table u(a int)')
        state.append('enough')
        tell('free')
        t.join(20)
        assert not t.is_alive() and state == ['enough'] and done[0] == at + 1, (state, at, done)
        c.q("insert into t values (-1, 'y')")
        assert int(c.one('select count(*) from t')) == at + 2
        # Giving up while there is no room: the server still ends, and the next start has everything that was confirmed.
        tell('full')
        state.clear(); done[0] = 5000
        def one():
            try:
                for i in range(6000, 9000): w.q(f"insert into t values ({i}, repeat('x', 1000))"); done[0] = i + 1
            except (Failed, EOFError, OSError) as e: state.append(e)
        t = threading.Thread(target=one)
        t.start()
        until(stuck, 30, 'a full disk')
        n = int(c.one('select count(*) from t'))
        p.stdin.write('free\n'); p.stdin.flush()
        t.join(20)
        p.stdin.close()
        out = p.stdout.read()
        log.write(out.encode())
        assert p.wait(60) == 0, out
        assert int(out.split('\n')[-2].split('\t')[0]) >= n, out
    except BaseException:
        p.kill()
        log.seek(0)
        print(log.read().decode()[-3000:])
        raise


def test_shutdown_with_a_full_disk(d):
    """Commits that wait for room end when the server has to."""
    small = ['unshare', '-rm', 'sh', '-c', f'mount -t tmpfs -o size=16m none {d}/small && exec "$@"', 'sh']
    os.mkdir(d + '/small')
    if subprocess.run([*small, 'true'], capture_output=True).returncode: return 'skipped: no file system of its own here'
    port = free_port()
    p = subprocess.Popen([*small, 'sh', '-c', f'"{server_test.BINARY}" --data {d}/small/data --port {port} 2>&1; rm -f {d}/small/fill; "{server_test.BINARY}" --data {d}/small/data --exec "select count(*) from t"'], stdout=subprocess.PIPE, text=True)
    until(lambda: quiet(socket.create_connection, ('127.0.0.1', port), 1))
    c = Conn(port, timeout=60)
    c.q("create table t(a int, b text)")
    n, got = [0], []
    def fill():
        w = Conn(port, timeout=60)
        try:
            while True: w.q("insert into t select g, repeat('y', 1000) from generate_series(1, 200) g"); n[0] += 200
        except (Failed, EOFError, OSError) as e: got.append(e)
    t = threading.Thread(target=fill)
    t.start()
    until(lambda: isinstance(attempt(c.q, 'insert into t values (0)'), Failed), 30)
    begin = time.time()
    c.send('shutdown')
    out = p.communicate(timeout=60)[0]
    t.join(10)
    assert got and time.time() - begin < 30 and int(out.split('\n')[-2]) >= n[0], (out, n, got)


def attempt(f, *a):
    try: return f(*a)
    except Failed as e: return e


def test_unix_socket(d):
    run = d + '/run'
    os.mkdir(run)
    def unix(port):
        s = socket.socket(socket.AF_UNIX)
        s.connect(f'{run}/.s.PGSQL.{port}')
        return s
    with Server('--socket-dir', run) as s:
        path = f'{run}/.s.PGSQL.{s.port}'
        # Without passwords only the user of the server gets in.
        # It comes right after the port.
        until(lambda: os.path.exists(path))
        assert stat.S_IMODE(os.stat(path).st_mode) == 0o700, oct(os.stat(path).st_mode)
        def swap(tcp):
            tcp.close()
            return unix(s.port)
        c = Conn(s.port, wrap=swap)
        assert c.s.family == socket.AF_UNIX and c.one('select 1') == '1'
        assert len(c.q("select g, repeat('x', 100) from generate_series(1, 50000) g")) == 50000
        for i in range(3000): assert c.one(f'select {i}') == str(i)
        # Cancelling works there as well.
        c.send('select pg_sleep(20)')
        time.sleep(0.2)
        k = unix(s.port)
        k.sendall(struct.pack('>IIii', 16, 80877102, c.pid, c.secret))
        fails('57014', c.reply)
    assert not os.path.exists(path)
    # What a server left behind that was killed does not keep the next one from starting.
    s = Server('--socket-dir', run)
    s.p.kill(); s.p.wait()
    assert os.path.exists(f'{run}/.s.PGSQL.{s.port}')
    p = subprocess.Popen([server_test.BINARY, '--port', str(s.port), '--socket-dir', run], stderr=subprocess.DEVNULL)
    until(lambda: quiet(unix, s.port))
    p.terminate()
    assert p.wait(20) == 0


def test_readers_during_changes_of_definitions(d):
    """Whoever changes a definition in a transaction keeps nobody from reading what was there before."""
    with Server('--data', d + '/data') as s:
        a, b = Conn(s.port), Conn(s.port)
        a.q('create table t(a int primary key, b int); insert into t select g, g from generate_series(1, 1000) g; create table gone(x int)')
        a.q("begin; alter table t add column c text default 'new'; drop table gone; alter table t alter column b type text using 'v' || b; create table fresh(x int); update t set c = 'changed' where a = 1")
        begin = time.time()
        assert b.q('select * from t where a = 1') == [['1', '1']] and b.one('select count(*) from gone') == '0'
        fails('42P01', b.q, 'select * from fresh')
        assert time.time() - begin < 1
        assert a.q('select * from t where a = 1') == [['1', 'v1', 'changed']]
        # Writing has to wait for the end.
        b.q("set lock_timeout = '200ms'")
        fails('55P03', b.q, 'update t set b = 0 where a = 2')
        a.q('rollback')
        assert b.q('select * from t where a = 1') == [['1', '1']]
        b.q('update t set b = 0 where a = 2')
        a.q("begin; alter table t rename column b to z; alter table t add check (z >= 0)")
        b.q('begin isolation level repeatable read; select 1')
        old = b.one('select sum(b) from t')
        a.q('commit')
        fails('42703', a.q, 'select b from t')
        assert a.one('select sum(z) from t') == old
        b.q('commit')
        fails('23514', b.q, 'update t set z = -1 where a = 3')


def test_definitions_at_the_same_time(d):
    """Two transactions change definitions: nothing may use something that the other one has dropped, and no change gets lost."""
    with Server('--data', d + '/data') as s:
        a, b = Conn(s.port), Conn(s.port)
        make = "create type mood as enum ('sad', 'ok'); create function twice(a int) returns int language sql immutable as 'select a * 2'"
        clean = 'drop table if exists x; drop type if exists mood, other; drop function if exists twice(int), other(int)'
        uses = {'type': 'create table x(m mood)', 'function': 'create table x(a int check (twice(a) > 2))'}
        for what, name in (('type', 'mood'), ('function', 'twice(int)')):
            for change in (f'drop {what} {name}', f'alter {what} {name} rename to other'):
                # Whoever is second notices it, in either order.
                a.q(make)
                a.q('begin; ' + uses[what]); b.q(change)
                fails('40001', a.q, 'commit')
                fails('42P01', a.q, 'select * from x')
                a.q(clean + '; ' + make)
                b.q('begin; ' + change); a.q(uses[what])
                fails('40001', b.q, 'commit')
                a.q(clean)
        # A schema goes, and something new comes into it.
        for new in ('create table s.x(a int)', "create type s.x as enum ('a')", "create function s.x() returns int language sql as 'select 1'", 'create view s.x as select 1'):
            a.q('create schema s; create table s.old(a int)')
            a.q('begin; ' + new); b.q('drop schema s cascade')
            fails('40001', a.q, 'commit')
            a.q('create schema s')
            b.q('begin; drop schema s cascade'); a.q(new)
            fails('40001', b.q, 'commit')
            b.q('drop schema s cascade')
            assert b.q("select nspname from pg_namespace where nspname = 's'") == []
        # Many at once: each has columns, functions and indexes of its own on a table of everybody.
        a.q('create table t(a int); insert into t select generate_series(1, 100)')
        end, kept, wrong = time.time() + 2, [], []
        def work(n):
            r, c = random.Random(n), Conn(s.port)
            try:
                for i in range(10 ** 6):
                    if time.time() > end: break
                    col, fn = f'c{n}_{i}', f'f{n}_{i}'
                    c.q(f"begin; create function {fn}(a int) returns int language sql immutable as 'select a + {i}'; savepoint s")
                    c.q(f'alter table t add column {col} int; create index {col}_i on t({fn}(a)); savepoint s2; alter table t add constraint {col}_c check ({fn}(a) > 0)')
                    if r.random() < 0.3: c.q('rollback to s2')
                    if r.random() < 0.3: c.q(f'alter function {fn}(int) rename to {fn}r')
                    if r.random() < 0.2: c.q('rollback'); continue
                    c.q('commit'); kept.append(col)
                    if r.random() < 0.3:
                        c.q(f'alter table t drop column {col}; drop function if exists {fn}(int) cascade; drop function if exists {fn}r(int) cascade')
                        kept.remove(col)
            except Exception as e: wrong.append(repr(e)[:300])
            c.close()
        ts = [threading.Thread(target=work, args=(n,)) for n in range(8)]
        for t in ts: t.start()
        for t in ts: t.join()
        assert not wrong, wrong[:3]
        def check(c):
            have = lambda sql: sorted(r[0] for r in c.q(sql))
            assert have("select column_name from information_schema.columns where table_name = 't'") == sorted(['a'] + kept)
            assert have("select indexname from pg_indexes where tablename = 't'") == sorted(k + '_i' for k in kept)
            assert c.q('select count(*), sum(a) from t') == [['100', '5050']]
        check(a)
        assert len(kept) > 10, kept
    with Server('--data', d + '/data') as s:
        check(Conn(s.port))
        Conn(s.port).q('insert into t(a) values (1)')
        assert 'can only be read' not in s.text()
        return f'ok, {len(kept)} changes'


def test_server_side_statements(d):
    """PREPARE in SQL and in the protocol, and what ends them."""
    with Server() as s:
        c = Conn(s.port)
        c.q('create table t(a int, b text); prepare p(int, text) as insert into t values ($1, $2) returning a')
        assert c.q("execute p(1, 'x')") == [['1']] and c.q("execute p(1 + 1, 'y')") == [['2']]
        fails('42P05', c.q, 'prepare p as select 1')
        assert c.q("select name, parameter_types from pg_prepared_statements") == [['p', '{integer,text}']]
        c.q('deallocate p')
        fails('26000', c.q, "execute p(1, 'x')")
        c.s.sendall(msg(b'P', b'q\0select count(*) from t\0\0\0') + msg(b'S', b''))
        c.reply()
        run = lambda: (c.s.sendall(msg(b'B', b'\0q\0' + b'\0' * 6) + msg(b'E', b'\0' * 5) + msg(b'S', b'')), c.reply())[1]
        assert run() == [['2']]
        c.q("insert into t values (3, 'z'); alter table t add column c int")
        assert run() == [['3']]
        c.q('drop table t; create table t(x text)')
        assert run() == [['0']]
        c.q('discard all')
        fails('26000', run)


def test_schemas_of_tenants(d):
    """The same statements with different search paths, as short ones and as prepared ones, never reach a table of somebody else."""
    with Server('--data', d + '/db') as s:
        c, n = Conn(s.port), 12
        c.q('create table account(id int primary key, name text, hits int default 0)')
        c.q("insert into account values (1, 'public'), (2, 'public too')")
        for i in range(n):
            c.q(f"create schema t{i}; create table t{i}.account(id int primary key, name text, hits int default {i}); insert into t{i}.account values (1, 'tenant {i}')")
        cs = []
        for i in range(n):
            x = Conn(s.port)
            x.q(f'set search_path = t{i}')
            cs.append(x)
        for _ in range(5):
            for i, x in enumerate(cs):
                assert x.q('select name from account where id = 1') == [[f'tenant {i}']]
                assert x.prepared('select name from account where id = $1', '1') == [[f'tenant {i}']]
                assert x.q('select name from account where id = 2') == []
                x.q('update account set hits = hits + 1 where id = 1')
            assert c.q('select name from account where id = 1') == [['public']]
            c.q('update account set hits = hits + 1 where id = 1')
        for i, x in enumerate(cs):
            x.q("insert into account(id, name) values (3, 'new')")
            assert x.q('select id, name, hits from account order by id') == [['1', f'tenant {i}', str(i + 5)], ['3', 'new', str(i)]]
        assert c.q('select id, hits from account order by id') == [['1', '5'], ['2', '0']]
        # One session goes from schema to schema, also with a statement that it has prepared.
        c.q("prepare one(int) as select name from account where id = $1")
        c.s.sendall(msg(b'P', b'kept\0select name from account where id = $1\0\0\0') + msg(b'S', b''))
        while c.read()[0] != b'Z': pass
        def kept():
            c.s.sendall(msg(b'B', b'\0kept\0' + struct.pack('>HHi', 0, 1, 1) + b'1' + struct.pack('>H', 0)) + msg(b'E', b'\0' + b'\0' * 4) + msg(b'S', b''))
            rows = []
            while True:
                t, b = c.read()
                if t == b'E': raise Failed(b)
                if t == b'D': rows.append(b[6:].decode())
                if t == b'Z': return rows
        for path, want in [('public', 'public'), ('t3', 'tenant 3'), ('t4, public', 'tenant 4'), ('nothing, t5', 'tenant 5'), ('public, t5', 'public'), ('"$user", public', 'public')]:
            c.q(f'set search_path = {path}')
            for _ in range(3): assert (c.one('select name from account where id = 1'), kept(), c.one('execute one(1)')) == (want, [want], want), path
        # A schema with the name of the user comes first, as soon as it is there.
        c.q("create schema postgres; create table postgres.account(id int, name text); insert into postgres.account values (1, 'mine')")
        for _ in range(3): assert (c.one('select name from account where id = 1'), kept()) == ('mine', ['mine'])
        c.q('create table made_here(a int)')
        assert c.one("select schemaname from pg_tables where tablename = 'made_here'") == 'postgres'
        c.q('drop schema postgres cascade')
        for _ in range(3): assert (c.one('select name from account where id = 1'), kept()) == ('public', ['public'])
        # A temporary table hides the others.
        c.q("create temp table account(id int, name text); insert into account values (1, 'temporary')")
        for _ in range(3): assert (c.one('select name from account where id = 1'), kept()) == ('temporary', ['temporary'])
        c.q('drop table account')
        for _ in range(3): assert (c.one('select name from account where id = 1'), kept()) == ('public', ['public'])
        # Another number of columns, or other types, is an error for a statement that is prepared already.
        c.q('create schema other; create table other.account(id int, name int); insert into other.account values (1, 77); set search_path = other')
        assert c.one('select name from account where id = 1') == '77'
