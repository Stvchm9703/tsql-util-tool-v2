---
name: T7-P3A live view fields
description: Implementation notes, semantics and gotchas for T7-P3A (view output fields from catalog metadata)
type: project
---

# T7-P3A — Live view fields (done 2026-12-27, shared checkout, no commit)

## Surface
- `src/db/catalog.rs`: `Q_VIEW_COLUMNS` (exact spec text; contains substring `sys.columns` AND `o.type = 'V'`).
- `src/backup/extract.rs`: step 10 after `resolve_view_provenance` — catalog rows authoritative (name/order/type/nullability/ordinal=column_id), parser provenance merged per column iff exactly ONE same-named parser column (case-insensitive, `match sources[..] { [only] => .., _ => empty }`); query Err → ALL views `columns_origin=Parser` + per-view `progress::current().warn`, early `Ok(set)`; no rows per view → Parser + warning naming the view. No sp_refreshview, no view-row reads.
- `src/template/context.rs`: `ViewColumnCtx` + `ordinal/data_type/nullable` (Option, always-present keys, null renders empty under strict undefined); `ViewCtx.columns_origin: Option<ViewColumnsOrigin>`.
- `src/prisma/emit.rs`: `view_to_model -> Result`; Catalog-origin + Some(data_type) → `map_type` (err "view {s}.{n}: column ... has type ..."), `optional = nullable.unwrap_or(true)`, no TODO doc; else String placeholder + "TODO: verify type"; `build_prisma_schema` views loop with `?`. Model doc conditional on verified.
- `src/diff/changes.rs`: `pub(crate) fn view_columns_compatible` — full `columns ==` only when BOTH origins Catalog, else name-sequence; used by `diff_views`; `diff/detail.rs` imports it via `super::changes`.

## Gotchas that cost cycles
- **Offline parser provenance only traces bare identifier/CompoundIdentifier select items.** `UPPER(i.name) AS x` and `i.id + 1 AS x` get NO provenance (resolve_expr drops non-identifier exprs); a test asserting provenance for a function-wrapped alias fails with `""`. Aliased PLAIN columns (`i.name AS x`) do keep provenance. Don't "fix" the parser for this — fix the fixture.
- **`extract_object_refs` does not record `SELECT * FROM dbo.x` refs**, so `missing_prerequisites` is empty for such views in scoped runs — not a bug in P3A; don't assert on it.
- **Closure lifetime**: `let names = |v: &ViewDescription| -> Vec<&str>` fails E0311/E0597-style lifetime error; simplest fix: return `Vec<String>` (clone).
- **Fake marker ordering**: `Q_VIEW_COLUMNS` contains `sys.columns`; fakes must list the `o.type = 'V'` marker BEFORE plain `sys.columns` or the view-columns query receives the table rows (harmless but wrong). `o.type = 'V'` is unique vs `Q_MODULES`' `o.type IN` and `Q_COLUMNS`' `o.type = 'U'`.
- **CatalogFake gained `fail_on` markers + `new_failing(fail_on, responses)`** to simulate permission-denied query errors (checked before responses).
- `rtk`'s bash output summary banner ("PASS: 0 / FAIL: 9 failed") is SPURIOUS — always grep the raw `test result:` lines from a saved output file before trusting a result.
- Large `edit` payloads intermittently double-encode ("expected object, got string") — retry the exact same call, it usually succeeds second time.

## Verification
- Scoped: live_extract 9/9, schema_changes 6/6, schema_detail 6/6, prisma_view 1/1 (new file), template_parity 4/4, description_contract 9/9, adapters 2/2.
- Full `cargo test --no-fail-fast`: 306 passed / 0 failed / 35 suites (shared tree was sibling-clean at run time, no scratch copy needed).
- `cargo check --tests --features live-tests`: clean (live `view_fields_from_catalog` compiles; execution deferred to T7-P8A per spec — nested view over view + computed column + alias on scratch objects `t_live_vf`/`v_live_base`/`v_live_nested`).
- rustfmt --edition 2024 on all touched files; post-format check + core suites re-run green.
- Ledger: `task_ledger complete T7-P3A` → done.yml. Pre-existing sibling warnings untouched (prisma/emit.rs `is_known` dead code, migration_bundle.rs unused `Path`).
