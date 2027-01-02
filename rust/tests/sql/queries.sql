-- Joins, subqueries, set operations, order and limits.
create table a(id int primary key, x int, t text);
+ CREATE TABLE
insert into a select g, case when g % 7 = 0 then null else g % 5 end, 'T' || (g % 4) from generate_series(1, 40) g;
+ INSERT 0 40
create table b(bid int primary key, aid int, y int);
+ CREATE TABLE
insert into b select g, case when g % 9 = 0 then null else (g * 3) % 50 end, g % 6 from generate_series(1, 60) g;
+ INSERT 0 60
create table c(k int, v text);
+ CREATE TABLE
insert into c values (1, 'one'), (2, 'two'), (2, 'zwei'), (null, 'none'), (9, 'nine');
+ INSERT 0 5
select a.id, b.bid from a join b on a.id = b.aid where a.x = 3 order by 1, 2;
= 3|1
= 3|51
= 13|21
= 18|6
= 18|56
= 23|41
= 33|11
= 38|46
select count(*), count(b.bid) from a left join b on a.id = b.aid and b.y > 2;
= 41|23
select count(*), count(a.id) from a right join b on a.id = b.aid;
= 60|44
select count(*), count(a.id), count(b.bid) from a full join b on a.id = b.aid;
= 64|48|60
select a.id, c.v from a left join c on a.x = c.k where a.id < 8 order by 1, 2;
= 1|one
= 2|two
= 2|zwei
= 3|~
= 4|~
= 5|~
= 6|one
= 7|~
select count(*) from a cross join c;
= 200
select count(*) from a, c where a.x = c.k;
= 21
select count(*) from a x join a y on x.x = y.x and x.id < y.id;
= 105
select * from c join c d using (k) order by k, 2, 3;
= 1|one|one
= 2|two|two
= 2|two|zwei
= 2|zwei|two
= 2|zwei|zwei
= 9|nine|nine
select k from c left join a on a.id = c.k where a.id is null order by k;
= ~
select a.id, q.n from a join (select aid, count(*) n from b group by aid) q on q.aid = a.id where q.n > 1 order by a.id;
= 3|2
= 6|2
= 9|2
= 15|2
= 18|2
= 21|2
= 24|2
= 30|2
select a.id, (select max(y) from b where b.aid = a.id) m from a where a.id <= 6 order by 1;
= 1|5
= 2|4
= 3|3
= 4|~
= 5|5
= 6|4
select id from a where x = (select min(x) from a) order by id limit 3;
= 5
= 10
= 15
select id from a where id = (select id from a);
! 21000
select id from a where exists (select 1 from b where b.aid = a.id and b.y = 5) order by id;
= 1
= 5
= 9
= 15
= 19
= 23
= 27
= 33
= 37
select count(*) from a where not exists (select from b where b.aid = a.id);
= 4
select count(*) from a where id in (select aid from b);
= 36
select count(*) from a where id not in (select aid from b);
= 0
select count(*) from a where id not in (select aid from b where aid is not null);
= 4
select id, x from a order by x desc, id limit 5;
= 7|~
= 14|~
= 21|~
= 28|~
= 35|~
select id, x from a order by x desc nulls last, id limit 5;
= 4|4
= 9|4
= 19|4
= 24|4
= 29|4
select id, x from a order by x nulls first, id desc limit 5 offset 2;
= 21|~
= 14|~
= 7|~
= 40|0
= 30|0
select id from a order by id offset 37;
= 38
= 39
= 40
select id from a order by id limit 0;
select id from a order by id fetch first 2 rows only;
= 1
= 2
select id from a order by id limit -1;
! 2201W
select id from a order by t desc, x, id limit 4;
= 15
= 11
= 31
= 27
select x as y, id from a order by y, 2 limit 3;
= 0|5
= 0|10
= 0|15
select id from a order by id % 3, id desc limit 4;
= 39
= 36
= 33
= 30
select distinct x from a order by x;
= 0
= 1
= 2
= 3
= 4
= ~
select distinct on (x) x, id from a order by x, id desc;
= 0|40
= 1|36
= 2|37
= 3|38
= 4|39
= ~|35
select distinct t, x from a where id < 12 order by t, x;
= T0|3
= T0|4
= T1|0
= T1|1
= T1|4
= T2|0
= T2|1
= T2|2
= T3|1
= T3|3
= T3|~
select x from a where id < 5 union select y from b where bid < 5 order by 1;
= 1
= 2
= 3
= 4
select x from a where id < 5 union all select y from b where bid < 4 order by 1 nulls first;
= 1
= 1
= 2
= 2
= 3
= 3
= 4
select x from a intersect select y from b order by 1;
= 0
= 1
= 2
= 3
= 4
select x from a except select 1 order by 1;
= 0
= 2
= 3
= 4
= ~
select 1 union select 2 intersect select 2 union select 3 order by 1;
= 1
= 2
= 3
(select id from a order by id desc limit 2) union all (select id from a order by id limit 1) order by 1;
= 1
= 39
= 40
select 1, 'a' union select 2;
! 42601
select 1 union select 'x';
! 22P02
select 1 as n union all select 2.5 order by n;
= 1
= 2.5
with q as (select id, x from a where x > 2), r as (select count(*) n from q) select r.n, max(q.id) from q, r group by r.n;
= 14|39
with q as (select 1 as v) select * from q union all select v + 1 from q order by 1;
= 1
= 2
select * from (select id, row_x from (select id, x as row_x from a) i where row_x = 1) o order by id limit 2;
= 1|1
= 6|1
select case when x is null then 'none' when x < 2 then 'low' else 'high' end as class, count(*) from a group by 1 order by 1;
= high|21
= low|14
= none|5
select case x when 1 then 'one' when null then 'never' else 'other' end from a where id in (1, 2, 7) order by id;
= one
= other
= other
select coalesce(x, -1), nullif(x, 1) from a where id in (1, 7) order by id;
= 1|~
= -1|~
select g.n, a.id from generate_series(1, 3) as g(n) left join a on a.id = g.n * 10 order by 1;
= 1|10
= 2|20
= 3|30
select a.id, l.bid from a cross join lateral (select bid from b where b.aid = a.id order by bid desc limit 1) l where a.id < 10 order by 1;
= 1|17
= 2|34
= 3|51
= 5|35
= 6|52
= 7|19
= 9|53
select a.id, l.bid from a left join lateral (select bid from b where b.aid = a.id and y = 0 limit 1) l on true where a.id < 7 order by 1;
= 1|~
= 2|~
= 3|~
= 4|~
= 5|~
= 6|~
select a.*, c.v from a join c on c.k = a.id order by a.id, v;
= 1|1|T1|one
= 2|2|T2|two
= 2|2|T2|zwei
= 9|4|T1|nine
select id from nope;
! 42P01
select nope from a;
! 42703
select a.nope from a;
! 42703
select z.id from a;
! 42P01
select id from a join a b on a.id = b.id;
! 42702
select id, count(*) from a;
! 42803
select id from a where count(*) > 1;
! 42803
select id from a group by x;
! 42803
select 1 where false;
select 1 where null;
-- reopen
select * from a where id = 5 and id = 6;
select * from a where id in (5, 5, 6, null) order by id;
= 5|0|T1
= 6|1|T2
select count(*) from a where x = 1 or x is null or t = 'T2';
= 19
select count(*) from a where not (x = 1);
= 28
select count(*) from a where x between 2 and 3 and id > 10 and t like 'T%';
= 11
select id from a where id::text like '3%' order by id;
= 3
= 30
= 31
= 32
= 33
= 34
= 35
= 36
= 37
= 38
= 39
select id, t || ':' || coalesce(x::text, '?') from a where id between 6 and 8 order by id;
= 6|T2:1
= 7|T3:?
= 8|T0:3
create index a_x on a(x); create index b_aid on b(aid); create index a_t on a(t, id);
+ CREATE INDEX
+ CREATE INDEX
+ CREATE INDEX
select a.id, b.bid from a join b on a.id = b.aid where a.x = 3 order by 1, 2;
= 3|1
= 3|51
= 13|21
= 18|6
= 18|56
= 23|41
= 33|11
= 38|46
-- reopen
select id from a where x = 2 and id > 20 order by id;
= 22
= 27
= 32
= 37
select id from a where t = 'T1' order by t, id desc limit 3;
= 37
= 33
= 29
select count(*) from a where x is null;
= 5
select max(x), min(x) from a;
= 4|0
select x, count(*) from a where x in (1, 4) group by x order by x;
= 1|7
= 4|7
select count(*) from (select id from a where x = 1 for update) q;
= 7
select id from a where id = 3 for update;
= 3
select '5' union select 5 order by 1;
= 5
select a.id from (values (1)) v(a) join a on a.id = v.a;
= 1
select x.* from a x where x.id = 1;
= 1|1|T1
select pg_typeof(x), pg_typeof(x + 1.5), pg_typeof(t), pg_typeof(id::bigint) from a where id = 1;
= integer|numeric|text|bigint
-- Subqueries that run for every row: often enough to be read at once.
create table big(id int primary key, k int, v int);
+ CREATE TABLE
insert into big select g, case when g % 50 = 0 then null else g % 700 end, g % 13 from generate_series(1, 3000) g;
+ INSERT 0 3000
create table dim(k int, name text, rank int);
+ CREATE TABLE
insert into dim select g % 600, 'd' || g, g from generate_series(1, 1000) g;
+ INSERT 0 1000
select count(n), min(n), max(n) from (select (select name from dim where dim.k = big.k order by rank desc limit 1) n from big) q;
= 2548|d401|d999
select sum(c), count(*) from (select (select count(*) from dim where dim.k = big.k) c from big) q;
= 4312|3000
select sum(c), count(c) from (select (select sum(rank) from dim where dim.k = big.k and dim.rank > 100) c from big) q;
= 2092300|2548
select count(c), max(c) from (select (select max(rank) + 1 from dim where dim.k = big.k and big.v > 5) c from big) q;
= 1376|1000
select (select name from dim where dim.k = big.k) from big;
! 21000
select count(*) from big where v = (select min(rank) % 13 from dim where dim.k = big.k);
= 588
select count(*) from big where exists (select 1 from (values (1), (5), (7)) x(a) where x.a = big.k);
= 15
select count(*) from big where exists (select 1 from (values (1, 2), (5, 3)) x(a, b) where x.a = big.k and big.v > 3 and x.b < 3);
= 4
select count(*) from big where not exists (select 1 from dim where dim.k = big.k and big.v > 3);
= 1234
select count(*) from big where v in (select rank % 13 from dim where dim.k = big.k);
= 588
update big set v = s.v from (values (1, 100), (2, 200), (2, 201), (99999, 5)) as s(id, v) where big.id = s.id and big.v < 100;
+ UPDATE 2
select id, v in (100, 200, 201) from big where id < 4 order by id;
= 1|t
= 2|t
= 3|f
update big set v = d.rank from dim d where d.k = big.k and d.rank <= 600;
+ UPDATE 2548
select count(*), sum(v) from big;
= 3000|727891
update big set v = (select o.v from big o where o.id = big.id - 1);
+ UPDATE 3000
select count(*), count(v), sum(v) from big;
= 3000|2999|727881
update big set v = o.v from (select id + 1 as next, v from big) o where o.next = big.id and big.id <= 100;
+ UPDATE 99
select id, v from big where id in (1, 2, 50, 100, 101) order by id;
= 1|~
= 2|~
= 50|48
= 100|98
= 101|9
delete from big where exists (select 1 from dim where dim.k = big.k and dim.rank % 2 = 0);
+ DELETE 1248
select count(*) from big;
= 1752
with w as (select k, max(rank) r from dim group by k) select count(*), sum(x) from (select (select r from w where w.k = big.k) x from big) q;
= 1752|910000
-- A list is calculated once, even if several parts of the statement read it.
update big set v = 7, k = s.n from (values (1, 10 + 1), (2, 20 + length('ab'))) as s(id, n) where big.id = s.id;
+ UPDATE 1
select id, v, k from big where id < 3 order by id;
= 1|7|11
select count(*) from (values (1, 'a'), (2, 'b')) x(a, b) join (values (1), (2)) y(a) on x.a = y.a;
= 2
select a.id, (select count(*) from (values (a.id), (a.id + 1)) v(n) where v.n = 2) from a where a.id < 4 order by 1;
= 1|1
= 2|1
= 3|0

-- a cast behind a test is about all of it
select 1 is null::int, 1 is not null::text, 1 in (1, 2)::int, 5 isnull::text, true is true::int, 1 is distinct from '1'::int;
= 0|true|1|false|1|f
