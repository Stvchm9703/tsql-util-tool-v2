# TSql Util Tool v2 (Rust)

rust rewrite of the original python `tsql-util-tool`; same goal, same target database (Microsoft SQL Server 2017, compatibility level 140), one binary, three faces: offline description/diff/generate, live backup/restore, and auditable data migrations, plus a terminal UI over all of them.

## Abstract
- to backup data and DDL from Microsoft SQL (2017), and check all related object's relationship, and save as a versioned description file, seperated by database object type (e.g. table, view table, store proc, function.),
- to recover the data and DDL to Microsoft SQL (2017); based on the description file, to recovery the database object recreation, in dependency order,
- for the description file, should record :
  - the database meta,
  - data type (`create type`)
  - synonym (`create synonym`)
  - database table, (`create table`),
  - view table, (`create view`)
  - index (`create index`)
  - function (`create function`)
  - procedure (`create procedure`)
- based on DDL file, to parse and generate the description file (TOML, canonical; raw SQL body is kept as-is),
- based on the description file, and based on provided template to generate DBO file (no specific programming language), plus prisma schema and data-dictionary emitters,
- sql migration, version check, dbo object check, and strategy for field alter / create / drop,
- data migration should include `if data not exist then insert, else update the keyed data to set value`, versioning in the header comment with developer info; delete is never physical — removed keys are soft-deleted (`status_column = deleted_value`),
- description also supports JSON/YAML input, and Excel/JSON data snapshots besides Parquet,
- live credentials come from `DATABASE_CONNECTION` (env or `.env`); never printed, never logged,
- data backup / restore / datasync run table-level work in parallel (`-j/--jobs`), and a backup can be shipped as one verified `.7z` archive (zip on backup, unzip on restore).

## CLI commands
one binary, `tsql-util-tool-v2.exe`; `--help` on every command.

offline (no database needed):
```
parse DDL_DIR -o OUTPUT --db-name NAME [--prisma PATH] [--pretty-body | --no-pretty-body]
  parse a directory of DDL .sql files into TOML descriptions; the pretty-body flags are accepted for compatibility and ignored (canonical TOML always keeps raw SQL)
diff SOURCE TARGET -o OUTPUT [--strict]
  migration SQL from SOURCE to TARGET descriptions; --strict refuses unreadable inputs and writes no output
generate DESC_DIR --template DIR -o OUTPUT
init-template -o OUTPUT
version-check SOURCE TARGET
  prints tool/source/target schema versions; exit non-zero on drift or mismatch
```

live (needs `DATABASE_CONNECTION`):
```
backup -o OUTPUT [--db-name NAME] [--table-prefix PREFIX] [--exclude-table PATTERN] [--skip-data] [--emit-sql] [-j|--jobs N] [--archive] [--chunk-rows N] [--split-tables] [--db-snapshot] [--plan-only]
  description tree + complete, validated Parquet snapshots; --emit-sql also exports object SQL (raw fallback with warning per object)
  --jobs: tables pulled in parallel, one connection each; --archive: pack into a verified OUTPUT.7z, then remove the directory
  --chunk-rows: plan first, then split a large table into ordered Parquet chunk files of at most N rows (default 10,000,000; 0 = one file); --plan-only prints the plan and writes nothing
  --split-tables: opt-in; a table larger than --chunk-rows is cut into contiguous clustered-key ranges (read from index statistics, no table scan), one job each, so one huge table no longer occupies a single worker — the ranges are read at different moments, so a split table is not one point in time; use --db-snapshot for one point in time
  --db-snapshot: opt-in; the run creates a SQL Server database snapshot (requires the CREATE DATABASE permission), backs up every table and every range from that one point in time, then drops the snapshot again — on success and on failure alike; the manifest records consistency = "snapshot"
  restore of a chunked table commits one transaction per chunk file; a failure reports the committed prefix
  datasync plans inputs over 2M rows (or chunked snapshots) through a bounded-memory external sort-merge; its bundle sidecars are chunked part files tagged by role
  backup / restore / datasync draw a live rich_rust dashboard on stderr (per-table bars, chunk counters, ETA, result table) when stderr is a terminal
restore DESC_DIR|BACKUP.7z [--strict] [--skip-data] [--exclude-table PATTERN] [-j|--jobs N]
  recreate objects in dependency order, then load table data from the backup's Parquet snapshots (only into tables created by this run; constraints re-checked after load); --strict aborts at first error
```

`-j/--jobs N`: 1 to max(1, 75% of logical cores), default 4 capped by that max; for backup/restore it is also the number of database connections.

data migrations (project-based; `migrate init` scaffolds `migrate.toml`, `migrations/`, `.gitignore` with `_diagnostics/` and `.env`):
```
migrate init [PROJECT] [--force]
migrate new NAME [-C PROJECT] [--from-source DIR --from-target DIR] [--author ID]
migrate up [-C PROJECT] [--continue-on-error]
migrate rollback | down [-C PROJECT] [--steps N]
migrate status [-C PROJECT] [--exit-code] [--quiet]
migrate load [-C PROJECT] [--schema PATH]
migrate history [-C PROJECT]
datasync SOURCE TARGET -o OUTPUT [-C PROJECT] [--table-prefix PREFIX] [--exclude-table PATTERN] [-j|--jobs N]
  keyed data change planned into a bundle (SQL + `.data/` sidecars, digests); no MERGE anywhere; tables planned on parallel threads, all-or-nothing
convert-csv SOURCE-CSV --table DESCRIPTION-TOML -o DEST --confirm-complete
  legacy complete CSV snapshot -> validated Parquet
```

interactive:
```
tui [--project DIR]
  ratatui terminal UI: every offline command, backup/restore with mandatory confirm, migration authoring with guarded execution (preview -> confirm; zero database writes on cancel; logical down requires typing `logical`; irreversible down is refused)
```

operator docs: `docs/rust-rewrite-usage.md` (full command/flag reference, compatibility inventory) and `docs/migration-guide.md` (rollout checklist).

## Work around tool
- rust (edition 2024, toolchain 1.100)
- `clap` (CLI, derive)
- `ratatui` + `crossterm` (TUI)
- `tokio` (async runtime, multi-thread)
- `tiberius` (ms-sql / tsql connector, SQL Server 2017 only)
- `serde` related (`serde-json`, `serde-yaml`, `toml`) for the versioned description model
- `arrow` + `parquet` for complete data snapshots; `calamine` / `rust_xlsxwriter` for Excel; legacy CSV via a built-in validated converter
- `sha2` digests for migration bundles (SQL + `.data/` transfer together, verified)
- `dotenvy` (+ a lenient fallback read) for `.env` connection settings
- `sevenz-rust2` (pure-rust 7z, LZMA2) for backup archives; no 7-Zip install needed

## notes
- target: SQL Server 2017 (compatibility level 140) only; never another engine, never a hard `DELETE` of data rows, never log row values or credentials,
- parallelism: `--jobs` opens that many SQL Server connections for backup/restore, so load on the server grows with it; `migrate up` stays on one connection (one transaction, one application lock),
- migration failure handling: everything in one transaction under an application lock; on failure full rollback, a redacted `_diagnostics/<run-id>.json` next to the project, and a best-effort failed row in the DB history table,
- live release gate: the tool is still NOT validated against a real SQL Server 2017 instance on this machine. The gate is the two live suites, `tests/live_transactions.rs` (transaction and session behavior) and `tests/live_roundtrip.rs` (every supported type survives backup and restore), run with `TSQL_TEST_DATABASE_URL` pointing at a DISPOSABLE SQL Server (never the production `.env` server): `cargo test --features live-tests --test live_transactions --test live_roundtrip -- --test-threads=1`; do not replace the python tool in production until that gate passes.
