-- Tables, columns, keys and indexes.
create table t(id serial primary key, a int default 5, b text not null default 'x', c numeric(6, 2) check (c is null or c > 0), d timestamp default '2024-01-01', unique (a, b));
+ CREATE TABLE
create table t(x int);
! 42P07
create table if not exists t(x int);
+ CREATE TABLE
insert into t default values returning *;
= 1|5|x|~|2024-01-01 00:00:00
+ INSERT 0 1
insert into t(b) values ('y'), (default) returning id, a, b;
! 23505
insert into t(a, b) values (5, 'y');
+ INSERT 0 1
select * from t order by id;
= 1|5|x|~|2024-01-01 00:00:00
= 4|5|y|~|2024-01-01 00:00:00
alter table t add column e int;
+ ALTER TABLE
alter table t add column f int not null default 7;
+ ALTER TABLE
alter table t add column g text not null;
! 23502
alter table t add column if not exists f int;
+ ALTER TABLE
alter table t add column f int;
! 42701
select id, e, f from t order by id;
= 1|~|7
= 4|~|7
alter table t alter column e set default 9;
+ ALTER TABLE
insert into t(a) values (100) returning e, f;
= 9|7
+ INSERT 0 1
alter table t alter column e drop default;
+ ALTER TABLE
alter table t alter column e set not null;
! 23502
update t set e = 1 where e is null;
+ UPDATE 2
alter table t alter column e set not null;
+ ALTER TABLE
insert into t(a) values (101);
! 23502
alter table t alter column e drop not null;
+ ALTER TABLE
insert into t(a) values (102) returning e;
= ~
+ INSERT 0 1
alter table t rename column e to ee;
+ ALTER TABLE
-- reopen
select ee from t where id = 1;
= 1
select e from t;
! 42703
alter table t drop column ee;
+ ALTER TABLE
alter table t drop column nope;
! 42703
alter table t drop column if exists nope;
+ ALTER TABLE
select * from t where id = 1;
= 1|5|x|~|2024-01-01 00:00:00|7
alter table t rename to t2;
+ ALTER TABLE
select count(*) from t;
! 42P01
select count(*) from t2;
= 4
alter table t2 rename to t;
+ ALTER TABLE
drop table nope;
! 42P01
drop table if exists nope;
+ DROP TABLE
create index t_a on t(a);
+ CREATE INDEX
create index t_a on t(b);
! 42P07
create index if not exists t_a on t(b);
+ CREATE INDEX
create unique index t_f on t(f);
! 23505
create unique index t_ab on t(a, b);
+ CREATE INDEX
drop index t_a;
+ DROP INDEX
drop index t_a;
! 42704
drop index if exists t_a;
+ DROP INDEX
select indexname from pg_indexes where tablename = 't' order by indexname;
= t_a_b_key
= t_ab
= t_pkey
create table k(a int, b int, primary key (a, b));
+ CREATE TABLE
insert into k values (1, 1), (1, 2);
+ INSERT 0 2
insert into k values (1, 1);
! 23505
insert into k values (1, null);
! 23502
create table nopk(a int, b text);
+ CREATE TABLE
insert into nopk values (1, 'a'), (2, 'b'), (2, 'c');
+ INSERT 0 3
alter table nopk add primary key (a);
! 23505
delete from nopk where b = 'c';
+ DELETE 1
alter table nopk add primary key (a);
+ ALTER TABLE
-- reopen
insert into nopk values (1, 'z');
! 23505
insert into nopk(b) values ('z');
! 23502
alter table nopk add constraint nopk_b unique (b);
+ ALTER TABLE
insert into nopk values (3, 'a');
! 23505
alter table nopk drop constraint nopk_b;
+ ALTER TABLE
insert into nopk values (3, 'a');
+ INSERT 0 1
select * from nopk order by a;
= 1|a
= 2|b
= 3|a
create table p(id int primary key, owner int, open boolean);
+ CREATE TABLE
create unique index p_one_open on p(owner) where open;
+ CREATE INDEX
insert into p values (1, 7, true), (2, 7, false), (3, 7, false);
+ INSERT 0 3
-- reopen
insert into p values (4, 7, true);
! 23505
update p set open = true where id = 2;
! 23505
update p set open = false where id = 1;
+ UPDATE 1
update p set open = true where id = 2;
+ UPDATE 1
select * from p order by id;
= 1|7|f
= 2|7|t
= 3|7|f
create table types(a smallint, b bigint, c real, d double precision, e boolean, f date, g timestamptz, h uuid, i jsonb, j bytea, k varchar(10), l char(2), m numeric);
+ CREATE TABLE
insert into types values (1, 2, 3.5, 4.5, true, '2024-01-01', '2024-01-01 00:00+00', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '{"a": 1}', '\x01', 'abc', 'de', 1.2300);
+ INSERT 0 1
insert into types(a) values (40000);
! 22003
insert into types(k) values ('12345678901');
! 22001
insert into types(b) values ('x');
! 22P02
select * from types;
= 1|2|3.5|4.5|t|2024-01-01|2024-01-01 00:00:00+00|a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11|{"a": 1}|\\x01|abc|de|1.2300
create table bad(a int, a int);
! 42701
create table bad(a int primary key, b int primary key);
! 42P16
truncate k, p;
+ TRUNCATE TABLE
select (select count(*) from k), (select count(*) from p);
= 0|0
create temp table tmp(a int);
+ CREATE TABLE
insert into tmp values (1);
+ INSERT 0 1
select * from tmp;
= 1
create table ident(id int generated always as identity primary key, v int);
+ CREATE TABLE
insert into ident(v) values (1), (2) returning *;
= 1|1
= 2|2
+ INSERT 0 2
create sequence s;
+ CREATE SEQUENCE
drop table t, k;
+ DROP TABLE
select count(*) from t;
! 42P01
create table "Mixed Case"("Id" int primary key, "select" text);
+ CREATE TABLE
insert into "Mixed Case" values (1, 'a');
+ INSERT 0 1
-- reopen
select "Id", "select" from "Mixed Case";
= 1|a
-- differs: a name that nothing else has is found in another case, too.
select id from "Mixed Case";
= 1
create table seq(id bigserial primary key, v text);
+ CREATE TABLE
insert into seq(v) values ('a'), ('b');
+ INSERT 0 2
insert into seq values (10, 'c');
+ INSERT 0 1
-- differs: numbers given by hand are skipped, so that no later one is a duplicate.
select nextval('seq_id_seq');
= 11
select setval('seq_id_seq', 20), currval('seq_id_seq');
= 20|20
-- reopen
insert into seq(v) values ('d') returning id;
= 21
+ INSERT 0 1
