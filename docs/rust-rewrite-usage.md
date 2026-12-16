# Rust Rewrite Usage — `tsql-util-tool-v2`

Operating reference for the Rust rewrite of the T-SQL utility. Target
database: **SQL Server 2017 (compatibility level 140) only**. Every example
below is synthetic; never paste production snapshots, rows, credentials or
diagnostics into tickets, docs or chat.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | success |
| 1 | runtime failure (see stderr; migration failures also point at `_diagnostics/`) |
| 2 | usage error (argument parsing, invalid flag spelling) |

## Connecting to SQL Server

- The connection string comes **only** from the `DATABASE_CONNECTION`
  environment variable (never from a command-line flag, so credentials stay
  out of shell history and process listings).
- A project `.env` is loaded best-effort first. A missing `.env` is not an
  error. `dotenvy` rejects unquoted values containing spaces; when that
  happens, the tool re-reads the nearest `.env` with lenient
  python-dotenv-style rules **for `DATABASE_CONNECTION` only**. If that also
  fails, a fixed, safe validation error advises **double-quoting** the value;
  the parser's own error is never echoed because it can contain the raw line,
  password included.
- An exported `DATABASE_CONNECTION` always wins over `.env`.
- The connection string's database can be overridden per-command with
  `--db-name`; without it the live commands connect to the database named in
  the connection string (the default database in typical operations is
  `master` — pass `--db-name` or set the string's database explicitly).

### Driver prerequisites

The TDS client is a pure-Rust implementation (TDS 7.3 protocol): **no ODBC
driver or native client installation is required**. Requirements:

- SQL Server 2017 reachable over TCP, compatibility level 140. Writes are
  refused against servers below the required level — there is no silent
  fallback and no second engine.
- The engine/dialect pair in project config is validated before writes; an
  incompatible pair is a validation error, never a formatter problem.

## Command reference

### `parse`

Parse a directory of DDL `.sql` files into TOML descriptions.

```
tsql-util parse <DDL_DIR> --output <DESC_DIR> --db-name <NAME>
```

| Flag | Meaning |
| --- | --- |
| `-o, --output <DIR>` | description directory to write |
| `--db-name <NAME>` | database name recorded with the description |
| `--prisma <PATH>` | optionally also write a Prisma schema |
| `--pretty-body` / `--no-pretty-body` | **accepted but ignored** — canonical TOML always keeps raw SQL bodies (see *Intentional differences*) |

### `diff`

Compute the migration SQL from SOURCE to TARGET descriptions.

```
tsql-util diff <SOURCE> <TARGET> --output <FILE>
```

| Flag | Meaning |
| --- | --- |
| `-o, --output <FILE>` | file to write the migration SQL to |
| `--strict` | fail on any unreadable object file instead of skipping it with a stderr warning (nothing is written on failure — no partial output file) |

### `generate`

Render a template directory against a description directory.

```
tsql-util generate <DESC_DIR> --template <DIR> --output <DIR>
```

| Flag | Meaning |
| --- | --- |
| `--template <DIR>` | directory containing `.j2` files |
| `-o, --output <DIR>` | directory to write the rendered files to |

### `init-template`

Scaffold a minimal example template directory: `tsql-util init-template -o <DIR>`.

### `version-check`

Check the description schema versions of SOURCE and TARGET:
`tsql-util version-check <SOURCE> <TARGET>`.

When a side's `meta.toml` is missing or unreadable, the version prints as
`unknown` and the check fails with a validation error.

### `backup`

Back up a live SQL Server database into a description tree **plus complete,
validated Parquet snapshots**.

```
tsql-util backup -o <OUT_DIR> [--db-name <NAME>] [--table-prefix <PFX>] [--skip-data] [--emit-sql]
```

| Flag | Meaning |
| --- | --- |
| `-o, --output <DIR>` | backup directory (created if missing) |
| `--db-name <NAME>` | database to back up; overrides the connection string's database |
| `--table-prefix <PFX>` | dump only tables whose `schema.name`/bare name starts with this prefix (descriptions still cover every table) |
| `--skip-data` | description-only backup: TOML tree, no data files, no `manifest.toml` |
| `--emit-sql` | also export formatted `.sql` sidecars under `<output>/sql/` |

The backup **aborts on the first failing object** (any failure exits
non-zero via the error path). Parquet is written to a temp location and the
manifest is published only after the table is dumped and validated.

### `restore`

Recreate the objects of a description directory in the live database, in
dependency order.

```
tsql-util restore <DESC_DIR> [--strict]
```

| Flag | Meaning |
| --- | --- |
| `--strict` | abort at the first failing object instead of collecting failures |

Without `--strict`, collected failures are listed and the exit code is still
non-zero when anything failed.

### `datasync`

Plan a keyed data change between two snapshots into a **migration bundle**
(SQL + `.data/` sidecars; **no MERGE**).

```
tsql-util datasync <SOURCE> <TARGET> -o <OUT_DIR> [-C <PROJECT>] [--table-prefix <PFX>]
```

| Flag | Meaning |
| --- | --- |
| `-o, --output <DIR>` | directory to write the migration bundle(s) into |
| `-C, --project <DIR>` | migration project dir holding `migrate.toml` (default: current directory) |
| `--table-prefix <PFX>` | plan only tables whose qualified/bare name starts with this prefix |

### `convert-csv`

Convert a legacy complete CSV snapshot into validated Parquet.

```
tsql-util convert-csv <SOURCE_CSV> --table <TABLE_TOML> -o <DEST_DIR> --confirm-complete
```

| Flag | Meaning |
| --- | --- |
| `--table <PATH>` | TOML description of the table |
| `-o, --dest <DIR>` | snapshot directory to write the Parquet and manifest into |
| `--confirm-complete` | confirms the source CSV is a COMPLETE snapshot; **without it nothing is written** |

This is the only supported path from old Python CSV snapshots to the new
complete-Parquet format; provenance is preserved. Completeness is never
inferred from a filename.

### `tui`

Interactive terminal UI covering the same commands.

```
tsql-util tui [--project <DIR>]
```

| Flag | Meaning |
| --- | --- |
| `--project <DIR>` | directory the TUI resolves relative input paths against (default: current directory) |

The TUI requires a real terminal; piped/non-TTY stdin refuses cleanly with a
non-zero error instead of corrupting the terminal. Destructive actions are
guarded by mandatory confirmations; the TUI never bypasses preflight and
never shells out to the CLI.

### `migrate`

Author and apply auditable migrations. `tsql-util migrate <SUBCOMMAND>`;
`down` is an alias of `rollback`.

#### `migrate init`

Create `migrate.toml`, `migrations/` and `.gitignore` in a new project.

```
tsql-util migrate init [PROJECT] [--force]
```

`--force` overwrites an existing `migrate.toml`; `[PROJECT]` defaults to the
current directory.

#### `migrate new`

Author a new schema migration file.

```
tsql-util migrate new <NAME> [-C <PROJECT>] [--from-source <DIR> --from-target <DIR>] [--author <WHO>]
```

| Flag | Meaning |
| --- | --- |
| `-C, --project <DIR>` | migration project dir (default: current directory) |
| `--from-source` / `--from-target` | generate the up/down body from a description diff (must be passed together) |
| `--author <WHO>` | author identity; defaults to `migrate.toml` `default_author` |

`new` writes **legacy-format files** (`<UTC timestamp>_<slug>.sql` with
`-- migrate:up` / `-- migrate:down` markers and GO-delimited batches).
Authored downs are hand-written: an automatic down that cannot be proven is
**refused, never fabricated**.

#### `migrate up`

Apply every pending migration in version order.

```
tsql-util migrate up [-C <PROJECT>] [--continue-on-error]
```

`--continue-on-error` keeps applying after a failed migration; the exit code
still reports the failures at the end.

#### `migrate rollback` (alias `migrate down`)

Roll back the last N applied migrations, newest first.

```
tsql-util migrate rollback [-C <PROJECT>] [--steps <N>]
```

`--steps` defaults to 1.

#### `migrate status`

List applied/pending/drifted/missing migrations.

```
tsql-util migrate status [-C <PROJECT>] [--exit-code] [--quiet]
```

| Flag | Meaning |
| --- | --- |
| `--exit-code` | exit non-zero when anything is pending, drifted or missing |
| `-q, --quiet` | print nothing; only the exit code reflects the state |

`status` **works without a database connection**: the tracker is then treated
as empty (everything pending) and a warning goes to stderr.

#### `migrate load`

Baseline a database's schema without stamping data bundles.

```
tsql-util migrate load [-C <PROJECT>] [--schema <PATH>]
```

`--schema <PATH>` executes a schema-only SQL script first (e.g. a `diff`
output), in GO batches; afterwards schema-only migrations are
baseline-stamped as applied. **Data bundles are never stamped as applied.**

#### `migrate history`

List the append-only migration history and failed-run diagnostics:
`tsql-util migrate history [-C <PROJECT>]`.

## Snapshot semantics: complete Parquet vs partial CSV

- A table manifest declares either `complete/parquet` or `partial/csv`;
  **format and mode must agree**, the file must exist, and schema,
  checksum and row count must validate against the TOML description.
- **Complete** snapshots are Parquet with a full-manifest entry; they are
  the only inputs that can assert table completeness or generate
  soft-deletion.
- **Partial** patches are CSV keyed-row sets for upserting. Omitted keys are
  not deletions.
- A missing, truncated or schema-only snapshot is **never** interpreted as
  an empty authoritative table. Completeness is never inferred from a
  filename or the fact that an older backup command wrote a CSV.
- Old complete CSV snapshots must go through `convert-csv --confirm-complete`
  before they count as complete.

## Migration bundle transfer (datasync output)

A data migration bundle is **two parts that always travel together**:

1. `<name>.sql` — the migration script, containing **no row values**. A
   `.sql` alone is not executable in SSMS.
2. `<name>.data/` — the sidecar directory: per-table Parquet files (e.g.
   `after.parquet`, and `before.parquet` when a prior complete snapshot
   exists) plus `manifest.toml` with a **SHA-256 digest per file**.

The runner verifies the digests before applying, then stages the values with
bound parameters inside one migration transaction. There is **no MERGE
anywhere** in the emitted SQL — changes are executed as separate staged
UPDATE, INSERT and soft-delete statements, which makes phase-level diagnosis
possible. Never hand-edit a `.data` sidecar: the digest check will fail the
release smoke and the run.

## Legacy compatibility

- The applied-state tracker table is the Python-compatible `__migrations`
  (default `dbo.__migrations`; the name is configurable in `migrate.toml`).
  Legacy checksum and status behavior is preserved when reading old projects:
  the checksum is SHA-256 over the `migrate:up` section, and drifted files
  are reported against the recorded checksum.
- Legacy migration files (`<UTC>_<slug>.sql`, `-- migrate:up` /
  `-- migrate:down`, GO-delimited batches) are supported as-is.
- Description schema version is 2; older documentation examples showing
  version 1 are handled by `version-check` reporting the raw/unknown number
  and failing with a validation error.

## SQL formatter fallback

SQL is formatted **only on output** (backup `--emit-sql` sidecars and
SQL-generating template outputs); canonical TOML keeps the raw definitions,
so formatting can never cause description churn. On any parse, formatting or
post-format validation failure, the **entire raw script** is exported with a
warning naming the file/object and diagnostic ID — output never contains a
partially formatted script. Lint findings without a formatting failure are
reported separately. An engine/dialect mismatch is a validation error, not a
formatter failure. Migration scripts are never silently reformatted after
checksumming.

## Failed runs: `_diagnostics` and DB history

- **Local diagnostics:** `{migration_project}/_diagnostics/<run-id>.json`,
  written atomically. This holds the detailed error trace. The database
  history table deliberately stores only concise rows, not detailed errors.
- **DB history:** `migrate history` lists the append-only history from the
  tracker, including failed runs with their run ID pointing at the local
  diagnostic file.

## Excel/JSON interchange limits

The Excel/JSON adapters are **library-level** (`tsql_util_tool_v2::data`):
`import_patch` / `export_table` with `DataInterchange::Excel` or `Json`, and
`export_descriptions` / `import_descriptions` for JSON/YAML description
interchange.

- Imported data is **always a partial snapshot**: no file extension or row
  count can ever promote it to complete or trigger soft-deletion.
- Excel blank cells follow the caller's explicit `NullPolicy` — there is no
  default interpretation as SQL NULL or deletion.
- A cell that cannot be represented losslessly in the column's SQL type is an
  **explicit error** naming sheet/row/column; never a silent coercion.
- Description JSON/YAML is interchange only; canonical TOML remains the
  source of truth.

## Intentional differences from the Python tool

1. **Help wording is reconstructed.** The Python reference repository was
   not available on the machine that produced the docs; help text and
   success messages are spec reconstructions, not verbatim Python output.
   Verify against your Python install before scripting on exact strings.
2. `--pretty-body` / `--no-pretty-body` on `parse` are **accepted but
   ignored** (canonical TOML always keeps raw SQL bodies).
3. `version-check` prints `unknown` when `meta.toml` is missing or
   unreadable. Exit codes: 0 success / 1 runtime / 2 usage.
4. `.env` handling as described under *Connecting to SQL Server*: lenient
   `DATABASE_CONNECTION`-only fallback, fixed safe error, the raw parse
   error (which can contain the password line) is never echoed.
5. `datasync` emits a format-2 bundle (SQL + `.data` sidecars + digests)
   and contains **no MERGE** — staged UPDATE/INSERT/soft-delete instead.
6. `migrate status` works without a database (tracker treated as empty,
   everything pending, warning on stderr).
7. `migrate load` semantics: `--schema PATH` executes in GO batches, then
   baseline-stamps schema-only migrations; **data bundles are never stamped
   as applied**.
8. `migrate new` writes legacy-format files; rollback classification for
   authored files is content-derived (presence of a `down` section);
   unprovable downs are refused, never fabricated.
9. A **logical down requires typing `logical`** (not `yes`); an
   **irreversible down is shown as unavailable** in the TUI.
10. `backup` **aborts on the first failing object** (any failure exits
    non-zero); `--db-name` overrides the connection string's database
    (default database of live operations: `master`).

## Release inventory contract

`tests/fixtures/cli-inventory.txt` lists every source command (one per
line; `migrate` and each of its subcommands are separate lines). The
`command_inventory_matches_contract` test in `tests/release_contract.rs`
runs `--help` for each line — as a top-level command or as a `migrate`
subcommand — so a removed or renamed command fails the release checks.
