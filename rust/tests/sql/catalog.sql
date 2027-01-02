-- What clients ask about the database and the session.
create table t(id serial primary key, name varchar(20) not null, n numeric(8, 2) default 0, at timestamptz default now(), unique (name));
+ CREATE TABLE
create index t_n on t(n, at);
+ CREATE INDEX
select table_name, table_type from information_schema.tables where table_schema = 'public' order by 1;
= t|BASE TABLE
select column_name, is_nullable, data_type, character_maximum_length, numeric_precision, numeric_scale from information_schema.columns where table_name = 't' order by ordinal_position;
= id|NO|integer|~|32|0
= name|NO|character varying|20|~|~
= n|YES|numeric|~|8|2
= at|YES|timestamp with time zone|~|~|~
select tablename from pg_tables where schemaname = 'public' order by 1;
= t
select indexname, indexdef from pg_indexes where tablename = 't' order by 1;
= t_n|CREATE INDEX t_n ON public.t USING btree (n, at)
= t_name_key|CREATE UNIQUE INDEX t_name_key ON public.t USING btree (name)
= t_pkey|CREATE UNIQUE INDEX t_pkey ON public.t USING btree (id)
select constraint_name, constraint_type from information_schema.table_constraints where table_name = 't' and constraint_type <> 'CHECK' order by 1;
= t_name_key|UNIQUE
= t_pkey|PRIMARY KEY
select a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull from pg_attribute a join pg_class c on c.oid = a.attrelid where c.relname = 't' and a.attnum > 0 and not a.attisdropped order by a.attnum;
= id|integer|t
= name|character varying(20)|t
= n|numeric(8,2)|f
= at|timestamp with time zone|f
select relname, relkind from pg_class where relname in ('t', 't_n', 't_pkey') order by 1;
= t|r
= t_n|i
= t_pkey|i
select n.nspname, c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relname = 't';
= public|t
select typname, typlen from pg_type where typname in ('int4', 'text', 'bool', 'numeric') order by 1;
= bool|1
= int4|4
= numeric|-1
= text|-1
select current_schema(), current_user, current_database() is not null, version() like 'PostgreSQL 17%';
= public|postgres|t|t
show server_version_num;
= 170002
+ SHOW
show client_encoding;
= UTF8
+ SHOW
show standard_conforming_strings;
= on
+ SHOW
set search_path to public;
+ SET
show search_path;
= public
+ SHOW
set application_name = 'golden';
+ SET
show application_name;
= golden
+ SHOW
select current_setting('application_name'), set_config('application_name', 'other', false), current_setting('application_name');
= golden|other|other
select current_setting('nope.nope', true) is null;
= t
select current_setting('nope_nope');
! 42704
set nope_nope = 1;
! 42704
set my.own = 'value';
+ SET
show my.own;
= value
+ SHOW
reset my.own;
+ RESET
set statement_timeout = 250;
+ SET
show statement_timeout;
= 250ms
+ SHOW
set statement_timeout = '3s';
+ SET
show statement_timeout;
= 3s
+ SHOW
set statement_timeout = 'soon';
! 22023
reset statement_timeout;
+ RESET
select pg_typeof(1), pg_typeof('a'::text), pg_typeof(1.5), pg_typeof(now()), pg_typeof(null::date);
= integer|text|numeric|timestamp with time zone|date
select has_table_privilege('t', 'select');
= t
select pg_table_size('t') >= 0, pg_backend_pid() > 0;
= t|t
select oid > 0 from pg_database where datname = current_database();
= t
select count(*) > 10 from pg_settings;
= t
select obj_description('t'::regclass) is null, col_description('t'::regclass, 1) is null;
= t|t
select attname from pg_attribute where attrelid = 't'::regclass and attnum > 0 order by attnum;
= id
= name
= n
= at
select attname from pg_attribute where attrelid = '"t"'::regclass and attnum = 1;
= id
select count(*) from pg_index where indrelid = 't'::regclass;
= 3
