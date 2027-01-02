# bloodpg in Rust

A PostgreSQL 17 compatible server that keeps everything in memory and everything that it confirms on the disk. It is the
[Blood version](../README.md) written again in safe Rust, with the same protocol, options and data directory, and with what
was missing there for running in production: constraints, transactional migrations, functions and triggers, TLS, standbys,
metrics.

```sh
cargo build --release                      # Rust 1.101 (rust-toolchain.toml), a C compiler and make
./target/release/bloodpg --port 5433 --data ./pgdata
```

`bloodpg --help` lists all options. Installing, users, backups with point-in-time recovery, and moving a database over from
PostgreSQL and back work as in the [README of the Blood version](../README.md#production); what follows is what is different
or new. [`deploy/`](deploy) has a systemd unit and alerts for Prometheus, and `docker build -t bloodpg rust` makes an image.

## What works

Checked against PostgreSQL 17.2, statement by statement, and with the test programs of SQLAlchemy, Django, Sequelize, TypeORM,
Drizzle, Knex, Kysely and postgres.js. `psql` with its `\d` commands and `pg_dump` work as they are; a dump goes to PostgreSQL
and back without a difference.

- **Definitions**: schemas with a `search_path`, `CHECK`, `FOREIGN KEY` with all actions and deferrable, generated and identity
  columns, enums, domains, views, materialized views, sequences, comments, temporary tables, partial indexes and indexes over
  expressions. All of it is transactional: a migration that fails leaves nothing behind, and others read on while it runs. What
  is renamed is renamed everywhere.
- **Queries**: CTEs with `RECURSIVE` and with changes inside, window functions, `GROUPING SETS`, `LATERAL`, set-returning functions,
  `FILTER`, `DISTINCT ON`, `FOR UPDATE` with `SKIP LOCKED` and `NOWAIT`, arrays, intervals, `json` and `jsonb`, regular expressions.
- **Functions**: SQL and PL/pgSQL, procedures that commit, `DO`, triggers with transition tables.
- **Sessions**: time zones, cursors, `PREPARE`, `LISTEN`/`NOTIFY`, advisory locks, all timeouts of PostgreSQL 17, `COPY` with every
  option of text and CSV.

Not there: partitions and inheritance, `MERGE`, `INSTEAD OF` triggers, event triggers, rules, row security, `GRANT` and `SET ROLE`
(there are administrators, users, and users who may only read), large objects, full-text search, `jsonpath`, `CREATE AGGREGATE`,
`OPERATOR` and `CAST`, the binary format of `COPY`, two-phase commit, extensions with types of their own, and replication with
PostgreSQL itself. Whatever is missing is refused with `0A000` or a warning, never passed over in silence. Text sorts by bytes
(collation `C`).

## Running it

### Standbys

A standby takes a copy of everything and then repeats every change within milliseconds. It answers queries meanwhile, also during
changes of definitions, and can take over at any time.

```sh
bloodpg --data /srv/a --port 5433 --host 0.0.0.0 --password-file users --admin boss --tls-cert crt --tls-key key
bloodpg --data /srv/b --port 5433 --host 0.0.0.0 --password-file users --admin boss \
        --follow boss@db1.example:5433 --follow-password-file boss.password --follow-ca ca.crt
psql -h db2.example -p 5433 -U boss postgres -c 'select pg_promote()'           # db1 is gone: db2 goes on
```

- `--follow-ca` encrypts the connection and checks the certificate, which can also be that of the server itself. Without it the
  changes cross the network as they are.
- **Without loss**: with `--wait-for-standby 10` on the first server, a commit is confirmed once it is on the disk of a standby as well.
  If none answers for 10 seconds, the server goes on alone, says so in the log and in `bloodpg_standby_missing`, and waits again as
  soon as a standby has caught up. `0` waits for as long as it takes.
- `pg_stat_replication`, `pg_stat_wal_receiver`, `pg_last_wal_replay_lsn()` and the setting `in_hot_standby` work as in PostgreSQL, so
  `target_session_attrs=read-write` and `standby` lead clients to the right server.
- After an interruption a standby goes on where it was; its changes are kept for ten minutes. Later it gets a new copy by itself and
  answers queries until that is there.
- A promoted server never follows again by accident, whatever its options say. The old one comes back with an empty data directory and
  `--follow`. bloodpg does not decide by itself when to take over: make sure that the old server is really down first.
- A long query on a standby keeps old versions of rows on the first server, as if it ran there.

### Watching it

`--metrics 9187` serves Prometheus at `http://127.0.0.1:9187/metrics`, and for load balancers `/healthz`, `/ready`, `/primary` (may be
written to) and `/standby`. [`deploy/alerts.yml`](deploy/alerts.yml) has alerts for what matters. `pg_stat_statements` is always on: the
cost of every kind of statement, without its constants. `--log-slow 500` logs statements from 500 ms on.

### When something goes wrong

- **A bug ends a statement, not the server.** Overflows, indexes out of range and failed assertions become error `XX000` for the
  one client; the transaction is rolled back. Only an error at the very moment in which shared data is being changed ends the
  process. The next start then repeats the WAL and finds everything that was confirmed, and nothing half done.
- **A full disk stops changes, not the server.** Commits wait, new changes fail with `53100`, reading goes on. As soon as there is room,
  everything continues without a restart, and nothing is lost.
- If the disk reports that something already written may be lost (a failed `fsync`), no change is accepted until the next start.
- **A definition that does not fit any more keeps nothing from starting.** Should a table name a function that is gone, as older versions
  allowed, it can be read and the log says why. It can be changed again once the function is back or the constraint is dropped.

### On the same machine

`--socket-dir /run/bloodpg` adds a Unix socket, which is about twice as fast as TCP for short statements.

## What is safer than in the Blood version

- **No `unsafe`.** The crate forbids it, as well as `unwrap`, `expect` and `panic!` outside of tests.
- **TLS of its own**: `--tls-cert`, `--tls-key` and `--require-tls`, versions 1.2 and 1.3 with post-quantum key exchange, from
  [rustls](https://github.com/rustls/rustls). `SIGHUP` reads certificate and key again. Logins can be tied to the certificate
  (`channel_binding=require`).
- **Reviewed cryptography**: HMAC, PBKDF2, SHA-2 and random numbers come from AWS-LC, and passwords are compared in constant time.
- **Hash tables and indexes are keyed** with random numbers, so that nobody can choose values that all end up in the same place.
  With the public hash of the Blood version, 20,000 such texts take half a minute to go into a unique index. Here they take 0.04
  seconds, like any others.
- Conditions have to be conditions: `DELETE FROM t WHERE id` is an error and not the end of all rows.
- Six dependencies, pinned to exact versions, without an open [RustSec](https://rustsec.org) advisory on 2027-01-02.

## What is faster

| | PostgreSQL 17.2 | Blood version | this version |
|---|---|---|---|
| 84 statements on 300,000 rows, sum of the fastest runs | 5,600 ms | 2,270 ms | 670 ms |
| CPU time for one run of each | | 17.0 s | 3.6 s |
| `pgbench -S` with 1 / 32 / 128 clients, in transactions per second | 3,300 / 94,000 / 147,000 | 6,400 / 187,000 / 351,000 | 6,400 / 220,000 / 376,000 |
| `pgbench -N` with 64 clients, every commit on the disk | 4,500 | 6,700 | 7,300 |
| `COPY` of 1.5 million rows into a table with a key and two indexes | 12.6 s | 11.9 s | 5.2 s |
| an index on two of their columns | 3.4 s | 3.1 s | 0.09 s |
| `INSERT .. SELECT` of all of them | 10.8 s | 5.1 s | 2.2 s |
| start with them, after a clean end and after `kill -9` | | 3.6 and 5.5 s | 0.4 and 0.7 s |
| memory for them, with two indexes | | 203 MB | 187 MB |

Measured on 2027-01-02 on a virtual machine with 56 threads of a Xeon E5-2680 v4 that had other work to do at the same time, with the
servers taking turns, and PostgreSQL with 2 GB of shared buffers. Of the 84 statements, two with a subquery for every row take longer than in PostgreSQL (25 instead of 11 ms),
and a join whose first rows are hard to find (5 instead of 4 ms).

Adding up and grouping read whole columns and calculate block by block (`columnar.rs`, `calc.rs`), and the threads put the groups
together as they found them: at the same time, each of them a share (`groups.rs`). Many new rows go into their indexes in the order of
the keys (`bulk.rs`), and whoever writes a batch of commits to the disk confirms all of them at once (`wal.rs`). A subquery that
depends on the row becomes a table to look things up in once it has run for long enough (`select.rs`).

## Differences

From the Blood version:

- Both can use a data directory in turns, as long as it has nothing that only this version knows: then the Blood version refuses it. After
  `kill -9` it can also refuse one in whose WAL several definitions changed in one transaction. Start and stop this version once, and it
  can read the directory again.
- `REPEATABLE READ` no longer loses a row whose key was deleted and inserted again, and a unique index sees changes that are still open.
- `sum(bigint)` has the type `numeric`, as in PostgreSQL.

From PostgreSQL, beside what is missing:

- Everything has to fit into memory. `SERIALIZABLE` transactions that may write run one after the other.
- Inserting an explicit value into a `serial` column moves the sequence on, so that the next one does not collide with it.
- Functions in a `CHECK`, an index or a generated column have to be SQL functions whose body is a single expression.
- A column that a view uses cannot be renamed, nor a value of an enum that a view, condition or index names; drop that first. Views and
  conditions are shown as they were written.
- When two transactions change definitions that depend on each other at the same time, the second one can end with `40001` at its
  `COMMIT` instead of waiting, and has to be repeated.
- `jsonb` compares numbers as they are written, so `1` and `1.0` differ. Arrays have one dimension in most functions.
- `DateStyle` only changes the order of day and month; intervals are shown in the styles `postgres` and `iso_8601`.
- Text functions take numbers without a cast (`length(5)`), where PostgreSQL wants one.

## Tests

```sh
cargo test                                            # units, and 3,000 statements with the answers of PostgreSQL 17
cargo clippy --all-targets
python3 tests/checks.py target/release/bloodpg        # server, standby, fuzz, mutate, alone, follow, leak, race, crash, tools
python3 tests/checks.py target/release/bloodpg --pg 5432 diff state copy     # ... against a running PostgreSQL 17
python3 tests/golden.py 5432                          # ask PostgreSQL again for the answers in tests/sql
```

`mutate` changes the statements of the tests at random, some 10,000 per second, and wants an answer to each of them; `alone` does that
with one session, in which no two transactions can clash. `follow` lets a standby repeat what comes out of that, kills the first
server, and compares both data directories line by line. `standby` and
`crash` kill servers in the middle of their work and look for confirmed commits that are gone. `tools` runs `psql` and sends a
dump from here to PostgreSQL and back.

`cargo build --profile quick` takes a tenth of the time of `--release`. Dependencies are pinned in `Cargo.lock`; look at what
`cargo update` brings before using it.

## Where things are

| | |
|---|---|
| `wire`, `server`, `net`, `auth`, `tls`, `encode`, `params` | connections, logins, messages |
| `lexer`, `parser`, `ast`, `names`, `expand` | from text to a statement with resolved names and types |
| `select`, `from`, `join`, `agg`, `columnar`, `groups`, `calc`, `window`, `sort`, `sink` | queries |
| `table_scan`, `scanplan`, `access`, `btree` | reading a table, by key, index or with all threads |
| `dml`, `bulk`, `copy`, `rules`, `trigger`, `exec`, `session`, `plans` | changes, transactions, and shortcuts for short statements |
| `define`, `ddl`, `objects`, `database`, `schema` | definitions, and the copies in which transactions change them |
| `routine`, `interpret`, `plpgsql` | functions |
| `table`, `shard`, `column`, `txn`, `locks` | rows, their versions, and who sees them |
| `wal`, `persist`, `archive`, `backup`, `dump` | the disk |
| `feed`, `follow`, `repeat`, `history` | standbys |
| `catalog`, `monitor`, `metrics`, `tally`, `settings` | what the server knows about itself |
