-- WITH: several queries, recursion, and changes.
create table t(id int primary key, parent int, name text);
+ CREATE TABLE
insert into t values (1,null,'root'),(2,1,'a'),(3,1,'b'),(4,2,'aa'),(5,4,'aaa'),(6,3,'ba');
+ INSERT 0 6
with x as (select 1 as a), y as (select a + 1 as b from x) select * from x, y;
= 1|2
with x(p, q) as (values (1, 'a'), (2, 'b')) select q, p from x order by p;
= a|1
= b|2
with t as (select id from t where id < 3) select count(*) from t;
= 2
with recursive r(n) as (select 1 union all select n + 1 from r where n < 5) select * from r order by n;
= 1
= 2
= 3
= 4
= 5
with recursive r as (select id, parent, name, 1 as depth, name as path from t where parent is null union all select t.id, t.parent, t.name, depth + 1, path || '/' || t.name from t join r on t.parent = r.id) select id, depth, path from r order by path;
= 1|1|root
= 2|2|root/a
= 4|3|root/a/aa
= 5|4|root/a/aa/aaa
= 3|2|root/b
= 6|3|root/b/ba
with recursive r(n) as (select 1 union select (n + 1) % 4 from r) select * from r order by n;
= 0
= 1
= 2
= 3
with recursive r(a, b) as (select 0, 1 union all select b, a + b from r where b < 50) select a from r order by a;
= 0
= 1
= 1
= 2
= 3
= 5
= 8
= 13
= 21
= 34
with recursive r(n) as (select 1 union all select n + 1 from r) select n from r limit 4;
= 1
= 2
= 3
= 4
with recursive r(n) as (select 1 union all select n + 1 from r) select n from r offset 2 limit 2;
= 3
= 4
with recursive up as (select * from t where id = 5 union all select t.* from t, up where t.id = up.parent) select id from up order by id;
= 1
= 2
= 4
= 5
with recursive r(n) as (select 1 union all select n + 1 from r where n < 3), s as (select n * 10 as m from r) select sum(m) from s;
= 60
with recursive r(n, s) as (select 1, 'x'::text union all select n + 1, s || 'x' from r where length(s) < 3) select * from r order by n;
= 1|x
= 2|xx
= 3|xxx
with recursive r(n) as (select n + 1 from r union all select 1) select * from r;
! 42P19
with recursive r(n) as (select 1 except select n from r) select * from r;
! 42P19
with recursive a as (select 1 as x) select * from a;
= 1
with a as (select 1), a as (select 2) select * from a;
! 42712
with a(x, y) as (select 1) select * from a;
! 42P10
select * from (with q as (select 7 as v) select v from q) z;
= 7
select (with q as (select max(id) as m from t) select m from q);
= 6
with a as (select id from t where id > 4 union all select 100) select * from a order by 1;
= 5
= 6
= 100
with moved as (delete from t where id = 6 returning *) select id, name from moved;
= 6|ba
select count(*) from t;
= 5
with new as (insert into t values (7, 1, 'c') returning id) select id, (select count(*) from t) as before from new;
= 7|5
select count(*) from t;
= 6
with u as (update t set name = upper(name) where id < 3 returning id, name), d as (delete from t where id = 7 returning id) select u.name, d.id from u, d order by 1;
= A|7
= ROOT|7
select id, name from t order by id;
= 1|ROOT
= 2|A
= 3|b
= 4|aa
= 5|aaa
create table log(what text, n int);
+ CREATE TABLE
with d as (delete from t where id = 5 returning id, name) insert into log select name, id from d returning *;
= aaa|5
+ INSERT 0 1
with x as (select 2 as id) update t set name = 'two' from x where t.id = x.id returning t.id, t.name;
= 2|two
+ UPDATE 1
with x as (select 4 as id) delete from t where id in (select id from x);
+ DELETE 1
select id, name from t order by id;
= 1|ROOT
= 2|two
= 3|b
with ins as (insert into t values (1, null, 'again') on conflict (id) do nothing returning id) select id from ins union all select id from t where id = 1;
= 1
with ins as (insert into t values (9, null, 'new') on conflict (id) do nothing returning id) select id, 'i' from ins union all select id, 's' from t where id = 9;
= 9|i
begin;
+ BEGIN
with a as (insert into t values (10, 1, 'x') returning id) insert into log select 'x', id from a;
+ INSERT 0 1
rollback;
+ ROLLBACK
select count(*) from t where id = 10;
= 0
with a as (insert into t values (1, 1, 'dup')) select 1;
! 23505
with a as (select 1 as x) insert into log(n) select x from a;
+ INSERT 0 1
select * from log order by n;
= ~|1
= aaa|5
with a as materialized (select 1 as x), b as not materialized (select 2 as y) select * from a, b;
= 1|2
with recursive g(n) as (select 1 union all select n + 1 from g where n < 1000) select count(*), sum(n) from g;
= 1000|500500
with a as (select 1 as x), b as (with a as (select 2 as x) select x from a) select a.x, b.x from a, b;
= 1|2
