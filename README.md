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
- `--version` / `-V` — Print version and exit
- `--help` / `-h` — Show help and exit

## Test & Check

```sh
blood check --all-errors
blood test --show-output
```

## Benchmark

See [`bench/run_bench.sh`](bench/run_bench.sh) for the `pgbench` + OLAP + ACID verification harness.
