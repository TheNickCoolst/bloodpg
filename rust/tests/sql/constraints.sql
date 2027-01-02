-- CHECK, foreign keys, identity and generated columns.
create table p(id int primary key, code text unique, a int, b int, unique (a, b));
+ CREATE TABLE
create table c(id int primary key, p int references p on delete cascade on update cascade, n int check (n > 0), constraint named check (n < 100 or p is null));
+ CREATE TABLE
insert into p values (1,'x',1,1),(2,'y',1,2),(3,'z',2,1);
+ INSERT 0 3
insert into c values (1,1,5),(2,1,6),(3,2,7),(4,null,500);
+ INSERT 0 4
insert into c values (5,9,5);
! 23503
insert into c values (5,1,0);
! 23514
insert into c values (5,1,100);
! 23514
insert into c values (5,1,null);
+ INSERT 0 1
update c set p = 7 where id = 1;
! 23503
update p set id = 10 where id = 1;
+ UPDATE 1
select * from c order by id;
= 1|10|5
= 2|10|6
= 3|2|7
= 4|~|500
= 5|10|~
delete from p where id = 10;
+ DELETE 1
select * from c order by id;
= 3|2|7
= 4|~|500
truncate p;
! 0A000
truncate p cascade;
+ TRUNCATE TABLE
select count(*) from c;
= 0
drop table p;
! 2BP01
create table q(id int primary key, a int, b int, foreign key (a, b) references p(a, b) on delete set null);
+ CREATE TABLE
insert into p values (1,'x',1,1),(2,'y',1,2);
+ INSERT 0 2
insert into q values (1,1,1),(2,1,null),(3,null,null);
+ INSERT 0 3
insert into q values (4,1,9);
! 23503
delete from p where id = 1;
+ DELETE 1
select * from q order by id;
= 1|~|~
= 2|1|~
= 3|~|~
create table full1(a int, b int, foreign key (a, b) references p(a, b) match full);
+ CREATE TABLE
insert into full1 values (1, null);
! 23503
insert into full1 values (null, null);
+ INSERT 0 1
create table r(id int primary key, p int default 2 references p on delete set default);
+ CREATE TABLE
insert into p values (5,'five',5,5);
+ INSERT 0 1
insert into r values (1,5);
+ INSERT 0 1
delete from p where id = 5;
+ DELETE 1
select * from r;
= 1|2
delete from p where id = 2;
! 23503
create table nope(x int references missing);
! 42P01
create table nope(x int references p(a));
! 42830
create table nope(x text references p(id));
! 42804
create table nope(x int references p(zz));
! 42703
-- reopen
insert into c values (7, 77, 1);
! 23503
insert into c values (7, 2, 0);
! 23514
select * from r;
= 1|2
-- Keys that are checked at the end.
create table n1(id int primary key, next int);
+ CREATE TABLE
create table n2(id int primary key, other int constraint late references n1 deferrable initially deferred);
+ CREATE TABLE
begin;
+ BEGIN
insert into n2 values (1, 1);
+ INSERT 0 1
insert into n1 values (1, 1);
+ INSERT 0 1
commit;
+ COMMIT
begin;
+ BEGIN
insert into n2 values (2, 2);
+ INSERT 0 1
commit;
! 23503
select * from n2;
= 1|1
begin;
+ BEGIN
insert into n2 values (3, 3);
+ INSERT 0 1
set constraints all immediate;
! 23503
rollback;
+ ROLLBACK
begin;
+ BEGIN
set constraints late immediate;
+ SET CONSTRAINTS
insert into n2 values (3, 3);
! 23503
rollback;
+ ROLLBACK
begin;
+ BEGIN
delete from n1 where id = 1;
+ DELETE 1
insert into n1 values (1, 5);
+ INSERT 0 1
commit;
+ COMMIT
select * from n1;
= 1|5
alter table n1 add constraint self foreign key (next) references n1(id);
! 23503
update n1 set next = 1;
+ UPDATE 1
alter table n1 add constraint self foreign key (next) references n1(id);
+ ALTER TABLE
insert into n1 values (2, 3), (3, 2);
+ INSERT 0 2
delete from n1 where id = 2;
! 23503
delete from n1 where id in (2, 3);
+ DELETE 2
insert into n1 values (4, 4);
+ INSERT 0 1
delete from n1 where id = 4;
+ DELETE 1
-- Later additions.
create table later(id int, v int);
+ CREATE TABLE
insert into later values (1, 1), (2, -2);
+ INSERT 0 2
alter table later add check (v > 0);
! 23514
alter table later add constraint pos check (v > 0) not valid;
+ ALTER TABLE
insert into later values (3, -3);
! 23514
update later set v = v where id = 2;
! 23514
alter table later validate constraint pos;
! 23514
update later set v = 2 where id = 2;
+ UPDATE 1
alter table later validate constraint pos;
+ ALTER TABLE
alter table later add primary key (id);
+ ALTER TABLE
alter table later add constraint ref foreign key (id) references n1;
! 23503
alter table later drop constraint pos;
+ ALTER TABLE
insert into later values (3, -3);
+ INSERT 0 1
alter table later drop constraint pos;
! 42704
alter table later drop constraint if exists pos;
+ ALTER TABLE
alter table later rename constraint later_pkey to other;
+ ALTER TABLE
alter table later drop constraint other;
+ ALTER TABLE
-- Identity and generated columns.
create table i(id int generated always as identity, v text, len int generated always as (length(v)) stored, up text generated always as (upper(v)) stored);
+ CREATE TABLE
insert into i(v) values ('a'), ('bcd') returning *;
= 1|a|1|A
= 2|bcd|3|BCD
+ INSERT 0 2
insert into i(id, v) values (10, 'x');
! 428C9
insert into i(id, v) overriding system value values (10, 'x') returning *;
= 10|x|1|X
+ INSERT 0 1
insert into i(v, len) values ('x', 1);
! 428C9
-- differs: numbers that were given by hand are left out later
insert into i(v, len) values ('xy', default) returning *;
= 11|xy|2|XY
+ INSERT 0 1
update i set v = 'longer' where id = 1 returning *;
= 1|longer|6|LONGER
+ UPDATE 1
update i set len = 3;
! 428C9
update i set id = 5 where id = 1;
! 428C9
-- differs: numbers that were given by hand are left out later
update i set id = default where id = 1 returning id;
= 12
+ UPDATE 1
create table bd(id int generated by default as identity (start with 100 increment by 10), v int);
+ CREATE TABLE
insert into bd(v) values (1), (2) returning *;
= 100|1
= 110|2
+ INSERT 0 2
insert into bd(id, v) values (7, 3) returning *;
= 7|3
+ INSERT 0 1
insert into bd(v) values (4) returning *;
= 120|4
+ INSERT 0 1
alter table bd alter id restart with 500;
+ ALTER TABLE
insert into bd(v) values (5) returning *;
= 500|5
+ INSERT 0 1
alter table bd alter id drop identity;
+ ALTER TABLE
insert into bd(v) values (6) returning *;
! 23502
create table g(a int, b int generated always as (a * 2) stored check (b < 50));
+ CREATE TABLE
insert into g values (30);
! 23514
insert into g values (3), (null);
+ INSERT 0 2
select * from g order by a;
= 3|6
= ~|~
alter table g add c int generated always as (a + 1) stored;
+ ALTER TABLE
select * from g order by a;
= 3|6|4
= ~|~|~
alter table g drop column a;
! 2BP01
alter table g alter b drop expression;
+ ALTER TABLE
update g set b = 9 where b = 6 returning *;
= 3|9|4
+ UPDATE 1
create table bad(a int generated always as (b) stored, b int generated always as (a) stored);
! 42P17
create table bad(a int default 1 generated always as (2) stored);
! 42601
create table bad(a int check (nope > 0));
! 42703
create table bad(a int check (a > (select 1)));
! 0A000
-- reopen
-- differs: numbers that were given by hand are left out later
insert into i(v) values ('after') returning *;
= 13|after|5|AFTER
+ INSERT 0 1
insert into bd(id, v) values (1, 1) returning *;
= 1|1
+ INSERT 0 1
insert into g(b) values (60);
! 23514
insert into n2 values (9, 9);
! 23503
select conname, contype, condeferrable, condeferred, convalidated, confdeltype, confupdtype, confmatchtype from pg_constraint where contype in ('f', 'c') and connamespace = 'public'::regnamespace order by conname;
= c_n_check|c|f|f|t| | | 
= c_p_fkey|f|f|f|t|c|c|s
= full1_a_b_fkey|f|f|f|t|a|a|f
= g_b_check|c|f|f|t| | | 
= late|f|t|t|t|a|a|s
= named|c|f|f|t| | | 
= q_a_b_fkey|f|f|f|t|n|a|s
= r_p_fkey|f|f|f|t|d|a|s
= self|f|f|f|t|a|a|s
select pg_get_constraintdef(oid) from pg_constraint where contype = 'f' order by conname;
= FOREIGN KEY (p) REFERENCES p(id) ON UPDATE CASCADE ON DELETE CASCADE
= FOREIGN KEY (a, b) REFERENCES p(a, b) MATCH FULL
= FOREIGN KEY (other) REFERENCES n1(id) DEFERRABLE INITIALLY DEFERRED
= FOREIGN KEY (a, b) REFERENCES p(a, b) ON DELETE SET NULL
= FOREIGN KEY (p) REFERENCES p(id) ON DELETE SET DEFAULT
= FOREIGN KEY (next) REFERENCES n1(id)
select table_name, constraint_name, constraint_type from information_schema.table_constraints where table_schema = 'public' and constraint_name not like '%not_null' order by 1, 2;
= c|c_n_check|CHECK
= c|c_p_fkey|FOREIGN KEY
= c|c_pkey|PRIMARY KEY
= c|named|CHECK
= full1|full1_a_b_fkey|FOREIGN KEY
= g|g_b_check|CHECK
= n1|n1_pkey|PRIMARY KEY
= n1|self|FOREIGN KEY
= n2|late|FOREIGN KEY
= n2|n2_pkey|PRIMARY KEY
= p|p_a_b_key|UNIQUE
= p|p_code_key|UNIQUE
= p|p_pkey|PRIMARY KEY
= q|q_a_b_fkey|FOREIGN KEY
= q|q_pkey|PRIMARY KEY
= r|r_p_fkey|FOREIGN KEY
= r|r_pkey|PRIMARY KEY
select column_name, is_identity, identity_generation, is_generated, column_default from information_schema.columns where table_name in ('i', 'bd', 'g') order by table_name, ordinal_position;
= id|NO|~|NEVER|~
= v|NO|~|NEVER|~
= a|NO|~|NEVER|~
= b|NO|~|NEVER|~
= c|NO|~|ALWAYS|~
= id|YES|ALWAYS|NEVER|~
= v|NO|~|NEVER|~
= len|NO|~|ALWAYS|~
= up|NO|~|ALWAYS|~
insert into c values (20, 2, 1), (21, 2, 1) on conflict (id) do nothing;
+ INSERT 0 2
insert into c values (20, 2, 1) on conflict (id) do update set n = -1;
! 23514
insert into c values (20, 2, 1) on conflict (id) do update set p = 999;
! 23503
alter table c drop constraint named, add constraint named2 check (n <> 13), alter n set default 3;
+ ALTER TABLE
insert into c(id) values (30) returning *;
= 30|~|3
+ INSERT 0 1
insert into c values (31, null, 13);
! 23514
