//! Typed diff detail: deterministic change records with stable ids,
//! before/after object detail, dependency references and line-numbered body
//! hunks for procedures, functions and views.
//!
//! The legacy `SchemaChange` list produced by `diff_sets` is a projection of
//! these records ([`ChangeRecord::to_schema_change`]);
//! `tests/schema_detail.rs` pins the projection element-for-element over
//! every schema-change fixture. Detection rules are shared with `changes.rs`:
//! constraint auto-name normalization, ordering-insensitive constraints and
//! table-type swaps behave identically.

use std::collections::HashMap;

use similar::{ChangeTag, TextDiff};

use super::changes::{
    ObjectKind, SchemaChange, canonical_constraints, dependent_routines, index_qn, qualified,
    type_changed, type_qn, view_columns_compatible,
};
use crate::description::{
    Column, Constraint, DescriptionSet, FunctionDescription, IndexDescription,
    ProcedureDescription, SynonymDescription, TableDescription, TypeDescription, ViewDescription,
};

/// Context lines kept around each side of a body hunk.
const HUNK_CONTEXT_LINES: usize = 3;

// ---------------------------------------------------------------------------
// public detail model
// ---------------------------------------------------------------------------

/// What happened to one object between the two description sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeAction {
    Add,
    Drop,
    Alter,
    TypeSwap,
}

impl ChangeAction {
    /// Secondary sort key of [`diff_sets_detailed`]: `Drop`, `Alter`, `Add`,
    /// `TypeSwap`.
    fn sort_rank(self) -> u8 {
        match self {
            ChangeAction::Drop => 0,
            ChangeAction::Alter => 1,
            ChangeAction::Add => 2,
            ChangeAction::TypeSwap => 3,
        }
    }
}

/// The before/after definition carried by a [`ChangeRecord`].
#[derive(Debug, Clone, PartialEq)]
pub enum ObjectDetail {
    Table(TableDescription),
    Column(Column),
    /// Canonical constraint list of a table (auto-name normalized, sorted).
    Constraints(Vec<Constraint>),
    View(ViewDescription),
    Procedure(ProcedureDescription),
    Function(FunctionDescription),
    Index(IndexDescription),
    Type(TypeDescription),
    Synonym(SynonymDescription),
}

/// One line of a body hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkLine {
    Context(String),
    Removed(String),
    Added(String),
}

/// One body hunk: 1-based start line numbers on both sides plus the lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub before_start: usize,
    pub after_start: usize,
    pub lines: Vec<HunkLine>,
}

/// One typed, deterministic change between two description sets.
#[derive(Debug, Clone, PartialEq)]
pub struct ChangeRecord {
    /// Stable id (`"0001"`, …) assigned after sorting.
    pub id: String,
    pub kind: ObjectKind,
    /// `schema.name`; columns are `schema.table.column`.
    pub object: String,
    /// Owning table of columns and indexes.
    pub parent: Option<String>,
    pub action: ChangeAction,
    pub before: Option<ObjectDetail>,
    pub after: Option<ObjectDetail>,
    /// Routines and views only.
    pub hunks: Vec<Hunk>,
    /// Qualified names this object references (`dependencies.references`).
    pub depends_on: Vec<String>,
    /// Routines that must be re-created around a table-type swap.
    pub type_swap_dependents: Vec<String>,
}

impl ChangeRecord {
    /// The legacy `SchemaChange` projection of this record.
    pub fn to_schema_change(&self) -> SchemaChange {
        match self.action {
            ChangeAction::Add => SchemaChange::Add {
                kind: self.kind,
                qualified_name: self.object.clone(),
            },
            ChangeAction::Drop => SchemaChange::Drop {
                kind: self.kind,
                qualified_name: self.object.clone(),
            },
            ChangeAction::Alter => SchemaChange::Replace {
                kind: self.kind,
                qualified_name: self.object.clone(),
            },
            ChangeAction::TypeSwap => SchemaChange::TypeSwap {
                qualified_name: self.object.clone(),
                dependents: self.type_swap_dependents.clone(),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// detailed set-level diff
// ---------------------------------------------------------------------------

/// Compute every typed change from `before` to `after`, sorted by kind name,
/// then object, then action (`Drop`, `Alter`, `Add`, `TypeSwap`), with ids
/// `0001`… assigned after sorting. Deterministic: identical inputs always
/// yield identical records with identical ids.
pub fn diff_sets_detailed(before: &DescriptionSet, after: &DescriptionSet) -> Vec<ChangeRecord> {
    let mut records = Vec::new();

    detail_tables(before, after, &mut records);
    detail_views(before, after, &mut records);
    detail_procedures(before, after, &mut records);
    detail_functions(before, after, &mut records);
    detail_indexes(before, after, &mut records);
    detail_synonyms(before, after, &mut records);
    detail_types(before, after, &mut records);

    records.sort_by(|x, y| {
        x.kind
            .as_str()
            .cmp(y.kind.as_str())
            .then_with(|| x.object.cmp(&y.object))
            .then_with(|| x.action.sort_rank().cmp(&y.action.sort_rank()))
    });
    for (index, record) in records.iter_mut().enumerate() {
        record.id = format!("{:04}", index + 1);
    }
    records
}

/// A [`ChangeRecord`] skeleton: identity and action set, detail, hunks and
/// dependency lists still empty; the id is assigned after sorting.
fn record(
    kind: ObjectKind,
    object: String,
    parent: Option<String>,
    action: ChangeAction,
) -> ChangeRecord {
    ChangeRecord {
        id: String::new(),
        kind,
        object,
        parent,
        action,
        before: None,
        after: None,
        hunks: Vec::new(),
        depends_on: Vec::new(),
        type_swap_dependents: Vec::new(),
    }
}

/// Sorted, deduplicated union of both sides' `dependencies.references`.
fn merged_dependencies(before: &[String], after: &[String]) -> Vec<String> {
    let mut merged: Vec<String> = before.iter().chain(after.iter()).cloned().collect();
    merged.sort();
    merged.dedup();
    merged
}

fn detail_tables(before: &DescriptionSet, after: &DescriptionSet, records: &mut Vec<ChangeRecord>) {
    let b: HashMap<String, &TableDescription> = before
        .tables
        .iter()
        .map(|t| (qualified(&t.schema, &t.name), t))
        .collect();
    let a: HashMap<String, &TableDescription> = after
        .tables
        .iter()
        .map(|t| (qualified(&t.schema, &t.name), t))
        .collect();

    for (name, bt) in &b {
        match a.get(name) {
            None => {
                let mut rec = record(ObjectKind::Table, name.clone(), None, ChangeAction::Drop);
                rec.before = Some(ObjectDetail::Table((**bt).clone()));
                rec.depends_on = merged_dependencies(&bt.dependencies_references, &[]);
                records.push(rec);
            }
            Some(at) => detail_table(name, bt, at, records),
        }
    }
    for (name, at) in &a {
        if !b.contains_key(name) {
            let mut rec = record(ObjectKind::Table, name.clone(), None, ChangeAction::Add);
            rec.after = Some(ObjectDetail::Table((**at).clone()));
            rec.depends_on = merged_dependencies(&at.dependencies_references, &[]);
            records.push(rec);
        }
    }
}

/// Column-level records plus a table-level Alter when the canonical
/// constraint lists differ beyond auto-generated name noise.
fn detail_table(
    table_qn: &str,
    before: &TableDescription,
    after: &TableDescription,
    records: &mut Vec<ChangeRecord>,
) {
    let b_cols: HashMap<&str, &Column> = before
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let a_cols: HashMap<&str, &Column> =
        after.columns.iter().map(|c| (c.name.as_str(), c)).collect();
    let table_deps = merged_dependencies(
        &before.dependencies_references,
        &after.dependencies_references,
    );

    for (name, bc) in &b_cols {
        let object = format!("{table_qn}.{name}");
        match a_cols.get(name) {
            None => {
                let mut rec = record(
                    ObjectKind::Column,
                    object,
                    Some(table_qn.to_string()),
                    ChangeAction::Drop,
                );
                rec.before = Some(ObjectDetail::Column((**bc).clone()));
                rec.depends_on = table_deps.clone();
                records.push(rec);
            }
            Some(ac) if **ac != **bc => {
                let mut rec = record(
                    ObjectKind::Column,
                    object,
                    Some(table_qn.to_string()),
                    ChangeAction::Alter,
                );
                rec.before = Some(ObjectDetail::Column((**bc).clone()));
                rec.after = Some(ObjectDetail::Column((**ac).clone()));
                rec.depends_on = table_deps.clone();
                records.push(rec);
            }
            Some(_) => {}
        }
    }
    for (name, ac) in &a_cols {
        if !b_cols.contains_key(name) {
            let mut rec = record(
                ObjectKind::Column,
                format!("{table_qn}.{name}"),
                Some(table_qn.to_string()),
                ChangeAction::Add,
            );
            rec.after = Some(ObjectDetail::Column((**ac).clone()));
            rec.depends_on = table_deps.clone();
            records.push(rec);
        }
    }

    let b_constraints = canonical_constraints(&before.constraints);
    let a_constraints = canonical_constraints(&after.constraints);
    if b_constraints != a_constraints {
        let mut rec = record(
            ObjectKind::Table,
            table_qn.to_string(),
            None,
            ChangeAction::Alter,
        );
        rec.before = Some(ObjectDetail::Constraints(b_constraints));
        rec.after = Some(ObjectDetail::Constraints(a_constraints));
        rec.depends_on = table_deps;
        records.push(rec);
    }
}

fn detail_views(before: &DescriptionSet, after: &DescriptionSet, records: &mut Vec<ChangeRecord>) {
    let b: HashMap<String, &ViewDescription> = before
        .views
        .iter()
        .map(|v| (qualified(&v.schema, &v.name), v))
        .collect();
    let a: HashMap<String, &ViewDescription> = after
        .views
        .iter()
        .map(|v| (qualified(&v.schema, &v.name), v))
        .collect();

    for (name, bv) in &b {
        match a.get(name) {
            None => {
                let mut rec = record(ObjectKind::View, name.clone(), None, ChangeAction::Drop);
                rec.before = Some(ObjectDetail::View((**bv).clone()));
                rec.depends_on = merged_dependencies(&bv.dependencies_references, &[]);
                records.push(rec);
            }
            Some(av) => {
                if bv.body != av.body || !view_columns_compatible(bv, av) {
                    let mut rec = record(ObjectKind::View, name.clone(), None, ChangeAction::Alter);
                    rec.before = Some(ObjectDetail::View((**bv).clone()));
                    rec.after = Some(ObjectDetail::View((**av).clone()));
                    rec.hunks = body_hunks(&bv.body, &av.body);
                    rec.depends_on = merged_dependencies(
                        &bv.dependencies_references,
                        &av.dependencies_references,
                    );
                    records.push(rec);
                }
            }
        }
    }
    for (name, av) in &a {
        if !b.contains_key(name) {
            let mut rec = record(ObjectKind::View, name.clone(), None, ChangeAction::Add);
            rec.after = Some(ObjectDetail::View((**av).clone()));
            rec.depends_on = merged_dependencies(&av.dependencies_references, &[]);
            records.push(rec);
        }
    }
}

fn detail_procedures(
    before: &DescriptionSet,
    after: &DescriptionSet,
    records: &mut Vec<ChangeRecord>,
) {
    let b: HashMap<String, &ProcedureDescription> = before
        .procedures
        .iter()
        .map(|p| (qualified(&p.schema, &p.name), p))
        .collect();
    let a: HashMap<String, &ProcedureDescription> = after
        .procedures
        .iter()
        .map(|p| (qualified(&p.schema, &p.name), p))
        .collect();

    for (name, bp) in &b {
        match a.get(name) {
            None => {
                let mut rec = record(
                    ObjectKind::Procedure,
                    name.clone(),
                    None,
                    ChangeAction::Drop,
                );
                rec.before = Some(ObjectDetail::Procedure((**bp).clone()));
                rec.depends_on = merged_dependencies(&bp.dependencies_references, &[]);
                records.push(rec);
            }
            Some(ap) => {
                if bp.body != ap.body || bp.parameters != ap.parameters {
                    let mut rec = record(
                        ObjectKind::Procedure,
                        name.clone(),
                        None,
                        ChangeAction::Alter,
                    );
                    rec.before = Some(ObjectDetail::Procedure((**bp).clone()));
                    rec.after = Some(ObjectDetail::Procedure((**ap).clone()));
                    rec.hunks = body_hunks(&bp.body, &ap.body);
                    rec.depends_on = merged_dependencies(
                        &bp.dependencies_references,
                        &ap.dependencies_references,
                    );
                    records.push(rec);
                }
            }
        }
    }
    for (name, ap) in &a {
        if !b.contains_key(name) {
            let mut rec = record(ObjectKind::Procedure, name.clone(), None, ChangeAction::Add);
            rec.after = Some(ObjectDetail::Procedure((**ap).clone()));
            rec.depends_on = merged_dependencies(&ap.dependencies_references, &[]);
            records.push(rec);
        }
    }
}

fn detail_functions(
    before: &DescriptionSet,
    after: &DescriptionSet,
    records: &mut Vec<ChangeRecord>,
) {
    let b: HashMap<String, &FunctionDescription> = before
        .functions
        .iter()
        .map(|f| (qualified(&f.schema, &f.name), f))
        .collect();
    let a: HashMap<String, &FunctionDescription> = after
        .functions
        .iter()
        .map(|f| (qualified(&f.schema, &f.name), f))
        .collect();

    for (name, bf) in &b {
        match a.get(name) {
            None => {
                let mut rec = record(ObjectKind::Function, name.clone(), None, ChangeAction::Drop);
                rec.before = Some(ObjectDetail::Function((**bf).clone()));
                rec.depends_on = merged_dependencies(&bf.dependencies_references, &[]);
                records.push(rec);
            }
            Some(af) => {
                if bf.body != af.body
                    || bf.parameters != af.parameters
                    || bf.return_type != af.return_type
                {
                    let mut rec = record(
                        ObjectKind::Function,
                        name.clone(),
                        None,
                        ChangeAction::Alter,
                    );
                    rec.before = Some(ObjectDetail::Function((**bf).clone()));
                    rec.after = Some(ObjectDetail::Function((**af).clone()));
                    rec.hunks = body_hunks(&bf.body, &af.body);
                    rec.depends_on = merged_dependencies(
                        &bf.dependencies_references,
                        &af.dependencies_references,
                    );
                    records.push(rec);
                }
            }
        }
    }
    for (name, af) in &a {
        if !b.contains_key(name) {
            let mut rec = record(ObjectKind::Function, name.clone(), None, ChangeAction::Add);
            rec.after = Some(ObjectDetail::Function((**af).clone()));
            rec.depends_on = merged_dependencies(&af.dependencies_references, &[]);
            records.push(rec);
        }
    }
}

fn detail_indexes(
    before: &DescriptionSet,
    after: &DescriptionSet,
    records: &mut Vec<ChangeRecord>,
) {
    let b: HashMap<String, &IndexDescription> =
        before.indexes.iter().map(|i| (index_qn(i), i)).collect();
    let a: HashMap<String, &IndexDescription> =
        after.indexes.iter().map(|i| (index_qn(i), i)).collect();

    for (name, bi) in &b {
        let parent = qualified(&bi.schema, &bi.table);
        match a.get(name) {
            None => {
                let mut rec = record(
                    ObjectKind::Index,
                    name.clone(),
                    Some(parent),
                    ChangeAction::Drop,
                );
                rec.before = Some(ObjectDetail::Index((**bi).clone()));
                rec.depends_on = merged_dependencies(&bi.dependencies_references, &[]);
                records.push(rec);
            }
            Some(ai) => {
                if bi.unique != ai.unique
                    || bi.clustered != ai.clustered
                    || bi.columns != ai.columns
                    || bi.include != ai.include
                    || bi.filter != ai.filter
                {
                    let mut rec = record(
                        ObjectKind::Index,
                        name.clone(),
                        Some(parent),
                        ChangeAction::Alter,
                    );
                    rec.before = Some(ObjectDetail::Index((**bi).clone()));
                    rec.after = Some(ObjectDetail::Index((**ai).clone()));
                    rec.depends_on = merged_dependencies(
                        &bi.dependencies_references,
                        &ai.dependencies_references,
                    );
                    records.push(rec);
                }
            }
        }
    }
    for (name, ai) in &a {
        if !b.contains_key(name) {
            let mut rec = record(
                ObjectKind::Index,
                name.clone(),
                Some(qualified(&ai.schema, &ai.table)),
                ChangeAction::Add,
            );
            rec.after = Some(ObjectDetail::Index((**ai).clone()));
            rec.depends_on = merged_dependencies(&ai.dependencies_references, &[]);
            records.push(rec);
        }
    }
}

fn detail_synonyms(
    before: &DescriptionSet,
    after: &DescriptionSet,
    records: &mut Vec<ChangeRecord>,
) {
    let b: HashMap<String, &SynonymDescription> = before
        .synonyms
        .iter()
        .map(|s| (qualified(&s.schema, &s.name), s))
        .collect();
    let a: HashMap<String, &SynonymDescription> = after
        .synonyms
        .iter()
        .map(|s| (qualified(&s.schema, &s.name), s))
        .collect();

    for (name, bs) in &b {
        match a.get(name) {
            None => {
                let mut rec = record(ObjectKind::Synonym, name.clone(), None, ChangeAction::Drop);
                rec.before = Some(ObjectDetail::Synonym((**bs).clone()));
                rec.depends_on = merged_dependencies(&bs.dependencies_references, &[]);
                records.push(rec);
            }
            Some(as_) => {
                if bs.target_schema != as_.target_schema || bs.target_name != as_.target_name {
                    let mut rec =
                        record(ObjectKind::Synonym, name.clone(), None, ChangeAction::Alter);
                    rec.before = Some(ObjectDetail::Synonym((**bs).clone()));
                    rec.after = Some(ObjectDetail::Synonym((**as_).clone()));
                    rec.depends_on = merged_dependencies(
                        &bs.dependencies_references,
                        &as_.dependencies_references,
                    );
                    records.push(rec);
                }
            }
        }
    }
    for (name, as_) in &a {
        if !b.contains_key(name) {
            let mut rec = record(ObjectKind::Synonym, name.clone(), None, ChangeAction::Add);
            rec.after = Some(ObjectDetail::Synonym((**as_).clone()));
            rec.depends_on = merged_dependencies(&as_.dependencies_references, &[]);
            records.push(rec);
        }
    }
}

fn detail_types(before: &DescriptionSet, after: &DescriptionSet, records: &mut Vec<ChangeRecord>) {
    let b: HashMap<String, &TypeDescription> =
        before.types.iter().map(|t| (type_qn(t), t)).collect();
    let a: HashMap<String, &TypeDescription> =
        after.types.iter().map(|t| (type_qn(t), t)).collect();

    for (name, bt) in &b {
        match a.get(name) {
            None => {
                let mut rec = record(ObjectKind::Type, name.clone(), None, ChangeAction::Drop);
                rec.before = Some(ObjectDetail::Type((**bt).clone()));
                rec.depends_on = merged_dependencies(type_dependencies(bt), &[]);
                records.push(rec);
            }
            Some(at) => {
                if type_changed(bt, at) {
                    let dependents = dependent_routines(before, after, name);
                    let mut rec = record(
                        ObjectKind::Type,
                        name.clone(),
                        None,
                        if dependents.is_empty() {
                            ChangeAction::Alter
                        } else {
                            ChangeAction::TypeSwap
                        },
                    );
                    rec.before = Some(ObjectDetail::Type((**bt).clone()));
                    rec.after = Some(ObjectDetail::Type((**at).clone()));
                    rec.depends_on =
                        merged_dependencies(type_dependencies(bt), type_dependencies(at));
                    rec.type_swap_dependents = dependents;
                    records.push(rec);
                }
            }
        }
    }
    for (name, at) in &a {
        if !b.contains_key(name) {
            let mut rec = record(ObjectKind::Type, name.clone(), None, ChangeAction::Add);
            rec.after = Some(ObjectDetail::Type((**at).clone()));
            rec.depends_on = merged_dependencies(type_dependencies(at), &[]);
            records.push(rec);
        }
    }
}

/// `dependencies.references` of a type: table types carry references, alias
/// types do not.
fn type_dependencies(ty: &TypeDescription) -> &[String] {
    match ty {
        TypeDescription::Alias(_) => &[],
        TypeDescription::Table(t) => &t.dependencies_references,
    }
}

// ---------------------------------------------------------------------------
// body hunks
// ---------------------------------------------------------------------------

/// CRLF→LF normalization applied before bodies are diffed.
fn normalize_body(body: &str) -> String {
    body.replace("\r\n", "\n")
}

/// Line hunks between two bodies, compared after CRLF→LF normalization with
/// [`HUNK_CONTEXT_LINES`] context lines and 1-based line numbers. Bodies that
/// only differ in CRLF endings produce no hunk lines; a whitespace-only
/// difference still yields a hunk because bodies are byte-compared today.
fn body_hunks(before_body: &str, after_body: &str) -> Vec<Hunk> {
    let before_text = normalize_body(before_body);
    let after_text = normalize_body(after_body);
    if before_text == after_text {
        return Vec::new();
    }

    let diff = TextDiff::from_lines(before_text.as_str(), after_text.as_str());
    let mut hunks = Vec::new();
    for group in diff.grouped_ops(HUNK_CONTEXT_LINES) {
        let mut before_start = None;
        let mut after_start = None;
        let mut lines = Vec::new();
        for op in &group {
            if before_start.is_none() {
                before_start = Some(op.old_range().start + 1);
            }
            if after_start.is_none() {
                after_start = Some(op.new_range().start + 1);
            }
            for change in diff.iter_changes(op) {
                let value = change.value();
                let value = value.strip_suffix('\n').unwrap_or(value);
                lines.push(match change.tag() {
                    ChangeTag::Equal => HunkLine::Context(value.to_string()),
                    ChangeTag::Delete => HunkLine::Removed(value.to_string()),
                    ChangeTag::Insert => HunkLine::Added(value.to_string()),
                });
            }
        }
        if lines.is_empty() {
            continue;
        }
        hunks.push(Hunk {
            before_start: before_start.unwrap_or(1),
            after_start: after_start.unwrap_or(1),
            lines,
        });
    }
    hunks
}
