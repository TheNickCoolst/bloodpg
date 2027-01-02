-- Integers, decimals and floats: limits, rounding, formats and errors.
select 1, -1, 2147483647, 2147483648, 9223372036854775807, 9223372036854775808, 1.50, .5, 1e3, 1e-3;
= 1|-1|2147483647|2147483648|9223372036854775807|9223372036854775808|1.50|0.5|1000|0.001
select 2147483647 + 1;
! 22003
select 2147483647::bigint + 1;
= 2147483648
select 9223372036854775807 + 1;
! 22003
select -2147483648 / -1;
! 22003
select (-32768)::smallint, 32768::smallint;
! 22003
select 7 / 2, -7 / 2, 7 % 3, -7 % 3, 7 % -3;
= 3|-3|1|-1|1
select 1 / 0;
! 22012
select 1.0 / 0;
! 22012
select 1 % 0;
! 22012
select 7.0 / 2, 1 / 3.0, 2 / 3.0, 1e10 / 3, 0.1 + 0.2, 1.10 * 1.1, 5 - 5.00;
= 3.5000000000000000|0.33333333333333333333|0.66666666666666666667|3333333333.33333333|0.3|1.210|0.00
select 100000000000000000000 * 100000000000000000000;
= 10000000000000000000000000000000000000000
select 0.1::float8 + 0.2::float8, 1e300::float8 * 10, 1 / 3.0::float8, 100::float8, 1e15::float8, 1e16::float8, 1e-5::float8;
= 0.30000000000000004|1e+301|0.3333333333333333|100|1e+15|1e+16|1e-05
select 1.1::real, 0.1::real + 0.2::real, 16777217::real, 1e38::real, 3.4028235e38::real;
= 1.1|0.3|1.6777216e+07|1e+38|3.4028235e+38
select 1e39::real;
! 22003
select 1e309::float8;
! 22003
select 'NaN'::float8, 'Infinity'::float8, '-inf'::float8, 'nan'::numeric;
= NaN|Infinity|-Infinity|NaN
select 'NaN'::float8 = 'NaN'::float8, 'NaN'::float8 > 1e308, 'NaN'::numeric > 5;
= t|t|t
select 2.5::int, 3.5::int, -2.5::int, 2.5::float8::int, 3.5::float8::int, '12'::int, ' 12 '::int;
= 3|4|-3|2|4|12|12
select 'abc'::int;
! 22P02
select '1.5'::int;
! 22P02
select '99999999999'::int;
! 22003
select ''::int;
! 22P02
select 'x'::numeric;
! 22P02
select round(2.5), round(-2.5), round(2.345, 2), round(1234.5, -2), trunc(2.999, 2), trunc(-2.9), ceil(1.2), floor(-1.2), ceiling(-0.5);
= 3|-3|2.35|1200|2.99|-2|2|-2|0
select round(2.5::float8), round(3.5::float8), trunc(2.7::float8), ceil(1.2::float8), floor(-1.2::float8);
= 2|4|2|2|-2
select sqrt(-1);
! 2201F
select ln(0);
! 2201E
select greatest(1, 2, null, 3), least(4, 2.5, null), greatest(null, null);
= 3|2.5|~
select 5 between 1 and 5, 5 not between 1 and 4, 5 in (1, 2, null), 5 not in (1, 2, null), 5 not in (1, 2);
= t|t|~|~|t
select 1 = 1.0, 1.0 = 1.00, 1 < 1.5, '10'::numeric > 9, 0.0 = -0.0;
= t|t|t|t|t
select 1 <> 2, 1 != 1, not true, not null, true and null, false and null, true or null, false or null;
= t|f|f|~|~|f|t|~
select null = null, null is null, 1 is distinct from null, null is not distinct from null, 1 is distinct from 1;
= ~|t|t|t|f
select true::int, 0::boolean, 5::boolean, 'yes'::boolean, 'off'::boolean, 't'::boolean;
= 1|f|t|t|f|t
select 'maybe'::boolean;
! 22P02
select 1234567.891::numeric(10, 2), 0.005::numeric(3, 2), 1.005::numeric(5, 2);
= 1234567.89|0.01|1.01
select 1234.5::numeric(5, 2);
! 22003
select 12345678901234567890.123456789::numeric, 0.000000001::numeric, 1.000::numeric(10, 0);
= 12345678901234567890.123456789|0.000000001|1
select sum(x), avg(x), min(x), max(x), count(x) from (values (1.5), (2.25), (null), (-4)) v(x);
= -0.25|-0.08333333333333333333|-4|2.25|3
select sum(x), avg(x) from (values (9223372036854775807), (1)) v(x);
= 9223372036854775808|4611686018427387904
select sum(x), avg(x) from (values (1::smallint), (2::smallint)) v(x);
= 3|1.5000000000000000
select avg(x), sum(x) from (values (1), (2), (4)) v(x);
= 2.3333333333333333|7
select sum(x), avg(x) from (values (0.1::float8), (0.2::float8), (0.3::float8)) v(x);
= 0.6000000000000001|0.20000000000000004
select 10 - 2 - 3, 2 + 3 * 4, (2 + 3) * 4, 10 / 4 * 4;
= 5|14|20|8
select 1::text || 2, 1.50::text, 1e5::float8::text, (-0.0::float8)::text, 1000000::float8::text, 123456789012::float8::text;
= 12|1.50|100000|-0|1000000|123456789012
select 0x1F, 0b101, 0o17, 1_000_000;
= 31|5|15|1000000
select cast(5 as numeric(6, 2)), cast('7' as bigint), cast(null as int);
= 5.00|7|~
select '1e3'::numeric, '  1.50 '::numeric, '-0'::numeric, '000.10'::numeric;
= 1000|1.50|0|0.10
select abs(-5), abs(-5.5), abs(-5.5::float8);
= 5|5.5|5.5
select sqrt(16), sqrt(2::float8), exp(0), ln(1), power(2::float8, 10);
= 4|1.4142135623730951|1|0|1024
select 1abc;
! 42601
select 1_;
! 42601
select 1__0;
! 42601
select 0x;
! 42601
select 0xFFFFFFFF, 0X7f, 0b0;
= 4294967295|127|0
select * from (values (1, 'a'), (2, null), (null, 'c')) v order by column1;
= 1|a
= 2|~
= ~|c
select x, y + 1 from (values (1, 2.5), (2, 3)) as v(x, y) order by x;
= 1|3.5
= 2|4
select * from (values (1), (2, 3)) v;
! 42601
select * from (values (1)) v(a, b);
! 42P10
select * from (values (date '2024-01-01'), ('2024-02-01')) v(d) order by d;
= 2024-01-01
= 2024-02-01
values (1, 'x'), (2, 'y');
= 1|x
= 2|y
select (values (5)) + 1, 3 in (values (1), (3)), 4 in (values (1), (3));
= 6|t|f
with v(a, b) as (values (1, 'x'), (2, 'y')) select b, a from v order by a desc;
= y|2
= x|1
with v(a) as (select g, g * 2 from generate_series(1, 2) g) select * from v order by a;
= 1|2
= 2|4
select q.n, m from (select 1, 2) as q(n, m);
= 1|2
select * from (values (3), (1), (2) order by 1 limit 2) v order by 1;
= 1
= 2
select 1 union all values (2), (3) order by 1;
= 1
= 2
= 3
