# Rust Offline Core Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the Python offline description, parsing, diff, generation, and version-check flows with a tested Rust library and CLI.

**Architecture:** Begin with one modular Rust crate; keep raw T-SQL bodies in versioned TOML descriptions. Pure modules supply both the CLI here and the later live, migration, and TUI plans; no database dependency is required to run this plan's tests.

**Tech Stack:** Rust edition 2024; Serde/`toml`, Clap, a verified T-SQL parser and Jinja-compatible renderer; `sqruff-lib` only after a fixture-based compatibility test.

**Spec:** `docs/superpowers/specs/2026-12-16-rust-rewrite-design.md`

## Global Constraints

- Source behavior and fixtures: `C:\repos\tsql-util-tool-source`; read only, do not copy private snapshot rows. Target Cargo skeleton is untracked: do not overwrite unrelated user files.
- SQL Server 2017, compatibility level 140; `Engine::SqlServer { compatibility_level: 140 }` is the only supported execution/dialect pairing.
- Canonical descriptions are one TOML file per object, `meta.toml` schema version **2**; stored SQL remains raw. Description version, migration-format version, and snapshot-format version are distinct.
- Default flow: write failing Rust test → run and see failure → minimal implementation → run focused and affected tests → commit only task-owned paths; use `cargo fmt --check`, `cargo clippy --all-targets --all-features`, `cargo test` at phase gates.
- SQL formatter failure exports the *entire* original SQL and warns; engine/dialect mismatch is an error. No silent SQL coercion or unvalidated file output path.

## Review Focus

1. `GO` inside a stored-procedure string or comment is **not** a batch break — Task 2 `go_inside_string_or_comment`.
2. Unknown/corrupt description version must never make `diff` emit DROP statements — Task 3 `bad_input_cannot_become_drop`.
3. A formatter that cannot handle one T-SQL construct leaves **every byte** of that script as originally rendered — Task 5 `format_failure_exports_original`.
4. View aliases, `*`, synonyms and view-of-view provenance must not disappear during parsing — Task 2 `view_alias_provenance`.
5. A template with an object name that escapes the output directory must fail before writing outside it — Task 6 `generated_path_cannot_escape_root`.

## File map and shared interfaces

- `Cargo.toml`, `src/lib.rs`, `src/error.rs`: dependencies, exported modules, common `ToolError`.
- `src/description/{mod,model,read,write}.rs`: `DescriptionSet`, `Engine`, object types and version-2 TOML reader/writer.
- `src/sql/{mod,batch,parse,format}.rs`: client-side GO handling, DDL interpretation preserving raw SQL, output-only formatter.
- `src/diff/{mod,changes,emit}.rs`: typed changes, dependency order, SQL Server 2017 SQL.
- `src/template/{mod,context,render}.rs`, `src/prisma/{mod,model,emit}.rs`: existing template and Prisma behavior.
- `src/usecases/offline.rs`, `src/cli.rs`, `src/main.rs`: use-case orchestration and thin Clap dispatch, later extended without duplicating core logic.
- `tests/*.rs`: sanitized fixtures and contract tests corresponding to the modules. Avoid importing raw production snapshots into the target repository.

All public functions in this plan return `Result<_, ToolError>` unless shown otherwise. Keep module API names below stable for later plans; add data/DB/TUI modules later, not now.

---

### Task 1: Versioned descriptions and typed object model

**Files:** Create `src/lib.rs`, `src/error.rs`, `src/description/{mod,model,read,write}.rs`, `tests/description_contract.rs`; modify `Cargo.toml`.
**Interfaces:** Export `DESCRIPTION_SCHEMA_VERSION: u32 = 2`, `Engine::SqlServer { compatibility_level: u16 }`, `Engine::from_config_pair(kind: &str, dialect: &str, level: u16) -> Result<Engine, ToolError>`, `DescriptionSet::engine() -> Result<Engine, ToolError>` (derived from its metadata), `TableDescription`, `DescriptionSet`, `read_description(root: &Path) -> Result<DescriptionSet, ToolError>`, `write_description(root: &Path, set: &DescriptionSet) -> Result<(), ToolError>`. Model tables, columns/constraints, views with structured provenance, procedures/functions raw bodies, indexes, types and synonyms. Consult source `schema/` and `describe/` plus `tests/describe/`.

- [ ] **Step 1: Write failing tests** `round_trip_v2_preserves_raw_sql` asserts `write_description` then `read_description` preserves `"SELECT 1\r\nGO\r\n"`, `schema_version == 2`, view provenance and per-object paths; `rejects_schema_v1_or_unknown` asserts `read_description(&root).is_err()` for version 1/unknown; `engine_pair_rejects_mismatch` asserts `assert!(Engine::from_config_pair("postgres", "tsql", 140).is_err())`; round-trip asserts `assert_eq!(read_description(&root)?.engine()?, Engine::SqlServer { compatibility_level: 140 })`.
- [ ] **Step 2: Run red** `cargo test --test description_contract` → FAIL due to missing API.
- [ ] **Step 3: Implement** the exact interfaces above with Serde TOML, rejecting unknown versions and path escapes before any write.
- [ ] **Step 4: Run green** `cargo test --test description_contract && cargo fmt --check && cargo clippy --all-targets --all-features` → PASS.
- [ ] **Step 5: Commit** `git add Cargo.toml Cargo.lock src/lib.rs src/error.rs src/description tests/description_contract.rs && git commit -m "feat: model versioned SQL descriptions"`.

### Task 2: GO-aware parsing, dependency ordering and lossless bodies

**Files:** Create `src/sql/{mod,batch,parse}.rs`, `tests/sql_parse.rs`; modify `src/lib.rs`.
**Interfaces:** `split_go_batches(script: &str) -> Result<Vec<SqlBatch>, ToolError>`, `SqlBatch { sql: String }`, `parse_ddl_dir(root: &Path, db_name: &str) -> Result<DescriptionSet, ToolError>`. `GO n`/unknown sqlcmd directives fail clearly unless explicitly supported; preserve raw body, schema qualification and dependency graph. Reference source `parse/orchestrator.py`, `parse/dependency.py`, `parse/view_columns.py` and tests.

- [ ] **Step 1: Write failing tests** `go_inside_string_or_comment` asserts only line-isolated real `GO` splits; `view_alias_provenance` asserts an `ipc.*` aliased table and a synonym/view-of-view yield ordered resolved columns; `unsupported_directive_fails` asserts no partial parse output; e.g. `assert_eq!(split_go_batches("SELECT 'GO';\nGO\nSELECT 2;")?.len(), 2)`.
- [ ] **Step 2: Run red** `cargo test --test sql_parse` → FAIL on missing parser/splitter.
- [ ] **Step 3: Implement** these parser/batch interfaces, keeping unparseable object SQL verbatim or reporting unsupported extraction rather than inventing DDL.
- [ ] **Step 4: Run green** `cargo test --test sql_parse && cargo test --test description_contract` → PASS.
- [ ] **Step 5: Commit** `git add src/lib.rs src/sql tests/sql_parse.rs Cargo.toml Cargo.lock && git commit -m "feat: parse T-SQL descriptions without losing bodies"`.

### Task 3: Strict schema change calculation

**Files:** Create `src/diff/{mod,changes}.rs`, `tests/schema_changes.rs`; modify `src/lib.rs`.
**Interfaces:** `SchemaChange` (table/column/index/object/type add, drop, replace and type-swap cases), `diff_sets(before: &DescriptionSet, after: &DescriptionSet) -> Result<Vec<SchemaChange>, ToolError>`, `diff_dirs(before: &Path, after: &Path, strict: bool) -> Result<Vec<SchemaChange>, ToolError>`, `check_description_versions(before: &Path, after: &Path) -> Result<(), ToolError>`. Source `diff/{loader,pipeline,table_diff,object_diff,index_diff,type_diff,version}.py`.

- [ ] **Step 1: Write failing tests** `bad_input_cannot_become_drop` corrupts one object TOML and asserts strict diff errors without changes; `changed_table_type_is_swap` asserts dependent procedures included; `auto_named_constraint_is_not_noisy` expects no change for an auto-generated constraint-name variation alone; `version_mismatch_blocks_diff` asserts v1/v2 mismatch errors; e.g. `assert!(diff_dirs(&bad, &good, true).is_err())`.
- [ ] **Step 2: Run red** `cargo test --test schema_changes` → FAIL on missing diff interfaces.
- [ ] **Step 3: Implement** typed, deterministic changes; strict mode must fail closed, and non-strict mode must never turn unreadable objects into implied drops.
- [ ] **Step 4: Run green** `cargo test --test schema_changes && cargo test --test description_contract` → PASS.
- [ ] **Step 5: Commit** `git add src/lib.rs src/diff tests/schema_changes.rs && git commit -m "feat: compute safe ordered schema changes"`.

### Task 4: SQL Server schema emitter

**Files:** Create `src/diff/emit.rs`, `tests/schema_emit.rs`; modify `src/diff/mod.rs`.
**Interfaces:** `emit_schema_sql(changes: &[SchemaChange]) -> Result<String, ToolError>`; deterministic GO/batch ordering; CREATE/ALTER/DROP for supported kinds, dependent type five-step swap, correct quoted identifiers. Source `diff/sql_emitter.py`, `tests/diff/` and documented known defects in `docs/plans/`.

- [ ] **Step 1: Write failing tests** `view_alter_uses_valid_batch` asserts `ALTER VIEW` starts its batch; `type_swap_preserves_dependents` asserts staged order; `quote_identifier_escapes_bracket` expects `a]b` → `[a]]b]`; e.g. `assert!(emit_schema_sql(&changes)?.contains("[a]]b]"))`.
- [ ] **Step 2: Run red** `cargo test --test schema_emit` → FAIL on missing emitter.
- [ ] **Step 3: Implement** the signature above, returning explicit unsupported-change errors instead of incomplete destructive SQL.
- [ ] **Step 4: Run green** `cargo test --test schema_emit && cargo test --test schema_changes` → PASS.
- [ ] **Step 5: Commit** `git add src/diff tests/schema_emit.rs Cargo.toml Cargo.lock && git commit -m "feat: emit dependency-safe SQL Server DDL"`.

### Task 5: Dialect-bound output formatter with raw fallback

**Files:** Create `src/sql/format.rs`, `tests/format_output.rs`; modify `src/sql/mod.rs`, `Cargo.toml`.
**Interfaces:** `FormattedSql { sql: String, warning: Option<String> }`, `format_sql_or_original(raw: &str, engine: &Engine) -> Result<FormattedSql, ToolError>`. Prove candidate `sqruff-lib` supports corpus T-SQL (`GO`, modules, comments) before choosing its version; formatter does not own DDL parsing.

- [ ] **Step 1: Write failing tests** `format_failure_exports_original` passes a deliberately unsupported T-SQL body and asserts `assert_eq!(output.sql, raw)` and `assert!(output.warning.is_some())`, including CRLF/GO; `sqlserver_selects_tsql` checks formatter selection from `DescriptionSet::engine()`; `mismatched_engine_is_error` asserts `assert!(Engine::from_config_pair("sqlserver", "postgres", 140).is_err())` before any export.
- [ ] **Step 2: Run red** `cargo test --test format_output` → FAIL on missing adapter.
- [ ] **Step 3: Implement** formatter plus post-format batch-boundary validation and all-or-nothing fallback. Record chosen crate/version and unsupported fixture in module docs; no other dialect executor is introduced.
- [ ] **Step 4: Run green** `cargo test --test format_output && cargo test --test sql_parse` → PASS.
- [ ] **Step 5: Commit** `git add src/sql Cargo.toml Cargo.lock tests/format_output.rs && git commit -m "feat: format T-SQL output with original fallback"`.

### Task 6: Template generation and safe output paths

**Files:** Create `src/template/{mod,context,render}.rs`, `tests/template_parity.rs`; modify `src/lib.rs`, `Cargo.toml`.
**Interfaces:** `generate_templates(set: &DescriptionSet, template_dir: &Path, output_dir: &Path) -> Result<Vec<PathBuf>, ToolError>`; existing context keys `tables/views/procedures/functions/synonyms/indexes/types`, strict undefined, filters `csharp_type/python_type/pascal_case/snake_case`, and `{{ table.name }}`-style per-object paths. Resolve dialect via `set.engine()` from Task 1 and format only generated `.sql` using Task 5's adapter.

- [ ] **Step 1: Write failing tests** `renders_object_template` asserts per-object output name/content; `generated_path_cannot_escape_root` rejects `../` and malicious object names before writing; `sql_template_format_failure_keeps_rendered_body` asserts full rendered original fallback while Markdown remains untouched; e.g. `assert!(generate_templates(&malicious_set, &templates, &dest).is_err())` for an escaping object-name path.
- [ ] **Step 2: Run red** `cargo test --test template_parity` → FAIL on missing renderer.
- [ ] **Step 3: Implement** Jinja-compatible renderer chosen against source `generate/` fixtures and secured output path handling.
- [ ] **Step 4: Run green** `cargo test --test template_parity && cargo test --test format_output` → PASS.
- [ ] **Step 5: Commit** `git add src/lib.rs src/template tests/template_parity.rs Cargo.toml Cargo.lock && git commit -m "feat: port template generation safely"`.

### Task 7: Prisma and data dictionary parity

**Files:** Create `src/prisma/{mod,model,emit}.rs`, `tests/prisma_parity.rs`; modify `src/lib.rs`, `src/template/mod.rs`.
**Interfaces:** `render_prisma(set: &DescriptionSet) -> Result<String, ToolError>`; `render_data_dictionary(set: &DescriptionSet) -> Result<String, ToolError>`; preserve source `prisma/{mapper,emitter}.py`, `generate/data_dictionary.py` semantics and test fixtures.

- [ ] **Step 1: Write failing tests** `prisma_emits_view_fields_and_types` asserts representative table/view/type output; `dictionary_lists_qualified_objects` asserts table and column listing with deterministic order; e.g. `assert!(render_data_dictionary(&set)?.contains("dbo.Users"))`.
- [ ] **Step 2: Run red** `cargo test --test prisma_parity` → FAIL on missing emitters.
- [ ] **Step 3: Implement** emitters using Task 1 model; report unsupported SQL types explicitly instead of emitting invalid Prisma.
- [ ] **Step 4: Run green** `cargo test --test prisma_parity && cargo test --test template_parity` → PASS.
- [ ] **Step 5: Commit** `git add src/lib.rs src/prisma src/template tests/prisma_parity.rs && git commit -m "feat: port Prisma and dictionary generation"`.

### Task 8: Offline use cases and Clap commands

**Files:** Create `src/usecases/{mod,offline}.rs`, `src/cli.rs`, `tests/cli_offline.rs`; modify `src/lib.rs`, `src/main.rs`, `Cargo.toml`.
**Interfaces:** `parse_to_dir(ddl: &Path, dest: &Path, db_name: &str) -> Result<(), ToolError>`, `diff_to_sql(before: &Path, after: &Path, strict: bool) -> Result<String, ToolError>`, `version_check(before: &Path, after: &Path) -> Result<(), ToolError>`. Clap commands: `parse DDL-DIR -o OUTPUT --db-name NAME [--prisma PATH]` (accept legacy `--pretty-body`/`--no-pretty-body` but document that canonical TOML always stores raw SQL; formatted SQL is a separate export), `diff SOURCE TARGET -o OUTPUT [--strict]`, `generate DESC-DIR --template DIR -o OUTPUT`, `init-template -o OUTPUT`, `version-check SOURCE TARGET`; preserve source `src/tsql_util/cli.py` exit semantics, document intentional changes.

- [ ] **Step 1: Write failing tests** `offline_command_smoke` asserts `parse` → `diff` → `generate` output and command help, and `version-check` errors on drift; `strict_diff_bad_input_exits_nonzero` asserts no partial SQL output on failure; e.g. `assert!(!strict_diff_output.status.success())`.
- [ ] **Step 2: Run red** `cargo test --test cli_offline` → FAIL on unavailable commands.
- [ ] **Step 3: Implement** the offline use cases and thin Clap dispatch; keep output to stdout and errors to stderr.
- [ ] **Step 4: Run green** `cargo test --test cli_offline && cargo test && cargo fmt --check && cargo clippy --all-targets --all-features` → PASS.
- [ ] **Step 5: Commit** `git add src/lib.rs src/usecases src/cli.rs src/main.rs tests/cli_offline.rs Cargo.toml Cargo.lock && git commit -m "feat: expose offline Rust CLI commands"`.

**Exit gate:** Tasks 1–8 pass with offline fixtures and no live DB; the CLI independently parses/describes/diffs/generates and checks versions. Do not claim parity with source until every source command and flag is inventoried and compared.
