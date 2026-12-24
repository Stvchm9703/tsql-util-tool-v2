//! Splitting one huge table into clustered-key range jobs.
//!
//! With `--split-tables` a table whose row estimate exceeds
//! `--chunk-rows` is cut into contiguous key ranges taken from the
//! clustered index's statistics — `sys.dm_db_stats_histogram`, no table
//! scan — so each range becomes one job on the central queue and one
//! huge table no longer occupies a single worker. Ranges are open at
//! both ends (`[c] < b1`, `[c] >= b1 AND [c] < b2`, ..., `[c] >= bN`):
//! the last range has no upper bound, so rows newer than the statistics
//! are still captured. Everything here is opt-in; without the flag every
//! table stays one whole-table job and the streamed SQL has no WHERE.

use crate::data::chunk_plan::ChunkPlan;
use crate::db::{DbSession, DbValue};
use crate::error::ToolError;

use super::BackupOptions;

/// The clustered-key column a table is split along, with the statistics
/// object its histogram is read from.
pub(crate) struct SplitKey {
    /// Leading key column of the clustered index (first `key_ordinal`).
    pub column: String,
    /// Server type name of the column; only the integer and date types
    /// `is_split_key_type` accepts can be compared as range bounds.
    pub type_name: String,
    /// `stats_id` of the clustered index's statistics: the histogram the
    /// range boundaries are cut from.
    pub stats_id: i64,
}

/// Integer key columns: their statistics boundaries compare as plain
/// (unquoted) integer literals.
fn is_int_key_type(type_name: &str) -> bool {
    matches!(type_name, "int" | "bigint" | "smallint" | "tinyint")
}

/// Date/time key columns (no offset): their boundaries are quoted
/// literals (`N'...'`) in the canonical `CONVERT(..., 126)` form.
fn is_date_key_type(type_name: &str) -> bool {
    matches!(type_name, "date" | "datetime" | "datetime2")
}

/// Key column types whose statistics boundaries can become range
/// predicates. Everything else (strings, floats, guid, ...) is refused:
/// its text form is not safely comparable as a bound.
fn is_split_key_type(type_name: &str) -> bool {
    is_int_key_type(type_name) || is_date_key_type(type_name)
}

/// Find the leading NOT NULL key column of `table`'s clustered index
/// (`index_id = 1`, primary key or not) when its type supports range
/// splitting. `None` on no rows, an unsupported type or a failed lookup.
pub(crate) async fn find_split_key<S: DbSession>(session: &mut S, table: &str) -> Option<SplitKey> {
    // `/* split-key */` marks the statement for the contract-test fakes.
    const SQL: &str = "/* split-key */ SELECT TOP (1) c.name AS column_name, \
        ty.name AS type_name, st.stats_id AS stats_id \
        FROM sys.indexes i \
        JOIN sys.stats st ON st.object_id = i.object_id AND st.name = i.name \
        JOIN sys.index_columns ic ON ic.object_id = i.object_id \
        AND ic.index_id = i.index_id AND ic.key_ordinal = 1 \
        JOIN sys.columns c ON c.object_id = ic.object_id \
        AND c.column_id = ic.column_id \
        JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
        WHERE i.object_id = OBJECT_ID(@P1) AND i.index_id = 1 \
        AND c.is_nullable = 0 AND ty.name IN (N'int', N'bigint', \
        N'smallint', N'tinyint', N'date', N'datetime', N'datetime2')";
    let rows = session
        .query(SQL, &[DbValue::Text(table.to_string())])
        .await
        .ok()?;
    let row = rows.first()?;
    let (Some(DbValue::Text(column)), Some(DbValue::Text(type_name)), Some(DbValue::I64(stats_id))) = (
        row.get("column_name"),
        row.get("type_name"),
        row.get("stats_id"),
    ) else {
        return None;
    };
    // Defense in depth: the WHERE clause already filters the types, but a
    // row the driver decoded unexpectedly is refused here too.
    if !is_split_key_type(type_name) {
        return None;
    }
    Some(SplitKey {
        column: column.clone(),
        type_name: type_name.clone(),
        stats_id: *stats_id,
    })
}

/// Histogram steps of one statistics object: each step's `range_high_key`
/// rendered as text and its `range_rows + equal_rows`, in `step_number`
/// order. Best effort: any failure or unexpected cell yields no steps.
pub(crate) async fn histogram<S: DbSession>(
    session: &mut S,
    table: &str,
    stats_id: i64,
) -> Vec<(String, u64)> {
    // `/* split-hist */` marks the statement for the contract-test fakes.
    const SQL: &str = "/* split-hist */ SELECT \
        CONVERT(nvarchar(40), range_high_key, 126) AS high, \
        CAST(range_rows + equal_rows AS bigint) AS rows \
        FROM sys.dm_db_stats_histogram(OBJECT_ID(@P1), @P2) \
        ORDER BY step_number";
    let params = [DbValue::Text(table.to_string()), DbValue::I64(stats_id)];
    let Ok(rows) = session.query(SQL, &params).await else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| match (row.get("high"), row.get("rows")) {
            (Some(DbValue::Text(high)), Some(DbValue::I64(rows))) => {
                Some((high.clone(), u64::try_from(*rows).unwrap_or(0)))
            }
            _ => None,
        })
        .collect()
}

/// Range boundaries of a histogram: the step high values (already in
/// `step_number` order) at which the accumulated step rows reach
/// `target_rows`, each starting a new range. Empty steps yield no
/// boundary, so the table stays one range.
pub(crate) fn boundaries(steps: &[(String, u64)], target_rows: u64) -> Vec<String> {
    let mut out = Vec::new();
    let mut acc: u64 = 0;
    for (high, rows) in steps {
        acc = acc.saturating_add(*rows);
        if acc >= target_rows {
            out.push(high.clone());
            acc = 0;
        }
    }
    out
}

/// One canonical integer literal: an optional `-`, then digits only.
fn is_integer_literal(s: &str) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit())
}

/// One canonical date / datetime literal as `CONVERT(..., 126)` renders
/// it: `yyyy-mm-dd`, optionally with `Thh:mm:ss` and a fractional-second
/// tail. Nothing else may appear in the string.
fn is_date_literal(s: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let (date, time) = match s.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (s, None),
    };
    let date_parts: Vec<&str> = date.split('-').collect();
    if date_parts.len() != 3
        || date_parts[0].len() != 4
        || !date_parts[1..].iter().all(|p| p.len() == 2)
        || !date_parts.iter().all(|p| digits(p))
    {
        return false;
    }
    let Some(time) = time else {
        return true;
    };
    let (clock, frac) = match time.split_once('.') {
        Some((clock, frac)) => (clock, Some(frac)),
        None => (time, None),
    };
    let clock_parts: Vec<&str> = clock.split(':').collect();
    if clock_parts.len() != 3 || !clock_parts.iter().all(|p| p.len() == 2 && digits(p)) {
        return false;
    }
    frac.is_none_or(digits)
}

/// The refusal for a bound that is neither a canonical number nor a
/// canonical date. The bound itself never appears in the message: it is
/// a value read from the statistics.
fn refused_bound(column: &str) -> ToolError {
    ToolError::Validation(format!(
        "split key column {column}: a range boundary is not a valid number or date literal"
    ))
}

/// Contiguous key-range predicates over `bounds`, open at both ends:
/// `[c] < b1`, `[c] >= b1 AND [c] < b2`, ..., `[c] >= bN`. The last range
/// has no upper bound, so rows newer than the statistics are captured.
/// Every bound is validated FIRST — integers as a plain `-?[0-9]+`,
/// dates as `yyyy-mm-dd[Thh:mm:ss[.f]]` (emitted quoted as `N'...'`);
/// anything else is an error, never interpolated into SQL unvalidated.
/// Empty bounds yield no predicates: the table stays one whole job.
pub(crate) fn range_predicates(
    key: &SplitKey,
    bounds: &[String],
) -> Result<Vec<String>, ToolError> {
    let column = format!("[{}]", key.column.replace(']', "]]"));
    let validated: Vec<String> = bounds
        .iter()
        .map(|bound| {
            if is_int_key_type(&key.type_name) {
                if !is_integer_literal(bound) {
                    return Err(refused_bound(&column));
                }
                Ok(bound.clone())
            } else if is_date_key_type(&key.type_name) {
                if !is_date_literal(bound) {
                    return Err(refused_bound(&column));
                }
                // A validated date literal contains no quote character.
                Ok(format!("N'{bound}'"))
            } else {
                Err(ToolError::Unsupported(format!(
                    "split key column {column} has an unsupported type"
                )))
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    if validated.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(validated.len() + 1);
    let mut lower: Option<&str> = None;
    for bound in &validated {
        out.push(match lower {
            None => format!("{column} < {bound}"),
            Some(lower) => format!("{column} >= {lower} AND {column} < {bound}"),
        });
        lower = Some(bound.as_str());
    }
    out.push(format!(
        "{column} >= {}",
        validated.last().expect("validated is non-empty")
    ));
    Ok(out)
}

/// Key-range predicates of every planned table (indexed like
/// `plan.tables`; empty = keep the table one whole-table job). A table
/// is split only when `--split-tables` is set, more than one worker
/// runs, `chunk_rows` is non-zero, the estimate exceeds `chunk_rows`,
/// and the clustered index leads with a supported NOT NULL key column
/// whose histogram yields at least one boundary at that target.
pub(crate) async fn split_predicates<S: DbSession>(
    session: &mut S,
    plan: &ChunkPlan,
    opts: &BackupOptions,
) -> Result<Vec<Vec<String>>, ToolError> {
    let mut out = Vec::with_capacity(plan.tables.len());
    for table in &plan.tables {
        let qualifies = opts.split_tables
            && opts.jobs > 1
            && opts.chunk_rows > 0
            && table.rows.is_some_and(|rows| rows > opts.chunk_rows);
        let predicates = if qualifies {
            match find_split_key(session, &table.table).await {
                // No key column, or a histogram too small to cut: the
                // table stays one whole-table job.
                None => Vec::new(),
                Some(key) => {
                    let steps = histogram(session, &table.table, key.stats_id).await;
                    let bounds = boundaries(&steps, opts.chunk_rows);
                    if bounds.is_empty() {
                        Vec::new()
                    } else {
                        range_predicates(&key, &bounds)?
                    }
                }
            }
        } else {
            Vec::new()
        };
        out.push(predicates);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An int clustered key for the predicate tests.
    fn int_key(column: &str) -> SplitKey {
        SplitKey {
            column: column.into(),
            type_name: "int".into(),
            stats_id: 1,
        }
    }

    /// A datetime2 clustered key for the predicate tests.
    fn date_key(column: &str) -> SplitKey {
        SplitKey {
            column: column.into(),
            type_name: "datetime2".into(),
            stats_id: 2,
        }
    }

    #[test]
    fn boundaries_cut_at_about_the_target() {
        let steps = [
            ("10".to_string(), 40u64),
            ("20".to_string(), 70),
            ("30".to_string(), 50),
            ("40".to_string(), 60),
            ("50".to_string(), 10),
        ];
        assert_eq!(boundaries(&steps, 100), ["20", "40"]);
        assert!(boundaries(&[], 100).is_empty());
    }

    #[test]
    fn ranges_are_contiguous_and_open_at_both_ends() {
        assert_eq!(
            range_predicates(&int_key("id"), &["20".into(), "40".into()]).unwrap(),
            ["[id] < 20", "[id] >= 20 AND [id] < 40", "[id] >= 40"]
        );
    }

    #[test]
    fn a_boundary_that_is_not_a_number_or_date_is_refused() {
        assert!(range_predicates(&int_key("id"), &["1; DROP TABLE t".into()]).is_err());
    }

    #[test]
    fn date_boundaries_are_quoted_and_only_canonical_dates_pass() {
        assert_eq!(
            range_predicates(
                &date_key("made_at"),
                &["2026-01-02".into(), "2026-03-04T05:06:07.123".into()]
            )
            .unwrap(),
            [
                "[made_at] < N'2026-01-02'",
                "[made_at] >= N'2026-01-02' AND [made_at] < N'2026-03-04T05:06:07.123'",
                "[made_at] >= N'2026-03-04T05:06:07.123'"
            ]
        );
        // A date key refuses bounds that are not canonical dates, and an
        // int key refuses dates.
        assert!(range_predicates(&date_key("made_at"), &["20".into()]).is_err());
        assert!(range_predicates(&int_key("id"), &["2026-01-02".into()]).is_err());
    }
}
