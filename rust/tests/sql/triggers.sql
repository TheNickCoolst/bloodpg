create table t(id serial primary key, name text, n int default 0, updated_at timestamptz, by text);
+ CREATE TABLE
create table log(id serial, op text, tab text, old_id int, new_id int, note text);
+ CREATE TABLE
create function touch() returns trigger language plpgsql as $$
begin
  new.updated_at := '2024-01-01 00:00+00';
  return new;
end $$;
+ CREATE FUNCTION
create trigger t_touch before insert or update on t for each row execute function touch();
+ CREATE TRIGGER
insert into t(name) values ('a') returning *;
= 1|a|0|2024-01-01 00:00:00+00|~
+ INSERT 0 1
update t set n = 1 where id = 1 returning n, updated_at;
= 1|2024-01-01 00:00:00+00
+ UPDATE 1
update t set updated_at = null returning updated_at;
= 2024-01-01 00:00:00+00
+ UPDATE 1
create function audit() returns trigger language plpgsql as $$
begin
  if tg_op = 'DELETE' then
    insert into log(op, tab, old_id) values (tg_op, tg_table_name, old.id);
    return old;
  elsif tg_op = 'UPDATE' then
    insert into log(op, tab, old_id, new_id, note) values (tg_op, tg_table_name, old.id, new.id, old.name || '>' || new.name);
  else
    insert into log(op, tab, new_id, note) values (tg_op, tg_table_schema, new.id, tg_name || tg_when || tg_level || tg_nargs);
  end if;
  return null;
end $$;
+ CREATE FUNCTION
create trigger t_audit after insert or update or delete on t for each row execute function audit('x', 'y');
+ CREATE TRIGGER
insert into t(name) values ('b'), ('c');
+ INSERT 0 2
update t set name = upper(name) where id > 1;
+ UPDATE 2
delete from t where id = 2;
+ DELETE 1
select op, tab, old_id, new_id, note from log order by id;
= INSERT|public|~|2|t_auditAFTERROW2
= INSERT|public|~|3|t_auditAFTERROW2
= UPDATE|t|2|2|b>B
= UPDATE|t|3|3|c>C
= DELETE|t|2|~|~
-- A trigger can keep a row from being changed, and change it.
create function guard() returns trigger language plpgsql as $$
begin
  if new.name = 'skip' then return null; end if;
  if new.name = 'bad' then raise exception 'no bad names' using errcode = 'check_violation'; end if;
  new.name := trim(new.name);
  return new;
end $$;
+ CREATE FUNCTION
create trigger a_guard before insert or update on t for each row execute function guard();
+ CREATE TRIGGER
insert into t(name) values ('skip'), ('  padded  ');
+ INSERT 0 1
insert into t(name) values ('bad');
! 23514
update t set name = 'skip' where id = 1;
+ UPDATE 0
select id, name from t order by id;
= 1|a
= 3|C
= 5|padded
create function keep() returns trigger language plpgsql as $$ begin if old.id = 1 then return null; end if; return old; end $$;
+ CREATE FUNCTION
create trigger t_keep before delete on t for each row execute function keep();
+ CREATE TRIGGER
delete from t returning id;
= 3
= 5
+ DELETE 2
select id, name from t order by id;
= 1|a
-- WHEN and UPDATE OF
truncate log restart identity;
+ TRUNCATE TABLE
create function note() returns trigger language plpgsql as $$ begin insert into log(op, note) values (tg_op, tg_argv[0]); return null; end $$;
+ CREATE FUNCTION
create trigger t_when after update on t for each row when (old.n is distinct from new.n) execute function note('n changed');
+ CREATE TRIGGER
create trigger t_of after update of name on t for each row execute function note('name set');
+ CREATE TRIGGER
create trigger t_star after update on t for each row when (old.* is distinct from new.*) execute function note('row changed');
+ CREATE TRIGGER
update t set n = 5;
+ UPDATE 1
update t set n = 5;
+ UPDATE 1
update t set name = name;
+ UPDATE 1
select op, note from log where note like '%changed' or note = 'name set' order by id;
= UPDATE|row changed
= UPDATE|n changed
= UPDATE|name set
-- For a whole statement.
truncate log restart identity;
+ TRUNCATE TABLE
create function per_statement() returns trigger language plpgsql as $$
begin
  insert into log(op, note) values (tg_op, tg_when || ' ' || tg_level || ' ' || (new is null));
  return null;
end $$;
+ CREATE FUNCTION
create trigger s_before before insert on t for each statement execute function per_statement();
+ CREATE TRIGGER
create trigger s_after after insert on t for each statement execute function per_statement();
+ CREATE TRIGGER
drop trigger t_audit on t;
+ DROP TRIGGER
insert into t(name) values ('x'), ('y');
+ INSERT 0 2
insert into t(name) select 'z' where false;
+ INSERT 0 0
select op, note from log order by id;
= INSERT|BEFORE STATEMENT true
= INSERT|AFTER STATEMENT true
= INSERT|BEFORE STATEMENT true
= INSERT|AFTER STATEMENT true
drop trigger s_before on t;
+ DROP TRIGGER
drop trigger s_after on t;
+ DROP TRIGGER
-- All changed rows as a table.
truncate log restart identity;
+ TRUNCATE TABLE
create function tables() returns trigger language plpgsql as $$
begin
  insert into log(op, note) select tg_op, 'new ' || string_agg(name, ',' order by name) || ' ' || count(*) from new_rows;
  return null;
end $$;
+ CREATE FUNCTION
create trigger t_tables after insert on t referencing new table as new_rows for each statement execute function tables();
+ CREATE TRIGGER
insert into t(name) values ('p'), ('q'), ('r');
+ INSERT 0 3
select op, note from log order by id;
= INSERT|new p,q,r 3
drop trigger t_tables on t;
+ DROP TRIGGER
create function both_rows() returns trigger language plpgsql as $$
begin
  insert into log(op, note) select tg_op, string_agg(o.n || '>' || n.n, ',' order by o.id) from olds o join news n using (id);
  return null;
end $$;
+ CREATE FUNCTION
create trigger t_both after update on t referencing old table as olds new table as news for each statement execute function both_rows();
+ CREATE TRIGGER
update t set n = n + 1 where name in ('p', 'q');
+ UPDATE 2
select op, note from log where note like '%>%' order by id;
= UPDATE|0>1,0>1
drop trigger t_both on t;
+ DROP TRIGGER
-- COPY, ON CONFLICT and foreign keys.
create table up(id int primary key, v text, c int default 0);
+ CREATE TABLE
create function count_up() returns trigger language plpgsql as $$ begin new.c := coalesce(new.c, 0) + 1; return new; end $$;
+ CREATE FUNCTION
create trigger up_count before insert or update on up for each row execute function count_up();
+ CREATE TRIGGER
insert into up(id, v) values (1, 'a') on conflict (id) do update set v = excluded.v returning *;
= 1|a|1
+ INSERT 0 1
insert into up(id, v) values (1, 'b') on conflict (id) do update set v = excluded.v, c = excluded.c returning *;
= 1|b|2
+ INSERT 0 1
insert into up(id, v) values (1, 'c') on conflict do nothing returning *;
+ INSERT 0 0
create table child(id int primary key, up_id int references up on delete cascade on update cascade);
+ CREATE TABLE
create trigger child_log after update or delete on child for each row execute function note('child');
+ CREATE TRIGGER
insert into child values (10, 1), (11, 1);
+ INSERT 0 2
truncate log restart identity;
+ TRUNCATE TABLE
update up set id = 2 where id = 1;
+ UPDATE 1
select * from child order by id;
= 10|2
= 11|2
delete from up;
+ DELETE 1
select op, note from log order by id;
= UPDATE|child
= UPDATE|child
= DELETE|child
= DELETE|child
-- Triggers that change other rows, and themselves.
create table tree(id int primary key, parent int, total int default 0);
+ CREATE TABLE
create function roll_up() returns trigger language plpgsql as $$
begin
  if new.parent is not null then update tree set total = total + 1 where id = new.parent; end if;
  return null;
end $$;
+ CREATE FUNCTION
create trigger tree_up after insert on tree for each row execute function roll_up();
+ CREATE TRIGGER
insert into tree(id, parent) values (1, null), (2, 1), (3, 1), (4, 2);
+ INSERT 0 4
select * from tree order by id;
= 1|~|2
= 2|1|1
= 3|1|0
= 4|2|0
create function cascade_up() returns trigger language plpgsql as $$
begin
  if new.parent is not null and new.total <> old.total then update tree set total = total + 1 where id = new.parent; end if;
  return null;
end $$;
+ CREATE FUNCTION
create trigger tree_cascade after update on tree for each row execute function cascade_up();
+ CREATE TRIGGER
insert into tree(id, parent) values (5, 4);
+ INSERT 0 1
select * from tree order by id;
= 1|~|3
= 2|1|2
= 3|1|0
= 4|2|1
= 5|4|0
create function endless() returns trigger language plpgsql as $$ begin if pg_trigger_depth() < 5 then insert into log(note) values ('deep'); end if; return null; end $$;
+ CREATE FUNCTION
truncate log restart identity;
+ TRUNCATE TABLE
create trigger log_deep after insert on log for each row execute function endless();
+ CREATE TRIGGER
insert into log(note) values ('first');
+ INSERT 0 1
select count(*) from log;
= 5
drop trigger log_deep on log;
+ DROP TRIGGER
-- Whole rows.
create table hist(at int, like t);
+ CREATE TABLE
create function history() returns trigger language plpgsql as $$ begin insert into hist select 7, old.*; return old; end $$;
+ CREATE FUNCTION
create trigger t_hist before delete on t for each row execute function history();
+ CREATE TRIGGER
alter table t disable trigger t_keep;
+ ALTER TABLE
delete from t where name = 'r';
+ DELETE 1
select at, name, n from hist;
= 7|r|0
create function as_json() returns trigger language plpgsql as $$ begin insert into log(op, note) values ('json', to_jsonb(new)->>'name'); insert into log(op, note) values ('row', (row_to_json(old)->>'n')); return new; end $$;
+ CREATE FUNCTION
truncate log restart identity;
+ TRUNCATE TABLE
create trigger t_json after update on t for each row execute function as_json();
+ CREATE TRIGGER
update t set name = 'js', n = 77 where name = 'q';
+ UPDATE 1
select op, note from log where op in ('json', 'row') order by id;
= json|js
= row|1
create function generic() returns trigger language plpgsql as $$
declare v text;
begin
  execute format('select ($1).%I::text', tg_argv[0]) into v using new;
  insert into log(op, note) values ('generic', v);
  return new;
end $$;
+ CREATE FUNCTION
create trigger t_generic after insert on t for each row execute function generic('name');
+ CREATE TRIGGER
insert into t(name) values ('gen');
+ INSERT 0 1
select note from log where op = 'generic';
= gen
-- Switching triggers off.
alter table t disable trigger all;
+ ALTER TABLE
truncate log restart identity;
+ TRUNCATE TABLE
insert into t(name) values ('  quiet  ') returning name, updated_at;
=   quiet  |~
+ INSERT 0 1
select count(*) from log;
= 0
alter table t enable trigger all;
+ ALTER TABLE
insert into t(name) values ('  loud  ') returning name, updated_at is null;
= loud|f
+ INSERT 0 1
-- Errors
create trigger t_touch before insert on t for each row execute function touch();
! 42710
create trigger x before insert on nosuch for each row execute function touch();
! 42P01
create trigger x before insert on t for each row execute function nosuch();
! 42883
create function no_trigger() returns int language sql as 'select 1';
+ CREATE FUNCTION
create trigger x before insert on t for each row execute function no_trigger();
! 42P17
create trigger x before update of nocol on t for each row execute function touch();
! 42703
create trigger x before insert on t for each row when (old.id > 1) execute function touch();
! 42P17
create trigger x instead of insert on t for each row execute function touch();
! 42809
select touch();
! 0A000
drop trigger nosuch on t;
! 42704
drop trigger if exists nosuch on t;
+ DROP TRIGGER
drop function touch();
! 2BP01
create function self_change() returns trigger language plpgsql as $$ begin update up set v = 'x' where id = new.id; return new; end $$;
+ CREATE FUNCTION
create table up2(id int primary key, v text);
+ CREATE TABLE
create function self2() returns trigger language plpgsql as $$ begin update up2 set v = 'other' where id = new.id; return new; end $$;
+ CREATE FUNCTION
create trigger self2 before update on up2 for each row execute function self2();
+ CREATE TRIGGER
insert into up2 values (1, 'a');
+ INSERT 0 1
-- The catalog, and after a restart.
select tgname, tgenabled, tgrelid::regclass from pg_trigger where not tgisinternal and tgrelid = 'up'::regclass order by 1;
= up_count|O|up
select trigger_name, event_manipulation, event_object_table, action_timing, action_orientation from information_schema.triggers where event_object_table = 'up' order by 1, 2;
= up_count|INSERT|up|BEFORE|ROW
= up_count|UPDATE|up|BEFORE|ROW
create or replace trigger up_count before insert on up for each row execute function count_up();
+ CREATE TRIGGER
insert into up(id, v) values (5, 'e') returning *;
= 5|e|1
+ INSERT 0 1
update up set v = 'f' returning *;
= 5|f|1
+ UPDATE 1
-- reopen
insert into up(id, v) values (6, 'g') returning *;
= 6|g|1
+ INSERT 0 1
alter trigger up_count on up rename to up_counting;
+ ALTER TRIGGER
drop table up cascade;
+ DROP TABLE
select count(*) from pg_trigger where tgname = 'up_counting';
= 0
insert into t(name) values ('skip') returning *;
+ INSERT 0 0
insert into t(name) values (' end ') returning name;
= end
+ INSERT 0 1
drop function guard() cascade;
+ DROP FUNCTION
insert into t(name) values (' end ') returning name;
=  end 
+ INSERT 0 1
