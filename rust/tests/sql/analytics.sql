-- Aggregates over calculated values, which run column by column.
create table m(id int primary key, a int, b bigint, n numeric(10,2), p numeric(8,3), t text, ts timestamp, tz timestamptz, d date, s smallint);
+ CREATE TABLE
insert into m select g, (g * 7919) % 101 - 50, (g::bigint * 104729) % 100003, ((g * 31337) % 100000) / 100.0 - 300, ((g * 7) % 5000) / 1000.0, (array['x','y','zed',null])[g % 4 + 1], timestamp '2023-11-20 10:00' + g * interval '7 hours 13 minutes', timestamptz '2023-11-20 10:00+00' + g * interval '5 hours', date '2023-12-25' + g % 400, (g % 300 - 100)::smallint from generate_series(1, 5000) g;
+ INSERT 0 5000
update m set a = null, n = null where id % 97 = 0;
+ UPDATE 51
update m set b = null, ts = null, d = null where id % 89 = 0;
+ UPDATE 56
select sum(a * b), sum(a + b), sum(b - a), sum(a * a * a), sum(-a) from m;
= 14294026|244720818|244720478|307472|-140
select sum(n * a), sum(n * p), sum(n + p), sum(n - 1), sum(n * 1.5), avg(n * a) from m;
= -31850.63|2464095.07394|1001816.006|984499.86|1484173.290|-6.4357708628005658
select min(a * 2), max(b / 3), min(b % 7), max(-a), min(n * 2), max(n - p) from m;
= -100|33332|0|50|-599.46|699.634
select count(a * b), count(n + p), count(*), count(a), count(t) from m;
= 4893|4949|5000|4949|3750
select avg(a), avg(a + 0), avg(b * 2), avg(s), avg(n) from m;
= 0.02828854314002828854|0.02828854314002828854|99987.887540453074|47.5400000000000000|199.9290482925843605
select sum(case when t = 'x' then 1 else 0 end), sum(case when t = 'x' then a end), sum(case when a > 0 then b when a < -20 then -b else 0 end), count(case when n > 100 then 1 end) from m;
= 1250|399|48462250|2971
select sum(case when t is null then n else p end), max(case when t = 'y' then ts end), min(case when a is null then 1.5 else 2 end) from m;
= 256927.860|2027-12-31 23:41:00|1.5
select count(*) filter (where a > 10), sum(b) filter (where t = 'zed'), avg(n) filter (where a between -5 and 5), min(d) filter (where t <> 'x'), count(t) filter (where a < 0) from m;
= 1962|61833064|196.0515769944341373|2023-12-26|1837
select count(distinct a), count(distinct t), count(distinct b), count(distinct n), count(distinct a % 10), count(distinct d), count(distinct ts) from m;
= 101|3|4944|4949|19|400|4944
select count(distinct a) filter (where t = 'x'), count(distinct case when a > 0 then a end), min(distinct a), max(distinct n) from m;
= 101|50|-50|699.93
select a % 7 as g, count(*), sum(b), count(distinct t) from m group by 1 order by 1;
= -6|344|16941151|3
= -5|342|17062434|3
= -4|343|16802809|3
= -3|343|16944915|3
= -2|343|16971857|3
= -1|392|19477537|3
= 0|736|36218761|3
= 1|391|19509988|3
= 2|343|17069715|3
= 3|343|16961711|3
= 4|342|16846352|3
= 5|343|16844360|3
= 6|344|17069058|3
= ~|51|2449410|3
select b % 1000 as g, count(*), sum(n) from m group by 1 order by 2 desc, 1 limit 7;
= ~|56|10528.28
= 1|6|1519.81
= 12|6|-23.07
= 15|6|2550.57
= 20|6|718.29
= 29|6|1581.33
= 32|6|1154.97
select b / 10000 as g, count(distinct a), sum(a) from m group by g order by g;
= 0|101|-117
= 1|101|224
= 2|101|-403
= 3|101|390
= 4|101|-58
= 5|101|-272
= 6|101|629
= 7|101|-430
= 8|101|275
= 9|101|-68
= ~|56|-30
select date_trunc('day', ts) as g, count(*), sum(n) from m group by 1 order by 1 limit 9;
= 2023-11-20 00:00:00|1|13.37
= 2023-11-21 00:00:00|4|1187.18
= 2023-11-22 00:00:00|3|680.77
= 2023-11-23 00:00:00|3|501.10
= 2023-11-24 00:00:00|4|721.98
= 2023-11-25 00:00:00|3|81.87
= 2023-11-26 00:00:00|3|902.20
= 2023-11-27 00:00:00|4|1256.78
= 2023-11-28 00:00:00|3|482.97
select date_trunc('month', ts) as g, count(*), sum(n) from m group by 1 order by 1 nulls first limit 9;
= ~|56|10528.28
= 2023-11-01 00:00:00|35|6923.10
= 2023-12-01 00:00:00|102|20521.75
= 2024-01-01 00:00:00|102|18777.26
= 2024-02-01 00:00:00|95|19118.58
= 2024-03-01 00:00:00|102|20348.51
= 2024-04-01 00:00:00|98|18924.82
= 2024-05-01 00:00:00|102|21138.27
= 2024-06-01 00:00:00|99|19911.83
select date_trunc('year', ts) as g, count(*), avg(a) from m group by 1 order by 1;
= 2023-01-01 00:00:00|137|0.40441176470588235294
= 2024-01-01 00:00:00|1203|-0.05037783375314861461
= 2025-01-01 00:00:00|1201|0.13299663299663299663
= 2026-01-01 00:00:00|1200|-0.00505475989890480202
= 2027-01-01 00:00:00|1200|-0.01515151515151515152
= 2028-01-01 00:00:00|3|13.6666666666666667
= ~|56|-0.53571428571428571429
select date_trunc('quarter', ts) as g, count(*) from m group by 1 order by 1;
= 2023-10-01 00:00:00|137
= 2024-01-01 00:00:00|299
= 2024-04-01 00:00:00|299
= 2024-07-01 00:00:00|303
= 2024-10-01 00:00:00|302
= 2025-01-01 00:00:00|296
= 2025-04-01 00:00:00|300
= 2025-07-01 00:00:00|302
= 2025-10-01 00:00:00|303
= 2026-01-01 00:00:00|295
= 2026-04-01 00:00:00|300
= 2026-07-01 00:00:00|302
= 2026-10-01 00:00:00|303
= 2027-01-01 00:00:00|296
= 2027-04-01 00:00:00|299
= 2027-07-01 00:00:00|303
= 2027-10-01 00:00:00|302
= 2028-01-01 00:00:00|3
= ~|56
select date_trunc('week', ts) as g, count(*) from m group by 1 order by 1 desc nulls last limit 5;
= 2027-12-27 00:00:00|19
= 2027-12-20 00:00:00|23
= 2027-12-13 00:00:00|24
= 2027-12-06 00:00:00|23
= 2027-11-29 00:00:00|22
select date_trunc('hour', ts) as g, count(*) from m group by 1 order by 2 desc, 1 limit 5;
= ~|56
= 2023-11-20 17:00:00|1
= 2023-11-21 00:00:00|1
= 2023-11-21 07:00:00|1
= 2023-11-21 14:00:00|1
select date_trunc('day', tz) as g, count(*) from m group by 1 order by 1 limit 5;
= 2023-11-20 00:00:00+00|2
= 2023-11-21 00:00:00+00|5
= 2023-11-22 00:00:00+00|5
= 2023-11-23 00:00:00+00|5
= 2023-11-24 00:00:00+00|4
select ts::date as g, count(*), min(ts), max(ts) from m group by 1 order by 1 limit 5;
= 2023-11-20|1|2023-11-20 17:13:00|2023-11-20 17:13:00
= 2023-11-21|4|2023-11-21 00:26:00|2023-11-21 22:05:00
= 2023-11-22|3|2023-11-22 05:18:00|2023-11-22 19:44:00
= 2023-11-23|3|2023-11-23 02:57:00|2023-11-23 17:23:00
= 2023-11-24|4|2023-11-24 00:36:00|2023-11-24 22:15:00
select extract(year from ts) as y, extract(month from ts) as mo, count(*) from m group by 1, 2 order by 1, 2 limit 15;
= 2023|11|35
= 2023|12|102
= 2024|1|102
= 2024|2|95
= 2024|3|102
= 2024|4|98
= 2024|5|102
= 2024|6|99
= 2024|7|102
= 2024|8|102
= 2024|9|99
= 2024|10|102
= 2024|11|98
= 2024|12|102
= 2025|1|102
select extract(dow from d) as g, count(*), count(distinct d) from m group by 1 order by 1;
= 0|703|57
= 1|718|58
= 2|704|57
= 3|705|57
= 4|705|57
= 5|704|57
= 6|705|57
= ~|56|0
select extract(isodow from ts), extract(hour from ts) % 6, count(*) from m group by 1, 2 order by 1, 2 limit 12;
= 1|0|117
= 1|1|118
= 1|2|116
= 1|3|120
= 1|4|116
= 1|5|120
= 2|0|119
= 2|1|117
= 2|2|118
= 2|3|118
= 2|4|117
= 2|5|118
select extract(week from d) as g, count(*) from m group by 1 order by 1 limit 8;
= 1|175
= 2|175
= 3|175
= 4|175
= 5|103
= 6|87
= 7|89
= 8|91
select extract(quarter from d), extract(doy from d) > 200, count(*) from m group by 1, 2 order by 1, 2;
= 1|f|1494
= 2|f|1170
= 3|f|228
= 3|t|876
= 4|t|1176
= ~|~|56
select min(date_trunc('day', ts)), max(date_trunc('hour', tz)), min(ts::date), max(extract(day from d)), sum(extract(hour from ts)) from m;
= 2023-11-20 00:00:00|2026-09-27 02:00:00+00|2023-11-20|31|56861
select t, a % 3, count(*), sum(n) from m group by 1, 2 order by 1 nulls first, 2 nulls first;
= ~|~|13|~
= ~|-2|209|42457.79
= ~|-1|208|42446.12
= ~|0|404|78042.20
= ~|1|208|41958.92
= ~|2|208|42649.08
= x|~|12|~
= x|-2|208|41457.80
= x|-1|209|41191.00
= x|0|404|81711.04
= x|1|209|41199.76
= x|2|208|40885.72
= y|~|13|~
= y|-2|209|41850.81
= y|-1|209|41833.29
= y|0|402|79960.94
= y|1|209|42842.05
= y|2|208|40961.16
= zed|~|13|~
= zed|-2|209|42654.30
= zed|-1|208|42460.04
= zed|0|404|79373.36
= zed|1|209|41645.54
= zed|2|207|41867.94
select case when a > 0 then 'pos' when a < 0 then 'neg' else 'none' end as sign, count(*), sum(a) from m group by 1 order by 1;
= neg|2450|-62399
= none|101|0
= pos|2449|62539
select case when a > 0 then 1 when a < 0 then -1 end as sign, count(*), sum(b) from m group by 1 order by 1;
= -1|2450|121143615
= 1|2449|121089463
= ~|101|4936980
select n, count(*), max(id) from m group by n order by 2 desc, 1 limit 5;
= ~|51|4947
= -299.73|1|2371
= -299.46|1|4742
= -299.39|1|1653
= -299.12|1|4024
select n * 2 as g, count(*) from m group by 1 order by 1 limit 5;
= -599.46|1
= -598.92|1
= -598.78|1
= -598.24|1
= -598.10|1
select p, sum(a) from m group by p having count(*) > 1 and sum(a) > 90 order by 2 desc, 1 limit 6;
select a, sum(b) as x from m group by a order by x desc limit 4;
= -26|2658605
= 22|2596452
= 19|2569799
= 34|2569079
select a, sum(b) as x from m group by a order by x limit 4;
= 40|2243069
= 6|2280530
= -46|2285503
= -5|2294708
select a, sum(b) as x from m group by a order by x desc nulls last limit 3 offset 2;
= 19|2569799
= 34|2569079
= -4|2567481
select a, min(n) as x from m group by a order by x nulls first, a limit 4;
= ~|~
= -1|-299.73
= 48|-299.46
= -48|-299.39
select a, avg(n) as x from m group by a order by x desc, a limit 4;
= ~|~
= 30|237.0716666666666667
= 21|235.9350000000000000
= -8|233.2677083333333333
select a, count(*) as x from m group by a having count(*) > 49 order by x desc, a limit 4;
= ~|51
= -42|50
= -41|50
= -38|50
select count(*) from (select b % 777 as g, sum(a) from m group by 1) q;
= 778
select sum(a / (id - 2500)) from m where id < 2500;
= 27
select sum(a / (id - 2500)) from m;
! 22012
select sum(a % (id - 2500)) from m;
! 22012
select sum(b * 9223372036854775807) from m;
! 22003
select sum(case when id = 2500 then 0 else a / (id - 2500) end) from m;
= 1
create table k(id int primary key, g text, w int);
+ CREATE TABLE
insert into k select g, (array['p','q','r'])[g % 3 + 1], g % 11 from generate_series(0, 1100) g;
+ INSERT 0 1101
select k.g, count(*), sum(m.n * 2), count(distinct m.a) from m join k on k.id = m.b % 1100 group by k.g order by 1;
= p|1650|653693.44|101
= q|1653|654100.14|101
= r|1641|650047.58|101
select k.g, count(*), sum(m.n) from m join k on k.id = m.s group by k.g order by 1;
= p|1106|219053.46
= q|1106|219747.86
= r|1089|219621.63
select k.w % 4 as x, sum(m.n), sum(m.a * 2), count(*) filter (where m.t = 'x') from m join k on k.id = m.s group by 1 order by 1;
= 0|178362.44|178|249
= 1|185663.89|110|247
= 2|178882.99|-202|198
= 3|115513.63|54|132
select k.id % 500 as x, sum(m.n) from m join k on k.id = m.s group by 1 order by 2 desc, 1 limit 5;
= 43|10198.47
= 27|9961.83
= 11|9725.19
= 126|9665.92
= 78|9653.62
select m.a % 5 as x, sum(k.w) from m join k on k.id = m.s group by 1 order by 1;
= -4|1562
= -3|1629
= -2|1623
= -1|1602
= 0|3389
= 1|1595
= 2|1621
= 3|1573
= 4|1586
= ~|172
select a, count(*) from m where t = 'x' and n > 0 group by a order by 2 desc, 1 limit 5;
= -42|11
= -41|11
= -40|11
= -13|11
= 9|11
select count(*), sum(a) from m where b % 2 = 0;
= 2478|-260
select distinct a % 4, t from m order by 1, 2;
= -3|x
= -3|y
= -3|zed
= -3|~
= -2|x
= -2|y
= -2|zed
= -2|~
= -1|x
= -1|y
= -1|zed
= -1|~
= 0|x
= 0|y
= 0|zed
= 0|~
= 1|x
= 1|y
= 1|zed
= 1|~
= 2|x
= 2|y
= 2|zed
= 2|~
= 3|x
= 3|y
= 3|zed
= 3|~
= ~|x
= ~|y
= ~|zed
= ~|~
select count(distinct a), count(distinct (a, t)) from m;
= 101|408
set timezone = 'Europe/Berlin';
+ SET
select date_trunc('day', tz) as g, count(*) from m group by 1 order by 1 limit 5;
= 2023-11-20 00:00:00+01|2
= 2023-11-21 00:00:00+01|5
= 2023-11-22 00:00:00+01|5
= 2023-11-23 00:00:00+01|4
= 2023-11-24 00:00:00+01|5
select tz::date as g, count(*) from m group by 1 order by 1 limit 5;
= 2023-11-20|2
= 2023-11-21|5
= 2023-11-22|5
= 2023-11-23|4
= 2023-11-24|5
reset timezone;
+ RESET
begin;
+ BEGIN
update m set a = 1000 where id % 10 = 0;
+ UPDATE 500
select sum(a), sum(a * 2), count(distinct a), sum(case when a = 1000 then 1 else 0 end) from m;
= 500230|1000460|102|500
delete from m where id % 3 = 0;
+ DELETE 1666
select a % 7 as g, count(*), sum(b) from m group by 1 order by 1;
= -6|204|10475729
= -5|206|10135609
= -4|206|10210121
= -3|204|9855140
= -2|208|10122352
= -1|238|11499256
= 0|441|21873615
= 1|234|11660244
= 2|203|10017296
= 3|208|10048996
= 4|208|10166273
= 5|203|10112804
= 6|541|26891504
= ~|30|1531007
2: select a % 7 as g, count(*), sum(b) from m group by 1 order by 1;
= -6|344|16941151
= -5|342|17062434
= -4|343|16802809
= -3|343|16944915
= -2|343|16971857
= -1|392|19477537
= 0|736|36218761
= 1|391|19509988
= 2|343|17069715
= 3|343|16961711
= 4|342|16846352
= 5|343|16844360
= 6|344|17069058
= ~|51|2449410
rollback;
+ ROLLBACK
select sum(a), sum(a * 2), count(distinct a) from m;
= 140|280|101
insert into m(id, ts, d) values (6001, 'infinity', 'infinity'), (6002, '-infinity', '-infinity'), (6003, '0044-03-15 BC', '0044-03-15 BC');
+ INSERT 0 3
select date_trunc('month', ts) as g, count(*) from m group by 1 order by 1 limit 3;
= -infinity|1
= 0044-03-01 00:00:00 BC|1
= 2023-11-01 00:00:00|35
select date_trunc('day', ts) as g, count(*) from m group by 1 order by 1 desc nulls last limit 3;
= infinity|1
= 2028-01-01 00:00:00|3
= 2027-12-31 00:00:00|4
select extract(year from d) as g, count(*) from m where d < '2000-01-01' and d > '-infinity' group by 1 order by 1;
= -44|1
