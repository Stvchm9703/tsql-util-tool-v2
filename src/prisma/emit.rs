//! Prisma schema and Markdown data-dictionary emitters.
//!
//! `render_prisma` maps a [`DescriptionSet`] into the intermediate
//! [`PrismaSchema`] AST (mapper rules: spec §7–§10) and renders it as
//! `schema.prisma` text (§5, §7–§9 formatting). SQL types Prisma cannot
//! represent return [`ToolError::Unsupported`] naming the column instead of
//! emitting invalid Prisma.
//!
//! `render_data_dictionary` renders the deterministic Markdown data dictionary
//! (parity with the Python `generate/data_dictionary.py`).

use crate::description::{
    Column, Constraint, DescriptionSet, IndexDescription, TableDescription, TableTypeDescription,
    ViewColumnsOrigin, ViewDescription,
};
use crate::error::ToolError;
use crate::prisma::model::{PrismaField, PrismaModel, PrismaSchema};

// ---------------------------------------------------------------------------
// T-SQL -> Prisma type mapping (sqlserver connector)
// ---------------------------------------------------------------------------

/// Base types whose Prisma scalar requires NO native attribute.
fn scalar_only(base: &str) -> Option<&'static str> {
    match base {
        "int" | "integer" => Some("Int"),
        "bigint" => Some("BigInt"),
        "bit" => Some("Boolean"),
        "float" => Some("Float"),
        _ => None,
    }
}

/// Base types mapping to a fixed `(scalar, native attribute)` with no argument.
fn fixed_native(base: &str) -> Option<(&'static str, &'static str)> {
    match base {
        "smallint" => Some(("Int", "@db.SmallInt")),
        "tinyint" => Some(("Int", "@db.TinyInt")),
        "money" => Some(("Decimal", "@db.Money")),
        "smallmoney" => Some(("Decimal", "@db.SmallMoney")),
        "real" => Some(("Float", "@db.Real")),
        "text" => Some(("String", "@db.Text")),
        "ntext" => Some(("String", "@db.NText")),
        "date" => Some(("DateTime", "@db.Date")),
        "datetime" => Some(("DateTime", "@db.DateTime")),
        "datetime2" => Some(("DateTime", "@db.DateTime2")),
        "smalldatetime" => Some(("DateTime", "@db.SmallDateTime")),
        "time" => Some(("DateTime", "@db.Time")),
        "datetimeoffset" => Some(("DateTime", "@db.DateTimeOffset")),
        "uniqueidentifier" => Some(("String", "@db.UniqueIdentifier")),
        "image" => Some(("Bytes", "@db.Image")),
        "xml" => Some(("String", "@db.Xml")),
        "timestamp" | "rowversion" => Some(("Bytes", "@db.Timestamp")),
        _ => None,
    }
}

/// Base types that carry argument(s): `(scalar, native attr keyword)`.
fn arg_native(base: &str) -> Option<(&'static str, &'static str)> {
    match base {
        "decimal" | "numeric" => Some(("Decimal", "@db.Decimal")),
        "char" => Some(("String", "@db.Char")),
        "nchar" => Some(("String", "@db.NChar")),
        "varchar" => Some(("String", "@db.VarChar")),
        "nvarchar" => Some(("String", "@db.NVarChar")),
        "binary" => Some(("Bytes", "@db.Binary")),
        "varbinary" => Some(("Bytes", "@db.VarBinary")),
        _ => None,
    }
}

/// Lowercased first token of a type string: `decimal(10,2)` -> `decimal`.
fn base_type(t: &str) -> String {
    let trimmed = t.trim();
    let first = trimmed
        .split(|c: char| c == '(' || c.is_whitespace())
        .next()
        .unwrap_or("");
    first.to_lowercase()
}

/// Inner argument string of a `base(...)` type, else `None`.
///
/// `decimal(10,2)` -> `"10,2"`; `nvarchar(max)` -> `"Max"` (capitalized);
/// whitespace inside args is collapsed.
fn type_args(t: &str) -> Option<String> {
    let start = t.find('(')?;
    let end = start + t[start..].rfind(')')?;
    let raw = &t[start + 1..end];
    let parts: Vec<String> = raw
        .split(',')
        .map(|p| {
            let p = p.trim();
            if p.eq_ignore_ascii_case("max") {
                "Max".to_string()
            } else {
                p.to_string()
            }
        })
        .collect();
    Some(parts.join(","))
}

/// True when the base type has an explicit Prisma mapping.
fn is_known(data_type: &str) -> bool {
    let base = base_type(data_type);
    scalar_only(&base).is_some() || fixed_native(&base).is_some() || arg_native(&base).is_some()
}

/// `(prisma_scalar, native_attr_or_None)` for a T-SQL type string.
/// `None` (Err) when the base type has no mapping at all.
fn map_type(data_type: &str) -> Result<(String, Option<String>), ToolError> {
    let base = base_type(data_type);
    if let Some(scalar) = scalar_only(&base) {
        return Ok((scalar.to_string(), None));
    }
    if let Some((scalar, native)) = fixed_native(&base) {
        return Ok((scalar.to_string(), Some(native.to_string())));
    }
    if let Some((scalar, keyword)) = arg_native(&base) {
        let native = match type_args(data_type) {
            Some(args) => format!("{keyword}({args})"),
            None => keyword.to_string(),
        };
        return Ok((scalar.to_string(), Some(native)));
    }
    Err(ToolError::Unsupported(format!(
        "unmapped SQL type for Prisma: {data_type}"
    )))
}

// ---------------------------------------------------------------------------
// Identifier naming and sanitization (§8)
// ---------------------------------------------------------------------------

/// Conservative Prisma reserved-word set (keywords + scalar type names).
fn is_reserved(name: &str) -> bool {
    matches!(
        name,
        "model"
            | "view"
            | "type"
            | "enum"
            | "datasource"
            | "generator"
            | "true"
            | "false"
            | "null"
            | "Int"
            | "BigInt"
            | "String"
            | "Boolean"
            | "Float"
            | "Decimal"
            | "DateTime"
            | "Bytes"
            | "Json"
    )
}

fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_') && !is_reserved(name)
}

fn sanitize(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert(0, '_');
    }
    if s.is_empty() {
        s.push('_');
    }
    s
}

/// `(prisma_identifier, db_name_or_None)` for a raw DB name.
fn ident(name: &str) -> (String, Option<String>) {
    if is_valid_identifier(name) {
        (name.to_string(), None)
    } else {
        (sanitize(name), Some(name.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Default-expression translation (§7)
// ---------------------------------------------------------------------------

fn strip_wrapping_parens(expr: &str) -> String {
    let mut e = expr.trim().to_string();
    while e.starts_with('(') && e.ends_with(')') {
        let inner = e[1..e.len() - 1].trim();
        // Only strip if the parens are balanced wrappers around the whole expr.
        let mut depth = 0i32;
        let mut ok = true;
        for ch in inner.chars() {
            if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth < 0 {
                    ok = false;
                    break;
                }
            }
        }
        if !ok || depth != 0 {
            break;
        }
        e = inner.to_string();
    }
    e
}

/// Translate a T-SQL default expression into a Prisma `@default(...)`.
fn default_attr(default: &str, scalar: &str) -> String {
    let inner = strip_wrapping_parens(default);

    // Date/time "now" functions, e.g. getdate(), (getdate()), sysdatetime().
    let fn_name: String = inner.trim_end_matches([')', '(']).trim().to_lowercase();
    if matches!(fn_name.as_str(), "getdate" | "sysdatetime" | "getutcdate") {
        return "@default(now())".to_string();
    }

    // Quoted string literal: 'x' or N'x'.
    let bytes = inner.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let open_quote =
            if (first == b'n' || first == b'N') && bytes.len() >= 3 && bytes[1] == b'\'' {
                2
            } else if first == b'\'' {
                1
            } else {
                0
            };
        if open_quote > 0 && inner.ends_with('\'') {
            let text = &inner[open_quote..inner.len() - 1];
            let text = text.replace("''", "'");
            let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
            return format!("@default(\"{escaped}\")");
        }
    }

    // Integer literal.
    let digits = inner
        .strip_prefix(['+', '-'])
        .unwrap_or(inner.as_str())
        .trim();
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        if scalar == "Boolean" {
            let nonzero = inner.trim_start_matches(['+', '-']) != "0";
            return if nonzero {
                "@default(true)".to_string()
            } else {
                "@default(false)".to_string()
            };
        }
        return format!("@default({inner})");
    }

    // Fallback — database-generated expression (raw, unwrapped-once form).
    let escaped = inner.replace('\\', "\\\\").replace('"', "\\\"");
    format!("@default(dbgenerated(\"{escaped}\"))")
}

// ---------------------------------------------------------------------------
// Mapper: descriptions -> PrismaSchema AST
// ---------------------------------------------------------------------------

const CT_PRIMARY_KEY: &str = "PRIMARY KEY";
const CT_UNIQUE: &str = "UNIQUE";
const CT_FOREIGN_KEY: &str = "FOREIGN KEY";

fn column_to_field(
    context: &str,
    col: &Column,
    is_pk: bool,
    is_single_unique: bool,
    fk_doc: Option<&str>,
) -> Result<PrismaField, ToolError> {
    let (scalar, native) = map_type(&col.data_type).map_err(|_| {
        ToolError::Unsupported(format!(
            "{context}: column `{}` has type `{}`",
            col.name, col.data_type
        ))
    })?;
    let (name, db_name) = ident(&col.name);

    let mut attrs: Vec<String> = Vec::new();
    let mut docs: Vec<String> = Vec::new();

    if is_pk {
        attrs.push("@id".to_string());
    }
    if is_single_unique {
        attrs.push("@unique".to_string());
    }

    let is_identity = col.identity.is_some() && (scalar == "Int" || scalar == "BigInt");
    if is_identity {
        attrs.push("@default(autoincrement())".to_string());
    }

    if let Some(computed) = &col.computed {
        docs.push(format!("computed: {computed}"));
    } else if !is_identity && let Some(default) = &col.default {
        attrs.push(default_attr(default, &scalar));
    }

    if let Some(native) = native {
        attrs.push(native);
    }
    if let Some(doc) = fk_doc {
        docs.push(doc.to_string());
    }

    let optional = col.nullable && !is_pk;

    Ok(PrismaField {
        name,
        db_name,
        ty: scalar,
        optional,
        attrs,
        doc: if docs.is_empty() {
            None
        } else {
            Some(docs.join("; "))
        },
    })
}

fn pk_columns(constraints: &[Constraint]) -> Vec<String> {
    constraints
        .iter()
        .find(|c| c.constraint_type == CT_PRIMARY_KEY)
        .map(|c| c.columns.clone())
        .unwrap_or_default()
}

/// Each FK column -> its `FK -> schema.table(cols)` doc string.
fn fk_docs_by_column(constraints: &[Constraint]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for c in constraints
        .iter()
        .filter(|c| c.constraint_type == CT_FOREIGN_KEY)
    {
        if let Some(fk) = &c.fk {
            let doc = format!(
                "FK -> {}.{}({})",
                fk.ref_schema,
                fk.ref_table,
                fk.ref_columns.join(",")
            );
            for col in &c.columns {
                out.entry(col.clone()).or_insert_with(|| doc.clone());
            }
        }
    }
    out
}

/// Distinct uniqueness column-sets from UNIQUE constraints + unique indexes.
fn unique_col_sets(
    table: &TableDescription,
    table_indexes: &[&IndexDescription],
) -> Vec<Vec<String>> {
    let mut seen: Vec<Vec<String>> = Vec::new(); // sorted-key dedup
    let mut result: Vec<Vec<String>> = Vec::new();

    fn add(seen: &mut Vec<Vec<String>>, result: &mut Vec<Vec<String>>, cols: Vec<String>) {
        if cols.is_empty() {
            return;
        }
        let mut key = cols.clone();
        key.sort();
        if seen.contains(&key) {
            return;
        }
        seen.push(key);
        result.push(cols);
    }

    for c in &table.constraints {
        if c.constraint_type == CT_UNIQUE {
            add(&mut seen, &mut result, c.columns.clone());
        }
    }
    for idx in table_indexes {
        if idx.unique {
            add(
                &mut seen,
                &mut result,
                idx.columns.iter().map(|ic| ic.name.clone()).collect(),
            );
        }
    }
    result
}

/// Resolve the Prisma identifier used for `col_name`.
fn field_name_for(col_name: &str, columns: &[Column]) -> String {
    let raw = columns
        .iter()
        .find(|c| c.name == col_name)
        .map(|c| c.name.as_str())
        .unwrap_or(col_name);
    ident(raw).0
}

fn table_to_model(
    table: &TableDescription,
    indexes: &[IndexDescription],
) -> Result<PrismaModel, ToolError> {
    let table_indexes: Vec<&IndexDescription> = indexes
        .iter()
        .filter(|i| i.schema == table.schema && i.table == table.name)
        .collect();

    let pk_cols = pk_columns(&table.constraints);
    let unique_sets = unique_col_sets(table, &table_indexes);
    let single_unique_cols: Vec<&String> = unique_sets
        .iter()
        .filter(|s| s.len() == 1)
        .map(|s| &s[0])
        .collect();
    let fk_docs = fk_docs_by_column(&table.constraints);

    let context = format!("{}.{}", table.schema, table.name);
    let mut fields: Vec<PrismaField> = Vec::new();
    for col in &table.columns {
        let is_pk = pk_cols.len() == 1 && pk_cols.contains(&col.name);
        let is_single_unique = single_unique_cols.iter().any(|c| **c == col.name);
        let fk = fk_docs.get(&col.name).map(String::as_str);
        fields.push(column_to_field(&context, col, is_pk, is_single_unique, fk)?);
    }

    let mut block_attrs: Vec<String> = Vec::new();

    // Composite PK -> @@id([...])
    if pk_cols.len() > 1 {
        let names: Vec<String> = pk_cols
            .iter()
            .map(|c| field_name_for(c, &table.columns))
            .collect();
        block_attrs.push(format!("@@id([{}])", names.join(", ")));
    }

    // Composite unique -> @@unique([...])
    for cols in &unique_sets {
        if cols.len() > 1 {
            let names: Vec<String> = cols
                .iter()
                .map(|c| field_name_for(c, &table.columns))
                .collect();
            block_attrs.push(format!("@@unique([{}])", names.join(", ")));
        }
    }

    // Non-unique indexes -> @@index([...])
    for idx in &table_indexes {
        if !idx.unique {
            let names: Vec<String> = idx
                .columns
                .iter()
                .map(|ic| field_name_for(&ic.name, &table.columns))
                .collect();
            block_attrs.push(format!("@@index([{}])", names.join(", ")));
        }
    }

    block_attrs.push(format!("@@schema(\"{}\")", table.schema));

    let (name, db_name) = ident(&table.name);
    Ok(PrismaModel {
        name,
        db_name,
        fields,
        block_attrs,
        schema: table.schema.clone(),
        is_view: false,
        doc: None,
    })
}

fn table_type_to_model(tt: &TableTypeDescription) -> Result<PrismaModel, ToolError> {
    let context = format!("{}.{}", tt.schema, tt.name);
    let mut fields: Vec<PrismaField> = Vec::new();
    for col in &tt.columns {
        fields.push(column_to_field(&context, col, false, false, None)?);
    }
    let (name, db_name) = ident(&tt.name);
    Ok(PrismaModel {
        name,
        db_name,
        fields,
        block_attrs: vec![format!("@@schema(\"{}\")", tt.schema)],
        schema: tt.schema.clone(),
        is_view: false,
        doc: Some("table type (informational; not a real table)".to_string()),
    })
}

/// Map a view to a Prisma `view` block: catalog-verified fields carry the
/// mapped scalar type and native attribute, with `?` following nullability;
/// parser-only fields stay `String` placeholders flagged in their doc. No
/// `@id` is ever emitted for a view.
fn view_to_model(view: &ViewDescription) -> Result<PrismaModel, ToolError> {
    let verified = view.columns_origin == Some(ViewColumnsOrigin::Catalog);
    let mut fields: Vec<PrismaField> = Vec::new();
    for col in &view.columns {
        let (fname, db_name) = ident(&col.name);
        if verified && let Some(data_type) = &col.data_type {
            let (scalar, native) = map_type(data_type).map_err(|_| {
                ToolError::Unsupported(format!(
                    "view {}.{}: column `{}` has type `{data_type}`",
                    view.schema, view.name, col.name
                ))
            })?;
            fields.push(PrismaField {
                name: fname,
                db_name,
                ty: scalar,
                optional: col.nullable.unwrap_or(true),
                attrs: native.into_iter().collect(),
                doc: None,
            });
        } else {
            fields.push(PrismaField {
                name: fname,
                db_name,
                ty: "String".to_string(),
                optional: true,
                attrs: Vec::new(),
                doc: Some("TODO: verify type".to_string()),
            });
        }
    }
    let (name, db_name) = ident(&view.name);
    Ok(PrismaModel {
        name,
        db_name,
        fields,
        block_attrs: vec![format!("@@schema(\"{}\")", view.schema)],
        schema: view.schema.clone(),
        is_view: true,
        doc: Some(if verified {
            "view: field types verified from catalog metadata; add @id/@unique before use"
                .to_string()
        } else {
            "view: fields are name-only placeholders; add @id/@unique and real types before use"
                .to_string()
        }),
    })
}

fn table_types(set: &DescriptionSet) -> Vec<&TableTypeDescription> {
    set.types
        .iter()
        .filter_map(|t| match t {
            crate::description::TypeDescription::Table(tt) => Some(tt),
            _ => None,
        })
        .collect()
}

/// Build the intermediate [`PrismaSchema`] AST from a description set.
fn build_prisma_schema(set: &DescriptionSet) -> Result<PrismaSchema, ToolError> {
    let mut models: Vec<PrismaModel> = Vec::new();
    for table in &set.tables {
        models.push(table_to_model(table, &set.indexes)?);
    }
    for tt in table_types(set) {
        models.push(table_type_to_model(tt)?);
    }

    let mut views: Vec<PrismaModel> = Vec::new();
    for view in &set.views {
        views.push(view_to_model(view)?);
    }
    let emit_views = !views.is_empty();

    let mut all_schemas: Vec<String> = models
        .iter()
        .map(|m| m.schema.clone())
        .chain(views.iter().map(|v| v.schema.clone()))
        .collect();
    all_schemas.sort();
    all_schemas.dedup();

    Ok(PrismaSchema {
        schemas: all_schemas,
        models,
        views,
        emit_views,
    })
}

// ---------------------------------------------------------------------------
// Emitter: PrismaSchema AST -> schema.prisma text
// ---------------------------------------------------------------------------

const HEADER: &str = "// Generated by `tsql-util parse --prisma`. Do not edit by hand.";
const INDENT: &str = "  ";

/// Canonical block-attribute ordering by leading keyword.
const BLOCK_ORDER: [&str; 5] = ["@@id", "@@unique", "@@index", "@@map", "@@schema"];

fn quoted_list(items: &[String]) -> String {
    let joined: Vec<String> = items.iter().map(|i| format!("\"{i}\"")).collect();
    format!("[{}]", joined.join(", "))
}

fn emit_datasource(schema: &PrismaSchema) -> String {
    [
        "datasource db {".to_string(),
        format!("{INDENT}provider = \"sqlserver\""),
        format!("{INDENT}url      = env(\"DATABASE_URL\")"),
        format!("{INDENT}schemas  = {}", quoted_list(&schema.schemas)),
        "}".to_string(),
    ]
    .join("\n")
}

fn emit_generator(schema: &PrismaSchema) -> String {
    let mut features = vec!["multiSchema".to_string()];
    if schema.emit_views {
        features.push("views".to_string());
    }
    [
        "generator client {".to_string(),
        format!("{INDENT}provider        = \"prisma-client-js\""),
        format!("{INDENT}previewFeatures = {}", quoted_list(&features)),
        "}".to_string(),
    ]
    .join("\n")
}

fn field_line(field: &PrismaField) -> String {
    let type_token = if field.optional {
        format!("{}?", field.ty)
    } else {
        field.ty.clone()
    };
    let mut parts: Vec<String> = vec![field.name.clone(), type_token];
    parts.extend(field.attrs.iter().cloned());
    if let Some(db_name) = &field.db_name {
        parts.push(format!("@map(\"{db_name}\")"));
    }
    format!("{INDENT}{}", parts.join(" "))
}

fn block_attr_rank(attr: &str) -> usize {
    BLOCK_ORDER
        .iter()
        .position(|p| attr.starts_with(p))
        .unwrap_or(BLOCK_ORDER.len())
}

fn order_block_attrs(model: &PrismaModel) -> Vec<String> {
    let mut attrs = model.block_attrs.clone();
    // Derive @@map from db_name (the mapper never puts @@map into block_attrs).
    if let Some(db_name) = &model.db_name {
        attrs.push(format!("@@map(\"{db_name}\")"));
    }
    // Stable sort preserves original order within the same rank.
    attrs.sort_by_key(|a: &String| block_attr_rank(a));
    attrs
}

fn emit_model(model: &PrismaModel) -> String {
    let keyword = if model.is_view { "view" } else { "model" };
    let mut lines: Vec<String> = vec![format!("{keyword} {} {{", model.name)];

    if let Some(doc) = &model.doc {
        lines.push(format!("{INDENT}/// {doc}"));
    }

    for field in &model.fields {
        if let Some(doc) = &field.doc {
            lines.push(format!("{INDENT}/// {doc}"));
        }
        lines.push(field_line(field));
    }

    for attr in order_block_attrs(model) {
        lines.push(format!("{INDENT}{attr}"));
    }

    lines.push("}".to_string());
    lines.join("\n")
}

/// Render the full `schema.prisma` document text for a description set.
pub fn render_prisma(set: &DescriptionSet) -> Result<String, ToolError> {
    let schema = build_prisma_schema(set)?;

    let mut blocks: Vec<String> = vec![
        HEADER.to_string(),
        emit_datasource(&schema),
        emit_generator(&schema),
    ];
    for model in &schema.models {
        blocks.push(emit_model(model));
    }
    for view in &schema.views {
        blocks.push(emit_model(view));
    }

    Ok(blocks.join("\n\n") + "\n")
}

// ---------------------------------------------------------------------------
// Data dictionary emitter
// ---------------------------------------------------------------------------

/// Render a deterministic Markdown data dictionary for a description set.
///
/// Objects are listed by qualified name (alphabetical object, ordinal column)
/// so repeated calls with the same input always produce identical text.
pub fn render_data_dictionary(set: &DescriptionSet) -> Result<String, ToolError> {
    let mut lines: Vec<String> = vec!["# Database".to_string(), String::new()];

    // Tables.
    lines.push("## Tables".to_string());
    lines.push(String::new());
    let mut tables: Vec<&TableDescription> = set.tables.iter().collect();
    tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    for table in tables {
        lines.push(format!("### {}.{}", table.schema, table.name));
        lines.push(String::new());
        lines.push("| Column | Type | Nullable | Default |".to_string());
        lines.push("| --- | --- | --- | --- |".to_string());
        for col in &table.columns {
            let nullable_str = if col.nullable { "YES" } else { "NO" };
            let default_str = col.default.as_deref().unwrap_or("-");
            lines.push(format!(
                "| {} | {} | {} | {} |",
                col.name, col.data_type, nullable_str, default_str
            ));
        }
        lines.push(String::new());
    }

    // Views.
    lines.push("## Views".to_string());
    lines.push(String::new());
    let mut views: Vec<&ViewDescription> = set.views.iter().collect();
    views.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    for view in views {
        lines.push(format!("- {}.{}", view.schema, view.name));
    }
    lines.push(String::new());

    // Stored Procedures.
    lines.push("## Stored Procedures".to_string());
    lines.push(String::new());
    let mut procedures: Vec<&crate::description::ProcedureDescription> =
        set.procedures.iter().collect();
    procedures.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    for proc in procedures {
        lines.push(format!("- {}.{}", proc.schema, proc.name));
    }
    lines.push(String::new());

    // Functions.
    lines.push("## Functions".to_string());
    lines.push(String::new());
    let mut functions: Vec<&crate::description::FunctionDescription> =
        set.functions.iter().collect();
    functions.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    for func in functions {
        lines.push(format!("- {}.{}", func.schema, func.name));
    }
    lines.push(String::new());

    Ok(lines.join("\n"))
}
