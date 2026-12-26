//! The local generation log: one JSON record per `migrate new` attempt
//! under `<project>/_generation/`, named by run id, written atomically
//! and never overwritten. The log is purely local output of the
//! authoring flow; it never feeds the runner.
//!
//! Labels (`source`, `target`) and artifact paths are project-relative
//! redacted labels — never credentials. `read_generation_log` is
//! tolerant: an unreadable or unparsable record file is reported by
//! name, never fatal, so a hand-edited or truncated file cannot break
//! the log listing.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::ToolError;

/// One `migrate new` attempt: what was generated, from what inputs,
/// with which outcome. Serialized as `_generation/<run-id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationRecord {
    /// Unique run id; also the record's file-name stem.
    pub run_id: String,
    /// `YYYY-MM-DDTHH:MM:SSZ` start of the attempt.
    pub started_at: String,
    /// `YYYY-MM-DDTHH:MM:SSZ` end of the attempt.
    pub finished_at: String,
    /// Wall-clock duration of the attempt in milliseconds.
    pub duration_ms: u64,
    /// `YYYYMMDD_HHMMSS` version stamp of the authored migration.
    pub version: String,
    /// Lowercase slug of the authored migration.
    pub slug: String,
    /// Generation policy in effect: `error` or `warn`.
    pub mode: String,
    /// `published` | `draft` | `no_changes` | `failed`.
    pub outcome: String,
    /// Redacted label or project-relative path of the source snapshot.
    pub source: String,
    /// Redacted label or project-relative path of the target snapshot.
    pub target: String,
    /// Project-relative paths of the produced artifacts.
    pub artifacts: Vec<String>,
    /// Number of changes in the scoped diff.
    pub changes: usize,
    /// Number of render failures (manual steps left open).
    pub failures: usize,
    /// Human-readable diagnostics: failure reasons, missing
    /// prerequisites, template messages.
    pub diagnostics: Vec<String>,
}

/// The `_generation/` directory of `project`.
pub fn generation_dir(project: &Path) -> PathBuf {
    project.join("_generation")
}

/// A run id must be a safe single path token: ASCII letters, digits,
/// underscore and hyphen only, non-empty.
fn valid_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Write `rec` atomically to `_generation/<run_id>.json`. The record is
/// never overwritten: an existing file (or an unsafe run id) is an
/// error, so every attempt keeps its own trace.
pub fn write_generation_record(
    project: &Path,
    rec: &GenerationRecord,
) -> Result<PathBuf, ToolError> {
    if !valid_run_id(&rec.run_id) {
        return Err(ToolError::Validation(format!(
            "generation run id must be [A-Za-z0-9_-]: {}",
            rec.run_id
        )));
    }
    let dir = generation_dir(project);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", rec.run_id));
    if path.exists() {
        return Err(ToolError::Validation(format!(
            "generation record already exists: {}",
            path.display()
        )));
    }
    let text = serde_json::to_string_pretty(rec)
        .map_err(|e| ToolError::Validation(format!("generation record failed to encode: {e}")))?;
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, text)?;
    match fs::rename(&tmp, &path) {
        Ok(()) => Ok(path),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(ToolError::Io(e))
        }
    }
}

/// Read every parsable record under `_generation/`, sorted by
/// `started_at` (stable: equal stamps keep file order). Files that
/// cannot be read or parsed are returned by file name in the second
/// vector — a broken record never hides the rest of the log.
pub fn read_generation_log(project: &Path) -> (Vec<GenerationRecord>, Vec<String>) {
    let mut records: Vec<GenerationRecord> = Vec::new();
    let mut unreadable: Vec<String> = Vec::new();
    let dir = generation_dir(project);
    let Ok(entries) = fs::read_dir(&dir) else {
        return (records, unreadable);
    };
    let mut names: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".json"))
        })
        .collect();
    names.sort();
    for path in names {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let parsed = fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()));
        match parsed {
            Ok(rec) => records.push(rec),
            Err(_) => unreadable.push(name),
        }
    }
    records.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    (records, unreadable)
}
