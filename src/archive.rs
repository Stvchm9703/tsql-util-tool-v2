//! Pure-Rust 7z archive support: deterministic `pack_dir` and safe `unpack`.
//!
//! No external `7z.exe` is used. Archives are written with LZMA2 via
//! `sevenz-rust2` and are standard 7z files readable by 7-Zip. Unpacking
//! treats archives as untrusted input: entry names are validated before
//! anything is written, and every path written stays inside the destination.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use sevenz_rust2::{
    ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderConfiguration, EncoderMethod, EntryDecision,
    Password,
};

use crate::error::ToolError;

/// Converts a `sevenz-rust2` error into the crate error type.
fn sevenz_err(e: sevenz_rust2::Error) -> ToolError {
    ToolError::Other(format!("7z archive error: {e}"))
}

/// Summary of an archive operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveSummary {
    /// Number of regular files packed or unpacked.
    pub files: u64,
    /// Total uncompressed bytes packed or unpacked.
    pub bytes: u64,
}

/// Signature header at the start of every 7z archive: `37 7A BC AF 27 1C`.
const MAGIC_7Z: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

/// `FILE_ATTRIBUTE_UNIX_EXTENSION`: 7-Zip on Unix stores the posix `st_mode`
/// in the high 16 bits of the entry's Windows attributes, flagged with 0x8000.
const FILE_ATTRIBUTE_UNIX_EXTENSION: u32 = 0x8000;
/// Bits of `st_mode`'s file-type field (`S_IFMT`) within the mode.
const UNIX_S_IFMT: u32 = 0o170_000;
/// `S_IFLNK`: the entry describes a symbolic link.
const UNIX_S_IFLNK: u32 = 0o120_000;

/// Returns true when `path` is a regular file that starts with the 7z magic.
pub fn is_7z_archive(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 6];
    match file.read_exact(&mut head) {
        Ok(()) => head == MAGIC_7Z,
        Err(_) => false,
    }
}

/// Packs every regular file under `src_dir` into a new LZMA2-compressed 7z
/// archive at `archive_path`.
///
/// Entry names are the files' paths relative to `src_dir` with `/` separators,
/// stored in sorted order for determinism. The archive is written to
/// `<archive_path>.tmp` and renamed into place only after a successful finish,
/// so a partial archive is never published. Symlinks anywhere under `src_dir`
/// are refused. File contents are streamed; nothing is buffered whole.
/// Refuses to overwrite an existing `archive_path`.
pub fn pack_dir(src_dir: &Path, archive_path: &Path) -> Result<ArchiveSummary, ToolError> {
    let src_meta = fs::symlink_metadata(src_dir)?;
    if src_meta.file_type().is_symlink() {
        return Err(ToolError::PathEscape(format!(
            "symlink refused in pack source: {}",
            src_dir.display()
        )));
    }
    if !src_meta.is_dir() {
        return Err(ToolError::Validation(format!(
            "pack source is not a directory: {}",
            src_dir.display()
        )));
    }
    if fs::symlink_metadata(archive_path).is_ok() {
        return Err(ToolError::Validation(format!(
            "archive already exists: {}",
            archive_path.display()
        )));
    }

    let tmp_path = {
        let mut os = archive_path.as_os_str().to_os_string();
        os.push(".tmp");
        PathBuf::from(os)
    };
    // A leftover tmp file from an aborted run is ours to reclaim.
    match fs::remove_file(&tmp_path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_pack_files(src_dir, src_dir, &mut files)?;
    // Deterministic entry order.
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    {
        let mut writer = ArchiveWriter::create(&tmp_path).map_err(sevenz_err)?;
        // LZMA2 (also the crate default; explicit for clarity).
        writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::LZMA2)]);
        for (name, path) in &files {
            let reader = fs::File::open(path)?;
            let entry = ArchiveEntry::from_path(path, name.clone());
            let pushed = writer
                .push_archive_entry(entry, Some(reader))
                .map_err(sevenz_err)?;
            total_files += 1;
            total_bytes += pushed.size();
        }
        // `finish` returns the underlying file; dropping it closes the handle
        // before the rename below.
        let _file = writer.finish()?;
    }
    fs::rename(&tmp_path, archive_path)?;

    Ok(ArchiveSummary {
        files: total_files,
        bytes: total_bytes,
    })
}

/// Recursively collects regular files under `dir`, refusing symlinks.
fn collect_pack_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), ToolError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            return Err(ToolError::PathEscape(format!(
                "symlink refused in pack source: {}",
                path.display()
            )));
        }
        if file_type.is_dir() {
            collect_pack_files(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| ToolError::Other(format!("pack source path error: {e}")))?;
            out.push((relative_entry_name(rel)?, path));
        }
        // Other file types (sockets, fifos, ...) are skipped.
    }
    Ok(())
}

/// Converts a relative path into a forward-slash archive entry name.
fn relative_entry_name(rel: &Path) -> Result<String, ToolError> {
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_str().ok_or_else(|| {
                    ToolError::Validation(format!(
                        "non-UTF-8 file name cannot be archived: {}",
                        rel.display()
                    ))
                })?;
                if s.contains('\\') {
                    return Err(ToolError::Validation(format!(
                        "file name containing a backslash cannot be archived: {s:?}"
                    )));
                }
                parts.push(s);
            }
            _ => {
                return Err(ToolError::Validation(format!(
                    "unexpected path component in pack source: {}",
                    rel.display()
                )));
            }
        }
    }
    Ok(parts.join("/"))
}

/// Unpacks the 7z archive at `archive_path` into `dest_dir`.
///
/// `dest_dir` must not exist or must be empty. Archives are untrusted input:
/// before writing an entry, its name is validated (no absolute paths, drive or
/// UNC prefixes, `..` components, or backslash-escaped equivalents, no
/// duplicates, no symlink entries), so every written path stays inside
/// `dest_dir`. Entries are streamed to disk. On any error everything this call
/// wrote under `dest_dir` is removed and the error is returned.
///
/// Integrity is the caller's concern: backups verify their `manifest.toml`
/// sha256 values after unpack (restore layer); this module adds no second
/// checksum format. Encrypted archives are refused (no password support).
pub fn unpack(archive_path: &Path, dest_dir: &Path) -> Result<ArchiveSummary, ToolError> {
    let dest_existed = match fs::symlink_metadata(dest_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ToolError::Validation(format!(
                    "unpack destination is a symlink: {}",
                    dest_dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(ToolError::Validation(format!(
                    "unpack destination is not a directory: {}",
                    dest_dir.display()
                )));
            }
            let is_empty = fs::read_dir(dest_dir)?.next().is_none();
            if !is_empty {
                return Err(ToolError::Validation(format!(
                    "unpack destination is not empty: {}",
                    dest_dir.display()
                )));
            }
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };

    fs::create_dir_all(dest_dir)?;

    match unpack_inner(archive_path, dest_dir) {
        Ok(summary) => Ok(summary),
        Err(err) => {
            // Everything under dest_dir at this point was written by this
            // call (it was absent or empty on entry).
            let _ = cleanup_dest(dest_dir, dest_existed);
            Err(err)
        }
    }
}

/// Removes everything this unpack call wrote under `dest_dir`: the whole tree
/// when the call created `dest_dir`, otherwise its (previously empty) contents.
fn cleanup_dest(dest_dir: &Path, dest_existed: bool) -> io::Result<()> {
    if !dest_existed {
        fs::remove_dir_all(dest_dir)
    } else {
        for entry in fs::read_dir(dest_dir)? {
            let path = entry?.path();
            if fs::symlink_metadata(&path)?.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }
}

fn unpack_inner(archive_path: &Path, dest_dir: &Path) -> Result<ArchiveSummary, ToolError> {
    let mut reader = ArchiveReader::open(archive_path, Password::empty()).map_err(sevenz_err)?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut failure: Option<ToolError> = None;

    let result = reader.for_each_entries_with_decision(|entry, entry_reader| {
        match extract_entry(
            entry,
            entry_reader,
            dest_dir,
            &mut seen,
            &mut files,
            &mut bytes,
        ) {
            Ok(()) => Ok(EntryDecision::Continue),
            Err(err) => {
                failure = Some(err);
                Ok(EntryDecision::Stop)
            }
        }
    });

    if let Some(err) = failure {
        return Err(err);
    }
    result.map_err(|e| ToolError::Other(format!("7z decode error: {e}")))?;

    Ok(ArchiveSummary { files, bytes })
}

/// Validates one entry and, only once every check passes, streams it to disk.
fn extract_entry(
    entry: &ArchiveEntry,
    entry_reader: &mut dyn Read,
    dest_dir: &Path,
    seen: &mut HashSet<String>,
    files: &mut u64,
    bytes: &mut u64,
) -> Result<(), ToolError> {
    let name = entry.name();
    if name.is_empty() {
        return Err(ToolError::PathEscape(
            "archive entry with empty name refused".to_string(),
        ));
    }
    // Symlink entries: 7-Zip stores the posix mode (S_IFLNK) in the Windows
    // attributes; refuse before writing anything.
    if entry.has_windows_attributes
        && entry.windows_attributes & FILE_ATTRIBUTE_UNIX_EXTENSION != 0
        && (entry.windows_attributes >> 16) & UNIX_S_IFMT == UNIX_S_IFLNK
    {
        return Err(ToolError::PathEscape(format!(
            "symlink archive entry refused: {name}"
        )));
    }
    // Name safety: rejecting backslashes also covers UNC (`\\server\share`)
    // and NT `\\?\` prefixes; rejecting a leading `/` covers absolute names;
    // rejecting `:` covers drive prefixes; rejecting empty, `.` and `..`
    // components covers traversal in all its spellings.
    let rel = safe_relative_name(name)?;
    if !seen.insert(name.to_string()) {
        return Err(ToolError::PathEscape(format!(
            "duplicate archive entry refused: {name}"
        )));
    }

    let target = dest_dir.join(&rel);
    if entry.is_directory() {
        fs::create_dir_all(&target)?;
        return Ok(());
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut out = fs::File::create(&target)?;
    let copied = io::copy(entry_reader, &mut out)?;
    drop(out);

    *files += 1;
    *bytes += copied;
    Ok(())
}

/// Validates an entry name and returns it as a relative path whose components
/// are all plain, so `dest_dir.join(rel)` is structurally inside `dest_dir`.
fn safe_relative_name(name: &str) -> Result<PathBuf, ToolError> {
    let refuse = |reason: &str| {
        Err(ToolError::PathEscape(format!(
            "unsafe archive entry name {name:?}: {reason}"
        )))
    };
    if name.contains('\\') {
        return refuse("backslash separator (absolute/drive/UNC/traversal spelling)");
    }
    if name.starts_with('/') {
        return refuse("absolute path");
    }
    if name.contains(':') {
        return refuse("drive/colon prefix");
    }
    if name.contains('\0') {
        return refuse("NUL byte");
    }
    let mut rel = PathBuf::new();
    for comp in name.split('/') {
        if comp.is_empty() {
            return refuse("empty path component");
        }
        if comp == "." || comp == ".." {
            return refuse("dot path component");
        }
        if is_windows_reserved(comp) {
            return refuse("reserved device name");
        }
        rel.push(comp);
    }
    Ok(rel)
}

/// DOS device names that never name a real file on Windows.
fn is_windows_reserved(comp: &str) -> bool {
    let stem = comp.split('.').next().unwrap_or(comp);
    let upper = stem.to_ascii_uppercase();
    match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => {
            let numbered = |prefix: &str| {
                upper.len() == prefix.len() + 1
                    && upper.starts_with(prefix)
                    && upper[prefix.len()..]
                        .bytes()
                        .all(|b| (b'1'..=b'9').contains(&b))
            };
            numbered("COM") || numbered("LPT")
        }
    }
}
