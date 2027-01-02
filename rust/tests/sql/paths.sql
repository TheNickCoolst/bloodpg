-- What names without a schema mean depends on search_path; what is stored means what it meant when it was written.
create schema app;
+ CREATE SCHEMA

create schema "My App";
+ CREATE SCHEMA

create table t(id int primary key, v text);
+ CREATE TABLE

create table app.t(id int primary key, v text);
+ CREATE TABLE

create table only_public(id int primary key, v text);
+ CREATE TABLE

create table app.only_app(id int primary key, v text);
+ CREATE TABLE

insert into t values (1, 'public');
+ INSERT 0 1

insert into app.t values (1, 'app');
+ INSERT 0 1

insert into only_public values (1, 'public');
+ INSERT 0 1

insert into app.only_app values (1, 'app');
+ INSERT 0 1

create type mood as enum ('sad', 'happy');
+ CREATE TYPE

create type app.mood as enum ('bad', 'good');
+ CREATE TYPE

create type only_mood as enum ('a', 'b');
+ CREATE TYPE

create domain small as int check (value < 10);
+ CREATE DOMAIN

create domain app.small as int check (value < 5);
+ CREATE DOMAIN

create function who() returns text language sql as 'select ''public''::text';
+ CREATE FUNCTION

create function app.who() returns text language sql as 'select ''app''::text';
+ CREATE FUNCTION

create function only_who() returns text language sql as 'select ''only''::text';
+ CREATE FUNCTION

create sequence s start 100;
+ CREATE SEQUENCE

create sequence app.s start 200;
+ CREATE SEQUENCE

create sequence only_s start 300;
+ CREATE SEQUENCE

create index only_i on only_public(v);
+ CREATE INDEX

create view only_view as select id, v from only_public;
+ CREATE VIEW

-- with the usual path
show search_path;
= "$user", public
+ SHOW

select current_schema(), current_schemas(true), current_schemas(false);
= public|{pg_catalog,public}|{public}

select * from t;
= 1|public

select * from only_app;
! 42P01

select who(), nextval('s'), 'happy'::mood, 7::small;
= public|100|happy|7

-- with the other schema alone
set search_path = app;
+ SET

show search_path;
= app
+ SHOW

select current_schema(), current_schemas(true), current_schemas(false);
= app|{pg_catalog,app}|{app}

select * from t;
= 1|app

select * from only_app;
= 1|app

select * from only_public;
! 42P01

select * from public.only_public;
= 1|public

select * from only_view;
! 42P01

select * from public.only_view;
= 1|public

select who(), nextval('s');
= app|200

select only_who();
! 42883

select public.only_who(), public.who();
= only|public

select nextval('only_s');
! 42P01

select nextval('public.only_s');
= 300

select 'good'::mood;
= good

select 'happy'::mood;
! 22P02

select 'a'::only_mood;
! 42704

select 'a'::public.only_mood;
= a

select 7::small;
! 23514

select 7::public.small;
= 7

insert into only_public values (2, 'x');
! 42P01

update only_public set v = 'x';
! 42P01

delete from only_public;
! 42P01

truncate only_public;
! 42P01

drop table only_public;
! 42P01

drop table if exists only_public;
+ DROP TABLE

drop view only_view;
! 42P01

drop view if exists only_view;
+ DROP VIEW

drop sequence only_s;
! 42P01

drop type only_mood;
! 42704

drop function only_who();
! 42883

drop function if exists only_who();
+ DROP FUNCTION

drop index only_i;
! 42704

drop index if exists only_i;
+ DROP INDEX

alter table only_public add column z int;
! 42P01

alter table only_public rename to other;
! 42P01

alter type only_mood add value 'c';
! 42704

alter sequence only_s restart;
! 42P01

create index on only_public(v);
! 42P01

create view w as select * from only_public;
! 42P01

create table x(m only_mood);
! 42704

create table x(id int references only_public(id));
! 42P01

comment on table only_public is 'x';
! 42P01

lock table only_public;
! 25P01

analyze only_public;
! 42P01

select pg_get_serial_sequence('only_public', 'id');
! 42P01

select 'only_public'::regclass;
! 42P01

select to_regclass('only_public'), to_regclass('public.only_public'), to_regclass('t'), to_regclass('public.t');
= ~|public.only_public|t|public.t

select to_regtype('only_mood'), to_regtype('public.only_mood'), to_regtype('mood'), to_regtype('public.mood');
= ~|public.only_mood|mood|public.mood

select to_regproc('only_who'), to_regproc('public.only_who'), to_regproc('who'), to_regproc('public.who');
= ~|public.only_who|who|public.who

select 'public.only_who'::regproc, 'public.only_who()'::regprocedure, 'who()'::regprocedure;
= public.only_who|public.only_who()|who()

select c.relname, n.nspname, pg_table_is_visible(c.oid) from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relname in ('t', 'only_public', 'only_app', 'only_view', 'only_s', 's') order by 1, 2;
= only_app|app|t
= only_public|public|f
= only_s|public|f
= only_view|public|f
= s|app|t
= s|public|f
= t|app|t
= t|public|f

select t.typname, n.nspname, pg_type_is_visible(t.oid) from pg_type t join pg_namespace n on n.oid = t.typnamespace where t.typname in ('mood', 'only_mood', 'small') order by 1, 2;
= mood|app|t
= mood|public|f
= only_mood|public|f
= small|app|t
= small|public|f

select p.proname, n.nspname, pg_function_is_visible(p.oid) from pg_proc p join pg_namespace n on n.oid = p.pronamespace where p.proname in ('who', 'only_who') order by 1, 2;
= only_who|public|f
= who|app|t
= who|public|f

select pg_get_indexdef('public.only_i'::regclass);
= CREATE INDEX only_i ON public.only_public USING btree (v)

select pg_get_viewdef('public.only_view'::regclass);
-- differs: views are shown as they were written
=  select id, v from public.only_public;

-- what is made with this path belongs to the schema
create table made(id serial primary key, m mood default 'good', n int default nextval('s'), w text default who(), k small);
+ CREATE TABLE

create type made_type as enum ('x');
+ CREATE TYPE

create function made_function() returns text language sql as 'select who()';
+ CREATE FUNCTION

create view made_view as select id, v, who() as w from t;
+ CREATE VIEW

create sequence made_s;
+ CREATE SEQUENCE

create index made_i on made(w);
+ CREATE INDEX

create domain made_domain as text;
+ CREATE DOMAIN

create procedure made_procedure() language plpgsql as $$ begin update t set v = v || '!'; end $$;
+ CREATE PROCEDURE

insert into made default values returning *;
= 1|good|201|app|~
+ INSERT 0 1

select made_function();
= app

select * from made_view;
= 1|app|app

call made_procedure();
+ CALL

select n.nspname, c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relname like 'made%' order by 1, 2;
= app|made
= app|made_i
= app|made_id_seq
= app|made_pkey
= app|made_s
= app|made_view

select n.nspname, c.typname from pg_type c join pg_namespace n on n.oid = c.typnamespace where c.typname in ('made_type', 'made_domain') order by 1, 2;
= app|made_domain
= app|made_type

select n.nspname, c.proname from pg_proc c join pg_namespace n on n.oid = c.pronamespace where c.proname like 'made%' order by 1, 2;
= app|made_function
= app|made_procedure

-- seen from outside
reset search_path;
+ RESET

select * from made;
! 42P01

select * from app.t;
= 1|app!

insert into app.made default values returning *;
= 2|good|202|app|~
+ INSERT 0 1

select app.made_function();
= public

select * from app.made_view;
= 1|app!|app

select pg_get_viewdef('app.made_view'::regclass);
-- differs: views are shown as they were written
=  select id, v, app.who() as w from app.t;

select made_function();
! 42883

select 'x'::made_type;
! 42704

select 'x'::app.made_type;
= x

-- the other way round: made in public, used with another path
create function plus_one(a int) returns int language sql immutable as 'select a + 1';
+ CREATE FUNCTION

create table stored(id int primary key default nextval('only_s'), m only_mood default 'b', k small, p int generated always as (plus_one(id)) stored, q text default only_who(), check (plus_one(id) > 0));
+ CREATE TABLE

create index stored_i on stored(plus_one(id));
+ CREATE INDEX

create function on_stored() returns trigger language plpgsql as $$ begin new.q := new.q || tg_table_name || tg_table_schema; return new; end $$;
+ CREATE FUNCTION

create trigger tr before insert on stored for each row execute function on_stored();
+ CREATE TRIGGER

create view stored_view as select id, only_who() as o, 'a'::only_mood as m from stored where plus_one(id) > 1;
+ CREATE VIEW

set search_path = app;
+ SET

insert into public.stored(k) values (3) returning *;
= 301|b|3|302|onlystoredpublic
+ INSERT 0 1

insert into public.stored(k) values (30) returning *;
! 23514

select * from public.stored_view;
= 301|only|a

select id from public.stored where public.plus_one(id) = 302;
= 301

update public.stored set k = 4 returning *;
= 301|b|4|302|onlystoredpublic
+ UPDATE 1

select plus_one(1);
! 42883

select column_name, column_default from information_schema.columns where table_schema = 'public' and table_name = 'stored' order by ordinal_position;
= id|nextval('public.only_s'::regclass)
= m|'b'::public.only_mood
= k|~
= p|~
= q|public.only_who()

select conname, pg_get_constraintdef(oid) from pg_constraint where conrelid = 'public.stored'::regclass order by 1;
= stored_id_check|CHECK ((public.plus_one(id) > 0))
= stored_pkey|PRIMARY KEY (id)

select pg_get_indexdef('public.stored_i'::regclass);
= CREATE INDEX stored_i ON public.stored USING btree (public.plus_one(id))

reset search_path;
+ RESET

select column_name, column_default from information_schema.columns where table_schema = 'public' and table_name = 'stored' order by ordinal_position;
= id|nextval('only_s'::regclass)
= m|'b'::only_mood
= k|~
= p|~
= q|only_who()

-- bodies of functions look for names when they run
create function reads_t() returns text language plpgsql as $$ begin return (select v from t where id = 1); end $$;
+ CREATE FUNCTION

create function reads_t_sql() returns text language sql as 'select v from t where id = 1';
+ CREATE FUNCTION

create function reads_fixed() returns text language plpgsql set search_path = public as $$ begin return (select v from t where id = 1); end $$;
+ CREATE FUNCTION

select reads_t(), reads_t_sql(), reads_fixed();
= public|public|public

set search_path = app;
+ SET

select public.reads_t(), public.reads_t_sql(), public.reads_fixed();
= app!|app!|public

set search_path = app, public;
+ SET

select reads_t(), reads_t_sql(), reads_fixed(), who(), only_who();
= app!|app!|public|app|only

select current_schema(), current_schemas(false);
= app|{app,public}

select * from only_public;
= 1|public

select * from only_app;
= 1|app

select v from t;
= app!

select 'a'::only_mood, 'good'::mood;
= a|good

select 'happy'::mood;
! 22P02

set search_path = public, app;
+ SET

select v from t;
= public

select 'happy'::mood, who();
= happy|public

select * from only_app;
= 1|app

create table first_wins(a int);
+ CREATE TABLE

select n.nspname from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relname = 'first_wins';
= public

-- nothing at all
set search_path = '';
+ SET

select current_schema(), current_schemas(true), current_schemas(false);
= ~|{pg_catalog}|{}

select * from t;
! 42P01

select count(*) from pg_class where relname = 'only_public';
= 1

select count(*) from pg_catalog.pg_class where relname = 'only_public';
= 1

select lower('ABC'), 1::int4, 'public.t'::regclass, 'app.made'::regclass, 'int4'::regtype, 'public.mood'::regtype;
= abc|1|public.t|app.made|integer|public.mood

create table nowhere(a int);
! 3F000

create type nowhere as enum ('a');
! 3F000

create function nowhere() returns int language sql as 'select 1';
! 3F000

create view nowhere as select 1 as a;
! 3F000

create sequence nowhere;
! 3F000

select public.reads_t();
! 42P01

select format_type('public.mood'::regtype, -1), format_type('app.mood'::regtype, -1), format_type('int4'::regtype, -1);
= public.mood|app.mood|integer

select conname, pg_get_constraintdef(oid) from pg_constraint where conrelid = 'public.stored'::regclass order by 1;
= stored_id_check|CHECK ((public.plus_one(id) > 0))
= stored_pkey|PRIMARY KEY (id)

select pg_get_viewdef('public.only_view'::regclass);
-- differs: views are shown as they were written
=  select id, v from public.only_public;

select pg_get_functiondef('public.reads_t'::regproc);
= CREATE OR REPLACE FUNCTION public.reads_t()\n RETURNS text\n LANGUAGE plpgsql\nAS $function$ begin return (select v from t where id = 1); end $function$\n

create temp table tmp(a int);
+ CREATE TABLE

insert into tmp values (1);
+ INSERT 0 1

select * from tmp;
= 1

select * from pg_temp.tmp;
= 1

drop table tmp;
+ DROP TABLE

-- schemas that are not there, and names in quotes
set search_path = nope, "My App", app;
+ SET

select current_schema(), current_schemas(false);
= My App|{"My App",app}

create table quoted(a int);
+ CREATE TABLE

select 'quoted'::regclass, '"My App".quoted'::regclass;
= quoted|quoted

select * from quoted;

reset search_path;
+ RESET

select * from quoted;
! 42P01

select '"My App".quoted'::regclass;
= "My App".quoted

set search_path = nope;
+ SET

select current_schema(), current_schemas(false);
= ~|{}

create table quoted(a int);
! 3F000

select * from t;
! 42P01

-- only in a transaction
reset search_path;
+ RESET

begin;
+ BEGIN

set local search_path = app;
+ SET

select v from t;
= app!

commit;
+ COMMIT

select v from t;
= public

begin;
+ BEGIN

set search_path = app;
+ SET

rollback;
+ ROLLBACK

select v from t;
= public

select set_config('search_path', 'app', false);
= app

select v from t;
= app!

select set_config('search_path', 'public', false);
= public

select v from t;
= public

-- temporary tables hide the others, whatever the path says
create temp table t(id int, v text);
+ CREATE TABLE

insert into t values (9, 'temporary');
+ INSERT 0 1

select * from t;
= 9|temporary

set search_path = app;
+ SET

select * from t;
= 9|temporary

set search_path = app, pg_temp;
+ SET

select * from t;
= 1|app!

drop table pg_temp.t;
+ DROP TABLE

select * from t;
= 1|app!

reset search_path;
+ RESET

-- foreign keys and types across schemas
create table app.child(id int primary key, parent int references only_public(id), m only_mood);
+ CREATE TABLE

set search_path = app;
+ SET

insert into child values (1, 1, 'a');
+ INSERT 0 1

insert into child values (2, 7, 'a');
! 23503

select conname, pg_get_constraintdef(oid) from pg_constraint where conrelid = 'child'::regclass order by 1;
= child_parent_fkey|FOREIGN KEY (parent) REFERENCES public.only_public(id)
= child_pkey|PRIMARY KEY (id)

select column_name, data_type, udt_schema, udt_name from information_schema.columns where table_name = 'child' order by ordinal_position;
= id|integer|pg_catalog|int4
= parent|integer|pg_catalog|int4
= m|USER-DEFINED|public|only_mood

select format_type(atttypid, atttypmod) from pg_attribute where attrelid = 'child'::regclass and attnum > 0 order by attnum;
= integer
= integer
= public.only_mood

reset search_path;
+ RESET

select conname, pg_get_constraintdef(oid) from pg_constraint where conrelid = 'app.child'::regclass order by 1;
= child_parent_fkey|FOREIGN KEY (parent) REFERENCES only_public(id)
= child_pkey|PRIMARY KEY (id)

-- a schema goes with everything in it
drop schema app;
! 2BP01

drop schema app cascade;
+ DROP SCHEMA

select * from t;
= 1|public

set search_path = app;
+ SET

select * from t;
! 42P01

reset search_path;
+ RESET

drop schema "My App" cascade;
+ DROP SCHEMA

select count(*) from pg_class where relname in ('made', 'child', 'quoted');
= 0
