//! Typed, deterministic schema change calculation between description sets.
//!
//! Fail-closed rules:
//! * strict mode rejects any unreadable object file, naming the file path;
//! * non-strict mode excludes unreadable object files from BOTH comparison
//!   sides (matched by file name), so an unreadable object can never be
//!   reported as dropped;
//! * a description whose schema version is not 2, or whose two sides differ,
//!   never reaches the diff at all.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;

use crate::description::{
    AliasTypeDescription, Column, Constraint, DESCRIPTION_SCHEMA_VERSION, DescriptionSet,
    FunctionDescription, IndexDescription, MetaDescription, ProcedureDescription,
    SynonymDescription, TableDescription, TableTypeDescription, TypeDescription, ViewColumnsOrigin,
    ViewDescription,
};
use crate::error::ToolError;

// ---------------------------------------------------------------------------
// Public change model
// ---------------------------------------------------------------------------

/// The kind of object a [`SchemaChange`] applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Table,
    Column,
    View,
    Procedure,
    Function,
    Index,
    Type,
    Synonym,
}

impl ObjectKind {
    /// Stable, human-readable kind name; also the primary sort key of diff
    /// output.
    pub fn as_str(self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::Column => "column",
            ObjectKind::View => "view",
            ObjectKind::Procedure => "procedure",
            ObjectKind::Function => "function",
            ObjectKind::Index => "index",
            ObjectKind::Type => "type",
            ObjectKind::Synonym => "synonym",
        }
    }
}

/// One typed, deterministic schema change between two description sets.
///
/// Output ordering is by `kind` then qualified name; see [`diff_sets`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaChange {
    /// The object exists only on the "after" side.
    Add {
        kind: ObjectKind,
        qualified_name: String,
    },
    /// The object exists only on the "before" side.
    Drop {
        kind: ObjectKind,
        qualified_name: String,
    },
    /// The object exists on both sides but its definition changed.
    Replace {
        kind: ObjectKind,
        qualified_name: String,
    },
    /// A table-valued type changed while routines depend on it; the listed
    /// dependents must be re-created around the type swap.
    TypeSwap {
        qualified_name: String,
        dependents: Vec<String>,
    },
}

impl SchemaChange {
    /// The object kind this change applies to (a [`SchemaChange::TypeSwap`]
    /// counts as a type change).
    pub fn kind(&self) -> ObjectKind {
        match self {
            SchemaChange::Add { kind, .. }
            | SchemaChange::Drop { kind, .. }
            | SchemaChange::Replace { kind, .. } => *kind,
            SchemaChange::TypeSwap { .. } => ObjectKind::Type,
        }
    }

    /// Dotted, schema-qualified name of the affected object.
    pub fn qualified_name(&self) -> &str {
        match self {
            SchemaChange::Add { qualified_name, .. }
            | SchemaChange::Drop { qualified_name, .. }
            | SchemaChange::Replace { qualified_name, .. }
            | SchemaChange::TypeSwap { qualified_name, .. } => qualified_name,
        }
    }
}

// ---------------------------------------------------------------------------
// set-level diff
// ---------------------------------------------------------------------------

/// Compute every change from `before` to `after`, sorted by kind then
/// qualified name. Deterministic: identical inputs always yield identical
/// output.
pub fn diff_sets(
    before: &DescriptionSet,
    after: &DescriptionSet,
) -> Result<Vec<SchemaChange>, ToolError> {
    let mut changes = Vec::new();

    diff_tables(before, after, &mut changes);
    diff_views(before, after, &mut changes);
    diff_procedures(before, after, &mut changes);
    diff_functions(before, after, &mut changes);
    diff_indexes(before, after, &mut changes);
    diff_synonyms(before, after, &mut changes);
    diff_types(before, after, &mut changes);

    changes.sort_by(|x, y| {
        x.kind()
            .as_str()
            .cmp(y.kind().as_str())
            .then_with(|| x.qualified_name().cmp(y.qualified_name()))
    });
    Ok(changes)
}

pub(crate) fn qualified(schema: &str, name: &str) -> String {
    format!("{schema}.{name}")
}

pub(crate) fn type_qn(ty: &TypeDescription) -> String {
    match ty {
        TypeDescription::Alias(a) => qualified(&a.schema, &a.name),
        TypeDescription::Table(t) => qualified(&t.schema, &t.name),
    }
}

pub(crate) fn index_qn(index: &IndexDescription) -> String {
    format!("{}.{}.{}", index.schema, index.table, index.name)
}

fn diff_tables(before: &DescriptionSet, after: &DescriptionSet, changes: &mut Vec<SchemaChange>) {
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
            None => changes.push(SchemaChange::Drop {
                kind: ObjectKind::Table,
                qualified_name: name.clone(),
            }),
            Some(at) => diff_table(name, bt, at, changes),
        }
    }
    for name in a.keys() {
        if !b.contains_key(name) {
            changes.push(SchemaChange::Add {
                kind: ObjectKind::Table,
                qualified_name: name.clone(),
            });
        }
    }
}

/// Column-level changes plus a table-level Replace when constraints differ
/// beyond auto-generated name noise.
fn diff_table(
    table_qn: &str,
    before: &TableDescription,
    after: &TableDescription,
    changes: &mut Vec<SchemaChange>,
) {
    let b_cols: HashMap<&str, &Column> = before
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let a_cols: HashMap<&str, &Column> =
        after.columns.iter().map(|c| (c.name.as_str(), c)).collect();

    for (name, bc) in &b_cols {
        match a_cols.get(name) {
            None => changes.push(SchemaChange::Drop {
                kind: ObjectKind::Column,
                qualified_name: format!("{table_qn}.{name}"),
            }),
            Some(ac) if *ac != *bc => changes.push(SchemaChange::Replace {
                kind: ObjectKind::Column,
                qualified_name: format!("{table_qn}.{name}"),
            }),
            Some(_) => {}
        }
    }
    for name in a_cols.keys() {
        if !b_cols.contains_key(name) {
            changes.push(SchemaChange::Add {
                kind: ObjectKind::Column,
                qualified_name: format!("{table_qn}.{name}"),
            });
        }
    }

    if canonical_constraints(&before.constraints) != canonical_constraints(&after.constraints) {
        changes.push(SchemaChange::Replace {
            kind: ObjectKind::Table,
            qualified_name: table_qn.to_string(),
        });
    }
}

/// True when `name` looks SQL-Server-auto-generated (`PK__T__…`, `DF__…`,
/// `CK__…`, `FK__…`): name-only differences between such objects are noise.
fn is_auto_generated_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["PK__", "DF__", "CK__", "FK__"]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
}

/// Constraints normalized for comparison: auto-generated names are blanked,
/// then the list is sorted so ordering differences are not changes either.
pub(crate) fn canonical_constraints(constraints: &[Constraint]) -> Vec<Constraint> {
    let mut out: Vec<Constraint> = constraints
        .iter()
        .map(|c| {
            let mut c = c.clone();
            if is_auto_generated_name(&c.name) {
                c.name.clear();
            }
            c
        })
        .collect();
    out.sort_by(|a, b| {
        a.constraint_type
            .cmp(&b.constraint_type)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.columns.cmp(&b.columns))
    });
    out
}

/// View comparison rule: full field metadata (name, order, type,
/// nullability, provenance) is compared only when BOTH sides carry
/// catalog-verified columns; any other pairing — a legacy parser-only
/// description against an enriched one — compares the exported name
/// sequence only, so re-describing the same database after view-field
/// enrichment never reports a spurious change.
pub(crate) fn view_columns_compatible(before: &ViewDescription, after: &ViewDescription) -> bool {
    if before.columns_origin == Some(ViewColumnsOrigin::Catalog)
        && after.columns_origin == Some(ViewColumnsOrigin::Catalog)
    {
        return before.columns == after.columns;
    }
    let names =
        |v: &ViewDescription| -> Vec<String> { v.columns.iter().map(|c| c.name.clone()).collect() };
    names(before) == names(after)
}

fn diff_views(before: &DescriptionSet, after: &DescriptionSet, changes: &mut Vec<SchemaChange>) {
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
            None => changes.push(SchemaChange::Drop {
                kind: ObjectKind::View,
                qualified_name: name.clone(),
            }),
            Some(av) => {
                if bv.body != av.body || !view_columns_compatible(bv, av) {
                    changes.push(SchemaChange::Replace {
                        kind: ObjectKind::View,
                        qualified_name: name.clone(),
                    });
                }
            }
        }
    }
    for name in a.keys() {
        if !b.contains_key(name) {
            changes.push(SchemaChange::Add {
                kind: ObjectKind::View,
                qualified_name: name.clone(),
            });
        }
    }
}

fn diff_procedures(
    before: &DescriptionSet,
    after: &DescriptionSet,
    changes: &mut Vec<SchemaChange>,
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
            None => changes.push(SchemaChange::Drop {
                kind: ObjectKind::Procedure,
                qualified_name: name.clone(),
            }),
            Some(ap) => {
                if bp.body != ap.body || bp.parameters != ap.parameters {
                    changes.push(SchemaChange::Replace {
                        kind: ObjectKind::Procedure,
                        qualified_name: name.clone(),
                    });
                }
            }
        }
    }
    for name in a.keys() {
        if !b.contains_key(name) {
            changes.push(SchemaChange::Add {
                kind: ObjectKind::Procedure,
                qualified_name: name.clone(),
            });
        }
    }
}

fn diff_functions(
    before: &DescriptionSet,
    after: &DescriptionSet,
    changes: &mut Vec<SchemaChange>,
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
            None => changes.push(SchemaChange::Drop {
                kind: ObjectKind::Function,
                qualified_name: name.clone(),
            }),
            Some(af) => {
                if bf.body != af.body
                    || bf.parameters != af.parameters
                    || bf.return_type != af.return_type
                {
                    changes.push(SchemaChange::Replace {
                        kind: ObjectKind::Function,
                        qualified_name: name.clone(),
                    });
                }
            }
        }
    }
    for name in a.keys() {
        if !b.contains_key(name) {
            changes.push(SchemaChange::Add {
                kind: ObjectKind::Function,
                qualified_name: name.clone(),
            });
        }
    }
}

fn diff_indexes(before: &DescriptionSet, after: &DescriptionSet, changes: &mut Vec<SchemaChange>) {
    let b: HashMap<String, &IndexDescription> =
        before.indexes.iter().map(|i| (index_qn(i), i)).collect();
    let a: HashMap<String, &IndexDescription> =
        after.indexes.iter().map(|i| (index_qn(i), i)).collect();

    for (name, bi) in &b {
        match a.get(name) {
            None => changes.push(SchemaChange::Drop {
                kind: ObjectKind::Index,
                qualified_name: name.clone(),
            }),
            Some(ai) => {
                if bi.unique != ai.unique
                    || bi.clustered != ai.clustered
                    || bi.columns != ai.columns
                    || bi.include != ai.include
                    || bi.filter != ai.filter
                {
                    changes.push(SchemaChange::Replace {
                        kind: ObjectKind::Index,
                        qualified_name: name.clone(),
                    });
                }
            }
        }
    }
    for name in a.keys() {
        if !b.contains_key(name) {
            changes.push(SchemaChange::Add {
                kind: ObjectKind::Index,
                qualified_name: name.clone(),
            });
        }
    }
}

fn diff_synonyms(before: &DescriptionSet, after: &DescriptionSet, changes: &mut Vec<SchemaChange>) {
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
            None => changes.push(SchemaChange::Drop {
                kind: ObjectKind::Synonym,
                qualified_name: name.clone(),
            }),
            Some(as_) => {
                if bs.target_schema != as_.target_schema || bs.target_name != as_.target_name {
                    changes.push(SchemaChange::Replace {
                        kind: ObjectKind::Synonym,
                        qualified_name: name.clone(),
                    });
                }
            }
        }
    }
    for name in a.keys() {
        if !b.contains_key(name) {
            changes.push(SchemaChange::Add {
                kind: ObjectKind::Synonym,
                qualified_name: name.clone(),
            });
        }
    }
}

fn diff_types(before: &DescriptionSet, after: &DescriptionSet, changes: &mut Vec<SchemaChange>) {
    let b: HashMap<String, &TypeDescription> =
        before.types.iter().map(|t| (type_qn(t), t)).collect();
    let a: HashMap<String, &TypeDescription> =
        after.types.iter().map(|t| (type_qn(t), t)).collect();

    for (name, bt) in &b {
        match a.get(name) {
            None => changes.push(SchemaChange::Drop {
                kind: ObjectKind::Type,
                qualified_name: name.clone(),
            }),
            Some(at) => {
                if type_changed(bt, at) {
                    let dependents = dependent_routines(before, after, name);
                    if dependents.is_empty() {
                        changes.push(SchemaChange::Replace {
                            kind: ObjectKind::Type,
                            qualified_name: name.clone(),
                        });
                    } else {
                        changes.push(SchemaChange::TypeSwap {
                            qualified_name: name.clone(),
                            dependents,
                        });
                    }
                }
            }
        }
    }
    for name in a.keys() {
        if !b.contains_key(name) {
            changes.push(SchemaChange::Add {
                kind: ObjectKind::Type,
                qualified_name: name.clone(),
            });
        }
    }
}

/// Alias types compare by `(base_type, nullable)`; table types by their
/// column list; a change of kind always counts as changed.
pub(crate) fn type_changed(before: &TypeDescription, after: &TypeDescription) -> bool {
    match (before, after) {
        (TypeDescription::Alias(b), TypeDescription::Alias(a)) => {
            b.base_type != a.base_type || b.nullable != a.nullable
        }
        (TypeDescription::Table(b), TypeDescription::Table(a)) => b.columns != a.columns,
        _ => true,
    }
}

/// Qualified names of the procedures and functions (both sides) whose
/// `dependencies.references` mention `type_qn`, sorted and deduplicated.
pub(crate) fn dependent_routines(
    before: &DescriptionSet,
    after: &DescriptionSet,
    type_qn: &str,
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for set in [before, after] {
        for procedure in &set.procedures {
            if procedure
                .dependencies_references
                .iter()
                .any(|r| r.eq_ignore_ascii_case(type_qn))
            {
                names.push(qualified(&procedure.schema, &procedure.name));
            }
        }
        for function in &set.functions {
            if function
                .dependencies_references
                .iter()
                .any(|r| r.eq_ignore_ascii_case(type_qn))
            {
                names.push(qualified(&function.schema, &function.name));
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

// ---------------------------------------------------------------------------
// version gate
// ---------------------------------------------------------------------------

/// The description-version compatibility check used by `version-check`:
/// both sides must carry schema version 2 and the two sides must agree.
pub fn check_description_versions(before: &Path, after: &Path) -> Result<(), ToolError> {
    let before_version = schema_version_of(before)?;
    let after_version = schema_version_of(after)?;

    if before_version != DESCRIPTION_SCHEMA_VERSION as i64 {
        return Err(ToolError::UnsupportedVersion {
            found: before_version.to_string(),
        });
    }
    if after_version != DESCRIPTION_SCHEMA_VERSION as i64 {
        return Err(ToolError::UnsupportedVersion {
            found: after_version.to_string(),
        });
    }
    if before_version != after_version {
        return Err(ToolError::Validation(format!(
            "schema versions differ: source={before_version}, target={after_version}"
        )));
    }
    Ok(())
}

fn schema_version_of(root: &Path) -> Result<i64, ToolError> {
    let path = root.join("meta.toml");
    let text = std::fs::read_to_string(&path).map_err(|_| ToolError::UnsupportedVersion {
        found: "missing meta.toml".to_string(),
    })?;
    let value: toml::Value =
        toml::from_str(&text).map_err(|e| ToolError::Toml(format!("{}: {e}", path.display())))?;
    match value.get("schema_version") {
        Some(v) => v.as_integer().ok_or_else(|| ToolError::UnsupportedVersion {
            found: v.to_string(),
        }),
        None => Err(ToolError::UnsupportedVersion {
            found: "missing".to_string(),
        }),
    }
}

// ---------------------------------------------------------------------------
// directory diff
// ---------------------------------------------------------------------------

/// Diff two description directories.
///
/// Strict mode fails closed: any object file that cannot be loaded is an
/// error naming the file, and no changes are produced. Non-strict mode
/// skips unreadable object files on BOTH sides (matched by file name), so an
/// unreadable object can never be treated as absent and reported as a Drop.
/// Both modes first require compatible schema versions
/// ([`check_description_versions`]).
pub fn diff_dirs(
    before: &Path,
    after: &Path,
    strict: bool,
) -> Result<Vec<SchemaChange>, ToolError> {
    check_description_versions(before, after)?;

    let before_side = load_dir(before, strict)?;
    let after_side = load_dir(after, strict)?;

    let excluded: HashSet<PathBuf> = before_side
        .unreadable
        .iter()
        .chain(after_side.unreadable.iter())
        .cloned()
        .collect();

    diff_sets(
        &before_side.into_filtered_set(&excluded),
        &after_side.into_filtered_set(&excluded),
    )
}

/// Load one description directory as a single [`DescriptionSet`], applying
/// today's unreadable-file exclusion: in non-strict mode an object file that
/// cannot be loaded is skipped rather than failing the diff. Exposed for the
/// detailed diff report (T7-P3B).
#[allow(dead_code)]
pub(crate) fn load_description_side(dir: &Path, strict: bool) -> Result<DescriptionSet, ToolError> {
    Ok(load_dir(dir, strict)?.set)
}

// ---------------------------------------------------------------------------
// strict / tolerant directory loading
// ---------------------------------------------------------------------------

/// One loaded side of a directory comparison.
struct LoadedSide {
    set: DescriptionSet,
    /// Object key -> relative object file path, used to exclude by file name.
    sources: HashMap<(&'static str, String), PathBuf>,
    /// Relative paths of object files that failed to load (non-strict only).
    unreadable: Vec<PathBuf>,
}

impl LoadedSide {
    /// Drop every object whose source file is in `excluded` so an unreadable
    /// file is removed from both comparison sides, never treated as absent.
    fn into_filtered_set(mut self, excluded: &HashSet<PathBuf>) -> DescriptionSet {
        let sources = &self.sources;
        let excluded_object = |tag: &'static str, key: String| -> bool {
            sources
                .get(&(tag, key))
                .is_some_and(|p| excluded.contains(p))
        };

        self.set
            .tables
            .retain(|t| !excluded_object("tables", qualified(&t.schema, &t.name)));
        self.set
            .views
            .retain(|v| !excluded_object("views", qualified(&v.schema, &v.name)));
        self.set
            .procedures
            .retain(|p| !excluded_object("procedures", qualified(&p.schema, &p.name)));
        self.set
            .functions
            .retain(|f| !excluded_object("functions", qualified(&f.schema, &f.name)));
        self.set.indexes.retain(|i| {
            !excluded_object("indexes", format!("{}.{}.{}", i.schema, i.table, i.name))
        });
        self.set
            .types
            .retain(|t| !excluded_object("types", type_qn(t)));
        self.set
            .synonyms
            .retain(|s| !excluded_object("synonyms", qualified(&s.schema, &s.name)));
        self.set
    }
}

/// Load one description directory. In strict mode any unreadable object file
/// is an error naming the file; otherwise it is recorded in `unreadable` and
/// skipped.
fn load_dir(root: &Path, strict: bool) -> Result<LoadedSide, ToolError> {
    let meta_path = root.join("meta.toml");
    let meta_text = std::fs::read_to_string(&meta_path)
        .map_err(|e| ToolError::Validation(format!("{}: {e}", meta_path.display())))?;
    let meta: MetaDescription = toml::from_str(&meta_text)
        .map_err(|e| ToolError::Toml(format!("{}: {e}", meta_path.display())))?;

    let mut set = DescriptionSet {
        meta: Some(meta),
        ..Default::default()
    };
    let mut sources: HashMap<(&'static str, String), PathBuf> = HashMap::new();
    let mut unreadable: Vec<PathBuf> = Vec::new();

    for_each_file(root, "tables", strict, &mut unreadable, |rel, value| {
        let mut t: TableDescription = object_value(&value, "table")?;
        t.dependencies_references = dependency_references(&value)?;
        sources.insert(("tables", qualified(&t.schema, &t.name)), rel);
        set.tables.push(t);
        Ok(())
    })?;

    for_each_file(root, "views", strict, &mut unreadable, |rel, value| {
        let mut v: ViewDescription = object_value(&value, "view")?;
        v.dependencies_references = dependency_references(&value)?;
        sources.insert(("views", qualified(&v.schema, &v.name)), rel);
        set.views.push(v);
        Ok(())
    })?;

    for_each_file(root, "procedures", strict, &mut unreadable, |rel, value| {
        let mut p: ProcedureDescription = object_value(&value, "procedure")?;
        p.dependencies_references = dependency_references(&value)?;
        sources.insert(("procedures", qualified(&p.schema, &p.name)), rel);
        set.procedures.push(p);
        Ok(())
    })?;

    for_each_file(root, "functions", strict, &mut unreadable, |rel, value| {
        let mut f: FunctionDescription = object_value(&value, "function")?;
        f.dependencies_references = dependency_references(&value)?;
        sources.insert(("functions", qualified(&f.schema, &f.name)), rel);
        set.functions.push(f);
        Ok(())
    })?;

    for_each_file(root, "indexes", strict, &mut unreadable, |rel, value| {
        let mut i: IndexDescription = object_value(&value, "index")?;
        i.dependencies_references = dependency_references(&value)?;
        sources.insert(
            ("indexes", format!("{}.{}.{}", i.schema, i.table, i.name)),
            rel,
        );
        set.indexes.push(i);
        Ok(())
    })?;

    for_each_file(root, "types", strict, &mut unreadable, |rel, value| {
        let type_value = value.get("type").ok_or("missing [type] table")?;
        let kind = type_value
            .get("kind")
            .and_then(toml::Value::as_str)
            .ok_or("missing type kind")?;
        let desc = match kind {
            "alias" => {
                let alias: AliasTypeDescription = type_value
                    .clone()
                    .try_into()
                    .map_err(|e: toml::de::Error| e.to_string())?;
                TypeDescription::Alias(alias)
            }
            "table" => {
                let mut table: TableTypeDescription = type_value
                    .clone()
                    .try_into()
                    .map_err(|e: toml::de::Error| e.to_string())?;
                table.dependencies_references = dependency_references(&value)?;
                TypeDescription::Table(table)
            }
            other => return Err(format!("unknown type kind: {other}")),
        };
        sources.insert(("types", type_qn(&desc)), rel);
        set.types.push(desc);
        Ok(())
    })?;

    for_each_file(root, "synonyms", strict, &mut unreadable, |rel, value| {
        let mut s: SynonymDescription = object_value(&value, "synonym")?;
        s.dependencies_references = dependency_references(&value)?;
        sources.insert(("synonyms", qualified(&s.schema, &s.name)), rel);
        set.synonyms.push(s);
        Ok(())
    })?;

    Ok(LoadedSide {
        set,
        sources,
        unreadable,
    })
}

/// Visit every `*.toml` object file under `root/<dir>` in sorted order. A file
/// that cannot be read, parsed or accepted is an error in strict mode;
/// otherwise it is recorded in `unreadable` and skipped. A missing kind
/// directory simply means no objects of that kind.
fn for_each_file(
    root: &Path,
    dir: &'static str,
    strict: bool,
    unreadable: &mut Vec<PathBuf>,
    mut handle: impl FnMut(PathBuf, toml::Value) -> Result<(), String>,
) -> Result<(), ToolError> {
    let dir_path = root.join(dir);
    let entries = match std::fs::read_dir(&dir_path) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();

    for path in paths {
        if path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let rel = PathBuf::from(dir).join(path.file_name().unwrap_or_default());
        let loaded = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| toml::from_str::<toml::Value>(&text).map_err(|e| e.to_string()));

        if let Err(message) = loaded.and_then(|value| handle(rel.clone(), value)) {
            if strict {
                return Err(ToolError::Validation(format!(
                    "failed to load object file {}: {message}",
                    path.display()
                )));
            }
            eprintln!(
                "warning: skipping unreadable object file {}",
                path.display()
            );
            unreadable.push(rel);
        }
    }
    Ok(())
}

/// Deserialize the `[<key>]` table of an object document into `T`.
fn object_value<T>(value: &toml::Value, key: &str) -> Result<T, String>
where
    T: DeserializeOwned,
{
    value
        .get(key)
        .ok_or_else(|| format!("missing [{key}] table"))?
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| e.to_string())
}

/// The `dependencies.references` list of an object document (missing = empty).
fn dependency_references(value: &toml::Value) -> Result<Vec<String>, String> {
    match value.get("dependencies").and_then(|d| d.get("references")) {
        None => Ok(Vec::new()),
        Some(r) => r
            .clone()
            .try_into()
            .map_err(|e: toml::de::Error| e.to_string()),
    }
}
