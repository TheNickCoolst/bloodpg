-- JSON, arrays and series.
select '{"b": 1, "a": [1, 2, {"c": null}], "b": 2}'::jsonb, '{"b": 1,  "a": 2}'::json, '[]'::jsonb, '"x"'::jsonb, '1.50'::jsonb, 'null'::jsonb;
= {"a": [1, 2, {"c": null}], "b": 2}|{"b": 1,  "a": 2}|[]|"x"|1.50|null
select '{"a": 1'::jsonb;
! 22P02
select '{a: 1}'::json;
! 22P02
select ('{"n": "42"}'::jsonb ->> 'n')::int + 1, ('{"n": 42}'::jsonb -> 'n')::text;
= 43|42
select '{"ä": "€", "tab": "a\tb", "u": "\u00e4"}'::jsonb;
= {"u": "ä", "ä": "€", "tab": "a\\tb"}
select array[1, 2, 3], array['a', 'b c', null, 'd"e'], '{1,2,3}'::int[], array_length(array[1, 2, 3], 1), cardinality(array[1, 2]), array[]::int[];
= {1,2,3}|{a,"b c",NULL,"d\\"e"}|{1,2,3}|3|2|{}
select 2 = any(array[1, 2, 3]), 5 = any(array[1, 2, 3]), 5 <> all(array[1, 2, 3]), 2 = any('{1,2}'::int[]), null = any(array[1]);
= t|f|t|t|~
select * from generate_series(1, 5) order by 1;
= 1
= 2
= 3
= 4
= 5
select * from generate_series(10, 1, -4) order by 1;
= 2
= 6
= 10
select * from generate_series(5, 1) order by 1;
select * from generate_series(1, 5, 0);
! 22023
select g, g * g sq from generate_series(1, 3) as g order by g;
= 1|1
= 2|4
= 3|9
select count(*), sum(g) from generate_series(1, 100000) g;
= 100000|5000050000
create table docs(id int primary key, j json, b jsonb not null default '{}');
+ CREATE TABLE
insert into docs values (1, '{"a":  1}', '{"k": "v", "n": 3}'), (2, null, '[1, "two"]'), (3, '[]', default);
+ INSERT 0 3
insert into docs values (4, '{bad', '{}');
! 22P02
-- reopen
select * from docs order by id;
= 1|{"a":  1}|{"k": "v", "n": 3}
= 2|~|[1, "two"]
= 3|[]|{}
select id from docs where b ->> 'k' = 'v' order by id;
= 1
select id, b -> 'n' from docs where (b ->> 'n')::int > 2 order by id;
= 1|3
select b ->> 1 from docs where id = 2;
= two
select array_agg(id) from docs where id < 3;
= {1,2}
select '{"a": {"b": [10, 20, 30]}}'::jsonb -> 'a' -> 'b' -> 1, '{"a": "x"}'::jsonb ->> 'a', '{"a": "x"}'::jsonb -> 'z', '[1, 2]'::jsonb -> -1, '{"a": null}'::jsonb ->> 'a';
= 20|x|~|2|~
select jsonb_typeof('{"a": 1}'::jsonb), jsonb_typeof('[1]'::jsonb), jsonb_typeof('1'::jsonb), jsonb_typeof('"a"'::jsonb), jsonb_typeof('null'::jsonb), jsonb_typeof('true'::jsonb);
= object|array|number|string|null|boolean
select '{"b": 1, "a": 2}'::jsonb = '{"a": 2, "b": 1}'::jsonb, '{"a": 1}'::jsonb = '{"a": 2}'::jsonb;
= t|f
