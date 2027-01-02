-- Many rows at once: they go in together, and every key, index and message has to be right all the same.
CREATE TABLE b (id int PRIMARY KEY, grp int, name text UNIQUE, note text);
+ CREATE TABLE
CREATE INDEX b_grp ON b (grp, id);
+ CREATE INDEX
CREATE INDEX b_part ON b (note) WHERE grp > 5;
+ CREATE INDEX
INSERT INTO b SELECT g, g % 10, 'n' || g, 'note ' || g % 100 FROM generate_series(1, 5000) g;
+ INSERT 0 5000
SELECT count(*), sum(id), count(DISTINCT grp), min(name), max(name) FROM b;
= 5000|12502500|10|n1|n999
SELECT count(*), min(id), max(id) FROM b WHERE grp = 7;
= 500|7|4997
SELECT id, grp FROM b WHERE name = 'n4321';
= 4321|1
SELECT id FROM b WHERE grp > 5 AND note = 'note 57' ORDER BY id LIMIT 3;
= 57
= 157
= 257
-- A key that is there already, twice in the new rows, or NULL: nothing of it stays.
INSERT INTO b SELECT g, 0, 'x' || g, NULL FROM generate_series(4999, 6000) g;
! 23505
INSERT INTO b SELECT g, 0, 'n' || (g - 1000), NULL FROM generate_series(6000, 6500) g;
! 23505
INSERT INTO b SELECT 7000 + g / 2, 0, 'y' || g, NULL FROM generate_series(1, 600) g;
! 23505
INSERT INTO b SELECT 7000 + g, 0, 'z' || g / 2, NULL FROM generate_series(1, 600) g;
! 23505
INSERT INTO b SELECT nullif(g, 7300), 0, 'w' || g, NULL FROM generate_series(7000, 7600) g;
! 23502
SELECT count(*), max(id) FROM b;
= 5000|5000
INSERT INTO b SELECT 8000 + g, 1, NULL, NULL FROM generate_series(1, 400) g;
+ INSERT 0 400
SELECT count(*) FROM b WHERE name IS NULL;
= 400
INSERT INTO b SELECT g, 2, 'n' || g, 'again' FROM generate_series(4901, 5100) g ON CONFLICT DO NOTHING;
+ INSERT 0 100
SELECT count(*), count(*) FILTER (WHERE note = 'again') FROM b;
= 5500|100
INSERT INTO b SELECT g, 3, 'm' || g, 'changed' FROM generate_series(4901, 5300) g ON CONFLICT (id) DO UPDATE SET note = excluded.note, grp = b.grp + 100;
+ INSERT 0 400
SELECT count(*), count(*) FILTER (WHERE note = 'changed'), count(*) FILTER (WHERE grp > 100) FROM b;
= 5700|400|190
INSERT INTO b SELECT 9000 + g % 200, 1, 'twice' || g, NULL FROM generate_series(1, 300) g ON CONFLICT (id) DO UPDATE SET note = 'x';
! 21000
-- Inside of a transaction, with part of it taken back.
BEGIN;
+ BEGIN
INSERT INTO b SELECT g, 4, 'tx' || g, 'kept' FROM generate_series(10001, 10300) g;
+ INSERT 0 300
SAVEPOINT s;
+ SAVEPOINT
INSERT INTO b SELECT g, 4, 'tx' || g, 'gone' FROM generate_series(10301, 10700) g;
+ INSERT 0 400
DELETE FROM b WHERE id BETWEEN 10001 AND 10100;
+ DELETE 100
SELECT count(*) FROM b WHERE grp = 4 AND id > 10000;
= 600
ROLLBACK TO s;
+ ROLLBACK
SELECT count(*) FROM b WHERE grp = 4 AND id > 10000;
= 300
INSERT INTO b SELECT g, 4, 'tx' || g, 'later' FROM generate_series(10301, 10450) g;
+ INSERT 0 150
COMMIT;
+ COMMIT
SELECT note, count(*), min(id), max(id) FROM b WHERE id > 10000 GROUP BY note ORDER BY note;
= kept|300|10001|10300
= later|150|10301|10450
BEGIN;
+ BEGIN
INSERT INTO b SELECT g, 4, 'never' || g, 'never' FROM generate_series(20001, 20500) g;
+ INSERT 0 500
ROLLBACK;
+ ROLLBACK
SELECT count(*) FROM b WHERE note = 'never' OR id > 20000;
= 0
-- Many rows that change or go.
UPDATE b SET grp = grp + 1000, name = upper(name) WHERE id % 3 = 0;
+ UPDATE 2050
SELECT count(*), sum(grp) FROM b WHERE grp >= 1000;
= 2050|2065203
SELECT id FROM b WHERE name IN ('N3', 'n3', 'N4998', 'n4999') ORDER BY id;
= 3
= 4998
= 4999
DELETE FROM b WHERE id % 7 = 0;
+ DELETE 879
SELECT count(*), sum(id) FROM b;
= 5271|18791071
INSERT INTO b SELECT g, 77, 'r' || g, 'refilled' FROM generate_series(7, 4900, 7) g;
+ INSERT 0 700
SELECT count(*), sum(id) FROM b;
= 5971|20508521
-- Rows that refer to others, and a serial column.
CREATE TABLE c (id serial PRIMARY KEY, b int NOT NULL REFERENCES b ON DELETE CASCADE, d date DEFAULT '2024-05-06', CHECK (b <> 13));
+ CREATE TABLE
INSERT INTO c (b) SELECT id FROM b WHERE id % 5 = 0 AND id < 3000;
+ INSERT 0 599
SELECT count(*), min(id), max(id), max(d) FROM c;
= 599|1|599|2024-05-06
INSERT INTO c (b) SELECT g FROM generate_series(4800, 30000, 100) g;
! 23503
INSERT INTO c (b) SELECT g FROM generate_series(1, 200) g;
! 23514
SELECT count(*) FROM c;
= 599
DELETE FROM b WHERE id < 1000;
+ DELETE 999
SELECT count(*), min(b) FROM c;
= 400|1000
CREATE TABLE plain AS SELECT g AS a, g::text AS t FROM generate_series(1, 3000) g;
+ SELECT 3000
INSERT INTO plain SELECT a + 3000, t || 'x' FROM plain;
+ INSERT 0 3000
ALTER TABLE plain ADD PRIMARY KEY (a);
+ ALTER TABLE
INSERT INTO plain SELECT a + 6000, 'third' FROM plain WHERE a <= 1000;
+ INSERT 0 1000
SELECT count(*), sum(a), count(DISTINCT t) FROM plain;
= 7000|24503500|6001
-- reopen
SELECT count(*), sum(id), count(DISTINCT grp), min(name), max(name), count(note) FROM b;
= 4972|20009021|41|M5106|tx10450|4630
SELECT count(*), min(id), max(id) FROM b WHERE grp = 77;
= 558|1001|4900
SELECT id FROM b WHERE name = 'N4998';
SELECT id FROM b WHERE grp > 5 AND note = 'refilled' ORDER BY id DESC LIMIT 3;
= 4900
= 4893
= 4886
SELECT note, count(*), min(id), max(id) FROM b WHERE id > 10000 GROUP BY note ORDER BY note;
= kept|257|10001|10300
= later|129|10301|10450
SELECT count(*), min(b), max(b) FROM c;
= 400|1000|2995
SELECT count(*), sum(a), count(DISTINCT t) FROM plain;
= 7000|24503500|6001
SELECT t FROM plain WHERE a IN (1, 3001, 6001) ORDER BY a;
= 1
= 1x
= third
INSERT INTO b VALUES (4998, 1, 'other', NULL);
+ INSERT 0 1
INSERT INTO b VALUES (50000, 1, 'N4998', NULL);
+ INSERT 0 1
INSERT INTO b SELECT g, 5, 'after' || g, 'after' FROM generate_series(60001, 60200) g;
+ INSERT 0 200
SELECT count(*), min(id), max(id) FROM b WHERE grp = 5 AND id > 60000;
= 200|60001|60200
DROP TABLE c, b, plain;
+ DROP TABLE
