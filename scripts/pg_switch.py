#!/usr/bin/env python3
"""Switch a database between PostgreSQL and bloodpg, in both directions, without losing data.

  pg_switch.py to-bloodpg --pg CONNINFO --data DIR    PostgreSQL -> bloodpg
  pg_switch.py to-pg      --pg CONNINFO --data DIR    bloodpg -> PostgreSQL
  pg_switch.py verify     --pg CONNINFO --data DIR    compare both sides

CONNINFO is anything psql accepts: "postgresql://user@host:5432/db" or "host=... dbname=...".
Passwords belong in PGPASSWORD or ~/.pgpass.

Guarantees: nothing is switched unless every table matches row by row; the replaced side is
backed up first; the PostgreSQL side changes in one transaction that is checked before COMMIT.
Views, functions, triggers, foreign keys, checks, grants etc. are never dropped from PostgreSQL.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
REF_PG = REPO / "bench/ref-pg/postgresql-17.2.0-x86_64-unknown-linux-gnu/bin"
REF_LIB = REPO / "bench/ref-pg/extra-lib/usr/lib/x86_64-linux-gnu"
ORIGIN = "pg_origin"


class SwitchError(Exception):
    pass


def say(msg):
    print(msg, flush=True)


def ident(name):
    return '"' + name.replace('"', '""') + '"'


def lit(text):
    return "'" + text.replace("'", "''") + "'"


def table(name):
    return "public." + ident(name)


def cols_sql(names):
    return ", ".join(ident(n) for n in names)


class RowHash:
    """Order-independent digest of a set of COPY lines (sum of 128-bit line hashes plus count)."""

    def __init__(self):
        self.total = 0
        self.rows = 0

    def feed(self, stream):
        blake, total, rows = hashlib.blake2b, 0, 0
        for line in stream:
            total += int.from_bytes(blake(line, digest_size=16).digest(), "little")
            rows += 1
        self.total = (self.total + total) & ((1 << 128) - 1)
        self.rows += rows
        return self

    def digest(self):
        return f"{self.rows}:{self.total:032x}"


def hash_file(path):
    with open(path, "rb") as f:
        return RowHash().feed(f).digest()


class Tools:
    def __init__(self, args):
        self.conninfo = args.pg
        self.bloodpg = Path(args.bloodpg).resolve()
        if not os.access(self.bloodpg, os.X_OK):
            raise SwitchError(f"bloodpg binary not found: {self.bloodpg}")
        self.env = dict(os.environ)
        self.bin = {}
        for name in ("psql", "pg_dump", "pg_restore"):
            path = str(Path(args.pg_bin) / name) if args.pg_bin else shutil.which(name)
            if not path and (REF_PG / name).exists():
                path = str(REF_PG / name)
            if not path or not os.path.exists(path):
                raise SwitchError(f"PostgreSQL client tool '{name}' not found (install it or pass --pg-bin)")
            if path.startswith(str(REF_PG)):
                self.env["LD_LIBRARY_PATH"] = f"{REF_LIB}:{self.env.get('LD_LIBRARY_PATH', '')}".rstrip(":")
            self.bin[name] = path
        # One fixed text form for every value, whatever the server or role defaults are.
        fixed = (
            "-c timezone=UTC -c datestyle=ISO,MDY -c intervalstyle=postgres -c extra_float_digits=1 "
            "-c bytea_output=hex -c statement_timeout=0 -c idle_in_transaction_session_timeout=0 -c row_security=off"
        )
        self.env["PGOPTIONS"] = f"{self.env.get('PGOPTIONS', '')} {fixed}".strip()
        self.env["PGCLIENTENCODING"] = "UTF8"

    def psql_cmd(self, *extra):
        return [self.bin["psql"], "-X", "-q", "-v", "ON_ERROR_STOP=1", "-d", self.conninfo, *extra]

    def run(self, cmd, what, **kw):
        p = subprocess.run(cmd, env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kw)
        if p.returncode != 0:
            raise SwitchError(f"{what} failed:\n{p.stderr.decode(errors='replace').strip()}")
        return p

    def query_json(self, sql):
        out = self.run(self.psql_cmd("-At", "-c", sql), "PostgreSQL query").stdout.decode()
        return json.loads(out) if out.strip() else None

    def pg_table_hash(self, name, cols):
        sql = f"COPY (SELECT {cols_sql(cols)} FROM ONLY {table(name)}) TO STDOUT"
        with tempfile.TemporaryFile() as err:
            p = subprocess.Popen(self.psql_cmd("-c", sql), env=self.env, stdout=subprocess.PIPE, stderr=err)
            h = RowHash().feed(p.stdout)
            if p.wait() != 0:
                err.seek(0)
                raise SwitchError(f"reading PostgreSQL table {name} failed:\n{err.read().decode(errors='replace').strip()}")
        return h.digest()

    def blood(self, data, *extra):
        return self.run([str(self.bloodpg), "--data", str(data), *extra], "bloodpg")

    def export(self, data, out):
        """Offline export: bloodpg refuses if a server still uses the directory."""
        self.blood(data, "--export", str(out))
        return {t["name"]: t for t in json.loads((out / "schema.json").read_text())["tables"]}


# Everything the switch has to know about the PostgreSQL side, in one consistent query.
CATALOG_SQL = r"""
WITH user_ns AS (
  SELECT oid, nspname FROM pg_namespace
  WHERE nspname !~ '^pg_' AND nspname <> 'information_schema'
), ext AS (
  SELECT classid, objid FROM pg_depend WHERE deptype = 'e'
), rel AS (
  SELECT c.*, n.nspname FROM pg_class c JOIN user_ns n ON n.oid = c.relnamespace
  WHERE NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_class'::regclass AND objid = c.oid)
), tab AS (
  SELECT * FROM rel WHERE relkind = 'r' AND nspname = 'public'
), seq AS (
  -- sequences behind column defaults and identity columns
  SELECT s.oid, s.relname, ns.nspname, t.relname AS tbl, a.attname AS col, true AS identity
  FROM pg_class s JOIN pg_namespace ns ON ns.oid = s.relnamespace
  JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = s.oid AND d.refclassid = 'pg_class'::regclass AND d.deptype = 'i'
  JOIN tab t ON t.oid = d.refobjid JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid
  WHERE s.relkind = 'S'
  UNION ALL
  SELECT s.oid, s.relname, ns.nspname, t.relname, a.attname, false
  FROM pg_attrdef ad JOIN tab t ON t.oid = ad.adrelid JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = ad.adnum
  JOIN pg_depend d ON d.classid = 'pg_attrdef'::regclass AND d.objid = ad.oid AND d.refclassid = 'pg_class'::regclass
  JOIN pg_class s ON s.oid = d.refobjid AND s.relkind = 'S' JOIN pg_namespace ns ON ns.oid = s.relnamespace
), idx AS (
  SELECT i.*, c.relname, t.relname AS tbl, am.amname FROM pg_index i
  JOIN pg_class c ON c.oid = i.indexrelid JOIN tab t ON t.oid = i.indrelid JOIN pg_am am ON am.oid = c.relam
)
SELECT json_build_object(
  'db', current_database(),
  'version', current_setting('server_version'),
  'others', (SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid() AND backend_type = 'client backend'),
  'tables', (SELECT coalesce(json_object_agg(t.relname, json_build_object(
      'oid', t.oid,
      'columns', (SELECT coalesce(json_agg(json_build_object(
          'name', a.attname, 'type', format_type(a.atttypid, a.atttypmod), 'base', format_type(a.atttypid, NULL),
          'typmod', a.atttypmod, 'generated', a.attgenerated <> '', 'def_oid', ad.oid,
          'default', pg_get_expr(ad.adbin, ad.adrelid)) ORDER BY a.attnum), '[]')
        FROM pg_attribute a LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
        WHERE a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped),
      'inherits', EXISTS (SELECT 1 FROM pg_inherits WHERE inhrelid = t.oid OR inhparent = t.oid)
    )), '{}') FROM tab t),
  'other_relations', (SELECT coalesce(json_agg(json_build_object('schema', nspname, 'name', relname, 'kind', relkind) ORDER BY nspname, relname), '[]')
      FROM rel WHERE relkind IN ('p', 'f') OR (relkind = 'r' AND nspname <> 'public')),
  'large_objects', (SELECT count(*) FROM pg_largeobject_metadata),
  'sequences', (SELECT coalesce(json_agg(json_build_object('oid', oid, 'schema', nspname, 'name', relname, 'table', tbl, 'column', col, 'identity', identity,
      'step', (SELECT seqincrement FROM pg_sequence WHERE seqrelid = seq.oid))), '[]') FROM seq),
  'free_sequences', (SELECT coalesce(json_agg(json_build_object('schema', nspname, 'name', relname)), '[]') FROM rel WHERE relkind = 'S' AND oid NOT IN (SELECT oid FROM seq)),
  'keys', (SELECT coalesce(json_agg(c.oid), '[]') FROM pg_constraint c JOIN tab t ON t.oid = c.conrelid
      WHERE c.contype IN ('p', 'u') AND NOT EXISTS (SELECT 1 FROM idx WHERE indexrelid = c.conindid AND NOT idx.indnullsnotdistinct IS NOT TRUE)),
  'indexes', (SELECT coalesce(json_agg(json_build_object('oid', indexrelid, 'name', relname, 'unique', indisunique,
      'plain', indexprs IS NULL AND indpred IS NULL AND NOT indnullsnotdistinct AND amname IN ('btree', 'hash'))), '[]')
      FROM idx WHERE NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = idx.indexrelid AND c.contype IN ('p', 'u', 'x'))),
  'foreign_keys', (SELECT coalesce(json_agg(json_build_object('name', c.conname, 'table', (SELECT format('%I.%I', n.nspname, r.relname) FROM pg_class r JOIN pg_namespace n ON n.oid = r.relnamespace WHERE r.oid = c.conrelid),
      'def', pg_get_constraintdef(c.oid), 'comment', obj_description(c.oid, 'pg_constraint')) ORDER BY c.oid), '[]')
      FROM pg_constraint c WHERE c.contype = 'f' AND c.conparentid = 0 AND (c.conrelid IN (SELECT oid FROM tab) OR c.confrelid IN (SELECT oid FROM tab))),
  'triggers', (SELECT coalesce(json_agg(json_build_object('name', g.tgname, 'table', t.relname, 'enabled', g.tgenabled)), '[]')
      FROM pg_trigger g JOIN tab t ON t.oid = g.tgrelid WHERE NOT g.tgisinternal),
  'matviews', (SELECT coalesce(json_agg(format('%I.%I', nspname, relname) ORDER BY oid), '[]') FROM rel WHERE relkind = 'm' AND relispopulated),
  'idle', (SELECT coalesce(json_agg(x.what ORDER BY x.what), '[]') FROM (
      SELECT 'CHECK ' || c.conname || ' on ' || t.relname AS what FROM pg_constraint c JOIN tab t ON t.oid = c.conrelid WHERE c.contype = 'c'
      UNION ALL SELECT 'FOREIGN KEY ' || c.conname || ' on ' || t.relname FROM pg_constraint c JOIN tab t ON t.oid = c.conrelid WHERE c.contype = 'f'
      UNION ALL SELECT 'EXCLUDE ' || c.conname || ' on ' || t.relname FROM pg_constraint c JOIN tab t ON t.oid = c.conrelid WHERE c.contype = 'x'
      UNION ALL SELECT 'UNIQUE INDEX ' || relname || ' (partial or expression)' FROM idx WHERE indisunique AND (indexprs IS NOT NULL OR indpred IS NOT NULL OR indnullsnotdistinct)
      UNION ALL SELECT 'TRIGGER ' || g.tgname || ' on ' || t.relname FROM pg_trigger g JOIN tab t ON t.oid = g.tgrelid WHERE NOT g.tgisinternal
      UNION ALL SELECT CASE relkind WHEN 'v' THEN 'VIEW ' ELSE 'MATERIALIZED VIEW ' END || relname FROM rel WHERE relkind IN ('v', 'm')
      UNION ALL SELECT 'FUNCTION ' || p.oid::regprocedure FROM pg_proc p JOIN user_ns n ON n.oid = p.pronamespace
        WHERE NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_proc'::regclass AND objid = p.oid)
      UNION ALL SELECT 'ROW SECURITY on ' || relname FROM tab WHERE relrowsecurity
      UNION ALL SELECT 'SEQUENCE ' || relname FROM rel WHERE relkind = 'S' AND oid NOT IN (SELECT oid FROM seq)
    ) x)
)
"""


def catalog(tools):
    return tools.query_json(CATALOG_SQL)


def column_names(t):
    return [c["name"] for c in t["columns"]]


def refuse_active(cat, args):
    if cat["others"] and not args.allow_active:
        raise SwitchError(
            f"{cat['others']} other connection(s) to '{cat['db']}' are open. Stop the application first, otherwise its "
            "writes during the switch would be lost. (--allow-active skips this check.)"
        )


def blockers(cat):
    out = []
    kinds = {"p": "partitioned table", "f": "foreign table", "r": "table outside schema public"}
    for r in cat["other_relations"]:
        out.append(f"{kinds[r['kind']]}: {r['schema']}.{r['name']}")
    for name, t in cat["tables"].items():
        if t["inherits"]:
            out.append(f"table inheritance: {name}")
        out += [f"generated column: {name}.{c['name']}" for c in t["columns"] if c["generated"]]
        if not t["columns"]:
            out.append(f"table without columns: {name}")
    if cat["large_objects"]:
        out.append(f"{cat['large_objects']} large object(s)")
    owners = {}
    for s in cat["sequences"]:
        owners.setdefault(s["oid"], set()).add((s["table"], s["column"]))
    out += [f"sequence shared by several columns: {s['name']}" for s in cat["sequences"] if len(owners[s["oid"]]) > 1]
    # bloodpg counts in steps of one; an application that relies on another step would get clashing keys.
    out += [f"sequence with INCREMENT {s['step']}: {s['name']}" for s in cat["sequences"] if s["step"] != 1]
    return sorted(set(out))


def sequence_state(tools, seqs):
    state = {}
    for s in seqs:
        full = f"{ident(s['schema'])}.{ident(s['name'])}"
        state[full] = tools.query_json(f"SELECT json_build_array(last_value, is_called) FROM {full}")
    return state


def compare_tables(tools, tables, export, names, out):
    """Exact comparison of the PostgreSQL tables with a bloodpg export. Returns (hashes, problems)."""
    hashes, problems = {}, []
    for name in names:
        t = export[name]
        cols = column_names(t)
        missing = [c for c in cols if c not in column_names(tables[name])]
        if missing or len(cols) != len(tables[name]["columns"]):
            problems.append(f"{name}: different columns")
            continue
        ours, theirs = hash_file(out / t["file"]), tools.pg_table_hash(name, cols)
        hashes[name] = theirs
        if ours != theirs:
            problems.append(f"{name}: bloodpg has {ours.split(':')[0]} rows, PostgreSQL {theirs.split(':')[0]}, contents differ")
        else:
            say(f"  ok  {name}: {t['rows']} rows identical")
    return hashes, problems


def fsync_dir(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


# ---------------------------------------------------------------- PostgreSQL -> bloodpg

def bloodpg_load_file(tools, cat, archive, work):
    """Select from the archive what bloodpg stores: tables, rows, defaults, keys and plain indexes."""
    want = {("1259", str(t["oid"])) for t in cat["tables"].values()}
    want |= {("2606", str(oid)) for oid in cat["keys"]}
    want |= {("1259", str(i["oid"])) for i in cat["indexes"] if i["plain"]}
    want |= {("2604", str(c["def_oid"])) for t in cat["tables"].values() for c in t["columns"] if c["def_oid"]}
    want |= {("1259", str(s["oid"])) for s in cat["sequences"] if s["identity"]}
    data = {str(t["oid"]) for t in cat["tables"].values()}
    toc = tools.run([tools.bin["pg_restore"], "-l", str(archive)], "pg_restore").stdout.decode()
    picked, seen = [], set()
    for line in toc.splitlines():
        m = re.match(r"^\d+; (\d+) (\d+) (.*)$", line)
        if not m:
            continue
        cls, oid, rest = m.groups()
        if rest.startswith("TABLE DATA "):
            if oid in data:
                picked.append(line)
                seen.add(oid)
        elif (cls, oid) in want and not rest.startswith(("SEQUENCE SET ", "SEQUENCE OWNED BY ", "COMMENT ", "ACL ", "ROW SECURITY ")):
            picked.append(line)
    if seen != data:
        raise SwitchError("the PostgreSQL dump does not contain every table; was the schema changed during the dump?")
    listing = work / "bloodpg.list"
    listing.write_text("\n".join(picked) + "\n")
    sql = work / "bloodpg.sql"
    tools.run([tools.bin["pg_restore"], "--no-owner", "--no-privileges", "-L", str(listing), "-f", str(sql), str(archive)], "pg_restore")
    return sql


def load_serials(tools, cat, staging):
    """Continue every serial/identity column exactly where the PostgreSQL sequence stands."""
    state = sequence_state(tools, cat["sequences"])
    nexts = {}
    for s in cat["sequences"]:
        last, called = state[f"{ident(s['schema'])}.{ident(s['name'])}"]
        nexts.setdefault(s["table"], []).append((last + (1 if called else 0), s["column"]))
    for tbl, values in nexts.items():
        value, col = max(values)
        tools.blood(staging, "--exec", f"SELECT setval({lit(ident(f'{tbl}_{col}_seq'))}, {value}, false)")


def unsupported_defaults(tools, cat, staging):
    exprs = {}
    for name, t in cat["tables"].items():
        for c in t["columns"]:
            if c["default"] and not c["default"].startswith("nextval("):
                exprs.setdefault(c["default"], []).append(f"{name}.{c['name']}")
    bad = []
    for expr, where in exprs.items():
        p = subprocess.run([str(tools.bloodpg), "--exec", f"SELECT {expr}"], env=tools.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if p.returncode != 0:
            bad += [f"{w} DEFAULT {expr}" for w in where]
    return bad


def to_bloodpg(tools, args, work):
    data = Path(args.data).resolve()
    cat = catalog(tools)
    refuse_active(cat, args)
    stop = blockers(cat)
    if stop:
        raise SwitchError("bloodpg cannot hold this database completely, so nothing was switched:\n  - " + "\n  - ".join(stop))
    if not cat["tables"]:
        raise SwitchError(f"database '{cat['db']}' has no tables in schema public")
    if data.exists() and any(data.iterdir()):
        tools.blood(data, "--exec", "SELECT 1")  # fails while a server is using it

    stamp = time.strftime("%Y%m%d-%H%M%S")
    backup = data.parent / f"{data.name}.pg-{cat['db'].replace('/', '_')}-{stamp}.dump"
    say(f"[1/5] Dumping PostgreSQL '{cat['db']}' ({len(cat['tables'])} tables)")
    tools.run([tools.bin["pg_dump"], "-Fc", "-Z1", "--encoding=UTF8", "-f", str(backup), "-d", tools.conninfo], "pg_dump")
    os.chmod(backup, 0o600)

    say("[2/5] Loading into bloodpg")
    staging = Path(tempfile.mkdtemp(prefix=f".{data.name}.staging-", dir=data.parent))
    try:
        load = tools.blood(staging, "--sync", "on", "--load", str(bloodpg_load_file(tools, cat, backup, work)))
        extra = [n for n in load.stderr.decode().splitlines() if "not carried over" in n]
        load_serials(tools, cat, staging)

        say("[3/5] Comparing every row")
        out = work / "export"
        export = tools.export(staging, out)
        if set(export) != set(cat["tables"]):
            raise SwitchError(f"table lists differ: {sorted(set(export) ^ set(cat['tables']))}")
        hashes, problems = compare_tables(tools, cat["tables"], export, sorted(export), out)
        if problems:
            raise SwitchError("verification failed, nothing was switched:\n  - " + "\n  - ".join(problems))

        say("[4/5] Saving the PostgreSQL schema for the way back")
        origin = staging / ORIGIN
        origin.mkdir()
        tools.run([tools.bin["pg_dump"], "-Fc", "--schema-only", "--encoding=UTF8", "-f", str(origin / "schema.dump"), "-d", tools.conninfo], "pg_dump")
        bad_defaults = unsupported_defaults(tools, cat, staging)
        (origin / "manifest.json").write_text(json.dumps({
            "format": 1, "db": cat["db"], "server_version": cat["version"], "switched_at": stamp,
            "tables": {n: {"columns": column_names(cat["tables"][n]), "hash": hashes[n]} for n in hashes},
            "free_sequences": sequence_state(tools, cat["free_sequences"]),
            "matviews": cat["matviews"],
        }, indent=1))

        # Everything on disk before the names change hands.
        for root, _, files in os.walk(staging):
            for f in files:
                with open(os.path.join(root, f), "rb") as fh:
                    os.fsync(fh.fileno())
            fsync_dir(root)
        old = None
        if data.exists():
            old = data.parent / f"{data.name}.bak-{stamp}"
            os.rename(data, old)
        os.rename(staging, data)
        fsync_dir(data.parent)
    except BaseException:
        shutil.rmtree(staging, ignore_errors=True)
        raise

    say(f"[5/5] Done. Start it with: {tools.bloodpg.name} --data {data} --port 5433")
    say(f"  PostgreSQL itself was not changed. Backup: {backup}")
    if old:
        say(f"  Previous bloodpg directory: {old}")
    if cat["idle"]:
        say("  Not active while running on bloodpg (kept in PostgreSQL, active again after switching back):")
        for what in cat["idle"]:
            say(f"    - {what}")
    for what in bad_defaults:
        say(f"  Warning: bloodpg cannot evaluate {what}; INSERTs must provide this column")
    for note in extra:
        say(f"  {note}")


# ---------------------------------------------------------------- bloodpg -> PostgreSQL

class PsqlSession:
    """One psql process, so that load, check and COMMIT/ROLLBACK share a transaction."""

    def __init__(self, tools, cwd):
        self.err = tempfile.TemporaryFile()
        self.p = subprocess.Popen(tools.psql_cmd("-At"), env=tools.env, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.err)
        self.n = 0

    def run(self, sql):
        self.n += 1
        mark = f"--pg-switch-{self.n}--"
        try:
            self.p.stdin.write(f"{sql}\n\\echo {mark}\n".encode())
            self.p.stdin.flush()
        except BrokenPipeError:
            pass
        lines = []
        for raw in self.p.stdout:
            text = raw.decode().rstrip("\n")
            if text == mark:
                return lines
            lines.append(text)
        self.p.wait()
        self.err.seek(0)
        raise SwitchError(self.err.read().decode(errors="replace").strip() or "psql ended unexpectedly")

    def close(self):
        """Without a COMMIT before, PostgreSQL rolls everything back here."""
        if self.p.poll() is None:
            self.p.stdin.close()
            self.p.wait()


def plan_columns(name, ours, theirs, args):
    """ALTER statements that give the PostgreSQL table the columns bloodpg has now."""
    have = column_names(theirs)
    now = column_names(ours)
    stmts = []
    for c in ours["columns"]:
        if c["name"] not in have:
            default = f" DEFAULT {c['default']}" if c["default"] else ""
            stmts.append(f"ALTER TABLE {table(name)} ADD COLUMN {ident(c['name'])} {c['type']}{default};")
    gone = [c for c in have if c not in now]
    if gone and not args.drop_columns:
        raise SwitchError(
            f"column(s) {', '.join(gone)} of '{name}' no longer exist in bloodpg. PostgreSQL still has their data. "
            "Pass --drop-columns to remove them there too (a backup is made first)."
        )
    stmts += [f"ALTER TABLE {table(name)} DROP COLUMN {ident(c)};" for c in gone]
    return stmts


# The sequence behind a serial or identity column, whether it is formally owned by the column or not.
SEQUENCE_SQL = """
SELECT s::regclass FROM (
  SELECT coalesce(pg_get_serial_sequence({table}, {column})::regclass::oid, (
    SELECT d.refobjid FROM pg_attrdef ad
    JOIN pg_attribute a ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum
    JOIN pg_depend d ON d.classid = 'pg_attrdef'::regclass AND d.objid = ad.oid AND d.refclassid = 'pg_class'::regclass
    JOIN pg_class q ON q.oid = d.refobjid AND q.relkind = 'S'
    WHERE ad.adrelid = {table}::regclass AND a.attname = {column} LIMIT 1)) AS s) x WHERE s IS NOT NULL;
"""


def restore_sql(tools, archive, section, args, path):
    flags = ["--no-owner", "--no-privileges"] if args.no_owner else []
    tools.run([tools.bin["pg_restore"], f"--section={section}", *flags, "-f", str(path), str(archive)], "pg_restore")
    # Newer pg_dump versions wrap scripts in \restrict; inside our own session that would lock us out.
    text = "\n".join(l for l in path.read_text().split("\n") if not l.startswith(("\\restrict", "\\unrestrict")))
    path.write_text(text)


def check_loaded_table(ps, name, t, out, notes):
    """Compare what PostgreSQL now holds with the export, still inside the transaction."""
    cols = column_names(t)
    ps.run(f"\\copy (SELECT {cols_sql(cols)} FROM ONLY {table(name)}) TO 'check.copy'")
    got = hash_file(out / "check.copy")
    if got == hash_file(out / t["file"]):
        say(f"  ok  {name}: {t['rows']} rows identical")
        return
    # PostgreSQL may write the same value differently (jsonb spacing, enum/array/interval forms). Let it
    # normalise the exported text through the same column types and compare that instead.
    ps.run("DROP TABLE IF EXISTS pg_temp.sw_norm, pg_temp.sw_raw;")
    ps.run(f"CREATE TEMP TABLE sw_norm AS SELECT {cols_sql(cols)} FROM {table(name)} WITH NO DATA;")
    ps.run(f"\\copy sw_norm FROM '{t['file']}'")
    ps.run("\\copy sw_norm TO 'norm.copy'")
    if got != hash_file(out / "norm.copy"):
        raise SwitchError(f"{name}: PostgreSQL ({got.split(':')[0]} rows) and bloodpg ({t['rows']} rows) differ")
    # Same value is only true if no declared precision cut anything off.
    mods = json.loads("\n".join(ps.run(
        "SELECT coalesce(json_agg(json_build_array(attname, format_type(atttypid, atttypmod), format_type(atttypid, NULL))), '[]') "
        f"FROM pg_attribute WHERE attrelid = {lit(table(name))}::regclass AND attnum > 0 AND NOT attisdropped AND atttypmod >= 0 "
        "AND atttypid NOT IN ('varchar'::regtype, 'bpchar'::regtype);")))
    mods = [m for m in mods if m[0] in cols]
    if mods:
        defs = ", ".join(f"ALTER COLUMN {ident(c)} TYPE {base}" for c, _, base in mods)
        ps.run(f"CREATE TEMP TABLE sw_raw AS SELECT {cols_sql(cols)} FROM {table(name)} WITH NO DATA; ALTER TABLE sw_raw {defs};")
        ps.run(f"\\copy sw_raw FROM '{t['file']}'")
        cut = " OR ".join(f"{ident(c)} IS DISTINCT FROM {ident(c)}::{full}" for c, full, _ in mods)
        lost = ps.run(f"SELECT count(*) FROM sw_raw WHERE {cut};")[-1]
        if lost != "0":
            raise SwitchError(f"{name}: {lost} row(s) hold more digits than the PostgreSQL column type can store")
    say(f"  ok  {name}: {t['rows']} rows equal (PostgreSQL notation)")
    notes.append(name)


def to_pg(tools, args, work):
    data = Path(args.data).resolve()
    if not data.is_dir():
        raise SwitchError(f"bloodpg data directory does not exist: {data}")
    say("[1/5] Exporting bloodpg")
    out = work / "export"
    export = tools.export(data, out)
    bad = [n for n in export if "." in n]
    if bad:
        raise SwitchError(f"tables outside schema public are not supported: {', '.join(bad)}")
    mpath = data / ORIGIN / "manifest.json"
    manifest = json.loads(mpath.read_text()) if mpath.exists() else None

    cat = catalog(tools)
    refuse_active(cat, args)
    fresh = not cat["tables"]
    if not fresh and not manifest:
        raise SwitchError(f"'{cat['db']}' already has tables, but this bloodpg directory did not come from it. Use an empty database.")
    if not fresh and cat["other_relations"]:
        say("  note: tables outside schema public are left alone")

    shared = [n for n in sorted(export) if n in cat["tables"]]
    new = [n for n in sorted(export) if n not in cat["tables"]]
    alters = [s for n in shared for s in plan_columns(n, export[n], cat["tables"][n], args)]
    if not fresh:
        say("[2/5] Checking that PostgreSQL is still as it was at the switch")
        changed = []
        for name in shared:
            known = manifest["tables"].get(name)
            if not known:
                changed.append(f"{name} (created in PostgreSQL since then)")
            elif sorted(known["columns"]) != sorted(column_names(cat["tables"][name])):
                changed.append(f"{name} (columns changed)")
            elif tools.pg_table_hash(name, known["columns"]) != known["hash"]:
                changed.append(f"{name} (rows changed)")
        if changed and not args.overwrite_changed:
            raise SwitchError(
                "PostgreSQL was modified after the switch; loading bloodpg's data would overwrite that:\n  - "
                + "\n  - ".join(changed) + "\nPass --overwrite-changed to replace it anyway (a backup is made first)."
            )
        left = [n for n in sorted(cat["tables"]) if n not in export]
        if left:
            say(f"  note: not in bloodpg, left unchanged in PostgreSQL: {', '.join(left)}")
    else:
        say("[2/5] Target database is empty")

    stamp = time.strftime("%Y%m%d-%H%M%S")
    backup = data.parent / f"{data.name}.pg-{cat['db'].replace('/', '_')}-before-{stamp}.dump"
    if not fresh:
        tools.run([tools.bin["pg_dump"], "-Fc", "-Z1", "-f", str(backup), "-d", tools.conninfo], "pg_dump")
        os.chmod(backup, 0o600)
        say(f"  backup of the current PostgreSQL database: {backup}")

    say("[3/5] Loading into PostgreSQL (one transaction)")
    origin_tables = set(manifest["tables"]) if manifest else set()
    ps = PsqlSession(tools, out)
    notes = []
    try:
        ps.run("SET client_min_messages = warning; BEGIN;")
        if fresh and manifest:
            restore_sql(tools, data / ORIGIN / "schema.dump", "pre-data", args, out / "pre.sql")
            ps.run("\\i pre.sql")
            ps.run("SET search_path = pg_catalog, public; SET row_security = off;")
            now = {n: {"columns": [{"name": c} for c in t["columns"]]} for n, t in manifest["tables"].items()}
            new = [n for n in sorted(export) if n not in origin_tables]
            alters = [s for n in sorted(export) if n in now for s in plan_columns(n, export[n], now[n], args)]
            left = [n for n in sorted(origin_tables) if n not in export]
            if left:
                say(f"  note: dropped in bloodpg, created empty in PostgreSQL: {', '.join(left)}")
        elif not fresh:
            ps.run(f"LOCK TABLE {', '.join(table(n) for n in sorted(cat['tables']))} IN ACCESS EXCLUSIVE MODE;")
            for fk in cat["foreign_keys"]:
                ps.run(f"ALTER TABLE {fk['table']} DROP CONSTRAINT {ident(fk['name'])};")
            for name in sorted({g["table"] for g in cat["triggers"]}):
                ps.run(f"ALTER TABLE {table(name)} DISABLE TRIGGER USER;")
        for stmt in alters:
            ps.run(stmt)
        for name in new:
            ps.run(export[name]["create_sql"])
        if shared:
            ps.run(f"TRUNCATE ONLY {', '.join('ONLY ' + table(n) if i else table(n) for i, n in enumerate(shared))};")
        for name in sorted(export):
            t = export[name]
            ps.run(f"\\copy {table(name)} ({cols_sql(column_names(t))}) FROM '{t['file']}'")

        say("[4/5] Comparing every row before COMMIT")
        for name in sorted(export):
            check_loaded_table(ps, name, export[name], out, notes)

        if fresh and manifest:
            for seq, (last, called) in manifest["free_sequences"].items():
                ps.run(f"SELECT setval({lit(seq)}, {last}, {str(called).lower()});")
            restore_sql(tools, data / ORIGIN / "schema.dump", "post-data", args, out / "post.sql")
            ps.run("\\i post.sql")
        for name in new:
            ps.run(export[name]["keys_sql"] + export[name]["sequence_sql"])
        # Serial and identity columns continue where bloodpg stopped. setval alone would survive a
        # ROLLBACK; after ALTER SEQUENCE .. RESTART the sequence itself is part of the transaction.
        for name in sorted(export):
            if name in new:
                continue
            for c in export[name]["columns"]:
                if not c["serial"]:
                    continue
                found = ps.run(SEQUENCE_SQL.format(table=lit(table(name)), column=lit(c["name"])))
                if found:
                    n = max(export[name]["next_serial"], 1)
                    ps.run(f"ALTER SEQUENCE {found[0]} RESTART;")
                    ps.run(f"SELECT CASE WHEN {n} > seqmax THEN setval(seqrelid, seqmax, true) ELSE setval(seqrelid, {n}, false) END "
                           f"FROM pg_sequence WHERE seqrelid = {lit(found[0])}::regclass;")
        if not fresh:
            enable = {"O": "ENABLE", "D": "DISABLE", "R": "ENABLE REPLICA", "A": "ENABLE ALWAYS"}
            for g in cat["triggers"]:
                ps.run(f"ALTER TABLE {table(g['table'])} {enable[g['enabled']]} TRIGGER {ident(g['name'])};")
            # Re-adding a foreign key makes PostgreSQL check every row against it.
            for fk in cat["foreign_keys"]:
                ps.run(f"ALTER TABLE {fk['table']} ADD CONSTRAINT {ident(fk['name'])} {fk['def']};")
                if fk["comment"]:
                    ps.run(f"COMMENT ON CONSTRAINT {ident(fk['name'])} ON {fk['table']} IS {lit(fk['comment'])};")
        for mv in manifest["matviews"] if fresh and manifest else cat["matviews"]:
            ps.run(f"REFRESH MATERIALIZED VIEW {mv};")
        ps.run("COMMIT;")
    except SwitchError as e:
        raise SwitchError(f"{e}\nPostgreSQL rolled everything back and is unchanged; bloodpg still has all data in {data}.") from None
    finally:
        ps.close()
    tools.run(tools.psql_cmd("-c", "SET client_min_messages = error; ANALYZE"), "ANALYZE")
    say(f"[5/5] Done. PostgreSQL '{cat['db']}' now has bloodpg's data. The bloodpg directory {data} was not changed.")


def verify(tools, args, work):
    out = work / "export"
    export = tools.export(Path(args.data).resolve(), out)
    cat = catalog(tools)
    only = set(export) ^ set(cat["tables"])
    problems = []
    ps = PsqlSession(tools, out)
    try:
        # Read-only for real tables; temporary tables vanish with the rollback.
        ps.run("SET client_min_messages = error; BEGIN ISOLATION LEVEL REPEATABLE READ;")
        for name in sorted(set(export) & set(cat["tables"])):
            if sorted(column_names(export[name])) != sorted(column_names(cat["tables"][name])):
                problems.append(f"{name}: different columns")
                continue
            ps.run("SAVEPOINT one_table;")
            try:
                check_loaded_table(ps, name, export[name], out, [])
            except SwitchError as e:
                problems.append(str(e))
                if ps.p.poll() is not None:
                    break
            ps.run("ROLLBACK TO one_table;")
    finally:
        ps.close()
    problems += [f"{n}: only in {'bloodpg' if n in export else 'PostgreSQL'}" for n in sorted(only)]
    if problems:
        raise SwitchError("the two sides differ:\n  - " + "\n  - ".join(problems))
    say(f"Identical: {len(export)} tables, {sum(t['rows'] for t in export.values())} rows")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=["to-bloodpg", "to-pg", "verify"])
    ap.add_argument("--pg", required=True, metavar="CONNINFO", help="PostgreSQL database (psql connection string)")
    ap.add_argument("--data", required=True, metavar="DIR", help="bloodpg data directory (no server may be using it)")
    ap.add_argument("--bloodpg", default=str(REPO / "bloodpg"), metavar="BIN", help="bloodpg binary")
    ap.add_argument("--pg-bin", metavar="DIR", help="directory with psql, pg_dump and pg_restore")
    ap.add_argument("--allow-active", action="store_true", help="switch although other clients are connected")
    ap.add_argument("--overwrite-changed", action="store_true", help="to-pg: replace rows that changed in PostgreSQL since the switch")
    ap.add_argument("--drop-columns", action="store_true", help="to-pg: also drop columns that were dropped in bloodpg")
    ap.add_argument("--no-owner", action="store_true", help="to-pg into an empty database: do not restore owners and grants")
    args = ap.parse_args()
    data = Path(args.data).resolve()
    data.parent.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix=f".{data.name}.work-", dir=data.parent))
    try:
        tools = Tools(args)
        {"to-bloodpg": to_bloodpg, "to-pg": to_pg, "verify": verify}[args.command](tools, args, work)
        return 0
    except SwitchError as e:
        print(f"pg_switch: {e}", file=sys.stderr)
        return 1
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
