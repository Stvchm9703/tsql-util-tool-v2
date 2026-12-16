//! `migrate.toml` project configuration for the migration engine.
//!
//! Credentials NEVER live in `migrate.toml`; they stay in environment
//! variables. The file carries only engine identity, tracking/history
//! table names, the migrations directory, per-table data policies and
//! the default author identity.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::data::plan::{AuditClock, SoftDeletePolicy, TablePolicy};
use crate::description::{DescriptionSet, Engine};
use crate::error::ToolError;

/// Project-level defaults that may supply the explicit deleted value,
/// actor and audit clock for tables that opt into soft delete but do not
/// override them. A table that opts in and has neither an explicit value
/// here nor per-table is rejected (the deleted value is never assumed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftDeletePolicyDefaults {
    /// The configured deleted status code (e.g. `D`); never assumed.
    pub deleted_value: String,
    /// Configured actor recorded in the modified-by audit column.
    pub actor: String,
    /// Configured server-time source for the modified-on audit column.
    pub audit_clock: AuditClock,
}

/// Fully validated migration project configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct MigrationConfig {
    /// Target engine; SQL Server 2017 (compatibility level 140) only.
    pub engine: Engine,
    /// Schema of the applied-state tracker and history tables.
    pub tracking_schema: String,
    /// Applied-state tracker table (Python-compatible `__migrations`).
    pub tracking_table: String,
    /// Append-only history table (`__migration_history`).
    pub history_table: String,
    /// Project-relative directory holding migration files.
    pub migrations_dir: PathBuf,
    /// Per-table data policies.
    pub data_tables: Vec<TablePolicy>,
    /// Project-level soft-delete defaults, when configured.
    pub soft_delete_defaults: Option<SoftDeletePolicyDefaults>,
    /// Author stamped into new migrations and history rows.
    pub default_author: String,
}

// ---------------------------------------------------------------------------
// Raw (serde) mirror of migrate.toml; validated and converted below.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RawConfig {
    engine: RawEngine,
    #[serde(default)]
    tracking_schema: Option<String>,
    #[serde(default)]
    tracking_table: Option<String>,
    #[serde(default)]
    history_table: Option<String>,
    #[serde(default)]
    migrations_dir: Option<PathBuf>,
    #[serde(default)]
    default_author: Option<String>,
    #[serde(default)]
    soft_delete_defaults: Option<RawDefaults>,
    #[serde(default)]
    data_tables: Vec<RawTable>,
}

#[derive(Debug, Deserialize)]
struct RawEngine {
    kind: String,
    dialect: String,
    #[serde(default)]
    compatibility_level: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct RawDefaults {
    #[serde(default)]
    deleted_value: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    audit_clock: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTable {
    table: String,
    #[serde(default)]
    key_columns: Vec<String>,
    #[serde(default)]
    collation: Option<String>,
    #[serde(default)]
    soft_delete: Option<RawSoftDelete>,
}

#[derive(Debug, Deserialize)]
struct RawSoftDelete {
    #[serde(default)]
    status_column: Option<String>,
    #[serde(default)]
    deleted_value: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    audit_clock: Option<String>,
    #[serde(default)]
    created_by: Option<String>,
    #[serde(default)]
    created_on: Option<String>,
    #[serde(default)]
    modified_by: Option<String>,
    #[serde(default)]
    modified_on: Option<String>,
}

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

/// SQL identifier accepted in generated DDL: ASCII letters, digits and
/// underscore only. Anything else (brackets, quotes, dots) is rejected so
/// a config value can never change SQL structure.
fn validate_identifier(kind: &str, name: &str) -> Result<(), ToolError> {
    let ok = !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.bytes().next().is_some_and(|b| b.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(ToolError::Validation(format!(
            "invalid {kind} identifier: {name}"
        )))
    }
}

/// Validate a `schema.name` qualified table name.
fn validate_table_name(name: &str) -> Result<(), ToolError> {
    let Some((schema, table)) = name.split_once('.') else {
        return Err(ToolError::Validation(format!(
            "table name must be schema-qualified: {name}"
        )));
    };
    validate_identifier("schema", schema)?;
    validate_identifier("table", table)
}

/// Parse an audit-clock token; fail closed on anything unknown.
fn parse_audit_clock(text: &str) -> Result<AuditClock, ToolError> {
    match text {
        "server_local" => Ok(AuditClock::ServerLocal),
        "server_utc" => Ok(AuditClock::ServerUtc),
        other => Err(ToolError::Validation(format!(
            "unknown audit clock: {other}"
        ))),
    }
}

fn required(value: Option<String>, field: &str) -> Result<String, ToolError> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            ToolError::Validation(format!("soft-delete table is missing explicit {field}"))
        })
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Read and validate `migrate.toml` at the project root.
///
/// Rejected: a data table without explicit non-empty `key_columns`; a
/// soft-delete table without explicit status column, `deleted_value`,
/// actor and audit clock (per-table or from `soft_delete_defaults`); any
/// table/identifier name that is not a safe SQL identifier. Credentials
/// are not read here — they stay in the environment.
pub fn read_migration_config(project: &Path) -> Result<MigrationConfig, ToolError> {
    let path = project.join("migrate.toml");
    let text = std::fs::read_to_string(&path)?;
    let raw: RawConfig =
        toml::from_str(&text).map_err(|e| ToolError::Toml(format!("{}: {e}", path.display())))?;

    let engine = Engine::from_config_pair(
        &raw.engine.kind,
        &raw.engine.dialect,
        raw.engine.compatibility_level.unwrap_or(140),
    )?;

    let tracking_schema = raw.tracking_schema.unwrap_or_else(|| "dbo".to_string());
    let tracking_table = raw
        .tracking_table
        .unwrap_or_else(|| "__migrations".to_string());
    let history_table = raw
        .history_table
        .unwrap_or_else(|| "__migration_history".to_string());
    let migrations_dir = raw
        .migrations_dir
        .unwrap_or_else(|| PathBuf::from("migrations"));
    let default_author = raw
        .default_author
        .ok_or_else(|| ToolError::Validation("default_author is required".to_string()))?;

    validate_identifier("tracking schema", &tracking_schema)?;
    validate_identifier("tracking table", &tracking_table)?;
    validate_identifier("history table", &history_table)?;

    let defaults = match raw.soft_delete_defaults {
        None => None,
        Some(d) => Some(SoftDeletePolicyDefaults {
            deleted_value: d.deleted_value.unwrap_or_default(),
            actor: d.actor.unwrap_or_default(),
            audit_clock: match d.audit_clock.as_deref() {
                Some(text) => parse_audit_clock(text)?,
                None => AuditClock::ServerUtc,
            },
        }),
    };

    let mut data_tables = Vec::with_capacity(raw.data_tables.len());
    for t in &raw.data_tables {
        data_tables.push(build_table_policy(t, defaults.as_ref())?);
    }

    Ok(MigrationConfig {
        engine,
        tracking_schema,
        tracking_table,
        history_table,
        migrations_dir,
        data_tables,
        soft_delete_defaults: defaults,
        default_author,
    })
}

/// Build and validate one `[[data_tables]]` entry.
fn build_table_policy(
    raw: &RawTable,
    defaults: Option<&SoftDeletePolicyDefaults>,
) -> Result<TablePolicy, ToolError> {
    validate_table_name(&raw.table)?;

    let key_columns: Vec<String> = raw
        .key_columns
        .iter()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect();
    if key_columns.is_empty() {
        return Err(ToolError::Validation(format!(
            "data table {} must declare explicit non-empty key_columns",
            raw.table
        )));
    }
    for key in &key_columns {
        validate_identifier("key column", key)?;
    }

    let soft_delete = match &raw.soft_delete {
        None => None,
        Some(sd) => {
            let status_column = required(sd.status_column.clone(), "status column")?;
            validate_identifier("status column", &status_column)?;

            // Per-table value first, then project defaults; the deleted
            // value, actor and audit clock are NEVER assumed.
            let deleted_value = match sd.deleted_value.clone() {
                Some(v) => required(Some(v), "deleted_value")?,
                None => defaults
                    .map(|d| d.deleted_value.clone())
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        ToolError::Validation(format!(
                            "soft-delete table {} is missing an explicit deleted_value",
                            raw.table
                        ))
                    })?,
            };
            let actor = match sd.actor.clone() {
                Some(v) => required(Some(v), "actor")?,
                None => defaults
                    .map(|d| d.actor.clone())
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        ToolError::Validation(format!(
                            "soft-delete table {} is missing an explicit actor",
                            raw.table
                        ))
                    })?,
            };
            let audit_clock = match sd.audit_clock.clone() {
                Some(v) => parse_audit_clock(&v)?,
                None => defaults.map(|d| d.audit_clock).ok_or_else(|| {
                    ToolError::Validation(format!(
                        "soft-delete table {} is missing an explicit audit clock",
                        raw.table
                    ))
                })?,
            };

            let created_by = sd.created_by.clone().unwrap_or_else(|| "CreatedBy".into());
            let created_on = sd.created_on.clone().unwrap_or_else(|| "CreatedOn".into());
            let modified_by = sd
                .modified_by
                .clone()
                .unwrap_or_else(|| "ModifiedBy".into());
            let modified_on = sd
                .modified_on
                .clone()
                .unwrap_or_else(|| "ModifiedOn".into());
            for (kind, name) in [
                ("created_by", &created_by),
                ("created_on", &created_on),
                ("modified_by", &modified_by),
                ("modified_on", &modified_on),
            ] {
                validate_identifier(kind, name)?;
            }

            Some(SoftDeletePolicy {
                status_column,
                deleted_value,
                created_by,
                created_on,
                modified_by,
                modified_on,
                actor,
                audit_clock,
            })
        }
    };

    Ok(TablePolicy {
        table: raw.table.clone(),
        key_columns,
        collation: raw
            .collation
            .clone()
            .unwrap_or_else(|| "SQL_Latin1_General_CP1_CI_AS".to_string()),
        soft_delete,
    })
}

/// Validate that every soft-delete policy's audit column names actually
/// exist in the corresponding table description, and that every
/// configured data table is described. Call after loading the project's
/// description set.
pub fn validate_config_against_description(
    cfg: &MigrationConfig,
    set: &DescriptionSet,
) -> Result<(), ToolError> {
    for policy in &cfg.data_tables {
        let Some((schema, name)) = policy.table.split_once('.') else {
            return Err(ToolError::Validation(format!(
                "table name must be schema-qualified: {}",
                policy.table
            )));
        };
        let table = set
            .tables
            .iter()
            .find(|t| t.schema.eq_ignore_ascii_case(schema) && t.name.eq_ignore_ascii_case(name));
        let Some(table) = table else {
            return Err(ToolError::Validation(format!(
                "configured data table {} is not present in the description set",
                policy.table
            )));
        };

        let has_column = |col: &str| {
            table
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(col))
        };

        if let Some(sd) = &policy.soft_delete {
            for (kind, col) in [
                ("status", &sd.status_column),
                ("created_by", &sd.created_by),
                ("created_on", &sd.created_on),
                ("modified_by", &sd.modified_by),
                ("modified_on", &sd.modified_on),
            ] {
                if !has_column(col) {
                    return Err(ToolError::Validation(format!(
                        "soft-delete table {}: {kind} audit column {col} does not exist in the table description",
                        policy.table
                    )));
                }
            }
        }
    }
    Ok(())
}
