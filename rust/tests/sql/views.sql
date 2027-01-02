-- Views, sequences, schemas and comments.
create table t(id int primary key, a text, n int);
+ CREATE TABLE
insert into t values (1,'x',10),(2,'y',20),(3,'x',30);
+ INSERT 0 3
create view v as select id, upper(a) as a, n from t where n > 10;
+ CREATE VIEW
select * from v order by id;
= 2|Y|20
= 3|X|30
select a, count(*) from v group by a order by a;
= X|1
= Y|1
select v.id, t.a from v join t using (id) order by 1;
= 2|y
= 3|x
create view v2(num, total) as select a, sum(n) from t group by a;
+ CREATE VIEW
select * from v2 order by num;
= x|40
= y|20
create view v3 as select num from v2 where total > 20;
+ CREATE VIEW
select * from v3 order by 1;
= x
create view v as select 1;
! 42P07
create or replace view v as select id, upper(a) as a, n, n * 2 as twice from t;
+ CREATE VIEW
select * from v order by id;
= 1|X|10|20
= 2|Y|20|40
= 3|X|30|60
create or replace view v as select id from t;
! 42P16
create or replace view v as select id as other, upper(a) as a, n, n * 2 as twice from t;
! 42P16
create view star as select * from t;
+ CREATE VIEW
alter table t add extra int default 7;
+ ALTER TABLE
select * from star order by id;
= 1|x|10
= 2|y|20
= 3|x|30
select * from t order by id;
= 1|x|10|7
= 2|y|20|7
= 3|x|30|7
drop table t;
! 2BP01
drop view v2;
! 2BP01
alter table t drop column n;
! 2BP01
insert into v values (1);
! 23505
create view bad as select nope from t;
! 42703
create view bad as select 1 as x, 2 as x;
! 42701
select table_name, table_type from information_schema.tables where table_schema = 'public' order by 1;
= star|VIEW
= t|BASE TABLE
= v|VIEW
= v2|VIEW
= v3|VIEW
select viewname, definition like '%FROM v2%' or definition like '%from v2%' from pg_views where schemaname = 'public' and viewname = 'v3';
= v3|t
-- reopen
select * from v3 order by 1;
= x
select * from star order by id;
= 1|x|10
= 2|y|20
= 3|x|30
drop view v2 cascade;
+ DROP VIEW
select viewname from pg_views where schemaname = 'public' order by 1;
= star
= v
drop view if exists nothing;
+ DROP VIEW
drop view nothing;
! 42P01
drop view t;
! 42809
drop table v;
! 42809
create materialized view mv as select a, sum(n) as s from t group by a;
+ SELECT 2
select * from mv order by a;
= x|40
= y|20
insert into t values (4,'z',1);
+ INSERT 0 1
select * from mv order by a;
= x|40
= y|20
refresh materialized view mv;
+ REFRESH MATERIALIZED VIEW
select * from mv order by a;
= x|40
= y|20
= z|1
create unique index on mv(a);
+ CREATE INDEX
select s from mv where a = 'z';
= 1
insert into mv values ('q', 1);
! 42809
-- reopen
select * from mv order by a;
= x|40
= y|20
= z|1
insert into t values (5,'w',5);
+ INSERT 0 1
refresh materialized view mv;
+ REFRESH MATERIALIZED VIEW
select count(*) from mv;
= 4
drop materialized view mv;
+ DROP MATERIALIZED VIEW
select * from mv;
! 42P01
-- Sequences
create sequence s;
+ CREATE SEQUENCE
select nextval('s'), nextval('s'), currval('s'), lastval();
= 1|2|2|2
create sequence s2 start 10 increment -2 minvalue 5 maxvalue 10;
+ CREATE SEQUENCE
select nextval('s2'), nextval('s2'), nextval('s2');
= 10|8|6
select nextval('s2');
! 2200H
create sequence s3 minvalue 1 maxvalue 2 cycle;
+ CREATE SEQUENCE
select nextval('s3'), nextval('s3'), nextval('s3');
= 1|2|1
select setval('s', 50), nextval('s'), setval('s', 60, false), nextval('s');
= 50|51|60|60
select setval('s2', 100);
! 22003
alter sequence s restart with 7;
+ ALTER SEQUENCE
select nextval('s');
= 7
alter sequence s increment by 5;
+ ALTER SEQUENCE
select nextval('s');
= 12
create table us(id int default nextval('s'), v int);
+ CREATE TABLE
insert into us(v) values (1), (2) returning id;
= 17
= 22
+ INSERT 0 2
drop sequence s;
! 2BP01
select last_value, is_called from s3;
= 1|t
alter sequence s3 owned by us.v;
+ ALTER SEQUENCE
drop table us;
+ DROP TABLE
select nextval('s3');
! 42P01
select nextval('nope');
! 42P01
select currval('s2');
= 6
create sequence s2;
! 42P07
create sequence if not exists s2;
+ CREATE SEQUENCE
alter sequence s rename to renamed;
+ ALTER SEQUENCE
select nextval('renamed');
= 27
-- reopen
select nextval('s2');
! 2200H
select setval('s2', 9), nextval('s2');
= 9|7
select sequencename, start_value, min_value, max_value, increment_by, cycle from pg_sequences order by 1;
= renamed|1|1|9223372036854775807|5|f
= s2|10|5|10|-2|f
create table ser(id serial primary key, big bigserial, v int);
+ CREATE TABLE
insert into ser(v) values (1), (2) returning *;
= 1|1|1
= 2|2|2
+ INSERT 0 2
select pg_get_serial_sequence('ser', 'id'), pg_get_serial_sequence('ser', 'big'), pg_get_serial_sequence('ser', 'v');
= public.ser_id_seq|public.ser_big_seq|~
select currval('ser_id_seq'), currval(pg_get_serial_sequence('ser', 'big'));
= 2|2
select setval('ser_id_seq', 100);
= 100
insert into ser(v) values (3) returning id, big;
= 101|3
+ INSERT 0 1
-- Schemas
create schema app;
+ CREATE SCHEMA
create schema app;
! 42P06
create schema if not exists app;
+ CREATE SCHEMA
create table app.t(id int primary key, x text);
+ CREATE TABLE
insert into app.t values (1, 'in app');
+ INSERT 0 1
select * from app.t;
= 1|in app
select count(*) from t;
= 5
create table nowhere.t(id int);
! 3F000
set search_path = app, public;
+ SET
select * from t;
= 1|in app
select * from v;
= 1|X|10|20
= 2|Y|20|40
= 3|X|30|60
= 4|Z|1|2
= 5|W|5|10
create table here(id serial primary key, r int references t);
+ CREATE TABLE
insert into here(r) values (1) returning *;
= 1|1
+ INSERT 0 1
insert into here(r) values (2);
! 23503
set search_path = public;
+ SET
select * from app.here;
= 1|1
select schemaname, tablename from pg_tables where schemaname in ('public', 'app') order by 1, 2;
= app|here
= app|t
= public|ser
= public|t
create view app.v as select x from app.t;
+ CREATE VIEW
select * from app.v;
= in app
alter table app.here set schema public;
+ ALTER TABLE
select * from here;
= 1|1
create type app.color as enum ('red', 'blue');
+ CREATE TYPE
create table app.c(c app.color);
+ CREATE TABLE
insert into app.c values ('red'), ('green');
! 22P02
insert into app.c values ('red');
+ INSERT 0 1
select * from app.c;
= red
-- reopen
select * from app.c;
= red
select * from app.v;
= in app
insert into app.t values (1, 'dup');
! 23505
drop schema app;
! 2BP01
drop schema app cascade;
+ DROP SCHEMA
select * from app.t;
! 42P01
select nspname from pg_namespace where nspname in ('app', 'public') order by 1;
= public
select current_schema, current_schemas(false);
= public|{public}
-- Comments
comment on table t is 'a table';
+ COMMENT
comment on column t.a is 'a column';
+ COMMENT
comment on view v is 'a view';
+ COMMENT
comment on column t.nope is 'x';
! 42703
comment on table nope is 'x';
! 42P01
select obj_description('t'::regclass), obj_description('t'::regclass, 'pg_class'), col_description('t'::regclass, 2), col_description('t'::regclass, 1);
= a table|a table|a column|~
select description from pg_description where objoid = 't'::regclass order by objsubid;
= a table
= a column
-- reopen
comment on column t.a is null;
+ COMMENT
select obj_description('t'::regclass), col_description('t'::regclass, 2);
= a table|~
select obj_description('v'::regclass);
= a view
create temp table tmp(id int);
+ CREATE TABLE
insert into tmp values (1);
+ INSERT 0 1
create temp table t(id int, only_here int);
+ CREATE TABLE
select * from t;
select * from public.t order by id limit 1;
= 1|x|10|7
drop table t;
+ DROP TABLE
select count(*) from t;
= 5
2: select * from tmp;
! 42P01
create temp table onc(x int) on commit delete rows;
+ CREATE TABLE
begin;
+ BEGIN
insert into onc values (1);
+ INSERT 0 1
select count(*) from onc;
= 1
commit;
+ COMMIT
select count(*) from onc;
= 0
create temp table gone on commit drop as select 1 as x;
+ SELECT 1
select * from gone;
! 42P01
create table as1 as select id, a, n * 1.5 as m from public.t where id < 3;
+ SELECT 2
select * from as1 order by id;
= 1|x|15.0
= 2|y|30.0
create table as2(x, y) as select 1, 'a' union select 2, 'b';
+ SELECT 2
select * from as2 order by x;
= 1|a
= 2|b
create table as3 as select * from as1 with no data;
+ CREATE TABLE AS
select count(*) from as3;
= 0
create table lk(like ser including all);
+ CREATE TABLE
insert into lk(v) values (1) returning big;
= 4
+ INSERT 0 1
select column_name, data_type, is_nullable from information_schema.columns where table_name = 'as1' order by ordinal_position;
= id|integer|YES
= a|text|YES
= m|numeric|YES
select * into as4 from as1 where id = 1;
+ SELECT 1
select * from as4;
= 1|x|15.0
