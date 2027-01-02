-- What definitions say about other things follows when those get another name, and ALTER DOMAIN changes what is allowed.
create schema app;
+ CREATE SCHEMA

create type mood as enum ('sad', 'ok', 'happy');
+ CREATE TYPE

create domain small as int check (VALUE < 100);
+ CREATE DOMAIN

create sequence counter start 5;
+ CREATE SEQUENCE

create function twice(a int) returns int language sql immutable as 'select a * 2';
+ CREATE FUNCTION

create function greet(m mood) returns text language sql as $$ select 'I am ' || m::text $$;
+ CREATE FUNCTION

create table t(id int primary key default nextval('counter'), m mood default 'ok', s small default 7, d int generated always as (twice((s)::integer)) stored, g text default greet('sad'::mood), check (twice((s)::integer) < 150));
+ CREATE TABLE

create index by_twice on t(twice((s)::integer)) where m <> 'sad'::mood;
+ CREATE INDEX

create view v as select id, m, twice(s) as two from t where m = 'ok'::mood;
+ CREATE VIEW

create view w as select t.id, x.two from t join v x on x.id = t.id;
+ CREATE VIEW

create materialized view mv as select count(*) as n from t;
+ SELECT 1

create function all_of_t() returns setof t language sql as 'select * from t';
+ CREATE FUNCTION

insert into t default values returning *;
= 5|ok|7|14|I am sad
+ INSERT 0 1

alter type mood rename to feeling;
+ ALTER TYPE

alter function twice(int) rename to doubled;
+ ALTER FUNCTION

alter sequence counter rename to tally;
+ ALTER SEQUENCE

alter domain small rename to little;
+ ALTER DOMAIN

insert into t default values returning *;
= 6|ok|7|14|I am sad
+ INSERT 0 1

select * from v order by id;
= 5|ok|14
= 6|ok|14

select column_name, column_default, udt_name, domain_name from information_schema.columns where table_name = 't' order by ordinal_position;
= id|nextval('tally'::regclass)|int4|~
= m|'ok'::feeling|feeling|~
= s|7|int4|little
= d|~|int4|~
= g|greet('sad'::feeling)|text|~

select pg_get_constraintdef(oid) from pg_constraint where conrelid = 't'::regclass and contype = 'c';
= CHECK ((doubled((s)::integer) < 150))

select indexdef from pg_indexes where indexname = 'by_twice';
= CREATE INDEX by_twice ON public.t USING btree (doubled((s)::integer)) WHERE (m <> 'sad'::feeling)

select greet('ok'::feeling);
= I am ok

select 'ok'::mood;
! 42704

select twice(1);
! 42883

select nextval('counter');
! 42P01

select nextval('tally');
= 7

-- tables and views that others read
alter table t rename to things;
+ ALTER TABLE

select * from v order by id;
= 5|ok|14
= 6|ok|14

select * from w order by id;
= 5|14
= 6|14

alter view v rename to kept;
+ ALTER VIEW

select * from w order by id;
= 5|14
= 6|14

refresh materialized view mv;
+ REFRESH MATERIALIZED VIEW

select * from mv;
= 2

insert into things default values returning id;
= 8
+ INSERT 0 1

select count(*) from w;
= 3

select id from all_of_t();
! 42P01

-- to another schema
alter table things set schema app;
+ ALTER TABLE

alter type feeling set schema app;
+ ALTER TYPE

alter function doubled(int) set schema app;
+ ALTER FUNCTION

alter sequence tally set schema app;
+ ALTER SEQUENCE

alter domain little set schema app;
+ ALTER DOMAIN

alter view kept set schema app;
+ ALTER VIEW

alter materialized view mv set schema app;
+ ALTER MATERIALIZED VIEW

alter materialized view app.mv rename to totals;
+ ALTER MATERIALIZED VIEW

insert into app.things default values returning id, m, s, d;
= 9|ok|7|14
+ INSERT 0 1

select * from w order by id;
= 5|14
= 6|14
= 8|14
= 9|14

select * from app.kept order by id;
= 5|ok|14
= 6|ok|14
= 8|ok|14
= 9|ok|14

refresh materialized view app.totals;
+ REFRESH MATERIALIZED VIEW

select * from app.totals;
= 4

select column_name, column_default from information_schema.columns where table_name = 'things' order by ordinal_position;
= id|nextval('app.tally'::regclass)
= m|'ok'::app.feeling
= s|7
= d|~
= g|greet('sad'::app.feeling)

select indexdef from pg_indexes where indexname = 'by_twice';
= CREATE INDEX by_twice ON app.things USING btree (app.doubled((s)::integer)) WHERE (m <> 'sad'::app.feeling)

alter schema app rename to shop;
+ ALTER SCHEMA

insert into shop.things default values returning id, m, s, d;
= 10|ok|7|14
+ INSERT 0 1

select * from w order by id;
= 5|14
= 6|14
= 8|14
= 9|14
= 10|14

select * from app.things;
! 42P01

select n.nspname, c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace where n.nspname in ('app', 'shop') order by 1, 2;
= shop|by_twice
= shop|kept
= shop|t_pkey
= shop|tally
= shop|things
= shop|totals

select n.nspname, c.typname from pg_type c join pg_namespace n on n.oid = c.typnamespace where n.nspname in ('app', 'shop') and typtype in ('e', 'd') order by 1, 2;
= shop|feeling
= shop|little

select n.nspname, c.proname from pg_proc c join pg_namespace n on n.oid = c.pronamespace where n.nspname in ('app', 'shop') order by 1, 2;
= shop|doubled

alter schema nothing rename to x;
! 3F000

alter schema shop rename to public;
! 42P06

alter schema shop rename to pg_shop;
! 42939

-- reopen
insert into shop.things default values returning id, m, s, d;
= 11|ok|7|14
+ INSERT 0 1

select * from w order by id;
= 5|14
= 6|14
= 8|14
= 9|14
= 10|14
= 11|14

select count(*) from shop.kept;
= 6

drop schema shop;
! 2BP01

drop schema shop cascade;
+ DROP SCHEMA

select * from w;
! 42P01

-- columns of a view
create table base(a int, b int);
+ CREATE TABLE

insert into base values (1, 2);
+ INSERT 0 1

create view shown as select a, b from base;
+ CREATE VIEW

alter view shown rename column a to first;
+ ALTER VIEW

select first, b from shown;
= 1|2

select a from shown;
! 42703

alter view shown rename b to second;
+ ALTER VIEW

select * from shown;
= 1|2

alter view shown rename column nothing to x;
! 42703

alter view shown rename column first to second;
! 42701

alter table shown rename column second to third;
+ ALTER TABLE

select * from shown;
= 1|2

-- domains
create domain pos as int check (VALUE > 0);
+ CREATE DOMAIN

create table prices(id int primary key, p pos, q pos default 5, many int[]);
+ CREATE TABLE

insert into prices values (1, 10), (2, 200);
+ INSERT 0 2

insert into prices values (3, -1);
! 23514

alter domain pos add constraint limited check (VALUE < 100);
! 23514

alter domain pos add constraint limited check (VALUE < 1000);
+ ALTER DOMAIN

alter domain pos add constraint limited check (VALUE < 1000);
! 42710

insert into prices values (3, 5000);
! 23514

alter domain pos add check (VALUE <> 13);
+ ALTER DOMAIN

insert into prices values (3, 13);
! 23514

select conname, pg_get_constraintdef(oid) from pg_constraint where contypid = 'pos'::regtype order by 1;
= limited|CHECK ((VALUE < 1000))
= pos_check|CHECK ((VALUE > 0))
= pos_check1|CHECK ((VALUE <> 13))

alter domain pos rename constraint limited to capped;
+ ALTER DOMAIN

insert into prices values (3, 5000);
! 23514

alter domain pos drop constraint capped;
+ ALTER DOMAIN

insert into prices values (3, 5000);
+ INSERT 0 1

alter domain pos drop constraint capped;
! 42704

alter domain pos drop constraint if exists capped;
+ ALTER DOMAIN

alter domain pos set default 42;
+ ALTER DOMAIN

insert into prices(id) values (4) returning *;
= 4|42|5|~
+ INSERT 0 1

alter domain pos drop default;
+ ALTER DOMAIN

insert into prices(id) values (5) returning *;
= 5|~|5|~
+ INSERT 0 1

alter domain pos set not null;
! 23502

update prices set p = 1 where p is null;
+ UPDATE 1

alter domain pos set not null;
+ ALTER DOMAIN

insert into prices(id) values (6);
! 23502

alter domain pos drop not null;
+ ALTER DOMAIN

insert into prices(id) values (6) returning *;
= 6|~|5|~
+ INSERT 0 1

alter domain pos add constraint later check (VALUE < 50) not valid;
+ ALTER DOMAIN

insert into prices values (7, 60);
! 23514

alter domain pos validate constraint later;
! 23514

delete from prices where p >= 50;
+ DELETE 2

alter domain pos validate constraint later;
+ ALTER DOMAIN

alter domain pos validate constraint nothing;
! 42704

alter domain nothing add check (VALUE > 1);
! 42704

select 99::pos;
! 23514

select 9::pos;
= 9

create domain tiny as pos check (VALUE < 10);
+ CREATE DOMAIN

create table tinies(t tiny);
+ CREATE TABLE

insert into tinies values (5);
+ INSERT 0 1

alter domain pos add check (VALUE <> 5);
! 23514

alter domain pos add check (VALUE <> 6);
+ ALTER DOMAIN

insert into tinies values (6);
! 23514

insert into tinies values (7);
+ INSERT 0 1

-- reopen
insert into tinies values (6);
! 23514

insert into tinies values (11);
! 23514

select conname, pg_get_constraintdef(oid) from pg_constraint where contypid = 'pos'::regtype order by 1;
= later|CHECK ((VALUE < 50))
= pos_check|CHECK ((VALUE > 0))
= pos_check1|CHECK ((VALUE <> 13))
= pos_check2|CHECK ((VALUE <> 6))

drop function if exists nothing(int);
+ DROP FUNCTION

create function area(a int) returns int language sql immutable as 'select a * 2';
+ CREATE FUNCTION

create function area(a text) returns int language sql immutable as 'select 1';
+ CREATE FUNCTION

alter function area(text) rename to other;
+ ALTER FUNCTION

alter function area(int) rename to surface;
+ ALTER FUNCTION

select surface(4), other('x');
= 8|1

-- functions in indexes, conditions and generated columns
create function norm(t text) returns text language sql immutable strict as $$ select lower(trim(t)) $$;
+ CREATE FUNCTION

create table words(w text, n text generated always as (norm(w)) stored, check (norm(w) <> 'bad'));
+ CREATE TABLE

create unique index one_word on words(norm(w));
+ CREATE INDEX

insert into words values ('  Hello '), (null), ('Two') returning *;
=   Hello |hello
= Two|two
= ~|~
+ INSERT 0 3

insert into words values ('HELLO');
! 23505

insert into words values (' BAD');
! 23514

select * from words where norm(w) = 'two';
= Two|two

create or replace function norm(t text) returns text language sql immutable strict as $$ select upper(trim(t)) $$;
+ CREATE FUNCTION

select w from words where norm(w) = 'TWO';
= Two

insert into words values ('two');
! 23505

insert into words values ('three') returning *;
= three|THREE
+ INSERT 0 1

drop function norm(text);
! 2BP01

drop function norm(text) cascade;
+ DROP FUNCTION

select * from words order by w;
=   Hello 
= Two
= three
= ~

insert into words(w) values ('hello') returning *;
= hello
+ INSERT 0 1

-- what an index or generated column needs
create function now_text() returns text language sql volatile as $$ select now()::text $$;
+ CREATE FUNCTION

create index bad on words(now_text());
! 42P17

create table bad(a int, b text generated always as (now_text()) stored);
! 42P17

-- functions and domains that need each other
create function is_even(a int) returns boolean language sql immutable as 'select a % 2 = 0';
+ CREATE FUNCTION

create domain even as int check (is_even(value));
+ CREATE DOMAIN

create function half(a even) returns int language sql as 'select a / 2';
+ CREATE FUNCTION

create function next_even(a even) returns even language plpgsql as $$ begin return a + 2; end $$;
+ CREATE FUNCTION

select half(4), next_even(4);
= 2|6

select half(3);
! 23514

select 3::even;
! 23514

create function wrong_even() returns even language plpgsql as $$ begin return 5; end $$;
+ CREATE FUNCTION

select wrong_even();
! 23514

create table evens(e even);
+ CREATE TABLE

insert into evens values (2), (4);
+ INSERT 0 2

insert into evens values (next_even(6));
+ INSERT 0 1

insert into evens values (5);
! 23514

select * from evens order by 1;
= 2
= 4
= 8

drop function is_even(int);
! 2BP01

drop function is_even(int) cascade;
+ DROP FUNCTION

select 3::even;
= 3

insert into evens values (7) returning *;
= 7
+ INSERT 0 1

select conname from pg_constraint where contypid = 'even'::regtype;

-- several functions with the same name: what uses one of them keeps that one
create function norm(a int) returns text language sql immutable strict as $$ select 'n' || a $$;
+ CREATE FUNCTION

create function norm(t text) returns text language sql immutable strict as $$ select lower(trim(t)) $$;
+ CREATE FUNCTION

create function norm(t text, u text) returns text language sql immutable as $$ select norm(t) || norm(u) $$;
+ CREATE FUNCTION

create table marks(w text, a int, n text generated always as (norm(w)) stored, d text default norm(7), check (norm(w) <> 'bad'));
+ CREATE TABLE

create index marks_a on marks(norm(a)) where norm(a) > 'n3';
+ CREATE INDEX

create view marked as select norm(w) x, norm(a) y from marks where norm(w, 'x') <> 'y';
+ CREATE VIEW

create view plain as select a from marks where norm(a) <> 'n1';
+ CREATE VIEW

create domain low as text default norm(5) check (norm(value) = value);
+ CREATE DOMAIN

create function seen() returns trigger language plpgsql as $$ begin return new; end $$;
+ CREATE FUNCTION

create trigger only_some before insert on marks for each row when (norm(new.w) <> 'quiet') execute function seen();
+ CREATE TRIGGER

insert into marks values (' One ', 1), ('TWO', 4);
+ INSERT 0 2

drop function norm(text, text);
! 2BP01

drop view marked;
+ DROP VIEW

drop function norm(text, text);
+ DROP FUNCTION

drop function norm(text);
! 2BP01

drop function norm(int);
! 2BP01

drop view plain;
+ DROP VIEW

drop function norm(int);
! 2BP01

drop index marks_a;
+ DROP INDEX

drop function norm(int);
! 2BP01

alter table marks alter column d drop default;
+ ALTER TABLE

drop function norm(int);
! 2BP01

alter domain low drop default;
+ ALTER DOMAIN

drop function norm(int);
+ DROP FUNCTION

select w, a, n, d from marks order by a;
=  One |1|one|n7
= TWO|4|two|n7

insert into marks values ('bad ', 1);
! 23514

drop function norm(text);
! 2BP01

drop trigger only_some on marks;
+ DROP TRIGGER

drop function norm(text);
! 2BP01

drop domain low;
+ DROP DOMAIN

drop function norm(text);
! 2BP01

create function norm(a int) returns text language sql immutable strict as $$ select 'm' || a $$;
+ CREATE FUNCTION

drop function norm(text) cascade;
+ DROP FUNCTION

insert into marks values ('bad ', 3);
+ INSERT 0 1

select * from marks order by a;
=  One |1|n7
= bad |3|~
= TWO|4|n7

select norm(3);
= m3

drop function norm(int);
+ DROP FUNCTION

drop function seen();
+ DROP FUNCTION

-- what uses a type: not only columns
create type tone as enum ('low', 'high');
+ CREATE TYPE

create table heard(id int primary key, t text default 'low'::tone::text, k tone, check (t::tone <> 'high' or id > 5));
+ CREATE TABLE

create index heard_low on heard(id) where k = 'low';
+ CREATE INDEX

create view hearing as select id, 'low'::tone = 'high' as x from heard;
+ CREATE VIEW

create function louder(a tone) returns tone language sql as $$ select 'high'::tone $$;
+ CREATE FUNCTION

create domain calm as text default 'low'::tone::text check (value::tone <> 'high');
+ CREATE DOMAIN

create table quiet(c calm, list tone[], k tone, n int);
+ CREATE TABLE

insert into quiet(list, k, n) values ('{low,high}', 'high', 1);
+ INSERT 0 1

insert into heard values (1, 'low', 'low'), (7, 'high', 'low');
+ INSERT 0 2

drop type tone;
! 2BP01

drop view hearing;
+ DROP VIEW

drop type tone;
! 2BP01

drop function louder(tone);
+ DROP FUNCTION

drop type tone;
! 2BP01

alter table quiet drop column k;
+ ALTER TABLE

drop type tone;
! 2BP01

alter table quiet drop column list;
+ ALTER TABLE

drop type tone;
! 2BP01

select * from quiet;
= low|1

insert into quiet values ('high');
! 23514

alter domain calm drop constraint calm_check;
+ ALTER DOMAIN

drop type tone;
! 2BP01

alter domain calm drop default;
+ ALTER DOMAIN

drop type tone;
! 2BP01

alter table heard drop column k;
+ ALTER TABLE

select indexname from pg_indexes where tablename = 'heard' order by 1;
= heard_pkey

drop type tone;
! 2BP01

alter table heard alter column t drop default;
+ ALTER TABLE

drop type tone;
! 2BP01

alter table heard drop constraint heard_check;
+ ALTER TABLE

drop type tone;
+ DROP TYPE

select * from heard order by id;
= 1|low
= 7|high

create type tone as enum ('low', 'high');
+ CREATE TYPE

alter table heard alter column t set default 'high'::tone;
+ ALTER TABLE

alter table heard add constraint deep check (t::tone is not null);
+ ALTER TABLE

alter table heard add column k tone default 'high';
+ ALTER TABLE

create index heard_low on heard(id) where k = 'low';
+ CREATE INDEX

create view hearing as select id, 'low'::tone = 'high' as x from heard;
+ CREATE VIEW

create view hearing_more as select x from hearing;
+ CREATE VIEW

create materialized view hearing_most as select 'low'::tone as x;
+ SELECT 1

create function louder(a tone) returns tone language sql as $$ select 'high'::tone $$;
+ CREATE FUNCTION

create function loudest() returns tone[] language sql as $$ select array['high'::tone] $$;
+ CREATE FUNCTION

alter domain calm set default 'low'::tone::text;
+ ALTER DOMAIN

alter domain calm add constraint calm_check check (value::tone <> 'high');
+ ALTER DOMAIN

alter table quiet add column list tone[], add column k tone;
+ ALTER TABLE

update quiet set list = '{high}', k = 'low';
+ UPDATE 1

drop type tone cascade;
+ DROP TYPE

select * from quiet;
= 1

insert into quiet values ('anything') returning *;
! 22P02

insert into quiet(n) values (5) returning *;
= 5
+ INSERT 0 1

insert into heard values (8, 'neither') returning *;
= 8|neither
+ INSERT 0 1

select * from hearing;
! 42P01

select * from hearing_most;
! 42P01

select proname from pg_proc where proname like 'loud%';

select conname from pg_constraint where conrelid = 'heard'::regclass order by 1;
= heard_pkey

select indexname from pg_indexes where tablename = 'heard' order by 1;
= heard_pkey

drop table heard, quiet;
+ DROP TABLE

drop domain calm;
! 42704

-- a label with another name has it everywhere
create type level as enum ('one', 'two');
+ CREATE TYPE

create table levels(a level default 'one', b int, more level[] default '{one,two}');
+ CREATE TABLE

insert into levels values ('one', 1), ('two', 2, '{}');
! 42601

insert into levels values ('one', 1, '{one,two}'), ('two', 2, '{}');
+ INSERT 0 2

alter type level rename value 'one' to 'first';
+ ALTER TYPE

insert into levels(b) values (3) returning *;
= first|3|{first,two}
+ INSERT 0 1

select * from levels where a = 'first' order by b;
= first|1|{first,two}
= first|3|{first,two}

select * from levels where a = 'one';
! 22P02

select * from levels where a in ('first', 'nothing');
! 22P02

select * from levels where a < 'nothing';
! 22P02

select * from levels where a between 'first' and 'nothing';
! 22P02

select * from levels where a <> 'two' order by b;
= first|1|{first,two}
= first|3|{first,two}

create view second as select * from levels where a = 'two'::level;
+ CREATE VIEW

begin;
+ BEGIN

-- differs: bloodpg keeps constants as they were written, so it does not rename one that something uses
alter type level rename value 'two' to 'last';
! 0A000

rollback;
+ ROLLBACK

drop view second;
+ DROP VIEW

alter table levels add constraint only_two check (a <> 'two' or b > 0);
+ ALTER TABLE

begin;
+ BEGIN

-- differs: bloodpg keeps constants as they were written, so it does not rename one that something uses
alter type level rename value 'two' to 'last';
! 0A000

rollback;
+ ROLLBACK

alter table levels drop constraint only_two;
+ ALTER TABLE

create index levels_two on levels(b) where a = 'two';
+ CREATE INDEX

begin;
+ BEGIN

-- differs: bloodpg keeps constants as they were written, so it does not rename one that something uses
alter type level rename value 'two' to 'last';
! 0A000

rollback;
+ ROLLBACK

drop index levels_two;
+ DROP INDEX

alter type level rename value 'two' to 'last';
+ ALTER TYPE

insert into levels values ('last', -1) returning *;
= last|-1|{first,last}
+ INSERT 0 1

drop type level cascade;
+ DROP TYPE

select * from levels order by b;
= -1
= 1
= 2
= 3

drop table levels;
+ DROP TABLE

