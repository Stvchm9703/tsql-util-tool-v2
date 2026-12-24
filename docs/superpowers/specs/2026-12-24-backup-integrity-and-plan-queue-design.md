# Data integrity fixes and "plan and queue" backup

## Why

A review on 2026-12-24 found that backups silently lose data, restore and
migrations cannot work against a real SQL Server, and the parallel backup
leaves workers idle. Integrity comes first: a faster backup that drops values
is worthless.

## Evidence

- `snapshots/FMS_UAT__261223_1732`: all 118 `datetime` and 2 `date` columns are
  100% NULL (65 of the `datetime` columns are NOT NULL).
- Reproduced on SQL Server LocalDB: error 266 for `BEGIN TRANSACTION` through
  `sp_executesql`; temp tables and `IDENTITY_INSERT` lost when it returns;
  errors 273 (rowversion insert) and 257 (NULL into varbinary);
  `CREATE OR ALTER TYPE/SYNONYM` is a syntax error.
- Everything else is from reading the code.

## Decisions

| Topic | Decision |
|---|---|
| Unknown column value | Fail the backup. Never write NULL for something unread. |
| Session-level SQL | Sent as a plain batch; parameterised DML stays on `sp_executesql`. |
| Parallel work | One central job queue, largest first, one thread and one connection per worker. Always on. |
| Splitting a large table | Opt-in `--split-tables`, because ranges are read at different moments. |
| Exact point in time | Opt-in `--db-snapshot` (SQL Server database snapshot; needs CREATE DATABASE permission). |
| Output folder that already holds a backup | Refused. |
| Invalid UTF-16 text | Keep lossy decoding, warn with table and count. |
| Migration checks | Early check kept, repeated inside the lock with row locks. |
| File format | Unchanged. `manifest.toml` `consistency` may now also be `per-range` or `snapshot`. |

## Non-goals

- Resuming a partly restored table.
- Changing the on-disk layout or the manifest format version.
- Repairing backups already taken. They must be taken again.

## Done means

A table holding every supported type is backed up and restored into an empty
database, and `EXCEPT` in both directions returns no rows. A migration applies,
refuses a rerun and rolls back on a real SQL Server.
