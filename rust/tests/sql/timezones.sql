-- Time zone, date order and interval style of a session.
create table z(id int primary key, at timestamptz, t timestamp, d date, tz timetz, iv interval, ats timestamptz[]);
+ CREATE TABLE
set timezone = 'Europe/Berlin';
+ SET
insert into z values (1, '2024-01-15 12:00', '2024-01-15 12:00', '2024-01-15', '12:00+01', '1 day 02:00', '{2024-01-15 12:00+00}');
+ INSERT 0 1
insert into z values (2, '2024-07-15 12:00', '2024-07-15 12:00', '2024-07-15', '12:00+05:30', '1 mon', null);
+ INSERT 0 1
insert into z values (3, '2024-03-31 02:30', '2024-03-31 02:30', '2024-03-31', null, '-1 day -02:03:04.5', null);
+ INSERT 0 1
insert into z values (4, '2024-10-27 02:30', '2024-10-27 02:30', '2024-10-27', null, '1 year 2 mons 3 days 04:05:06.7', null);
+ INSERT 0 1
insert into z values (5, 'infinity', 'infinity', 'infinity', null, null, null), (6, '-infinity', '-infinity', '-infinity', null, null, null);
+ INSERT 0 2
insert into z values (7, '1890-05-01 12:00', '1890-05-01 12:00', '1890-05-01', null, null, null), (8, '2080-07-01 12:00', '2080-07-01 12:00', '2080-07-01', null, null, null);
+ INSERT 0 2
select id, at, t, d, tz, iv from z order by id;
= 1|2024-01-15 12:00:00+01|2024-01-15 12:00:00|2024-01-15|12:00:00+01|1 day 02:00:00
= 2|2024-07-15 12:00:00+02|2024-07-15 12:00:00|2024-07-15|12:00:00+05:30|1 mon
= 3|2024-03-31 03:30:00+02|2024-03-31 02:30:00|2024-03-31|~|-1 days -02:03:04.5
= 4|2024-10-27 02:30:00+01|2024-10-27 02:30:00|2024-10-27|~|1 year 2 mons 3 days 04:05:06.7
= 5|infinity|infinity|infinity|~|~
= 6|-infinity|-infinity|-infinity|~|~
= 7|1890-05-01 12:00:00+00:53:28|1890-05-01 12:00:00|1890-05-01|~|~
= 8|2080-07-01 12:00:00+02|2080-07-01 12:00:00|2080-07-01|~|~
set timezone = 'America/New_York';
+ SET
select id, at, t, d from z order by id;
= 1|2024-01-15 06:00:00-05|2024-01-15 12:00:00|2024-01-15
= 2|2024-07-15 06:00:00-04|2024-07-15 12:00:00|2024-07-15
= 3|2024-03-30 21:30:00-04|2024-03-31 02:30:00|2024-03-31
= 4|2024-10-26 21:30:00-04|2024-10-27 02:30:00|2024-10-27
= 5|infinity|infinity|infinity
= 6|-infinity|-infinity|-infinity
= 7|1890-05-01 06:06:32-05|1890-05-01 12:00:00|1890-05-01
= 8|2080-07-01 06:00:00-04|2080-07-01 12:00:00|2080-07-01
set timezone = 'Asia/Kolkata';
+ SET
select id, at from z order by id;
= 1|2024-01-15 16:30:00+05:30
= 2|2024-07-15 15:30:00+05:30
= 3|2024-03-31 07:00:00+05:30
= 4|2024-10-27 07:00:00+05:30
= 5|infinity
= 6|-infinity
= 7|1890-05-01 16:27:42+05:21:10
= 8|2080-07-01 15:30:00+05:30
set timezone = 'Europe/Berlin';
+ SET
select id, at::date, at::timestamp, at::time, at::timetz, at::text from z where id < 5 order by id;
= 1|2024-01-15|2024-01-15 12:00:00|12:00:00|12:00:00+01|2024-01-15 12:00:00+01
= 2|2024-07-15|2024-07-15 12:00:00|12:00:00|12:00:00+02|2024-07-15 12:00:00+02
= 3|2024-03-31|2024-03-31 03:30:00|03:30:00|03:30:00+02|2024-03-31 03:30:00+02
= 4|2024-10-27|2024-10-27 02:30:00|02:30:00|02:30:00+01|2024-10-27 02:30:00+01
select id, t::timestamptz, d::timestamptz from z order by id;
= 1|2024-01-15 12:00:00+01|2024-01-15 00:00:00+01
= 2|2024-07-15 12:00:00+02|2024-07-15 00:00:00+02
= 3|2024-03-31 03:30:00+02|2024-03-31 00:00:00+01
= 4|2024-10-27 02:30:00+01|2024-10-27 00:00:00+02
= 5|infinity|infinity
= 6|-infinity|-infinity
= 7|1890-05-01 12:00:00+00:53:28|1890-05-01 00:00:00+00:53:28
= 8|2080-07-01 12:00:00+02|2080-07-01 00:00:00+02
select id, at = t, at = d, at > d, t = at, d = at, d <= at from z order by id;
= 1|t|f|t|t|f|t
= 2|t|f|t|t|f|t
= 3|t|f|t|t|f|t
= 4|t|f|t|t|f|t
= 5|t|t|f|t|t|t
= 6|t|t|f|t|t|t
= 7|t|f|t|t|f|t
= 8|t|f|t|t|f|t
select id, at - t, at - d, t - at, d - at from z where id < 5 order by id;
= 1|00:00:00|12:00:00|00:00:00|-12:00:00
= 2|00:00:00|12:00:00|00:00:00|-12:00:00
= 3|00:00:00|02:30:00|00:00:00|-02:30:00
= 4|00:00:00|03:30:00|00:00:00|-03:30:00
select id from z where at = '2024-07-15 12:00';
= 2
select id from z where at = '2024-07-15 12:00+02';
= 2
select id from z where at = '2024-07-15 10:00 UTC';
= 2
select id from z where at between '2024-01-01' and '2024-08-01' order by id;
= 1
= 2
= 3
select id from z where at::date = '2024-10-27' order by id;
= 4
select id from z where at in ('2024-01-15 12:00', '2024-07-15 12:00') order by id;
= 1
= 2
select a.id, b.id from z a join z b on a.at = b.t order by 1, 2;
= 1|1
= 2|2
= 3|3
= 4|4
= 5|5
= 6|6
= 7|7
= 8|8
select a.id, b.id from z a join z b on a.at = b.d order by 1, 2;
= 5|5
= 6|6
select id, extract(hour from at), extract(day from at), extract(epoch from at), extract(timezone from at), extract(timezone_hour from at), extract(timezone_minute from at) from z where id < 5 or id > 6 order by id;
= 1|12|15|1705316400.000000|3600|1|0
= 2|12|15|1721037600.000000|7200|2|0
= 3|3|31|1711848600.000000|7200|2|0
= 4|2|27|1729992600.000000|3600|1|0
= 7|12|1|-2514113608.000000|3208|0|53
= 8|12|1|3487053600.000000|7200|2|0
select id, date_part('hour', at), date_part('dow', at), date_part('doy', at) from z where id < 5 order by id;
= 1|12|1|15
= 2|12|1|197
= 3|3|0|91
= 4|2|0|301
select id, date_trunc('day', at), date_trunc('hour', at), date_trunc('month', at), date_trunc('year', at), date_trunc('week', at) from z where id < 5 order by id;
= 1|2024-01-15 00:00:00+01|2024-01-15 12:00:00+01|2024-01-01 00:00:00+01|2024-01-01 00:00:00+01|2024-01-15 00:00:00+01
= 2|2024-07-15 00:00:00+02|2024-07-15 12:00:00+02|2024-07-01 00:00:00+02|2024-01-01 00:00:00+01|2024-07-15 00:00:00+02
= 3|2024-03-31 00:00:00+01|2024-03-31 03:00:00+02|2024-03-01 00:00:00+01|2024-01-01 00:00:00+01|2024-03-25 00:00:00+01
= 4|2024-10-27 00:00:00+02|2024-10-27 02:00:00+01|2024-10-01 00:00:00+02|2024-01-01 00:00:00+01|2024-10-21 00:00:00+02
select id, date_trunc('day', d), date_trunc('day', at, 'UTC'), date_trunc('day', at, 'America/New_York') from z where id < 5 order by id;
= 1|2024-01-15 00:00:00+01|2024-01-15 01:00:00+01|2024-01-15 06:00:00+01
= 2|2024-07-15 00:00:00+02|2024-07-15 02:00:00+02|2024-07-15 06:00:00+02
= 3|2024-03-31 00:00:00+01|2024-03-31 01:00:00+01|2024-03-30 05:00:00+01
= 4|2024-10-27 00:00:00+02|2024-10-27 02:00:00+02|2024-10-26 06:00:00+02
select date_trunc('hour', '2024-10-27 00:30+00'::timestamptz), date_trunc('hour', '2024-10-27 01:30+00'::timestamptz);
= 2024-10-27 02:00:00+02|2024-10-27 02:00:00+01
select '2024-03-30 12:00'::timestamptz + interval '1 day', '2024-03-30 12:00'::timestamptz + interval '24 hours', '2024-10-26 12:00'::timestamptz + interval '1 day', '2024-10-26 12:00'::timestamptz + interval '24 hours';
= 2024-03-31 12:00:00+02|2024-03-31 13:00:00+02|2024-10-27 12:00:00+01|2024-10-27 11:00:00+01
select '2024-02-29 12:00'::timestamptz + interval '1 month', '2024-04-30 12:00'::timestamptz - interval '1 month', '2024-04-01 00:00'::timestamptz - interval '1 day 1 hour';
= 2024-03-29 12:00:00+01|2024-03-30 12:00:00+01|2024-03-30 23:00:00+01
select '2024-04-01'::timestamptz - '2024-03-31'::timestamptz, '2024-10-28'::timestamptz - '2024-10-27'::timestamptz;
= 23:00:00|1 day 01:00:00
select age('2024-07-01 00:00'::timestamptz, '2024-01-01 00:00'::timestamptz), age('2024-04-01 12:00+00'::timestamptz, '2024-03-01 12:00+00'::timestamptz);
= 6 mons|1 mon 01:00:00
select g from generate_series('2024-03-30 00:00'::timestamptz, '2024-04-02 00:00', '1 day') g order by g;
= 2024-03-30 00:00:00+01
= 2024-03-31 00:00:00+01
= 2024-04-01 00:00:00+02
= 2024-04-02 00:00:00+02
select g from generate_series('2024-10-26 23:00'::timestamptz, '2024-10-27 05:00', '1 hour') g order by g;
= 2024-10-26 23:00:00+02
= 2024-10-27 00:00:00+02
= 2024-10-27 01:00:00+02
= 2024-10-27 02:00:00+02
= 2024-10-27 02:00:00+01
= 2024-10-27 03:00:00+01
= 2024-10-27 04:00:00+01
= 2024-10-27 05:00:00+01
select count(*) from generate_series('2024-01-01'::date, '2024-12-31', '1 day') g;
= 366
select to_char(at, 'YYYY-MM-DD HH24:MI:SS TZ tz OF TZH:TZM') from z where id in (1, 2) order by id;
= 2024-01-15 12:00:00 CET cet +01 +01:00
= 2024-07-15 12:00:00 CEST cest +02 +02:00
select to_char(t, 'YYYY-MM-DD HH24:MI:SS TZ') from z where id in (1, 2) order by id;
= 2024-01-15 12:00:00 
= 2024-07-15 12:00:00 
select to_char('2024-07-15 12:00+00'::timestamptz at time zone 'America/New_York', 'HH24:MI');
= 08:00
select to_timestamp('2024-07-15 12:00', 'YYYY-MM-DD HH24:MI'), to_timestamp('2024-01-15', 'YYYY-MM-DD'), to_timestamp('2024-07-15 12 +05', 'YYYY-MM-DD HH24 TZH');
= 2024-07-15 12:00:00+02|2024-01-15 00:00:00+01|2024-07-15 09:00:00+02
select to_date('2024-07-15', 'YYYY-MM-DD'), to_timestamp(0), make_timestamptz(2024, 7, 15, 12, 30, 0), make_timestamptz(2024, 7, 15, 12, 30, 0, 'America/New_York');
= 2024-07-15|1970-01-01 01:00:00+01|2024-07-15 12:30:00+02|2024-07-15 18:30:00+02
select to_json('2024-07-15 12:00'::timestamptz), to_jsonb('2024-01-15 12:00'::timestamptz), to_json('2024-07-15 12:00'::timestamp);
= "2024-07-15T12:00:00+02:00"|"2024-01-15T12:00:00+01:00"|"2024-07-15T12:00:00"
select row_to_json(x) from (select at, t, d from z where id = 2) x;
= {"at":"2024-07-15T12:00:00+02:00","t":"2024-07-15T12:00:00","d":"2024-07-15"}
select '2024-07-15 12:00 America/New_York'::timestamptz, '2024-01-15 12:00 EST'::timestamptz, '2024-01-15 12:00 PST'::timestamptz, '2024-01-15 12:00Z'::timestamptz, '2024-01-15 12:00 CET'::timestamptz;
= 2024-07-15 18:00:00+02|2024-01-15 18:00:00+01|2024-01-15 21:00:00+01|2024-01-15 13:00:00+01|2024-01-15 12:00:00+01
select '2024-07-15 12:00+02'::timestamp, '2024-07-15 23:30+00'::timestamptz::date, '2024-07-15 23:30+00'::date;
= 2024-07-15 12:00:00|2024-07-16|2024-07-15
select timestamptz '2024-07-15 12:00' at time zone 'UTC', timestamp '2024-07-15 12:00' at time zone 'UTC', timestamp '2024-07-15 12:00' at time zone 'America/New_York';
= 2024-07-15 10:00:00|2024-07-15 14:00:00+02|2024-07-15 18:00:00+02
select '2024-02-30 12:00'::timestamptz;
! 22008
select now()::date = current_date, current_date = (now() at time zone 'Europe/Berlin')::date, localtimestamp = now()::timestamp, now() = localtimestamp;
= t|t|t|t
select date_bin('15 minutes', '2024-07-15 12:07'::timestamptz, '2001-01-01'), date_bin('1 day', '2024-07-15 12:07'::timestamp, '2001-01-01');
= 2024-07-15 12:00:00+02|2024-07-15 00:00:00
select ('2024-07-15 10:00'::timestamptz, '1 day'::interval) overlaps ('2024-07-16 09:00'::timestamptz, '2024-07-17 09:00'::timestamptz);
= t
select id, sum(extract(epoch from at)) over (order by at range between interval '1 month' preceding and current row) from z where id < 5 order by id;
= 1|1705316400.000000
= 2|1721037600.000000
= 3|1711848600.000000
= 4|1729992600.000000
select date_trunc('month', at) as m, count(*) from z where id < 5 group by 1 order by 1;
= 2024-01-01 00:00:00+01|1
= 2024-03-01 00:00:00+01|1
= 2024-07-01 00:00:00+02|1
= 2024-10-01 00:00:00+02|1
select min(at), max(at) from z where id < 5;
= 2024-01-15 12:00:00+01|2024-10-27 02:30:00+01
select greatest(at, '2024-05-01') from z where id < 5 order by id;
= 2024-05-01 00:00:00+02
= 2024-07-15 12:00:00+02
= 2024-05-01 00:00:00+02
= 2024-10-27 02:30:00+01
select coalesce(null::timestamptz, '2024-05-01 00:00');
= 2024-05-01 00:00:00+02
update z set at = t where id < 3 returning id, at;
= 1|2024-01-15 12:00:00+01
= 2|2024-07-15 12:00:00+02
+ UPDATE 2
update z set at = '2024-06-01 08:00' where id = 1 returning at, at at time zone 'utc';
= 2024-06-01 08:00:00+02|2024-06-01 06:00:00
+ UPDATE 1
create index z_day on z (((at at time zone 'UTC')::date));
+ CREATE INDEX
select id from z where (at at time zone 'UTC')::date = '2024-06-01';
= 1
create table zd(id int, at timestamptz default '2024-06-01 08:00', d date default current_date, n timestamptz default now());
+ CREATE TABLE
insert into zd(id) values (1) returning id, at, d = now()::date, n = now();
= 1|2024-06-01 08:00:00+02|t|t
+ INSERT 0 1
-- The names of zones and what SHOW says about them.
show timezone;
= Europe/Berlin
+ SHOW
set timezone = 'europe/paris';
+ SET
show timezone;
= Europe/Paris
+ SHOW
set timezone = '-3';
+ SET
show timezone;
= <-03>+03
+ SHOW
set timezone = 5.5;
+ SET
show timezone;
= <+05:30>-05:30
+ SHOW
set time zone interval '-03:30' hour to minute;
+ SET
show timezone;
= <-03:30>+03:30
+ SHOW
select '2024-01-15 12:00+00'::timestamptz;
= 2024-01-15 08:30:00-03:30
set timezone = 'GMT';
+ SET
show timezone;
= GMT
+ SHOW
select '2024-01-15 12:00+00'::timestamptz, to_char('2024-01-15 12:00+00'::timestamptz, 'TZ');
= 2024-01-15 12:00:00+00|GMT
set timezone = 'EST5EDT';
+ SET
select '2024-01-15 12:00+00'::timestamptz, '2024-07-15 12:00+00'::timestamptz, to_char('2024-07-15 12:00+00'::timestamptz, 'TZ');
= 2024-01-15 07:00:00-05|2024-07-15 08:00:00-04|EDT
set timezone = 'Nowhere/Land';
! 22023
set timezone = '';
! 22023
show timezone;
= EST5EDT
+ SHOW
begin;
+ BEGIN
set local timezone = 'Asia/Tokyo';
+ SET
select '2024-01-15 12:00+00'::timestamptz;
= 2024-01-15 21:00:00+09
commit;
+ COMMIT
select '2024-01-15 12:00+00'::timestamptz;
= 2024-01-15 07:00:00-05
begin;
+ BEGIN
set timezone = 'Asia/Tokyo';
+ SET
rollback;
+ ROLLBACK
select '2024-01-15 12:00+00'::timestamptz;
= 2024-01-15 07:00:00-05
select set_config('timezone', 'Asia/Tokyo', false), current_setting('timezone');
= Asia/Tokyo|Asia/Tokyo
select '2024-01-15 12:00+00'::timestamptz;
= 2024-01-15 21:00:00+09
reset timezone;
+ RESET
set timezone = 'UTC';
+ SET
-- The order of day and month.
show datestyle;
= ISO, MDY
+ SHOW
select '01/02/2024'::date, '01-02-2024'::date, '1/2/24'::date;
= 2024-01-02|2024-01-02|2024-01-02
set datestyle = 'ISO, DMY';
+ SET
show datestyle;
= ISO, DMY
+ SHOW
select '01/02/2024'::date, '01-02-2024'::date, '1/2/24'::date, '2024-02-03'::date;
= 2024-02-01|2024-02-01|2024-02-01|2024-02-03
set datestyle to ymd;
+ SET
show datestyle;
= ISO, YMD
+ SHOW
select '24/02/03'::date, '2024/02/03'::date;
= 2024-02-03|2024-02-03
set datestyle = 'nonsense';
! 22023
reset datestyle;
+ RESET
-- Intervals.
set intervalstyle = iso_8601;
+ SET
show intervalstyle;
= iso_8601
+ SHOW
select id, iv from z where iv is not null order by id;
= 1|P1DT2H
= 2|P1M
= 3|P-1DT-2H-3M-4.5S
= 4|P1Y2M3DT4H5M6.7S
select interval '1 day 2 hours', interval '0', interval '-1 year -2 months +3 days', interval '00:00:00.5', '1 hour'::interval::text, age('2024-03-01'::timestamp, '2023-01-15');
= P1DT2H|PT0S|P-1Y-2M3D|PT0.5S|PT1H|P1Y1M17D
set intervalstyle = 'nonsense';
! 22023
reset intervalstyle;
+ RESET
select id, iv from z where iv is not null order by id;
= 1|1 day 02:00:00
= 2|1 mon
= 3|-1 days -02:03:04.5
= 4|1 year 2 mons 3 days 04:05:06.7

-- the zones of the system: what does not change with the year
select name, abbrev, utc_offset, is_dst from pg_timezone_names where name in ('UTC', 'Asia/Tokyo', 'Asia/Kolkata', 'Etc/GMT+5') order by 1;
= Asia/Kolkata|IST|05:30:00|f
= Asia/Tokyo|JST|09:00:00|f
= Etc/GMT+5|-05|-05:00:00|f
= UTC|UTC|00:00:00|f

select count(*) > 400, bool_or(is_dst) from pg_timezone_names;
= t|t
