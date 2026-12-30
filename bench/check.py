#!/usr/bin/env python3
"""Checks of a running bloodpg that unit tests cannot do.

  check.py race  BINARY   readers never miss rows or see half a transaction while others write
  check.py crash BINARY   every confirmed commit survives a crash, also in the middle of a checkpoint

Needs psql and pgbench (PG_BIN, default bench/ref-pg/.../bin) and writes below bench/data/check.
"""
import os, re, shutil, subprocess, sys, threading, time
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.environ.get('PG_BIN', ROOT + '/bench/ref-pg/postgresql-17.2.0-x86_64-unknown-linux-gnu/bin') + '/'
ENV = dict(os.environ, LD_LIBRARY_PATH=ROOT + '/bench/ref-pg/extra-lib/usr/lib/x86_64-linux-gnu')
DATA = ROOT + '/bench/data/check/'
PORT = int(os.environ.get('PORT', '15990'))

def conn(port): return ['-h', '127.0.0.1', '-p', str(port), '-U', 'postgres']
def psql(port, sql): return subprocess.run([BIN + 'psql', '-X', '-qtA', *conn(port), '-d', 'postgres', '-c', sql], env=ENV, capture_output=True, text=True)
def pgbench(port, *a): return subprocess.run([BIN + 'pgbench', *a, *conn(port), 'postgres'], env=ENV, capture_output=True, text=True)

class Server:
    def __init__(s, binary, port, data, sync='on'):
        s.port = port
        s.data = data
        s.p = subprocess.Popen([binary, '--data', data, '--port', str(port), '--sync', sync], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        while psql(port, 'select 1').returncode:
            if s.p.poll() is not None: sys.exit('server ended')
            time.sleep(0.01)
    def stop(s):
        psql(s.port, 'shutdown')
        s.p.wait()

def fresh(name):
    shutil.rmtree(DATA + name, ignore_errors=True)
    os.makedirs(DATA, exist_ok=True)
    return DATA + name

def script(name, text):
    with open(DATA + name, 'w') as f: f.write(text)
    return DATA + name

def race(binary, seconds=8):
    s = Server(binary, PORT, fresh('race'), 'off')
    pgbench(PORT, '-i', '-q', '-s', '2')
    psql(PORT, "create table hot(id int primary key, v int, t text); insert into hot select g,0,'x'||g from generate_series(1,20) g;"
               "create table mv(id int primary key, v int); insert into mv select g,100 from generate_series(1,1000) g; create index mv_v on mv(v)")
    hot = script('hot.sql', "\\set id random(1,20)\nupdate hot set v=v+1, t='y'||:id where id=:id;\n")
    move = script('move.sql', "\\set a random(1,1000)\n\\set b random(1,1000)\nbegin;\nupdate mv set v=v-1 where id=:a;\nupdate mv set v=v+1 where id=:b;\ncommit;\n")
    errors = []
    def load(*a):
        r = pgbench(PORT, '-n', *a, '-T', str(seconds))
        if 'ERROR' in r.stderr: errors.append(r.stderr[-200:])
    threads = [threading.Thread(target=load, args=a) for a in [('-N', '-c8', '-j4'), ('-c4', '-j4', '-f', hot), ('-c4', '-j2', '-f', move)]]
    for t in threads: t.start()
    rounds, wrong, end = 0, 0, time.time() + seconds - 1
    q = ("select count(*) from pgbench_accounts; select count(*) from hot where t<>''; select sum(v) from mv; select count(*),sum(v) from mv where v>-100000;"
         "select count(*) from (select distinct id from mv) q; select sum(c) from (select v,count(*) c from mv group by v) q")
    while time.time() < end:
        got = psql(PORT, q).stdout.split()
        rounds += 1
        if got != ['200000', '20', '100000', '1000|100000', '1000', '1000']:
            wrong += 1
            print('wrong', got)
    for t in threads: t.join()
    s.stop()
    print(f'race: {rounds} rounds, {wrong} wrong, errors: {errors or "none"}')
    return wrong == 0 and not errors and rounds > 20

def crash(binary, rounds=8):
    s = Server(binary, PORT, fresh('crash'))
    psql(PORT, "create table hot(id int primary key, v bigint, t text); insert into hot select g,0,'' from generate_series(1,4) g; create table log(k int primary key, h int);"
               "create table acc(id int primary key, bal numeric(12,2)); insert into acc select g,100 from generate_series(1,50) g; create index acc_b on acc(bal)")
    pgbench(PORT, '-i', '-q', '-s', '2')
    stop, acked, errors = threading.Event(), [], []
    def writer(t):
        p = subprocess.Popen([BIN + 'psql', '-X', '-qtA', *conn(PORT), '-d', 'postgres'], env=ENV, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1)
        n = 0
        while not stop.is_set():
            n += 1
            k, h, back = t * 1000000 + n, n % 4 + 1, n % 9 == 0
            a, b = sorted(((n * 7 + t) % 50 + 1, (n * 13 + t) % 50 + 1))
            p.stdin.write(f"begin; update hot set v=v+1,t='k{k}' where id={h}; insert into log values({k},{h}); update acc set bal=bal-1.25 where id={a}; "
                          f"update acc set bal=bal+1.25 where id={b}; {'rollback' if back else 'commit'}; select 'ok';\n")
            while (line := p.stdout.readline()) and line != 'ok\n': errors.append(line.strip())
            if not line: return
            if not back: acked.append(k)
        p.stdin.close()
        p.wait()
    def checkpoints():
        while not stop.is_set():
            if psql(PORT, 'checkpoint').returncode: errors.append('checkpoint failed')
            time.sleep(0.05)
    threads = [threading.Thread(target=writer, args=(t,)) for t in range(12)] + [threading.Thread(target=checkpoints)]
    for t in threads: t.start()
    files = lambda: sorted((e.name, e.inode()) for e in os.scandir(s.data) if not e.name.startswith('.'))
    bad = during = 0
    for r in range(rounds):
        time.sleep(0.7)
        # Links freeze the set of files at one moment; every second image is taken inside a checkpoint.
        while True:
            confirmed, links, now = list(acked), fresh('links'), files()
            os.mkdir(links)
            try:
                for name, _ in now: os.link(f'{s.data}/{name}', f'{links}/{name}')
            except FileNotFoundError: continue
            if files() == now and (r % 2 == 0 or any(n == 'pg_wal.old' for n, _ in now)): break
        during += os.path.exists(links + '/pg_wal.old')
        c = Server(binary, PORT + 1, shutil.copytree(links, fresh('image')))
        found = set(psql(PORT + 1, 'select k from log').stdout.split())
        state = psql(PORT + 1, "select (select count(*) from log)-(select sum(v) from hot), (select sum(bal) from acc), (select count(*) from acc),"
                               "(select count(*) from hot h where v<>(select count(*) from log l where l.h=h.id)), (select count(*) from pgbench_accounts)").stdout.strip()
        c.stop()
        lost = [k for k in confirmed if str(k) not in found]
        ok = not lost and state == '0|5000.00|50|0|200000'
        bad += not ok
        print(f'image {r}: {len(confirmed)} confirmed, {len(found)} found, {len(lost)} lost, state {state}{"" if ok else "  <- WRONG"}', flush=True)
    stop.set()
    for t in threads: t.join()
    s.stop()
    print(f'crash: {bad} of {rounds} images wrong, {during} taken inside a checkpoint, errors: {set(errors) or "none"}')
    return bad == 0 and not errors

if __name__ == '__main__':
    if len(sys.argv) != 3 or sys.argv[1] not in ('race', 'crash'): sys.exit(__doc__)
    sys.exit(0 if {'race': race, 'crash': crash}[sys.argv[1]](os.path.abspath(sys.argv[2])) else 1)
