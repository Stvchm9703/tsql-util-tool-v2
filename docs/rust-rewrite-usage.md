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

## Parallel workers (`--jobs`)

`backup`, `restore` and `datasync` accept `-j, --jobs <N>`:

- allowed range `1 ..= max(1, floor(logical cores × 0.75))` — e.g. 12
  logical cores → 1..=9, 1 core → 1; default `min(4, max)`;
- out of range → usage error (exit 2):
  `--jobs must be between 1 and 9 (75% of 12 logical cores)`;
- for `backup` / `restore` it is also the **number of database connections**
  opened (all opened up front; if one fails, nothing runs) — load on the SQL
  Server grows with it, so prefer small values against busy servers;
- each worker keeps the bounded streaming of a single table (Parquet record
  batches of 10,000 rows), so peak memory is about `jobs ×` one batch;
- `datasync` uses worker threads only (offline, no database);
- `migrate up` / `rollback` stay on one connection by design: a migration is
  one transaction under one application lock.

## Chunked table data (`--chunk-rows`, `--plan-only`)

A table with billions of rows cannot be one file. `backup` therefore plans
first and writes **ordered chunk files**:

1. **Plan** — the catalog is read and every selected table is sized from
   `sys.dm_db_partition_stats` (instant, no table scan). With
   `--chunk-rows N` (default 10,000,000; `0` = one file per table) each table
   gets `ceil(rows / N)` expected chunk files. The estimate only sizes the
   progress bars and the plan; chunks are cut by the **actual** row count, so
   a stale estimate can never produce a wrong file.
   `backup --plan-only` prints that plan (rows and files per table) and exits
   without writing anything.
2. **Write** — rows stream into `data/<schema>.<table>.part00001.parquet`,
   `...part00002.parquet`, ... (a chunk closes after exactly `N` rows, never
   an empty trailing file). A table that fits in one chunk keeps the classic
   `data/<schema>.<table>.parquet` and the classic manifest shape.
3. **Manifest** — a chunked table lists its files, each with its own row count
   and SHA-256; `path` is the first chunk, `row_count` the total and `sha256`
   the SHA-256 over the chunk digests, so one value still pins the table:

   ```toml
   [[tables]]
   name = "dbo.Orders"
   mode = "complete"
   format = "parquet"
   path = "data/dbo.Orders.part00001.parquet"
   row_count = 25000000
   sha256 = "<digest of the chunk digests>"
   [[tables.files]]
   path = "data/dbo.Orders.part00001.parquet"
   row_count = 10000000
   sha256 = "..."
   ```

Manifests without `files` (older backups) read exactly as before.
Reading is chunk-aware everywhere: `restore` verifies each chunk's digest
before the table's transaction starts and streams the chunks as one row
sequence; `datasync` and snapshot validation check every chunk and the total;
`backup --archive` verifies every chunk after unpacking.

Restore commits a chunked table **per chunk file** (see `restore`), and
`datasync` plans tables too large to stage through a bounded-memory
sort-merge whose bundle sidecars are chunked part files (see `datasync`).

## Progress dashboard

`backup`, `restore` and `datasync` draw a live dashboard on **stderr**,
rendered with [`rich_rust`](https://github.com/Dicklesworthstone/rich_rust):
one line per finished stage, an overall bar for the table phase (tables done,
rows done/total, rows per second, elapsed, ETA), one bar per table currently
in flight with its `chunk i/n`, recent failures, and — when the run ends — a
result table per table (rows, files, time, status). It only appears when
stderr is a real terminal; piped / cron runs and the TUI stay silent as
before. `TSQL_PROGRESS=0` turns it off.

## 7z archives

- `backup --archive` runs the normal backup, packs `<OUT_DIR>` into
  `<OUT_DIR>.7z` (LZMA2), verifies it by unpacking to a temp directory and
  comparing file count, total bytes and every manifest sha256, and only then
  removes `<OUT_DIR>`. If `<OUT_DIR>.7z` already exists the command refuses
  before connecting. Any pack/verify failure keeps `<OUT_DIR>` and deletes the
  partial archive.
- `restore BACKUP.7z` (detected by the 7z signature, not the extension)
  extracts to a fresh temp directory, restores from it, and removes it on
  success and on failure.
- Archives are untrusted input on unpack: absolute paths, drive/UNC prefixes,
  `..`, backslashes, reserved device names, duplicate entries and symlinks are
  rejected before anything is written.
- Pure Rust (`sevenz-rust2`): no 7-Zip installation needed; the files open
  in 7-Zip. No password/encryption support (backups contain no credentials).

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
tsql-util backup -o <OUT_DIR> [--db-name <NAME>] [--include-object <PATTERN>]... [--table-prefix <PFX>] [--exclude-table <PATTERN>]... [--skip-data] [--emit-sql] [-j|--jobs <N>] [--archive] [--chunk-rows <N>] [--split-tables] [--db-snapshot] [--plan-only]
```

| Flag | Meaning |
| --- | --- |
| `-o, --output <DIR>` | backup directory (created if missing) |
| `--db-name <NAME>` | database to back up; overrides the connection string's database |
| `--include-object <PATTERN>` | back up only the objects matching these patterns: case-insensitive globs with `*` (`dbo.Log*`, `*Report`) or `re:` regexes (`re:^dbo\.(Log|Audit)`), tested on the bare and `schema.name` of **every** object kind (tables, views, procedures, functions, types, indexes, synonyms). Repeatable or comma-separated (commas inside `()`, `[]`, `{}` do not split). Recorded as `[coverage]` in `meta.toml`; a selection matching nothing aborts before anything is written. Cannot be combined with `--table-prefix` |
| `--table-prefix <PFX>` | dump only tables whose `schema.name`/bare name starts with this prefix: a case-insensitive literal or a searched regex with `re:` (`re:^dbo\.Log`). The selection also scopes the schema export — descriptions, SQL sidecars, data files and the manifest cover only the selected objects. Cannot be combined with `--include-object` |
| `--exclude-table <PATTERN>` | skip the data of tables matching this glob or `re:` regex (descriptions still cover every table) |
| `--skip-data` | description-only backup: TOML tree, no data files, no `manifest.toml` |
| `--emit-sql` | also export formatted `.sql` sidecars under `<output>/sql/` |
| `-j, --jobs <N>` | tables pulled concurrently, one database connection each (see [Parallel workers](#parallel-workers-jobs)) |
| `--archive` | after a successful backup, pack the directory into a verified `<OUT_DIR>.7z` and remove the directory (see [7z archives](#7z-archives)) |
| `--chunk-rows <N>` | max rows per data file; larger tables become ordered chunk files, `0` = one file (see [Chunked table data](#chunked-table-data---chunk-rows---plan-only)) |
| `--plan-only` | print the chunk plan (rows / files per table) and exit; writes nothing |

The backup **aborts on the first failing object** (any failure exits
non-zero via the error path). Parquet is written to a temp location and the
manifest is published only after every table is dumped and validated. With
`--jobs > 1` the manifest is identical to a sequential run (description
order, same row counts and sha256); on the first table error no new tables
are started, every `.tmp` file is removed and **no manifest is written**.
Parallel connections do not form one point-in-time snapshot — neither did
the sequential backup, which uses no snapshot transaction.

**Scoped backups.** `--include-object` / `--table-prefix` select which
objects the backup covers: every catalog step (types, columns,
constraints, indexes, modules, synonyms) is gated on the selection, so a
scoped description tree never contains out-of-scope objects, and a later
diff against a full snapshot narrows the full side to the scoped
`[coverage]` instead of reporting out-of-scope objects as drops. An
explicit selection is recorded as `[coverage]` in `meta.toml` (absent for
full backups), and a selection that matches **nothing** is an error — a
silent empty backup is never published. Missing prerequisites (e.g. a
selected procedure referencing an unselected type) are reported as
warnings instead of failing the backup.

**View column metadata.** For every view the backup captures the column
list from the live catalog (name, ordinal position, data type,
nullability) and marks the description `columns_origin = "catalog"`.
When the catalog query fails or a view exposes no columns, the backup
falls back to parser-provenance columns (`columns_origin = "parser"`)
and a warning names the view. The catalog is authoritative: two views
differ (in `diff`) by column metadata only when **both** sides are
catalog-origin; otherwise comparison falls back to name sequence.
Prisma generation maps catalog-origin view fields through the same
type mapping as tables; an unmapped type is an error naming the view.

### `restore`

Recreate the objects of a description directory in the live database, in
dependency order.

```
tsql-util restore <DESC_DIR | BACKUP.7z> [--strict] [--skip-data] [-j|--jobs <N>]
```

| Flag | Meaning |
| --- | --- |
| `--strict` | abort at the first failing object (or table load) instead of collecting failures |
| `--skip-data` | create objects only; do not load table data |
| `-j, --jobs <N>` | tables loaded concurrently, one database connection each |

Without `--strict`, collected failures are listed and the exit code is still
non-zero when anything failed.

**Data load.** After the objects are created, if the source has a
`manifest.toml` (a `backup` output) and `--skip-data` is not given, each
table's snapshot is loaded:

- only into tables **created by this restore run** — a table that already
  existed (or failed to create) is skipped with a reason, so restored rows
  never mix with existing data; nothing is ever deleted;
- only **complete** snapshots (partial ones are skipped), after checking
  every chunk file's sha256 and row count against the manifest — a chunked
  table's files stream as one row sequence;
- FK/CHECK constraints are disabled (`NOCHECK CONSTRAINT ALL`) during the
  load and re-validated afterwards (`WITH CHECK CHECK CONSTRAINT ALL`), so
  table order and self-referencing keys do not matter; a re-validation
  failure is reported for that table;
- single-chunk tables load in **one transaction** (a failure rolls back to
  empty); a table stored as several chunk files commits **one transaction
  per chunk**, so a mid-table failure rolls only the failing chunk back
  and reports the committed prefix (the table is known to be partially
  loaded; its constraints are left unchecked until the operator resolves
  it — a partially loaded table is never silently marked trusted);
- `IDENTITY_INSERT` only around tables with identity columns, bound
  parameters only, at most `min(1000, 2000 / columns)` rows per `INSERT`.

After the object summary it prints `loaded N tables (R rows), S skipped, F
failed` and one line per skipped or failed table. The source may also be a
`.7z` produced by `backup --archive`; it is extracted to a temp directory
that is always removed afterwards.

### `datasync`

Plan a keyed data change between two snapshots into a **migration bundle**
(SQL + `.data/` sidecars; **no MERGE**).

```
tsql-util datasync <SOURCE> <TARGET> -o <OUT_DIR> [-C <PROJECT>] [--table-prefix <PFX>] [-j|--jobs <N>]
```

| Flag | Meaning |
| --- | --- |
| `-o, --output <DIR>` | directory to write the migration bundle(s) into |
| `-C, --project <DIR>` | migration project dir holding `migrate.toml` (default: current directory) |
| `--table-prefix <PFX>` | plan only tables whose qualified/bare name starts with this prefix |
| `-j, --jobs <N>` | tables planned concurrently on worker threads (offline; no database) |

All keys configs are validated before any work starts. Versions follow the
table order, never thread timing, and output lines print in table order. If
any table fails, every bundle written by that run is deleted (no partial
bundle set).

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

The TUI's **project pane** (from the Migrate screen) shows three views of
one migration project: the migration files with their state (applied /
pending / drifted / missing / unknown), the generation history from
`_generation/`, and the database's applied-version history (or
`fresh target` / `unreachable` when the tracker probe finds no table or
cannot connect). On any applied version you can:

- **`a` — apply through**: preview and run every pending step up to and
  including the selected version;
- **`r` — revert to**: preview and roll back every applied version above
  the selected one (the selected version is kept);
- **`R` — revert all**: roll the database back to the baseline.

The preview lists the target label and the ordered steps; blocked plans
are shown with the block reasons (missing file, drift, irreversible
down, out-of-order state) and cannot be confirmed. Confirmation is a
typed `yes`; the run re-resolves the plan, and if another runner changed
the tracker since the preview the range stops and reports the change
instead of re-planning around it.

`migrate new` from the TUI follows the same outcomes as the CLI
(Published / Draft / NoChanges) and shows the artifact paths.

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
tsql-util migrate new <NAME> [-C <PROJECT>] [--from-source <DIR> --from-target <DIR>] [--author <WHO>] [--blank]
```

| Flag | Meaning |
| --- | --- |
| `-C, --project <DIR>` | migration project dir (default: current directory) |
| `--from-source` / `--from-target` | generate the up/down body from a description diff (must be passed together); wins over the `[snapshots]` pair in `migrate.toml` |
| `--author <WHO>` | author identity; defaults to `migrate.toml` `default_author` |
| `--blank` | write today's empty scaffold; ignores `[snapshots]` and refuses `--from-source`/`--from-target` |

Without flags, the input pair comes from the `[snapshots]` section of
`migrate.toml` (`source` = before, `target` = after — both or neither).
`--blank` ignores the pair. Every input mode is **fully offline**: no
database is ever connected to.

With a snapshot pair, `new` runs the authoring pipeline: scoped diff
under `[objects]` → human-readable report in `_diff/` → annotation-only
draft in `_drafts/` → SQL rendering (per-operation templates from
`[generation.templates]`, when configured) → validation → publish. The
outcome is one of:

- **Published** — the up section rendered completely; the runnable
  migration lands in `migrations/<version>_<slug>.sql` (legacy format:
  `-- migrate:up` / `-- migrate:down` markers, GO-delimited batches) and
  the draft is removed. A down section is published only when fully
  reversible; otherwise it carries the commented inverse plus one manual
  marker and reads as irreversible.
- **Draft** — the up section could not be fully rendered under the `warn`
  policy (`[generation] on_generation_error = "warn"`): the draft in
  `_drafts/` is rewritten with the rendered SQL and `-- tsql-util:manual`
  markers at every unresolved change, warnings go to stderr, nothing is
  published. Draft files end in `.draft.sql` and can **never** be
  discovered as runnable migrations.
- **NoChanges** — the snapshots are identical: report + record only.
- **Blank** — no pair (or `--blank`): today's empty scaffold.

Under the default **error** policy an incomplete up is refused with a
message listing the unresolved change ids and naming the report and draft
paths. Every attempt (published, draft, no-changes or failed) also writes
a generation record to `_generation/<run-id>.json`.

Authored downs are hand-written: an automatic down that cannot be proven
is **refused, never fabricated**.

#### `migrate snapshot`

Capture a database profile's selected schema into a snapshot slot —
schema only, no data, no manifest.

```
tsql-util migrate snapshot --from <source|target> --as <source|target> [-C <PROJECT>]
```

`--from` selects the connection profile `[database.source|target]` in
`migrate.toml` (which names the environment variable holding the
connection string — credentials never live in the project); `--as` picks
the `[snapshots].source|target` slot the description tree is written
into. The command refuses a profile captured into its own slot or an
empty destination **before connecting** (an existing non-empty snapshot
is never silently overwritten), prints `target database: <label>` before
connecting, and honors the `[objects]` scope. Snapshots captured this
way feed `migrate new` and its report/diff artifacts.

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

**Memory strategy per table.** Planning picks its path from the input size:
combined input rows above 2,000,000 — or any chunked snapshot — are planned
through a **bounded-memory external sort-merge**: both snapshots are sorted
by key into temporary run files (buffers of ~131k rows), merged with a
bounded fan-in, and joined key by key, so planning memory stays constant no
matter the table size (a 50B-row table plans like a 50k-row one). The
classified rows stream straight into the bundle's sidecar part files.
Smaller inputs stage in memory exactly as before. Both paths write the same
bundle format and the same fail-closed rules (duplicate keys, NULL keys,
removals without a soft-delete policy); the streaming path requires both
inputs to be complete Parquet snapshots — partial CSV extracts, which stay
small by construction, keep the in-memory planner.

## Migration bundle transfer (datasync output)

A data migration bundle is **two parts that always travel together**:

1. `<name>.sql` — the migration script, containing **no row values**. A
   `.sql` alone is not executable in SSMS.
2. `<name>.data/` — the sidecar directory: the three staging streams as
   Parquet files (`upserts.parquet`, `removed_keys.parquet`,
   `before.parquet`), plus `manifest.toml` with a **SHA-256 digest per
   file**. A stream written by the streaming planner may span several
   ordered part files (`upserts.part00001.parquet`, ...), each tagged in
   the manifest with its role (`upserts` / `removed_keys` / `before`);
   manifests without role tags (format 1) keep being read positionally.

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
