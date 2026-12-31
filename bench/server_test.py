#!/usr/bin/env python3
"""Tests of the server as a whole: logins, limits, cancelling, timeouts, backups, shutdown.

  server_test.py [-k TEXT] BINARY

Every test starts servers of its own on free ports; they run in parallel. Needs only Python.
"""
import argparse, base64, hashlib, hmac, os, shutil, signal, socket, stat, struct, subprocess, sys, tempfile, time, traceback
from concurrent.futures import ThreadPoolExecutor
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fuzz import free_port, msg

BINARY = ''


class Failed(Exception):
    """An ErrorResponse: severity, code, message."""
    def __init__(s, body):
        s.f = {x[:1].decode(): x[1:].decode('utf8', 'replace') for x in body.split(b'\0') if x}
        s.code, s.text = s.f.get('C'), s.f.get('M')
        super().__init__(f"{s.f.get('S')} {s.code} {s.text}")


class Conn:
    """A small client that shows what is on the wire."""
    all = []
    def __init__(s, port, user='postgres', password=None, timeout=20, version=196608, wrap=None, nonce=None, **params):
        s.port, s.s, s.buf, s.tx, s.params, s.notices = port, socket.create_connection(('127.0.0.1', port), timeout=timeout), b'', b'I', {}, []
        s.pid = s.secret = 0
        Conn.all.append(s)
        if wrap: s.s = wrap(s.s)
        body = b''.join(k.encode() + b'\0' + v.encode() + b'\0' for k, v in {'user': user, **params}.items()) + b'\0'
        s.s.sendall(struct.pack('>II', len(body) + 8, version) + body)
        while True:
            t, b = s.read()
            if t == b'E': raise Failed(b)
            if t == b'Z': s.tx = b; return
            if t == b'K': s.pid, s.secret = struct.unpack('>ii', b)
            if t == b'S': k, v = b.split(b'\0')[:2]; s.params[k.decode()] = v.decode()
            if t == b'R':
                kind = struct.unpack('>I', b[:4])[0]
                if kind == 10:
                    if password is None: raise Failed(b'SFATAL\0C28000\0Mpassword wanted\0')
                    mine = base64.b64encode(os.urandom(18)).decode()
                    bare = f'n=,r={mine}'
                    data = ('n,,' + bare).encode()
                    s.s.sendall(msg(b'p', b'SCRAM-SHA-256\0' + struct.pack('>I', len(data)) + data))
                elif kind == 11:
                    first = b[4:].decode()
                    a = dict(x.split('=', 1) for x in first.split(','))
                    assert a['r'].startswith(mine) and len(a['r']) > len(mine)
                    salted = hashlib.pbkdf2_hmac('sha256', password.encode(), base64.b64decode(a['s']), int(a['i']))
                    key = hmac.digest(salted, b'Client Key', 'sha256')
                    final = f"c=biws,r={nonce or a['r']}"
                    auth = f'{bare},{first},{final}'.encode()
                    sig = hmac.digest(hashlib.sha256(key).digest(), auth, 'sha256')
                    s.expect = base64.b64encode(hmac.digest(hmac.digest(salted, b'Server Key', 'sha256'), auth, 'sha256')).decode()
                    s.s.sendall(msg(b'p', f"{final},p={base64.b64encode(bytes(x ^ y for x, y in zip(key, sig))).decode()}".encode()))
                elif kind == 12: assert b[4:].decode() == 'v=' + s.expect, 'the server does not prove that it knows the password'

    def read(s):
        while len(s.buf) < 5 or len(s.buf) < struct.unpack_from('>I', s.buf, 1)[0] + 1:
            got = s.s.recv(1 << 20)
            if not got: raise EOFError
            s.buf += got
        n = struct.unpack_from('>I', s.buf, 1)[0] + 1
        t, b, s.buf = s.buf[:1], s.buf[5:n], s.buf[n:]
        return t, b

    def reply(s):
        """Rows as text up to ReadyForQuery."""
        rows, err = [], None
        while True:
            t, b = s.read()
            if t == b'E':
                err = Failed(b)
                if err.f['S'] == 'FATAL': raise err
            if t == b'N': s.notices.append(Failed(b).text)
            if t == b'D':
                at, row = 2, []
                for _ in range(struct.unpack_from('>H', b)[0]):
                    n = struct.unpack_from('>i', b, at)[0]
                    at += 4
                    row.append(None if n < 0 else b[at:at + n].decode())
                    at += max(n, 0)
                rows.append(row)
            if t == b'Z':
                s.tx = b
                if err: raise err
                return rows

    def send(s, sql): s.s.sendall(msg(b'Q', sql.encode() + b'\0'))
    def q(s, sql): s.send(sql); return s.reply()
    def one(s, sql): return s.q(sql)[0][0]
    def prepared(s, sql, *params):
        s.s.sendall(msg(b'P', b'\0' + sql.encode() + b'\0\0\0') + msg(b'B', b'\0\0\0\0' + struct.pack('>H', len(params)) + b''.join(struct.pack('>I', len(p)) + p for p in (x.encode() for x in params)) + b'\0\0') + msg(b'E', b'\0\0\0\0\0') + msg(b'S', b''))
        return s.reply()
    def close(s): s.s.close()


def fails(code, f, *a, **k):
    try: f(*a, **k)
    except Failed as e:
        assert e.code == code, f'{code} expected, got {e}'
        return e
    raise AssertionError(f'{code} expected, but it worked')


class Server:
    def __init__(s, *args, wait=True):
        s.port, s.log = free_port(), tempfile.TemporaryFile()
        s.p = subprocess.Popen([BINARY, '--port', str(s.port), *map(str, args)], stdin=subprocess.DEVNULL, stdout=s.log, stderr=s.log)
        end = time.time() + 15
        while wait:
            try: socket.create_connection(('127.0.0.1', s.port), timeout=1).close(); return
            except OSError:
                assert s.p.poll() is None and time.time() < end, 'the server does not start: ' + s.text()
                time.sleep(0.01)
    def text(s): s.log.seek(0); return s.log.read().decode('utf8', 'replace')
    def stop(s, **k):
        """Seconds it took."""
        t = time.time()
        while s.p.poll() is None and time.time() < t + 5:
            try: Conn(s.port, **k).send('shutdown'); break
            except (OSError, EOFError, Failed): time.sleep(0.05)
        s.p.wait(timeout=20)
        return time.time() - t
    def __enter__(s): return s
    def __exit__(s, kind, *_):
        for c in Conn.all:
            if c.port == s.port: c.close()
        if s.p.poll() is None: s.stop(**getattr(s, 'login', {}))
        if kind: print(s.text(), file=sys.stderr)


def tool(*args, data=None): return subprocess.run([BINARY, *map(str, args)], input=data, capture_output=True, text=True, timeout=60)


def password_file(d, *lines, mode=0o600):
    p = f'{d}/users'
    with open(p, 'w') as f: f.write('\n'.join(lines) + '\n')
    os.chmod(p, mode)
    return p


def test_login(d):
    line = tool('--hash-password', 'carol', data='pa:ss wörd\n').stdout.strip()
    assert line.startswith('carol:SCRAM-SHA-256$4096:') and 'wörd' not in line, line
    f = password_file(d, '# people', '', 'alice:secret', "bob:with:colon and 'quote", line)
    with Server('--password-file', f, '--host', '127.0.0.1') as s:
        s.login = {'user': 'alice', 'password': 'secret'}
        for user, password in [('alice', 'secret'), ('bob', "with:colon and 'quote"), ('carol', 'pa:ss wörd')]:
            c = Conn(s.port, user, password)
            assert c.one('select current_user') == user and c.params['session_authorization'] == user
            c.close()
        for user, password in [('alice', 'Secret'), ('alice', ''), ('nobody', 'secret'), ('', 'secret'), ('carol', line.split(':', 1)[1])]:
            t = time.time()
            e = fails('28P01', Conn, s.port, user, password)
            assert e.f['S'] == 'FATAL' and time.time() - t >= 0.4
        # The salt of an unknown name is stable, or it would give away that the name does not exist.
        def salt(user):
            c = socket.create_connection(('127.0.0.1', s.port))
            body = b'user\0' + user + b'\0\0'
            c.sendall(struct.pack('>II', len(body) + 8, 196608) + body)
            c.recv(100)
            c.sendall(msg(b'p', b'SCRAM-SHA-256\0' + struct.pack('>I', 9) + b'n,,n=,r=x'))
            return [x for x in c.recv(1000).split(b',') if x.startswith(b's=')][0]
        assert salt(b'nobody') == salt(b'nobody') != salt(b'nobody2') and salt(b'alice') == salt(b'alice')
        fails('08P01', Conn, s.port, 'alice', 'secret', nonce='x')
        # Not a single statement without a login.
        c = socket.create_connection(('127.0.0.1', s.port), timeout=5)
        c.sendall(struct.pack('>II', 20, 196608) + b'user\0alice\0\0' + msg(b'Q', b'create table hacked(a int)\0'))
        got = b''
        try:
            while x := c.recv(1000): got += x
        except OSError: pass
        assert got[:1] == b'R' and b'CREATE' not in got and b'Z\0\0\0\5' not in got, got
        assert Conn(s.port, 'alice', 'secret').q("select 1 from pg_tables where tablename='hacked'") == []


def test_password_file_is_checked(d):
    for lines, mode, want in [(['a:b'], 0o644, 'chmod 600'), (['nonsense'], 0o600, 'line 1'), (['# only a comment'], 0o600, 'no users'), (['a:b', 'a:c'], 0o600, 'line 2'), (['a:SCRAM-SHA-256$x'], 0o600, 'damaged')]:
        r = tool('--port', free_port(), '--password-file', password_file(d, *lines, mode=mode))
        assert r.returncode == 1 and want in r.stderr, (want, r)
    r = tool('--port', free_port(), '--password-file', d + '/nothing')
    assert r.returncode == 1 and 'cannot read' in r.stderr


def test_open_door_needs_trust(d):
    r = tool('--host', '0.0.0.0', '--port', free_port())
    assert r.returncode == 1 and '--password-file' in r.stderr, r
    with Server('--host', '0.0.0.0', '--trust') as s: assert Conn(s.port).one('select 1') == '1'


def test_options(d):
    for args, want in [(['--port', '70000'], 'not a port'), (['--port', 'x'], 'not a port'), (['--port'], 'needs a value'), (['--host', '1.2.3'], 'IPv4'), (['--host', '1.2.3.256'], 'IPv4'), (['--sync', 'maybe'], 'on or off'), (['--nonsense'], 'unknown option'),
                       (['--max-connections', '0'], '1 to'), (['--memory-limit', '12'], 'size'), (['--log-slow', 'x'], 'milliseconds')]:
        r = tool(*args)
        assert r.returncode == 2 and want in r.stderr, (args, r)
    r = tool('--host', '203.0.113.9', '--trust', '--port', free_port())
    assert r.returncode == 1 and 'cannot listen' in r.stderr, r
    assert tool('--version').stdout.startswith('bloodpg ')


def test_start_messages(d):
    with Server() as s:
        assert fails('0A000', Conn, s.port, version=131072).text.startswith('unsupported frontend protocol 2.0')
        assert Conn(s.port, version=196610).one('select 1') == '1'
        c = Conn(s.port, options='-c statement_timeout=5s --lock-timeout=7s', application_name='app x')
        assert [c.one('show ' + x) for x in ('statement_timeout', 'lock_timeout', 'application_name')] == ['5s', '7s', 'app x']
        fails('22023', Conn, s.port, options='-c statement_timeout=nonsense')
        fails('0A000', Conn, s.port, replication='true')
        for code in (80877103, 80877104):
            r = socket.create_connection(('127.0.0.1', s.port), timeout=5)
            r.sendall(struct.pack('>II', 8, code))
            assert r.recv(1) == b'N'
        assert len({(c := Conn(s.port)).secret for _ in range(5)}) == 5


def test_cancel(d):
    with Server() as s:
        c, other = Conn(s.port), Conn(s.port)
        c.q('create table t(a int); insert into t select g from generate_series(1,20000) g')
        slow = 'select count(*) from t x, t y where x.a * y.a % 7 = 8'
        def cancel(pid, secret):
            r = socket.create_connection(('127.0.0.1', s.port), timeout=5)
            r.sendall(struct.pack('>IIii', 16, 80877102, pid, secret))
            assert r.recv(1) == b''
        c.send(slow)
        time.sleep(0.3)
        t = time.time()
        cancel(c.pid, c.secret ^ 1)
        cancel(c.pid, c.secret)
        e = fails('57014', c.reply)
        assert time.time() - t < 1 and 'user request' in e.text
        # Late requests do not hit the next statement.
        cancel(c.pid, c.secret)
        for _ in range(50): assert c.one('select 1') == '1'
        for sql in [slow, 'select count(*) from generate_series(1, 9000000000000000000)', 'select (select count(*) from t y where y.a <> x.a and y.a % 5 = 9) from t x', 'update t set a = (select count(*) from t y where y.a <> t.a and y.a % 5 = 9)', 'insert into t select x.a from t x, t y where x.a * y.a % 7 = 8']:
            c.send(sql)
            time.sleep(0.3)
            assert other.one(f'select pg_cancel_backend({c.pid})') == 't'
            t = time.time()
            fails('57014', c.reply)
            assert time.time() - t < 2, (sql, time.time() - t)
        assert c.one('select count(*) from t') == '20000' and c.one('select sum(a) from t') == '200010000'
        assert other.one('select pg_cancel_backend(1)') == 'f'
        c.q('begin')
        assert other.one(f'select pg_terminate_backend({c.pid})') == 't'
        fails('57P01', c.reply)


def test_timeouts(d):
    with Server() as s:
        c, o = Conn(s.port), Conn(s.port)
        c.q("create table t(a int primary key, b int); insert into t select g,0 from generate_series(1,20000) g; set statement_timeout = '300ms'")
        t = time.time()
        assert 'statement timeout' in fails('57014', c.q, 'select count(*) from t x, t y where x.a * y.a % 7 = 8').text
        assert 0.25 < time.time() - t < 1.5, time.time() - t
        assert c.one('select count(*) from t') == '20000'
        fails('22023', c.q, "set statement_timeout = 'soon'")
        c.q('set statement_timeout = 0; set lock_timeout = 200')
        o.q('begin; update t set b=1 where a=5')
        t = time.time()
        fails('55P03', c.q, 'update t set b=2 where a=5')
        assert time.time() - t < 1.5
        o.q('commit')
        c.q("set idle_in_transaction_session_timeout='300ms'; begin; update t set b=3 where a=6")
        fails('25P03', c.reply)
        # Its row is free again.
        o.q("set lock_timeout='2s'; update t set b=4 where a=6")
        assert o.one('select b from t where a=6') == '4'


def test_settings_end_with_their_transaction(d):
    with Server() as s:
        c = Conn(s.port)
        c.q("set statement_timeout='9s'; begin; set local statement_timeout='1s'")
        assert c.one('show statement_timeout') == '1s'
        c.q('commit')
        assert c.one('show statement_timeout') == '9s'
        c.q("begin; set statement_timeout='2s'; set application_name='x'; rollback")
        assert c.one('show statement_timeout') == '9s' and c.one('show application_name') == ''
        c.q("begin; set statement_timeout='2s'; commit")
        assert c.one('show statement_timeout') == '2s'
        c.q("begin; select set_config('statement_timeout','3s',true); commit")
        assert c.one('show statement_timeout') == '2s'
        c.q('discard all')
        assert c.one('show statement_timeout') == '0'
        fails('42704', c.q, 'show nonsense')
        c.q('set local statement_timeout=5')
        assert c.notices and c.one('show statement_timeout') == '0'


def test_nothing_is_ignored_silently(d):
    with Server() as s:
        c = Conn(s.port)
        c.q('create table t(a int)')
        for sql in ['lock table t in exclusive mode', 'prepare x as select 1', 'listen x', 'declare c cursor for select 1']: fails('0A000', c.q, sql)
        fails('42P02', c.q, 'select $1')
        fails('08P01', c.prepared, 'select $1::int')
        assert c.prepared('select $1::int + $2::int', '1', '2') == [['3']]
        fails('0A000', c.prepared, 'copy t from stdin')
        c.q('grant all on t to public')
        assert 'no effect' in c.notices[-1]


def test_connection_limit(d):
    with Server('--max-connections', 20) as s:
        cs = [Conn(s.port) for _ in range(20)]
        e = fails('53300', Conn, s.port)
        assert e.f['S'] == 'FATAL'
        # A statement can still be cancelled, and a place that becomes free can be used.
        cs[0].send('select count(*) from generate_series(1, 9000000000000000000)')
        time.sleep(0.2)
        r = socket.create_connection(('127.0.0.1', s.port), timeout=5)
        r.sendall(struct.pack('>IIii', 16, 80877102, cs[0].pid, cs[0].secret))
        fails('57014', cs[0].reply)
        cs.pop().close()
        end = time.time() + 5
        while True:
            try: cs.append(Conn(s.port)); break
            except Failed: assert time.time() < end; time.sleep(0.02)
        assert all(c.one('select 1') == '1' for c in cs)
        # Half-open connections do not take the server down.
        junk = [socket.create_connection(('127.0.0.1', s.port), timeout=5) for _ in range(200)]
        for j in junk: j.close()
        time.sleep(0.2)
        assert cs[0].one('select 1') == '1'


def test_more_connections_than_threads(d):
    """What the server announces, it also serves (on few processors it announces less than it was asked for)."""
    s = Server('--max-connections', 900, wait=False)
    with s:
        end = time.time() + 15
        while 'listening' not in s.text(): assert time.time() < end; time.sleep(0.02)
        most = int(s.text().split('up to ')[1].split()[0])
        cs = [Conn(s.port) for _ in range(most)]
        fails('53300', Conn, s.port)
        assert all(c.one('select 1') == '1' for c in cs[:: max(1, most // 50)]) and cs[-1].one('select 1') == '1'
        for c in cs: c.close()


def test_rights(d):
    f = password_file(d, 'boss:b', 'app:a', 'viewer:v')
    for args, want in [(['--admin', 'typo'], 'typo'), (['--read-only', 'nobody'], 'nobody')]:
        r = tool('--port', free_port(), '--password-file', f, *args)
        assert r.returncode == 1 and want in r.stderr, r
    assert tool('--admin', 'boss').returncode == 2 and tool('--password-file', f, '--admin', 'x', '--read-only', 'x').returncode == 2
    with Server('--password-file', f, '--admin', 'boss', '--read-only', 'viewer', '--backup-dir', d + '/b', '--allow-server-files', '--data', d + '/db') as s:
        s.login = {'user': 'boss', 'password': 'b'}
        boss, app, viewer = Conn(s.port, 'boss', 'b'), Conn(s.port, 'app', 'a'), Conn(s.port, 'viewer', 'v')
        assert boss.params['is_superuser'] == 'on' and app.params['is_superuser'] == 'off'
        app.q('create table t(id serial primary key, a int); insert into t(a) values (1), (2)')
        for c in (app, viewer):
            for q in ('shutdown', 'backup', 'checkpoint', f'select pg_terminate_backend({boss.pid})', f'select pg_cancel_backend({boss.pid})', f"copy t to '{d}/x'"): fails('42501', c.q, q)
        assert viewer.one('select sum(a) from t') == '3' and viewer.one('show transaction_read_only') == 'on'
        writes = ['insert into t(a) values (3)', 'update t set a = 5 where id = 1', 'update t set a = a + 1 where id = 1', 'delete from t', 'truncate t', 'drop table t', 'create table u(a int)', 'create index i on t(a)', 'alter table t add column b int',
                  "select nextval('t_id_seq')", "select setval('t_id_seq', 50)", 'copy t from stdin', 'insert into t(a) select 1', 'select * from t for update', 'insert into t(id, a) values (1, 1) on conflict (id) do update set a = 9', f"copy t from '{f}'"]
        for q in writes:
            # Twice, because the second time comes from the plan cache; then with everything a client could try to get around it.
            for before in ('', '', 'begin read write; ', 'set default_transaction_read_only = off; ', 'begin; set transaction read write; ', 'reset all; '):
                e = fails('42501', viewer.q, before + q)
                viewer.q('rollback')
        for q, p in [('insert into t(a) values ($1::int)', ['7']), ('update t set a = a + $1 where id = $2', ['1', '1']), ('delete from t where id = $1::int', ['1'])]:
            app.prepared(q.replace('t where id = $1', 't where id = -$1'), *p)
            for _ in range(2): fails('42501', viewer.prepared, q, *p)
        assert viewer.one('select count(*) from t') == '3' and boss.q('backup') and boss.one(f'select pg_cancel_backend({app.pid})') == 't'


def test_read_only_transactions(d):
    with Server() as s:
        c = Conn(s.port)
        c.q('create table t(id int primary key, a int); insert into t values (1, 1)')
        write = ['insert into t values (2, 2)', 'update t set a = 2 where id = 1', 'update t set a = a + 1 where id = 1', 'delete from t where id = 1', 'create table u(a int)']
        for q in write:
            for b in ('begin read only', 'begin; set transaction read only', 'start transaction isolation level repeatable read, read only', 'set session characteristics as transaction read only; begin', 'set default_transaction_read_only = on'):
                c.q(b)
                assert c.one('select a from t where id = 1') == '1' and c.one('show transaction_read_only') == 'on'
                fails('25006', c.q, q)
                c.q('rollback')
                c.q('reset all')
        c.q('set default_transaction_read_only = on; begin read write; update t set a = 5 where id = 1; commit; reset all')
        assert c.one('select a from t') == '5'
        for bad in ('begin isolation level chaos', 'begin nonsense', 'set transaction read'): fails('42601', c.q, bad)


def test_isolation(d):
    """What PostgreSQL promises for the three levels, however the level is chosen."""
    with Server() as s:
        a, b = Conn(s.port), Conn(s.port)
        b.q("set lock_timeout = '400ms'")
        def ways(level): return [f'begin isolation level {level}', f'begin; set transaction isolation level {level}', f'set session characteristics as transaction isolation level {level}; begin', f"set default_transaction_isolation = '{level}'; begin"]
        for level in ('repeatable read', 'serializable'):
            for how in ways(level):
                a.q('drop table if exists x; create table x(id int primary key, v int); insert into x values (1, 10), (2, 10)')
                a.q(how)
                assert a.one('show transaction_isolation') == level and a.one('select sum(v) from x') == '20'
                b.q('insert into x values (3, 1); update x set v = 11 where id = 1')
                assert a.one('select sum(v) from x') == '20', (how, 'the snapshot moved')
                fails('40001', a.q, 'update x set v = 12 where id = 1')
                a.q('rollback; reset all')
        # Both read the sum and take from different rows: only one may.
        for how in ways('serializable'):
            a.q('update x set v = 10; delete from x where id = 3')
            a.q(how)
            assert a.one('select sum(v) from x') == '20'
            fails('55P03', b.q, how)
            b.q('rollback')
            a.q('update x set v = v - 15 where id = 1')
            with ThreadPoolExecutor(1) as ex:
                b.q("set lock_timeout = '10s'")
                w = ex.submit(b.q, how)
                time.sleep(0.1)
                a.q('commit; reset all')
                w.result()
            assert b.one('select sum(v) from x') == '5', 'the second one must see the first one'
            b.q("rollback; reset all; set lock_timeout = '400ms'")
        # Reading only waits for nobody.
        a.q('begin isolation level serializable')
        b.q('begin isolation level serializable read only')
        assert b.one('select count(*) from x') == '2'
        b.q('commit')
        a.close()
        b.q("set lock_timeout = '5s'; begin isolation level serializable; commit")


def test_automatic_backup(d):
    root = d + '/b'
    def backups(): return sorted(x for x in (os.listdir(root) if os.path.exists(root) else []) if os.path.exists(f'{root}/{x}/checkpoint.bpg'))
    def until(f):
        end = time.time() + 10
        while not f(): assert time.time() < end, os.listdir(root); time.sleep(0.05)
    run = ('--data', d + '/db', '--backup-dir', root, '--backup-every', 24, '--backup-keep', 2)
    assert tool('--backup-every', 1).returncode == 2
    with Server(*run) as s:
        until(lambda: len(backups()) == 1)
        Conn(s.port).q('create table t(a int); insert into t values (1)')
    with Server(*run) as s:
        time.sleep(0.7)
        assert len(backups()) == 1, 'a restart is no reason for another one'
    # Older ones, one that was used as a data directory, an unfinished one, and things that are not ours.
    os.rename(f'{root}/{backups()[0]}', root + '/bloodpg-20200103T000000')
    for x in ('bloodpg-20200101T000000', 'bloodpg-20200102T000000'): shutil.copytree(root + '/bloodpg-20200103T000000', f'{root}/{x}')
    open(root + '/bloodpg-20200101T000000/pg_wal.log', 'w').close()
    os.mkdir(root + '/bloodpg-20200104T000000')
    open(root + '/bloodpg-20200104T000000/.checkpoint.bpg.blood-tmp-1-2', 'w').close()
    for x in ('bloodpg-important', 'photos'): os.mkdir(f'{root}/{x}'); open(f'{root}/{x}/checkpoint.bpg', 'w').close()
    with Server(*run) as s:
        until(lambda: 'removed' in s.text() and not os.path.exists(root + '/bloodpg-20200102T000000'))
        time.sleep(0.2)
        left = set(os.listdir(root))
        assert {'bloodpg-important', 'photos', 'bloodpg-20200101T000000', 'bloodpg-20200103T000000'} < left and len(left) == 5, left
        new = max(x for x in left if x.startswith('bloodpg-2'))
    with Server('--data', f'{root}/{new}') as s: assert Conn(s.port).one('select a from t') == '1'


def test_archive(d):
    root, run = d + '/b', ('--data', d + '/db', '--backup-dir', d + '/b', '--archive')
    assert tool('--archive', '--data', d + '/x').returncode == 2 and tool('--restore', root).returncode == 2
    def archived(c):
        """Wait until everything up to now is in the archive."""
        at, end = c.one('select pg_current_wal_lsn()'), time.time() + 15
        num = lambda x: int(x.split('/')[0], 16) << 32 | int(x.split('/')[1], 16)
        while num(c.one("select coalesce(last_archived_wal, '0/0') from pg_stat_archiver")) < num(at): assert time.time() < end, s.text(); time.sleep(0.02)
    def based():
        end = time.time() + 15
        while not [x for x in os.listdir(root) if os.path.exists(f'{root}/{x}/origin')]: assert time.time() < end, s.text(); time.sleep(0.05)
    count = [0]
    def restored(sql, *more):
        count[0] += 1
        to = f'{d}/r{count[0]}'
        r = tool('--restore', root, '--data', to, *more)
        assert r.returncode == 0, r
        with Server('--data', to) as z: return Conn(z.port).q(sql)
    utc = lambda: time.strftime('%Y-%m-%d %H:%M:%S', time.gmtime()) + f'.{int(time.time() % 1 * 1e6):06d}'
    sums = 'select count(*), sum(v), max(id) from t'
    with Server(*run) as s:
        c = Conn(s.port)
        c.q('create table t(id serial primary key, v int); create index t_v on t(v)')
        based()
        c.q('insert into t(v) select g from generate_series(1, 5000) g; update t set v = v + 1 where id % 3 = 0; delete from t where id = 7')
        # Not even synchronous_commit = off may keep something out.
        c.q('set synchronous_commit = off; insert into t(v) values (-1)')
        good = c.q(sums)
        archived(c)
        time.sleep(0.05)
        before = utc()
        time.sleep(1.2)
        # The accident, and life after it. The checkpoint drops the WAL from the data directory.
        c.q('delete from t where id > 10; checkpoint; alter table t add column w text; insert into t(v, w) values (1, \'new\')')
        o = Conn(s.port)
        o.q('begin; insert into t(v) values (777)')
        last = c.q(sums)
        archived(c)
        assert restored(sums, '--until', before) == good
        assert restored(sums) == last, 'the server still runs: only the archive counts'
        assert restored("select w from t where w is not null") == [['new']]
        o.q('commit')
        last = c.q(sums)
        assert 'nothing' in tool('--restore', root, '--data', d + '/db').stderr or tool('--restore', root, '--data', d + '/db').returncode == 1
        assert 'no backup from before' in tool('--restore', root, '--data', d + '/early', '--until', '2020-01-01 00:00:00').stderr
    # What came last is copied at shutdown, and the next start goes on in the same timeline.
    assert restored(sums) == last
    lines = {x[:16] for x in os.listdir(root + '/wal') if x.endswith('.seg')}
    with Server(*run) as s:
        c = Conn(s.port)
        c.q('insert into t(v) values (5)')
        archived(c)
        assert {x[:16] for x in os.listdir(root + '/wal') if x.endswith('.seg')} == lines and restored(sums) == c.q(sums)
        assert 'another server' in (lambda z: (time.sleep(0.6), z.text(), z.stop())[1])(Server('--data', d + '/other', '--backup-dir', root, '--archive'))
    # The data directory is replaced by an older state: a new history, which must not mix with the old one.
    n = tool('--restore', root, '--data', d + '/again', '--until', before)
    assert n.returncode == 0, n
    with Server('--data', d + '/again', '--backup-dir', root, '--archive') as s:
        c = Conn(s.port)
        assert c.q(sums) == good
        time.sleep(1.1)
        c.q("insert into t(v) values (42)")
        end = time.time() + 15
        while len({x[:16] for x in os.listdir(root + '/wal') if x.endswith('.seg')}) < 2 or len([x for x in os.listdir(root) if os.path.exists(f'{root}/{x}/origin')]) < 2: assert time.time() < end, s.text(); time.sleep(0.05)
        archived(c)
        assert restored(sums) == c.q(sums)
    # A missing file is noticed.
    keep = sorted(x for x in os.listdir(root + '/wal') if x.endswith('.seg'))
    with open(f'{root}/wal/{keep[0]}', 'rb') as f: raw = f.read()
    line, start = keep[0][:16], int(keep[0][17:33], 16)
    for x in os.listdir(root):
        if os.path.exists(f'{root}/{x}/origin') and open(f'{root}/{x}/origin').read().split()[0] != line: shutil.rmtree(f'{root}/{x}')
    cut = len(raw) // 2
    os.unlink(f'{root}/wal/{keep[0]}')
    open(f'{root}/wal/{line}-{start + cut:016x}.seg', 'wb').write(raw[cut:])
    r = tool('--restore', root, '--data', d + '/hole')
    assert r.returncode == 1 and 'hole' in r.stderr, r


def test_archive_that_fails(d):
    """An archive that cannot be written must not lose anything, nor stop the server."""
    root = d + '/b'
    with Server('--data', d + '/db', '--backup-dir', root, '--archive') as s:
        c = Conn(s.port)
        c.q('create table t(a int); insert into t values (1)')
        end = time.time() + 15
        while not os.path.exists(root) or not [x for x in os.listdir(root) if os.path.exists(f'{root}/{x}/origin')]: assert time.time() < end; time.sleep(0.05)
        os.rename(root + '/wal', d + '/away')
        open(root + '/wal', 'w').close()
        for i in range(3): c.q(f'insert into t values ({i + 2}); checkpoint'); time.sleep(0.4)
        end = time.time() + 10
        while 'cannot archive' not in s.text(): assert time.time() < end, s.text(); time.sleep(0.05)
        assert int(c.one('select failed_count from pg_stat_archiver')) > 0 and os.path.exists(d + '/db/pg_wal.old')
        os.unlink(root + '/wal')
        os.rename(d + '/away', root + '/wal')
        end = time.time() + 25
        while 'works again' not in s.text(): assert time.time() < end, s.text(); time.sleep(0.05)
        c.q('checkpoint')
        assert not os.path.exists(d + '/db/pg_wal.old')
    r = tool('--restore', root, '--data', d + '/r')
    with Server('--data', d + '/r') as s: assert Conn(s.port).q('select a from t order by a') == [['1'], ['2'], ['3'], ['4']], r


def test_one_message_is_one_transaction(d):
    with Server() as s:
        c = Conn(s.port)
        for q, code, want in [('insert into z values (1); insert into z values (1)', '23505', [5, 6]), ('delete from z where id = 5; insert into z values (6)', '23505', [5, 6]), ('insert into z values (2); selec 1', '42601', [5, 6]), ('insert into z values (2); insert into z values (3)', None, [2, 3, 5, 6]),
                              ('insert into z values (7); begin; insert into z values (8); rollback', None, [5, 6]), ('insert into z values (7); begin; insert into z values (8); commit; insert into z values (6)', '23505', [5, 6, 7, 8]), ('begin; insert into z values (3); commit; insert into z values (6)', '23505', [3, 5, 6]),
                              # A table is there at once, but the rows after it still belong together.
                              ('create table y(a int); insert into z values (1); insert into z values (1)', '23505', [5, 6]), ('insert into z values (1); create table y(a int); insert into z values (2); drop table y', None, [1, 2, 5, 6]),
                              ('create table y(a int); insert into y values (1); create index y_a on y(a); insert into z values (9)', None, [5, 6, 9])]:
            c.q('drop table if exists z; drop table if exists y; create table z(id int primary key); insert into z values (5), (6)')
            if code: fails(code, c.q, q)
            else: c.q(q)
            assert c.tx == b'I' and [int(x[0]) for x in c.q('select id from z order by id')] == want, (q, c.q('select id from z order by id'))


def test_deadlocks(d):
    with Server() as s:
        cs = [Conn(s.port, timeout=30) for _ in range(6)]
        cs[0].q('create table t(id int primary key, v int, u int unique); insert into t select g, 0, g from generate_series(1, 20) g')
        # Circles of two to six, over rows, unique keys and advisory locks: one gives up quickly, all others go on.
        lock = {'row': lambda i: f'update t set v = v + 1 where id = {i + 1}', 'point': lambda i: f"update t set v = v + 1, u = u where id = {i + 1}", 'select': lambda i: f'select * from t where id = {i + 1} for update',
                'key': lambda i: f'insert into t values ({100 + i}, 0, {100 + i})', 'advisory': lambda i: f'select pg_advisory_xact_lock({i})'}
        for kind, f in lock.items():
            for n in (2, 3, 6):
                for i in range(n): cs[i].q('begin'); cs[i].q(f(i))
                with ThreadPoolExecutor(6) as ex:
                    def go(i):
                        t = time.time()
                        try: cs[i].q(f((i + 1) % n)); r = None
                        except Failed as e: r = e.code
                        took = time.time() - t
                        cs[i].q('rollback')
                        return r, took
                    got = list(ex.map(go, range(n)))
                # A key that was inserted and rolled back is free, one that is still there is a duplicate.
                assert [x[0] for x in got].count('40P01') == 1 and all(x[0] in (None, '40P01') for x in got) and max(x[1] for x in got) < 1.5, (kind, n, got)
        # Waiting is not a deadlock, however long it takes.
        a, b = cs[:2]
        a.q('begin; update t set v = 100 where id = 1')
        with ThreadPoolExecutor(2) as ex:
            w = [ex.submit(c.q, 'update t set v = v + 1 where id = 1') for c in (b, cs[2])]
            time.sleep(7)
            assert not any(x.done() for x in w)
            a.q('commit')
            for x in w: x.result()
        assert a.one('select v from t where id = 1') == '102'


def test_concurrent_keys(d):
    """Many clients want the same unique keys. Whatever happened, scan and indexes must agree, before and after a crash."""
    import random, threading
    with Server('--data', d + '/db') as s:
        c = Conn(s.port)
        c.q("create table t(id int primary key, u int unique, a int, b text, open bool not null default false); create unique index t_ab on t(a, b); create unique index t_open on t(a) where open; create index t_b on t(b); create table log(n serial primary key, who int, delta int)")
        stop, bad, done = time.time() + 6, [], [0] * 12
        def client(w):
            r, x = random.Random(w), Conn(s.port, timeout=30)
            k = lambda n=25: r.randrange(n)
            try:
                while time.time() < stop:
                    done[w] += 1
                    steps = [r.choice([
                        lambda: f"insert into t values ({k()}, {k()}, {k(6)}, 'b{k(5)}', {r.choice(['true', 'false'])})",
                        lambda: f"insert into t values ({k()}, {k()}, {k(6)}, 'b{k(5)}') on conflict do nothing",
                        lambda: f"insert into t values ({k()}, {k()}, {k(6)}, 'b{k(5)}') on conflict (id) do update set u = excluded.u, b = excluded.b",
                        lambda: f"insert into t values ({k()}, {k()}, {k(6)}, 'b{k(5)}') on conflict (u) do update set a = excluded.a, open = not t.open",
                        lambda: f'update t set u = {k()} where id = {k()}', lambda: f'update t set id = {k()} where u = {k()}', lambda: f"update t set a = {k(6)}, b = 'b{k(5)}' where id = {k()}",
                        lambda: f'update t set open = not open where id = {k()}', lambda: f'delete from t where id = {k()}', lambda: f'delete from t where u = {k()}', lambda: f"delete from t where a = {k(6)} and b = 'b{k(5)}'"])() for _ in range(r.choice([1, 1, 2, 4]))]
                    end = r.choice(['commit', 'commit', 'rollback'])
                    for q in (['begin'] + steps + [end] if len(steps) > 1 else steps):
                        try: x.q(q)
                        except Failed as e:
                            assert e.code in ('23505', '40P01', '57014'), (q, e)
                            if x.tx == b'E': x.q('rollback')
                            if len(steps) > 1: break
                    if x.tx != b'I': x.q('rollback')
                    if r.random() < 0.02: c2 = Conn(s.port); c2.q(f'select pg_cancel_backend({x.pid})'); c2.close()
            except Exception as e: bad.append(f'{w}: {e!r}')
        ts = [threading.Thread(target=client, args=(w,)) for w in range(12)]
        for t in ts: t.start()
        for t in ts: t.join()
        assert not bad, bad[:3]
        def agree(c, what):
            rows = [(int(i), int(u), int(a), b, o == 't') for i, u, a, b, o in c.q('select id, u, a, b, open from t')]
            assert len({x[0] for x in rows}) == len({x[1] for x in rows}) == len({x[2:4] for x in rows}) == len(rows), (what, 'a key twice', rows)
            assert len({x[2] for x in rows if x[4]}) == len([x for x in rows if x[4]]), (what, 'open twice', rows)
            for i in range(25):
                for col, at in (('id', 0), ('u', 1)): assert [int(x[0]) for x in c.q(f'select id from t where {col} = {i}')] == [x[0] for x in rows if x[at] == i], (what, col, i, rows)
            for a in range(6):
                for b in range(5): assert [int(x[0]) for x in c.q(f"select id from t where a = {a} and b = 'b{b}'")] == [x[0] for x in rows if x[2:4] == (a, f'b{b}')], (what, a, b)
            for b in range(5): assert sorted(int(x[0]) for x in c.q(f"select id from t where b = 'b{b}'")) == sorted(x[0] for x in rows if x[3] == f'b{b}'), (what, b)
            assert int(c.one('select count(*) from t')) == len(rows)
            return sorted(rows)
        rows = agree(c, 'live')
        assert sum(done) > 1000, done
    assert tool('--data', d + '/db', '--check').returncode == 0
    with Server('--data', d + '/db') as s: assert agree(Conn(s.port), 'after a start') == rows


def test_server_files(d):
    with Server() as s:
        c = Conn(s.port)
        c.q('create table t(a text)')
        fails('42501', c.q, "copy t from '/etc/passwd'")
        fails('42501', c.q, f"copy t to '{d}/out'")
        fails('42501', c.q, 'backup')
        assert not os.path.exists(d + '/out')
    with Server('--allow-server-files') as s: assert Conn(s.port).q(f"create table t(a text); insert into t values ('x'); copy t to '{d}/out'") == [] and open(d + '/out').read() == 'x\n'


def test_backup(d):
    with Server('--data', d + '/db', '--backup-dir', d + '/backups') as s:
        a, b = Conn(s.port), Conn(s.port)
        a.q('create table acc(id int primary key, v int); create index acc_v on acc(v); insert into acc select g, 100 from generate_series(1, 5000) g; create table log(n int)')
        # Transfers run all the time: the sum in the copy must be right, and nothing uncommitted may be in it.
        stop = [False]
        def work():
            n = 0
            while not stop[0]:
                n += 1
                b.q(f'begin; update acc set v=v-1 where id={n % 5000 + 1}; insert into log values ({n}); update acc set v=v+1 where id={n * 7 % 5000 + 1}; commit')
            return n
        with ThreadPoolExecutor(1) as ex:
            w = ex.submit(work)
            time.sleep(0.3)
            path, size = a.q('backup')[0]
            time.sleep(0.2)
            stop[0] = True
            n = w.result()
        assert int(size) == os.path.getsize(path + '/checkpoint.bpg')
        assert len({a.q('backup')[0][0] for _ in range(2)} | {path}) == 3, 'two in one second'
        fails('25001', a.q, 'begin; backup')
    with Server('--data', path) as s:
        c = Conn(s.port)
        assert c.one('select sum(v) from acc') == '500000' and c.one('select count(*) from acc') == '5000'
        k = int(c.one('select count(*) from log'))
        assert 0 < k <= n and c.one('select max(n) from log') == str(k)
        c.q('update acc set v=0 where id=1; insert into log values (-1)')
    with Server('--data', path) as s: assert Conn(s.port).one('select min(n) from log') == '-1'
    assert tool('--data', path, '--check').returncode == 0


def test_damage_is_noticed(d):
    with Server('--data', d + '/db') as s: Conn(s.port).q("create table t(a int, b text); insert into t select g, 'row '||g from generate_series(1,2000) g; checkpoint")
    p = d + '/db/checkpoint.bpg'
    raw = bytearray(open(p, 'rb').read())
    raw[len(raw) // 2] ^= 1
    open(p, 'wb').write(raw)
    r = tool('--data', d + '/db', '--check')
    assert r.returncode == 1 and 'damaged' in r.stderr, r


def test_leftovers(d):
    with Server('--data', d + '/db') as s: Conn(s.port).q('create table t(a int); insert into t values (1)')
    left = [d + '/db/.checkpoint.bpg.blood-tmp-1-2', d + '/db/.pg_wal.log.blood-tmp-3-4']
    for f in left + [d + '/db/notes.txt']: open(f, 'w').close()
    with Server('--data', d + '/db') as s: assert Conn(s.port).one('select a from t') == '1'
    assert not any(map(os.path.exists, left)) and os.path.exists(d + '/db/notes.txt')


def test_shutdown(d):
    s = Server('--data', d + '/db')
    c, idle, busy = Conn(s.port), Conn(s.port), Conn(s.port)
    c.q('create table t(a int); insert into t values (1)')
    idle.q('begin; insert into t values (2)')
    busy.send('select count(*) from generate_series(1, 9000000000000000000)')
    time.sleep(0.2)
    took = s.stop()
    assert s.p.returncode == 0 and took < 8, (s.p.returncode, took)
    fails('57P01', busy.reply)
    assert not os.path.getsize(d + '/db/pg_wal.log')
    with Server('--data', d + '/db') as s: assert Conn(s.port).q('select a from t') == [['1']]
    assert stat.S_IMODE(os.stat(d + '/db').st_mode) == 0o700


def test_signals(d):
    f = password_file(d, 'a:one')
    s = Server('--data', d + '/db', '--password-file', f)
    c = Conn(s.port, 'a', 'one')
    c.q('create table t(a int); insert into t values (1)')
    password_file(d, 'a:two')
    try: s.p.send_signal(signal.SIGHUP)
    except PermissionError:
        s.stop(user='a', password='one')
        return 'skipped: signals are not allowed here'
    end = time.time() + 5
    while 'read again' not in s.text(): assert time.time() < end; time.sleep(0.02)
    fails('28P01', Conn, s.port, 'a', 'one')
    assert Conn(s.port, 'a', 'two').one('select a from t') == '1' == c.one('select a from t')
    s.p.send_signal(signal.SIGTERM)
    assert s.p.wait(timeout=10) == 0 and 'shut down' in s.text()
    with Server('--data', d + '/db') as s: assert Conn(s.port).one('select a from t') == '1'


def test_memory_limit(d):
    with Server('--memory-limit', '400M') as s:
        c = Conn(s.port)
        c.q("create table t(a int, s text); insert into t select g, 'some text '||g from generate_series(1,30000) g")
        fails('53200', c.q, 'select x.s, y.s from t x, t y')
        assert c.one('select count(*) from t') == '30000'
        assert 'memory limit reached' in s.text()
        fails('54000', c.q, "select repeat('x', 2000000000)")
        fails('54000', c.q, "select length(lpad('x', 2000000000))")


def test_slow_log(d):
    with Server('--log-slow', 100) as s:
        c = Conn(s.port)
        c.q('create table t(a int); insert into t select g from generate_series(1,6000) g')
        c.q("select count(*) from t x, t y where x.a * y.a % 7 = 8 and 'ä\n' <> ''")
        assert 'slow statement' in s.text() and "'ä '" in s.text(), s.text()
        c.prepared('select count(*) from t x, t y where x.a * y.a % 7 = $1::int', '9')
        assert '= $1::int' in s.text() and s.text().count('slow statement') == 2, s.text()


def test_deep_nesting(d):
    kinds = [('(', ')'), ('not (', ')'), ('-(', ')'), ('abs(', ')'), ('coalesce((select 1), ', ')'), ('case when a=1 then ', ' end'), ('a in (1, ', ')'), ('a=(', ')'), ('(select ', ')'), ('(select ', ' from t)'), ('exists (select 1 from t where ', ')'), ('a in (select a from t where ', ')'), ("a||'x'||", ''), ('1+', '')]
    with Server() as s:
        c = Conn(s.port)
        c.q("create table t(a int); insert into t values (1); set statement_timeout = '1s'")
        for n in (20, 40, 60, 90, 130, 180, 250, 350, 500, 900, 5000):
            for o, e in kinds:
                for q in (f'select {o * n}a{e * n} from t', f'update t set a = 1 where a = {o * n}a{e * n} returning {o * n}a{e * n}'):
                    try: c.q(q)
                    except Failed as x:
                        assert n > 60 or x.code != '54001', (n, o, x)
                        # Subqueries without FROM inside of each other take twice as long with every level.
                        if x.code == '57014' and o == '(select ': break
                        assert x.code != '57014', (n, o, x)
        for q in ('select * from ' + '(select * from ' * 5000 + 't' + ') x' * 5000, 'select 1' + ' union all select 1' * 5000, 'with x as (' * 5000 + 'select 1' + ') select * from x' * 5000, 'select a' + '::int' * 5000 + ' from t', "select '{}'::jsonb" + "->'a'" * 5000): fails('54001', c.q, q)
        assert c.one('select count(*) from t where a = 0' + ' or a = 1' * 5000) == '1'


def test_tls(d):
    """deploy/stunnel.conf: TLS in front of the server, which logins, results and cancelling have to pass."""
    import ssl, threading
    stunnel = os.environ.get('STUNNEL') or shutil.which('stunnel4') or shutil.which('stunnel')
    if not stunnel or not shutil.which('openssl'): return 'skipped: needs stunnel and openssl'
    subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', '/CN=localhost', '-addext', 'subjectAltName=DNS:localhost', '-keyout', d + '/key', '-out', d + '/crt'], check=True, capture_output=True)
    f = password_file(d, 'a:one')
    with Server('--password-file', f) as s, socket.create_server(('127.0.0.1', 0)) as door:
        s.login = {'user': 'a', 'password': 'one'}
        # One stunnel per connection (its inetd mode) with the settings of the file: it ends with the connection.
        text = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), '../deploy/stunnel.conf')).read()
        for old, new in [('foreground = yes\n', ''), ('[postgresql]\n', ''), ('accept = 5432\n', ''), ('127.0.0.1:5433', f'127.0.0.1:{s.port}'), ('/etc/bloodpg/server.crt', d + '/crt'), ('/etc/bloodpg/server.key', d + '/key')]:
            assert text.count(old) == 1, old
            text = text.replace(old, new)
        with open(d + '/conf', 'w') as c: c.write(text)
        def serve():
            while True:
                try: c, _ = door.accept()
                except OSError: return
                subprocess.Popen([stunnel, d + '/conf'], stdin=c, stdout=c, stderr=subprocess.DEVNULL)
                c.close()
        threading.Thread(target=serve, daemon=True).start()
        port = door.getsockname()[1]
        def tls(raw):
            raw.sendall(struct.pack('>II', 8, 80877103))
            assert raw.recv(1) == b'S'
            return ssl.create_default_context(cafile=d + '/crt').wrap_socket(raw, server_hostname='localhost')
        c = Conn(port, 'a', 'one', wrap=tls)
        assert c.s.version() in ('TLSv1.2', 'TLSv1.3') and c.one('select 1') == '1'
        assert len(c.q('select g, repeat(\'x\', 100) from generate_series(1, 20000) g')) == 20000
        fails('28P01', Conn, port, 'a', 'two', wrap=tls)
        c.send('select count(*) from generate_series(1, 9000000000000000000)')
        time.sleep(0.3)
        r = tls(socket.create_connection(('127.0.0.1', port), timeout=5))
        r.sendall(struct.pack('>IIii', 16, 80877102, c.pid, c.secret))
        fails('57014', c.reply)
        # Without TLS nobody gets through, right password or not.
        try: Conn(port, 'a', 'one', timeout=3)
        except (EOFError, OSError): pass
        else: raise AssertionError('connected without TLS')
        door.close()


def test_out_of_files(d):
    import resource
    old = resource.getrlimit(resource.RLIMIT_NOFILE)
    s = Server('--max-connections', 100)
    with s:
        if not hasattr(resource, 'prlimit'): return 'skipped: no prlimit'
        try: resource.prlimit(s.p.pid, resource.RLIMIT_NOFILE, (40, old[1]))
        except PermissionError: return 'skipped: prlimit is not allowed here'
        c = Conn(s.port)
        more = []
        for _ in range(60): more.append(socket.create_connection(('127.0.0.1', s.port), timeout=5))
        time.sleep(0.6)
        assert c.one('select 1') == '1' and 'cannot accept' in s.text()
        for m in more: m.close()
        time.sleep(0.8)
        assert Conn(s.port).one('select 1') == '1'


def main():
    global BINARY
    p = argparse.ArgumentParser()
    p.add_argument('binary')
    p.add_argument('-k', default='')
    a = p.parse_args()
    BINARY = os.path.abspath(a.binary)
    tests = [(n[5:], f) for n, f in globals().items() if n.startswith('test_') and a.k in n]
    def run(t):
        d = tempfile.mkdtemp(prefix='bloodpg-')
        t0 = time.time()
        try: note = t[1](d) or 'ok'
        except Exception as e: note = 'FAILED ' + ''.join(traceback.format_exception(e))
        shutil.rmtree(d, ignore_errors=True)
        return t[0], note, time.time() - t0
    bad = 0
    with ThreadPoolExecutor(8) as ex:
        for name, note, took in ex.map(run, tests):
            bad += note.startswith('FAILED')
            print(f'{name:45}{took:6.1f} s  {note}', flush=True)
    print(f'server_test: {len(tests)} tests, {bad} failed')
    return bad == 0


if __name__ == '__main__': sys.exit(0 if main() else 1)
