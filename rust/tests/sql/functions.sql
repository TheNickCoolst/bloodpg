-- Functions about texts, JSON, times and numbers.
select format('%s-%I-%L-%%', 'a', 'B c', 'it''s'), format('%2$s %1$s', 'a', 'b'), format('|%5s|%-5s|', 'x', 'y'), format('%L', null), format('%s', null);
= a-"B c"-'it''s'-%|b a|\|    x\|y    \||NULL|
select concat('a', 1, null, true), concat_ws(',', 'a', null, 'b', 2), overlay('abcdef' placing 'XX' from 3 for 2), position('c' in 'abc'), strpos('abc', 'z'), reverse('abc'), repeat('ab', 3);
= a1t|a,b,2|abXXef|3|0|cba|ababab
select left('abcdef', 2), left('abcdef', -2), right('abcdef', 2), right('abcdef', -2), lpad('7', 3, '0'), rpad('ab', 5, 'xy'), lpad('abcdef', 3), split_part('a,b,c', ',', 2), split_part('a,b,c', ',', -1);
= ab|abcd|ef|cdef|007|abxyx|abc|b|c
select substring('foobar' from 2 for 3), substring('foobar' from 'o.b'), substring('foobar', '(o)(b)'), substring('foobar' similar '%#"o_b#"%' escape '#'), substr('abc', 2), substr('abc', -1, 3);
= oob|oob|o|oob|bc|a
select trim('  a '), trim(both 'x' from 'xxaxx'), trim(leading 'x' from 'xxaxx'), trim(trailing from 'a  '), ltrim('xya', 'yx'), rtrim('abc', 'cb'), btrim('--a--', '-');
= a|a|axx|a|a|a|a
select translate('12345', '143', 'ax'), ascii('a'), chr(228), initcap('hello wORLD foo-bar'), to_hex(255), md5('a'), length('äöü'), octet_length('äöü'), bit_length('a');
= a2x5|97|ä|Hello World Foo-Bar|ff|0cc175b9c0f1b6a831c399e269772661|3|6|8
select regexp_replace('foobarbaz', 'b..', 'X'), regexp_replace('foobarbaz', 'b..', 'X', 'g'), regexp_replace('foobarbaz', 'b(..)', 'X\1Y', 'g'), regexp_replace('Hello', 'L', '-', 'gi');
= fooXbaz|fooXX|fooXarYXazY|He--o
select regexp_match('foobarbequebaz', '(bar)(beque)'), regexp_match('abc', 'x'), regexp_split_to_array('the quick  fox', '\s+'), regexp_count('abcabc', 'b'), regexp_like('abc', 'B', 'i'), regexp_substr('abc123', '\d+'), regexp_instr('abc123', '\d');
= {bar,beque}|~|{the,quick,fox}|2|t|123|4
select regexp_matches('foobarbequebazilbarfbonk', '(b[^b]+)(b[^b]+)', 'g');
= {bar,beque}
= {bazil,barf}
select regexp_split_to_table('a b c', ' ');
= a
= b
= c
select 'abc' ~ '^a', 'abc' ~* 'B', 'abc' !~ 'b', 'abc' similar to '(a|b)%', 'a.c' like 'a\.c', 'abc' like 'a%c', 'ABC' ilike 'a_c', 'a%' like 'a\%', 'x' not like 'y';
= t|t|f|t|t|t|t|t|t
select quote_ident('a b'), quote_ident('abc'), quote_ident('select'), quote_literal('it''s'), quote_literal('a\b'), quote_nullable(null);
= "a b"|abc|"select"|'it''s'|E'a\\\\b'|NULL
select encode('abc'::bytea, 'hex'), encode('abc'::bytea, 'base64'), decode('616263', 'hex'), decode('YWJj', 'base64'), encode('\x00ff'::bytea, 'escape'), convert_from('abc'::bytea, 'UTF8'), sha256('abc'::bytea);
= 616263|YWJj|\\x616263|\\x616263|\\000\\377|abc|\\xba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
select starts_with('abc', 'ab'), 'abc' ^@ 'ab', string_to_table('a,b', ',');
= t|t|a
= t|t|b
select to_char(1234.5, '9,999.99'), to_char(-5, '999'), to_char(5, '000'), to_char(0.5, '0.99'), to_char(12, 'FM999'), to_char(timestamp '2024-02-03 14:05:06', 'YYYY-MM-DD HH24:MI:SS'), to_char(timestamp '2024-02-03 14:05:06', 'Dy, DD Mon YYYY HH12:MI AM'), to_char(date '2024-02-03', 'FMDay, FMDDth FMMonth'), to_char(interval '3 days 04:05', 'DD HH24:MI');
=  1,234.50|  -5| 005| 0.50|12|2024-02-03 14:05:06|Sat, 03 Feb 2024 02:05 PM|Saturday, 3rd February|03 04:05
select to_date('2024-02-03', 'YYYY-MM-DD'), to_date('03 Feb 2024', 'DD Mon YYYY'), to_timestamp('2024-02-03 14:05', 'YYYY-MM-DD HH24:MI'), to_timestamp(0), to_number('1,234.5', '9,999.9');
= 2024-02-03|2024-02-03|2024-02-03 14:05:00+00|1970-01-01 00:00:00+00|1234.5
-- JSON
select '{"a": {"b": [1, 2, {"c": "x"}]}}'::jsonb -> 'a' -> 'b' -> 2 ->> 'c', '{"a": 1}'::jsonb ->> 'a', '[1,2,3]'::jsonb -> -1, '{"a": {"b": 1}}'::jsonb #> '{a,b}', '{"a": {"b": "t"}}'::jsonb #>> '{a,b}', '{"a": null}'::jsonb ->> 'a';
= x|1|3|1|t|~
select '{"a":1,"b":2}'::jsonb @> '{"a":1}', '{"a":1}'::jsonb <@ '{"a":1,"b":2}', '{"a":1}'::jsonb ? 'a', '{"a":1}'::jsonb ?| array['x','a'], '{"a":1}'::jsonb ?& array['x','a'];
= t|t|t|t|f
select '{"a":1}'::jsonb || '{"b":2}', '{"a":1,"b":2}'::jsonb - 'a', '[1,2,3]'::jsonb - 1, '{"a":{"b":1,"c":2}}'::jsonb #- '{a,b}', '{"a":1,"b":2,"c":3}'::jsonb - array['a','c'];
= {"a": 1, "b": 2}|{"b": 2}|[1, 3]|{"a": {"c": 2}}|{"b": 2}
select jsonb_set('{"a":1}', '{b}', '2'), jsonb_set('{"a":[1,2]}', '{a,0}', '9'), jsonb_set('{"a":1}', '{b}', '2', false), jsonb_insert('{"a":[1,2]}', '{a,1}', '9'), jsonb_strip_nulls('{"a":null,"b":1}');
= {"a": 1, "b": 2}|{"a": [9, 2]}|{"a": 1}|{"a": [1, 9, 2]}|{"b": 1}
select json_build_object('a', 1, 'b', array[1,2], 'c', null, 'd', true, 'e', 1.5, 'f', date '2024-01-01'), json_build_array(1, 'x', null, '{"a":1}'::json), jsonb_build_object('k', '{"z":1,"a":2}'::jsonb);
= {"a" : 1, "b" : [1,2], "c" : null, "d" : true, "e" : 1.5, "f" : "2024-01-01"}|[1, "x", null, {"a":1}]|{"k": {"a": 2, "z": 1}}
select to_json('a"b'::text), to_json(1), to_jsonb(array[1,2]), to_json(timestamp '2024-01-01 10:00'), to_jsonb(row(1, 'x')), row_to_json(row(1, 2));
= "a\\"b"|1|[1, 2]|"2024-01-01T10:00:00"|{"f1": 1, "f2": "x"}|{"f1":1,"f2":2}
select json_typeof('[1]'), jsonb_typeof('"a"'), jsonb_typeof('1'), jsonb_typeof('null'), json_array_length('[1,2]'), jsonb_array_length('[]');
= array|string|number|null|2|0
select * from jsonb_each('{"a":1,"b":"x"}') order by key;
= a|1
= b|"x"
select * from json_each_text('{"a":1,"b":"x","c":null}') order by key;
= a|1
= b|x
= c|~
select * from jsonb_object_keys('{"b":1,"a":2}') order by 1;
= a
= b
select * from jsonb_array_elements('[1,"a",{"x":1}]');
= "a"
= 1
= {"x": 1}
select value, ordinality from jsonb_array_elements_text('["a","b"]') with ordinality;
= a|1
= b|2
select * from jsonb_to_recordset('[{"a":1,"b":"x"},{"a":2}]') as t(a int, b text) order by a;
= 1|x
= 2|~
select * from json_to_record('{"a":1,"b":[1,2],"c":"q"}') as t(a int, b json, c text);
= 1|[1,2]|q
create table j(id int primary key, d jsonb, g text);
+ CREATE TABLE
insert into j values (1, '{"n": 1, "tags": ["a","b"]}', 'x'), (2, '{"n": 2, "tags": []}', 'x'), (3, null, 'y');
+ INSERT 0 3
select id, d->'tags'->>0, (d->>'n')::int + 1 from j order by id;
= 1|a|2
= 2|~|3
= 3|~|~
select json_agg(id order by id), jsonb_agg(d order by id), json_object_agg(id, g order by id), jsonb_object_agg(g, id order by id) from j;
= [1, 2, 3]|[{"n": 1, "tags": ["a", "b"]}, {"n": 2, "tags": []}, null]|{ "1" : "x", "2" : "x", "3" : "y" }|{"x": 2, "y": 3}
select g, json_agg(j order by id) from j group by g order by g;
= x|[{"id":1,"d":{"n": 1, "tags": ["a", "b"]},"g":"x"}, \n {"id":2,"d":{"n": 2, "tags": []},"g":"x"}]
= y|[{"id":3,"d":null,"g":"y"}]
select row_to_json(j) from j where id = 1;
= {"id":1,"d":{"n": 1, "tags": ["a", "b"]},"g":"x"}
select to_jsonb(j) - 'd' from j order by id;
= {"g": "x", "id": 1}
= {"g": "x", "id": 2}
= {"g": "y", "id": 3}
select json_agg(x) from (select 1 as a, 'b' as b) x;
= [{"a":1,"b":"b"}]
select json_agg(id) from j where false;
= ~
select j.id, e.value from j, jsonb_array_elements_text(j.d->'tags') e order by 1, 2;
= 1|a
= 1|b
update j set d = jsonb_set(d, '{n}', to_jsonb((d->>'n')::int + 10)) where id = 1 returning d;
= {"n": 11, "tags": ["a", "b"]}
+ UPDATE 1
select id from j where d @> '{"tags": ["a"]}';
= 1
select d->'x'->'y' from j where id = 1;
= ~
select '{"b":1,"a":1,"b":2}'::jsonb, '{"b":1, "a":1}'::json, ' [1 , 2]'::jsonb::text, '{"a": 1.50}'::jsonb;
= {"a": 1, "b": 2}|{"b":1, "a":1}|[1, 2]|{"a": 1.50}
select 'nope'::json;
! 22P02
select jsonb_pretty('{"a":[1,2],"b":{}}');
= {\n    "a": [\n        1,\n        2\n    ],\n    "b": {\n    }\n}
select json_object('{a,1,b,2}'), json_object('{a,b}', '{1,2}'), jsonb_object('{a,1}');
= {"a" : "1", "b" : "2"}|{"a" : "1", "b" : "2"}|{"a": "1"}
select json_strip_nulls('{"a":null,"b":{"c":null}}');
= {"b":{}}
-- Times
select date_trunc('hour', timestamp '2024-02-03 14:05:06'), date_trunc('week', date '2024-02-03'), date_trunc('quarter', timestamp '2024-05-06'), date_trunc('day', interval '3 days 4 hours');
= 2024-02-03 14:00:00|2024-01-29 00:00:00+00|2024-04-01 00:00:00|3 days
select extract(year from date '2024-02-03'), extract(dow from date '2024-02-03'), extract(isodow from date '2024-02-04'), extract(doy from date '2024-02-03'), extract(week from date '2024-02-03'), extract(quarter from date '2024-02-03'), extract(epoch from timestamptz '2024-01-01 00:00+00'), extract(century from date '2024-01-01'), date_part('month', timestamp '2024-02-03');
= 2024|6|7|34|5|1|1704067200.000000|21|2
select make_date(2024, 2, 3), make_time(1, 2, 3.5), make_timestamp(2024, 2, 3, 4, 5, 6), make_timestamptz(2024, 2, 3, 4, 5, 6, 'UTC'), date_bin('15 minutes', timestamp '2024-02-03 14:05', timestamp '2024-01-01');
= 2024-02-03|01:02:03.5|2024-02-03 04:05:06|2024-02-03 04:05:06+00|2024-02-03 14:00:00
select timestamptz '2024-02-03 12:00+00' at time zone 'Europe/Berlin', timestamp '2024-07-03 12:00' at time zone 'America/New_York', timestamptz '2024-02-03 12:00+00' at time zone '+02';
= 2024-02-03 13:00:00|2024-07-03 16:00:00+00|2024-02-03 10:00:00
select (timestamp '2024-01-01', timestamp '2024-01-10') overlaps (timestamp '2024-01-05', timestamp '2024-02-01'), isfinite(date 'infinity'), date '2024-02-03' + 1, date '2024-02-03' - 1, date '2024-02-03' + time '10:00';
= t|f|2024-02-04|2024-02-02|2024-02-03 10:00:00
select timestamp '2024-01-01 10:00:00.123456'::timestamp(2), timestamptz '2024-01-01 10:00+02', '2024-01-01T10:00:00Z'::timestamptz, 'Jan 5 2024'::date, '20240105'::date;
= 2024-01-01 10:00:00.12|2024-01-01 08:00:00+00|2024-01-01 10:00:00+00|2024-01-05|2024-01-05
-- Numbers
select 7 / 2, 7 % 3, -7 / 2, -7 % 3, 7.0 / 2, 2 ^ 10, |/ 16, @ -5, 5 & 3, 5 | 3, 5 # 3, ~5, 1 << 4, 16 >> 2;
= 3|1|-3|-1|3.5000000000000000|1024|4|5|1|7|6|-6|16|4
select round(2.5), round(-2.5), round(2.567, 2), round(1234.5, -2), trunc(2.9), trunc(2.567, 1), ceil(2.1), floor(-2.1), sign(-3), abs(-3.5), mod(7, 3), div(7, 2), gcd(12, 18), lcm(4, 6), factorial(5);
= 3|-3|2.57|1200|2|2.5|3|-3|-1|3.5|1|3|6|12|120
select width_bucket(5.35, 0.024, 10.06, 5), scale(8.410), trim_scale(8.4100), min_scale(8.4100), greatest(1, 3, 2), least(1, null, 0), nullif(1, 1), coalesce(null, 2);
= 3|3|8.41|2|3|0|~|2
select stddev(x), variance(x), stddev_pop(x), var_pop(x), corr(x, x * 2), covar_pop(x, x), covar_samp(x, x) from generate_series(1, 5) x;
= 1.5811388300841897|2.5000000000000000|1.4142135623730950|2.0000000000000000|1|2|2.5
select percentile_cont(0.5) within group (order by x), percentile_disc(0.5) within group (order by x), percentile_cont(array[0.25, 0.75]) within group (order by x), mode() within group (order by x % 3) from generate_series(1, 6) x;
= 3.5|3|{2.25,4.75}|0
select bit_and(x), bit_or(x), bit_xor(x), bool_and(x > 0), bool_or(x > 5), every(x < 9), any_value(7) from generate_series(1, 6) x;
= 0|7|7|t|t|t|7
select count(*) filter (where x > 2), sum(x) filter (where x % 2 = 0), string_agg(x::text, ',' order by x desc), array_agg(distinct x % 3 order by x % 3), string_agg(distinct (x % 2)::text, '') from generate_series(1, 6) x;
= 4|12|6,5,4,3,2,1|{0,1,2}|01
select pi() > 3.14, exp(0), ln(1), log(100), power(2, 3), sqrt(9), cbrt(8), degrees(pi()), radians(180) > 3.1, sin(0), cos(0);
= t|1|0|2|8|3|2|180|t|0|1
select 0x1F, 0b101, 0o17, 1_000_000, 1e3, .5;
= 31|5|15|1000000|1000|0.5
select 'NaN'::float8 > 1, 'infinity'::float8, 1.0::float8 / 3, 1::real / 3, 0.1::real, 1e20::float8, 1e15::float8, 123456789012345678::float8;
= t|Infinity|0.3333333333333333|0.3333333333333333|0.1|1e+20|1e+15|1.2345678901234568e+17
select random() between 0 and 1, pg_typeof(1), pg_typeof('a'), pg_typeof(1.5), pg_typeof(array[1]), pg_typeof(now());
= t|integer|unknown|numeric|integer[]|timestamp with time zone
select to_regclass('j') is not null, to_regclass('nope') is null, 'j'::regclass, 'j'::regclass::text, 'integer'::regtype, format_type(1043, 14), 'int4'::regtype = 23;
= t|t|j|j|integer|character varying(10)|t
select pg_sleep(0), pg_backend_pid() > 0, current_database() is not null, current_setting('server_version_num')::int >= 170000, current_setting('nope', true);
= |t|t|t|~
select pg_size_pretty(10::bigint), pg_size_pretty(123456789::bigint), pg_column_size(1) > 0;
= 10 bytes|118 MB|t
