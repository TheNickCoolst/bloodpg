-- Grouping sets, set operations, LIMIT with ties, functions that return rows, and joins.
create table s(a text, b text, n int);
+ CREATE TABLE
insert into s values ('x','p',1),('x','q',2),('y','p',3),('y',null,4);
+ INSERT 0 4
select a, b, sum(n), grouping(a, b) from s group by rollup (a, b) order by grouping(a, b), a, b;
= x|p|1|0
= x|q|2|0
= y|p|3|0
= y|~|4|0
= x|~|3|1
= y|~|7|1
= ~|~|10|3
select a, b, sum(n), grouping(a), grouping(b) from s group by cube (a, b) order by 4, 5, a, b;
= x|p|1|0|0
= x|q|2|0|0
= y|p|3|0|0
= y|~|4|0|0
= x|~|3|0|1
= y|~|7|0|1
= ~|p|4|1|0
= ~|q|2|1|0
= ~|~|4|1|0
= ~|~|10|1|1
select a, b, count(*) from s group by grouping sets ((a), (b), ()) order by a nulls last, b nulls last, 3;
= x|~|2
= y|~|2
= ~|p|2
= ~|q|1
= ~|~|1
= ~|~|4
select a, sum(n) from s group by grouping sets (a, a) order by a;
= x|3
= x|3
= y|7
= y|7
select coalesce(a, 'all'), sum(n) from s group by rollup (a) having sum(n) > 3 order by 1;
= all|10
= y|7
select a, b, sum(n) from s group by a, rollup (b) order by a, b nulls last;
= x|p|1
= x|q|2
= x|~|3
= y|p|3
= y|~|4
= y|~|7
select grouping(a) from s group by a order by 1;
= 0
= 0
select grouping(n) from s group by a;
! 42803
select a, grouping(a), sum(n), rank() over (order by sum(n)) from s group by rollup (a) order by 4;
= x|0|3|1
= y|0|7|2
= ~|1|10|3
select count(*) from s group by ();
= 4
select sum(n) from s where false group by grouping sets ((), (a));
= ~
values (1), (2), (2) union select 3 order by 1;
= 1
= 2
= 3
select n from (values (1), (2), (2), (3)) v(n) intersect all select n from (values (2), (2), (4)) w(n) order by 1;
= 2
= 2
select n from (values (1), (2), (2), (3)) v(n) except all select n from (values (2), (3)) w(n) order by 1;
= 1
= 2
select n from (values (1), (2), (2), (3)) v(n) except select n from (values (2)) w(n) order by 1;
= 1
= 3
select 1 union all select 2.5 union all select null order by 1;
= 1
= 2.5
= ~
select 'a' union select 'b' intersect select 'b' order by 1;
= a
= b
(select 1 as x order by x limit 1) union all (select 2) order by x desc;
= 2
= 1
select 1 as x union select 'a';
! 22P02
select n from s order by n desc fetch first 1 row with ties;
= 4
select n / 2 as h from s order by h fetch first 2 rows with ties;
= 0
= 1
= 1
select n from s order by n offset 1 row fetch next 2 rows only;
= 2
= 3
select distinct on (a) a, n from s order by a, n desc;
= x|2
= y|4
select distinct on (a, b) a, b, n from s order by a, b nulls first, n;
= x|p|1
= x|q|2
= y|~|4
= y|p|3
select generate_series(1, 3), 'x';
= 1|x
= 2|x
= 3|x
select generate_series(1, 2), generate_series(1, 3);
= 1|1
= 2|2
= ~|3
select a, unnest(array[n, n * 10]) from s order by n, 2;
= x|1
= x|10
= x|2
= x|20
= y|3
= y|30
= y|4
= y|40
select generate_series(1, 3) * 2 as x order by x desc;
= 6
= 4
= 2
select * from generate_series(3, 1, -1) g;
= 1
= 2
= 3
select * from generate_series(1.0, 2.0, 0.5) g;
= 1.0
= 1.5
= 2.0
select * from generate_series(timestamp '2024-01-01', '2024-01-02', '12 hours') g;
= 2024-01-01 00:00:00
= 2024-01-01 12:00:00
= 2024-01-02 00:00:00
select * from generate_series(date '2024-01-30', date '2024-02-01', interval '1 day') g;
= 2024-01-30 00:00:00+00
= 2024-01-31 00:00:00+00
= 2024-02-01 00:00:00+00
select g, h from generate_series(1, 2) g, generate_series(g, 2) h order by 1, 2;
= 1|1
= 1|2
= 2|2
select count(*) from generate_series(1, 0);
= 0
select generate_series(1, 2, 0);
! 22023
select * from generate_subscripts(array['a', 'b'], 1);
= 1
= 2
select s.a, x.m from s, lateral (select max(n) as m from s t where t.a = s.a) x order by 1, 2;
= x|2
= x|2
= y|4
= y|4
select s.a, x.* from s left join lateral (select n from s t where t.a = s.a and t.n > s.n) x on true order by s.n, x.n;
= x|2
= x|~
= y|4
= y|~
select * from rows from (generate_series(1, 2), unnest(array['a', 'b', 'c'])) as t(n, v) order by v;
= 1|a
= 2|b
= ~|c
-- Joins
create table l(id int, v text);
+ CREATE TABLE
create table r(id int, w text);
+ CREATE TABLE
insert into l values (1,'a'),(2,'b'),(3,'c'),(null,'n');
+ INSERT 0 4
insert into r values (2,'B'),(3,'C'),(3,'CC'),(4,'D'),(null,'N');
+ INSERT 0 5
select * from l natural join r order by id, w;
= 2|b|B
= 3|c|C
= 3|c|CC
select * from l join r using (id) order by id, w;
= 2|b|B
= 3|c|C
= 3|c|CC
select * from l full join r using (id) order by id nulls last, v, w;
= 1|a|~
= 2|b|B
= 3|c|C
= 3|c|CC
= 4|~|D
= ~|n|~
= ~|~|N
select * from l left join r on l.id = r.id and w like '%C' order by l.id, w;
= 1|a|~|~
= 2|b|~|~
= 3|c|3|C
= 3|c|3|CC
= ~|n|~|~
select * from l right join r on l.id = r.id order by r.id, w, v;
= 2|b|2|B
= 3|c|3|C
= 3|c|3|CC
= ~|~|4|D
= ~|~|~|N
select l.id, r.id from l cross join r where l.id > r.id order by 1, 2;
= 3|2
select l.v, x.w from l left join (r join (values (3)) q(id) using (id)) x on x.id = l.id order by v, w;
= a|~
= b|~
= c|C
= c|CC
= n|~
select * from (l left join r on l.id = r.id) order by 1, 4;
= 1|a|~|~
= 2|b|2|B
= 3|c|3|C
= 3|c|3|CC
= ~|n|~|~
select id from l where id in (select id from r) order by id;
= 2
= 3
select id from l where id not in (select id from r where id is not null) order by id;
= 1
select v from l where exists (select 1 from r where r.id = l.id and w > 'B') order by v;
= c
select v, (select count(*) from r where r.id = l.id) from l order by v;
= a|0
= b|1
= c|2
= n|0
select v from l where id = (select max(id) from r where id < 4);
= c
select v from l where id > all (select id from r where id < 3);
= c
select v from l where id = any (select id from r) order by v;
= b
= c
select array(select id from r where id is not null order by id desc);
= {4,3,3,2}
select l.v from l left join r on l.id = r.id where r.id is null order by 1;
= a
= n
select a.id, b.id from l a join l b on a.id = b.id + 1 order by 1;
= 2|1
= 3|2
select count(*) from l, r;
= 20
select * from l join r on l.id = r.id where (l.v, r.w) in (('b', 'B'), ('c', 'CC')) order by 1, 4;
= 2|b|2|B
= 3|c|3|CC
select sum(x) from (select 1 as x union all select 2) t;
= 3
update l set v = r.w from r where r.id = l.id and r.w <> 'CC';
+ UPDATE 2
select * from l order by id;
= 1|a
= 2|B
= 3|C
= ~|n
delete from l using r where l.id = r.id and r.w = 'B' returning l.*;
= 2|B
+ DELETE 1
select id, v from l order by id for update;
= 1|a
= 3|C
= ~|n
select id from l where id = 1 for update skip locked;
= 1
select id, count(*) from l group by id for update;
! 0A000
-- Conditions
select n, case when n > 2 then 'big' when n = 2 then 'two' else 'small' end, case a when 'x' then 1 end from s order by n;
= 1|small|1
= 2|two|1
= 3|big|~
= 4|big|~
select n from s where b is distinct from 'p' order by n;
= 2
= 4
select n from s where (b = 'p') is not true order by n;
= 2
= 4
select n from s where n between symmetric 3 and 2 order by n;
= 2
= 3
select n from s where not (a = 'x' or n = 3);
= 4
select null = null, null is null, not null, true and null, false and null, true or null, null::bool is unknown;
= ~|t|~|~|f|t|t
select 1 where null;
