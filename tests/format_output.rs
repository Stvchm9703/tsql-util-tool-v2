use tsql_util_tool_v2::Engine;
use tsql_util_tool_v2::description::{DescriptionSet, MetaDescription};
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::sql::format::{FormattedSql, format_sql_or_original};

/// Unsupported body (malformed T-SQL with CRLF and GO) -> the ENTIRE original
/// text is returned byte-identical, plus a warning.
#[test]
fn format_failure_exports_original() -> Result<(), ToolError> {
    let engine = Engine::from_config_pair("sqlserver", "tsql", 140)?;
    let raw = "CREATE PROCEDURE dbo.bad\r\nAS\r\nSELECT FROM WHERE ;\r\nGO\r\n";

    let output: FormattedSql = format_sql_or_original(raw, &engine)?;

    assert_eq!(
        output.sql, raw,
        "failed formatting must export the original"
    );
    assert!(output.warning.is_some(), "failed formatting must warn");
    Ok(())
}

/// The formatter is chosen from `DescriptionSet::engine()`; a sqlserver meta
/// selects the tsql formatter and a clean body formats without a warning.
#[test]
fn sqlserver_selects_tsql() -> Result<(), ToolError> {
    let set = DescriptionSet {
        meta: Some(MetaDescription::default()),
        ..DescriptionSet::default()
    };
    let engine = set.engine()?;

    let output = format_sql_or_original("select 1 as one;\n", &engine)?;

    assert!(output.warning.is_none(), "clean body must not warn");
    assert!(!output.sql.is_empty());
    Ok(())
}

/// A mismatched engine/dialect pair is a configuration error raised BEFORE any
/// formatting happens.
#[test]
fn mismatched_engine_is_error() {
    assert!(Engine::from_config_pair("sqlserver", "postgres", 140).is_err());
}
