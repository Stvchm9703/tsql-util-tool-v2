# T-SQL Util Tool — Rust Rewrite Design

- **Date:** 2026-12-16
- **Status:** Approved (2026-12-16); implementation pending
- **Source of truth:** `C:\repos\tsql-util-tool-source` (implementation and tests, then approved specs); target: `C:\repos\tsql-util-tool-v2`

## Intent

Rewrite the existing Python utility in Rust so the team can inspect and migrate SQL Server 2017 databases, retain the established description/snapshot workflows, and operate the same capabilities through a CLI or TUI. Improve data migrations: keyed insert/update, safe soft-deletion for authoritative snapshots, auditable versioning, reliable rollback and inspectable transaction outcomes. Use a single SQL Server-aware SQL formatting boundary for backup and generated object scripts, without modifying original definitions when formatting fails.

This is a **project-sized rewrite**, not a request to change the Python repository. Existing source and target worktrees contain unrelated local/untracked changes; do not overwrite or stage them.

## Grounding and compatibility baseline

- Current commands: `parse`, `diff`, `backup`, `restore`, `datasync`, `generate`, `init-template`, `version-check`; `migrate init/new/up/rollback/down/status/load`. Some existing README claims describe work that was planned rather than implemented; test source code and fixtures before promising parity.
- Canonical interchange is the per-object TOML description tree (`meta.toml`, `tables/`, `views/`, `procedures/`, `functions/`, `indexes/`, `types/`, `synonyms/`), retaining raw SQL bodies. Actual description schema version is **2**; older documentation includes version-1 examples. Treat migration *file format* and description *schema* as distinct versions.
- Existing migration files use `<UTC timestamp>_<slug>.sql`, `-- migrate:up` / `-- migrate:down`, GO-delimited T-SQL batches, and SHA-256 over the up section. `dbo.__migrations` holds current applied state and its checksum; preserve legacy status/checksum behavior when reading old projects.
- Existing `datasync` compares two CSV snapshots and emits upsert-only `MERGE`; rows missing from target are left untouched. Legacy data encoding uses `__NULL__` and base64 binary; preserve via an explicit legacy importer, not a silent change of meaning.
- Snapshot metadata/header inventory only (no data rows inspected): EPOS_DEMO has `RecordStatus` + `CreatedBy/On` + `ModifiedBy/On` on 78/79 tables, and complete CSVs for 79 tables; FMS_UAT__261216_1026 has those fields on 63/67 tables but no data CSVs. `RecordStatus` commonly defaults to `'A'`. An EPOS procedure sets `RecordStatus = 'D'`; **do not infer** that `'D'` is universal, especially for FMS.
- SQL Server 2017 compatibility level 140 is the current execution target. Formatting may support other dialects only when explicitly paired with a corresponding supported engine; this rewrite does not promise other database executors.

## Decisions and approaches considered

| Decision | Alternative | Chosen and why |
| --- | --- | --- |
| SQL formatting | Normalize SQL on capture and persist changed TOML | **Format on SQL output**; preserves raw object definitions and avoids formatting-only diffs. |
| Formatting failure | Fail all backup/generation | **Export original unformatted SQL** with warning; output never contains a partially formatted script. Engine/dialect mismatch is a validation error, not a formatter failure. |
| Data DML | Reuse SQL Server `MERGE` | **Stage source rows; separate UPDATE, INSERT, and soft-delete UPDATE** in one migration transaction. Easier phase-level diagnosis, guards, and testing. |
| Data migration artifact | Embed all row values in a standalone SQL script | **Tool-managed SQL + checksum-bound data sidecars**; the runner binds staged values, making large migrations practical and diagnosable. A data migration `.sql` alone is not executable in SSMS. |
| Data formats | Treat all CSV/Parquet as authoritative | **Complete Parquet** vs **partial CSV** with explicit matching manifest metadata; no missing-key action for CSV. |
| Failed-operation diagnostics | Store full DB errors in a history table | **Local** `{migration_project}/_diagnostics`; DB stores concise migration history, not detailed error traces. |
| Data rollback | Always synthesize inverse DML, including hard deletes | **Use prior complete snapshot when available**; classify logical versus exact reversal, refuse unprovable automatic down. |

## Scope and boundaries

1. Preserve and port the existing offline and live behaviors, CLI surface, and source description compatibility; implement TUI workflows for all CLI commands, including migration versioning and template management. Legacy migration files remain supported; document the intentional backup-data format change (complete Parquet in the new workflow) and offer an explicit legacy CSV export/import path, without pretending old CSVs are complete by filename alone.
2. Canonical schema descriptions remain TOML. `serde` with `toml` handles them; JSON/YAML are explicit interchange/export adapters, not alternate implicit sources of truth. Parquet is the authoritative *complete data snapshot* format, CSV the *partial change set*. Deliver Excel/JSON data read/write as explicit import/export adapters before release, using a tested Excel crate if Polars alone cannot round-trip required types; neither conveys completeness or triggers soft-deletion, and unsupported SQL types fail explicitly rather than being silently coerced.
3. Preserve original SQL for stored procedures/functions/views and backup-extracted definitions. Do not promise that arbitrary T-SQL parses losslessly or that a generic formatter is a database parser.
4. Do not execute SQL against other engines, infer soft-delete status values from column names, hard-delete missing rows by default, silently convert complete legacy CSVs, auto-apply destructive schema diffs, or log row values/credentials.

## Rust architecture

- Start with one modular Rust crate (split into a workspace only when a real boundary requires it): `description` (typed schema/versioned reader-writer), `sql` (T-SQL parser/extractor, batch handling, dialect-aware output formatter), `schema_diff`, `backup`, `restore`, `data` (snapshot manifest, readers/validation, diff plan, SQL emitter), `migration` (authoring/repository/preflight/transaction/tracker/history/diagnostics), `template` (context/renderer), `cli`, `tui`.
- CLI (Clap) and Ratatui TUI call the **same service/use-case layer**. TUI previews planned operations, prompts for risky changes, displays version status/history and the corresponding local diagnostic reference; no duplicated business logic or shelling out to the CLI. Existing commands remain scriptable with stable exit codes and stderr for errors.
- Use Serde + `toml`/JSON (YAML adapter after support check); Polars/Arrow/Parquet and CSV readers behind streaming/typed input abstractions. Excel requires a tested dedicated adapter if Polars alone cannot round-trip the needed types. Choose a Jinja-compatible Rust renderer (e.g. MiniJinja) only after testing the existing Jinja filters, strict-undefined behavior, per-object output filenames, and template fixtures. `sqruff-lib` is a candidate for in-process lint/format (prove its API and T-SQL support against corpus first); a T-SQL-aware parser may be separate. Tokio for bounded concurrent I/O where useful, not parallel writes within one migration transaction.
- Early database-driver proof: test a SQL Server 2017 connection, TLS/auth settings, bound parameters, identity insert, multiple GO batches, error codes, transaction rollback, and table-valued/UDT cases. **Do not assume `sqlx` supports SQL Server**; evaluate a supported TDS or ODBC driver and isolate it behind a narrow DB interface. No database-specific generic framework for engines not in scope.

### Engine-to-dialect contract

`SqlServer{compatibility_level: 140}` maps to the T-SQL formatter and SQL Server executor. The engine is selected explicitly in project config and checked against live connection metadata before writes; no independent arbitrary dialect override, no generic/ANSI fallback on mismatch. In the future, a new engine requires its own parser/formatter/executor compatibility tests.

For SQL output from backup or SQL-generating templates: retain raw extracted/rendered text. Backup continues writing raw definitions in canonical TOML and gains an explicit `--emit-sql`/TUI export of per-object SQL sidecars; these sidecars and generated `.sql` template outputs run lint + format against the selected dialect. Preserve GO/module boundaries and reject transformations that cannot be validated against the T-SQL corpus, then write atomically. On parse, formatting, or post-format validation failure, write the *entire raw script* instead and warn with file/object/diagnostic ID; no partial rewrite. Lint findings without formatting failure are reported separately. Never format non-SQL template outputs. On output I/O failure, report an error rather than claim a successful fallback. Migration scripts are not silently reformatted after checksumming.

## Snapshot and data migration contract

Example metadata (illustrative, finalized by tests):

```toml
snapshot_format_version = 1
engine = "sqlserver"
dialect = "tsql"

[[tables]]
name = "dbo.AlertMessage"
mode = "complete"
format = "parquet"
path = "data/dbo.AlertMessage.parquet"
row_count = 123
sha256 = "..."
```

- A table manifest explicitly declares `complete/parquet` or `partial/csv`; format and mode must agree, the file must exist, schema and checksum/row count must validate, and an empty complete table is allowed only with a valid complete manifest. Header/schema metadata are checked against the corresponding TOML table description. A missing, truncated, or schema-only snapshot can **never** be interpreted as an empty authoritative table.
- Complete backup writes Parquet to a temp location and publishes its manifest **only after** the table is successfully dumped and validated. Report the isolation/consistency scope of the backup. Complete migration generation requires before and after complete Parquet for the selected table and checks that before-state still matches the live table for affected keys (and refuses unsafe drift). Only keys known in before and absent in after are candidates for soft-deletion; never delete unrelated live rows added since the snapshot. Full-table confirmation/preflight is required when completeness is asserted.
- Partial CSV lists keyed rows to upsert. Omitted keys are not deletions. A complete *before* snapshot is required to generate a meaningful automatic down for updates; otherwise mark irreversible. CSV uses a documented escaping/null/binary contract; do not ambiguously interpret literal `__NULL__` as NULL. Validate duplicate/non-null keys, missing required columns, type/precision, invalid encodings, generated/rowversion columns and identity behavior before emitting SQL.
- Existing complete CSV snapshots (e.g. EPOS_DEMO) need an **explicit conversion/verification workflow** to complete Parquet and a manifest, with provenance preserved. Never infer completeness merely because the older backup command generated a CSV. FMS schema-only snapshots cannot be data migration inputs without data.
- Per-table config requires explicit `key_columns` and, where soft-delete is desired, the status column, deleted value, audit-column mapping and migration actor policy. The default soft-delete profile requires `RecordStatus`, `CreatedBy`, `CreatedOn`, `ModifiedBy`, and `ModifiedOn`; alternate names require explicit mappings. Validate types/nullability and names against the description and, before execution, against live metadata. For complete-snapshot removed keys: if required status/audit policy is absent or invalid, **fail preflight for that table** rather than hard-delete or silently skip. Repeated soft-deletes are idempotent and only touch rows not already in the requested state. Do not overwrite created-by/on audit fields on an existing row; handle modified-by/on on soft-delete using the configured actor/time policy.
- Build a deterministic change plan: unchanged rows ignored; target-only keys INSERT; shared keys with changed *mutable* values UPDATE; before-only keys soft-delete **only** for complete Parquet. The generator produces an inspectable migration `.sql` plus a versioned **bundle manifest and operation-specific sidecars** (upsert rows, removed keys, and prior values needed for down). These sidecars are not themselves authoritative complete snapshots: their mode and role are distinct from snapshot inputs. The SQL describes typed staging tables and separate update/insert/soft-delete operations but contains no literal row payloads. At apply time, the tool binds sidecar values into staging tables in bounded chunks (not an unbounded VALUES clause); update by key, insert guarded by key-not-exists with concurrency protection, and soft-delete explicit missing keys. Validate/quote identifiers and check affected row counts; error at the first inconsistent phase.
- Down restores old values/status/audit fields for rows that existed before using the before snapshot. For keys inserted by up on a soft-delete table, an optional **logical rollback** marks them deleted; it does not restore physical absence and must be visibly labeled as such. Otherwise the generated migration is marked irreversible and the runner refuses automatic `down`. No automatic hard DELETE. An explicit, reviewed custom `down` remains possible.

## Migration files, application and observability

New files retain the legacy `<UTC timestamp>_<slug>.sql` naming convention and section markers. Data migrations additionally own a same-version sidecar directory with a manifest and staged up/down input files. Bundle files are immutable and digest-checked; copying just the SQL file is insufficient for execution. Illustrative project layout:

```text
migrate.toml                          # engine, dialect-derived settings, keys and audit policy
migrations/
  20261216_120000_sync_accounts.sql  # inspectable DML, no raw row payloads
  20261216_120000_sync_accounts.data/
    manifest.toml                     # artifact roles, types and SHA-256 digests
    upserts.parquet                   # staged inserts and changed rows (not a full snapshot)
    removed_keys.parquet              # absent keys only when inputs were complete snapshots
    before.parquet                    # prior values for down when available
_diagnostics/                         # local, Git-ignored, redacted attempt records
```

The `data/` sidecars are operation-specific, not authoritative complete table snapshots; retain the hashes of the original complete snapshot/CSV patch in the bundle manifest. The SQL has a validated comment header:

```sql
-- migration-format: 2
-- version: 20261216_120000
-- author: developer-id
-- engine: sqlserver
-- dialect: tsql
-- kind: schema|data|mixed
-- rollback: exact|logical|irreversible
-- source-snapshot: <manifest digest or none>
-- target-snapshot: <manifest digest or none>
-- data-bundle: <relative manifest path or none>
-- migrate:up
-- runner stages checksum-validated sidecar rows into #upserts/#removed before these DML batches
-- UPDATE existing rows by key from #upserts; INSERT absent keys from #upserts;
-- UPDATE status/audit columns by key from #removed only for complete snapshots
-- GO at valid batch boundaries; runner supplies actor/status via bound parameters
-- migrate:down
-- runner stages before-image sidecar rows before reversal, if available
```

The filename is the authoritative version; header version must match. Author is supplied by CLI/TUI/project config and recorded for audit. New-format identity includes the SQL content, bundle manifest and ordered sidecar digests under a documented UTF-8/line-ending/checksum policy and `checksum_kind`; absent or modified sidecars fail preflight before any write. Legacy files retain the existing up-section checksum algorithm and remain readable, with careful tracker table upgrade/backfill. The TOML description `schema_version` and migration `migration-format` are independent. Detect duplicate versions and applied checksum drift before running. Sidecars can contain sensitive data: restrict local permissions, do not commit live-data bundles by default, and define an explicit secure transfer process for teams before production use.

Each migration runs serially under a SQL Server application lock and one transaction, including its applied-state tracker write and successful history event. Preflight validates schema, files, bundle hashes, status mapping, snapshot hashes, live version, keys, and rollback policy **before** mutation. The runner stages validated sidecar data through bound parameters in the same session/transaction that executes the SQL; tool-managed data migrations cannot run standalone in SSMS. Schema-only migrations with no sidecars retain their normal SQL-script execution path. GO is a client-side batch separator; split safely outside comments/string literals, preserve first-in-batch procedure rules, and report unsupported SQLCMD directives instead of executing them incorrectly. Identity insert, temp objects and cleanup remain session-scoped and must be cleaned on failure. Roll back the entire migration on first failing phase; do not report partial success. Preserve current `migrate load` baselining behavior with an explicit history event. By default stop on error; any continue-on-error remains opt-in and occurs only after rollback/cleanup.

- Tool-managed runs write one structured, redacted record per run/attempt to `{migration_project}/_diagnostics/`, using an atomic file write and stable run ID: version, author, direction, phase, table, batch number, SQLSTATE/native error if available, timestamp, outcome and counts. This project-local directory is ignored by default by Git and created with restricted permissions. Include no connection strings, credentials, raw row values or arbitrary SQL literals. If the diagnostic write fails, stderr still reports the migration failure and the logging failure. SQL executed manually outside the tool cannot produce tool diagnostics.
- Keep `dbo.__migrations` (or configured schema/table) as current applied state. Add a separate **append-only migration history table**, e.g. `dbo.__migration_history`: run ID, version/name, author, direction, checksum kind/value, started/finished timestamps, outcome, table/phase and affected-row counts, diagnostic run ID. Successful events are written in the migration transaction; after an execution failure is rolled back, attempt a concise failure-history event in a **new transaction** if the connection is usable. Full failure detail remains local. The local record is authoritative when the DB is unavailable; never claim an absent DB event was stored. History is queryable through CLI and TUI, with applied-state reconciliation tests.
- Redact paths/SQL in shared DB summaries as appropriate; validate `_diagnostics` permissions and avoid printing sensitive snapshots or exporting their row contents in failure logs.

## CLI/TUI parity and delivery sequence (roadmap, not the implementation task plan)

1. **Feasibility gates:** source command/test inventory; corpus from representative, non-sensitive description/SQL fixtures; T-SQL parser/`sqruff-lib` proof; SQL Server 2017 driver/transaction proof; Parquet data-type/streaming and Excel adapter proof. Record supported and unsupported constructs; do not claim parity until verified.
2. **Offline core:** typed version-2 TOML descriptions and legacy-reader tests; object parse/diff/dependency ordering, SQL generation with raw-body preservation, Prisma and template filters/context; unit/golden tests against Python output where applicable. Fix known limitations separately with explicit acceptance tests (table types, view alters, auto-named constraints, type swaps).
3. **Live core:** database connection, DDL extraction, Parquet backup, restore in dependency order, live integration tests on SQL Server 2017 and fixtures including GO/identity/table types; schema-only backup remains supported.
4. **Migration/data:** manifest and CSV patch readers, explicit legacy conversion, immutable SQL+data migration bundles with bound staging, keyed DML and soft-delete, exact/logical/irreversible down handling, tracker compatibility, history and local diagnostics, schema/data combined ordering. SQL Server integration tests exercise missing/tampered sidecars, conflicts, rollback and error phase attribution.
5. **Interfaces and release:** Clap parity for every Python command/flag (document intentional changes), Ratatui parity using shared services, progress/cancellation/confirmation/preview, migration version/history and template generation; Excel/JSON data import-export, packaged binaries, migration guide and side-by-side comparison on sample projects. Run parity fixtures and smoke/negative tests before replacing Python in any environment.

### Acceptance tests and safety gates

- Legacy TOML v2 round-trips and rejects unsupported versions; v1 is either explicitly converted or rejected with clear guidance. Old migration files/checksums/status remain stable; new headers and history remain consistent through up/down/load.
- Golden SQL Server 2017 tests: procedures/views/functions/types/synonyms, GO-containing bodies, aliases, dependencies, strings/comments; formatting failure exports raw script exactly (no partial format) and emits warning; dialect mismatch fails before output/execution.
- Complete Parquet vs partial CSV same input rows yield different **missing-row** behavior; incomplete/empty-without-manifest/wrong-mode snapshots fail closed. A generated data migration requires the matching sidecars, rejects modified/missing bundle members before a transaction, and never puts raw row values into its SQL file or diagnostics. Verify duplicate keys, NULLs, quotes/brackets, identity, binary, Unicode/decimal/date values, large batches and schema drift.
- Integration tests: insert existing/new keys; soft-delete missing keys only with configured audit fields; no hard deletes; transactional failure in update/insert/soft-delete/tracker causes full rollback, local diagnostic persists, DB failure event is best-effort; status/history agree after retry and down. Source-only/touched-but-drifted live rows never silently change.
- Explicit reversible update down restores previous state; logical down for inserted keys is clearly warned and does not claim exact restoration. Missing before state or missing status policy refuses automatic down/soft-delete rather than improvising.
- Performance checks on realistic snapshot sizes with bounded staging/memory; verify secure output paths, redaction and local file permissions. TUI screens cover every CLI operation and display the same preflight/diagnostics/history as CLI.

## Builder choices to verify, not predetermined dependencies

Confirm the maintained versions and actual capabilities of `sqruff-lib`, candidate T-SQL parser, SQL Server TDS/ODBC driver, Polars Parquet/CSV, Excel/JSON adapters, template engine, and Ratatui/Clap before committing dependencies. Feasibility gate failure changes the chosen adapter, not the user-visible contract. Preserve reproducible fixtures without including sensitive snapshot rows in the new repository.

## Approved operational assumptions

- **Newly inserted rows are only logically undone** (soft-deleted on `down` when configured), not physically removed; history/CLI/TUI label this clearly.
- Failure **details stay local** while DB history records concise success/failure attempt summaries. A DB outage may leave a local-only failure record, not a fictional DB history row.
