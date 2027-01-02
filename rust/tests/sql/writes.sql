-- INSERT, UPDATE, DELETE, conflicts and RETURNING.
create table t(id int primary key, a int, b text, n numeric(8, 2) default 1.5);
+ CREATE TABLE
insert into t values (1, 10, 'one', 1.005), (2, 20, 'two', default), (3, null, null, null);
+ INSERT 0 3
insert into t(b, id) values ('four', 4) returning id, a, b, n, n * 2 as double;
= 4|~|four|1.50|3.00
+ INSERT 0 1
insert into t values (1, 1, 'dup');
! 23505
insert into t values (5, 1), (5, 2);
! 23505
insert into t(id, a) values (6);
! 42601
insert into t(id, a, a) values (6, 1, 1);
! 42701
insert into t(id, nope) values (6, 1);
! 42703
insert into t(a) values (1);
! 23502
insert into t values (7, 'x');
! 22P02
select * from t order by id;
= 1|10|one|1.01
= 2|20|two|1.50
= 3|~|~|~
= 4|~|four|1.50
insert into t select g, g * 10, 'g' || g from generate_series(10, 14) g;
+ INSERT 0 5
insert into t select * from t where id > 100;
+ INSERT 0 0
insert into t (select id + 100, a, b, n from t where id < 3) returning id;
= 101
= 102
+ INSERT 0 2
update t set a = a + 1;
+ UPDATE 11
update t set a = a * 2, b = upper(b) where id in (1, 2) returning *;
= 1|22|ONE|1.01
= 2|42|TWO|1.50
+ UPDATE 2
update t set a = (select max(a) from t) where id = 3 returning a;
= 141
+ UPDATE 1
update t set (a, b) = (1, 'pair') where id = 4 returning a, b;
= 1|pair
+ UPDATE 1
update t set id = 1 where id = 2;
! 23505
update t set id = id + 1000 where id > 100 returning id;
= 1101
= 1102
+ UPDATE 2
update t set nope = 1;
! 42703
update t set n = 1234567.891 where id = 1;
! 22003
update t set a = null, n = default where id = 1 returning *;
= 1|~|ONE|1.50
+ UPDATE 1
update t x set a = x.id where x.id = 2 returning x.a;
= 2
+ UPDATE 1
update t set b = s.v from (values (1, 'from'), (2, 'values')) as s(id, v) where t.id = s.id returning t.id, t.b;
= 1|from
= 2|values
+ UPDATE 2
update t set a = o.a from t o where o.id = t.id + 1 and t.id = 10 returning t.a;
= 111
+ UPDATE 1
delete from t where id = 999;
+ DELETE 0
delete from t where id > 1000 returning id, a;
= 1101|11
= 1102|21
+ DELETE 2
delete from t where a is null or b like 'G%';
+ DELETE 1
delete from t where id in (select id from t where id = 14) returning b;
= g14
+ DELETE 1
-- reopen
select id, a, b, n from t order by id;
= 2|2|values|1.50
= 3|141|~|~
= 4|1|pair|1.50
= 10|111|g10|1.50
= 11|111|g11|1.50
= 12|121|g12|1.50
= 13|131|g13|1.50
insert into t values (1, 99, 'upsert') on conflict (id) do update set a = excluded.a, b = t.b || '+' || excluded.b returning *;
= 1|99|upsert|1.50
+ INSERT 0 1
insert into t values (1, 5, 'x') on conflict (id) do update set a = t.a + 1 where t.a > 1000 returning *;
+ INSERT 0 0
insert into t values (1, 5, 'x'), (50, 5, 'new') on conflict do nothing returning id;
= 50
+ INSERT 0 1
insert into t values (51, 1, 'a'), (51, 2, 'b') on conflict (id) do update set a = excluded.a;
! 21000
insert into t values (1, 1, 'a') on conflict (a) do nothing;
! 42P10
insert into t values (1, 1, 'a') on conflict (id) do update set a = (select count(*) from t) returning a;
= 9
+ INSERT 0 1
create table u(id serial primary key, mail text unique, hits int default 1);
+ CREATE TABLE
insert into u(mail) values ('a@x'), ('b@x');
+ INSERT 0 2
insert into u(mail) values ('a@x') on conflict (mail) do update set hits = u.hits + 1 returning mail, hits;
= a@x|2
+ INSERT 0 1
insert into u(mail) values ('a@x') on conflict (mail) do update set mail = 'b@x';
! 23505
insert into u(mail) values (null), (null);
+ INSERT 0 2
insert into u(mail) values ('c@x') on conflict on constraint u_mail_key do nothing returning mail;
= c@x
+ INSERT 0 1
select mail, hits from u order by mail nulls last, hits;
= a@x|2
= b@x|1
= c@x|1
= ~|1
= ~|1
update u set mail = case mail when 'a@x' then 'b@x' when 'b@x' then 'z@x' end where mail in ('a@x', 'b@x');
! 23505
delete from u;
+ DELETE 5
select count(*) from u;
= 0
create table big(id int primary key, v int);
+ CREATE TABLE
insert into big select g, g % 10 from generate_series(1, 20000) g;
+ INSERT 0 20000
update big set v = v + 1 where id % 2 = 0;
+ UPDATE 10000
-- reopen
select v, count(*) from big group by v order by v;
= 1|4000
= 3|4000
= 5|4000
= 7|4000
= 9|4000
delete from big where v = 1;
+ DELETE 4000
select count(*), sum(id) from big;
= 16000|160008000
update big set id = id + 100000;
+ UPDATE 16000
select min(id), max(id), count(*) from big;
= 100002|119999|16000
insert into big select id - 100000, 0 from big where id < 100010 returning id;
= 2
= 3
= 4
= 5
= 6
= 7
= 8
= 9
+ INSERT 0 8
with gone as (select id from big where v = 0) select count(*) from gone;
= 8
insert into big values (1, 1) on conflict (id) do update set v = big.v + 100 returning *;
= 1|1
+ INSERT 0 1
create table strict(id int primary key, v int not null, w varchar(3));
+ CREATE TABLE
insert into strict values (1, 1, 'abc'), (2, null, 'x');
! 23502
insert into strict values (1, 1, 'abcd');
! 22001
select count(*) from strict;
= 0
insert into strict values (1, 1, 'abc');
+ INSERT 0 1
update strict set v = null;
! 23502
update strict set w = 'abcd';
! 22001
update strict set v = v / 0;
! 22012
-- reopen
select * from strict;
= 1|1|abc
