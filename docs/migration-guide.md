# Migration & Rollout Guide — Python → Rust rewrite

An operator checklist for adopting `tsql-util-tool-v2` against SQL Server
2017 (compatibility level 140). All names, paths and outputs below are
synthetic examples.

## 0. Release status: the live gate comes first

**Do not replace the Python tool in production until the live SQL Server
2017 gate passes**: backup/restore and migration apply/rollback verified
end-to-end against a **disposable SQL Server 2017 test database** with
`cargo test --features live-tests` (requires `TSQL_TEST_DATABASE_URL`).
Until that gate is green, the Rust tool may be evaluated in parallel, not
swapped in.

## 1. Before you apply anything — dry run with `status`

1. Run the preflight dry run in the migration project directory:

   ```
   tsql-util migrate status
   ```

   Read the applied/pending/drifted/missing classification before every
   apply. `status` deliberately works without a database connection
   (everything shows as pending, with a stderr warning) — use it to review
   the plan offline.
2. In scripts or CI, use the machine-readable forms:

   ```
   tsql-util migrate status --exit-code     # non-zero when pending/drifted/missing
   tsql-util migrate status --quiet        # exit code only
   ```

3. Apply with `migrate up` only after reviewing the pending list. If a run
   must survive individual failures, `--continue-on-error` still reports
   the failures in the exit code.

## 2. Drift checks

- **Pending** — file exists locally, not recorded in `dbo.__migrations`.
  Expected for new work; this is what `up` will apply.
- **Drifted** — the applied file's content no longer matches the checksum
  (SHA-256 over the `migrate:up` section) recorded at apply time. Remedy is
  **never** to edit the applied file: author a *new* migration that contains
  the intended change. Editing an applied file breaks rollback classification
  and audit history.
- **Missing** — recorded in the tracker but the file is absent from
  `migrations/`. Restore the file from version control before doing
  anything else; a missing migration makes rollback unprovable.
- `version-check <SOURCE> <TARGET>` before `diff`: schema versions must
  match the expected version-2 descriptions; `unknown` (missing/unreadable
  `meta.toml`) is a hard stop, not a warning.

## 3. Rollback classes

`migrate rollback` (alias `down`) classifies each migration before doing
anything:

| Class | Meaning | Guard |
| --- | --- | --- |
| **Exact reversal** | a prior complete snapshot exists, so the down restores the exact before-state | normal confirmation |
| **Logical reversal** | the down undoes a soft-delete by restoring rows to their prior status | requires typing `logical` (not `yes`) at the prompt |
| **Irreversible** | no provable inverse exists | the TUI shows it as **unavailable**; the CLI refuses — automatic downs are never fabricated |

Rules of thumb:

- Data bundles (from `datasync`) are irreversible by design unless a
  `before.parquet` sidecar exists in the bundle.
- Never hand-edit a `.data` sidecar — the SHA-256 digest check will fail the
  run (fail-closed deployment).
- A data migration `.sql` alone is not executable; always transfer the
  `.sql` together with its `.data/` directory.

## 4. Inspecting a failed run

When a migration run fails (exit code 1):

1. Note the **run ID** printed on stderr.
2. List the history:

   ```
   tsql-util migrate history
   ```

   The append-only list shows the failed run and points at the local
   diagnostic file. The DB history row stays concise; details are local by
   design.
3. Open the detailed trace:

   ```
   <migration_project>/_diagnostics/<run-id>.json
   ```

   It contains the full error diagnostics, written atomically. Do not paste
   it into shared tickets if it may contain object names or volumes you
   consider sensitive; summarize instead.
4. Fix the cause (typically a drifted file or a failed object in the
   script), then re-run `migrate status` before retrying `up`.

## 5. Baseline and data-bundle rules

- `migrate load [--schema <PATH>]` executes a schema-only script in GO
  batches and then baseline-stamps **schema-only** migrations as applied.
  **Data bundles are never stamped as applied** — they must go through
  `migrate up` so their transaction and audit trail are real.
- Complete-Parquet/partial-CSV semantics: only `convert-csv
  --confirm-complete` output (or a fresh `backup`) counts as a complete
  snapshot. Old Python CSV backups are **not** complete by filename; run
  them through `convert-csv` first.
- Soft-deletion candidates come only from complete before/after snapshots;
  the tool never hard-deletes and never infers status values from column
  names.

## 5a. Backup, restore and parallel workers

- `--jobs N` on `backup`/`restore` opens N connections to the server. Start
  small (the default is 4) against production; raise it only on a disposable
  or idle server. `migrate up` always uses one connection.
- Prefer `backup --archive` for anything you keep or move: one verified
  `.7z` instead of a directory. Restore accepts the `.7z` directly.
- `restore` loads data only into tables it created in that run. Restoring
  over an existing database therefore loads nothing into existing tables —
  restore into an empty database when you want the data back, or pass
  `--skip-data` when you only want the objects.
- After a data restore, check the summary line (`loaded N tables (R rows),
  S skipped, F failed`) and resolve every skipped/failed table before use.

## 6. Rollout checklist (per environment)

1. [ ] Live SQL Server 2017 gate passed on a disposable database
       (`cargo test --features live-tests`) — otherwise stop here.
2. [ ] `tsql-util version-check` on source/target description trees passes.
3. [ ] `tsql-util migrate status` reviewed; nothing drifted or missing.
4. [ ] Dry-run artifacts (`diff` output) reviewed by a second operator.
5. [ ] Backup of the target taken (`tsql-util backup --archive`) and the
       `.7z` stored off the server.
6. [ ] `migrate up` applied; exit code 0.
7. [ ] `migrate status` shows everything applied, nothing drifted.
8. [ ] Smoke checks on the live objects done manually.
9. [ ] Rollback rehearsal: `migrate rollback --steps 1` on the disposable
       database verified *before* it is ever needed in production.
10. [ ] Keep the Python tool installed as fallback until one full production
        cycle has passed without incident.

## 7. Authoring new migrations (snapshot-driven workflow)

New schema migrations are authored from two schema snapshots, not
hand-written from scratch:

1. `tsql-util migrate init` scaffolds the project: `migrate.toml`,
   `migrations/`, a `.gitignore` and a `README.md` that documents this
   same workflow plus every config setting. The README is never
   overwritten — not even by `migrate init --force` (which only
   refreshes `migrate.toml`).
2. Capture the pair with `migrate snapshot --from <source|target> --as
   <source|target>`: `source` is the **before** state, `target` the
   **after** state; each profile's connection string is read from the
   environment variable named by `[database.<slot>].connection_env`.
3. `migrate new <name>` diffs the `[snapshots]` pair (or explicit
   `--from-source`/`--from-target`, which win over the pair) and either
   publishes a complete migration to `migrations/`, or — under
   `[generation] on_generation_error = "warn"` — writes a draft to
   `_drafts/` carrying `-- tsql-util:manual <id> <reason>` markers for
   every change it refuses to invent SQL for. Identical snapshots yield
   a report and a generation record only (NoChanges).
4. Finish a draft by resolving every manual marker in the up section,
   reviewing the down section, then moving the file to `migrations/`
   under the standard `<version>_<slug>.sql` name.
5. Audit authoring locally via `_generation/<run-id>.json` (what was
   rendered, what failed, template messages) — separate from
   `migrate history`, which reads the database's applied/rollback rows.

Operation-level SQL/message templates (`[generation.templates.<op>]`)
and object scoping (`[objects]` include/exclude, globs or `re:`
regexes, excludes win) are documented in the scaffolded README; prefer
editing a copy of that README over this guide for day-to-day reference.

## Never list

- Never run against anything but SQL Server 2017 / compatibility level 140.
- Never edit an applied migration file; author a new one.
- Never treat a partial CSV (or any Excel/JSON import) as a complete
  snapshot.
- Never hard-delete rows via hand-written SQL where the tool refused an
  unprovable down.
- Never log or share row values, credentials or diagnostic dumps from
  production.
