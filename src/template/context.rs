//! DescriptionSet -> MiniJinja render context (port of the Python
//! `generate/context.py`).
//!
//! Context keys are exactly: `tables`, `views`, `procedures`, `functions`,
//! `synonyms`, `indexes`, `types`. Field names mirror the Python context
//! dicts so source templates keep rendering: every object exposes `schema`,
//! `name`, and `qualified_name` (`schema.name`), plus kind-specific fields.

use serde::Serialize;

use crate::description::{
    Column, Constraint, DescriptionSet, ForeignKeyRef, FunctionDescription, Identity, IndexColumn,
    IndexDescription, Parameter, ProcedureDescription, SynonymDescription, TableDescription,
    TypeDescription, ViewColumn, ViewColumnsOrigin, ViewDescription,
};

fn qualified(schema: &str, name: &str) -> String {
    format!("{schema}.{name}")
}

// ---------------------------------------------------------------------------
// Columns, constraints, parameters
// ---------------------------------------------------------------------------

/// Port of the Python `_column_dict`: `default` is always present (possibly
/// null); `identity`/`computed`/`check`/`is_clustered` only when set.
#[derive(Debug, Clone, Serialize)]
pub struct ColumnCtx {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub computed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_clustered: Option<bool>,
}

impl From<&Column> for ColumnCtx {
    fn from(c: &Column) -> Self {
        Self {
            name: c.name.clone(),
            data_type: c.data_type.clone(),
            nullable: c.nullable,
            default: c.default.clone(),
            identity: c.identity.clone(),
            computed: c.computed.clone(),
            check: c.check.clone(),
            is_clustered: c.is_clustered,
        }
    }
}

/// Port of the Python `_constraint_dict`: foreign-key fields are flattened
/// into the constraint object exactly like the Python dict.
#[derive(Debug, Clone, Serialize)]
pub struct ForeignKeyCtx {
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_delete: String,
    pub on_update: String,
}

impl From<&ForeignKeyRef> for ForeignKeyCtx {
    fn from(fk: &ForeignKeyRef) -> Self {
        Self {
            ref_schema: fk.ref_schema.clone(),
            ref_table: fk.ref_table.clone(),
            ref_columns: fk.ref_columns.clone(),
            on_delete: fk.on_delete.clone(),
            on_update: fk.on_update.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConstraintCtx {
    #[serde(rename = "type")]
    pub ty: String,
    pub name: String,
    pub columns: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clustered: Option<bool>,
    #[serde(flatten)]
    pub fk: Option<ForeignKeyCtx>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
}

impl From<&Constraint> for ConstraintCtx {
    fn from(k: &Constraint) -> Self {
        Self {
            ty: k.constraint_type.clone(),
            name: k.name.clone(),
            columns: k.columns.clone(),
            clustered: k.clustered,
            fk: k.fk.as_ref().map(ForeignKeyCtx::from),
            expression: k.expression.clone(),
        }
    }
}

/// Port of the Python `_param_dict`: `default` only present when set.
#[derive(Debug, Clone, Serialize)]
pub struct ParamCtx {
    pub name: String,
    pub data_type: String,
    pub direction: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl From<&Parameter> for ParamCtx {
    fn from(p: &Parameter) -> Self {
        Self {
            name: p.name.clone(),
            data_type: p.data_type.clone(),
            direction: p.direction.clone(),
            default: p.default.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Object kinds
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct TableCtx {
    pub schema: String,
    pub name: String,
    pub qualified_name: String,
    pub columns: Vec<ColumnCtx>,
    pub constraints: Vec<ConstraintCtx>,
    pub dependencies: Vec<String>,
}

impl From<&TableDescription> for TableCtx {
    fn from(t: &TableDescription) -> Self {
        Self {
            schema: t.schema.clone(),
            name: t.name.clone(),
            qualified_name: qualified(&t.schema, &t.name),
            columns: t.columns.iter().map(ColumnCtx::from).collect(),
            constraints: t.constraints.iter().map(ConstraintCtx::from).collect(),
            dependencies: t.dependencies_references.clone(),
        }
    }
}

/// A view's output field. `ordinal`, `data_type` and `nullable` carry the
/// catalog-verified metadata recorded by live extraction; for parser-only
/// (legacy) descriptions they are present as keys but `null`, which
/// MiniJinja renders as an empty value — strict-undefined templates never
/// fail on them.
#[derive(Debug, Clone, Serialize)]
pub struct ViewColumnCtx {
    pub name: String,
    pub source_schema: String,
    pub source_object: String,
    pub source_column: String,
    pub source_kind: String,
    pub ordinal: Option<u32>,
    pub data_type: Option<String>,
    pub nullable: Option<bool>,
}

impl From<&ViewColumn> for ViewColumnCtx {
    fn from(c: &ViewColumn) -> Self {
        Self {
            name: c.name.clone(),
            source_schema: c.source_schema.clone(),
            source_object: c.source_object.clone(),
            source_column: c.source_column.clone(),
            source_kind: c.source_kind.clone(),
            ordinal: c.ordinal,
            data_type: c.data_type.clone(),
            nullable: c.nullable,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ViewCtx {
    pub schema: String,
    pub name: String,
    pub qualified_name: String,
    /// `"catalog"` when the server's published metadata verified
    /// `columns`, `"parser"` for offline resolution; `null` in legacy
    /// descriptions.
    pub columns_origin: Option<ViewColumnsOrigin>,
    pub columns: Vec<ViewColumnCtx>,
    pub body: String,
    pub dependencies: Vec<String>,
}

impl From<&ViewDescription> for ViewCtx {
    fn from(v: &ViewDescription) -> Self {
        Self {
            schema: v.schema.clone(),
            name: v.name.clone(),
            qualified_name: qualified(&v.schema, &v.name),
            columns_origin: v.columns_origin,
            columns: v.columns.iter().map(ViewColumnCtx::from).collect(),
            body: v.body.clone(),
            dependencies: v.dependencies_references.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcedureCtx {
    pub schema: String,
    pub name: String,
    pub qualified_name: String,
    pub parameters: Vec<ParamCtx>,
    pub body: String,
    pub dependencies: Vec<String>,
}

impl From<&ProcedureDescription> for ProcedureCtx {
    fn from(p: &ProcedureDescription) -> Self {
        Self {
            schema: p.schema.clone(),
            name: p.name.clone(),
            qualified_name: qualified(&p.schema, &p.name),
            parameters: p.parameters.iter().map(ParamCtx::from).collect(),
            body: p.body.clone(),
            dependencies: p.dependencies_references.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionCtx {
    pub schema: String,
    pub name: String,
    pub qualified_name: String,
    /// Always present (possibly null), matching the Python `_func_dict`.
    pub return_type: Option<String>,
    pub parameters: Vec<ParamCtx>,
    pub body: String,
    pub dependencies: Vec<String>,
}

impl From<&FunctionDescription> for FunctionCtx {
    fn from(f: &FunctionDescription) -> Self {
        Self {
            schema: f.schema.clone(),
            name: f.name.clone(),
            qualified_name: qualified(&f.schema, &f.name),
            return_type: f.return_type.clone(),
            parameters: f.parameters.iter().map(ParamCtx::from).collect(),
            body: f.body.clone(),
            dependencies: f.dependencies_references.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexColumnCtx {
    pub name: String,
    pub direction: String,
}

impl From<&IndexColumn> for IndexColumnCtx {
    fn from(c: &IndexColumn) -> Self {
        Self {
            name: c.name.clone(),
            direction: c.direction.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexCtx {
    pub schema: String,
    pub table: String,
    pub name: String,
    pub qualified_name: String,
    pub unique: bool,
    pub clustered: bool,
    pub columns: Vec<IndexColumnCtx>,
    pub include: Vec<String>,
    /// Always present (possibly null), matching the Python `_index_dict`.
    pub filter: Option<String>,
}

impl From<&IndexDescription> for IndexCtx {
    fn from(i: &IndexDescription) -> Self {
        Self {
            schema: i.schema.clone(),
            table: i.table.clone(),
            name: i.name.clone(),
            qualified_name: qualified(&i.schema, &i.name),
            unique: i.unique,
            clustered: i.clustered,
            columns: i.columns.iter().map(IndexColumnCtx::from).collect(),
            include: i.include.clone(),
            filter: i.filter.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SynonymCtx {
    pub schema: String,
    pub name: String,
    pub qualified_name: String,
    pub target_schema: String,
    pub target_name: String,
}

impl From<&SynonymDescription> for SynonymCtx {
    fn from(s: &SynonymDescription) -> Self {
        Self {
            schema: s.schema.clone(),
            name: s.name.clone(),
            qualified_name: qualified(&s.schema, &s.name),
            target_schema: s.target_schema.clone(),
            target_name: s.target_name.clone(),
        }
    }
}

/// Port of the Python `_type_dict`: `kind` is `"alias"` or `"table"`, with
/// `base_type`/`nullable` only for alias types and `columns` only for table
/// types.
#[derive(Debug, Clone, Serialize)]
pub struct TypeCtx {
    pub kind: &'static str,
    pub schema: String,
    pub name: String,
    pub qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nullable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<ColumnCtx>>,
}

impl From<&TypeDescription> for TypeCtx {
    fn from(t: &TypeDescription) -> Self {
        match t {
            TypeDescription::Alias(a) => Self {
                kind: "alias",
                schema: a.schema.clone(),
                name: a.name.clone(),
                qualified_name: qualified(&a.schema, &a.name),
                base_type: Some(a.base_type.clone()),
                nullable: Some(a.nullable),
                columns: None,
            },
            TypeDescription::Table(t) => Self {
                kind: "table",
                schema: t.schema.clone(),
                name: t.name.clone(),
                qualified_name: qualified(&t.schema, &t.name),
                base_type: None,
                nullable: None,
                columns: Some(t.columns.iter().map(ColumnCtx::from).collect()),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// The whole render context
// ---------------------------------------------------------------------------

/// The complete Jinja render context for a description set. Keys are exactly
/// `tables`, `views`, `procedures`, `functions`, `synonyms`, `indexes`,
/// `types` (undefined template variables are errors: strict undefined).
#[derive(Debug, Clone, Serialize)]
pub struct TemplateContext {
    pub tables: Vec<TableCtx>,
    pub views: Vec<ViewCtx>,
    pub procedures: Vec<ProcedureCtx>,
    pub functions: Vec<FunctionCtx>,
    pub synonyms: Vec<SynonymCtx>,
    pub indexes: Vec<IndexCtx>,
    pub types: Vec<TypeCtx>,
}

/// Convert a description set into the render context.
pub fn build_context(set: &DescriptionSet) -> TemplateContext {
    TemplateContext {
        tables: set.tables.iter().map(TableCtx::from).collect(),
        views: set.views.iter().map(ViewCtx::from).collect(),
        procedures: set.procedures.iter().map(ProcedureCtx::from).collect(),
        functions: set.functions.iter().map(FunctionCtx::from).collect(),
        synonyms: set.synonyms.iter().map(SynonymCtx::from).collect(),
        indexes: set.indexes.iter().map(IndexCtx::from).collect(),
        types: set.types.iter().map(TypeCtx::from).collect(),
    }
}
