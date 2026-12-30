# bloodpg

Pure Blood PostgreSQL 17.2 wire-compatible database server (zero C).

## Build

```sh
BLOOD_CPU=native blood build --opt z --lto full -o ./bloodpg
```

## Run

```sh
./bloodpg --host 127.0.0.1 --port 5433 --data ./pgdata --sync on
```

Options:
- `--data DIR` — Data directory for durable WAL and checkpoints (default: memory)
- `--host IP` — Listen IPv4 address (default: `127.0.0.1`)
- `--port PORT` / `-p PORT` — Listen TCP port (default: `5433`)
- `--sync on|off` — Default `synchronous_commit` mode (default: `on`)
- `--exec SQL` / `-c SQL` — Run SQL statement(s) and exit
- `--dump FILE|-` — Write a PostgreSQL SQL dump to `FILE` or stdout (`-`)
- `--load FILE` — Load a PostgreSQL SQL dump into `--data DIR`
- `--export OUT` — Write `schema.json` and one COPY file per table to directory `OUT`
- `--check` — List values that occur more than once in a unique index and exit (status 3 if there are any)
- `--version` / `-V` — Print version and exit
- `--help` / `-h` — Show help and exit

A data directory can only be used by one bloodpg process at a time (`bloodpg.lock`).

## Switch between PostgreSQL and bloodpg

[`scripts/pg_switch.py`](scripts/pg_switch.py) moves a database in either direction. It needs Python 3.8+ and the
PostgreSQL client tools (`psql`, `pg_dump`, `pg_restore`). Stop the application and the bloodpg server first
(`psql -p 5433 -c shutdown`).

```sh
# PostgreSQL -> bloodpg
./scripts/pg_switch.py to-bloodpg --pg "postgresql://user@host:5432/mydb" --data ./pgdata

# bloodpg -> PostgreSQL (the original database, or an empty one)
./scripts/pg_switch.py to-pg --pg "postgresql://user@host:5432/mydb" --data ./pgdata

# compare both sides without changing anything
./scripts/pg_switch.py verify --pg "postgresql://user@host:5432/mydb" --data ./pgdata
```

What it guarantees:

- Every row of every table is compared before anything is switched. A difference stops the switch.
- `to-bloodpg` does not change PostgreSQL. It loads into a new directory and renames it into place at the end;
  an existing directory is kept as `*.bak-<time>`. A full `pg_dump` archive is stored next to it.
- `to-pg` replaces only rows, inside one transaction that is checked before `COMMIT`. Views, functions, triggers,
  foreign keys, checks and grants stay as they are. If a row violates a constraint, PostgreSQL rolls back completely.
- `to-pg` refuses if PostgreSQL was modified after the switch (`--overwrite-changed` overrides this, after a backup).
- Tables and columns created on bloodpg are created in PostgreSQL too. Columns dropped on bloodpg need `--drop-columns`.

While a database runs on bloodpg, `CHECK` and `FOREIGN KEY` constraints, expression unique indexes, triggers,
views and functions are not active. `to-bloodpg` lists them. PostgreSQL checks all rows against them on the way back.

`to-bloodpg` refuses databases it cannot hold completely: partitioned or foreign tables, table inheritance, generated
columns, tables outside schema `public`, large objects, and sequences that are shared or do not count in steps of one.

## Durability and memory

- A commit is confirmed, and becomes visible to others, once its WAL is on disk (`--sync on`). Row locks are released
  before that, so sessions that change the same rows share one `fsync`.
- Every statement reads one snapshot. Old row versions are released when no session can see them any more.
- Checkpoints run in the background when the WAL exceeds 128 MB (or the size of the last checkpoint), and at shutdown.
- The WAL file is filled with zeros a little ahead of the records, so that a commit does not change its size: one disk
  access instead of three. Recovery and a clean shutdown cut the rest off.
- If the WAL cannot be written, nothing more is confirmed and the server has to be restarted.
- `psql -c shutdown` lets running statements finish (up to 3 s) and disconnects idle clients.
- Data directories of earlier versions are converted at the first checkpoint; older builds cannot read them afterwards.

## Indexes

`CREATE INDEX` and keys over several columns keep their order. They serve equal values in the first columns followed by
a range, `IN` lists, `IS NULL`, and `ORDER BY … LIMIT` in both directions, also below a join. An entry takes about 8 bytes
for one column and 12 for two. Texts are ordered by their first four bytes in an index and compared in full afterwards.
Columns stored in order, such as serial keys, need no index for ranges, `MIN`, `MAX` and `ORDER BY … LIMIT`.

A partial index (`CREATE UNIQUE INDEX … WHERE …`) keeps an entry for every row; its condition decides which rows have to be unique.

### Duplicates in unique indexes

Versions before #9 did not check a unique index on an integer column when `UPDATE t SET col = … WHERE id = …` was
repeated. Stop the server and run `./bloodpg --data ./pgdata --check` once on databases written by them. It prints every
such value and changes nothing: which row is right only you can tell. Give one of the rows another value or delete it.

## Locks, JSON and arrays

- `pg_advisory_xact_lock` and `pg_try_advisory_xact_lock` hold until the transaction ends, also after `ROLLBACK TO SAVEPOINT`.
  Session-level and shared advisory locks are refused. Waiting ends after 60 s with error `55P03`.
- `SELECT … FOR UPDATE` locks the rows of a single table. Joins, `NOWAIT` and `SKIP LOCKED` are refused. `FOR SHARE` locks like
  `FOR UPDATE`. With `LIMIT`, all rows that meet the condition are locked.
- `jsonb` is stored in PostgreSQL's canonical form, so equal values compare equal. `->`, `->>` and `jsonb_typeof` work;
  `||`, `@>` and paths on `jsonb` are refused.
- Text arrays: `||`, `@>`, `<@`, `= ANY`. `hashtext` and `hashtextextended` give the same numbers as PostgreSQL.
- `LATERAL` subqueries, `UPDATE … FROM`, `DROP CONSTRAINT` of a primary key, `ADD CONSTRAINT … USING INDEX`, and
  `ALTER COLUMN … TYPE` where a text column gets more room.

## Clients

Simple and extended protocol, prepared statements with text or binary parameters, arrays as parameters, cursors through
row-limited execution, up to 1000 connections. Tested with `psql`, `pgbench`, node-postgres and postgres.js. There is no
TLS, no password check and no query cancellation: listen on trusted interfaces only.

## Differences from PostgreSQL

- DDL takes effect immediately. `DROP TABLE` and `DROP COLUMN` on tables with rows are refused inside a transaction block.
- A function bloodpg does not know is an error (`42883`), except for `pg_…` catalog helpers, which give NULL.
- Types without native support (enums, arrays, `json`, `time`, `interval`, ...) are stored as text exactly as written.
- `COPY` supports the text format only.
- Text sorts by bytes (collation `C`). `WITH RECURSIVE`, window functions, `DELETE … USING` and `ORDER BY` inside an
  aggregate are not supported.
- An index can hold up to 67 million rows per shard, about 4 billion rows per table.

## Test & Check

```sh
blood check --all-errors
blood test --show-output
./bench/check.py race ./bloodpg    # readers against writers
./bench/check.py crash ./bloodpg   # confirmed commits survive a crash, also during a checkpoint
./bench/compare.py 5432 5433       # same results as a running PostgreSQL, times side by side
lean lean/Efficiency.lean          # Lean 4.37, no libraries needed
```

[`lean/Efficiency.lean`](lean/Efficiency.lean) holds the cost models behind the tuning constants: threads per query,
when to flush the WAL and how far to write ahead, layout and size of indexes, reading in order, checkpoint distance and grouping. Bounds
are proved, predictions are computed from measured inputs. Change a constant there first.

## Benchmark

See [`bench/run_bench.sh`](bench/run_bench.sh) for the `pgbench` + OLAP + ACID verification harness.
