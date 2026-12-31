#!/usr/bin/env python3
"""Work that leaves the amount of data as it is must not need more and more memory.

  leak.py [--seconds N] [-k TEXT] BINARY

Runs each kind of work on a server of its own and compares the resident memory in the second half of the time.
Linux only; needs only Python.
"""
import argparse, os, random, sys, threading, time
from concurrent.futures import ProcessPoolExecutor
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import server_test
from fuzz import msg
from server_test import Conn, Failed, Server

SETUP = "create table t(id int primary key, k int, s text); create index t_k on t(k); create index t_s on t(s, k); insert into t select g, g % 100, 'text number ' || g from generate_series(1, 20000) g"


def update(c, r, n): c.q(f"update t set k = {r.randrange(100)}, s = 'text {r.random()} that is longer than what fits into the value itself' where id between {(a := r.randrange(19900))} and {a + 50}")
def replace(c, r, n):
    """Every client has rows of its own: two that replace the same one would rightly get a duplicate key."""
    c.q(f'delete from t where id = {(a := r.randrange(5000) * 4 + n % 4 + 1)}; insert into t values ({a}, {a % 100}, \'again {n} and some more text to fill it up\')')
def serial_queue(c, r, n):
    """A queue: new rows at one end, old ones leave at the other."""
    a = 1_000_000 + n * 20
    c.q(f"insert into t select g, g % 100, 'job ' || g from generate_series({a}, {a + 19}) g; delete from t where id >= 1000000 and id < {a - 2000}")
def rollback(c, r, n): c.q(f"begin; update t set s = 'gone {n}' where k = {r.randrange(100)}; savepoint a; insert into t values ({5_000_000 + n}, 1, 'x'); rollback to a; rollback")
def connect(c, r, n): x = Conn(c.port, timeout=10); x.q(f'set application_name = \'x{n}\'; select * from t where id = {r.randrange(20000)}'); x.close()
def schema(c, r, n): c.q(f'create table x{c.pid}(a int primary key, b text unique); insert into x{c.pid} select g, g::text from generate_series(1, 200) g; alter table x{c.pid} add column c int default 1; drop table x{c.pid}')
def statements(c, r, n): c.q(f'select id, k + {n} as c{n} from t where id = {n % 20000} and s <> \'{n}\'')
def errors(c, r, n):
    for q in (f'insert into t values ({r.randrange(1, 20000)}, 1, null)', f'select nothing{n} from t', f'select 1 / 0, {n}', f'selec {n}'):
        try: c.q(q)
        except Failed: pass
def prepared(c, r, n): c.prepared(f'select s, k from t where id = $1::int and k <> {n}', str(r.randrange(20000)))
def upsert(c, r, n): c.q(f"insert into t values ({r.randrange(1, 20001)}, 5, 'up {n} with enough text to need memory of its own') on conflict (id) do update set s = excluded.s, k = t.k + 1")
def big_results(c, r, n): c.q('select t.*, repeat(s, 20) from t limit 5000')


WORK = [update, replace, serial_queue, rollback, connect, schema, statements, errors, prepared, upsert, big_results]


def rss(pid):
    with open(f'/proc/{pid}/statm') as f: return int(f.read().split()[1]) * os.sysconf('SC_PAGE_SIZE') / 1e6


def use(binary): server_test.BINARY = binary


def run(work, seconds):
    with Server() as s:
        Conn(s.port).q(SETUP)
        stop, done, bad = [False], [0], []
        def client(i):
            c, r, n = Conn(s.port, timeout=30), random.Random(i), i
            try:
                while not stop[0]: work(c, r, n); n += 4; done[0] += 1
            except Exception as e: bad.append(repr(e))
        ts = [threading.Thread(target=client, args=(i,)) for i in range(4)]
        for t in ts: t.start()
        seen, end = [], time.time() + seconds
        while time.time() < end: time.sleep(0.25); seen.append(rss(s.p.pid))
        stop[0] = True
        for t in ts: t.join()
        rows = int(Conn(s.port).one('select count(*) from t'))
    n = len(seen)
    a, b = max(seen[n // 3:n * 2 // 3]), max(seen[n * 2 // 3:])
    # Buffers settle in the first third. After that, a tenth and 8 MB more are noise; a leak goes on and on.
    leak = b > a * 1.1 + 8
    return work.__name__, leak or bad, f'{done[0]:7} rounds, {rows:6} rows, {seen[0]:6.0f} MB at first, {a:6.0f} in the middle, {b:6.0f} at the end' + ('   LEAK' if leak else '') + (f'   {bad[0]}' if bad else '')


def main():
    p = argparse.ArgumentParser()
    p.add_argument('binary')
    p.add_argument('--seconds', type=int, default=40)
    p.add_argument('-k', default='')
    a = p.parse_args()
    wrong = 0
    jobs = [w for w in WORK if a.k in w.__name__]
    # Processes, or Python itself would be what they wait for.
    with ProcessPoolExecutor(min(6, os.cpu_count() or 2), initializer=use, initargs=(os.path.abspath(a.binary),)) as ex:
        for name, bad, text in ex.map(run, jobs, [a.seconds] * len(jobs)):
            wrong += bool(bad)
            print(f'{name:14}{text}', flush=True)
    print(f'leak: {wrong} of {len(jobs)} kinds of work need more and more memory or failed')
    return not wrong


if __name__ == '__main__': sys.exit(0 if main() else 1)
