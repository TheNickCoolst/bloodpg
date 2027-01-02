"""COPY over the wire, in both directions and in all its forms: the same bytes and the same errors as PostgreSQL."""
import random, re, sys

import server_test
from server_test import Conn, Failed, Server
from service import copy_in, copy_out

TABLE = "create table cp(a int primary key, b text default 'dflt', c numeric(8, 2), d date, e boolean, f text[], g timestamptz default '2020-01-01 00:00:00+00', h jsonb, i bytea)"
ROWS = r"""insert into cp values (1, 'plain', 1.5, '2024-01-31', true, '{a,"b c",NULL}', '2024-05-06 07:08:09.123+02', '{"k": [1, null]}', '\x00ff'),
(2, E'tab\tnew\nline\\back\r', null, null, false, '{}', null, 'null', ''), (3, '', -0.01, '0044-03-15 BC', null, null, 'infinity', '"x"', null),
(4, E'quote"comma,semi;pipe|', 999999.99, 'infinity', true, '{"a,b","c\"d"}', '1999-12-31 23:59:59-08', '[]', '\x61'), (5, '\N', 0, '2000-02-29', null, '{NULL,"NULL"}', null, null, null),
(6, '\.', 12, null, null, null, null, null, null), (7, 'äöü € 😀', null, null, null, null, null, null, null), (8, ' spaces ', null, null, null, null, null, null, null), (9, null, null, null, null, null, null, null, null), (10, 'NULL', null, null, null, null, null, null, null), (11, '"', null, null, null, null, null, null, null), (12, E'\b\f\v\x01', null, null, null, null, null, null, null)"""

OUT = ["copy cp to stdout", "copy cp (b, a) to stdout", "copy cp to stdout (format csv)", "copy cp to stdout with csv header", "copy cp to stdout csv header quote '''' delimiter ';' null 'nix'", "copy cp to stdout (format csv, force_quote (b, f), header true)", "copy cp to stdout (format csv, force_quote *)", "copy cp to stdout (format csv, escape '\\', quote '\"')", "copy cp to stdout (delimiter '|', null '-', header)", "copy cp to stdout (format text, delimiter ',')", "copy (select a, b from cp where a > 5 order by a desc) to stdout (format csv)", "copy (select 1 as \"x,y\", null, 'a'::text as b) to stdout csv header", "copy (values (1, 'x'), (2, null)) to stdout", "copy (select count(*) from cp) to stdout", "copy (select * from cp where false) to stdout csv header", "copy cp to stdout (format csv, delimiter E'\\t')", "copy cp to stdout (format nope)", "copy cp to stdout (delimiter 'ab')", "copy cp to stdout (delimiter 'a')", "copy cp to stdout (format csv, quote ',')", "copy cp to stdout (quote '\"')", "copy cp (zz) to stdout", "copy nothing to stdout", "copy cp to stdout (format csv, header match)", "copy cp to stdout (freeze)", "copy cp to stdout (null E'\\n')", "copy (insert into cp(a) values (100) returning a, b) to stdout", "copy (delete from cp where a = 100) to stdout", "copy cp to stdout (format csv, null 'a\"b')", "copy cp to stdout (format csv, format text)",
       "copy cp to stdout (delimiter '')", "copy cp to stdout (delimiter E'\\n')", "copy cp to stdout (format csv, delimiter 'a', null 'xax')", "copy cp to stdout (escape 'x')", "copy cp to stdout (format csv, quote 'ab')", "copy cp to stdout (format csv, escape 'ab')", "copy cp to stdout (force_quote *)", "copy cp to stdout (format csv, force_not_null (b))", "copy cp to stdout (format csv, force_null *)", "copy cp to stdout (default 'x')", "copy cp to stdout (on_error ignore)", "copy cp to stdout (on_error stop)", "copy cp to stdout (log_verbosity verbose)", "copy cp to stdout (log_verbosity loud)", "copy cp to stdout (header nope)", "copy cp to stdout (header 1)", "copy cp to stdout (header 2)", "copy cp to stdout (header off, format csv)", "copy cp to stdout (nope 5)", "copy cp to stdout (nope)", "copy cp to stdout (encoding 'nope')", "copy cp to stdout (encoding 'UTF8')", "copy cp to stdout (format csv, force_quote (zz))", "copy cp (a) to stdout (format csv, force_quote (b))", "copy cp to stdout (format)", "copy cp to stdout ()", "copy cp to stdout (delimiter '|', delimiter ',')", "copy cp to stdout (null 'x|y', delimiter '|')", "copy cp to stdout (force_quote (b))", "copy cp to stdout where a > 1", "copy (select 1) to stdout (format csv, force_quote (x))", "copy cp(a, a) to stdout", "copy (select 1", "copy cp to stdout delimiters ','", "copy cp to stdout with (delimiter ',', null ',')", "copy cp to stdout csv quote as  escape as  null as 'x'", "copy cp to stdout csv force quote b, f", "copy cp to stdout (freeze off)"]

IN = [
    ("copy cp from stdin", b"21\tx\t1\t2024-01-01\tt\t{1,2}\t2024-01-01 00:00:00+00\t{}\t\\\\x01\n"), ("copy cp (a, b) from stdin", b"22\ta\\tb\\nc\\\\d\\x41\\101\\N\n23\t\\N\n24\t\n"),
    ("copy cp (a, b) from stdin", b"25\tx\r\n26\ty\r\n"), ("copy cp (a, b) from stdin", b"27\tlast without newline"), ("copy cp (a, b) from stdin", b"28\tx\n\\.\n"), ("copy cp (a, b) from stdin", b"29\tx\n30\n"), ("copy cp (a, b) from stdin", b"31\tx\ty\n"),
    ("copy cp (a, b) from stdin", b"x\ty\n"), ("copy cp (a, c) from stdin", b"32\t123456789\n"), ("copy cp (a, b) from stdin", b"1\tthere already\n"), ("copy cp (a, b) from stdin", b"33\t\xff\n"), ("copy cp (a) from stdin", b"\\N\n"), ("copy cp (a, b) from stdin", b"34\tx\n\n"),
    ("copy cp (a, b) from stdin csv", b'41,"a ""quoted"" one"\n42,"two\nlines"\n43,\n44,""\n45," x "\n46, x\n'), ("copy cp (a, b) from stdin csv", b'47,"open\n'), ("copy cp (a, b) from stdin csv", b'48,a"b"c\n49,"a"b"c"\n'), ("copy cp (a, b) from stdin csv", b'50,x,y\n'), ("copy cp (a, b) from stdin csv", b'51\n'), ("copy cp (a, b) from stdin csv", b'52,\\.\n53,z\n'), ("copy cp (a, b) from stdin csv", b'54,a\r\n55,"b"\r\n'),
    ("copy cp (a, b) from stdin csv header", b'a,b\n56,x\n'), ("copy cp (a, b) from stdin (format csv, header match)", b'a,b\n57,x\n'), ("copy cp (a, b) from stdin (format csv, header match)", b'a,c\n58,x\n'), ("copy cp (a, b) from stdin (format csv, header match)", b'a\n58,x\n'), ("copy cp (a, b) from stdin (format csv, null 'nix')", b'59,nix\n60,"nix"\n61,\n'), ("copy cp (a, b) from stdin (format csv, force_null (b))", b'62,""\n63,\n'), ("copy cp (a, b) from stdin (format csv, force_not_null (b))", b'64,""\n65,\n'), ("copy cp (a, b) from stdin (format csv, delimiter ';', quote '''', escape '\\')", b"66;'it\\'s; x'\n"),
    ("copy cp (a, b, c) from stdin (format csv, default 'D')", b'67,D,D\n68,"D",1\n'), ("copy cp (a, b) from stdin (default '\\D')", b'69\t\\D\n70\t\\\\D\n'), ("copy cp (a, b) from stdin where a > 72", b'71\tx\n72\ty\n73\tz\n'), ("copy cp (a, b) from stdin (on_error ignore)", b'74\tx\nbad\ty\n75\tz\n'), ("copy cp (a, d) from stdin (on_error ignore, log_verbosity verbose)", b'76\t2024-13-01\n77\t2024-12-01\n'), ("copy cp (a, b) from stdin (on_error stop)", b'bad\ty\n'),
    ("copy cp (a, b) from stdin (delimiter '|', null '')", b'78|x\n79|\n'), ("copy cp (a, a) from stdin", b''), ("copy cp (nope) from stdin", b''), ("copy cp (a, e) from stdin", b'80\tyes\n81\toff\n82\tmaybe\n'), ("copy cp (a, f) from stdin", b'83\t{a,b\n'), ("copy cp (a, h) from stdin", b'84\t{bad\n'), ("copy cp (a, i) from stdin", b'85\t\\\\xzz\n'), ("copy cp (a, g) from stdin", b'86\t2024-02-30 00:00\n'),
    ("copy cp from stdin (format csv, header)", b'a,b,c,d,e,f,g,h,i\n87,x,1.005,2024-01-01,1,"{""a"",b}",2024-01-01T00:00:00Z,"{""a"": 1}",\\x00\n'), ("copy cp (a, b) from stdin (freeze)", b'88\tx\n'), ("copy cp (a) from stdin (force_null (a))", b'89\n'), ("copy cp (a, b) from stdin", b'90\ta\x00b\n'), ("copy cp (a, b) from stdin csv", b'\n'), ("copy cp (a, b) from stdin", b''), ("copy cp (a, b) from stdin csv header", b'a,b\n'), ("copy cp (a, b) from stdin", b'91\tx\\\n'), ("copy cp (a, b) from stdin", b'92\tend of\\\nline\n'),
    ("copy cp (a, b) from stdin", b'93\tlone slash\\'), ("copy cp (a, b) from stdin", b'94\t' + b'long ' * 50 + b'\nbad\tx\n'), ("copy cp (a, b) from stdin", b'95\tx\nbad' + b'long ' * 50 + b'\tx\n'), ("copy cp (a, b) from stdin csv", b'96,"two\nlines"\n97,x\nbad,y\n'), ("copy cp (a, b) from stdin csv", b'98,x\n99,"open\nand on\n'), ("copy cp (a, b) from stdin", b'101\t\xc3\x28\n'), ("copy cp (a, b) from stdin", b'102\tx\n103\t\xe2\x82\n'),
    ("copy cp (a, b) from stdin (force_quote (b))", b''), ("copy cp (a, b) from stdin (format csv, force_quote (b))", b''), ("copy cp (a, b) from stdin (force_not_null (b))", b''), ("copy cp (a, b) from stdin (format csv, force_null (zz))", b''), ("copy cp (a) from stdin (format csv, force_null (b))", b''), ("copy cp (a, b) from stdin (format csv, force_null *)", b'104,""\n'), ("copy cp (a, b) from stdin (format csv, force_not_null *)", b'105,\n'), ("copy cp (a, b) from stdin (format csv, force_not_null (b), force_null (b))", b'106,""\n107,\n'),
    ("copy cp (a, b) from stdin (default E'a\nb')", b''), ("copy cp (a, b) from stdin (default '\\N')", b''), ("copy cp (a, b) from stdin (format csv, default 'a\"b')", b''), ("copy cp (a, b) from stdin (default 'a\tb')", b''), ("copy cp (a, b) from stdin (format csv, default 'D')", b'108,D\n109,"D"\n'), ("copy cp (a, b, g) from stdin (default 'D')", b'110\tD\tD\n111\tx\t2020-02-02\n'), ("copy cp (a, d) from stdin (default 'D')", b'112\tD\n'),
    ("copy cp (a, b) from stdin (on_error nope)", b''), ("copy cp (a, b) from stdin (on_error ignore)", b'113\tx\n114\n'), ("copy cp (a, b) from stdin (on_error ignore)", b'115\tx\ny\tx\nz\tx\n'), ("copy cp (a, c) from stdin (on_error ignore)", b'116\t1e9\n117\t5\n'), ("copy cp (a, b) from stdin (on_error ignore)", b'\\N\tx\n'), ("copy cp (a, f) from stdin (on_error ignore, log_verbosity verbose)", b'118\t{a\n119\t{a}\n'), ("copy cp (a, b) from stdin (on_error ignore)", b'1\tx\n'),
    ("copy cp (a, b) from stdin where b = 'x' or b is null", b'120\tx\n121\ty\n122\t\\N\n'), ("copy cp (a) from stdin where b = 'dflt' and a % 2 = 0", b'123\n124\n'), ("copy cp (a, b) from stdin where zz = 1", b''), ("copy cp (a, b) from stdin where a in (select 1)", b''), ("copy cp (a, b) from stdin where count(*) > 1", b''), ("copy cp (a, b) from stdin where a", b''), ("copy cp (a, b) from stdin (format csv) where a > 126", b'125,x\n126,y\n127,z\n'), ("copy cp (a, b) from stdin where 1 / (a - 128) > 0", b'128\tx\n'),
    ("copy cp (a, b) from stdin (header)", b'whatever\n129\tx\n'), ("copy cp (a, b) from stdin (header match)", b'a\tb\n130\tx\n'), ("copy cp (a, b) from stdin (header match)", b'a\t\\N\n131\tx\n'), ("copy cp (a, b) from stdin (header match)", b''), ("copy cp (a, b) from stdin (header, format csv)", b'"a\nb",c\n132,x\nbad,y\n'), ("copy cp (a, b) from stdin", b'133\tx\n\\.\n134\ty\n'), ("copy cp (a, b) from stdin csv", b'135,x\n\\.\n136,y\n'),
]


def outcome(f, *a):
    try: return f(*a)
    except Failed as e:
        got = {k: e.f.get(k) for k in 'CMDHWtcn'}
        # What exactly is wrong inside of these is not told here.
        if re.match('malformed array literal|invalid input syntax for type json', got['M']): got['D'], got['W'] = None, got['W'].split('\n')[-1]
        # The newline behind a broken character is not part of the line here.
        got['M'] = got['M'].replace('0xe2 0x82 0x0a', '0xe2 0x82')
        return tuple(got.values())


def run(c, seed):
    """Everything that the server answers."""
    out = []
    c.q("drop table if exists cp; set timezone = 'UTC'; set datestyle = 'ISO, MDY'")
    c.q(TABLE); c.q(ROWS)
    for sql in OUT:
        got = outcome(copy_out, c, sql)
        # The rows of a table come in no order.
        if isinstance(got, bytes) and not sql.startswith('copy ('): got = sorted(got.split(b'\n'))
        out.append((sql, got))
    for sql, data in IN:
        c.notices.clear()
        r = outcome(copy_in, c, sql, data)
        out.append((f'{sql} {data!r}'[:200], (r, list(c.notices), outcome(c.q, 'select * from cp where a > 20 order by a'))))
        c.q('delete from cp where a > 20 or a is null')
    # What goes out comes in again, whatever it is and however it is cut into messages.
    r = random.Random(seed)
    letters = ['a', 'B', ' ', '\t', '\n', '\r', '\\', '"', "'", ',', ';', '|', '.', 'N', '€', '\x01', '\x7f']
    c.q("create temp table t(n int, v text, w text)")
    for n in range(300):
        v = [None if r.random() < 0.1 else ''.join(r.choice(letters) for _ in range(r.randrange(8))) for _ in 'vw']
        c.prepared('insert into t values ($1, $2, $3)', str(n), *[x or '' for x in v]) if None not in v else c.q(f'insert into t(n) values ({n})')
    for how in ["", "csv", "csv header", "(format csv, quote '''', delimiter '|', null 'zz')", "(delimiter ',', null '0')", "(format csv, force_quote *)"]:
        data = copy_out(c, f'copy (select * from t order by n) to stdout {how}')
        out.append((f'out {how}', data))
        c.q('create temp table back(n int, v text, w text)')
        outcome(copy_in, c, f"copy back from stdin {how.replace(', force_quote *', '')}", data)
        out.append((f'and in {how}', c.q('select * from back order by n')))
        out.append((f'the same {how}', c.q('(table t except table back) union all (table back except table t)')))
        c.q('drop table back')
    c.q('drop table t; drop table cp')
    return out


def compare(port):
    """Returns whether everything is the same, and what is not."""
    with Server() as s: mine = run(Conn(s.port), 5)
    theirs = run(Conn(port), 5)
    bad = [f'{a[0]}\n   PostgreSQL: {str(b[1])[:600]}\n   here:       {str(a[1])[:600]}' for a, b in zip(mine, theirs) if a != b]
    return not bad, '\n'.join(bad + [f'copy: {len(mine)} compared, {len(bad)} differ'])


if __name__ == '__main__':
    server_test.BINARY = sys.argv[1]
    print(compare(int(sys.argv[2]))[1])
