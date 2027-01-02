-- Materialized views, with and without data.
create table t(id int primary key, v int);
+ CREATE TABLE

insert into t select i, i % 3 from generate_series(1, 9) i;
+ INSERT 0 9

create materialized view sums as select v, count(*) as n, sum(id) as total from t group by v;
+ SELECT 3

create unique index sums_v on sums(v);
+ CREATE INDEX

select * from sums;
= 0|3|18
= 1|3|12
= 2|3|15

insert into t values (10, 7);
+ INSERT 0 1

select * from sums;
= 0|3|18
= 1|3|12
= 2|3|15

refresh materialized view sums;
+ REFRESH MATERIALIZED VIEW

select * from sums;
= 0|3|18
= 1|3|12
= 2|3|15
= 7|1|10

refresh materialized view concurrently sums;
+ REFRESH MATERIALIZED VIEW

refresh materialized view sums with no data;
+ REFRESH MATERIALIZED VIEW

select * from sums;
! 55000

select v from sums where v = 1;
! 55000

select count(*) from t join sums using (v);
! 55000

select relname, relkind, relispopulated from pg_class where relname in ('sums', 'later', 't') order by 1;
= sums|m|f
= t|r|t

create materialized view later as select id from t with no data;
+ CREATE MATERIALIZED VIEW

select * from later;
! 55000

select id from later where id = 1;
! 55000

select matviewname, ispopulated, hasindexes from pg_matviews order by 1;
= later|f|f
= sums|f|t

create view over as select id from later;
+ CREATE VIEW

select * from over;
! 55000

refresh materialized view later;
+ REFRESH MATERIALIZED VIEW

select * from over where id < 3;
= 1
= 2

-- reopen
select matviewname, ispopulated from pg_matviews order by 1;
= later|t
= sums|f

select count(*) from later;
= 10

select * from sums;
! 55000

refresh materialized view sums with data;
+ REFRESH MATERIALIZED VIEW

select * from sums;
= 0|3|18
= 1|3|12
= 2|3|15
= 7|1|10

begin;
+ BEGIN

refresh materialized view sums with no data;
+ REFRESH MATERIALIZED VIEW

select * from sums;
! 55000

rollback;
+ ROLLBACK

select count(*) from sums;
= 4

insert into sums values (1, 2, 3);
! 42809

delete from sums;
! 42809

refresh materialized view t;
! 0A000

refresh materialized view over;
! 42809

refresh materialized view nothing;
! 42P01

drop view later;
! 42809

drop table later;
! 42809

drop materialized view later;
! 2BP01

drop materialized view later cascade;
+ DROP MATERIALIZED VIEW

drop materialized view if exists later;
+ DROP MATERIALIZED VIEW

select * from over;
! 42P01

create materialized view sums as select 1;
! 42P07

create materialized view if not exists sums as select 1;
+ CREATE MATERIALIZED VIEW

select pg_get_constraintdef(oid) from pg_constraint where conname = 'nested';

create table c(a int, b int, constraint nested check (((a > 0) AND (b > 0))), constraint sides check ((a > 0) OR (b > 0)), constraint one check ((((a + b) < 100))));
+ CREATE TABLE

select conname, pg_get_constraintdef(oid) from pg_constraint where conrelid = 'c'::regclass order by 1;
= nested|CHECK (((a > 0) AND (b > 0)))
= one|CHECK (((a + b) < 100))
= sides|CHECK (((a > 0) OR (b > 0)))

create index plain on c(a desc, b);
+ CREATE INDEX

create index mixed on c(a desc nulls last, b nulls first) where ((a > 5));
+ CREATE INDEX

create index many on c(a, b desc, (a + b) desc nulls last);
+ CREATE INDEX

create index defaults on c(a asc nulls last, b asc);
+ CREATE INDEX

select indexname, indexdef from pg_indexes where tablename = 'c' order by 1;
= defaults|CREATE INDEX defaults ON public.c USING btree (a, b)
= many|CREATE INDEX many ON public.c USING btree (a, b DESC, ((a + b)) DESC NULLS LAST)
= mixed|CREATE INDEX mixed ON public.c USING btree (a DESC NULLS LAST, b NULLS FIRST) WHERE (a > 5)
= plain|CREATE INDEX plain ON public.c USING btree (a DESC, b)

select i.indexrelid::regclass, i.indoption from pg_index i where indrelid = 'c'::regclass order by 1;
= plain|3 0
= mixed|1 2
= many|0 3 1
= defaults|0 0

-- reopen
select indexname, indexdef from pg_indexes where tablename = 'c' order by 1;
= defaults|CREATE INDEX defaults ON public.c USING btree (a, b)
= many|CREATE INDEX many ON public.c USING btree (a, b DESC, ((a + b)) DESC NULLS LAST)
= mixed|CREATE INDEX mixed ON public.c USING btree (a DESC NULLS LAST, b NULLS FIRST) WHERE (a > 5)
= plain|CREATE INDEX plain ON public.c USING btree (a DESC, b)

select conname, pg_get_constraintdef(oid) from pg_constraint where conrelid = 'c'::regclass order by 1;
= nested|CHECK (((a > 0) AND (b > 0)))
= one|CHECK (((a + b) < 100))
= sides|CHECK (((a > 0) OR (b > 0)))
