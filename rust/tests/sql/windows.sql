-- Window functions.
create table s(id int primary key, dep text, pay int, d date, x float8);
+ CREATE TABLE
insert into s values (1,'a',10,'2024-01-01',1.5),(2,'a',20,'2024-01-03',2.5),(3,'a',20,'2024-01-04',null),(4,'b',5,'2024-02-01',0.5),(5,'b',null,'2024-02-02',7),(6,'c',7,null,3),(7,null,1,'2024-03-01',4);
+ INSERT 0 7
select id, row_number() over (order by id), rank() over (order by pay), dense_rank() over (order by pay) from s order by id;
= 1|1|4|4
= 2|2|5|5
= 3|3|5|5
= 4|4|2|2
= 5|5|7|6
= 6|6|3|3
= 7|7|1|1
select id, rank() over (partition by dep order by pay desc nulls last) from s order by id;
= 1|3
= 2|1
= 3|1
= 4|1
= 5|2
= 6|1
= 7|1
select id, percent_rank() over (order by pay), cume_dist() over (order by pay) from s order by id;
= 1|0.5|0.5714285714285714
= 2|0.6666666666666666|0.8571428571428571
= 3|0.6666666666666666|0.8571428571428571
= 4|0.16666666666666666|0.2857142857142857
= 5|1|1
= 6|0.3333333333333333|0.42857142857142855
= 7|0|0.14285714285714285
select id, ntile(3) over (order by id), ntile(10) over (order by id) from s order by id;
= 1|1|1
= 2|1|2
= 3|1|3
= 4|2|4
= 5|2|5
= 6|3|6
= 7|3|7
select id, lag(pay) over (order by id), lead(pay) over (order by id), lag(pay, 2) over (order by id), lag(pay, 1, -1) over (order by id), lead(pay, 2, id) over (order by id) from s order by id;
= 1|~|20|~|-1|20
= 2|10|20|~|10|5
= 3|20|5|10|20|~
= 4|20|~|20|20|7
= 5|5|7|20|5|1
= 6|~|1|5|~|6
= 7|7|~|~|7|7
select id, first_value(pay) over (partition by dep order by id), last_value(pay) over (partition by dep order by id), nth_value(pay, 2) over (partition by dep order by id) from s order by id;
= 1|10|10|~
= 2|10|20|20
= 3|10|20|20
= 4|5|5|~
= 5|5|~|~
= 6|7|7|~
= 7|1|1|~
select id, last_value(pay) over (partition by dep order by id rows between unbounded preceding and unbounded following) from s order by id;
= 1|20
= 2|20
= 3|20
= 4|~
= 5|~
= 6|7
= 7|1
select id, sum(pay) over (order by id), sum(pay) over (order by pay), count(*) over (), avg(pay) over (partition by dep) from s order by id;
= 1|10|23|7|16.6666666666666667
= 2|30|63|7|16.6666666666666667
= 3|50|63|7|16.6666666666666667
= 4|55|6|7|5.0000000000000000
= 5|55|63|7|5.0000000000000000
= 6|62|13|7|7.0000000000000000
= 7|63|1|7|1.00000000000000000000
select id, sum(pay) over (order by id rows between 1 preceding and 1 following), min(pay) over (order by id rows 2 preceding), max(pay) over (order by id rows between current row and 2 following) from s order by id;
= 1|30|10|20
= 2|50|10|20
= 3|45|10|20
= 4|25|5|7
= 5|12|5|7
= 6|8|5|7
= 7|8|1|1
select id, sum(pay) over (order by pay range between 5 preceding and 5 following) from s order by id;
= 1|22
= 2|40
= 3|40
= 4|23
= 5|~
= 6|22
= 7|6
select id, count(*) over (order by d range between '2 days' preceding and '1 day' following) from s order by id;
= 1|1
= 2|3
= 3|2
= 4|2
= 5|2
= 6|1
= 7|1
select id, count(*) over (order by d desc range between interval '2 days' preceding and current row) from s order by id;
= 1|2
= 2|2
= 3|1
= 4|2
= 5|1
= 6|1
= 7|1
select id, sum(pay) over (order by pay groups between 1 preceding and current row) from s order by id;
= 1|17
= 2|50
= 3|50
= 4|6
= 5|40
= 6|12
= 7|1
select id, sum(pay) over (order by id rows between unbounded preceding and unbounded following exclude current row), sum(pay) over (order by pay range between unbounded preceding and unbounded following exclude group), sum(pay) over (order by pay range between unbounded preceding and unbounded following exclude ties) from s order by id;
= 1|53|53|63
= 2|43|23|43
= 3|43|23|43
= 4|58|58|63
= 5|63|63|63
= 6|56|56|63
= 7|62|62|63
select id, count(*) filter (where pay > 6) over (partition by dep), array_agg(id) over (partition by dep order by id) from s order by id;
= 1|3|{1}
= 2|3|{1,2}
= 3|3|{1,2,3}
= 4|0|{4}
= 5|0|{4,5}
= 6|1|{6}
= 7|0|{7}
select id, string_agg(dep, ',') over (order by id) from s order by id;
= 1|a
= 2|a,a
= 3|a,a,a
= 4|a,a,a,b
= 5|a,a,a,b,b
= 6|a,a,a,b,b,c
= 7|a,a,a,b,b,c
select id, sum(pay) over w, count(*) over w from s window w as (partition by dep order by id) order by id;
= 1|10|1
= 2|30|2
= 3|50|3
= 4|5|1
= 5|5|2
= 6|7|1
= 7|1|1
select id, sum(pay) over (w rows 1 preceding), rank() over (w) from s window w as (order by id) order by id;
= 1|10|1
= 2|30|2
= 3|40|3
= 4|25|4
= 5|5|5
= 6|7|6
= 7|8|7
select id, sum(pay) over w2 from s window w as (partition by dep), w2 as (w order by id) order by id;
= 1|10
= 2|30
= 3|50
= 4|5
= 5|5
= 6|7
= 7|1
select dep, sum(pay), rank() over (order by sum(pay) desc nulls last), sum(sum(pay)) over () from s group by dep order by dep;
= a|50|1|63
= b|5|3|63
= c|7|2|63
= ~|1|4|63
select * from (select id, row_number() over (partition by dep order by pay desc nulls last, id) as n from s) q where n = 1 order by id;
= 2|1
= 4|1
= 6|1
= 7|1
select distinct dep, count(*) over (partition by dep) from s order by 1;
= a|3
= b|2
= c|1
= ~|1
select id from s order by row_number() over (order by pay desc nulls last, id) limit 3;
= 2
= 3
= 1
select id, pay - lag(pay) over (order by id) as diff, x * 2 + sum(x) over (order by id) from s order by id;
= 1|~|4.5
= 2|10|9
= 3|0|~
= 4|-15|5.5
= 5|~|25.5
= 6|~|20.5
= 7|-6|26.5
select id, sum(x) over (order by id rows between 1 following and 2 following) from s order by id;
= 1|2.5
= 2|0.5
= 3|7.5
= 4|10
= 5|7
= 6|4
= 7|~
select id, sum(pay) over (partition by dep order by id desc) from s order by id;
= 1|50
= 2|40
= 3|20
= 4|5
= 5|~
= 6|7
= 7|1
select count(*) over () from s where false;
select id, rank() over () from s where id = 1;
= 1|1
select id, lag(id) over (order by id) is null as first from s order by id limit 2;
= 1|t
= 2|f
select coalesce(lag(dep) over (order by id), '-') || id from s order by id;
= -1
= a2
= a3
= a4
= b5
= b6
= c7
select id, case when rank() over (order by pay) > 3 then 'x' else 'y' end from s order by id;
= 1|x
= 2|x
= 3|x
= 4|y
= 5|x
= 6|y
= 7|y
select rank() from s;
! 42809
select sum(pay) over (order by id rows between 1 following and 1 preceding) from s;
! 42P20
select id from s where row_number() over () = 1;
! 42P20
select id, sum(pay) over nope from s;
! 42704
select ntile(0) over (order by id) from s;
! 22014
select nth_value(pay, 0) over (order by id) from s;
! 22016
select sum(distinct pay) over () from s;
! 0A000
select upper('x') over ();
! 42809
select id, sum(pay) over (order by id, pay range between 1 preceding and current row) from s;
! 42P20
select row_number() over (order by g desc), g from generate_series(1, 4) g order by g;
= 4|1
= 3|2
= 2|3
= 1|4
select g, sum(g) over (order by g rows between 1000 preceding and current row) from generate_series(1, 5) g order by g;
= 1|1
= 2|3
= 3|6
= 4|10
= 5|15
select percent_rank() over (order by 1), cume_dist() over (order by 1) from generate_series(1, 2);
= 0|1
= 0|1
select id, bool_and(pay > 5) over (order by id), json_agg(id) over (partition by dep order by id) from s order by id;
= 1|t|[1]
= 2|t|[1, 2]
= 3|t|[1, 2, 3]
= 4|f|[4]
= 5|f|[4, 5]
= 6|f|[6]
= 7|f|[7]
