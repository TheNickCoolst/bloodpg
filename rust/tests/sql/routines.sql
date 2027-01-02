-- Functions in SQL.
create function add(a int, b int) returns int language sql as 'select a + b';
+ CREATE FUNCTION
select add(1, 2), add(b => 5, a => 3), add(1, add(2, 3));
= 3|8|6
select add(null, 1);
= ~
select add('x', 1);
! 22P02
select add(1);
! 42883
select nothing_like_this(1, 'a');
! 42883
create function twice(x numeric) returns numeric language sql immutable as $$ select $1 * 2 $$;
+ CREATE FUNCTION
select twice(1.5), twice(2), twice(null);
= 3.0|4|~
create function greet(name text, greeting text default 'Hello') returns text language sql as $$ select greeting || ', ' || name || '!' $$;
+ CREATE FUNCTION
select greet('Ann'), greet('Bob', 'Hi'), greet(greeting => 'Hey', name => 'Cy');
= Hello, Ann!|Hi, Bob!|Hey, Cy!
create table emp(id int primary key, name text, dept text, pay int);
+ CREATE TABLE
insert into emp values (1, 'ann', 'a', 100), (2, 'bob', 'a', 200), (3, 'cy', 'b', 300), (4, 'dan', 'b', null);
+ INSERT 0 4
create function pay_of(d text) returns bigint language sql stable as $$ select sum(pay) from emp where dept = d $$;
+ CREATE FUNCTION
select pay_of('a'), pay_of('b'), pay_of('c');
= 300|300|~
select distinct dept, pay_of(dept) from emp order by 1;
= a|300
= b|300
select name from emp where pay > (select pay_of('a')) / 2 order by 1;
= bob
= cy
create function emps(d text) returns setof emp language sql as $$ select * from emp where dept = d order by id $$;
+ CREATE FUNCTION
select * from emps('a');
= 1|ann|a|100
= 2|bob|a|200
select name, pay from emps('b') order by pay nulls first;
= dan|~
= cy|300
select e.name, x.id from emp e, emps(e.dept) x where x.id < e.id order by 1, 2;
= bob|1
= dan|3
create function pairs(n int) returns table(i int, sq int) language sql as $$ select g, g * g from generate_series(1, n) g $$;
+ CREATE FUNCTION
select * from pairs(3);
= 1|1
= 2|4
= 3|9
select sum(sq) from pairs(10);
= 385
select i, sq from pairs(4) where sq > 3 order by i desc;
= 4|16
= 3|9
= 2|4
create function ids() returns setof int language sql as 'select id from emp order by id';
+ CREATE FUNCTION
select * from ids();
= 1
= 2
= 3
= 4
select ids();
= 1
= 2
= 3
= 4
select ids() + 1 as x order by x;
= 2
= 3
= 4
= 5
create function bump(i int, by int) returns int language sql as $$ update emp set pay = coalesce(pay, 0) + by where id = i returning pay $$;
+ CREATE FUNCTION
select bump(4, 50), bump(4, 50);
= 50|100
select pay from emp where id = 4;
= 100
create function noop() returns void language sql as $$ insert into emp values (9, 'z', 'z', 0); delete from emp where id = 9 $$;
+ CREATE FUNCTION
select noop();
= ~
select count(*) from emp;
= 4
create function minmax(d text, out lo int, out hi int) language sql as $$ select min(pay), max(pay) from emp where dept = d $$;
+ CREATE FUNCTION
select * from minmax('a');
= 100|200
select minmax('b');
= (100,300)
select lo, hi from minmax('b');
= 100|300
select (minmax('a')).hi;
= 200
create function first_of(d text) returns emp language sql as $$ select * from emp where dept = d order by id limit 1 $$;
+ CREATE FUNCTION
select * from first_of('b');
= 3|cy|b|300
select (first_of('b')).name;
= cy
create function strict_add(a int, b int) returns int language sql strict as 'select a + coalesce(b, 7)';
+ CREATE FUNCTION
select strict_add(1, 2), strict_add(1, null);
= 3|~
-- More than one with the same name.
create function kind(x int) returns text language sql as $$ select 'int' $$;
+ CREATE FUNCTION
create function kind(x text) returns text language sql as $$ select 'text' $$;
+ CREATE FUNCTION
create function kind(x date) returns text language sql as $$ select 'date' $$;
+ CREATE FUNCTION
select kind(1), kind('a'::text), kind(date '2024-01-01');
= int|text|date
drop function kind;
! 42725
drop function kind(int);
+ DROP FUNCTION
select kind(1);
! 42883
drop function kind(text), kind(date);
+ DROP FUNCTION
drop function kind(date);
! 42883
drop function if exists kind(date);
+ DROP FUNCTION
create function add(a int, b int) returns int language sql as 'select 1';
! 42723
create or replace function add(a int, b int) returns bigint language sql as 'select 1::bigint';
! 42P13
create or replace function add(a int, b int) returns int language sql as 'select a + b + 0';
+ CREATE FUNCTION
select add(1, 2);
= 3
create function bad() returns int language sql as 'selec 1';
! 42601
create function bad() returns int language nolang as 'select 1';
! 42704
create function bad() returns int as 'select 1';
! 42P13
create function bad(a int, a int) returns int language sql as 'select 1';
! 42P13
create function bad() returns nosuchtype language sql as 'select 1';
! 42704
create function sum_all(variadic xs int[]) returns bigint language sql as $$ select sum(x) from unnest(xs) x $$;
+ CREATE FUNCTION
select sum_all(1, 2, 3), sum_all(5), sum_all(variadic array[1, 2]);
= 6|5|3
create function ret_expr(a int) returns int return a * 3;
+ CREATE FUNCTION
select ret_expr(4);
= 12
create function atomic_add(a int, b int) returns int language sql begin atomic select a + b; end;
+ CREATE FUNCTION
select atomic_add(2, 5);
= 7
-- PL/pgSQL
create function fac(n int) returns bigint language plpgsql as $$
begin
  if n < 2 then
    return 1;
  end if;
  return n * fac(n - 1);
end
$$;
+ CREATE FUNCTION
select fac(1), fac(5), fac(20);
= 1|120|2432902008176640000
create function loops(n int) returns text language plpgsql as $$
declare
  s text := '';
  i int := 0;
  r record;
begin
  for i in 1..n loop s := s || i; end loop;
  for i in reverse n..1 by 2 loop s := s || '-' || i; end loop;
  while i < 3 loop i := i + 1; s := s || 'w'; end loop;
  loop
    i := i + 1;
    continue when i = 5;
    exit when i > 7;
    s := s || 'l' || i;
  end loop;
  for r in select id, name from emp order by id loop s := s || r.name; end loop;
  <<outer>>
  for a in 1..3 loop
    for b in 1..3 loop
      exit outer when a = 2;
      continue outer when b = 2;
      s := s || a || b;
    end loop;
  end loop;
  return s;
end $$;
+ CREATE FUNCTION
select loops(4);
= 1234-4-2wwwl4l6l7annbobcydan11
create function classify(x int) returns text language plpgsql immutable as $$
begin
  case
    when x is null then return 'null';
    when x < 0 then return 'negative';
    else null;
  end case;
  case x when 0 then return 'zero'; when 1, 2, 3 then return 'small'; else return 'large'; end case;
end $$;
+ CREATE FUNCTION
select classify(null), classify(-5), classify(0), classify(2), classify(99);
= null|negative|zero|small|large
create function no_case(x int) returns text language plpgsql as $$ begin case x when 1 then return 'a'; end case; end $$;
+ CREATE FUNCTION
select no_case(2);
! 20000
create function no_return(x int) returns int language plpgsql as $$ begin if x > 0 then return x; end if; end $$;
+ CREATE FUNCTION
select no_return(1);
= 1
select no_return(0);
! 2F005
create function into_vars(i int) returns text language plpgsql as $$
declare n emp.name%type; p int; e emp%rowtype; r record;
begin
  select name, pay into n, p from emp where id = i;
  if not found then return 'none'; end if;
  select * into e from emp where id = i;
  select id, dept into r from emp where id = i;
  return n || ' ' || coalesce(p, -1) || ' ' || e.dept || ' ' || r.id || r.dept;
end $$;
+ CREATE FUNCTION
select into_vars(1), into_vars(3), into_vars(77);
= ann 100 a 1a|cy 300 b 3b|none
create function strict_into(i int) returns text language plpgsql as $$
declare n text;
begin
  select name into strict n from emp where id >= i;
  return n;
end $$;
+ CREATE FUNCTION
select strict_into(4);
= dan
select strict_into(1);
! P0003
select strict_into(100);
! P0002
create function errs(k int) returns text language plpgsql as $$
declare x int; msg text; st text; det text;
begin
  begin
    if k = 1 then x := 1 / 0;
    elsif k = 2 then insert into emp values (1, 'dup', 'a', 1);
    elsif k = 3 then raise exception 'custom %', k using errcode = 'U0001', detail = 'the detail', hint = 'the hint';
    elsif k = 4 then raise exception using message = 'only using', errcode = 'unique_violation';
    elsif k = 5 then x := 'abc';
    elsif k = 6 then perform * from no_such_table;
    elsif k = 7 then raise no_data_found;
    end if;
    return 'fine';
  exception
    when division_by_zero then return 'div ' || sqlstate || ' ' || sqlerrm;
    when unique_violation then
      get stacked diagnostics msg = message_text, st = returned_sqlstate;
      return 'unique ' || st || ' ' || msg;
    when sqlstate 'U0001' then
      get stacked diagnostics det = pg_exception_detail;
      return 'own ' || sqlerrm || ' ' || det;
    when undefined_table or no_data_found then return 'missing ' || sqlstate;
  end;
exception when others then return 'other ' || sqlstate;
end $$;
+ CREATE FUNCTION
select errs(0), errs(1), errs(2), errs(3), errs(4), errs(5), errs(6), errs(7);
= fine|div 22012 division by zero|unique 23505 duplicate key value violates unique constraint "emp_pkey"|own custom 3 the detail|unique 23505 only using|other 22P02|missing 42P01|missing P0002
select count(*) from emp;
= 4
create function undone() returns int language plpgsql as $$
begin
  insert into emp values (50, 'kept', 'k', 1);
  begin
    insert into emp values (51, 'gone', 'k', 1);
    raise exception 'no';
  exception when raise_exception then
    insert into emp values (52, 'handler', 'k', 1);
  end;
  return (select count(*) from emp where dept = 'k');
end $$;
+ CREATE FUNCTION
select undone();
= 2
select id, name from emp where dept = 'k' order by id;
= 50|kept
= 52|handler
delete from emp where dept = 'k';
+ DELETE 2
create function rethrow() returns int language plpgsql as $$
begin
  begin perform 1 / 0; exception when others then raise; end;
  return 1;
end $$;
+ CREATE FUNCTION
select rethrow();
! 22012
select errs(3) from emp where id = 1;
= own custom 3 the detail
create function raises() returns int language plpgsql as $$ begin raise exception 'boom % and %%', 42; end $$;
+ CREATE FUNCTION
select raises();
! P0001
create function gen(n int) returns setof int language plpgsql as $$
begin
  for i in 1..n loop return next i * 10; end loop;
  return query select pay from emp where pay is not null order by pay;
  return;
end $$;
+ CREATE FUNCTION
select * from gen(2);
= 10
= 100
= 100
= 20
= 200
= 300
select count(*), sum(g) from gen(3) g;
= 7|760
create function gen_rows(d text) returns table(who text, amount int) language plpgsql as $$
begin
  for who, amount in select name, pay from emp where dept = d order by id loop
    amount := coalesce(amount, 0) + 1;
    return next;
  end loop;
  return query select 'total'::text, sum(pay)::int from emp where dept = d;
end $$;
+ CREATE FUNCTION
select * from gen_rows('a');
= ann|101
= bob|201
= total|300
create function gen_emps() returns setof emp language plpgsql as $$
declare e emp;
begin
  for e in select * from emp order by id desc loop
    e.name := upper(e.name);
    return next e;
  end loop;
end $$;
+ CREATE FUNCTION
select * from gen_emps();
= 1|ANN|a|100
= 2|BOB|a|200
= 3|CY|b|300
= 4|DAN|b|100
create function dyn(tab text, i int) returns text language plpgsql as $$
declare r text; n int;
begin
  execute format('select name from %I where id = $1', tab) into r using i;
  execute 'update ' || quote_ident(tab) || ' set pay = pay + 1 where id = $1' using i;
  get diagnostics n = row_count;
  return r || n;
end $$;
+ CREATE FUNCTION
select dyn('emp', 1), dyn('emp', 2);
= ann1|bob1
select dyn('nope', 1);
! 42P01
create function arrays(a int[]) returns text language plpgsql as $$
declare x int; s int := 0; b text[] := '{}';
begin
  foreach x in array a loop s := s + x; b := b || x::text; end loop;
  b[1] := 'first';
  return s || array_to_string(b, ',') || array_length(a, 1);
end $$;
+ CREATE FUNCTION
select arrays(array[1, 2, 3]);
= 6first,2,33
create function outs(a int, out b int, inout c int, out d text) language plpgsql as $$
begin b := a + c; c := c * 2; d := 'x' || a; end $$;
+ CREATE FUNCTION
select * from outs(1, 2);
= 3|4|x1
select outs(1, 2);
= (3,4,x1)
create function curs() returns text language plpgsql as $$
declare c cursor (m int) for select name from emp where id > m order by id; n text; s text := ''; c2 refcursor;
begin
  open c(1);
  loop fetch c into n; exit when not found; s := s || n || ';'; end loop;
  close c;
  open c2 for select id from emp order by id desc;
  fetch c2 into n; s := s || n;
  move c2; fetch c2 into n; s := s || n;
  close c2;
  for r in c(2) loop s := s || '/' || r.name; end loop;
  return s;
end $$;
+ CREATE FUNCTION
select curs();
= bob;cy;dan;42/cy/dan
create function consts() returns int language plpgsql as $$ declare k constant int := 5; begin k := 6; return k; end $$;
! 22005
select consts();
! 42883
create function nn() returns int language plpgsql as $$ declare k int not null := 5; begin k := null; return k; end $$;
+ CREATE FUNCTION
select nn();
! 22004
create function unassigned() returns int language plpgsql as $$ declare r record; begin return r.x; end $$;
+ CREATE FUNCTION
select unassigned();
! 55000
create function no_dest() returns int language plpgsql as $$ begin select 1; return 1; end $$;
+ CREATE FUNCTION
select no_dest();
! 42601
create function asserts(x int) returns int language plpgsql as $$ begin assert x > 0, 'must be positive'; return x; end $$;
+ CREATE FUNCTION
select asserts(1);
= 1
select asserts(0);
! P0004
create function bad_syntax() returns int language plpgsql as $$ begin if x; end $$;
! 42601
create function types_in(a text, b numeric(5,2), c date, d timestamptz default null) returns text language plpgsql as $$ begin return a || b || c || coalesce(d::date::text, '-'); end $$;
+ CREATE FUNCTION
select types_in('x', 1.005, '2024-02-29');
= x1.0052024-02-29-
create function volatile_sees() returns int language plpgsql as $$
declare n int;
begin
  insert into emp values (60, 'v', 'v', 1);
  select count(*) into n from emp where dept = 'v';
  delete from emp where dept = 'v';
  return n;
end $$;
+ CREATE FUNCTION
select volatile_sees();
= 1
select id, fac(id) from emp order by id;
= 1|1
= 2|2
= 3|6
= 4|24
select name from emp where fac(id) > 2 order by name;
= cy
= dan
select dept, max(fac(id)) from emp group by dept order by dept;
= a|2
= b|24
select sum(add(id, 1)) from emp;
= 14
update emp set pay = fac(id) where id < 4 returning id, pay;
= 1|1
= 2|2
= 3|6
+ UPDATE 3
insert into emp select 10 + id, name, 'n', add(pay, 1) from emp where id < 3 returning *;
= 11|ann|n|2
= 12|bob|n|3
+ INSERT 0 2
create table with_default(id int, f bigint default fac(4));
+ CREATE TABLE
insert into with_default(id) values (1) returning *;
= 1|24
+ INSERT 0 1
create view v_fac as select id, fac(id) as f from emp where id < 4;
+ CREATE VIEW
select * from v_fac order by id;
= 1|1
= 2|2
= 3|6
drop function fac(int);
! 2BP01
-- DO
do $$ begin insert into emp values (70, 'do', 'do', 1); end $$;
+ DO
select name from emp where id = 70;
= do
do $$ declare r record; begin for r in select id from emp where dept = 'do' loop delete from emp where id = r.id; end loop; end $$ language plpgsql;
+ DO
select count(*) from emp where id = 70;
= 0
do $$ begin raise exception 'from do'; end $$;
! P0001
do $$ begin create type mood as enum ('a', 'b'); exception when duplicate_object then null; end $$;
+ DO
do $$ begin create type mood as enum ('a', 'b'); exception when duplicate_object then null; end $$;
+ DO
select 'a'::mood;
= a
do $$ begin if exists (select 1 from emp where id = 1) then create table made_by_do(a int); end if; end $$;
+ DO
insert into made_by_do values (1) returning a;
= 1
+ INSERT 0 1
-- Procedures
create procedure add_emp(i int, n text) language plpgsql as $$ begin insert into emp values (i, n, 'p', 0); end $$;
+ CREATE PROCEDURE
call add_emp(80, 'proc');
+ CALL
select name from emp where id = 80;
= proc
create procedure double_it(inout x int) language plpgsql as $$ begin x := x * 2; end $$;
+ CREATE PROCEDURE
call double_it(21);
= 42
+ CALL
create procedure commits() language plpgsql as $$
begin
  insert into emp values (81, 'c1', 'p', 0);
  commit;
  insert into emp values (82, 'c2', 'p', 0);
  rollback;
end $$;
+ CREATE PROCEDURE
call commits();
+ CALL
select id from emp where dept = 'p' order by id;
= 80
= 81
begin;
+ BEGIN
call commits();
! 23505
rollback;
+ ROLLBACK
select add_emp(1, 'x');
! 42809
call add(1, 2);
! 42809
call nosuch();
! 42883
create function calls() returns int language plpgsql as $$ declare y int := 4; begin call double_it(y); return y; end $$;
+ CREATE FUNCTION
select calls();
= 8
-- Names, settings and the catalog.
create schema s2;
+ CREATE SCHEMA
create function s2.hidden(a int) returns int language sql as 'select a * 100';
+ CREATE FUNCTION
select s2.hidden(2);
= 200
select hidden(2);
! 42883
set search_path = s2, public;
+ SET
select hidden(3), add(1, 1);
= 300|2
reset search_path;
+ RESET
create function zone_of() returns text language plpgsql set timezone = 'Asia/Tokyo' as $$ begin return current_setting('timezone'); end $$;
+ CREATE FUNCTION
select zone_of(), current_setting('timezone');
= Asia/Tokyo|UTC
select proname, prokind, provolatile, proisstrict, pronargs from pg_proc where pronamespace = 'public'::regnamespace and proname in ('add', 'twice', 'double_it', 'strict_add') order by proname;
= add|f|v|f|2
= double_it|p|v|f|1
= strict_add|f|v|t|2
= twice|f|i|f|1
select pg_get_functiondef('add(int,int)'::regprocedure);
= CREATE OR REPLACE FUNCTION public.add(a integer, b integer)\n RETURNS integer\n LANGUAGE sql\nAS $function$select a + b + 0$function$\n
select routine_name, routine_type, data_type from information_schema.routines where specific_schema = 'public' and routine_name in ('add', 'double_it', 'fac') order by 1;
= add|FUNCTION|integer
= double_it|PROCEDURE|~
= fac|FUNCTION|bigint
alter function add(int, int) rename to plus;
+ ALTER FUNCTION
select plus(1, 2);
= 3
select add(1, 2);
! 42883
drop function plus(int, int);
+ DROP FUNCTION
drop procedure double_it;
+ DROP PROCEDURE
-- reopen
select twice(4), greet('Zoe');
= 8|Hello, Zoe!
select * from pairs(2);
= 1|1
= 2|4

-- a function in SQL has to make sense when it is made
create function wrong_column(a int) returns int language sql as $$ select nope $$;
! 42703

create function wrong_function(a int) returns int language sql as $$ select nowhere(a) $$;
! 42883

create function wrong_table(a int) returns int language sql as $$ select x from nix $$;
! 42P01

create function wrong_number(a int) returns int language sql as $$ select $2 $$;
! 42P02

create function wrong_insert() returns void language sql as $$ insert into nix values (1) $$;
! 42P01

create function wrong_second() returns int language sql as $$ select 1; select nope $$;
! 42703

create procedure wrong_procedure() language sql as $$ delete from nix $$;
! 42P01

select count(*) from pg_proc where proname like 'wrong%';
= 0

create function gives() returns int language sql as $$ select '5' $$;
! 42P13

create function gives() returns int language sql as $$ select 5, 6 $$;
! 42P13

create function gives() returns bool language sql as $$ select 5 $$;
! 42P13

create function gives() returns int language sql as $$ select now() $$;
! 42P13

create function gives() returns int language sql as $$ create temp table zz(a int) $$;
! 42P13

create function gives(out a int, out b text) language sql as $$ select 1 $$;
! 42P13

create function gives(out a int, out b text) language sql as $$ select 1, 'a', 3 $$;
! 42P13

create function gives() returns table(a int, b text) language sql as $$ select 'x', 2 $$;
! 42P13

create function gives() returns jsonb language sql as $$ select '{}'::text $$;
! 42P13

create function gives() returns uuid language sql as $$ select 'a' $$;
! 42P13

create function gives() returns int[] language sql as $$ select '{1}' $$;
! 42P13

create function gives() returns setof int language sql as $$ select '1' $$;
! 42P13

create function gives1() returns int language sql as $$ select 5::bigint $$;
+ CREATE FUNCTION

create function gives2() returns int language sql as $$ select 5.5 $$;
+ CREATE FUNCTION

create function gives3() returns text language sql as $$ select 5 $$;
+ CREATE FUNCTION

create function gives4() returns date language sql as $$ select timestamp '2024-05-06 07:08' $$;
+ CREATE FUNCTION

create function gives5() returns void language sql as $$ select now() $$;
+ CREATE FUNCTION

create function gives6(out a int, out b text) language sql as $$ select 1, 2 $$;
+ CREATE FUNCTION

create function gives7() returns text[] language sql as $$ select array[1, 2] $$;
+ CREATE FUNCTION

create function gives8() returns int language sql as $$ values (1), (2) $$;
+ CREATE FUNCTION

create function gives9() returns varchar(3) language sql as $$ select 'abc' $$;
+ CREATE FUNCTION

create function gives10() returns record language sql as $$ select 1, 2 $$;
+ CREATE FUNCTION

create function gives11(a anyelement) returns int language sql as $$ select 1 $$;
+ CREATE FUNCTION

create function gives12(n int) returns int language sql as $$ select case when n < 2 then 1 else n * gives12(n - 1) end $$;
+ CREATE FUNCTION

select gives1(), gives2(), gives3(), gives4(), gives5(), gives6(), gives7(), gives8(), gives9(), gives12(5);
= 5|6|5|2024-05-06|~|(1,2)|{1,2}|1|abc|120

set check_function_bodies = off;
+ SET

create function later() returns int language sql as $$ select n from comes_later $$;
+ CREATE FUNCTION

set check_function_bodies = on;
+ SET

select later();
! 42P01

create table comes_later(n int);
+ CREATE TABLE

insert into comes_later values (8);
+ INSERT 0 1

select later();
= 8

create or replace function later() returns int language sql as $$ select m from comes_later $$;
! 42703

select later();
= 8
