-- What the tests of the Blood version run in one session.

-- aggregates count of one column beside sum of anoth
rollback;
+ ROLLBACK
drop table if exists t;
+ DROP TABLE
create table t(id int primary key, i int, b int); insert into t values (1, null, 5), (2, 2, 6), (3, 3, null), (4, 4, 8), (5, null, null);
+ CREATE TABLE
+ INSERT 0 5

-- backup a copy opens as a database of its own
rollback;
+ ROLLBACK
drop table if exists t;
+ DROP TABLE
create table t(id serial primary key, s text); create index t_s on t(s); insert into t(s) select 'v' || g from generate_series(1, 500) g;
+ CREATE TABLE
+ CREATE INDEX
+ INSERT 0 500
begin; insert into t(s) values ('open');
+ BEGIN
+ INSERT 0 1
commit; insert into t(s) values ('later');
+ COMMIT
+ INSERT 0 1
select count(*) from t;
= 502

-- copy transaction rollback validation and prepared 
rollback;
+ ROLLBACK
drop table if exists copy_t;
+ DROP TABLE
CREATE TABLE copy_t (id INT PRIMARY KEY, name TEXT NOT NULL);
+ CREATE TABLE
BEGIN;
+ BEGIN
ROLLBACK;
+ ROLLBACK
SELECT COUNT(*) FROM copy_t;
= 0
SELECT COUNT(*), MIN(id), MAX(id) FROM copy_t;
= 0|~|~

-- fast group dense signed keys preserve null aggrega
rollback;
+ ROLLBACK
drop table if exists group_fast;
+ DROP TABLE
CREATE TABLE group_fast (k INT, v INT);
+ CREATE TABLE
INSERT INTO group_fast VALUES (-5, 10), (-2, 20), (-5, NULL), (100, 7), (NULL, 4);
+ INSERT 0 5
SELECT k, COUNT(*), SUM(v) FROM group_fast GROUP BY k ORDER BY k;
= -5|2|10
= -2|1|20
= 100|1|7
= ~|1|4

-- fast group sparse key range preserves exact aggreg
rollback;
+ ROLLBACK
drop table if exists group_sparse;
+ DROP TABLE
CREATE TABLE group_sparse (k INT, v INT);
+ CREATE TABLE
INSERT INTO group_sparse VALUES (0, 10), (65535, 20), (NULL, 5);
+ INSERT 0 3
SELECT k, COUNT(*), SUM(v) FROM group_sparse GROUP BY k ORDER BY k;
= 0|1|10
= 65535|1|20
= ~|1|5

-- fast join count dense keys skip null matches
rollback;
+ ROLLBACK
drop table if exists join_fast_a;
+ DROP TABLE
drop table if exists join_fast_b;
+ DROP TABLE
CREATE TABLE join_fast_a (k INT);
+ CREATE TABLE
CREATE TABLE join_fast_b (k INT);
+ CREATE TABLE
INSERT INTO join_fast_a VALUES (-20), (-5), (-5), (0), (NULL), (10), (20);
+ INSERT 0 7
INSERT INTO join_fast_b VALUES (-5), (-2), (0), (NULL), (10), (10);
+ INSERT 0 6
SELECT COUNT(*) FROM join_fast_a INNER JOIN join_fast_b ON join_fast_a.k = join_fast_b.k;
= 5

-- index repeated point updates of an indexed column 
rollback;
+ ROLLBACK
drop table if exists pu;
+ DROP TABLE
CREATE TABLE pu (id int primary key, k int, u int);
+ CREATE TABLE
INSERT INTO pu SELECT g, g % 100, g FROM generate_series(1, 2000) g;
+ INSERT 0 2000
CREATE INDEX pu_k ON pu (k);
+ CREATE INDEX
CREATE UNIQUE INDEX pu_u ON pu (u);
+ CREATE INDEX
SELECT count(*) FROM pu WHERE k BETWEEN 500 AND 700;
= 0
SELECT count(*) FROM pu WHERE u + 0 = 1;
= 1

-- long statements thousands of conditions columns an
rollback;
+ ROLLBACK
drop table if exists t;
+ DROP TABLE
create table t(a int); insert into t values (1), (2), (5000);
+ CREATE TABLE
+ INSERT 0 3

-- mvcc a running statement keeps its snapshot while 
rollback;
+ ROLLBACK
drop table if exists m;
+ DROP TABLE
CREATE TABLE m (id int PRIMARY KEY, v int, k text);
+ CREATE TABLE
INSERT INTO m SELECT g, 10, 'a' FROM generate_series(1, 100) g;
+ INSERT 0 100
CREATE INDEX m_v ON m (v);
+ CREATE INDEX
CREATE INDEX m_k ON m (k);
+ CREATE INDEX
BEGIN;
+ BEGIN
UPDATE m SET v = 0, k = 'b' WHERE id > 50;
+ UPDATE 50
DELETE FROM m WHERE id = 7;
+ DELETE 1
UPDATE m SET id = 1000 WHERE id = 8;
+ UPDATE 1
COMMIT;
+ COMMIT
INSERT INTO m SELECT g, 3, 'c' FROM generate_series(2000, 2200) g;
+ INSERT 0 201

-- on conflict only a duplicate in the target index u
rollback;
+ ROLLBACK
drop table if exists oc;
+ DROP TABLE
drop table if exists op;
+ DROP TABLE
CREATE TABLE oc (id int primary key, u int, a int, b int, note text);
+ CREATE TABLE
CREATE UNIQUE INDEX oc_u ON oc (u);
+ CREATE INDEX
CREATE UNIQUE INDEX oc_ab ON oc (a, b);
+ CREATE INDEX
INSERT INTO oc VALUES (1, 10, 1, 1, 'one'), (2, 20, 2, 2, 'two'), (3, NULL, 3, 3, 'three');
+ INSERT 0 3
INSERT INTO oc VALUES (1, 99, 9, 9, 'x') ON CONFLICT (u) DO UPDATE SET note = 'bad';
! 23505
INSERT INTO oc VALUES (3, NULL, 9, 9, 'x') ON CONFLICT (u) DO UPDATE SET note = 'bad';
! 23505
INSERT INTO oc VALUES (9, 10, 9, 9, 'x') ON CONFLICT (id) DO NOTHING;
! 23505
INSERT INTO oc VALUES (1, 20, 9, 9, 'x') ON CONFLICT (u) DO UPDATE SET note = 'by u';
+ INSERT 0 1
INSERT INTO oc VALUES (1, 20, 9, 9, 'x') ON CONFLICT (id) DO UPDATE SET note = 'by id';
+ INSERT 0 1
INSERT INTO oc VALUES (1, 20, 3, 3, 'x') ON CONFLICT (b, a) DO UPDATE SET note = 'by ab';
+ INSERT 0 1
SELECT id, note FROM oc ORDER BY id;
= 1|by id
= 2|by u
= 3|by ab
INSERT INTO oc VALUES (1, 20, 9, 9, 'x') ON CONFLICT ON CONSTRAINT oc_pkey DO UPDATE SET note = 'pk';
+ INSERT 0 1
INSERT INTO oc VALUES (1, 77, 9, 9, 'x') ON CONFLICT DO NOTHING;
+ INSERT 0 0
SELECT note FROM oc WHERE id = 1;
= pk
INSERT INTO oc VALUES (7, 70, 7, 7, 'x') ON CONFLICT (note) DO NOTHING;
! 42P10
INSERT INTO oc VALUES (7, 70, 7, 7, 'x') ON CONFLICT ON CONSTRAINT nope DO NOTHING;
! 42704
SELECT count(*) FROM oc;
= 3
CREATE TABLE op (id int primary key, e int, open int);
+ CREATE TABLE
CREATE UNIQUE INDEX op_open ON op (e) WHERE open = 1;
+ CREATE INDEX
INSERT INTO op VALUES (1, 5, 1), (2, 5, 0), (3, 5, 0), (4, 6, 0);
+ INSERT 0 4
INSERT INTO op VALUES (9, 5, 1) ON CONFLICT (e) DO NOTHING;
! 42P10
INSERT INTO op VALUES (9, 5, 1) ON CONFLICT (id) DO UPDATE SET e = 0;
! 23505
INSERT INTO op VALUES (9, 5, 1) ON CONFLICT DO NOTHING;
+ INSERT 0 0
UPDATE op SET open = 1 WHERE id = 4;
+ UPDATE 1
SELECT id FROM op WHERE open = 1 ORDER BY id;
= 1
= 4

-- pg compat catalog ddl gucs and psql introspection 
rollback;
+ ROLLBACK
drop table if exists users;
+ DROP TABLE
CREATE TABLE users (id INT PRIMARY KEY, email TEXT NOT NULL, age INT DEFAULT 18, note TEXT);
+ CREATE TABLE
CREATE UNIQUE INDEX idx_users_email ON users (email);
+ CREATE INDEX
INSERT INTO users VALUES (1, 'a@b.c', 25, 'hi');
+ INSERT 0 1
SET TimeZone = 'Europe/Berlin';
+ SET
SELECT current_setting('timezone'), current_setting('missing.opt', true);
= Europe/Berlin|~
SELECT set_config('work_mem', '64MB', false);
= 64MB
SHOW work_mem;
= 64MB
+ SHOW
RESET TimeZone;
+ RESET
SELECT n.nspname, c.relname, pg_catalog.pg_get_userbyid(c.relowner) FROM pg_catalog.pg_class c LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r','p','') AND n.nspname <> 'pg_catalog' AND n.nspname !~ '^pg_toast' AND n.nspname <> 'information_schema' AND pg_catalog.pg_table_is_visible(c.oid);
= public|copy_t|postgres
= public|group_fast|postgres
= public|group_sparse|postgres
= public|join_fast_a|postgres
= public|join_fast_b|postgres
= public|m|postgres
= public|oc|postgres
= public|op|postgres
= public|pu|postgres
= public|t|postgres
= public|users|postgres
SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), (SELECT pg_catalog.pg_get_expr(d.adbin, d.adrelid, true) FROM pg_catalog.pg_attrdef d WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.atthasdef), a.attnotnull FROM pg_catalog.pg_attribute a WHERE a.attrelid = (SELECT oid FROM pg_catalog.pg_class WHERE relname = 'users' AND relkind = 'r') AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum;
= id|integer|~|t
= email|text|~|t
= age|integer|18|f
= note|text|~|f
SELECT column_name, data_type, is_nullable, column_default FROM information_schema.columns WHERE table_name = 'users' ORDER BY ordinal_position;
= id|integer|NO|~
= email|text|NO|~
= age|integer|YES|18
= note|text|YES|~
DROP INDEX idx_users_email;
+ DROP INDEX
SELECT indexname FROM pg_indexes WHERE tablename = 'users';
= users_pkey
ALTER TABLE users DROP COLUMN note;
+ ALTER TABLE
ALTER TABLE users RENAME COLUMN email TO mail;
+ ALTER TABLE
ALTER TABLE users RENAME TO members;
+ ALTER TABLE
SELECT id, mail, age FROM members;
= 1|a@b.c|25

-- pg compat regex dollar quotes sql features joins s
rollback;
+ ROLLBACK
drop table if exists l_copy;
+ DROP TABLE
drop table if exists l_tbl;
+ DROP TABLE
drop table if exists r_tbl;
+ DROP TABLE
SELECT 'pg_toast_1' ~ '^pg_toast', 'PG_TOAST' ~* '^pg_toast', 'public' !~ '^pg_toast', 'abc123' ~ '^[a-z]+[0-9]{2,4}$', 'foo' OPERATOR(pg_catalog.~) '^(foo|bar)$' COLLATE pg_catalog.default;
= t|t|t|t|t
SELECT ARRAY_TO_STRING(ARRAY['x', 'y', 'z'], '|'), 'b' = ANY(ARRAY['a', 'b', 'c']);
= x\|y\|z|t
VALUES (1, 'a'), (2, 'b');
= 1|a
= 2|b
CREATE TABLE l_tbl (id INT PRIMARY KEY, grp INT, name TEXT, flag BOOL);
+ CREATE TABLE
CREATE TABLE r_tbl (id INT PRIMARY KEY, note TEXT);
+ CREATE TABLE
INSERT INTO l_tbl VALUES (1, 1, 'a', true), (2, 1, 'b', false), (3, 2, 'c', true);
+ INSERT 0 3
CREATE TABLE l_copy (id INT PRIMARY KEY, grp INT, name TEXT, flag BOOL);
+ CREATE TABLE
INSERT INTO l_copy SELECT id, grp, name, flag FROM l_tbl WHERE id <= 2;
+ INSERT 0 2
INSERT INTO r_tbl VALUES (2, 'two'), (4, 'four');
+ INSERT 0 2
SELECT l.id, r.id FROM l_tbl l FULL OUTER JOIN r_tbl r ON l.id = r.id;
= 1|~
= 2|2
= 3|~
= ~|4
SELECT id FROM l_tbl l WHERE EXISTS (SELECT 1 FROM r_tbl r WHERE r.id = l.id);
= 2
SELECT id FROM l_tbl l WHERE NOT EXISTS (SELECT 1 FROM r_tbl r WHERE r.id = l.id) ORDER BY id;
= 1
= 3
SELECT DISTINCT ON (grp) grp, id FROM l_tbl ORDER BY grp, id DESC;
= 1|2
= 2|3
SELECT id FROM l_tbl INTERSECT SELECT id FROM r_tbl;
= 2
SELECT id FROM l_tbl EXCEPT SELECT id FROM r_tbl ORDER BY id;
= 1
= 3
SELECT id FROM l_tbl ORDER BY id FETCH FIRST 2 ROWS ONLY FOR UPDATE;
= 1
= 2
SELECT STRING_AGG(name, ','), BOOL_AND(flag), EVERY(flag), BOOL_OR(flag), ARRAY_AGG(id) FROM l_tbl WHERE grp = 1;
= a,b|f|f|t|{1,2}

-- plan cache typed templates negative minimum and st
rollback;
+ ROLLBACK
drop table if exists t;
+ DROP TABLE
drop table if exists typed;
+ DROP TABLE
CREATE TABLE typed (id INT PRIMARY KEY, val INT);
+ CREATE TABLE
INSERT INTO typed VALUES (1, 10);
+ INSERT 0 1
SELECT val FROM typed WHERE id = 1;
= 10
SELECT val FROM typed WHERE id = '1';
= 10
SELECT val FROM typed WHERE id = -9223372036854775808;
CREATE TABLE t (id INT PRIMARY KEY, abalance INT);
+ CREATE TABLE

-- protocol parameters and result columns are typed b
rollback;
+ ROLLBACK
drop table if exists p;
+ DROP TABLE
drop table if exists w;
+ DROP TABLE
CREATE TABLE p (id int PRIMARY KEY, zip text, n numeric(8,2), at timestamptz);
+ CREATE TABLE
CREATE TABLE w (id int, v numeric(10,2), t text);
+ CREATE TABLE
INSERT INTO w SELECT g, g * 0.5, 'row ' || g FROM generate_series(1, 3000) g;
+ INSERT 0 3000
ALTER TABLE w ADD PRIMARY KEY (id);
+ ALTER TABLE
UPDATE w SET v = v + 1 WHERE id % 2 = 0;
+ UPDATE 1500
DELETE FROM w WHERE id > 2990;
+ DELETE 10
INSERT INTO w VALUES (5000, 7, 'zz');
+ INSERT 0 1

-- query joins grouping subqueries set operations and
rollback;
+ ROLLBACK
drop table if exists a;
+ DROP TABLE
drop table if exists b;
+ DROP TABLE
drop table if exists big;
+ DROP TABLE
drop table if exists g;
+ DROP TABLE
CREATE TABLE a (id int PRIMARY KEY, x int, t text, n numeric(8,2));
+ CREATE TABLE
INSERT INTO a SELECT g, CASE WHEN g % 7 = 0 THEN NULL ELSE g % 5 END, 'T' || (g % 4), g * 1.25 FROM generate_series(1, 60) g;
+ INSERT 0 60
CREATE TABLE b (bid int PRIMARY KEY, aid int, y int, s text);
+ CREATE TABLE
INSERT INTO b SELECT g, CASE WHEN g % 9 = 0 THEN NULL ELSE (g * 3) % 80 END, g % 6, 'S' || (g % 3) FROM generate_series(1, 90) g;
+ INSERT 0 90
CREATE TABLE g (id int PRIMARY KEY, x int);
+ CREATE TABLE
INSERT INTO g SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE i % 3000 END FROM generate_series(1, 40000) i;
+ INSERT 0 40000
INSERT INTO a SELECT g, g % 5, 'Z', 0 FROM generate_series(100000, 105000) g;
+ INSERT 0 5001
SELECT count(*), sum(x), min(id), max(id) FROM a WHERE t = 'Z' AND id % 1 = 0;
= 5001|10000|100000|105000
SELECT id FROM a ORDER BY id DESC LIMIT 2;
= 105000
= 104999
SELECT count(*) FROM (SELECT id % 3000 g, count(*) FROM a WHERE id >= 100000 GROUP BY g) q;
= 3000
SELECT a.x, count(*) FROM a JOIN b ON a.x = b.bid WHERE a.id >= 100000 GROUP BY a.x ORDER BY 1;
= 1|1000
= 2|1000
= 3|1000
= 4|1000
SELECT count(*), sum(n), sum(s) FROM (SELECT x, count(*) n, sum(id) s FROM g GROUP BY x) q;
= 3001|40000|800020000
SELECT count(*), sum(id), min(id), max(id) FROM (SELECT id FROM a WHERE id >= 100000 ORDER BY x DESC, id LIMIT 3000) q;
= 3000|307501500|100002|104999
SELECT id FROM a WHERE id >= 100000 ORDER BY id LIMIT 2 OFFSET 4000;
= 104000
= 104001
SELECT id FROM a WHERE id >= 100000 ORDER BY t, x, id LIMIT 2 OFFSET 4000;
= 104998
= 100004
CREATE TABLE big (id int PRIMARY KEY, x int);
+ CREATE TABLE
INSERT INTO big SELECT g, g % 5 FROM generate_series(1, 40000) g;
+ INSERT 0 40000
SELECT big.id, b.y FROM big JOIN b ON big.x = b.bid ORDER BY big.id DESC LIMIT 2;
= 39999|4
= 39998|3
DELETE FROM a WHERE t LIKE 'Z%';
+ DELETE 5001
CREATE INDEX b_aid ON b (aid);
+ CREATE INDEX

-- recovery changed keys column types and partial ind
rollback;
+ ROLLBACK

-- select t and join using
rollback;
+ ROLLBACK
drop table if exists a;
+ DROP TABLE
drop table if exists b;
+ DROP TABLE
create table a(x int, id int); create table b(id int, y int); insert into a values (1, 10), (2, 20); insert into b values (10, 5), (30, 6);
+ CREATE TABLE
+ CREATE TABLE
+ INSERT 0 2
+ INSERT 0 2
select * from a left join b using (id) order by x;
= 10|1|5
= 20|2|~
select b.*, a.x from a join b on b.id = a.id;
= 10|5|1
select * from a join b;
! 42601

-- sql ddl dml constraints on conflict returning alte
rollback;
+ ROLLBACK
drop table if exists users;
+ DROP TABLE
CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, score INT DEFAULT 10, active BOOLEAN DEFAULT true);
+ CREATE TABLE
INSERT INTO users (name, score) VALUES ('alice', 42), ('bob', DEFAULT) RETURNING id, name, score;
= 1|alice|42
= 2|bob|10
+ INSERT 0 2
INSERT INTO users (name) VALUES (NULL);
! 23502
INSERT INTO users (id, name) VALUES (1, 'mallory');
! 23505
INSERT INTO users (id, name, score) VALUES (1, 'alice2', 99) ON CONFLICT (id) DO NOTHING;
+ INSERT 0 0
SELECT score FROM users WHERE id = 1;
= 42
INSERT INTO users (id, name, score) VALUES (1, 'alice2', 99) ON CONFLICT (id) DO UPDATE SET score = 99;
+ INSERT 0 1
SELECT score FROM users WHERE id = 1;
= 99
ALTER TABLE users ADD COLUMN tag TEXT DEFAULT 'std';
+ ALTER TABLE
SELECT tag FROM users WHERE id = 2;
= std
UPDATE users SET score = score + 5 WHERE id = 2;
+ UPDATE 1
SELECT score FROM users WHERE id = 2;
= 15
DELETE FROM users WHERE id = 1;
+ DELETE 1
SELECT COUNT(*) FROM users;
= 1
TRUNCATE TABLE users;
+ TRUNCATE TABLE
SELECT COUNT(*) FROM users;
= 0
SELECT name, tag FROM users ORDER BY id;
DROP TABLE users;
+ DROP TABLE

-- sql joins ctes group by having distinct order by u
rollback;
+ ROLLBACK
drop table if exists dept;
+ DROP TABLE
drop table if exists emp;
+ DROP TABLE
CREATE TABLE dept (did INT PRIMARY KEY, dname TEXT);
+ CREATE TABLE
CREATE TABLE emp (eid INT PRIMARY KEY, did INT, name TEXT, sal INT);
+ CREATE TABLE
INSERT INTO dept VALUES (1, 'eng'), (2, 'sales'), (3, 'empty');
+ INSERT 0 3
INSERT INTO emp VALUES (1, 1, 'a', 100), (2, 1, 'b', 200), (3, 2, 'c', 150), (4, 1, 'd', NULL);
+ INSERT 0 4
SELECT d.dname, COUNT(*), SUM(e.sal) FROM dept d INNER JOIN emp e ON d.did = e.did GROUP BY d.dname HAVING COUNT(*) >= 2;
= eng|3|300
SELECT d.dname FROM dept d LEFT JOIN emp e ON d.did = e.did ORDER BY d.dname;
= empty
= eng
= eng
= eng
= sales
WITH high AS (SELECT eid, sal FROM emp WHERE sal BETWEEN 100 AND 200) SELECT COUNT(*), SUM(sal) FROM high WHERE eid IN (1, 2, 3);
= 3|450
SELECT did FROM emp UNION SELECT did FROM dept ORDER BY 1;
= 1
= 2
= 3
SELECT did FROM emp UNION ALL SELECT did FROM dept;
= 1
= 1
= 1
= 1
= 2
= 2
= 3
SELECT COUNT(*), COUNT(sal), SUM(sal), MIN(sal), MAX(sal) FROM emp WHERE did = 1;
= 3|2|300|100|200

-- sql olap aggregates grouping joins and collision s
rollback;
+ ROLLBACK
drop table if exists empty_agg;
+ DROP TABLE
drop table if exists mixed;
+ DROP TABLE
drop table if exists olap;
+ DROP TABLE
CREATE TABLE olap (aid INT, bid INT, val INT, f FLOAT8);
+ CREATE TABLE
INSERT INTO olap VALUES (1, 1, 10, 1.0e308), (2, 1, NULL, -1.0e308), (3, NULL, 30, 1.0), (4, 2, 40, NULL), (5, NULL, NULL, NULL);
+ INSERT 0 5
SELECT COUNT(NULL), COUNT(*), COUNT(val) FROM olap;
= 0|5|3
CREATE TABLE empty_agg (v INT);
+ CREATE TABLE
SELECT SUM(v), AVG(v), MIN(v), MAX(v), COUNT(*) FROM empty_agg;
= ~|~|~|~|0
SELECT AVG(val) FROM olap WHERE aid BETWEEN 2 AND 4;
= 35.0000000000000000
SELECT SUM(val), COUNT(*) FROM olap WHERE aid BETWEEN 2 AND 4;
= 70|3
SELECT bid, COUNT(*) FROM olap GROUP BY bid ORDER BY bid;
= 1|2
= 2|1
= ~|2
SELECT bid, COUNT(*) FROM olap GROUP BY bid ORDER BY bid DESC;
= ~|2
= 2|1
= 1|2
SELECT COUNT(*) FROM olap a INNER JOIN olap b ON a.bid = b.bid;
= 5
SELECT COUNT(*) FROM olap a INNER JOIN olap b ON b.bid = a.bid;
= 5
SELECT COUNT(*) FROM olap WHERE NOT (NULL);
= 0
CREATE TABLE mixed (id INT, label TEXT);
+ CREATE TABLE
INSERT INTO mixed VALUES (1, '1'), (2, '1'), (3, 'a'), (4, 'b');
+ INSERT 0 4
SELECT DISTINCT label FROM mixed;
= 1
= a
= b
SELECT MIN(f), MAX(f) FROM olap;
= -1e+308|1e+308

-- storage overwritten text does not pile up and shar
rollback;
+ ROLLBACK
drop table if exists att;
+ DROP TABLE
drop table if exists req;
+ DROP TABLE
CREATE TABLE att (id varchar(36) PRIMARY KEY, job varchar(4), th varchar(3), st jsonb, tags text[]);
+ CREATE TABLE
CREATE UNIQUE INDEX att_job ON att (job);
+ CREATE INDEX
INSERT INTO att VALUES ('a', 'j1', 'x', '{"bb":1, "a":[1,2]}', '{p,q}'), ('b', 'j2', 'y', 'null', NULL);
+ INSERT 0 2
CREATE TABLE req (id varchar(9) PRIMARY KEY, e varchar(9), status varchar(16), gone int);
+ CREATE TABLE
CREATE UNIQUE INDEX req_open ON req (e) WHERE status IN ('pending', 'approved');
+ CREATE INDEX
INSERT INTO req VALUES ('r1', 'e', 'pending'), ('r2', 'e', 'denied'), ('r3', 'e', 'denied');
+ INSERT 0 3
ALTER TABLE att DROP CONSTRAINT att_pkey;
+ ALTER TABLE
ALTER TABLE att ADD CONSTRAINT att_pkey PRIMARY KEY USING INDEX att_job;
+ ALTER TABLE
ALTER TABLE att ALTER COLUMN th SET DATA TYPE varchar(20) USING th::varchar(20);
+ ALTER TABLE
INSERT INTO att VALUES ('a', 'j3', 'a longer text', '[]', '{}');
+ INSERT 0 1
ALTER TABLE req DROP COLUMN gone;
+ ALTER TABLE
SELECT id, job, th FROM att ORDER BY job;
= a|j1|x
= b|j2|y
= a|j3|a longer text
INSERT INTO att VALUES ('z', 'j1', 'x');
! 23505
INSERT INTO att VALUES ('z', NULL, 'x');
! 23502
INSERT INTO att VALUES ('z', 'j9', 'longer than twenty characters');
! 22001
SELECT job FROM att WHERE st = '{"a":[1, 2],"bb":1}';
= j1
INSERT INTO req VALUES ('r4', 'e', 'approved');
! 23505
UPDATE req SET status = 'approved' WHERE id = 'r2';
! 23505

-- transactions commit of a failed block rolls back a
rollback;
+ ROLLBACK
drop table if exists cf;
+ DROP TABLE
CREATE TABLE cf (id int primary key);
+ CREATE TABLE
BEGIN;
+ BEGIN
INSERT INTO cf VALUES (1);
+ INSERT 0 1
INSERT INTO cf VALUES (1);
! 23505
SELECT 1;
! 25P02
COMMIT;
+ ROLLBACK
SELECT count(*) FROM cf;
= 0

-- writes keys statement atomicity savepoints subquer
rollback;
+ ROLLBACK
drop table if exists d;
+ DROP TABLE
drop table if exists p;
+ DROP TABLE
drop table if exists r;
+ DROP TABLE
drop table if exists s;
+ DROP TABLE
CREATE TABLE p (a int, b int, t text, UNIQUE (b, t), PRIMARY KEY (a, b));
+ CREATE TABLE
INSERT INTO p SELECT g, g % 3, 'x' || g FROM generate_series(1, 100) AS s(g);
+ INSERT 0 100
SELECT count(*) FROM p;
= 100
INSERT INTO p VALUES (200, 0, 'n'), (1, 1, 'dup');
! 23505
UPDATE p SET a = 7, b = 1;
! 23505
SELECT count(*) FROM p WHERE a = 200 OR a = 7;
= 1
DELETE FROM p WHERE a IN (SELECT a FROM p WHERE a > 90);
+ DELETE 10
DELETE FROM p WHERE a NOT IN (SELECT a FROM p WHERE a <= 50);
+ DELETE 40
SELECT count(*) FROM p;
= 50
UPDATE p SET t = (SELECT max(a) FROM p)::text WHERE a = 1;
+ UPDATE 1
SELECT t FROM p WHERE a = 1;
= 50
CREATE TABLE s (id int PRIMARY KEY, v int UNIQUE);
+ CREATE TABLE
INSERT INTO s VALUES (1, 10), (2, 20);
+ INSERT 0 2
BEGIN;
+ BEGIN
UPDATE s SET v = 11 WHERE id = 1;
+ UPDATE 1
SAVEPOINT x;
+ SAVEPOINT
UPDATE s SET v = 12 WHERE id = 1;
+ UPDATE 1
DELETE FROM s WHERE id = 2;
+ DELETE 1
INSERT INTO s VALUES (2, 99);
+ INSERT 0 1
ROLLBACK TO x;
+ ROLLBACK
COMMIT;
+ COMMIT
SELECT v FROM s WHERE id = 1 UNION ALL SELECT v FROM s WHERE id = 2;
= 11
= 20
UPDATE s SET id = 5 WHERE id = 2;
+ UPDATE 1
SELECT * FROM s WHERE id = 2;
SELECT id FROM s WHERE v = 20;
= 5
INSERT INTO s VALUES (5, 1) ON CONFLICT (id) DO UPDATE SET v = s.v + excluded.v;
+ INSERT 0 1
SELECT v FROM s WHERE id = 5;
= 21
CREATE TABLE d (id serial PRIMARY KEY, at timestamptz DEFAULT now(), until timestamptz DEFAULT now() + '7 days'::interval, u uuid DEFAULT gen_random_uuid(), n numeric(6,2) DEFAULT 1.5, e text DEFAULT E'a\tb');
+ CREATE TABLE
INSERT INTO d DEFAULT VALUES;
+ INSERT 0 1
INSERT INTO d (n) VALUES (2.005), (12345678.1 - 12345678);
+ INSERT 0 2
SELECT count(DISTINCT u), count(DISTINCT at), sum(n) FROM d WHERE until > at AND e = E'a	b';
= 3|2|3.61
CREATE TABLE r (id int, n numeric(8,3), d date, t timestamptz, s text);
+ CREATE TABLE
CREATE UNIQUE INDEX r_id ON r (id);
+ CREATE INDEX
INSERT INTO r SELECT g, g * 1.5, date '2024-01-01' + g, now(), 's' || g FROM generate_series(1, 300) g;
+ INSERT 0 300
DELETE FROM r WHERE id <= 150;
+ DELETE 150
UPDATE r SET s = 'changed' WHERE id BETWEEN 200 AND 210;
+ UPDATE 11
DELETE FROM r WHERE id = 299;
+ DELETE 1
BEGIN;
+ BEGIN
INSERT INTO r (id) VALUES (900), (901);
+ INSERT 0 2
ROLLBACK;
+ ROLLBACK
INSERT INTO r (id, s) VALUES (1000, 'last');
+ INSERT 0 1
INSERT INTO r (id) VALUES (205);
! 23505
