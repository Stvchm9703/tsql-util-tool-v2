//! Catalog extraction from a live SQL Server database.
//!
//! SQL query constants for reading object definitions through
//! [`DbSession`](crate::db::DbSession), plus row decoding helpers shared by the
//! extractor. Every SQL body is returned exactly as the server stored it; this
//! module never trims, reformats or fabricates definitions.

use crate::db::{DbRow, DbValue};

// ---------------------------------------------------------------------------
// Query constants (SQL Server 2017 catalog views only, read-only)
// ---------------------------------------------------------------------------

/// User-defined alias types.
pub(crate) const Q_TYPES_ALIAS: &str = "\
SELECT s.name AS schema_name, t.name AS type_name, \
TYPE_NAME(t.system_type_id) AS base_type, t.is_nullable, \
t.max_length, t.precision, t.scale \
FROM sys.types t \
JOIN sys.schemas s ON s.schema_id = t.schema_id \
WHERE t.is_user_defined = 1 AND t.is_table_type = 0 \
ORDER BY s.name, t.name";

/// Columns of user-defined TABLE types.
pub(crate) const Q_TYPES_TABLE: &str = "\
SELECT s.name AS schema_name, tt.name AS type_name, \
c.name AS column_name, TYPE_NAME(c.user_type_id) AS column_type, \
c.max_length, c.precision, c.scale, c.is_nullable \
FROM sys.table_types tt \
JOIN sys.schemas s ON s.schema_id = tt.schema_id \
JOIN sys.columns c ON c.object_id = tt.type_table_object_id \
ORDER BY s.name, tt.name, c.column_id";

/// Columns of user tables, with identity/computed/default details.
pub(crate) const Q_COLUMNS: &str = "\
SELECT s.name AS schema_name, o.name AS object_name, \
c.name AS column_name, TYPE_NAME(c.user_type_id) AS type_name, \
c.max_length, c.precision, c.scale, c.is_nullable, \
ic.seed_value AS identity_seed, ic.increment_value AS identity_increment, \
OBJECT_DEFINITION(c.default_object_id) AS default_definition, \
cc.definition AS computed_definition \
FROM sys.columns c \
JOIN sys.objects o ON o.object_id = c.object_id \
JOIN sys.schemas s ON s.schema_id = o.schema_id \
LEFT JOIN sys.identity_columns ic \
  ON ic.object_id = c.object_id AND ic.column_id = c.column_id \
LEFT JOIN sys.computed_columns cc \
  ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
WHERE o.type = 'U' \
ORDER BY s.name, o.name, c.column_id";

/// PRIMARY KEY and UNIQUE constraints with their key columns.
pub(crate) const Q_KEY_CONSTRAINTS: &str = "\
SELECT s.name AS schema_name, o.name AS object_name, \
k.name AS constraint_name, k.type AS constraint_type, c.name AS column_name \
FROM sys.key_constraints k \
JOIN sys.schemas s ON s.schema_id = k.schema_id \
JOIN sys.objects o ON o.object_id = k.parent_object_id \
JOIN sys.index_columns ic \
  ON ic.object_id = k.parent_object_id AND ic.index_id = k.unique_index_id \
JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
WHERE k.type IN ('PK','UQ') \
ORDER BY s.name, o.name, k.name, ic.key_ordinal";

/// FOREIGN KEY constraints with their column pairs and referential actions.
pub(crate) const Q_FOREIGN_KEYS: &str = "\
SELECT s.name AS schema_name, o.name AS object_name, \
fk.name AS constraint_name, pc.name AS column_name, \
rs.name AS ref_schema, ro.name AS ref_object, rc.name AS ref_column, \
fk.delete_referential_action_desc, fk.update_referential_action_desc \
FROM sys.foreign_keys fk \
JOIN sys.schemas s ON s.schema_id = fk.schema_id \
JOIN sys.objects o ON o.object_id = fk.parent_object_id \
JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
JOIN sys.columns pc \
  ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
JOIN sys.objects ro ON ro.object_id = fkc.referenced_object_id \
JOIN sys.schemas rs ON rs.schema_id = ro.schema_id \
JOIN sys.columns rc \
  ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id \
ORDER BY s.name, o.name, fk.name, fkc.constraint_column_id";

/// CHECK constraints with their expressions.
pub(crate) const Q_CHECK_CONSTRAINTS: &str = "\
SELECT s.name AS schema_name, o.name AS object_name, \
cc.name AS constraint_name, c.name AS column_name, cc.definition AS expression \
FROM sys.check_constraints cc \
JOIN sys.schemas s ON s.schema_id = cc.schema_id \
JOIN sys.objects o ON o.object_id = cc.parent_object_id \
JOIN sys.columns c \
  ON c.object_id = cc.parent_object_id AND c.column_id = cc.parent_column_id \
ORDER BY s.name, o.name, cc.name";

/// Non-constraint indexes with key and included columns.
pub(crate) const Q_INDEXES: &str = "\
SELECT s.name AS schema_name, o.name AS object_name, i.name AS index_name, \
i.is_unique, i.type_desc, i.filter_definition, \
ic.is_included_column, ic.is_descending_key, c.name AS column_name \
FROM sys.indexes i \
JOIN sys.objects o ON o.object_id = i.object_id \
JOIN sys.schemas s ON s.schema_id = o.schema_id \
JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
WHERE i.type > 0 AND i.is_primary_key = 0 AND i.is_unique_constraint = 0 \
AND o.type = 'U' AND o.is_ms_shipped = 0 \
ORDER BY s.name, o.name, i.name, ic.key_ordinal, ic.index_column_id";

/// View, procedure and function bodies from sys.sql_modules.
pub(crate) const Q_MODULES: &str = "\
SELECT s.name AS schema_name, o.name AS object_name, o.type AS object_kind, \
m.definition AS body \
FROM sys.sql_modules m \
JOIN sys.objects o ON o.object_id = m.object_id \
JOIN sys.schemas s ON s.schema_id = o.schema_id \
WHERE o.type IN ('V','P','FN','IF','TF') \
ORDER BY s.name, o.name";

/// Output columns of user views, in column order, with type parts and nullability.
pub(crate) const Q_VIEW_COLUMNS: &str = "SELECT s.name AS schema_name, o.name AS object_name, \
 c.column_id, c.name AS column_name, TYPE_NAME(c.user_type_id) AS type_name, \
 c.max_length, c.precision, c.scale, c.is_nullable \
 FROM sys.columns c JOIN sys.objects o ON o.object_id = c.object_id \
 JOIN sys.schemas s ON s.schema_id = o.schema_id \
 WHERE o.type = 'V' ORDER BY s.name, o.name, c.column_id";

/// Parameters of procedures and functions (parameter_id 0 is a scalar return).
pub(crate) const Q_PARAMETERS: &str = "\
SELECT s.name AS schema_name, o.name AS object_name, \
p.name AS parameter_name, p.parameter_id, \
TYPE_NAME(p.user_type_id) AS type_name, \
p.max_length, p.precision, p.scale, p.is_output, \
CAST(p.default_value AS nvarchar(max)) AS default_definition \
FROM sys.parameters p \
JOIN sys.objects o ON o.object_id = p.object_id \
JOIN sys.schemas s ON s.schema_id = o.schema_id \
WHERE o.type IN ('P','FN','IF','TF') \
ORDER BY s.name, o.name, p.parameter_id";

/// Synonyms with their resolved target names.
pub(crate) const Q_SYNONYMS: &str = "\
SELECT s.name AS schema_name, sn.name AS synonym_name, \
PARSENAME(sn.base_object_name, 2) AS target_schema, \
PARSENAME(sn.base_object_name, 1) AS target_object \
FROM sys.synonyms sn \
JOIN sys.schemas s ON s.schema_id = sn.schema_id \
ORDER BY s.name, sn.name";

// ---------------------------------------------------------------------------
// Row decoding helpers
// ---------------------------------------------------------------------------

/// First text value of `col`, or `None` for NULL / non-text cells.
pub(crate) fn row_text(row: &DbRow, col: &str) -> Option<String> {
    match row.get(col)? {
        DbValue::Text(s) => Some(s.clone()),
        _ => None,
    }
}

/// First integer value of `col`, or `None`.
pub(crate) fn row_i64(row: &DbRow, col: &str) -> Option<i64> {
    match row.get(col)? {
        DbValue::I64(n) => Some(*n),
        _ => None,
    }
}

/// First boolean value of `col` (BIT as bool or 0/1), or `None`.
pub(crate) fn row_bool(row: &DbRow, col: &str) -> Option<bool> {
    match row.get(col)? {
        DbValue::Bool(b) => Some(*b),
        DbValue::I64(n) => Some(*n != 0),
        _ => None,
    }
}

/// Base types the description model can represent without fabrication.
const SUPPORTED_BASE_TYPES: &[&str] = &[
    "int",
    "bigint",
    "smallint",
    "tinyint",
    "bit",
    "decimal",
    "numeric",
    "float",
    "real",
    "money",
    "smallmoney",
    "char",
    "varchar",
    "nchar",
    "nvarchar",
    "text",
    "ntext",
    "date",
    "datetime",
    "datetime2",
    "smalldatetime",
    "time",
    "datetimeoffset",
    "binary",
    "varbinary",
    "image",
    "uniqueidentifier",
    "xml",
    "sql_variant",
    "timestamp",
    "rowversion",
    "hierarchyid",
    "geometry",
    "geography",
];

/// A column type is supported when it is a known base type or a previously
/// extracted user alias type.
pub(crate) fn is_supported_type(base: &str, alias_names: &[String]) -> bool {
    if SUPPORTED_BASE_TYPES.contains(&base.to_ascii_lowercase().as_str()) {
        return true;
    }
    alias_names.iter().any(|a| a.eq_ignore_ascii_case(base))
}

/// Render a catalog base type plus length/precision into description text
/// (e.g. `nvarchar(50)`, `varchar(max)`, `decimal(18,2)`, `int`).
pub(crate) fn column_type_text(
    base: &str,
    max_length: Option<i64>,
    precision: Option<i64>,
    scale: Option<i64>,
) -> String {
    let lower = base.to_ascii_lowercase();
    let len = max_length.unwrap_or(0);
    // Only the well-known base types are rewritten; user alias names keep
    // their catalog spelling verbatim.
    match lower.as_str() {
        "varchar" | "varbinary" => {
            if len == -1 {
                format!("{base}(max)")
            } else {
                format!("{base}({len})")
            }
        }
        "char" | "binary" => format!("{base}({len})"),
        "nvarchar" => {
            if len == -1 {
                format!("{base}(max)")
            } else {
                format!("{base}({})", len / 2)
            }
        }
        "nchar" => format!("{base}({})", len / 2),
        "decimal" | "numeric" => {
            let p = precision.unwrap_or(0);
            let s = scale.unwrap_or(0);
            if p > 0 {
                format!("{base}({p},{s})")
            } else {
                base.to_string()
            }
        }
        _ => base.to_string(),
    }
}
