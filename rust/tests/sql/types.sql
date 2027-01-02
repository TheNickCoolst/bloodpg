-- Enums, domains, intervals, times, UUIDs, arrays and rows.
create type mood as enum ('sad', 'ok', 'happy');
+ CREATE TYPE
create table m(id int primary key, f mood, l mood[] default '{ok}', d mood default 'ok');
+ CREATE TABLE
insert into m values (1, 'happy', '{sad,happy}'), (2, 'sad', null), (3, 'ok', default), (4, null, '{}');
+ INSERT 0 4
insert into m values (5, 'angry');
! 22P02
insert into m values (5, 'ok', '{angry}');
! 22P02
select * from m order by f, id;
= 2|sad|~|ok
= 3|ok|{ok}|ok
= 1|happy|{sad,happy}|ok
= 4|~|{}|ok
select * from m order by f desc nulls last;
= 1|happy|{sad,happy}|ok
= 3|ok|{ok}|ok
= 2|sad|~|ok
= 4|~|{}|ok
select f, count(*) from m group by f order by f;
= sad|1
= ok|1
= happy|1
= ~|1
select id from m where f > 'sad' order by id;
= 1
= 3
select id from m where f = 'sad';
= 2
select id from m where f in ('sad', 'ok') order by id;
= 2
= 3
select id from m where 'happy' = any(l);
= 1
select min(f), max(f) from m;
= sad|happy
select 'sad'::mood < 'happy'::mood, 'ok'::mood = 'ok', 'nope'::mood;
! 22P02
select f::text || '!' from m where id = 1;
= happy!
select enum_range(null::mood);
= {sad,ok,happy}
update m set f = 'ok' where f = 'happy' returning id, f;
= 1|ok
+ UPDATE 1
update m set f = 'bad' where id = 1;
! 22P02
alter type mood add value 'great' after 'happy';
+ ALTER TYPE
alter type mood add value if not exists 'great';
+ ALTER TYPE
alter type mood add value 'great';
! 42710
alter type mood add value 'awful' before 'sad';
+ ALTER TYPE
insert into m values (6, 'great'), (7, 'awful');
+ INSERT 0 2
select id, f from m order by f nulls first, id;
= 4|~
= 7|awful
= 2|sad
= 1|ok
= 3|ok
= 6|great
alter type mood rename value 'great' to 'super';
+ ALTER TYPE
select id, f from m where f = 'super';
= 6|super
alter type mood rename to feeling;
+ ALTER TYPE
select 'super'::feeling;
= super
select 'super'::mood;
! 42704
select enumlabel from pg_enum e join pg_type t on t.oid = enumtypid where typname = 'feeling' order by enumsortorder;
= awful
= sad
= ok
= happy
= super
drop type feeling;
! 2BP01
select distinct f from m order by f;
= awful
= sad
= ok
= super
= ~
create index on m(f);
+ CREATE INDEX
select id from m where f = 'awful';
= 7
-- reopen
insert into m values (8, 'super'), (9, 'x');
! 22P02
insert into m values (8, 'super');
+ INSERT 0 1
select id, f from m order by f nulls first, id;
= 4|~
= 7|awful
= 2|sad
= 1|ok
= 3|ok
= 6|super
= 8|super
select column_name, data_type, udt_name from information_schema.columns where table_name = 'm' order by ordinal_position;
= id|integer|int4
= f|USER-DEFINED|feeling
= l|ARRAY|_feeling
= d|USER-DEFINED|feeling
alter table m alter f type text;
+ ALTER TABLE
select id, f from m order by f collate "C", id;
= 7|awful
= 1|ok
= 3|ok
= 2|sad
= 6|super
= 8|super
= 4|~
alter table m alter f type feeling using f::feeling;
+ ALTER TABLE
select id, f from m order by f, id;
= 7|awful
= 2|sad
= 1|ok
= 3|ok
= 6|super
= 8|super
= 4|~
drop type feeling cascade;
+ DROP TYPE
select * from m order by id;
= 1
= 2
= 3
= 4
= 6
= 7
= 8
-- Domains
create domain pos as int check (value > 0);
+ CREATE DOMAIN
create domain email as text not null default 'a@b' check (value like '%@%') constraint short check (length(value) < 20);
+ CREATE DOMAIN
create domain pos10 as pos check (value < 10);
+ CREATE DOMAIN
create table dt(id serial, n pos, e email, t pos10);
+ CREATE TABLE
insert into dt(n, t) values (1, 2) returning *;
= 1|1|a@b|2
+ INSERT 0 1
insert into dt(n) values (0);
! 23514
insert into dt(e) values ('nope');
! 23514
insert into dt(e) values (null);
! 23502
insert into dt(t) values (10);
! 23514
insert into dt(t) values (-1);
! 23514
select 5::pos, (-5)::pos;
! 23514
select 'x@y'::email || 'z';
= x@yz
update dt set n = -1;
! 23514
select n + 1, pg_typeof(n + 1) from dt;
= 2|integer
alter table dt add m pos default 3;
+ ALTER TABLE
select * from dt;
= 1|1|a@b|2|3
drop domain pos;
! 2BP01
-- reopen
insert into dt(n) values (-3);
! 23514
insert into dt(n, e) values (3, 'c@d') returning *;
= 8|3|c@d|~|3
+ INSERT 0 1
-- Intervals
select interval '1 day 2 hours', interval '1' year, interval '90' minute, interval '1-2' year to month, '1 week'::interval, 'P1Y2M3DT4H5M6S'::interval, interval '-3 days 4:05';
= 1 day 02:00:00|1 year|01:30:00|1 year 2 mons|7 days|1 year 2 mons 3 days 04:05:06|-3 days +04:05:00
select interval '1 day' + interval '2 hours', interval '1 day' - interval '2 days', interval '1 day' * 2.5, interval '1 day' / 4, -interval '1 hour', 2 * interval '1 month';
= 1 day 02:00:00|-1 days|2 days 12:00:00|06:00:00|-01:00:00|2 mons
select interval '1 day' = interval '24 hours', interval '1 month' > interval '29 days', interval '1 mon' < interval '31 days';
= t|t|t
select date '2024-01-31' + interval '1 month', timestamp '2024-01-01' - interval '1 second', timestamptz '2024-03-01 00:00+00' - timestamptz '2024-02-01 00:00+00', date '2024-01-10' - date '2024-01-01';
= 2024-02-29 00:00:00|2023-12-31 23:59:59|29 days|9
select extract(epoch from interval '1 day 1 second'), extract(day from interval '40 days'), extract(hour from interval '30 hours'), extract(month from interval '14 months');
= 86401.000000|40|30|2
create table iv(id int primary key, d interval, t time, tz timetz);
+ CREATE TABLE
insert into iv values (1, '1 day', '10:00', '10:00+02'), (2, '23 hours', '09:30:15.5', '09:00+00'), (3, '1 month', '24:00', null), (4, null, null, null);
+ INSERT 0 4
select * from iv order by d;
= 2|23:00:00|09:30:15.5|09:00:00+00
= 1|1 day|10:00:00|10:00:00+02
= 3|1 mon|24:00:00|~
= 4|~|~|~
select * from iv order by t desc nulls last;
= 3|1 mon|24:00:00|~
= 1|1 day|10:00:00|10:00:00+02
= 2|23:00:00|09:30:15.5|09:00:00+00
= 4|~|~|~
select id from iv where d > '23 hours' order by id;
= 1
= 3
select id from iv where t < '10:00' order by id;
= 2
select sum(d), avg(d), min(d), max(d) from iv;
= 1 mon 1 day 23:00:00|10 days 15:40:00|23:00:00|1 mon
select id, t + interval '1 hour', t - interval '30 minutes', date '2024-01-01' + t from iv order by id;
= 1|11:00:00|09:30:00|2024-01-01 10:00:00
= 2|10:30:15.5|09:00:15.5|2024-01-01 09:30:15.5
= 3|01:00:00|23:30:00|2024-01-02 00:00:00
= 4|~|~|~
select time '10:00' - time '08:30', time '23:00' + interval '2 hours';
= 01:30:00|01:00:00
select d::text, d || '' from iv order by id;
= 1 day|1 day
= 23:00:00|23:00:00
= 1 mon|1 mon
= ~|~
update iv set d = d * 2 where id = 1 returning d;
= 2 days
+ UPDATE 1
insert into iv values (5, 'nonsense');
! 22007
insert into iv values (5, null, '25:00');
! 22008
select justify_hours('27 hours'), justify_days('35 days'), justify_interval('1 mon -1 hour'), make_interval(days => 10, hours => 2), age(timestamp '2024-03-01', timestamp '2023-01-15');
= 1 day 03:00:00|1 mon 5 days|29 days 23:00:00|10 days 02:00:00|1 year 1 mon 17 days
-- UUIDs
create table u(id uuid primary key default gen_random_uuid(), n int);
+ CREATE TABLE
insert into u values ('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11', 1);
+ INSERT 0 1
insert into u(n) values (2);
+ INSERT 0 1
select * from u where id = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11';
= a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11|1
select n from u where id = '{A0EEBC999C0B4EF8BB6D6BB9BD380A11}';
= 1
select count(*), count(distinct id) from u;
= 2|2
insert into u values ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 1);
! 23505
insert into u values ('not a uuid', 1);
! 22P02
-- Arrays
select array[1,2,3], array['a','b c',null], array[[1,2],[3,4]], '{}'::int[], array[]::text[];
= {1,2,3}|{a,"b c",NULL}|{{1,2},{3,4}}|{}|{}
select (array[1,2,3])[2], (array[[1,2],[3,4]])[2][1], (array[1,2,3])[2:3], (array[1,2,3])[:2], (array[1,2,3])[9];
= 2|3|{2,3}|{1,2}|~
select array[1,2] || 3, 0 || array[1,2], array[1,2] || array[3], array_append(array[1], 2), array_prepend(0, array[1]), array_cat(array[1], array[2]);
= {1,2,3}|{0,1,2}|{1,2,3}|{1,2}|{0,1}|{1,2}
select array_length(array[1,2,3], 1), array_length('{}'::int[], 1), cardinality(array[[1,2],[3,4]]), array_ndims(array[[1],[2]]), array_dims(array[[1,2],[3,4]]), array_upper(array[1,2], 1), array_lower(array[1,2], 1);
= 3|~|4|2|[1:2][1:2]|2|1
select 2 = any(array[1,2]), 5 = all(array[5,5]), 3 <> all(array[1,2]), 1 < any(array[0,2]);
= t|t|t|t
select array[1,2,3] @> array[2], array[2] <@ array[1,2], array[1,2] && array[2,3], array[1,2] = array[1,2], array[1,2] < array[1,3], array[1] <> array[2];
= t|t|t|t|t|t
select array_remove(array[1,2,1], 1), array_replace(array[1,2,1], 1, 9), array_position(array['a','b'], 'b'), array_positions(array[1,2,1], 1), array_fill(7, array[3]), trim_array(array[1,2,3], 1);
= {2}|{9,2,9}|2|{1,3}|{7,7,7}|{1,2}
select unnest(array[3,1,2]) order by 1;
= 1
= 2
= 3
select * from unnest(array[1,2], array['a','b','c']) as t(n, s) order by n nulls last;
= 1|a
= 2|b
= ~|c
select * from unnest(array['x','y']) with ordinality as t(v, i) order by i;
= x|1
= y|2
select string_to_array('a,b,,c', ','), string_to_array('a,b', ',', 'b'), string_to_array('abc', null), array_to_string(array['a',null,'c'], '-'), array_to_string(array['a',null,'c'], '-', '?');
= {a,b,"",c}|{a,NULL}|{a,b,c}|a-c|a-?-c
create table ar(id int primary key, n int[], t text[]);
+ CREATE TABLE
insert into ar values (1, '{1,2}', '{a,"b,c"}'), (2, array[3], array['x','y']), (3, null, '{}');
+ INSERT 0 3
select id from ar where n @> '{2}' order by id;
= 1
select id, n[1], t[2] from ar order by id;
= 1|1|b,c
= 2|3|y
= 3|~|~
update ar set n = n || 9, t[1] = 'z' where id = 1 returning *;
= 1|{1,2,9}|{z,"b,c"}
+ UPDATE 1
select array_agg(id order by id desc), array_agg(t order by id) from ar where id < 3;
= {2,1}|{{z,"b,c"},{x,y}}
insert into ar values (4, '{1,x}');
! 22P02
insert into ar values (4, 'no array');
! 22P02
-- Rows
select (1, 'a', null), row(1, 2), row(1, 'x y', '', 'q"q');
= (1,a,)|(1,2)|(1,"x y","","q""q")
select (1, 2) = (1, 2), (1, 2) < (1, 3), (1, 2) <= (1, 2), (2, 1) > (1, 9), (1, null) = (1, 2), (1, null) = (2, 2);
= t|t|t|t|~|f
select id from ar where (id, 1) in ((1, 1), (2, 2)) order by id;
= 1
select id from ar where (id, id) in (select id, id from ar where id > 1) order by id;
= 2
= 3
select id from ar where (id, id) not in (select 1, 1) order by id;
= 2
= 3
select id from ar where (id, id) > (1, 5) order by id limit 2;
= 2
= 3
