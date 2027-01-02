-- Dates and times in UTC.
select date '2024-02-29', '2024-02-29'::date + 1, '2024-03-01'::date - 1, '2024-03-01'::date - '2024-02-01'::date;
= 2024-02-29|2024-03-01|2024-02-29|29
select '2023-02-29'::date;
! 22008
select '2024-13-01'::date;
! 22008
select 'infinity'::date, '-infinity'::date, 'infinity'::date > '9999-12-31'::date, '0001-01-01'::date, '10000-01-01'::date;
= infinity|-infinity|t|0001-01-01|10000-01-01
select timestamp '2024-01-31 12:34:56.789', '2024-01-31T12:34:56'::timestamp, '2024-01-31 12:34'::timestamp, '2024-01-31'::timestamp;
= 2024-01-31 12:34:56.789|2024-01-31 12:34:56|2024-01-31 12:34:00|2024-01-31 00:00:00
select '2024-01-31 12:34:56.123456789'::timestamp, '2024-01-31 12:34:56.5'::timestamp(0), '2024-01-31 24:00:00'::timestamp;
= 2024-01-31 12:34:56.123457|2024-01-31 12:34:57|2024-02-01 00:00:00
select timestamptz '2024-01-31 12:00:00+02', '2024-01-31 12:00:00-05:30'::timestamptz, '2024-01-31 12:00:00Z'::timestamptz, '2024-07-01 12:00'::timestamptz;
= 2024-01-31 10:00:00+00|2024-01-31 17:30:00+00|2024-01-31 12:00:00+00|2024-07-01 12:00:00+00
select '2024-01-31 12:00+02'::timestamptz = '2024-01-31 10:00+00'::timestamptz, '2024-01-31'::date < '2024-01-31 00:00:01'::timestamp;
= t|t
select '2024-01-31 25:00'::timestamp;
! 22008
select extract(year from date '2024-02-29'), extract(month from date '2024-02-29'), extract(day from date '2024-02-29'), extract(dow from date '2024-02-29'), extract(doy from date '2024-02-29'), extract(quarter from date '2024-02-29'), extract(week from date '2024-02-29'), extract(isodow from date '2024-03-03');
= 2024|2|29|4|60|1|9|7
select extract(hour from timestamp '2024-01-01 13:14:15.5'), extract(minute from timestamp '2024-01-01 13:14:15.5'), extract(second from timestamp '2024-01-01 13:14:15.5'), extract(epoch from timestamp '2024-01-01 00:00:00'), extract(epoch from timestamptz '1970-01-02 00:00:00+00'), date_part('year', timestamp '2024-01-01');
= 13|14|15.500000|1704067200.000000|86400.000000|2024
select date_trunc('month', timestamp '2024-02-29 13:14:15'), date_trunc('hour', timestamp '2024-02-29 13:14:15'), date_trunc('week', timestamp '2024-02-29 13:14:15'), date_trunc('year', date '2024-02-29'), date_trunc('day', timestamptz '2024-02-29 13:14:15+00'), date_trunc('quarter', timestamp '2024-05-05');
= 2024-02-01 00:00:00|2024-02-29 13:00:00|2024-02-26 00:00:00|2024-01-01 00:00:00+00|2024-02-29 00:00:00+00|2024-04-01 00:00:00
select timestamp '2024-01-31 00:00' + interval '1 month', timestamp '2024-01-31' + interval '1 day 2 hours', timestamp '2024-01-01' - interval '1 week', date '2024-01-31' + interval '1 mon';
= 2024-02-29 00:00:00|2024-02-01 02:00:00|2023-12-25 00:00:00|2024-02-29 00:00:00
select timestamp '2024-03-01 12:00' - timestamp '2024-02-28 10:30';
= 2 days 01:30:00
select now() = current_timestamp, now()::date = current_date, now() > '2020-01-01', clock_timestamp() >= now();
= t|t|t|t
select greatest(date '2024-01-01', date '2023-01-01'), least('2024-01-01'::timestamp, '2023-01-01'::timestamp), date '2024-01-01' between '2023-01-01' and '2024-01-01';
= 2024-01-01|2023-01-01 00:00:00|t
create table events(id int primary key, d date, t timestamp, z timestamptz);
+ CREATE TABLE
insert into events select g, date '2024-01-01' + g, timestamp '2024-01-01' + (g || ' hours')::interval, timestamptz '2024-01-01 00:00+00' + (g || ' minutes')::interval from generate_series(1, 50) g;
+ INSERT 0 50
insert into events values (51, null, null, null), (52, 'infinity', 'infinity', '-infinity'), (53, '0044-03-15 BC', '1999-12-31 23:59:59.999999', '2024-01-01 00:00:00+14');
+ INSERT 0 3
select id, d, t, z from events where id > 48 order by id;
= 49|2024-02-19|2024-01-03 01:00:00|2024-01-01 00:49:00+00
= 50|2024-02-20|2024-01-03 02:00:00|2024-01-01 00:50:00+00
= 51|~|~|~
= 52|infinity|infinity|-infinity
= 53|0044-03-15 BC|1999-12-31 23:59:59.999999|2023-12-31 10:00:00+00
-- reopen
select count(*), min(d), max(t), min(z) from events;
= 53|0044-03-15 BC|infinity|-infinity
select id from events where d = '2024-01-05' or t = '2024-01-01 07:00:00' or z < '2024-01-01' order by id;
= 4
= 7
= 52
= 53
select date_trunc('day', t) as day, count(*) from events where t < '2024-02-01' group by 1 order by 1;
= 1999-12-31 00:00:00|1
= 2024-01-01 00:00:00|23
= 2024-01-02 00:00:00|24
= 2024-01-03 00:00:00|3
select extract(month from d) m, count(*) from events where d < '2025-01-01' group by m order by m;
= 1|30
= 2|20
= 3|1
select id from events where d > '2024-02-15' order by d desc, id limit 3;
= 52
= 50
= 49
select id from events where z between '2024-01-01 00:10+00' and '2024-01-01 00:12:30+00' order by z desc;
= 12
= 11
= 10
insert into events(id, d) values (60, 'no date');
! 22007
insert into events(id, d) values (61, '2024-02-30');
! 22008
set timezone = 'Europe/Berlin';
+ SET
show timezone;
= Europe/Berlin
+ SHOW
reset timezone;
+ RESET
select date_part('day', date '2024-02-29'), date '2024-12-31' + 1;
= 29|2025-01-01
select '2024-01-01 12:00+00'::timestamptz at time zone '+02:30', '2024-01-01 12:00+00'::timestamptz at time zone 'UTC+2', '2024-01-01 12:00+00'::timestamptz at time zone '-02:30', '2024-01-01 12:00+00'::timestamptz at time zone '<+02>-2', '2024-01-01 12:00+00'::timestamptz at time zone '+2';
= 2024-01-01 09:30:00|2024-01-01 10:00:00|2024-01-01 14:30:00|2024-01-01 14:00:00|2024-01-01 10:00:00
set timezone = '+02:30';
+ SET
select '2024-01-01 12:00+00'::timestamptz;
= 2024-01-01 09:30:00-02:30
set timezone = '-3';
+ SET
select '2024-01-01 12:00+00'::timestamptz;
= 2024-01-01 09:00:00-03
set timezone = 'UTC-3';
+ SET
select '2024-01-01 12:00+00'::timestamptz;
= 2024-01-01 15:00:00+03
set time zone 2;
+ SET
select '2024-01-01 12:00+00'::timestamptz;
= 2024-01-01 14:00:00+02
set time zone interval '+02:30' hour to minute;
+ SET
select '2024-01-01 12:00+00'::timestamptz;
= 2024-01-01 14:30:00+02:30
set time zone '+02';
+ SET
select '2024-01-01 12:00+00'::timestamptz;
= 2024-01-01 14:00:00+02
set time zone 'America/New_York';
+ SET
select '2024-01-01 12:00+00'::timestamptz, '2024-07-01 12:00+00'::timestamptz;
= 2024-01-01 07:00:00-05|2024-07-01 08:00:00-04
set time zone default;
+ SET
set timezone to 'Nowhere/Land';
! 22023
select '20240105'::date, '20240105 103000'::timestamp, '2024-1-5'::date, 'Jan 5 2024'::date, '5 Jan 2024'::date, 'January 5, 2024 3:04 PM'::timestamp;
= 2024-01-05|2024-01-05 10:30:00|2024-01-05|2024-01-05|2024-01-05|2024-01-05 15:04:00
select to_timestamp(1700000000) at time zone 'utc', date '2024-02-28' + 2, timestamp '2024-01-31' + interval '1 month';
= 2023-11-14 22:13:20|2024-03-01|2024-02-29 00:00:00

-- a date plus a time, also where there is no end
select date '-infinity' + time '01:00', date 'infinity' + time '01:00', time '01:00' + date 'infinity';
= -infinity|infinity|infinity

select date '2024-02-29' + time '24:00', time '12:30' + date '1970-01-01';
= 2024-03-01 00:00:00|1970-01-01 12:30:00

select date '5874897-12-31' + time '01:00';
! 22008
