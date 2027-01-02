-- GROUP BY, HAVING and aggregate functions.
create table s(id int primary key, r text, q int, big bigint, n numeric(10, 2), f float8, d date, ok bool);
+ CREATE TABLE
insert into s select g, (array['n', 's', 'e', null])[g % 4 + 1], case when g % 6 = 0 then null else g % 10 end, g * 1000000000000, g * 1.37, g / 4.0, date '2024-01-01' + g % 20, g % 3 = 0 from generate_series(1, 60) g;
+ INSERT 0 60
select count(*), count(q), count(r), count(distinct q), count(distinct r) from s;
= 60|50|45|10|3
select sum(q), avg(q), min(q), max(q) from s;
= 230|4.6000000000000000|0|9
select sum(big), avg(big), min(big), max(big) from s;
= 1830000000000000|30500000000000.0000|1000000000000|60000000000000
select sum(n), avg(n), min(n), max(n) from s;
= 2507.10|41.7850000000000000|1.37|82.20
select sum(f), avg(f), min(f), max(f) from s;
= 457.5|7.625|0.25|15
select min(d), max(d), min(r), max(r) from s;
= 2024-01-01|2024-01-20|e|s
select bool_and(ok), bool_or(ok), bool_and(id > 0) from s;
= f|t|t
select r, count(*), sum(q), avg(n), min(d), max(f) from s group by r order by r;
= e|15|40|41.1000000000000000|2024-01-03|14.5
= n|15|40|43.8400000000000000|2024-01-01|15
= s|15|75|39.7300000000000000|2024-01-02|14.25
= ~|15|75|42.4700000000000000|2024-01-04|14.75
select r, count(*), sum(q), avg(n), min(d), max(f) from s group by r order by r desc;
= ~|15|75|42.4700000000000000|2024-01-04|14.75
= s|15|75|39.7300000000000000|2024-01-02|14.25
= n|15|40|43.8400000000000000|2024-01-01|15
= e|15|40|41.1000000000000000|2024-01-03|14.5
select q, count(*), sum(n), max(r) from s group by q order by q;
= 0|4|164.40|n
= 1|6|213.72|s
= 2|4|147.96|n
= 3|6|230.16|s
= 4|4|131.52|n
= 5|6|246.60|s
= 6|4|197.28|n
= 7|6|263.04|s
= 8|4|180.84|n
= 9|6|279.48|s
= ~|10|452.10|n
select r, q, count(*) from s where id <= 20 group by r, q order by r, q;
= e|0|1
= e|2|1
= e|4|1
= e|~|2
= n|0|1
= n|4|1
= n|6|1
= n|8|1
= n|~|1
= s|1|1
= s|3|1
= s|5|1
= s|7|1
= s|9|1
= ~|1|1
= ~|3|1
= ~|5|1
= ~|7|1
= ~|9|1
select d, sum(big) from s group by d order by d limit 4;
= 2024-01-01|120000000000000
= 2024-01-02|63000000000000
= 2024-01-03|66000000000000
= 2024-01-04|69000000000000
select n, count(*) from s group by n order by n desc limit 2;
= 82.20|1
= 80.83|1
select ok, sum(q) filter_sum from s group by ok order by ok;
= f|180
= t|50
select r from s group by r order by r;
= e
= n
= s
= ~
select r, sum(q) from s group by r having sum(q) > 50 order by 2, 1;
= s|75
= ~|75
select r, count(*) from s where false group by r;
select count(*), sum(q), max(q), bool_or(ok) from s where false;
= 0|~|~|~
select count(*) from s having count(*) > 100;
select count(*) from s having count(*) > 10;
= 60
select r, count(*) as c from s group by r order by c desc, r limit 2;
= e|15
= n|15
select r, sum(q) + 1, sum(q + 1), sum(q) / count(q) from s group by r order by r;
= e|41|50|4
= n|41|50|4
= s|76|90|5
= ~|76|90|5
select upper(r), count(*) from s group by upper(r) order by 1;
= E|15
= N|15
= S|15
= ~|15
select q % 3 m, sum(id) from s group by m order by m;
= 0|636
= 1|444
= 2|420
= ~|330
select q % 3, sum(id) from s group by q % 3 order by 1;
= 0|636
= 1|444
= 2|420
= ~|330
select id / 10 as decade, count(*), sum(case when ok then 1 else 0 end) from s group by 1 order by 1;
= 0|9|3
= 1|10|3
= 2|10|3
= 3|10|4
= 4|10|3
= 5|10|3
= 6|1|1
select s.id, s.r from s group by s.id order by s.id limit 2;
= 1|s
= 2|e
select r, q from s group by r;
! 42803
select sum(r) from s;
! 42883
select avg(d) from s;
! 42883
select count(nope) from s;
! 42703
select sum(count(*)) from s;
! 42803
select sum(distinct q), avg(distinct q), count(distinct r || q) from s;
= 45|4.5000000000000000|15
select string_agg(r, '') from (select distinct r from s where r is not null order by r) x;
= ens
select array_agg(q) from (select q from s where id < 8 order by id) x;
= {1,2,3,4,5,NULL,7}
select (select count(*) from s where q = x.q) from (select distinct q from s where q < 4) x order by 1;
= 4
= 4
= 6
= 6
select r, c from (select r, count(*) c from s group by r) x where c > 14 order by r;
= e|15
= n|15
= s|15
= ~|15
select max(c) from (select count(*) c from s group by q) x;
= 10
select count(*) from (select distinct r, ok from s) x;
= 8
select r, count(*) from s group by r union all select 'all', count(*) from s order by 2, 1;
= e|15
= n|15
= s|15
= ~|15
= all|60
select coalesce(r, '-') r2, sum(n) from s group by coalesce(r, '-') order by sum(n) desc limit 2;
= n|657.60
= -|637.05
create table m(id int primary key, k int, v int);
+ CREATE TABLE
insert into m select g, g % 1000, g % 7 from generate_series(1, 30000) g;
+ INSERT 0 30000
select count(*), sum(v), min(k), max(k) from m;
= 30000|90000|0|999
select k, count(*), sum(v) from m group by k order by 3 desc, 1 limit 3;
= 0|30|95
= 6|30|95
= 13|30|95
select count(*), sum(c) from (select k, count(*) c from m group by k) x;
= 1000|30000
select v, count(*), sum(k), min(id), max(id) from m where k between 10 and 500 group by v order by v;
= 0|2104|536660|14|29498
= 1|2104|536800|15|29499
= 2|2105|536950|16|29500
= 3|2105|536600|10|29494
= 4|2104|536240|11|29495
= 5|2104|536380|12|29496
= 6|2104|536520|13|29497
select count(*) from m where v <> 3;
= 25714
select count(*) from m join s on s.id = m.k;
= 1800
select s.r, count(*), sum(m.v) from m join s on s.id = m.k group by s.r order by s.r;
= e|450|1347
= n|450|1351
= s|450|1345
= ~|450|1349
select m.v, count(*) from m join s on s.id = m.v and s.ok group by m.v order by 1;
= 3|4286
= 6|4285
select count(*) from m x join m y on x.k = y.k where x.id <= 2000;
= 60000
update m set v = null where id % 10 = 0;
+ UPDATE 3000
delete from m where id % 11 = 0;
+ DELETE 2727
-- reopen
select count(*), count(v), sum(v), avg(v) from m;
= 27273|24545|73634|2.9999592585047871
select v, count(*) from m group by v order by v nulls first;
= ~|2728
= 0|3506
= 1|3507
= 2|3506
= 3|3507
= 4|3507
= 5|3506
= 6|3506
select count(*) from m where v is null;
= 2728
select count(*) from m where v is not null and k < 100;
= 2454
begin;
+ BEGIN
update m set v = 100 where id < 50;
+ UPDATE 45
delete from m where id > 29000;
+ DELETE 909
select count(*), sum(v), max(v) from m;
= 26364|75565|100
2: select count(*), sum(v), max(v) from m;
= 27273|73634|6
2: select v, count(*) from m group by v order by v desc nulls last limit 2;
= 6|3506
= 5|3506
rollback;
+ ROLLBACK
select count(*), sum(v), max(v) from m;
= 27273|73634|6
