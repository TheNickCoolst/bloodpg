#!/usr/bin/env python3
"""Run the checks of ../bench against the Rust server, side by side.

  checks.py BINARY [--pg PORT] [--seconds N] [NAME...]

Names: server, standby, fuzz, mutate, alone, follow, leak, race, crash, tools, and with a PostgreSQL 17 at --pg (user postgres, databases
that the checks may create) also diff, state and copy. race, crash and tools need psql, pgbench and pg_dump in PG_BIN, see
bench/check.py. Without names: all that can run.

server runs bench/server_test.py with three differences: this server speaks TLS itself, takes COPY FROM STDIN also in the
extended protocol, and a UNION of thousands of queries works as it does in PostgreSQL.
"""
import argparse, os, shutil, socket, ssl, struct, subprocess, sys, tempfile, threading, time, traceback
from concurrent.futures import ThreadPoolExecutor

BENCH = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '..', 'bench')
sys.path.insert(0, BENCH)
import copies, fuzz, mutate, server_test, service, standby
from fuzz import msg
from server_test import Conn, Failed, Server, fails, password_file


class Ports:
    """Ports for the servers of the tests: none twice, and none that an outgoing connection of somebody else could have."""
    def __init__(s): s.next, s.lock = 10240 + os.getpid() * 97 % 20000, threading.Lock()

    def __call__(s):
        with s.lock:
            while True:
                s.next = s.next + 1 if s.next < 32000 else 10240
                with socket.socket() as x:
                    try: x.bind(('127.0.0.1', s.next)); return s.next
                    except OSError: pass


fuzz.free_port = server_test.free_port = service.free_port = Ports()
# These want so many transactions within some seconds, which they do not get while everything else runs.
LAST = ('test_concurrent_keys', 'test_isolation')

# The scripts expect that a new process has everything its parent had; Python 3.14 changed the default.
FORK = 'import multiprocessing as m, runpy, sys; m.set_start_method("fork"); sys.argv = sys.argv[1:]; sys.path.insert(0, sys.argv[0].rpartition("/")[0]); runpy.run_path(sys.argv[0], run_name="__main__")'


def test_deep_nesting(d):
    kinds = [('(', ')'), ('not (', ')'), ('-(', ')'), ('abs(', ')'), ('coalesce((select 1), ', ')'), ('case when a=1 then ', ' end'), ('a in (1, ', ')'), ('(select ', ')'), ('(select ', ' from t)'), ('exists (select 1 from t where ', ')'), ("a||'x'||", ''), ('1+', '')]
    with Server() as s:
        c = Conn(s.port)
        c.q("create table t(a int); insert into t values (1); set statement_timeout = '5s'")
        for n in (20, 60, 90, 250, 900, 5000):
            for o, e in kinds:
                try: c.q(f'select {o * n}a{e * n} from t')
                except Failed as x: assert x.code != '57014' and (n > 60 or x.code != '54001'), (n, o, x)
        for q in ('select * from ' + '(select * from ' * 5000 + 't' + ') x' * 5000, 'with x as (' * 5000 + 'select 1' + ') select * from x' * 5000, 'select a' + '::int' * 5000 + ' from t', "select '{}'::jsonb" + "->'a'" * 5000): fails('54001', c.q, q)
        assert len(c.q('select 1' + ' union all select 1' * 5000)) == 5001
        assert c.one('select count(*) from t where a = 0' + ' or a = 1' * 5000) == '1'


def test_nothing_is_ignored_silently(d):
    with Server() as s:
        c = Conn(s.port)
        c.q('create table t(a int)')
        for sql in ['merge into t using t s on t.a = s.a when matched then delete', 'create table p(a int) partition by range (a)', 'create event trigger e on ddl_command_end execute function f()', 'create aggregate g(int) (sfunc = f, stype = int)', "set intervalstyle = 'sql_standard'", "set datestyle = 'German'", "set bytea_output = 'escape'"]: fails('0A000', c.q, sql)
        for sql in ['lock table t in exclusive mode', 'declare c cursor for select 1']: fails('25P01', c.q, sql)
        fails('42P02', c.q, 'select $1')
        fails('08P01', c.prepared, 'select $1::int')
        assert c.prepared('select $1::int + $2::int', '1', '2') == [['3']]
        c.q('grant all on t to public')
        assert 'no effect' in c.notices[-1]
        # COPY through Parse, Bind and Execute, as drivers with prepared statements send it.
        c.s.sendall(msg(b'P', b'\0copy t from stdin\0\0\0') + msg(b'B', b'\0\0' + b'\0' * 6) + msg(b'E', b'\0' + b'\0' * 4))
        seen = []
        while seen[-1:] != [b'G']: seen.append(c.read()[0])
        c.s.sendall(msg(b'd', b'5\n6\n') + msg(b'c', b'') + msg(b'S', b''))
        while c.read()[0] != b'Z': pass
        assert c.one('select sum(a) from t') == '11'


def test_tls(d):
    """TLS of the server itself: versions, logins, large results, and refusing what is not encrypted."""
    if not shutil.which('openssl'): return 'skipped: needs openssl'
    subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', '/CN=localhost', '-addext', 'subjectAltName=DNS:localhost', '-keyout', d + '/key', '-out', d + '/crt'], check=True, capture_output=True, env={k: v for k, v in os.environ.items() if k != 'LD_LIBRARY_PATH'})
    os.chmod(d + '/key', 0o600)
    def wrap(version=None, trust=True):
        def tls(raw):
            raw.sendall(struct.pack('>II', 8, 80877103))
            assert raw.recv(1) == b'S'
            context = ssl.create_default_context(cafile=d + '/crt' if trust else None)
            if version: context.minimum_version = context.maximum_version = version
            return context.wrap_socket(raw, server_hostname='localhost')
        return tls
    with Server('--password-file', password_file(d, 'a:one'), '--tls-cert', d + '/crt', '--tls-key', d + '/key', '--require-tls') as s:
        s.login = {'user': 'a', 'password': 'one', 'wrap': wrap()}
        for version in (ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3):
            c = Conn(s.port, 'a', 'one', wrap=wrap(version))
            assert len(c.q("select g, repeat('x', 100) from generate_series(1, 20000) g")) == 20000
        fails('28P01', Conn, s.port, 'a', 'two', wrap=wrap())
        fails('28000', Conn, s.port, 'a', 'one')
        try: Conn(s.port, 'a', 'one', wrap=wrap(trust=False))
        except ssl.SSLCertVerificationError: pass
        else: raise AssertionError('an unknown certificate was accepted')
        # Somebody who begins TLS and says no more does not keep others out.
        idle = [socket.create_connection(('127.0.0.1', s.port)) for _ in range(50)]
        for i in idle: i.sendall(struct.pack('>II', 8, 80877103))
        assert Conn(s.port, 'a', 'one', wrap=wrap()).one('select 1') == '1'


def server(name):
    """The tests of bench/server_test.py and service.py, with those from above instead of the ones with the same name, or
    those of standby.py."""
    modules = [vars(standby)] if name == 'standby' else [vars(server_test), vars(service), globals()]
    tests = {n: f for m in modules for n, f in m.items() if n.startswith('test_')}
    def run(t):
        d = tempfile.mkdtemp(prefix='bloodpg-')
        try: note = t[1](d) or 'ok'
        except Exception as e: note = 'FAILED ' + ''.join(traceback.format_exception(e))[-1500:]
        shutil.rmtree(d, ignore_errors=True)
        return t[0][5:], note
    with ThreadPoolExecutor(8) as ex: results = list(ex.map(run, [t for t in tests.items() if t[0] not in LAST]))
    results += [run(t) for t in tests.items() if t[0] in LAST]
    bad = [f'{n}: {note}' for n, note in results if note.startswith('FAILED')]
    skipped = [f'{n}: {note}' for n, note in results if note.startswith('skipped')]
    return not bad, '\n'.join(bad + skipped + [f'{name}: {len(tests)} tests, {len(bad)} failed'])


def script(binary, name, seconds, pg):
    path = lambda n: os.path.join(BENCH, n)
    args = {
        'fuzz': [path('fuzz.py'), '--seconds', seconds, binary],
        'diff': [path('diff.py'), '--seconds', seconds, pg, binary],
        'state': [path('state.py'), '--seconds', seconds, '--workers', 4, pg, binary],
        'leak': [path('leak.py'), binary],
        'race': [path('check.py'), 'race', binary],
        'crash': [path('check.py'), 'crash', binary],
    }[name]
    env = dict(os.environ, PORT={'race': '15990', 'crash': '15980'}.get(name, '0'))
    p = subprocess.run([sys.executable, '-c', FORK, *map(str, args)], capture_output=True, text=True, env=env)
    lines = (p.stdout + p.stderr).strip().splitlines()
    return p.returncode == 0, '\n'.join(lines[-1:] if p.returncode == 0 else lines[-40:])


def tools(binary, pg):
    """psql and pg_dump against the server, and with a PostgreSQL there and back."""
    if not os.path.exists(os.path.join(os.environ.get('PG_BIN', ''), 'pg_dump')): return True, 'skipped: needs PG_BIN'
    here = os.path.dirname(os.path.abspath(__file__))
    p = subprocess.run([sys.executable, here + '/tools.py', binary, *(['--pg', str(pg)] if pg else [])], capture_output=True, text=True, timeout=900)
    return p.returncode == 0, p.stdout[-3000:] + p.stderr[-2000:]


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument('binary')
    a.add_argument('--pg', type=int)
    a.add_argument('--seconds', type=int, default=40)
    a.add_argument('names', nargs='*')
    a = a.parse_args()
    server_test.BINARY = binary = os.path.abspath(a.binary)
    names = a.names or ['server', 'standby', 'fuzz', 'mutate', 'alone', 'follow', 'leak', 'race', 'crash', 'tools'] + (['diff', 'state', 'copy'] if a.pg else [])
    begin = time.time()
    job = lambda n: [server, n] if n in ('server', 'standby') else [tools, binary, a.pg] if n == 'tools' else [copies.compare, a.pg] if n == 'copy' else [{'mutate': mutate.run, 'alone': mutate.alone, 'follow': mutate.follow}[n], binary, a.seconds] if n in ('mutate', 'alone', 'follow') else [script, binary, n, a.seconds, a.pg]
    with ThreadPoolExecutor(len(names)) as ex:
        jobs = [ex.submit(*job(n)) for n in names]
        results = [(False, ''.join(traceback.format_exception(e))[-3000:]) if (e := j.exception()) else j.result() for j in jobs]
    for name, (ok, text) in zip(names, results): print(f'{"ok    " if ok else "FAILED"} {name}\n' + ''.join(f'       {l}\n' for l in text.splitlines()), end='')
    print(f'{sum(r[0] for r in results)} of {len(names)} passed in {time.time() - begin:.0f} s')
    return all(r[0] for r in results)


if __name__ == '__main__': sys.exit(0 if main() else 1)
