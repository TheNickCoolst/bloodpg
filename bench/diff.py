#!/usr/bin/env python3
"""The same statements on PostgreSQL and bloodpg must give the same rows. A refusal is fine, a wrong answer is not.

  diff.py [--seconds N] [--seed N] [--only TEXT] [--errors] PG_PORT BINARY

PG_PORT is a running PostgreSQL 17 with user postgres; everything happens in the tables t and u of
its database `bloodpg_compare`. BINARY is started on a free port. Statements are made from templates and typed values; every
template that gives different answers is printed once, with an example. --errors also lists what PostgreSQL can do
and bloodpg refuses. Needs only Python.
"""
import argparse, collections, multiprocessing as mp, os, random, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import server_test
from server_test import Conn, Failed, Server

V = {
    'T': ["''", "'abc'", "'Äöü ß'", "'日本語'", "'a,b,,c'", "'  x y '", "'A_b%c'", "'😀x'", "'123'", "'x\\y'", "'aaa'", 's'],
    'P': ["'%b%'", "'_b_'", "'a%'", "'%'", "''", "'A\\_b%'", "'___'", "'%ö_'", "'%ß'", "'a%a'"],
    'R': ["'^a'", "'b'", "'^.$'", "'^.{3}$'", "'[a-c]+'", "'[^a]'", "'\\d+'", "'(a|b)c'", "'ö'", "'[[:alpha:]] '", "'a{2}'", "'^$'", "'x?y'", "'^\\w+$'"],
    'I': ['0', '1', '-1', '2', '3', '-3', '7', '100', '2147483647', 'i', 'id'],
    'B': ['0', '5', '-7', '9223372036854775807', '3000000000', 'b'],
    'N': ['0.0', '1.5', '-1.5', '2.5', '0.05', '-123.456', '1234567890.123456789', '1e10', '100.00', 'n'],
    'F': ['0::float8', '1.5::float8', '-2.5::float8', '3.5::float8', '1e20::float8', '1e-7::float8', "'NaN'::float8", "'Infinity'::float8", 'f'],
    'D': ["date '2024-02-29'", "date '2023-12-31'", "date '1999-01-01'", "date '0044-03-15 BC'", "date 'infinity'", 'd'],
    'S': ["timestamp '2024-03-31 23:59:59.5'", "timestamp '1969-12-31 23:00:00'", "timestamp '2000-01-01'", "timestamp '0001-01-01 BC'", 'ts'],
    'Z': ["timestamptz '2024-01-31 12:00:00+00'", "timestamptz '2024-06-30 01:02:03.456789+05:30'", 'tz'],
    'V': ["interval '1 day'", "interval '1 month'", "interval '-3 hours'", "interval '1 year 2 months 3 days 04:05:06.7'", "interval '90 minutes'"],
    'O': ['true', 'false', 'null::bool', 'bo', 'i > 3', 'i is null'],
    'J': ["'{\"a\": [1, 2, {\"b\": null}], \"c\": \"x\"}'::jsonb", "'[1, \"two\", true]'::jsonb", "'{}'::jsonb", 'j'],
    'A': ["array['a','b','c']", "array['x']", "'{}'::text[]", "array['a b', null, '\"q\"']"],
    'U': ["'year'", "'month'", "'day'", "'hour'", "'week'", "'quarter'", "'decade'", "'century'", "'minute'", "'second'", "'milliseconds'"],
    'X': ['year', 'month', 'day', 'hour', 'minute', 'second', 'dow', 'isodow', 'doy', 'week', 'isoyear', 'quarter', 'epoch', 'decade', 'century', 'millennium', 'milliseconds', 'microseconds'],
    'C': ['id', 'i', 'b', 's', 'n', 'f', 'd', 'ts', 'tz', 'bo'],
    'K': ['1', '2', '5', '1000'],
}
# Capital letters in braces are values of that kind.
SCALAR = '''left({T}, {I}) | right({T}, {I}) | substr({T}, {I}) | substr({T}, {I}, {K}) | substring({T} from {K} for {K}) | lpad({T}, {K}, {T}) | rpad({T}, {K}, {T}) | lpad({T}, 7) | repeat({T}, {K}) | reverse({T}) | replace({T}, {T}, {T}) | split_part({T}, ',', {K}) | split_part({T}, ',', -1)
 | strpos({T}, {T}) | position({T} in {T}) | ascii({T}) | chr(228) | upper({T}) | lower({T}) | initcap({T}) | trim({T}) | trim(both 'ax' from {T}) | ltrim({T}, 'a ') | rtrim({T}, 'c ') | length({T}) | octet_length({T}) | bit_length({T}) | md5({T}) | quote_ident({T}) | quote_literal({T}) | to_hex({I}) | to_hex({B})
 | starts_with({T}, {T}) | concat({T}, {I}, {O}, null, {N}) | concat_ws('-', {T}, null, {I}) | {T} || {T} | {T} || {I} | {T} like {P} | {T} not like {P} | {T} ilike {P} | {T} ~ {R} | {T} ~* {R} | {T} !~ {R}
 | {I} + {I} | {I} - {I} | {I} * {I} | {I} / {I} | {I} % {I} | {B} + {I} | {B} * {I} | {B} / {I} | {N} + {N} | {N} - {N} | {N} * {N} | {N} / {N} | {N} % {N} | {N} / {I} | {F} + {F} | {F} * {F} | {F} / {F} | {F} - {I} | {F} + {N} | - {N} | - {F}
 | abs({I}) | abs({N}) | abs({F}) | sign({N}) | sign({F}) | floor({N}) | ceil({N}) | floor({F}) | ceil({F}) | round({N}) | round({F}) | round({N}, {K}) | round({N}, -1) | trunc({N}) | trunc({N}, 1) | trunc({F}) | mod({I}, {I}) | mod({N}, {N}) | div({N}, {N}) | sqrt({F}) | round(cbrt({K}::float8)::numeric, 9) | power({F}, 2::float8) | exp(1::float8) | ln({F}) | log({F})
 | greatest({I}, {I}, {N}) | least({T}, {T}) | greatest({D}, {D}) | coalesce({T}, 'z') | nullif({I}, {I}) | nullif({T}, {T})
 | {I} = {I} | {I} < {N} | {N} = {N} | {T} < {T} | {T} = {T} | {F} = {F} | {F} > {F} | {D} < {D} | {D} = {S} | {S} < {Z} | {O} and {O} | {O} or {O} | not {O} | {O} is true | {O} is not false | {O} is unknown | {T} is null | {I} is distinct from {I} | {T} is not distinct from null
 | {I} between {I} and {I} | {T} between {T} and {T} | {I} not between {I} and {I} | {I} in ({I}, {I}, null) | {I} not in ({I}, {I}) | {T} in ({T}, {T}) | {I} = any(array[{I}, {I}]) | {I} <> all(array[{I}, {I}])
 | {D} + {K} | {D} - {K} | {D} - {D} | {D} + {V} | {S} + {V} | {S} - {V} | {Z} - {V} | {S} - {S} | {Z} - {Z} | {D}::timestamp | {S}::date | {Z}::date | {S}::text | {D}::text | {Z}::text | {S}::timestamp(0) | {V}::text
 | extract({X} from {S}) | extract({X} from {Z}) | extract({X} from {D}) | extract({X} from {V}) | extract(epoch from ({S} - {S})) | date_part({U}, {S}) | date_trunc({U}, {S}) | date_trunc({U}, {Z}) | date_trunc({U}, {D})
 | {I}::text | {N}::text | {F}::text | {O}::text | {N}::int | {F}::int | {N}::bigint | {F}::bigint | {I}::float8 | {N}::float8 | {F}::numeric | {N}::numeric(12,1) | {F}::real | {T}::varchar(2) | '12'::int | ' 12 '::int | '1.50'::numeric | 't'::bool | 'off'::bool | {I}::bool | {O}::int | '2024-02-30'::date | {I}::smallint
 | {J} -> 'a' | {J} ->> 'c' | {J} -> 0 | {J} ->> 1 | {J} -> 'a' -> 1 | {J}::text | jsonb_typeof({J}) | {J} = {J} | {J} -> 'zz' is null
 | {A} || {A} | {A} || 'z'::text | array_length({A}, 1) | cardinality({A}) | {A} @> {A} | {A} <@ {A} | {A} = {A} | ({A})[1] | ({A})[2] | ({A})[9] | array_to_string({A}, ',') | 'a' = any({A}) | array_upper({A}, 1)
 | case when {O} then {T} else {T} end | case {I} when 1 then 'one' when null then 'null' else 'other' end | case when {O} then {I} end'''
CASES = [c.strip() for c in re.split(r'\s\|\s(?!\|)', SCALAR.replace('\n', ' ')) if c.strip()]
WHERE = '''{I} < {I} | i = {I} | i <> {I} | s = {T} | s <> {T} | s like {P} | s ilike {P} | s ~ {R} | n > {N} | n = {N} | f < {F} | f = {F} | d >= {D} | ts < {S} | tz > {Z} | bo | not bo | bo is not true | i is null | i in (1, 2, null) | i not in (1, 2) | i not in (1, null) | id between 3 and {K} | i = 1 or s = {T} | not (i = 1 and n > 5) | id in (select tid from u) | id not in (select tid from u where tid is not null) | i not in (select tid from u)
 | exists (select 1 from u where u.tid = t.id) | not exists (select 1 from u where u.tid = t.i and u.n > {I}) | n > (select avg(n) from t) | s >= {T} and i < {I} | b = {B} | i + 1 = {I} | upper(s) = {T} | (i, s) = ({I}, {T}) | id = any(array[1, 5, 7]) | i > 1.5 | n = i | f = i | s = i::text | coalesce(i, -1) = {I} | i % 2 = 0 | d + 1 > {D} | ts::date = {D} | i is distinct from 3'''
WHERES = [c.strip() for c in re.split(r'\s\|\s(?!\|)', WHERE.replace('\n', ' ')) if c.strip()]
AGG = ['count(*)', 'count({C})', 'count(distinct {C})', 'sum(i)', 'sum(b)', 'sum(n)', 'avg(i)', 'avg(n)', 'min({C})', 'max({C})', "string_agg(s, ',' order by id)", 'sum(distinct i)', 'bool_and(bo)', 'bool_or(bo)', 'sum(case when bo then 1 else 0 end)', 'min(s), max(s)', 'count(*) filter (where i > 2)', 'array_agg(id order by id)', 'sum(i * n)', 'round(avg(n), 2)', 'max(d) - min(d)', 'count(i) * 2 + 1']
JOINS = ['t join u on u.tid = t.id', 't left join u on u.tid = t.id', 't right join u on u.tid = t.i', 't full join u on u.tid = t.i', 't left join u on u.tid = t.id and u.n > 5', 't join u on u.tid = t.i and u.s <> t.s', 't cross join u', 't join u using (id)', 't left join u on u.tid = t.id left join u v on v.tid = u.id', 't join u on u.n = t.n', 't, u where u.tid = t.i']
TABLES = [
    'create table t(id int primary key, i int, b bigint, s text, n numeric(12,2), f float8, d date, ts timestamp, tz timestamptz, j jsonb, bo bool)',
    'create table u(id int primary key, tid int, s varchar(20), n int)',
    "insert into t select g, case when g % 6 = 0 then null else g % 6 end, g * 1000000007::bigint, (array['abc','Abc','Äöü ß','','x y','a,b','日本語',null])[g % 8 + 1], (g % 7 - 3) * 1.25, (g % 5) / 4.0, date '2024-01-01' + g % 40, timestamp '2024-01-01 10:00:00' + g % 9 * interval '1 hour', timestamptz '2024-01-01 10:00:00+00' + g * interval '1 day', case when g % 3 = 0 then '{\"a\": 1}'::jsonb end, case g % 3 when 0 then true when 1 then false end from generate_series(1, 60) g",
    "insert into u select g, case when g % 5 = 0 then null else g % 25 end, 'u' || g % 4, g % 10 from generate_series(1, 40) g",
    'create index t_i on t(i)', 'create index t_sn on t(s, n)', 'create index u_tid on u(tid)',
]


def fill(r, t): return re.sub(r'\{([A-Z])\}', lambda m: r.choice(V[m[1]]), t)


def statement(r):
    """(name of the template, statement, whether the order of the rows counts)"""
    k = r.random()
    if k < 0.55:
        t = r.choice(CASES)
        # Constants are computed before the statement runs, columns row by row: both have to be right.
        q = fill(r, t)
        cols = re.search(r"(?<![\w'.])(id|i|b|s|n|f|d|ts|tz|j|bo)(?![\w'(])", re.sub(r"'(?:[^']|'')*'", "''", q))
        return t, f'select {q} from t order by id limit 25' if cols else f'select {q}', True
    where = r.choice(WHERES)
    w = fill(r, where)
    if k < 0.7: return 'where ' + where, f'select id, i, s, n, d from t where {w} order by id', True
    if k < 0.85:
        a = [r.choice(AGG) for _ in range(r.choice([1, 2]))]
        g = r.choice([None, 'i', 's', 'bo', 'n', 'i, bo', "date_trunc('day', ts)", 'i % 2', 'lower(s)', 'd'])
        having = r.choice(['', '', f' having count(*) > {r.choice(V["K"])}'])
        f = fill(r, ', '.join(a))
        if g is None: return 'aggregate ' + ', '.join(a), f'select {f} from t' + r.choice(['', f' where {w}']), True
        return f'group by {g}: ' + ', '.join(a), f'select {g}, {f} from t{r.choice(["", " where " + w])} group by {g}{having}', False
    if k < 0.93:
        j = r.choice(JOINS)
        return 'join ' + j, f'select t.id, t.i, u.id, u.s from {j}' + r.choice(['', '', ' and t.id < 20' if 'where' in j else ' where t.id < 20', ' and u.n is null' if 'where' in j else ' where u.n is null']), False
    c, o = r.choice(V['C']), r.choice(['', ' desc', ' nulls first', ' desc nulls last'])
    t = r.choice(['select {c}, id from t order by {c}{o}, id limit 7 offset {K}', 'select distinct {c} from t order by {c}{o}', 'select id from t order by {c}{o}, id desc', 'select {c} from t where i < 3 union select {c} from t where i > 3 order by 1{o}', 'select {c} from t intersect select {c} from t where i = 2', 'select {c} from t except select {c} from t where i = 2',
                   'select distinct on ({c}) {c}, id from t order by {c}{o}, id', 'with x as (select {c}, count(*) k from t group by {c}) select * from x where k > 1', 'select (select max(u.id) from u where u.tid = t.i), id from t order by id', 'select q.* from (select {c}, i + 1 as k from t where i is not null) q where k > 2'])
    return t, fill(r, t.replace('{c}', c).replace('{o}', o)), 'order by' in t


def work(pg, port, seed, seconds, only, out):
    r = random.Random(seed)
    a, b = Conn(pg, database='bloodpg_compare', timeout=30), Conn(port, timeout=30)
    for c in (a, b): c.q("set statement_timeout = '10s'")
    end, n, wrong, refused = time.time() + seconds, 0, {}, {}
    while time.time() < end:
        name, sql, ordered = statement(r)
        if only not in name: continue
        n += 1
        res = []
        for c in (a, b):
            try:
                rows = c.q(sql)
                res.append(rows if ordered else sorted(rows, key=str))
            except Failed as e: res.append(e)
        if isinstance(res[0], Failed): continue
        if isinstance(res[1], Failed): refused.setdefault(name, (sql, str(res[1])))
        elif res[0] != res[1]:
            i = next((i for i, (x, y) in enumerate(zip(*res)) if x != y), min(map(len, res)))
            wrong.setdefault(name, (sql, f'{len(res[0])} rows, {res[0][i:i + 1]}', f'{len(res[1])} rows, {res[1][i:i + 1]}'))
    out.put((n, wrong, refused))


def main():
    p = argparse.ArgumentParser()
    p.add_argument('pg', type=int)
    p.add_argument('binary')
    p.add_argument('--seconds', type=int, default=40)
    p.add_argument('--workers', type=int, default=6)
    p.add_argument('--seed', type=int, default=int(time.time()))
    p.add_argument('--only', default='')
    p.add_argument('--errors', action='store_true')
    a = p.parse_args()
    server_test.BINARY = os.path.abspath(a.binary)
    c = Conn(a.pg)
    if not c.q("select 1 from pg_database where datname = 'bloodpg_compare'"):
        # Without this, PostgreSQL sorts texts by the rules of a language instead of by their characters.
        c.q("create database bloodpg_compare template template0 locale_provider builtin builtin_locale 'C.UTF-8' locale 'C.UTF-8'")
        c.q("alter database bloodpg_compare set timezone = 'UTC'")
    Conn(a.pg, database='bloodpg_compare').q('drop table if exists t, u')
    with Server() as s:
        for x in (Conn(a.pg, database='bloodpg_compare'), Conn(s.port)):
            for q in TABLES if x.port == a.pg else TABLES[:2]: x.q(q)
            if x.port == a.pg: rows = {t: x.q(f'select * from {t} order by id') for t in 'tu'}; continue
            lit = lambda v: 'null' if v is None else "'" + v.replace("'", "''") + "'"
            for t in 'tu': x.q(f'insert into {t} values ' + ', '.join('(' + ', '.join(map(lit, r)) + ')' for r in rows[t]))
            for q in TABLES[4:]: x.q(q)
        out = mp.Queue()
        ps = [mp.Process(target=work, args=(a.pg, s.port, a.seed + i, a.seconds, a.only, out)) for i in range(a.workers)]
        for x in ps: x.start()
        total, wrong, refused = 0, {}, {}
        for _ in ps:
            n, w, e = out.get(timeout=a.seconds + 60)
            total += n
            wrong, refused = {**w, **wrong}, {**e, **refused}
        for x in ps: x.join()
    for k in sorted(wrong): print(f'{k}\n    {wrong[k][0][:200]}\n    PostgreSQL {wrong[k][1][:200]}\n    bloodpg    {wrong[k][2][:200]}')
    if a.errors:
        for k in sorted(refused): print(f'refused: {k}\n    {refused[k][0][:160]}\n    {refused[k][1][:160]}')
    print(f'diff: {total} statements, seed {a.seed}: {len(wrong)} templates with different answers, {len(refused)} refused by bloodpg')
    return not wrong


if __name__ == '__main__': sys.exit(0 if main() else 1)
