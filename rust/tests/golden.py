#!/usr/bin/env python3
"""Fill in what PostgreSQL 17 answers to the statements in tests/sql/*.sql; tests/sql.rs compares bloodpg with that.

  golden.py PORT [FILE...]     PORT: a PostgreSQL 17 with user postgres; everything happens in databases golden_N

A file has statements that end with a semicolon at the end of a line, outside of `$$ .. $$`. `2: ` in front is another session, 1 the default.
What follows a statement is its answer:

  = a|b|~      a row; ~ is NULL, and \\n \\| \\\\ \\~ stand for themselves
  + INSERT 0 1 what was done
  ! 23505      an error

Rows of a statement without ORDER BY are sorted. An answer behind a line `-- differs: reason` is left as it is:
bloodpg answers something else on purpose.
"""
import glob, os, re, socket, struct, sys


class Conn:
    """A minimal client for the simple query protocol."""

    def __init__(self, port, database):
        self.s = socket.create_connection(('127.0.0.1', port))
        self.s.settimeout(300)
        self.buf = b''
        body = struct.pack('!i', 196608) + f'user\0postgres\0database\0{database}\0\0'.encode()
        self.s.sendall(struct.pack('!i', len(body) + 4) + body)
        self.answer()

    def message(self):
        while len(self.buf) < 5 or len(self.buf) < 1 + struct.unpack_from('!i', self.buf, 1)[0]:
            more = self.s.recv(1 << 20)
            if not more: raise EOFError('connection closed')
            self.buf += more
        n = 1 + struct.unpack_from('!i', self.buf, 1)[0]
        m, self.buf = self.buf[:n], self.buf[n:]
        return m[:1], m[5:]

    def answer(self):
        """The lines of the answer, without what depends on the order of rows."""
        out, rows, columns = [], [], False
        while True:
            t, b = self.message()
            if t == b'T': columns = True
            elif t == b'D':
                at, row = 2, []
                for _ in range(struct.unpack_from('!h', b)[0]):
                    n = struct.unpack_from('!i', b, at)[0]
                    at += 4
                    if n < 0: row.append('~')
                    else:
                        v = b[at:at + n].decode()
                        at += n
                        v = v.replace('\\', '\\\\').replace('\n', '\\n').replace('|', '\\|')
                        row.append('\\~' if v == '~' else v)
                rows.append('= ' + '|'.join(row))
            elif t == b'C':
                tag = b[:-1].decode()
                # SELECT 3 follows from the rows.
                out += [(rows, None if tag.startswith('SELECT') and columns else '+ ' + tag)]
                rows, columns = [], False
            elif t == b'E':
                code = next(f[1:] for f in b.split(b'\0') if f[:1] == b'C').decode()
                out.append((rows, '! ' + code))
                rows, columns = [], False
            elif t == b'I': out.append(([], '+ '))
            elif t == b'Z': return out

    def run(self, sql):
        b = sql.encode() + b'\0'
        self.s.sendall(b'Q' + struct.pack('!i', len(b) + 4) + b)
        return self.answer()


def lines_of(sql, answer):
    out = []
    for rows, end in answer:
        out += rows if 'order by' in sql.lower() else sorted(rows)
        if end: out.append(end.rstrip())
    return out


def parse(text):
    """Parts of a file: (lines of a statement or comment, lines of its answer, is it a statement)."""
    parts, cur = [], []
    for line in text.splitlines():
        if cur:
            cur.append(line)
        elif line[:2] in ('= ', '+ ', '! ') or line in ('=', '+'):
            parts[-1][1].append(line)
            continue
        elif not line.strip() or line.startswith('--'):
            parts.append(([line], [], False))
            continue
        else:
            cur = [line]
        # A semicolon between `$$` and `$$` belongs to the body of a function.
        if line.rstrip().endswith(';') and '\n'.join(cur).count('$$') % 2 == 0:
            parts.append((cur, [], True))
            cur = []
    assert not cur, f'no semicolon at the end: {cur[0]}'
    return parts


def main():
    port, files = int(sys.argv[1]), sys.argv[2:]
    files = files or sorted(glob.glob(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'sql', '*.sql')))
    for i, path in enumerate(files):
        admin = Conn(port, 'postgres')
        admin.run(f'drop database if exists golden_{i} with (force)')
        admin.run(f"create database golden_{i} template template0 locale_provider builtin builtin_locale 'C.UTF-8' locale 'C.UTF-8'")
        conns, out, kept, changed, n = {}, [], False, 0, 0
        for lines, answer, is_sql in parse(open(path).read()):
            out += lines
            if not is_sql:
                kept = lines[0].startswith('-- differs')
                continue
            m = re.match(r'(\d): ', lines[0])
            sql = '\n'.join(lines)[3 if m else 0:].rstrip().removesuffix(';')
            session = m[1] if m else '1'
            if session not in conns:
                conns[session] = Conn(port, f'golden_{i}')
                conns[session].run("set timezone = 'UTC'")
            got = lines_of(sql, conns[session].run(sql))
            n += 1
            if not kept and got != answer: changed += 1
            out += answer if kept else got
            kept = False
        for c in conns.values(): c.s.close()
        with open(path, 'w') as f: f.write('\n'.join(out) + '\n')
        admin.run(f'drop database golden_{i} with (force)')
        print(f'{os.path.basename(path)}: {n} statements, {changed} answers changed')


if __name__ == '__main__': main()
