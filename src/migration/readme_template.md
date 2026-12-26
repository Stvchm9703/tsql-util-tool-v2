# Migration project

This directory is a `tsql-util` migration project: it owns the schema
migration files applied to a SQL Server 2017 (compatibility level 140)
database, the snapshots they are authored from, and the local artifacts
produced while authoring them.

`migrate init` wrote this README and a starter `migrate.toml`; both are
yours to edit. The README below explains the whole workflow and every
`migrate.toml` setting, so it doubles as the project's operator manual.

## Purpose

The migration workflow is snapshot-driven: you capture the schema of two
databases (a before and an after state), ask the tool to describe the
difference, and let it generate the migration SQL between them. The tool
refuses to invent SQL it cannot prove safe — anything it cannot render
becomes a `-- tsql-util:manual` marker for a human to resolve. Applied
migrations are tracked in the database itself, so the same project can
be rolled forward with `migrate up` and rolled back with
`migrate down --steps N`, and the applied state can be audited with
`migrate status` and `migrate history`.

## Project layout

| Directory | Contents |
| --- | --- |
| `migrations/` | Published migration files (`<version>_<slug>.sql`), applied in version order. |
| `_snap/` | Conventional home for the snapshot pair (`[snapshots].source` / `[snapshots].target`); captured schema only, never data. |
| `_diff/` | Schema-diff reports (`<version>_<slug>.schema-diff.md`) written by `migrate new`. |
| `_drafts/` | Draft migrations (`<version>_<slug>.draft.sql`) that still carry unresolved manual markers. |
| `_generation/` | One JSON generation record per `migrate new` attempt (`<run-id>.json`), including failed ones. |
| `_diagnostics/` | Local failure traces of apply/rollback runs; gitignored, never share raw. |

`migrate.toml`, `.gitignore` (covers `_diagnostics/` and `.env`) and this
`README.md` sit at the project root. Drafts are never discovered as
runnable migrations: the `.draft.sql` extension is refused by the
migration file reader on purpose.

## Snapshots: source is the before state, target is the after state

Every authoring run compares exactly two schema snapshots:

- `[snapshots].source` — the **before** state (what the target database
  looks like today, or the baseline you migrate from);
- `[snapshots].target` — the **after** state (what it should look like
  once the migration is applied).

Capture either slot from its matching database profile with
`migrate snapshot`; `--from` names the profile, `--as` names the slot:

```
tsql-util migrate snapshot --from source --as source
tsql-util migrate snapshot --from target --as target
```

Each command prints the capture line
`capturing source (database.source) into snapshot source (<path>) as the before state`
(and the `target`/after equivalent) before connecting. Snapshots contain
schema only — no data, no credentials — and `[objects]` scoping applies
at capture time (see "Object selectors" below).

## Authoring: `migrate snapshot` and `migrate new`

1. Capture both slots as above (or point `[snapshots]` at any two
   description trees produced by `tsql-util backup`/`restore`).
2. Author the new migration:

   ```
   tsql-util migrate new add-account-code
   ```

   The snapshot pair comes from `[snapshots]` in `migrate.toml`.
   Explicit flags win over the config pair, but `--from-source` and
   `--from-target` must be passed together (both or neither):

   ```
   tsql-util migrate new add-account-code --from-source _snap/before --from-target _snap/after
   ```

   `--blank` writes an empty scaffold instead: it ignores the config
   pair, cannot be combined with `--from-source`/`--from-target`, and is
   refused together with them. `--author` overrides `default_author`.

3. Read the outcome printed by the command:

   - **Published** — every change rendered completely; the migration is
     live in `migrations/<version>_<slug>.sql` and the draft is gone.
   - **Draft** — some changes could not be rendered (only possible with
     `on_generation_error = "warn"`); `_drafts/<version>_<slug>.draft.sql`
     carries the rendered SQL plus `-- tsql-util:manual` markers.
   - **NoChanges** — the two snapshots are identical; only the report in
     `_diff/` and the record in `_generation/` are written, nothing is
     published.
   - **Blank** — the scaffold from `--blank`.

   Every outcome except Blank writes a generation record to
   `_generation/<run-id>.json` with the run's diagnostics.

## Finishing a draft

A draft is finished by hand, then published by hand:

1. Resolve **every** `-- tsql-util:manual <id> <reason>` line in the up
   section — the marker's `<id>` tells you which change it belongs to,
   the `<reason>` why the tool refused to invent the SQL.
2. Review the down section. A down that is empty, comment-only or still
   marker-carrying makes the migration irreversible on purpose; write a
   real inverse if you want `migrate down` to reach it.
3. Move the file to `migrations/` with the standard name — keep the
   version stamp and slug, drop the `.draft` extension:
   `_drafts/<version>_<slug>.draft.sql` becomes
   `migrations/<version>_<slug>.sql`. The version is a
   `YYYYMMDD_HHMMSS` stamp; the slug is lowercase `[a-z0-9_]`.

From that moment `migrate status` lists it as pending and `migrate up`
applies it in version order.

## Generation policy: `error` or `warn`

`[generation] on_generation_error` decides what `migrate new` does when
a change cannot be rendered safely:

- `"error"` (the default) — the run fails; the report and the
  generation record are still written, but no migration is published and
  no draft is kept.
- `"warn"` — the run publishes a Draft outcome instead: the rendered SQL
  plus manual markers, as described above.

Either way the generation record in `_generation/` carries the full
diagnostics (render failures, template messages, missing prerequisites).

## Templates

`[generation.templates.<operation>]` bindings in `migrate.toml` attach a
project template to one operation key, replacing the tool's default SQL
or adding a human message. Two files per binding:

- `sql` — a MiniJinja template whose output **replaces** the default
  renderer's statement for that change;
- `message` — a MiniJinja template whose output is appended to the
  generation messages (shown in the report and the run summary).

Templates are trusted project code, rendered with a strict MiniJinja
environment (undefined variables are errors, includes cannot leave the
project directory). A binding applies to **both directions**: the up
operation key names the forward operation, the down key the inverse
(`add_column` inverts to `drop_column` and back), and one `sql` template
serves both — write it to branch on `direction`.

The context variables every template sees:

| Variable | Meaning |
| --- | --- |
| `change` | The change identity: `id`, `kind`, `object`, `parent`, `action`, `depends_on`. |
| `direction` | `"up"` or `"down"`. |
| `before` | The before-side object detail as data, `null` when the side does not exist. |
| `after` | The after-side object detail as data, `null` when absent. |
| `quoted` | Pre-quoted identifiers: `schema`, `name`, `object` (all dotted parts), `parent` for columns and indexes. |

Example (`[generation.templates.alter_column]` with
`sql = "templates/alter_column.sql.j2"`):

```jinja
{% if direction == "up" %}
ALTER TABLE {{ quoted.parent }} ALTER COLUMN {{ quoted.name }} {{ after.data_type }};
{% else %}
ALTER TABLE {{ quoted.parent }} ALTER COLUMN {{ quoted.name }} {{ before.data_type }};
{% endif %}
```

The valid operation keys, by object kind:

- tables: `add_table`, `drop_table`, `alter_constraints`
- columns: `add_column`, `drop_column`, `alter_column`
- views: `create_view`, `alter_view`, `drop_view`
- procedures: `create_procedure`, `alter_procedure`, `drop_procedure`
- functions: `create_function`, `alter_function`, `drop_function`
- indexes: `create_index`, `alter_index`, `drop_index`
- types: `create_type`, `drop_type`, `swap_type`
- synonyms: `create_synonym`, `alter_synonym`, `drop_synonym`

Any other key under `[generation.templates]` is rejected at config load.

## Object selectors

`[objects]` scopes which database objects a snapshot capture (and the
generation from it) considers:

- `include` — case-insensitive glob patterns such as `dbo.Account*`;
  prefix `re:` for a regex, as in `re:^dbo\.(Account|Ledger)`;
- `exclude` — patterns subtracted from the include selection;
  **excludes always win**;
- an empty `include` selects **everything** (the default).

When a snapshot is captured with an explicit selection, its `meta.toml`
records the patterns as a `[coverage]` block. The `migrate new` report
marks coverage **verified** only when both sides carry matching coverage
records; a side without one is reported as operator-supplied (legacy
snapshot), and a scoped side is narrowed by the other side's record.
Supported-but-unselected objects referenced by a selected object are
reported as missing prerequisites instead of silently vanishing.

## Database profiles and credentials

`[database.source]` and `[database.target]` name the two databases the
workflow captures from. Each profile holds exactly one setting,
`connection_env` — the **name** of the environment variable that carries
the connection string at run time. Connection values are never stored in
the project, never written to `migrate.toml`, and `.env` is gitignored.
`migrate snapshot` resolves the profile, reads the variable and fails
naming the variable if it is unset.

## Applying: `up`, `down --steps`, apply-through and revert-to

- `tsql-util migrate up` applies every pending migration in version
  order, one connection, one transaction per migration.
  `--continue-on-error` keeps going after a failure but still reports it
  in the exit code.
- `tsql-util migrate down --steps N` (alias `rollback`) rolls back the
  last N applied migrations, newest first.
- `tsql-util migrate status` classifies every file as
  applied/pending/drifted/missing; `--exit-code`/`--quiet` are for
  scripts.
- Apply-through / revert-to: the TUI can plan and execute a range instead
  of "everything". Applying **through** a target version applies ALL
  versions up to and including the target (it refuses to skip a version
  missing from `migrations/` in between); reverting **to** a version
  rolls back exactly the tracker versions newer than the target and
  keeps the target applied. Both show the step plan first and refuse to
  run when the plan cannot be recomputed identically mid-run, so a
  concurrent apply cannot interleave.

Never edit an applied migration file: its checksum is recorded at apply
time and `status` will report it as drifted. Author a new migration
instead.

## History: generation log vs DB history

Two different logs, on purpose:

- `_generation/<run-id>.json` — the local **generation log**: one record
  per `migrate new` attempt (published, draft, no-changes or failed),
  with the SQL that was rendered, the diagnostics and the template
  messages. Local by design; read it with any JSON tool.
- `migrate history` — the **database history**: the append-only
  `__migration_history` table of what was actually applied or rolled
  back, by whom, when, and with which run ID. Failed runs appear here
  too, pointing at their `_diagnostics/<run-id>.json` trace.

## `migrate.toml` reference

Every setting, annotated. Keys shown with their defaults; commented-out
blocks are optional sections.

```toml
# Author stamped into new migrations and history rows; required
# (empty makes `migrate new` fail with a clear message until it is set
# or --author is passed).
default_author = ""

[engine]
# Target engine: SQL Server 2017 only.
kind = "sqlserver"
dialect = "tsql"
# Compatibility level; 140 is the only accepted value.
compatibility_level = 140

# Schema of the tracker/history tables (default "dbo").
# tracking_schema = "dbo"
# Applied-state tracker table (default "__migrations").
# tracking_table = "__migrations"
# Append-only history table (default "__migration_history").
# history_table = "__migration_history"
# Project-relative directory holding migration files (default "migrations").
# migrations_dir = "migrations"

# Optional project-level soft-delete defaults; per-table values win.
# audit_clock accepts "server_local" or "server_utc" (the default).
# [soft_delete_defaults]
# deleted_value = "D"
# actor = "migrate"
# audit_clock = "server_utc"

# One entry per table that may appear in a data sync.
# [[data_tables]]
# table = "dbo.Gizmo"                 # schema-qualified, required
# key_columns = ["GizmoId"]           # required, non-empty
# collation = "Latin1_General_CI_AS"  # optional, pinned per table
# [data_tables.soft_delete]
# status_column = "Status"            # required when soft_delete is set
# deleted_value = "D"
# actor = "migrate"
# audit_clock = "server_utc"
# created_by = "CreatedBy"            # optional audit columns
# created_on = "CreatedOn"
# modified_by = "ModifiedBy"
# modified_on = "ModifiedOn"

# Object scope for snapshot capture; see "Object selectors" above.
# [objects]
# include = ["dbo.*"]
# exclude = ["dbo.Audit*"]

# Snapshot pair for `migrate new`: source = before, target = after.
# [snapshots]
# source = "_snap/before"
# target = "_snap/after"

# Database profiles: NAMES of environment variables holding connection
# strings; values are never stored in the project.
# [database.source]
# connection_env = "MIGRATE_SOURCE_CONNECTION"
# [database.target]
# connection_env = "MIGRATE_TARGET_CONNECTION"

# Generation policy: "error" (default) or "warn"; see above.
# [generation]
# on_generation_error = "error"

# Per-operation templates; the binding applies to both directions.
# [generation.templates.alter_column]
# sql = "templates/alter_column.sql.j2"
# message = "templates/alter_column.md.j2"
```

See `docs/migration-guide.md` in the tool repository for the rollout
checklist, drift rules and rollback classes.
