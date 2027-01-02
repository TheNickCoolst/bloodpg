"""Statements of the tests in sql/, changed at random: whatever comes out of that, the server has to answer with rows or with an
error that says what is wrong, never with an internal error, silence, or the end of the connection.

  mutate.py BINARY [--seconds N] [--seed N] [--workers N] [--follow]     ONLY='views ddl': only these files

With --workers 1, nobody can be in the way of anybody, so that there must not be a conflict between transactions.

With --follow, a standby repeats what the server makes of them. The server is killed at the end, and then both have to have
the same in their data directories.
"""
import argparse, contextlib, glob, multiprocessing as mp, os, random, re, shutil, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path[:0] = [os.path.join(HERE, '..', '..', 'bench'), HERE]
import server_test
from fuzz import msg
from server_test import Conn, Failed, Server

TOKEN = re.compile(r"""\$\$.*?\$\$|'(?:[^']|'')*'|"(?:[^"]|"")*"|\$\d+|[A-Za-z_][A-Za-z_0-9]*|\d+(?:\.\d+)?(?:[eE][-+]?\d+)?|\s+|::|<=|>=|<>|!=|\|\||->>|->|#>>|#>|@>|<@|&&|:=|=>|\.\.|.""", re.S)
EXTREME = "0 -1 1 2 null '' ' ' 'x' 2147483647 2147483648 -2147483649 9223372036854775807 9223372036854775808 (-9223372036854775807-1) 1e308 1e-308 1e400 0.1 -0.0 'NaN'::float8 'infinity'::float8 'NaN'::numeric 'infinity'::timestamp '-infinity'::date '0001-01-01 BC'::date '294276-12-31'::timestamp true false '{}' '{1,2}' '{null}' array[]::int[] array[1,null] '[]'::jsonb '{\"a\":[1,{\"b\":null}]}'::jsonb 'null'::jsonb interval'1 mon -1 day 00:00:01' row(1,null) current_date now() 'ß€😀' repeat('ab',1000) '\\x00ff'::bytea".split()
NEVER = re.compile(r'\b(shutdown|pg_sleep|backup|follow|pg_terminate_backend|pg_cancel_backend|pg_promote|set_config|checkpoint|pg_reload_conf)\b|statement_timeout|client_encoding|default_transaction|transaction_timeout|idle_', re.I)


def statements():
    """Those of every file, in their order: the lines between the answers."""
    files = []
    only = os.environ.get('ONLY', '').split()
    for name in sorted(glob.glob(HERE + '/sql/*.sql')):
        if only and os.path.basename(name)[:-4] not in only: continue
        out, cur = [], []
        for line in open(name, encoding='utf-8').read().split('\n'):
            if not cur and (line[:2] in ('= ', '! ', '+ ', '--') or line in ('=', '') or line[:1] == '@' or line[:1] == '\\'): continue
            cur.append(line)
            if line.endswith(';') and '\n'.join(cur).count('$$') % 2 == 0: out.append('\n'.join(cur)[:-1]); cur = []
        files.append([s for s in out if not NEVER.search(s)])
    return [f for f in files if f]


def group(tokens, r):
    """Beginning and end of something in parentheses, or of a single token."""
    opens = [i for i, t in enumerate(tokens) if t == '(']
    if opens and r.random() < 0.6:
        i = r.choice(opens)
        depth = 0
        for j in range(i, len(tokens)):
            depth += (tokens[j] == '(') - (tokens[j] == ')')
            if depth == 0: return i, j + 1
    real = [i for i, t in enumerate(tokens) if not t.isspace()]
    i = r.choice(real) if real else 0
    return i, i + 1


def mutate(sql, other, words, r):
    t = TOKEN.findall(sql)
    for _ in range(r.choice([1, 1, 1, 2, 2, 3, 6])):
        if not t: break
        k = r.random()
        i, j = group(t, r)
        if k < 0.25: t[i:j] = [' ', r.choice(EXTREME), ' ']
        elif k < 0.40: t[i:j] = [' ', r.choice(words), ' ']
        elif k < 0.60:
            o = TOKEN.findall(other)
            a, b = group(o, r)
            t[i:j] = [' ', *o[a:b], ' ']
        elif k < 0.70: del t[i:j]
        elif k < 0.80: t[i:i] = [*t[i:j], r.choice([' ', ', ', ' and ', ' + ', ' || ', '::text', '::int', ' order by ', ' union all '])]
        elif k < 0.86: t[i:j] = ['(', *t[i:j], ')']
        elif k < 0.90: t = t[:i]
        elif k < 0.95:
            a, b = group(t, r)
            if j <= a: t[i:j], t[a:b] = t[a:b], t[i:j]
        elif len(t[i]) > 2: p = r.randrange(len(t[i])); t[i] = t[i][:p] + r.choice(['\\', '%', "''", '€', '\0'[:0], 'a', '9', '$', '"'][:8]) + t[i][p + r.randrange(2):]
    return ''.join(t)


def worker(n, port, seed, seconds, out, alone=False):
    r = random.Random(seed * 1000 + n)
    files = statements()
    every = [s for f in files for s in f]
    words = sorted({w for s in every for w in TOKEN.findall(s) if not w.isspace()})
    end, c, runs, last = time.time() + seconds, None, 0, []
    seen = set()
    def bad(what, sql):
        # Numbers and names differ, the place in the code does not.
        key = re.sub(r'\d+|"[^"]*"', '#', what)[:150]
        if key not in seen: seen.add(key); out.put(('bad', what[:400], sql[:600], last[-2:]))
    while time.time() < end:
        f = r.choice(files)
        if c is None:
            try: c = Conn(port, timeout=20)
            except (OSError, EOFError) as e: out.put(('bad', f'cannot connect: {e!r}', '', last[-3:])); break
        try:
            c.q(f"rollback; drop schema if exists w{n} cascade; create schema w{n}; set search_path = w{n}, public; set statement_timeout = '3s'")
            at = r.randrange(len(f))
            # What comes before makes the tables and functions that the rest needs.
            for i, sql in enumerate(f[:at + 12]):
                if time.time() > end: break
                todo = [sql]
                if i >= at or r.random() < 0.15: todo = [mutate(sql, r.choice(every if r.random() < 0.4 else f), words, r) for _ in range(6)] + ([sql] if i < at else [])
                for q in todo:
                    if NEVER.search(q): continue
                    last.append(q)
                    del last[:-4]
                    runs += 1
                    q = q.replace('\0', '')
                    way = r.random()
                    try:
                        if way < 0.8 or "'" in q and '$1' in q: c.send(q)
                        else: c.s.sendall(msg(b'P', b'\0' + q.encode() + b'\0\0\0') + msg(b'D', b'S\0') + msg(b'B', b'\0' * 8) + msg(b'E', b'\0' * 5) + msg(b'S', b''))
                        # COPY waits for data: some that fits, or none.
                        answer(c, r)
                    except Failed as e:
                        if e.code in ('XX000', 'XX001', '58030') or alone and e.code == '40001': bad(f'{e.code} {e.text}', q)
                        if e.f.get('S') == 'FATAL': raise EOFError
                    except TimeoutError:
                        bad('no answer within 20 s', q)
                        # For example a debugger that shows where the threads are.
                        if os.environ.get('ON_HANG'): subprocess.run([os.environ['ON_HANG'], str(port)])
                        raise EOFError from None
        except (EOFError, ConnectionError) as e:
            bad('the connection was closed', last[-1] if last else '')
            c.s.close()
            c = None
        except (Failed, OSError) as e:
            # Others can hold something that the first statement needs, but not for ever.
            if isinstance(e, Failed) and e.code not in ('40P01', '55P03', '57014', '40001'): bad(f'cannot begin again: {e}', '')
            c.s.close()
            c = None
            time.sleep(0.05)
    out.put(('done', runs))


def answer(c, r):
    err, n = None, 0
    while True:
        t, b = c.read()
        n += 1
        if t == b'E':
            err = Failed(b)
            if err.f['S'] == 'FATAL': raise err
        if t == b'G':
            c.s.sendall((msg(b'd', r.choice([b'1\t2\n', b'1,2\n', b'x\n', b'1\n2\n', b'\\N\t\\N\n', b'"', b'\xff\n'])) if r.random() < 0.7 else b'') + msg(r.choice([b'c', b'f']), b'\0'))
        if t == b'Z':
            c.tx = b
            if err: raise err
            return


def dumps(binary, a, b):
    """What the two data directories have, and the first difference. Sequences may be ahead by what was set aside."""
    out = []
    for d in (a, b):
        p = subprocess.run([binary, '--data', d, '--dump', '-'], capture_output=True, timeout=120)
        if p.returncode: return f'{d}: {p.stderr.decode()[-500:]}'
        out.append([l for l in p.stdout.decode('utf8', 'replace').split('\n') if '.setval(' not in l])
    for i, (x, y) in enumerate(zip(*out)):
        if x != y: return f'line {i}: {x[:300]!r} and on the standby {y[:300]!r}'
    return f'= {len(out[0])} lines' if len(out[0]) == len(out[1]) else f'{len(out[0])} and {len(out[1])} lines'


def follow(binary, seconds, seed=None, workers=None):
    """The same with a standby."""
    from standby import Node
    server_test.BINARY, d = binary, tempfile.mkdtemp(prefix='bloodpg-')
    try:
        with Node(d, 'a', '--memory-limit', '6G', '--max-connections', 200, '--sync', 'off') as a, Node(d, 'b', follow=a) as b:
            ok, text = run(binary, seconds, seed, workers, a)
            at = a.c().one('select pg_current_wal_lsn()')
            time.sleep(0.5)
            number = lambda s: int(s.split('/')[0], 16) << 32 | int(s.split('/')[1], 16)
            end = time.time() + 30
            while number(b.c().one('select pg_last_wal_replay_lsn()')) < number(at) and time.time() < end: time.sleep(0.1)
            said = [l for l in b.text().split('\n') if re.search('not following|can only be read|new copy|panicked', l)][:3]
            a.kill()
            b.end()
            differs = dumps(binary, a.dir, b.dir)
            for l in said + ([] if differs.startswith('=') else [differs]): ok, text = False, text + '\nstandby: ' + l
            text += f'; both have the same {differs[2:]}' if differs.startswith('=') else ''
            return ok, text
    finally: shutil.rmtree(d, ignore_errors=True)


def alone(binary, seconds, seed=None):
    """One session after the other, without anybody else."""
    ok, text = run(binary, seconds, seed, 1)
    return ok, text.replace('mutate:', 'alone:')


def run(binary, seconds, seed=None, workers=None, server=None):
    """Returns whether everything was fine, and what was not."""
    server_test.BINARY = binary
    seed, workers = seed or int(time.time()), workers or min(12, (os.cpu_count() or 4) // 2)
    context = mp.get_context('fork')
    out, found, runs, left = context.Queue(), {}, 0, workers
    with contextlib.nullcontext(server) if server else Server('--memory-limit', '6G', '--max-connections', 200) as s:
        all = [context.Process(target=worker, args=(n, s.port, seed, seconds, out, workers == 1), daemon=True) for n in range(workers)]
        for p in all: p.start()
        end = time.time() + seconds + 60
        while left and time.time() < end:
            try: m = out.get(timeout=1)
            except Exception: continue
            if m[0] == 'done': left -= 1; runs += m[1]
            else: found.setdefault(re.sub(r'\d+|"[^"]*"', '#', m[1])[:150], m)
        for p in all: p.terminate()
        if s.p.poll() is not None: found['the server is gone'] = ('bad', 'the server is gone: ' + s.text()[-1500:], '', [])
        panics = [l for l in s.text().split('\n') if 'panicked at' in l]
    lines = [f'{what}\n    {sql!r}' + ('' if 'closed' not in what else ''.join(f'\n    before: {x!r}'[:400] for x in before)) for _, what, sql, before in found.values()]
    for p in sorted({re.sub(r"thread '[^']*' \(\d+\) ", '', p) for p in panics}): lines.append(p)
    return not found and not panics, '\n'.join(lines + [f'mutate: {runs} statements, seed {seed}, {len(found)} different failures'])


if __name__ == '__main__':
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument('binary')
    a.add_argument('--seconds', type=int, default=40)
    a.add_argument('--seed', type=int)
    a.add_argument('--workers', type=int)
    a.add_argument('--follow', action='store_true')
    a = a.parse_args()
    ok, text = (follow if a.follow else run)(os.path.abspath(a.binary), a.seconds, a.seed, a.workers)
    print(text)
    sys.exit(0 if ok else 1)
