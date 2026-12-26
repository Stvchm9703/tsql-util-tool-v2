//! Restore: recreate SQL Server objects from a version-2 description
//! directory, in dependency order.
//!
//! Objects are created schemas first, then alias types, table types, tables
//! (foreign-key aware), synonyms, functions, views, procedures and indexes;
//! within each group the final order comes from the dependency graph built
//! from each object's `dependencies_references` (plus foreign-key targets for
//! tables). A dependency cycle is an error naming the objects involved.
//!
//! Restore is NOT atomic: DDL executed before a failure stays created —
//! transactional DDL rollback behavior in SQL Server is not verified, so no
//! atomicity is claimed. Data is not restored here.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;

use crate::db::DbSession;
use crate::description::{
    Column, DescriptionSet, IndexDescription, TableDescription, TypeDescription, read_description,
};
use crate::error::ToolError;
use crate::sql::batch::split_go_batches;

mod data;

use crate::table_filter::TableFilter;
pub use data::DataLoadReport;
use data::{load_table_data, read_snapshot_manifest};

/// Result of a restore run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// Qualified names of successfully created objects, in creation order.
    pub created: Vec<String>,
    /// Failures as (object, error text).
    pub failed: Vec<(String, String)>,
    /// Outcome of the data-load phase, when it ran: `None` when
    /// [`RestoreOptions::load_data`] is false or no `manifest.toml`
    /// exists in the source directory.
    pub data: Option<DataLoadReport>,
}

/// Options of [`restore_descriptions`].
#[derive(Debug, Clone)]
pub struct RestoreOptions {
    /// Abort at the first failing object instead of collecting failures
    /// in the report.
    pub strict: bool,
    /// Load table data from the backup's Parquet snapshots after the
    /// objects are created; `--skip-data` disables the data phase.
    pub load_data: bool,
    /// Do not load the data of tables matching these glob / `re:` regex
    /// patterns (see [`crate::table_filter`]). The tables themselves are
    /// still created; each excluded table is listed in the data report's
    /// `skipped` entries.
    pub exclude_tables: Vec<String>,
}

/// One object scheduled for restore.
struct RestoreObject {
    /// Qualified name `schema.name`.
    qn: String,
    /// Kind priority bucket (schemas are handled before all buckets).
    rank: u8,
    /// Dependencies as qualified names; unknown names are ignored.
    deps: Vec<String>,
    /// DDL text; split into GO batches at execution time.
    ddl: String,
}

/// Kind priority buckets (lower runs first).
const RANK_TYPE_ALIAS: u8 = 0;
const RANK_TYPE_TABLE: u8 = 1;
const RANK_TABLE: u8 = 2;
const RANK_SYNONYM: u8 = 3;
const RANK_FUNCTION: u8 = 4;
const RANK_VIEW: u8 = 5;
const RANK_PROCEDURE: u8 = 6;
const RANK_INDEX: u8 = 7;

/// Recreate every object described under `source` (a description directory),
/// in dependency order, through `session`.
///
/// With [`RestoreOptions::strict`] the run stops at the first failure and
/// returns an `Err` naming the object and the database error — success is
/// never reported after a failure. With `strict = false` failures are
/// collected in [`RestoreReport::failed`] and the run continues.
///
/// A dependency cycle is an `Err` naming the objects in the cycle.
pub async fn restore_descriptions<S: DbSession>(
    sessions: &mut [S],
    source: &Path,
    opts: &RestoreOptions,
) -> Result<RestoreReport, ToolError> {
    // Sequential for now: only the primary session (sessions[0]) is
    // used; the remaining sessions are reserved for parallel work.
    let Some(session) = sessions.first_mut() else {
        return Err(ToolError::Validation(
            "restore requires at least one database session".into(),
        ));
    };
    let set = read_description(source)?;
    let mut report = RestoreReport::default();
    let step = crate::progress::current().step("Creating objects", "objects");

    let schemas = object_schemas(&set);
    step.set_total(schemas.len() as u64);
    for schema in &schemas {
        let ddl = format!(
            "IF NOT EXISTS (SELECT 1 FROM sys.schemas WHERE name = N'{schema}') \
             EXEC ('CREATE SCHEMA [{schema}]');"
        );
        match run_ddl(session, &ddl).await {
            Ok(()) => report.created.push(format!("schema {schema}")),
            Err(e) => {
                if opts.strict {
                    return Err(ToolError::Db(format!("schema {schema}: {e}")));
                }
                report
                    .failed
                    .push((format!("schema {schema}"), e.to_string()));
            }
        }
        step.inc(1);
    }

    let objects = collect_objects(&set);
    let ordered = dependency_order(&objects)?;
    step.set_total((schemas.len() + ordered.len()) as u64);

    for obj in ordered {
        match run_ddl(session, &obj.ddl).await {
            Ok(()) => report.created.push(obj.qn.clone()),
            Err(e) => {
                if opts.strict {
                    return Err(ToolError::Db(format!("{}: {e}", obj.qn)));
                }
                report.failed.push((obj.qn.clone(), e.to_string()));
            }
        }
        step.inc(1);
    }
    step.finish();

    // Data phase: after the objects, load the complete snapshots of the
    // tables THIS run created, when a snapshot manifest is present. A
    // missing `manifest.toml` is not an error: there is simply no data
    // phase. Only the first session is used when there is no data to load.
    if opts.load_data {
        let exclude = TableFilter::new(&opts.exclude_tables)?;
        let manifest_path = source.join("manifest.toml");
        if manifest_path.is_file() {
            let manifest = read_snapshot_manifest(&manifest_path)?;
            let mut excluded: Vec<(String, String)> = Vec::new();
            let created_tables: Vec<String> = set
                .tables
                .iter()
                .filter(|t| report.created.contains(&format!("{}.{}", t.schema, t.name)))
                .filter(|t| {
                    let skip = exclude.is_excluded(&t.schema, &t.name);
                    if skip {
                        excluded.push((
                            format!("{}.{}", t.schema, t.name),
                            "excluded by --exclude-table".to_string(),
                        ));
                    }
                    !skip
                })
                .map(|t| format!("{}.{}", t.schema, t.name))
                .collect();
            let mut data =
                load_table_data(sessions, source, &created_tables, &manifest, opts.strict).await?;
            data.skipped.extend(excluded);
            report.data = Some(data);
        }
    }
    Ok(report)
}

/// Execute `ddl` batch by batch (`GO` splitting), stopping at the first
/// failing batch.
async fn run_ddl(session: &mut impl DbSession, ddl: &str) -> Result<(), ToolError> {
    for batch in split_go_batches(ddl)? {
        if !batch.sql.is_empty() {
            session.execute_batch(&batch.sql).await?;
        }
    }
    Ok(())
}

/// Distinct non-`dbo` schemas referenced by the description set.
fn object_schemas(set: &DescriptionSet) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut add = |s: &str| out.insert(s.to_string());
    for t in &set.tables {
        add(&t.schema);
    }
    for ty in &set.types {
        match ty {
            TypeDescription::Alias(a) => {
                add(&a.schema);
            }
            TypeDescription::Table(t) => {
                add(&t.schema);
            }
        }
    }
    for s in &set.synonyms {
        add(&s.schema);
        add(&s.target_schema);
    }
    for f in &set.functions {
        add(&f.schema);
    }
    for v in &set.views {
        add(&v.schema);
    }
    for p in &set.procedures {
        add(&p.schema);
    }
    for i in &set.indexes {
        add(&i.schema);
    }
    out.remove("dbo");
    out
}

/// `[name]` with any embedded `]` doubled, as T-SQL bracket quoting
/// requires — also inside the `N'...'` guard literal and the EXEC'd DDL
/// body, where `[a]b]` must appear as `[a]]b]`.
fn bracket_name(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// `text` made safe inside a T-SQL string literal: every `'` doubled.
fn literal_text(text: &str) -> String {
    text.replace('\'', "''")
}

/// Idempotent guarded DDL for object kinds without `CREATE OR ALTER`
/// (types and synonyms): `EXEC` the body only when the existence probe
/// says the object does not exist yet. The body is embedded in a string
/// literal, so its embedded quotes are doubled.
fn guarded_ddl(probe: &str, body: &str) -> String {
    format!("IF {probe} EXEC ('{}');", literal_text(body))
}

/// Flatten every restorable object with its bucket, dependencies and DDL.
fn collect_objects(set: &DescriptionSet) -> Vec<RestoreObject> {
    let mut objects: Vec<RestoreObject> = Vec::new();

    for ty in &set.types {
        match ty {
            TypeDescription::Alias(a) => {
                let qn = format!("{}.{}", bracket_name(&a.schema), bracket_name(&a.name));
                // `CREATE OR ALTER TYPE` is not valid T-SQL; guard with
                // TYPE_ID so a re-run stays idempotent.
                let nullability = if a.nullable { "NULL" } else { "NOT NULL" };
                let body = format!("CREATE TYPE {qn} FROM {} {nullability}", a.base_type);
                objects.push(RestoreObject {
                    qn: format!("{}.{}", a.schema, a.name),
                    rank: RANK_TYPE_ALIAS,
                    deps: Vec::new(),
                    ddl: guarded_ddl(&format!("TYPE_ID(N'{}') IS NULL", literal_text(&qn)), &body),
                });
            }
            TypeDescription::Table(t) => {
                let qn = format!("{}.{}", bracket_name(&t.schema), bracket_name(&t.name));
                // Table types have no `CREATE OR ALTER` form either; the
                // same TYPE_ID guard keeps a re-run idempotent.
                let columns = column_lines(&t.columns);
                let body = format!("CREATE TYPE {qn} AS TABLE (\n{columns}\n)");
                objects.push(RestoreObject {
                    qn: format!("{}.{}", t.schema, t.name),
                    rank: RANK_TYPE_TABLE,
                    deps: Vec::new(),
                    ddl: guarded_ddl(&format!("TYPE_ID(N'{}') IS NULL", literal_text(&qn)), &body),
                });
            }
        }
    }

    for t in &set.tables {
        let mut deps = t.dependencies_references.clone();
        for c in &t.constraints {
            if let Some(fk) = &c.fk {
                deps.push(format!("{}.{}", fk.ref_schema, fk.ref_table));
            }
        }
        objects.push(RestoreObject {
            qn: format!("{}.{}", t.schema, t.name),
            rank: RANK_TABLE,
            deps,
            ddl: table_ddl(t),
        });
    }

    for s in &set.synonyms {
        let qn = format!("{}.{}", bracket_name(&s.schema), bracket_name(&s.name));
        let target = format!(
            "{}.{}",
            bracket_name(&s.target_schema),
            bracket_name(&s.target_name)
        );
        objects.push(RestoreObject {
            qn: format!("{}.{}", s.schema, s.name),
            rank: RANK_SYNONYM,
            deps: s.dependencies_references.clone(),
            // `CREATE OR ALTER SYNONYM` is not valid T-SQL; guard with
            // OBJECT_ID(..., 'SN') so a re-run stays idempotent.
            ddl: guarded_ddl(
                &format!("OBJECT_ID(N'{}', 'SN') IS NULL", literal_text(&qn)),
                &format!("CREATE SYNONYM {qn} FOR {target}"),
            ),
        });
    }

    for f in &set.functions {
        objects.push(RestoreObject {
            qn: format!("{}.{}", f.schema, f.name),
            rank: RANK_FUNCTION,
            deps: f.dependencies_references.clone(),
            ddl: f.body.clone(),
        });
    }

    for v in &set.views {
        objects.push(RestoreObject {
            qn: format!("{}.{}", v.schema, v.name),
            rank: RANK_VIEW,
            deps: v.dependencies_references.clone(),
            ddl: v.body.clone(),
        });
    }

    for p in &set.procedures {
        objects.push(RestoreObject {
            qn: format!("{}.{}", p.schema, p.name),
            rank: RANK_PROCEDURE,
            deps: p.dependencies_references.clone(),
            ddl: p.body.clone(),
        });
    }

    for i in &set.indexes {
        let mut deps = i.dependencies_references.clone();
        deps.push(format!("{}.{}", i.schema, i.table));
        objects.push(RestoreObject {
            qn: format!("{}.{}", i.schema, i.name),
            rank: RANK_INDEX,
            deps,
            ddl: index_ddl(i),
        });
    }

    objects
}

/// Order objects by (kind bucket, topological position). Dependencies come
/// first; a cycle is an `Err` naming the objects it involves.
fn dependency_order(objects: &[RestoreObject]) -> Result<Vec<&RestoreObject>, ToolError> {
    let n = objects.len();
    let index: HashMap<&str, usize> = objects
        .iter()
        .enumerate()
        .map(|(i, o)| (o.qn.as_str(), i))
        .collect();

    // Edge dep -> dependent (unknown dependency names are ignored).
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indegree = vec![0usize; n];
    for (i, obj) in objects.iter().enumerate() {
        for dep in &obj.deps {
            if dep == &obj.qn {
                continue;
            }
            if let Some(&j) = index.get(dep.as_str()) {
                adjacency[j].push(i);
                indegree[i] += 1;
            }
        }
    }

    // Kahn's algorithm; leftover nodes form or depend on a cycle.
    let mut position = vec![usize::MAX; n];
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
    let mut visited = 0usize;
    while let Some(u) = queue.pop_front() {
        position[u] = visited;
        visited += 1;
        for &v in &adjacency[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    if visited < n {
        let cyclic: Vec<&str> = objects
            .iter()
            .enumerate()
            .filter(|(i, _)| position[*i] == usize::MAX)
            .map(|(_, o)| o.qn.as_str())
            .collect();
        return Err(ToolError::Validation(format!(
            "dependency cycle detected involving: {}",
            cyclic.join(", ")
        )));
    }

    let mut ordered: Vec<&RestoreObject> = objects.iter().collect();
    ordered.sort_by_key(|o| (o.rank, position[index[o.qn.as_str()]]));
    Ok(ordered)
}

/// Render a `CREATE TABLE` statement for one table.
pub(crate) fn table_ddl(t: &TableDescription) -> String {
    let mut parts: Vec<String> = t.columns.iter().map(column_line).collect();
    for c in &t.constraints {
        let cols = bracketed(&c.columns);
        let line = match c.constraint_type.as_str() {
            "PRIMARY KEY" => {
                let clustered = match c.clustered {
                    Some(true) => " CLUSTERED",
                    Some(false) => " NONCLUSTERED",
                    None => "",
                };
                // PK names are rewritten to be table-unique (parity with the
                // Python restore runner, which avoids global PK name clashes).
                format!(
                    "  CONSTRAINT [pk_id_{}] PRIMARY KEY{clustered} ({cols})",
                    t.name
                )
            }
            "FOREIGN KEY" => {
                let Some(fk) = &c.fk else {
                    continue;
                };
                let ref_cols = bracketed(&fk.ref_columns);
                let mut line = format!(
                    "  CONSTRAINT [{}] FOREIGN KEY ({cols}) REFERENCES [{}].[{}] ({ref_cols})",
                    c.name, fk.ref_schema, fk.ref_table
                );
                if !fk.on_delete.is_empty() {
                    line.push_str(&format!(" ON DELETE {}", fk.on_delete));
                }
                if !fk.on_update.is_empty() {
                    line.push_str(&format!(" ON UPDATE {}", fk.on_update));
                }
                line
            }
            "UNIQUE" => format!("  CONSTRAINT [{}] UNIQUE ({cols})", c.name),
            "CHECK" => match &c.expression {
                Some(expr) => format!("  CONSTRAINT [{}] CHECK ({expr})", c.name),
                None => continue,
            },
            _ => continue,
        };
        parts.push(line);
    }
    let body = if parts.is_empty() {
        String::new()
    } else {
        format!("\n{}\n", parts.join(",\n"))
    };
    format!("CREATE TABLE [{}].[{}] ({body});", t.schema, t.name)
}

/// Render a `CREATE INDEX` statement for one index.
pub(crate) fn index_ddl(i: &IndexDescription) -> String {
    let unique = if i.unique { "UNIQUE " } else { "" };
    let clustered = if i.clustered { "CLUSTERED " } else { "" };
    let cols: Vec<String> = i
        .columns
        .iter()
        .map(|c| {
            let dir = match c.direction.as_str() {
                "desc" => " DESC",
                "asc" => " ASC",
                _ => "",
            };
            format!("[{}]{}", c.name, dir)
        })
        .collect();
    let mut ddl = format!(
        "CREATE {unique}{clustered}INDEX [{}] ON [{}].[{}] ({})",
        i.name,
        i.schema,
        i.table,
        cols.join(", ")
    );
    if !i.include.is_empty() {
        ddl.push_str(&format!(" INCLUDE ({})", bracketed(&i.include)));
    }
    if let Some(filter) = &i.filter {
        if !filter.is_empty() {
            ddl.push_str(&format!(" WHERE {filter}"));
        }
    }
    ddl.push(';');
    ddl
}

/// One column definition line inside a `CREATE TABLE` / table type.
fn column_line(c: &Column) -> String {
    if let Some(expr) = &c.computed {
        let expr = if expr.starts_with('(') && expr.ends_with(')') {
            expr.clone()
        } else {
            format!("({expr})")
        };
        return format!("  [{}] AS {expr}", c.name);
    }
    let mut tokens = vec![format!("[{}]", c.name), c.data_type.clone()];
    if let Some(id) = &c.identity {
        tokens.push(format!("IDENTITY({},{})", id.seed, id.increment));
    }
    tokens.push(if c.nullable { "NULL" } else { "NOT NULL" }.to_string());
    if let Some(default) = &c.default {
        tokens.push(format!("DEFAULT {default}"));
    }
    if let Some(check) = &c.check {
        tokens.push(format!("CHECK ({check})"));
    }
    format!("  {}", tokens.join(" "))
}

/// Column lines joined with commas (table types).
pub(crate) fn column_lines(columns: &[Column]) -> String {
    columns
        .iter()
        .map(column_line)
        .collect::<Vec<_>>()
        .join(",\n")
}

/// Bracket a plain identifier list as `[a], [b]`.
fn bracketed(names: &[String]) -> String {
    names
        .iter()
        .map(|n| format!("[{n}]"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_names_double_embedded_closing_brackets() {
        assert_eq!(bracket_name("plain"), "[plain]");
        assert_eq!(bracket_name("a]b"), "[a]]b]");
    }

    #[test]
    fn guarded_ddl_keeps_the_guard_and_doubles_embedded_quotes() {
        let ddl = guarded_ddl(
            "TYPE_ID(N'[dbo].[t]') IS NULL",
            "CREATE TYPE [dbo].[t] AS TABLE (\n  [v] nvarchar(10) NULL DEFAULT 'x'\n)",
        );
        assert!(
            ddl.starts_with("IF TYPE_ID(N'[dbo].[t]') IS NULL EXEC ('"),
            "the existence guard fronts the DDL: {ddl}"
        );
        assert!(ddl.ends_with("');"));
        // An embedded string literal is doubled inside the EXEC literal, so
        // the dynamic SQL sees the original DEFAULT 'x'.
        assert!(ddl.contains("DEFAULT ''x''"));
        assert!(!ddl.contains("DEFAULT 'x'"));
    }
}
