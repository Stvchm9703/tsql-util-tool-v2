//! Live-catalog extraction: build a [`DescriptionSet`] from a SQL Server
//! [`DbSession`] without ever fabricating a definition.
//!
//! SQL bodies (views, procedures, functions) are stored byte-for-byte as the
//! server returned them. An unknown or unsupported column type is an error
//! naming the object and column, never a guessed type. After extraction the
//! offline view-provenance resolver records each view column's source.

use std::collections::HashMap;

use crate::db::catalog as cat;
use crate::db::{DbRow, DbSession};
use crate::description::{
    AliasTypeDescription, Column, Constraint, DescriptionSet, ForeignKeyRef, FunctionDescription,
    Identity, IndexColumn, IndexDescription, MetaDescription, Parameter, ProcedureDescription,
    SynonymDescription, TableDescription, TableTypeDescription, TypeDescription, ViewDescription,
};
use crate::error::ToolError;

/// Extract every supported object kind from the live catalog behind
/// `session`, then run the offline view-provenance resolver.
pub async fn extract_descriptions(
    session: &mut impl DbSession,
) -> Result<DescriptionSet, ToolError> {
    let mut set = DescriptionSet {
        meta: Some(MetaDescription::default()),
        ..DescriptionSet::default()
    };

    // 1. Alias types first: their names validate later column types.
    let mut alias_names: Vec<String> = Vec::new();
    for row in session.query(cat::Q_TYPES_ALIAS, &[]).await? {
        let schema = req_text(&row, "schema_name")?;
        let name = req_text(&row, "type_name")?;
        let base = req_text(&row, "base_type")?;
        if !cat::is_supported_type(&base, &alias_names) {
            return Err(ToolError::Unsupported(format!(
                "type {schema}.{name}: unsupported base type {base}"
            )));
        }
        alias_names.push(name.clone());
        set.types.push(TypeDescription::Alias(AliasTypeDescription {
            schema,
            name,
            base_type: cat::column_type_text(
                &base,
                cat::row_i64(&row, "max_length"),
                cat::row_i64(&row, "precision"),
                cat::row_i64(&row, "scale"),
            ),
            nullable: cat::row_bool(&row, "is_nullable").unwrap_or(true),
        }));
    }

    // 2. TABLE type columns.
    let rows = session.query(cat::Q_TYPES_TABLE, &[]).await?;
    let mut tt: Vec<TableTypeDescription> = Vec::new();
    group_rows(rows, &["schema_name", "type_name"], |key, rows| {
        tt.push(table_type(&key[0], &key[1], rows, &alias_names)?);
        Ok(())
    })?;
    for t in tt {
        set.types.push(TypeDescription::Table(t));
    }

    // 3. Tables with columns.
    let rows = session.query(cat::Q_COLUMNS, &[]).await?;
    let mut tables: Vec<TableDescription> = Vec::new();
    group_rows(rows, &["schema_name", "object_name"], |key, rows| {
        let mut t = TableDescription {
            schema: key[0].clone(),
            name: key[1].clone(),
            columns: Vec::new(),
            constraints: Vec::new(),
            dependencies_references: Vec::new(),
        };
        for r in rows {
            t.columns
                .push(decode_column(r, &key[0], &key[1], &alias_names)?);
        }
        tables.push(t);
        Ok(())
    })?;
    set.tables = tables;

    // 4. Constraints: PRIMARY KEY / UNIQUE, FOREIGN KEY, CHECK.
    let rows = session.query(cat::Q_KEY_CONSTRAINTS, &[]).await?;
    let mut cons: HashMap<(String, String), Vec<Constraint>> = HashMap::new();
    group_rows(
        rows,
        &["schema_name", "object_name", "constraint_name"],
        |key, rows| {
            let ctype = match rows
                .first()
                .and_then(|r| cat::row_text(r, "constraint_type"))
                .as_deref()
            {
                Some("PK") => "PRIMARY KEY",
                Some("UQ") => "UNIQUE",
                other => {
                    return Err(ToolError::Unsupported(format!(
                        "constraint {} on {}.{}: unsupported constraint type {other:?}",
                        key[2], key[0], key[1]
                    )));
                }
            };
            cons.entry((key[0].clone(), key[1].clone()))
                .or_default()
                .push(Constraint {
                    constraint_type: ctype.to_string(),
                    name: key[2].clone(),
                    columns: rows
                        .iter()
                        .filter_map(|r| cat::row_text(r, "column_name"))
                        .collect(),
                    clustered: None,
                    fk: None,
                    expression: None,
                });
            Ok(())
        },
    )?;
    let rows = session.query(cat::Q_FOREIGN_KEYS, &[]).await?;
    let mut fks: HashMap<String, Constraint> = HashMap::new();
    for r in &rows {
        let (schema, obj) = (
            cat::row_text(r, "schema_name").unwrap_or_default(),
            cat::row_text(r, "object_name").unwrap_or_default(),
        );
        let cname = cat::row_text(r, "constraint_name").unwrap_or_default();
        let key = format!("{schema}.{obj}.{cname}");
        let e = fks.entry(key).or_insert_with(|| Constraint {
            constraint_type: "FOREIGN KEY".to_string(),
            name: cname.clone(),
            columns: Vec::new(),
            clustered: None,
            fk: Some(ForeignKeyRef {
                ref_schema: cat::row_text(r, "ref_schema").unwrap_or_default(),
                ref_table: cat::row_text(r, "ref_object").unwrap_or_default(),
                ref_columns: Vec::new(),
                on_delete: cat::row_text(r, "delete_referential_action_desc")
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                on_update: cat::row_text(r, "update_referential_action_desc")
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
            }),
            expression: None,
        });
        if let Some(col) = cat::row_text(r, "column_name") {
            e.columns.push(col);
        }
        if let Some(fk) = &mut e.fk
            && let Some(rc) = cat::row_text(r, "ref_column")
        {
            fk.ref_columns.push(rc);
        }
    }
    for (obj_key, first) in fks {
        let Some((schema, obj)) = split_obj_key(&obj_key) else {
            continue;
        };
        cons.entry((schema, obj)).or_default().push(first);
    }
    let rows = session.query(cat::Q_CHECK_CONSTRAINTS, &[]).await?;
    for r in &rows {
        let (schema, obj) = (
            cat::row_text(r, "schema_name").unwrap_or_default(),
            cat::row_text(r, "object_name").unwrap_or_default(),
        );
        cons.entry((schema, obj)).or_default().push(Constraint {
            constraint_type: "CHECK".to_string(),
            name: cat::row_text(r, "constraint_name").unwrap_or_default(),
            columns: cat::row_text(r, "column_name")
                .map(|c| vec![c])
                .unwrap_or_default(),
            clustered: None,
            fk: None,
            expression: cat::row_text(r, "expression"),
        });
    }
    for t in &mut set.tables {
        if let Some(list) = cons.remove(&(t.schema.clone(), t.name.clone())) {
            t.constraints = list;
        }
    }

    // 5. Indexes.
    let rows = session.query(cat::Q_INDEXES, &[]).await?;
    let mut idx: HashMap<(String, String, String), IndexDescription> = HashMap::new();
    for r in &rows {
        let key = (
            cat::row_text(r, "schema_name").unwrap_or_default(),
            cat::row_text(r, "object_name").unwrap_or_default(),
            cat::row_text(r, "index_name").unwrap_or_default(),
        );
        let e = idx.entry(key.clone()).or_insert_with(|| IndexDescription {
            schema: key.0.clone(),
            table: key.1.clone(),
            name: key.2.clone(),
            unique: cat::row_bool(r, "is_unique").unwrap_or(false),
            clustered: cat::row_text(r, "type_desc")
                .map(|d| d.eq_ignore_ascii_case("CLUSTERED"))
                .unwrap_or(false),
            columns: Vec::new(),
            include: Vec::new(),
            filter: cat::row_text(r, "filter_definition"),
            dependencies_references: Vec::new(),
        });
        let col = IndexColumn {
            name: cat::row_text(r, "column_name").unwrap_or_default(),
            direction: if cat::row_bool(r, "is_descending_key").unwrap_or(false) {
                "desc".to_string()
            } else {
                "asc".to_string()
            },
        };
        if cat::row_bool(r, "is_included_column").unwrap_or(false) {
            e.include.push(col.name);
        } else {
            e.columns.push(col);
        }
    }
    for (_, v) in idx {
        set.indexes.push(v);
    }

    // 6. Module bodies: views, procedures, functions (exact server text).
    let rows = session.query(cat::Q_MODULES, &[]).await?;
    for r in &rows {
        let schema = cat::row_text(r, "schema_name").unwrap_or_default();
        let name = cat::row_text(r, "object_name").unwrap_or_default();
        // sys.objects.type is char(2): single-letter kinds arrive as "P ", "V ".
        let kind = cat::row_text(r, "object_kind")
            .unwrap_or_default()
            .trim_end()
            .to_string();
        let body = cat::row_text(r, "body").ok_or_else(|| {
            ToolError::Unsupported(format!(
                "module {schema}.{name}: no SQL definition returned by the server"
            ))
        })?;
        match kind.as_str() {
            "V" => set.views.push(ViewDescription {
                schema,
                name,
                body,
                columns: Vec::new(),
                dependencies_references: Vec::new(),
            }),
            "P" => set.procedures.push(ProcedureDescription {
                schema,
                name,
                body,
                parameters: Vec::new(),
                dependencies_references: Vec::new(),
            }),
            "FN" | "IF" | "TF" => set.functions.push(FunctionDescription {
                schema,
                name,
                body,
                parameters: Vec::new(),
                return_type: None,
                dependencies_references: Vec::new(),
            }),
            other => {
                return Err(ToolError::Unsupported(format!(
                    "module {schema}.{name}: unsupported object kind {other:?}"
                )));
            }
        }
    }

    // 7. Parameters (parameter_id 0 of a scalar function is its return type).
    let rows = session.query(cat::Q_PARAMETERS, &[]).await?;
    for r in &rows {
        let schema = cat::row_text(r, "schema_name").unwrap_or_default();
        let name = cat::row_text(r, "object_name").unwrap_or_default();
        let pid = cat::row_i64(r, "parameter_id").unwrap_or(1);
        let base = cat::row_text(r, "type_name").unwrap_or_default();
        let type_text = cat::column_type_text(
            &base,
            cat::row_i64(r, "max_length"),
            cat::row_i64(r, "precision"),
            cat::row_i64(r, "scale"),
        );
        if pid == 0 {
            if let Some(f) = set
                .functions
                .iter_mut()
                .find(|f| f.schema == schema && f.name == name)
            {
                f.return_type = Some(type_text);
            }
            continue;
        }
        let p = Parameter {
            name: cat::row_text(r, "parameter_name").unwrap_or_default(),
            data_type: type_text,
            direction: if cat::row_bool(r, "is_output").unwrap_or(false) {
                "out".to_string()
            } else {
                "in".to_string()
            },
            default: cat::row_text(r, "default_definition"),
        };
        if let Some(f) = set
            .functions
            .iter_mut()
            .find(|f| f.schema == schema && f.name == name)
        {
            f.parameters.push(p);
        } else if let Some(pr) = set
            .procedures
            .iter_mut()
            .find(|pr| pr.schema == schema && pr.name == name)
        {
            pr.parameters.push(p);
        }
    }

    // 8. Synonyms.
    for r in session.query(cat::Q_SYNONYMS, &[]).await? {
        set.synonyms.push(SynonymDescription {
            schema: cat::row_text(&r, "schema_name").unwrap_or_default(),
            name: cat::row_text(&r, "synonym_name").unwrap_or_default(),
            target_schema: cat::row_text(&r, "target_schema").unwrap_or_default(),
            target_name: cat::row_text(&r, "target_object").unwrap_or_default(),
            dependencies_references: Vec::new(),
        });
    }

    // 9. View column provenance (offline resolver from the parsing core).
    crate::sql::parse::resolve_view_provenance(&mut set);

    Ok(set)
}

/// Split `schema.object.constraint` back into its first two parts.
fn split_obj_key(key: &str) -> Option<(String, String)> {
    let mut it = key.split('.');
    let schema = it.next()?.to_string();
    let obj = it.next()?.to_string();
    Some((schema, obj))
}

/// Required text cell, or an Unsupported error naming the missing column.
fn req_text(row: &DbRow, col: &str) -> Result<String, ToolError> {
    cat::row_text(row, col).ok_or_else(|| {
        ToolError::Unsupported(format!(
            "catalog row: missing or NULL column {col} (names: {:?})",
            row.columns
        ))
    })
}

/// Group sorted catalog rows by the named key columns and call `f` per group.
fn group_rows(
    rows: Vec<DbRow>,
    key_cols: &[&str],
    mut f: impl FnMut(&[String], &[DbRow]) -> Result<(), ToolError>,
) -> Result<(), ToolError> {
    let mut i = 0;
    while i < rows.len() {
        let key: Vec<String> = key_cols
            .iter()
            .map(|c| req_text(&rows[i], c).unwrap_or_default())
            .collect();
        let start = i;
        while i < rows.len() {
            let cur: Vec<String> = key_cols
                .iter()
                .map(|c| cat::row_text(&rows[i], c).unwrap_or_default())
                .collect();
            if cur != key {
                break;
            }
            i += 1;
        }
        f(&key, &rows[start..i])?;
    }
    Ok(())
}

/// One TABLE-type column list.
fn table_type(
    schema: &str,
    name: &str,
    rows: &[DbRow],
    alias_names: &[String],
) -> Result<TableTypeDescription, ToolError> {
    let mut columns = Vec::new();
    for r in rows {
        columns.push(decode_column(r, schema, name, alias_names)?);
    }
    Ok(TableTypeDescription {
        schema: schema.to_string(),
        name: name.to_string(),
        columns,
        dependencies_references: Vec::new(),
    })
}

/// Decode one column row; unknown types are an error naming object + column.
fn decode_column(
    r: &DbRow,
    schema: &str,
    obj: &str,
    alias_names: &[String],
) -> Result<Column, ToolError> {
    let name = req_text(r, "column_name")?;
    let base = cat::row_text(r, "column_type")
        .or_else(|| cat::row_text(r, "type_name"))
        .ok_or_else(|| {
            ToolError::Unsupported(format!(
                "object {schema}.{obj} column {name}: catalog returned no type name"
            ))
        })?;
    if !cat::is_supported_type(&base, alias_names) {
        return Err(ToolError::Unsupported(format!(
            "object {schema}.{obj} column {name}: unsupported type {base}"
        )));
    }
    Ok(Column {
        name,
        data_type: cat::column_type_text(
            &base,
            cat::row_i64(r, "max_length"),
            cat::row_i64(r, "precision"),
            cat::row_i64(r, "scale"),
        ),
        nullable: cat::row_bool(r, "is_nullable").unwrap_or(true),
        default: cat::row_text(r, "default_definition"),
        identity: cat::row_i64(r, "identity_seed").map(|seed| Identity {
            seed,
            increment: cat::row_i64(r, "identity_increment").unwrap_or(1),
        }),
        computed: cat::row_text(r, "computed_definition"),
        check: None,
        is_clustered: None,
    })
}
