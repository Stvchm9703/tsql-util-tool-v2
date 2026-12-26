//! Include/exclude object selection shared by scoped backup and migration
//! authoring.
//!
//! A pattern is either
//! * a case-insensitive **glob** where `*` matches any run of characters
//!   (`dbo.Log*`, `*_bk_*`), or
//! * a case-insensitive **regex** introduced by the `re:` prefix, searched
//!   (not implicitly anchored; use `^`/`$` to anchor).
//!
//! Patterns are tested against the bare `name` and the qualified
//! `schema.name` of every modelled object kind; indexes are additionally
//! tested against their `schema.table.index` identity. Include entries are
//! ORed; an empty include selects everything; excludes always win. The
//! compiled glob/regex matcher is shared with [`crate::table_filter`].
//!
//! [`select_description_set`] filters a [`DescriptionSet`] while keeping
//! owned parts (columns, constraints) with their table; prerequisites
//! outside the selection are reported, never added.

use crate::description::{DescriptionSet, TypeDescription};
use crate::error::ToolError;
use crate::table_filter::Pattern;

/// A prerequisite of a selected object that is not part of the selection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MissingPrerequisite {
    /// Qualified identity of the selected object (`schema.name`, or
    /// `schema.table.index` for an index).
    pub object: String,
    /// Qualified name the selected object requires.
    pub requires: String,
}

/// A [`DescriptionSet`] filtered through an [`ObjectSelector`], plus the
/// prerequisites the selection did not cover.
#[derive(Debug, Clone)]
pub struct SelectedSet {
    pub set: DescriptionSet,
    pub missing_prerequisites: Vec<MissingPrerequisite>,
}

/// Compiled include/exclude selection over every modelled object kind
/// (tables, views, procedures, functions, types, indexes, synonyms).
#[derive(Debug, Clone, Default)]
pub struct ObjectSelector {
    include: Vec<Pattern>,
    exclude: Vec<Pattern>,
    /// Trimmed patterns in their original spelling, for coverage records.
    include_patterns: Vec<String>,
    exclude_patterns: Vec<String>,
}

impl ObjectSelector {
    /// Compile `include`/`exclude` patterns. An empty `include` selects
    /// everything; excludes always win. An invalid regex is a
    /// [`ToolError::Validation`] naming the pattern.
    pub fn new(include: &[String], exclude: &[String]) -> Result<Self, ToolError> {
        let mut selector = Self::default();
        for raw in include {
            if let Some(pattern) = Pattern::compile(raw, "include-object")? {
                selector.include.push(pattern);
                selector.include_patterns.push(raw.trim().to_string());
            }
        }
        for raw in exclude {
            if let Some(pattern) = Pattern::compile(raw, "exclude-object")? {
                selector.exclude.push(pattern);
                selector.exclude_patterns.push(raw.trim().to_string());
            }
        }
        Ok(selector)
    }

    /// `--table-prefix` compatibility: a literal is a case-insensitive
    /// starts-with test on `name` or `schema.name`; `re:` is a searched
    /// regex. An empty prefix selects everything.
    pub fn from_table_prefix(prefix: &str) -> Result<Self, ToolError> {
        let trimmed = prefix.trim();
        if trimmed.is_empty() {
            return Ok(Self::all());
        }
        let mut selector = Self::default();
        if let Some(pattern) = Pattern::compile_prefix(trimmed, "table-prefix")? {
            selector.include.push(pattern);
            selector.include_patterns.push(trimmed.to_string());
        }
        Ok(selector)
    }

    /// The selector that selects every object.
    pub fn all() -> Self {
        Self::default()
    }

    /// True when no pattern is configured, i.e. everything is selected.
    pub fn is_all(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// Trimmed patterns in their original spelling, for coverage records.
    pub fn patterns(&self) -> (&[String], &[String]) {
        (&self.include_patterns, &self.exclude_patterns)
    }

    /// True when the object `schema.name` is selected: excludes win, an
    /// empty include selects everything, includes are ORed.
    pub fn matches(&self, schema: &str, name: &str) -> bool {
        let candidates = [name.to_string(), format!("{schema}.{name}")];
        if any_matches(&self.exclude, &candidates) {
            return false;
        }
        self.include.is_empty() || any_matches(&self.include, &candidates)
    }

    /// True when the index `schema.table.index` is selected: an exclude on
    /// its identity wins, a selected owning table keeps it, and its own
    /// identity (or bare index name) can select it alone.
    pub fn matches_index(&self, schema: &str, table: &str, index: &str) -> bool {
        let identity = format!("{schema}.{table}.{index}");
        let candidates = [index.to_string(), identity];
        if any_matches(&self.exclude, &candidates) {
            return false;
        }
        if self.matches(schema, table) {
            return true;
        }
        !self.include.is_empty() && any_matches(&self.include, &candidates)
    }
}

/// True when any pattern matches any candidate spelling.
fn any_matches(patterns: &[Pattern], candidates: &[String]) -> bool {
    patterns
        .iter()
        .any(|p| candidates.iter().any(|c| p.matches(c)))
}

/// Filter `set` through `selector`.
///
/// Selected tables keep their columns and constraints, and all of their
/// indexes unless an exclude matches the index identity; an index whose own
/// identity matches an include is selected even when its table is not.
/// Prerequisites outside the selection (each selected object's
/// `dependencies_references`, and index → table) are reported in
/// [`SelectedSet::missing_prerequisites`] sorted and deduplicated, never
/// added. `meta` is copied unchanged.
pub fn select_description_set(set: &DescriptionSet, selector: &ObjectSelector) -> SelectedSet {
    let mut selected = set.clone();
    selected
        .tables
        .retain(|t| selector.matches(&t.schema, &t.name));
    selected
        .views
        .retain(|v| selector.matches(&v.schema, &v.name));
    selected
        .procedures
        .retain(|p| selector.matches(&p.schema, &p.name));
    selected
        .functions
        .retain(|f| selector.matches(&f.schema, &f.name));
    selected.types.retain(|ty| match ty {
        TypeDescription::Alias(a) => selector.matches(&a.schema, &a.name),
        TypeDescription::Table(t) => selector.matches(&t.schema, &t.name),
    });
    selected
        .indexes
        .retain(|i| selector.matches_index(&i.schema, &i.table, &i.name));
    selected
        .synonyms
        .retain(|s| selector.matches(&s.schema, &s.name));

    let mut missing: Vec<MissingPrerequisite> = Vec::new();
    for t in &selected.tables {
        report_missing(
            &mut missing,
            &selected,
            &format!("{}.{}", t.schema, t.name),
            &t.dependencies_references,
        );
    }
    for v in &selected.views {
        report_missing(
            &mut missing,
            &selected,
            &format!("{}.{}", v.schema, v.name),
            &v.dependencies_references,
        );
    }
    for p in &selected.procedures {
        report_missing(
            &mut missing,
            &selected,
            &format!("{}.{}", p.schema, p.name),
            &p.dependencies_references,
        );
    }
    for f in &selected.functions {
        report_missing(
            &mut missing,
            &selected,
            &format!("{}.{}", f.schema, f.name),
            &f.dependencies_references,
        );
    }
    for ty in &selected.types {
        if let TypeDescription::Table(t) = ty {
            report_missing(
                &mut missing,
                &selected,
                &format!("{}.{}", t.schema, t.name),
                &t.dependencies_references,
            );
        }
    }
    for s in &selected.synonyms {
        report_missing(
            &mut missing,
            &selected,
            &format!("{}.{}", s.schema, s.name),
            &s.dependencies_references,
        );
    }
    for i in &selected.indexes {
        let identity = format!("{}.{}.{}", i.schema, i.table, i.name);
        report_missing(
            &mut missing,
            &selected,
            &identity,
            &i.dependencies_references,
        );
        if !table_selected(&selected, &i.schema, &i.table) {
            missing.push(MissingPrerequisite {
                object: identity,
                requires: format!("{}.{}", i.schema, i.table),
            });
        }
    }
    missing.sort();
    missing.dedup();

    SelectedSet {
        set: selected,
        missing_prerequisites: missing,
    }
}

/// Record every reference of `object` that the selected set does not cover.
fn report_missing(
    missing: &mut Vec<MissingPrerequisite>,
    selected: &DescriptionSet,
    object: &str,
    references: &[String],
) {
    for reference in references {
        let requires = reference.trim();
        if !requires.is_empty() && !selected_has(selected, requires) {
            missing.push(MissingPrerequisite {
                object: object.to_string(),
                requires: requires.to_string(),
            });
        }
    }
}

/// True when the selected set contains the table `schema.name`.
fn table_selected(selected: &DescriptionSet, schema: &str, table: &str) -> bool {
    selected
        .tables
        .iter()
        .any(|t| t.schema.eq_ignore_ascii_case(schema) && t.name.eq_ignore_ascii_case(table))
}

/// True when `reference` (a `schema.name` pair or a bare `name`) names an
/// object present in the selected set.
fn selected_has(selected: &DescriptionSet, reference: &str) -> bool {
    let (schema, name) = match reference.split_once('.') {
        Some((s, n)) if !s.is_empty() && !n.is_empty() => (s, n),
        _ => ("", reference),
    };
    let is_hit = |object_schema: &str, object_name: &str| {
        name.eq_ignore_ascii_case(object_name)
            && (schema.is_empty() || schema.eq_ignore_ascii_case(object_schema))
    };
    selected.tables.iter().any(|t| is_hit(&t.schema, &t.name))
        || selected.views.iter().any(|v| is_hit(&v.schema, &v.name))
        || selected
            .procedures
            .iter()
            .any(|p| is_hit(&p.schema, &p.name))
        || selected
            .functions
            .iter()
            .any(|f| is_hit(&f.schema, &f.name))
        || selected.types.iter().any(|ty| match ty {
            TypeDescription::Alias(a) => is_hit(&a.schema, &a.name),
            TypeDescription::Table(t) => is_hit(&t.schema, &t.name),
        })
        || selected.synonyms.iter().any(|s| is_hit(&s.schema, &s.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::description::{
        AliasTypeDescription, Column, Constraint, FunctionDescription, IndexColumn,
        IndexDescription, MetaDescription, ProcedureDescription, SynonymDescription,
        TableDescription, TableTypeDescription, ViewDescription,
    };

    fn selector(include: &[&str], exclude: &[&str]) -> ObjectSelector {
        let to_strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        ObjectSelector::new(&to_strings(include), &to_strings(exclude)).unwrap()
    }

    fn table(schema: &str, name: &str) -> TableDescription {
        TableDescription {
            schema: schema.into(),
            name: name.into(),
            columns: vec![
                Column {
                    name: "Id".into(),
                    data_type: "int".into(),
                    ..Default::default()
                },
                Column {
                    name: "Note".into(),
                    data_type: "nvarchar(50)".into(),
                    ..Default::default()
                },
            ],
            constraints: vec![Constraint {
                constraint_type: "primary_key".into(),
                name: format!("PK_{name}"),
                columns: vec!["Id".into()],
                ..Default::default()
            }],
            dependencies_references: Vec::new(),
        }
    }

    fn index(schema: &str, table_name: &str, name: &str) -> IndexDescription {
        IndexDescription {
            schema: schema.into(),
            table: table_name.into(),
            name: name.into(),
            columns: vec![IndexColumn {
                name: "Id".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn include_glob_and_regex_match_bare_and_qualified_names() {
        let sel = selector(&["Log*", r"re:^hr\.(V|W)"], &[]);
        // Bare-name glob, case-insensitive.
        assert!(sel.matches("dbo", "LogEntries"));
        assert!(sel.matches("dbo", "log"));
        assert!(!sel.matches("dbo", "Catalog"));
        // Qualified regex, anchored, case-insensitive.
        assert!(sel.matches("hr", "VAmount"));
        assert!(sel.matches("HR", "wItems"));
        assert!(!sel.matches("dbo", "VAmount"));
        assert!(!sel.matches("hr", "X"));
        // Qualified glob only matches that schema.
        let qualified = selector(&["dbo.Log*"], &[]);
        assert!(qualified.matches("dbo", "LogX"));
        assert!(!qualified.matches("hr", "LogX"));
    }

    #[test]
    fn exclude_wins_over_include() {
        let sel = selector(&["*"], &["dbo.Temp", r"re:_bak$"]);
        assert!(!sel.matches("dbo", "Temp"));
        assert!(!sel.matches("dbo", "T_bak"));
        assert!(sel.matches("dbo", "Other"));
        assert!(sel.matches("hr", "Temp"));
    }

    #[test]
    fn empty_include_selects_everything() {
        let sel = selector(&[], &[]);
        assert!(sel.is_all());
        assert!(sel.matches("dbo", "Anything"));
        assert!(sel.matches_index("dbo", "Anything", "idx"));
        let excluded = selector(&[], &["dbo.Secret"]);
        assert!(!excluded.is_all());
        assert!(!excluded.matches("dbo", "Secret"));
        assert!(excluded.matches("dbo", "Public"));
    }

    #[test]
    fn invalid_regex_is_validation_error() {
        for (include, exclude) in [
            (vec!["re:(".to_string()], Vec::<String>::new()),
            (Vec::new(), vec!["re:[".to_string()]),
        ] {
            match ObjectSelector::new(&include, &exclude) {
                Err(ToolError::Validation(msg)) => {
                    let pattern = include
                        .iter()
                        .chain(exclude.iter())
                        .next()
                        .expect("one pattern");
                    assert!(msg.contains(pattern.trim_start_matches("re:")), "{msg}");
                }
                other => panic!("expected Validation, got {other:?}"),
            }
        }
        assert!(matches!(
            ObjectSelector::from_table_prefix("re:("),
            Err(ToolError::Validation(_))
        ));
    }

    #[test]
    fn table_prefix_literal_is_anchored_case_insensitive() {
        let sel = ObjectSelector::from_table_prefix("dbo.A").unwrap();
        assert!(sel.matches("dbo", "Abc"));
        assert!(sel.matches("DBO", "abc"));
        assert!(!sel.matches("dbo", "XAbc"));
        assert!(!sel.matches("hr", "Abc"));
        let bare = ObjectSelector::from_table_prefix("A").unwrap();
        assert!(bare.matches("dbo", "Abc"));
        assert!(!bare.matches("dbo", "Bac"));
        let empty = ObjectSelector::from_table_prefix("  ").unwrap();
        assert!(empty.is_all());
        assert!(empty.matches("dbo", "Anything"));
    }

    #[test]
    fn table_prefix_regex_is_searched() {
        let sel = ObjectSelector::from_table_prefix(r"re:_bk_\d{8}$").unwrap();
        assert!(sel.matches("dbo", "T_bk_20261217"));
        assert!(!sel.matches("dbo", "T_bk_2026"));
        let mid = ObjectSelector::from_table_prefix("re:Log").unwrap();
        assert!(mid.matches("dbo", "XLogY"));
        assert!(!mid.matches("dbo", "Lxog"));
    }

    #[test]
    fn whitespace_only_patterns_are_ignored() {
        let sel = ObjectSelector::new(&["  ".to_string(), "\t".to_string()], &["   ".to_string()])
            .unwrap();
        assert!(sel.is_all());
        assert!(sel.matches("dbo", "Anything"));
        let (include, exclude) = sel.patterns();
        assert!(include.is_empty());
        assert!(exclude.is_empty());
    }

    #[test]
    fn patterns_returns_trimmed_original_spelling() {
        let sel = ObjectSelector::new(
            &["  dbo.Log*  ".to_string(), "re:^A".to_string()],
            &[" dbo.Temp ".to_string()],
        )
        .unwrap();
        let (include, exclude) = sel.patterns();
        assert_eq!(include, &["dbo.Log*".to_string(), "re:^A".to_string()]);
        assert_eq!(exclude, &["dbo.Temp".to_string()]);
        assert!(!sel.is_all());
        let prefix = ObjectSelector::from_table_prefix(" dbo.A ").unwrap();
        assert_eq!(prefix.patterns().0, &["dbo.A".to_string()]);
    }

    #[test]
    fn selected_table_keeps_columns_constraints_and_indexes() {
        let mut set = DescriptionSet::default();
        set.meta = Some(MetaDescription::default());
        set.tables.push(table("dbo", "Orders"));
        set.tables.push(table("dbo", "Other"));
        set.indexes.push(index("dbo", "Orders", "IX_Orders_Id"));
        set.indexes.push(index("dbo", "Other", "IX_Other_Id"));

        let out = select_description_set(&set, &selector(&["dbo.Orders"], &[]));
        assert_eq!(out.set.tables.len(), 1);
        let t = &out.set.tables[0];
        assert_eq!((t.schema.as_str(), t.name.as_str()), ("dbo", "Orders"));
        assert_eq!(t.columns.len(), 2);
        assert_eq!(t.columns[0].name, "Id");
        assert_eq!(t.constraints.len(), 1);
        assert_eq!(t.constraints[0].name, "PK_Orders");
        assert_eq!(out.set.indexes.len(), 1);
        assert_eq!(out.set.indexes[0].name, "IX_Orders_Id");
        assert!(out.missing_prerequisites.is_empty());
        assert_eq!(out.set.meta, set.meta);
    }

    #[test]
    fn excluded_index_is_dropped_from_selected_table() {
        let mut set = DescriptionSet::default();
        set.tables.push(table("dbo", "Orders"));
        set.indexes.push(index("dbo", "Orders", "IX_Keep"));
        set.indexes.push(index("dbo", "Orders", "IX_Drop"));

        let by_identity = selector(&["dbo.Orders"], &["dbo.Orders.IX_Drop"]);
        let out = select_description_set(&set, &by_identity);
        assert_eq!(out.set.tables.len(), 1);
        assert_eq!(out.set.indexes.len(), 1);
        assert_eq!(out.set.indexes[0].name, "IX_Keep");
        assert!(out.missing_prerequisites.is_empty());

        let by_name = selector(&["dbo.Orders"], &["IX_Drop"]);
        let out = select_description_set(&set, &by_name);
        assert_eq!(out.set.indexes.len(), 1);
        assert_eq!(out.set.indexes[0].name, "IX_Keep");
    }

    #[test]
    fn index_selected_alone_reports_missing_table() {
        let mut set = DescriptionSet::default();
        set.tables.push(table("dbo", "Orders"));
        set.indexes.push(index("dbo", "Orders", "IX_Orders"));

        let sel = selector(&["dbo.Orders.IX_Orders"], &[]);
        let out = select_description_set(&set, &sel);
        assert!(out.set.tables.is_empty());
        assert_eq!(out.set.indexes.len(), 1);
        assert_eq!(
            out.missing_prerequisites,
            vec![MissingPrerequisite {
                object: "dbo.Orders.IX_Orders".into(),
                requires: "dbo.Orders".into(),
            }]
        );
    }

    #[test]
    fn view_dependency_outside_selection_is_reported_not_added() {
        let mut set = DescriptionSet::default();
        set.tables.push(table("dbo", "Base"));
        set.views.push(ViewDescription {
            schema: "dbo".into(),
            name: "Active".into(),
            body: "CREATE VIEW dbo.Active AS SELECT Id FROM dbo.Base;".into(),
            columns: Vec::new(),
            dependencies_references: vec!["dbo.Gone".into(), "dbo.Base".into()],
            ..Default::default()
        });

        let sel = selector(&["dbo.Active"], &[]);
        let out = select_description_set(&set, &sel);
        assert_eq!(out.set.views.len(), 1);
        assert!(out.set.tables.is_empty());
        assert_eq!(
            out.missing_prerequisites,
            vec![
                MissingPrerequisite {
                    object: "dbo.Active".into(),
                    requires: "dbo.Base".into(),
                },
                MissingPrerequisite {
                    object: "dbo.Active".into(),
                    requires: "dbo.Gone".into(),
                },
            ]
        );
    }

    #[test]
    fn every_object_kind_is_selected_by_its_own_name() {
        let mut set = DescriptionSet::default();
        set.tables.push(table("dbo", "T"));
        set.views.push(ViewDescription {
            schema: "dbo".into(),
            name: "V".into(),
            body: String::new(),
            columns: Vec::new(),
            dependencies_references: vec!["T".into()],
            ..Default::default()
        });
        set.procedures.push(ProcedureDescription {
            schema: "dbo".into(),
            name: "P".into(),
            body: String::new(),
            parameters: Vec::new(),
            dependencies_references: Vec::new(),
        });
        set.functions.push(FunctionDescription {
            schema: "dbo".into(),
            name: "F".into(),
            body: String::new(),
            parameters: Vec::new(),
            return_type: Some("int".into()),
            dependencies_references: Vec::new(),
        });
        set.indexes.push(index("dbo", "T", "IX"));
        set.types.push(TypeDescription::Alias(AliasTypeDescription {
            schema: "dbo".into(),
            name: "AliasT".into(),
            base_type: "int".into(),
            nullable: false,
        }));
        set.types.push(TypeDescription::Table(TableTypeDescription {
            schema: "dbo".into(),
            name: "TableT".into(),
            columns: Vec::new(),
            dependencies_references: Vec::new(),
        }));
        set.synonyms.push(SynonymDescription {
            schema: "dbo".into(),
            name: "S".into(),
            target_schema: "dbo".into(),
            target_name: "T".into(),
            dependencies_references: vec!["dbo.T".into()],
        });

        let sel = selector(
            &[
                "dbo.T",
                "dbo.V",
                "dbo.P",
                "dbo.F",
                "dbo.AliasT",
                "dbo.TableT",
                "dbo.S",
            ],
            &[],
        );
        let out = select_description_set(&set, &sel);
        assert_eq!(out.set.tables.len(), 1);
        assert_eq!(out.set.views.len(), 1);
        assert_eq!(out.set.procedures.len(), 1);
        assert_eq!(out.set.functions.len(), 1);
        assert_eq!(out.set.types.len(), 2);
        assert_eq!(out.set.synonyms.len(), 1);
        // The index rides along with its selected table.
        assert_eq!(out.set.indexes.len(), 1);
        // The view's bare reference resolves to the selected table, and the
        // synonym's qualified reference does too.
        assert!(out.missing_prerequisites.is_empty());
    }

    #[test]
    fn missing_prerequisites_are_sorted_and_deduplicated() {
        let mut set = DescriptionSet::default();
        set.tables.push(table("dbo", "Base"));
        let mut view = ViewDescription {
            schema: "dbo".into(),
            name: "Zeta".into(),
            body: String::new(),
            columns: Vec::new(),
            dependencies_references: Vec::new(),
            ..Default::default()
        };
        view.dependencies_references = vec!["dbo.Missing".into(), "dbo.Base".into()];
        set.views.push(view);
        let mut other = ViewDescription {
            schema: "dbo".into(),
            name: "Alpha".into(),
            body: String::new(),
            columns: Vec::new(),
            dependencies_references: Vec::new(),
            ..Default::default()
        };
        other.dependencies_references = vec!["dbo.Missing".into(), " dbo.Missing ".into()];
        set.views.push(other);

        let out =
            select_description_set(&set, &selector(&["dbo.Zeta", "dbo.Alpha", "dbo.Base"], &[]));
        assert_eq!(
            out.missing_prerequisites,
            vec![
                MissingPrerequisite {
                    object: "dbo.Alpha".into(),
                    requires: "dbo.Missing".into(),
                },
                MissingPrerequisite {
                    object: "dbo.Zeta".into(),
                    requires: "dbo.Missing".into(),
                },
            ]
        );
    }
}
