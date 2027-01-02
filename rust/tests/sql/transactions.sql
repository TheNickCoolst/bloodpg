-- Blocks, savepoints, and what several sessions see of each other.
create table t(id int primary key, v int);
+ CREATE TABLE
insert into t values (1, 10), (2, 20);
+ INSERT 0 2
begin;
+ BEGIN
update t set v = 11 where id = 1;
+ UPDATE 1
insert into t values (3, 30);
+ INSERT 0 1
select * from t order by id;
= 1|11
= 2|20
= 3|30
2: select * from t order by id;
= 1|10
= 2|20
rollback;
+ ROLLBACK
select * from t order by id;
= 1|10
= 2|20
begin;
+ BEGIN
insert into t values (3, 30);
+ INSERT 0 1
savepoint a;
+ SAVEPOINT
insert into t values (4, 40);
+ INSERT 0 1
savepoint b;
+ SAVEPOINT
delete from t where id = 1;
+ DELETE 1
rollback to b;
+ ROLLBACK
select id from t order by id;
= 1
= 2
= 3
= 4
rollback to savepoint a;
+ ROLLBACK
select id from t order by id;
= 1
= 2
= 3
release a;
+ RELEASE
release a;
! 3B001
select id from t order by id;
! 25P02
commit;
+ ROLLBACK
select id from t order by id;
= 1
= 2
begin;
+ BEGIN
insert into t values (5, 50);
+ INSERT 0 1
insert into t values (5, 51);
! 23505
select 1;
! 25P02
savepoint c;
! 25P02
commit;
+ ROLLBACK
select count(*) from t where id = 5;
= 0
begin;
+ BEGIN
insert into t values (5, 50);
+ INSERT 0 1
savepoint s;
+ SAVEPOINT
insert into t values (5, 51);
! 23505
rollback to s;
+ ROLLBACK
insert into t values (6, 60);
+ INSERT 0 1
commit;
+ COMMIT
select * from t order by id;
= 1|10
= 2|20
= 5|50
= 6|60
-- reopen
begin isolation level repeatable read;
+ BEGIN
select count(*) from t;
= 4
2: insert into t values (7, 70);
+ INSERT 0 1
2: update t set v = v + 1 where id = 1;
+ UPDATE 1
select count(*) from t;
= 4
select v from t where id = 1;
= 10
update t set v = 0 where id = 1;
! 40001
rollback;
+ ROLLBACK
select count(*) from t;
= 5
select v from t where id = 1;
= 11
begin;
+ BEGIN
select count(*) from t;
= 5
2: insert into t values (8, 80);
+ INSERT 0 1
select count(*) from t;
= 6
commit;
+ COMMIT
begin read only;
+ BEGIN
select count(*) from t;
= 6
insert into t values (9, 90);
! 25006
rollback;
+ ROLLBACK
begin;
+ BEGIN
2: begin;
+ BEGIN
2: delete from t where id = 8;
+ DELETE 1
select count(*) from t;
= 6
2: rollback;
+ ROLLBACK
select count(*) from t;
= 6
update t set v = 88 where id = 8;
+ UPDATE 1
commit;
+ COMMIT
2: select v from t where id = 8;
= 88
commit;
+ COMMIT
rollback;
+ ROLLBACK
insert into t values (100, 1); insert into t values (100, 2);
+ INSERT 0 1
! 23505
select count(*) from t where id = 100;
= 0
insert into t values (100, 1); select count(*) from t where id = 100; delete from t where id = 100;
+ INSERT 0 1
= 1
+ DELETE 1
show transaction_isolation;
= read committed
+ SHOW
begin isolation level serializable;
+ BEGIN
show transaction_isolation;
= serializable
+ SHOW
commit;
+ COMMIT
set default_transaction_isolation = 'repeatable read';
+ SET
show transaction_isolation;
= repeatable read
+ SHOW
reset default_transaction_isolation;
+ RESET
begin;
+ BEGIN
set local statement_timeout = '5s';
+ SET
show statement_timeout;
= 5s
+ SHOW
commit;
+ COMMIT
show statement_timeout;
= 0
+ SHOW
begin; insert into t values (200, 1); commit; select count(*) from t where id = 200;
+ BEGIN
+ INSERT 0 1
+ COMMIT
= 1
begin; insert into t values (201, 1); rollback; select count(*) from t where id = 201;
+ BEGIN
+ INSERT 0 1
+ ROLLBACK
= 0
create table h(id int primary key, v text);
+ CREATE TABLE
insert into h values (1, 'a');
+ INSERT 0 1
2: begin isolation level repeatable read;
+ BEGIN
2: select * from h order by id;
= 1|a
delete from h where id = 1;
+ DELETE 1
insert into h values (1, 'again');
+ INSERT 0 1
2: select * from h order by id;
= 1|a
2: select * from h where id = 1;
= 1|a
2: commit;
+ COMMIT
2: select * from h order by id;
= 1|again
begin;
+ BEGIN
update h set v = 'b' where id = 1;
+ UPDATE 1
update h set v = v || 'c' where id = 1;
+ UPDATE 1
select * from h;
= 1|bc
2: select * from h;
= 1|again
commit;
+ COMMIT
2: select * from h;
= 1|bc
begin;
+ BEGIN
update t set v = -1;
+ UPDATE 7
delete from t;
+ DELETE 7
insert into t values (1, 1);
+ INSERT 0 1
rollback;
+ ROLLBACK
select count(*), sum(v) from t;
= 7|300
