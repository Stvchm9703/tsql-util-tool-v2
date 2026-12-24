---
id: T6-P3A-I1
task: T6-P3A
title: "Removed-keys stub column _row fails preflight on real tables"
agent: worker
model: glm-5.3
effort: standard
created: 2026-12-24
---

# Issue T6-P3A-I1 — Removed-keys stub column `_row` fails preflight on real tables

## Task

- Task: T6-P3A — Restore loads what backup saved
- Task file: docs/tasks/T6/P3-A_restore_loads_what_backup_saved.mdx

## Execution

- Agent: worker (first flagged during T6-P2A; confirmed and narrowed during T6-P3A)
- Tool calls used: reading only; no shell available to the worker

## Task Summary

T6-P3A fixed restore's rowversion inserts, NULL-binary binding, constraint
re-validation and the type/synonym DDL. During it, the `_row` interaction
flagged by the T6-P2A worker was investigated and confirmed to be a
separate, pre-existing defect.

## Execution Result

All T6-P3A scope landed (commit bfb0dab, verified by the supervisor). The
`_row` defect was confirmed NOT rowversion-related and left out of that
task's scope, per its hard rules.

## Problem Summary

Facts, from source:

1. `src/data/bundle.rs` lines 802-806: when a plan removes ZERO keys, the
   bundle writer still publishes the removed-keys sidecar, giving it a stub
   column named `_row` "so every declared sidecar exists on disk".
2. `src/migration/runner.rs` `preflight` (step 5, live-column validation):
   every sidecar column of upserts, before AND removed keys must exist as a
   column of the live table, else `Err` "table {table} has no column {column}".
3. No real table has a column named `_row`. Therefore every data bundle
   whose plan removes zero keys — update-only bundles, pure-insert bundles,
   i.e. every bundle without a soft-delete op — is refused at preflight
   against every real table. Nothing is written; the refusal message names
   the synthetic column.
4. The offline suites do not catch this because the fixtures work around
   it: `tests/migration_down.rs` lines 809-824 add `_row` to the fake live
   table's column list, with the comment "The `_row` stub column exists
   because the bundle writer publishes an empty removed-keys sidecar with
   it."

## Error Log

```text
ToolError::Validation("table {table} has no column _row")   (by source reading; not captured from a live run)
```
