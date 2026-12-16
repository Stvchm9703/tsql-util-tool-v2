//! Roundtrip and safety tests for the pure-Rust 7z archive module.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sevenz_rust2::{ArchiveEntry, ArchiveReader, ArchiveWriter, Password};
use tsql_util_tool_v2::archive::{is_7z_archive, pack_dir, unpack};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(label: &str) -> PathBuf {
    let n = DIR_COUNTER.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!(
        "tsql-archive-test-{label}-{}-{n}",
        std::process::id()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

fn synthetic_bytes(len: usize) -> Vec<u8> {
    // Deterministic LCG stream: incompressible enough to exercise LZMA2,
    // reproducible across runs.
    let mut out = Vec::with_capacity(len);
    let mut x: u32 = 0x1234_5678;
    for _ in 0..len {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.push((x >> 24) as u8);
    }
    out
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

#[test]
fn pack_unpack_roundtrip_is_byte_identical() {
    let src = scratch_dir("roundtrip-src");
    let work = scratch_dir("roundtrip-work");

    let manifest = b"schema_version = 2\n[source]\nserver = \"SQL01\"\n".to_vec();
    let table_a = b"[table]\nname = \"a\"\ncolumns = [\"id\", \"name\"]\n".to_vec();
    let parquet = synthetic_bytes(1024 * 1024 + 37);

    write_file(&src.join("manifest.toml"), &manifest);
    write_file(&src.join("tables").join("a.toml"), &table_a);
    write_file(&src.join("data").join("dbo.T.parquet"), &parquet);

    let archive = work.join("backup.7z");
    let summary = pack_dir(&src, &archive).unwrap();
    assert_eq!(summary.files, 3);
    assert_eq!(
        summary.bytes,
        (manifest.len() + table_a.len() + parquet.len()) as u64
    );

    assert!(is_7z_archive(&archive));
    assert!(!is_7z_archive(&src.join("manifest.toml")));
    assert!(!is_7z_archive(&work.join("does-not-exist.7z")));

    // Entry names must be stored in sorted order.
    let mut reader = ArchiveReader::open(&archive, Password::empty()).unwrap();
    let mut names = Vec::new();
    reader
        .for_each_entries(|entry, _reader| {
            names.push(entry.name().to_string());
            Ok(true)
        })
        .unwrap();
    drop(reader);
    assert_eq!(
        names,
        vec![
            "data/dbo.T.parquet".to_string(),
            "manifest.toml".to_string(),
            "tables/a.toml".to_string(),
        ]
    );

    let dest = work.join("out");
    let unpacked = unpack(&archive, &dest).unwrap();
    assert_eq!(unpacked.files, 3);
    assert_eq!(unpacked.bytes, summary.bytes);

    assert_eq!(fs::read(dest.join("manifest.toml")).unwrap(), manifest);
    assert_eq!(
        fs::read(dest.join("tables").join("a.toml")).unwrap(),
        table_a
    );
    assert_eq!(
        fs::read(dest.join("data").join("dbo.T.parquet")).unwrap(),
        parquet
    );

    // No temporary file may linger next to the published archive.
    assert!(!work.join("backup.7z.tmp").exists());

    // Second unpack into the non-empty destination must be refused.
    assert!(unpack(&archive, &dest).is_err());
}

#[test]
fn unpack_rejects_path_traversal() {
    let work = scratch_dir("traversal");

    // Build a hostile archive with the crate's own writer.
    let archive = work.join("evil.7z");
    {
        let mut writer = ArchiveWriter::create(&archive).unwrap();
        let entry = ArchiveEntry::new_file("../evil.txt");
        writer
            .push_archive_entry(entry, Some(std::io::Cursor::new(b"evil".to_vec())))
            .unwrap();
        let _file = writer.finish().unwrap();
    }
    assert!(is_7z_archive(&archive));

    let dest = work.join("out");
    let result = unpack(&archive, &dest);
    assert!(result.is_err());

    // Nothing may exist outside the destination directory, and the call must
    // leave no half-written tree behind.
    assert!(!work.join("evil.txt").exists());
    if dest.exists() {
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    }
}

#[test]
fn pack_refuses_existing_archive() {
    let src = scratch_dir("pack-existing-src");
    let work = scratch_dir("pack-existing-work");

    write_file(&src.join("manifest.toml"), b"v = 1\n");

    let archive = work.join("backup.7z");
    let first = pack_dir(&src, &archive).unwrap();
    assert_eq!(first.files, 1);

    let second = pack_dir(&src, &archive);
    assert!(second.is_err());
    // The existing archive must be untouched.
    assert!(is_7z_archive(&archive));
    assert!(!work.join("backup.7z.tmp").exists());
}
