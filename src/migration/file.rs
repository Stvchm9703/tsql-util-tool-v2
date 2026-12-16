//! Parsing and validation of migration files: legacy (`-- migrate:up/down`)
//! and format-2 data bundles (header + staging SQL + `.data/` sidecars).
//!
//! `read_migration` is a preflight gate: every sidecar digest is validated
//! on disk BEFORE any database call, header `version` must equal the
//! file-name timestamp, manifest paths must be relative and escape-free,
//! and SQLCMD-only syntax (`:r`, `$(var)`) in bundle SQL is rejected.

use std::fs;
use std::path::{Component, Path};

use sha2::{Digest, Sha256};

use crate::error::ToolError;
use crate::migration::{MigrationBundle, MigrationKind, RollbackKind};

/// Canonical bundle checksum: SHA-256 over the LF-normalized (UTF-8) SQL
/// text, then the manifest bytes, then the ordered sidecar hex digests.
pub(crate) fn bundle_checksum(
    sql_text: &str,
    manifest_bytes: &[u8],
    sidecar_digests: &[String],
) -> String {
    let canonical = sql_text.replace("\r\n", "\n");
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    hasher.update(manifest_bytes);
    for digest in sidecar_digests {
        hasher.update(digest.as_bytes());
    }
    hex_digest(&hasher.finalize())
}

/// Lowercase hex of a digest (sha2 0.11 output does not implement
/// `LowerHex`).
pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 hex digest of a file's bytes.
pub(crate) fn file_sha256(path: &Path) -> Result<String, ToolError> {
    let bytes = fs::read(path)?;
    Ok(hex_digest(&Sha256::digest(&bytes)))
}

/// `20261216_120000_dbo_gizmo.sql` -> `Some(("20261216_120000", "dbo_gizmo"))`.
pub(crate) fn parse_migration_filename(name: &str) -> Option<(String, String)> {
    let stem = name.strip_suffix(".sql")?;
    let bytes = stem.as_bytes();
    // 8 digits, '_', 6 digits, '_', non-empty slug.
    if bytes.len() < 17 || !bytes[..8].iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes[8] != b'_' || !bytes[9..15].iter().all(u8::is_ascii_digit) || bytes[15] != b'_' {
        return None;
    }
    let version = stem[..15].to_string();
    let slug = &stem[16..];
    if slug.is_empty()
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    Some((version, slug.to_string()))
}

/// True when the line is a `-- migrate:up` / `-- migrate:down` marker.
fn is_marker(line: &str, marker: &str) -> bool {
    let mut rest = line.trim();
    if rest.len() >= 2 && rest.starts_with("--") {
        rest = rest[2..].trim();
        rest.trim().to_ascii_lowercase() == marker
    } else {
        false
    }
}

/// Reject SQLCMD-only syntax: `:r` commands and `$(var)` substitution.
pub(crate) fn reject_sqlcmd(text: &str) -> Result<(), ToolError> {
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with(":r ") || trimmed == ":r" {
            return Err(ToolError::Unsupported(
                "SQLCMD :r directives are not allowed in migration SQL".into(),
            ));
        }
    }
    if text.contains("$(") {
        return Err(ToolError::Unsupported(
            "SQLCMD $(var) substitution is not allowed in migration SQL".into(),
        ));
    }
    Ok(())
}

/// Validate a manifest-relative path: no absolute paths, no `..` escapes.
pub(crate) fn validate_relative(rel: &str) -> Result<(), ToolError> {
    let path = Path::new(rel);
    if rel.is_empty() || path.is_absolute() {
        return Err(ToolError::PathEscape(format!(
            "manifest path must be relative: {rel}"
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            _ => {
                return Err(ToolError::PathEscape(format!(
                    "manifest path must not escape its root: {rel}"
                )));
            }
        }
    }
    Ok(())
}

/// Split a migration file into (header, up, down) sections; the header is
/// every comment line before the first marker.
fn split_sections(text: &str) -> (String, String, String) {
    let mut header = String::new();
    let mut up = String::new();
    let mut down = String::new();
    let mut state = 0; // 0 header, 1 up, 2 down
    for line in text.lines() {
        if is_marker(line, "migrate:up") {
            state = 1;
            continue;
        }
        if is_marker(line, "migrate:down") {
            state = 2;
            continue;
        }
        match state {
            0 => {
                header.push_str(line);
                header.push('\n');
            }
            1 => {
                up.push_str(line);
                up.push('\n');
            }
            _ => {
                down.push_str(line);
                down.push('\n');
            }
        }
    }
    (header, up.trim().to_string(), down.trim().to_string())
}

/// Parse `-- <key>: <value>` header comment lines into pairs.
fn header_pairs(header: &str) -> Vec<(String, String)> {
    header
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("--")?.trim();
            let (key, value) = rest.split_once(':')?;
            Some((key.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect()
}

/// Read and fully validate one migration file.
///
/// Legacy files (no `-- migration-format: 2` header) parse with the
/// historical semantics: `checksum` is the SHA-256 of the trimmed up
/// section only and no sidecars exist.
///
/// Format-2 files additionally require: a header `version` equal to the
/// file-name timestamp; engine `sqlserver` / dialect `tsql`; a valid
/// relative `data-bundle` manifest path whose every file entry exists with
/// a matching SHA-256 digest. Any violation is a preflight `Err` before
/// any database call.
pub fn read_migration(path: &Path) -> Result<MigrationBundle, ToolError> {
    let (filename_version, _slug) =
        parse_migration_filename(path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
            ToolError::Validation(format!("not a migration file: {}", path.display()))
        })?)
        .ok_or_else(|| {
            ToolError::Validation(format!(
                "filename does not match migration pattern: {}",
                path.display()
            ))
        })?;

    let text = fs::read_to_string(path)?;
    let (header, up_sql, down_sql) = split_sections(&text);
    let down_sql = (!down_sql.is_empty()).then_some(down_sql);

    let pairs = header_pairs(&header);
    let format = pairs
        .iter()
        .find(|(k, _)| k == "migration-format")
        .map(|(_, v)| v.clone());

    if format.as_deref() == Some("2") {
        read_format_two(path, &text, &pairs, &up_sql, down_sql, &filename_version)
    } else {
        // Legacy file: checksum is SHA-256 of the up section only, exactly
        // like the reference Python implementation.
        let checksum = hex_digest(&Sha256::digest(up_sql.as_bytes()));
        Ok(MigrationBundle {
            sql_path: path.to_path_buf(),
            up_sql,
            down_sql,
            checksum,
            sidecars: Vec::new(),
        })
    }
}

/// Validate and parse a format-2 bundle file.
fn read_format_two(
    path: &Path,
    text: &str,
    pairs: &[(String, String)],
    up_sql: &str,
    down_sql: Option<String>,
    filename_version: &str,
) -> Result<MigrationBundle, ToolError> {
    let required = [
        "version",
        "author",
        "engine",
        "dialect",
        "kind",
        "rollback",
        "data-bundle",
    ];
    let map: std::collections::HashMap<&str, &str> = pairs
        .iter()
        .filter(|(k, _)| required.contains(&k.as_str()))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    for key in required {
        if !map.contains_key(key) {
            return Err(ToolError::Validation(format!(
                "migration header is missing required field: {key}"
            )));
        }
    }

    // Header version MUST equal the file-name timestamp.
    if map["version"] != filename_version {
        return Err(ToolError::Validation(format!(
            "header version {} does not equal file-name timestamp {filename_version}",
            map["version"]
        )));
    }
    if map["engine"] != "sqlserver" || map["dialect"] != "tsql" {
        return Err(ToolError::EngineMismatch(format!(
            "engine={}, dialect={}",
            map["engine"], map["dialect"]
        )));
    }
    MigrationKind::parse(map["kind"])?;
    RollbackKind::parse(map["rollback"])?;

    // SQLCMD-only syntax never runs through this runner.
    reject_sqlcmd(text)?;

    // Sidecar manifest: relative to the SQL file, escape-free.
    let manifest_rel = map["data-bundle"];
    validate_relative(manifest_rel)?;
    let manifest_path = path
        .parent()
        .ok_or_else(|| ToolError::Validation("migration file has no parent directory".into()))?
        .join(manifest_rel);
    let manifest_bytes = fs::read(&manifest_path)?;
    let manifest: crate::data::bundle::BundleManifest =
        toml::from_str(std::str::from_utf8(&manifest_bytes).map_err(|e| {
            ToolError::Validation(format!("bundle manifest is not valid UTF-8: {e}"))
        })?)
        .map_err(|e| ToolError::Validation(format!("bundle manifest parse failed: {e}")))?;

    let base = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let mut sidecars = Vec::with_capacity(manifest.files.len());
    let mut digests = Vec::with_capacity(manifest.files.len());
    for entry in &manifest.files {
        validate_relative(&entry.path)?;
        let sidecar = base.join(&entry.path);
        let actual = file_sha256(&sidecar)?;
        if actual != entry.sha256 {
            return Err(ToolError::Validation(format!(
                "sidecar digest mismatch for {}: manifest says {}, file is {actual}",
                entry.path, entry.sha256
            )));
        }
        digests.push(entry.sha256.clone());
        sidecars.push(sidecar);
    }

    let checksum = bundle_checksum(text, &manifest_bytes, &digests);
    Ok(MigrationBundle {
        sql_path: path.to_path_buf(),
        up_sql: up_sql.to_string(),
        down_sql,
        checksum,
        sidecars,
    })
}
