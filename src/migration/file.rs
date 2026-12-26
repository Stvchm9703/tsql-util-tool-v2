//! Parsing and validation of migration files: legacy (`-- migrate:up/down`)
//! and format-2 data bundles (header + staging SQL + `.data/` sidecars).
//!
//! `read_migration` is a preflight gate: every sidecar digest is validated
//! on disk BEFORE any database call, header `version` must equal the
//! file-name timestamp, manifest paths must be relative and escape-free,
//! and SQLCMD-only syntax (`:r`, `$(var)`) in bundle SQL is rejected.

use std::fs;
use std::path::{Component, Path, PathBuf};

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
pub(crate) fn is_marker(line: &str, marker: &str) -> bool {
    let mut rest = line.trim();
    if rest.len() >= 2 && rest.starts_with("--") {
        rest = rest[2..].trim();
        rest.trim().to_ascii_lowercase() == marker
    } else {
        false
    }
}

/// Manual-work marker prefix. A `-- tsql-util:manual <id> <reason>` line
/// marks a section that still needs human authoring: the parser refuses
/// such work in a published up section and refuses to treat a marked
/// down section as a rollback.
pub const MANUAL_MARKER: &str = "-- tsql-util:manual";

/// Text after the `tsql-util:manual` token on `line` when the line is a
/// manual marker at all (`None` for any other line).
fn manual_marker_tail(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("--")?.trim_start();
    // The marker token without the `--` comment prefix and its spacing
    // (`tsql-util:manual`), so `-- tsql-util:manual …` and
    // `--tsql-util:manual …` are both markers.
    let token = MANUAL_MARKER.trim_start_matches('-').trim_start();
    let after = rest.strip_prefix(token)?;
    match after {
        "" => Some(""),
        tail if tail.starts_with(char::is_whitespace) => Some(tail),
        // `tsql-util:manualize` & friends are plain comments.
        _ => None,
    }
}

/// Change ids of every `-- tsql-util:manual <id> <reason>` line in
/// `section`, in order. Marker lines without an id contribute nothing.
pub fn manual_markers(section: &str) -> Vec<String> {
    section
        .lines()
        .filter_map(manual_marker_tail)
        .filter_map(|tail| tail.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// True when any line of `section` is a manual-work marker.
pub(crate) fn has_manual_marker(section: &str) -> bool {
    section
        .lines()
        .any(|line| manual_marker_tail(line).is_some())
}

/// Blank out `/* … */` block comments (single level; an unterminated
/// comment runs to end of input), preserving line structure.
fn strip_block_comments(section: &str) -> String {
    let mut out = String::with_capacity(section.len());
    let mut chars = section.chars().peekable();
    let mut in_block = false;
    while let Some(ch) = chars.next() {
        if in_block {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block = false;
                out.push(' ');
            } else if ch == '\n' {
                out.push('\n');
            }
        } else if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            in_block = true;
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

/// True when `section` has no executable content: only blank lines, `--`
/// line comments, `/* … */` block comments and lone `GO` batch
/// separators.
pub(crate) fn is_comment_only(section: &str) -> bool {
    let stripped = strip_block_comments(section);
    stripped.lines().all(|line| {
        // Everything from the first `--` to end of line is comment; a
        // line with executable content keeps a non-empty prefix.
        let code_end = line.find("--").unwrap_or(line.len());
        let code = line[..code_end].trim();
        code.is_empty() || code.eq_ignore_ascii_case("go")
    })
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

    // A manual marker in the up section is unfinished work: a published
    // file must never parse with one. The error names the file and every
    // change id still open.
    if has_manual_marker(&up_sql) {
        let ids = manual_markers(&up_sql);
        let detail = if ids.is_empty() {
            "an unresolved manual step".to_string()
        } else {
            format!("unresolved manual step {}", ids.join(", "))
        };
        return Err(ToolError::Validation(format!(
            "{}: up section has {detail}",
            path.display()
        )));
    }

    // A down section with no executable content — only comments, blank
    // lines and lone GO batches — would execute as a no-op and delete
    // the tracker row: a silent fake rollback. It is not a down. A down
    // carrying a manual marker is unfinished work and not a rollback
    // either.
    let down_comment_only = is_comment_only(&down_sql);
    let down_has_marker = has_manual_marker(&down_sql);
    let down_sql = if down_comment_only || down_has_marker {
        None
    } else {
        Some(down_sql)
    };

    let pairs = header_pairs(&header);
    let format = pairs
        .iter()
        .find(|(k, _)| k == "migration-format")
        .map(|(_, v)| v.clone());

    if format.as_deref() == Some("2") {
        read_format_two(
            path,
            &text,
            &pairs,
            &up_sql,
            down_sql,
            down_has_marker,
            &filename_version,
        )
    } else {
        // Legacy file: checksum is SHA-256 of the up section only, exactly
        // like the reference Python implementation. There is no header to
        // declare a rollback class, so it is inferred from the down
        // section: `Exact` only when it has executable content and no
        // manual marker, `Irreversible` otherwise.
        let checksum = hex_digest(&Sha256::digest(up_sql.as_bytes()));
        let rollback = if down_sql.is_some() {
            RollbackKind::Exact
        } else {
            RollbackKind::Irreversible
        };
        Ok(MigrationBundle {
            sql_path: path.to_path_buf(),
            up_sql,
            down_sql,
            checksum,
            rollback,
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
    down_has_marker: bool,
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
    let rollback = if down_has_marker {
        // The header class is overridden: a down section carrying a
        // manual marker is not a rollback.
        RollbackKind::Irreversible
    } else {
        RollbackKind::parse(map["rollback"])?
    };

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
    manifest.validate_version()?;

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
        rollback,
        sidecars,
    })
}

// ---------------------------------------------------------------------------
// Authoring (`migrate new`)
// ---------------------------------------------------------------------------

/// Author a new SCHEMA-only migration file `<version>_<slug>.sql` in
/// `root`, published atomically (temp file + rename).
///
/// Intentional format decision: authored schema files use the legacy
/// section format (checksum = SHA-256 of the trimmed up section, no
/// `migration-format: 2` header), because a format-2 header requires a
/// `data-bundle` manifest and is reserved for tool-written data bundles.
/// The header comments still carry the audit fields: `-- version:` MUST
/// equal the file-name timestamp and `-- author:` is the configured
/// author identity.
///
/// Fails closed when: the version is not an `YYYYMMDD_HHMMSS` stamp; the
/// slug is not a safe lowercase token; the author is empty; the up or
/// down section embeds SQLCMD-only syntax or a `-- migrate:*` marker; or
/// `root` already holds a migration with the same version.
pub fn write_schema_migration(
    root: &Path,
    version: &str,
    slug: &str,
    author: &str,
    up_sql: &str,
    down_sql: &str,
) -> Result<PathBuf, ToolError> {
    // Version must be the file-name timestamp pattern.
    let bytes = version.as_bytes();
    let valid = bytes.len() == 15
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'_'
        && bytes[9..].iter().all(u8::is_ascii_digit);
    if !valid {
        return Err(ToolError::Validation(format!(
            "migration version must be YYYYMMDD_HHMMSS: {version}"
        )));
    }
    if slug.is_empty()
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ToolError::Validation(format!(
            "migration slug must be lowercase [a-z0-9_]: {slug}"
        )));
    }
    if author.trim().is_empty() {
        return Err(ToolError::Validation(
            "migration author must not be empty".into(),
        ));
    }

    // Embedded section markers would corrupt the file's own structure.
    for (label, section) in [("up", up_sql), ("down", down_sql)] {
        reject_sqlcmd(section)?;
        if section
            .lines()
            .any(|line| is_marker(line, "migrate:up") || is_marker(line, "migrate:down"))
        {
            return Err(ToolError::Validation(format!(
                "the {label} section embeds a -- migrate:* marker"
            )));
        }
    }

    // Unfinished manual work never publishes: an up-section manual marker
    // is a parse error on read, so refuse it at authoring time too.
    if has_manual_marker(up_sql) {
        return Err(ToolError::Validation(
            "the up section embeds a -- tsql-util:manual marker; finish the manual work before publishing"
                .into(),
        ));
    }

    fs::create_dir_all(root)?;

    // Duplicate versions are rejected up front.
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && let Some((existing, _)) = parse_migration_filename(name)
            && existing == version
        {
            return Err(ToolError::Validation(format!(
                "duplicate migration version {version} already exists in {}",
                root.display()
            )));
        }
    }

    let mut text = String::new();
    text.push_str("-- Migration authored by tsql-util (`migrate new`).\n");
    text.push_str(&format!("-- version: {version}\n"));
    text.push_str(&format!("-- author: {}\n", author.trim()));
    text.push_str("-- engine: sqlserver\n-- kind: schema\n");
    text.push_str("-- rollback: author the down section by hand (empty until then)\n");
    text.push_str("\n-- migrate:up\n");
    text.push_str(up_sql.trim());
    text.push_str("\n\n-- migrate:down\n");
    text.push_str(down_sql.trim());
    text.push('\n');

    // Defensive: the authored file must never contain SQLCMD-only syntax.
    reject_sqlcmd(&text)?;

    let name = format!("{version}_{slug}.sql");
    let tmp = root.join(format!("{name}.tmp"));
    fs::write(&tmp, &text)?;
    let path = root.join(&name);
    fs::rename(&tmp, &path)?;
    Ok(path)
}
