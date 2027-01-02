-- Mistakes that must not go through silently: a condition that is none, values of the wrong type, and settings that do not exist.
CREATE TABLE m (id int PRIMARY KEY, name varchar(10), ok boolean, d date);
+ CREATE TABLE
INSERT INTO m VALUES (1, 'a', true, '2024-01-01'), (2, 'b', false, NULL);
+ INSERT 0 2
DELETE FROM m WHERE id;
! 42804
UPDATE m SET name = 'x' WHERE name;
! 42804
SELECT * FROM m WHERE id OR ok;
! 42804
SELECT * FROM m WHERE NOT id;
! 42804
SELECT * FROM m a JOIN m b ON a.id;
! 42804
SELECT count(*) FROM m HAVING count(*);
! 42804
SELECT count(*) FILTER (WHERE id) FROM m;
! 42804
SELECT CASE WHEN id THEN 1 END FROM m;
! 42804
SELECT 1 WHERE 'maybe';
! 22P02
SELECT id FROM m WHERE 'true' AND ok ORDER BY id;
= 1
SELECT id FROM m WHERE ok ORDER BY id;
= 1
SELECT id FROM m WHERE NULL;
DELETE FROM m WHERE EXISTS (SELECT 1 FROM m WHERE id > 5);
+ DELETE 0
SELECT count(*) FROM m;
= 2
SELECT id FROM m WHERE id IN (1, 'x');
! 22P02
SELECT id FROM m WHERE id IN ('1', '2') ORDER BY id;
= 1
= 2
SELECT id FROM m WHERE id BETWEEN '1' AND 'z';
! 22P02
SELECT id FROM m WHERE id IN (SELECT name FROM m);
! 42883
SELECT id FROM m WHERE id = name;
! 42883
SELECT id FROM m WHERE name = 5;
! 42883
SELECT id FROM m WHERE d = 5;
! 42883
SELECT a.id FROM m a JOIN m b ON a.id = b.name;
! 42883
SELECT id FROM m WHERE id IN (SELECT id, name FROM m);
! 42601
SELECT (SELECT 1, 2);
! 42601
SELECT (SELECT id FROM m WHERE id = 7);
= ~
SELECT ARRAY[1, 'x'];
! 22P02
SELECT ARRAY[1, '2'];
= {1,2}
SELECT nullif(1, 'x');
! 22P02
SELECT coalesce(id, 'x') FROM m;
! 22P02
SELECT DISTINCT id FROM m ORDER BY name;
! 42P10
SELECT DISTINCT id, name FROM m ORDER BY name, id;
= 1|a
= 2|b
SELECT DISTINCT upper(name) FROM m ORDER BY upper(name) DESC;
= B
= A
SELECT * FROM generate_series(1, 2) AS g (a, b);
! 42P10
SELECT 1::numeric(0), 2;
! 22023
CREATE TABLE bad (a varchar(0));
! 22023
CREATE TABLE bad (a numeric(1001));
! 22023
CREATE TABLE bad (a numeric(5, 2, 1));
! 22023
CREATE TABLE bad (a date(3));
! 42601
SELECT 1::float(54);
! 22023
VACUUM nothing;
! 42P01
ANALYZE nothing;
! 42P01
ANALYZE m (id);
+ ANALYZE
SET nothing = 1;
! 42704
SHOW nothing;
! 42704
RESET nothing;
! 42704
SET work_mem = 'much';
! 22023
SET work_mem = '1MB';
+ SET
SHOW work_mem;
= 1MB
+ SHOW
SET work_mem = 1;
! 22023
SET statement_timeout = '90s';
+ SET
SHOW statement_timeout;
= 90s
+ SHOW
RESET statement_timeout;
+ RESET
SET enable_seqscan = maybe;
! 22023
SET enable_seqscan = no;
+ SET
SHOW enable_seqscan;
= off
+ SHOW
SET block_size = 1;
! 55P02
SET max_connections = 1;
! 55P02
SET client_min_messages = loud;
! 22023
SET my.thing = 'x';
+ SET
SHOW my.thing;
= x
+ SHOW
SET synchronous_commit = sometimes;
! 22023
SET synchronous_commit = local;
+ SET
SHOW synchronous_commit;
= local
+ SHOW
RESET synchronous_commit;
+ RESET
BEGIN;
+ BEGIN
SET transaction_isolation = 'repeatable read';
+ SET
SHOW transaction_isolation;
= repeatable read
+ SHOW
SET transaction_read_only = on;
+ SET
DELETE FROM m;
! 25006
ROLLBACK;
+ ROLLBACK
SHOW transaction_isolation;
= read committed
+ SHOW
DROP TABLE m;
+ DROP TABLE
