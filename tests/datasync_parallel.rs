//! T5-P2C contract tests: parallel datasync planning is deterministic
//! (identical bundles regardless of worker count) and all-or-nothing
//! (a failing table leaves no partial bundle set behind).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tsql_util_tool_v2::usecases::migrate::{DatasyncArgs, run_datasync};

/// Selected tables, in the manifest order that fixes the version index.
const TABLES: &[&str] = &["dbo.Alpha", "dbo.Beta", "dbo.Gamma"];

/// Minimal keyed table shape: `Id int` key plus one mutable column.
const COLUMNS: &[(&str, &str, bool)] = &[("Id", "int", false), ("Name", "nvarchar", true)];

fn temp_root(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock post-epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("t5p2c-{tag}-{}-{stamp}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn sha_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn write_table_description(root: &Path, table: &str, columns: &[(&str, &str, bool)]) {
    let (schema, name) = table.split_once('.').expect("qualified table name");
    let mut text = format!("schema = \"{schema}\"\nname = \"{name}\"\n");
    for (column, dtype, nullable) in columns {
        text.push_str(&format!(
            "\n[[columns]]\nname = \"{column}\"\ndata_type = \"{dtype}\"\nnullable = {nullable}\n"
        ));
    }
    write_file(root, &format!("tables/{table}.toml"), &text);
}

/// One validated snapshot directory: `manifest.toml` plus, per table, a
/// description file and a partial CSV data file (header included).
fn write_snapshot(root: &Path, tables: &[(&str, &str)]) {
    let mut manifest =
        String::from("snapshot_format_version = 1\nengine = \"sqlserver\"\ndialect = \"tsql\"\n");
    for (table, csv) in tables {
        write_table_description(root, table, COLUMNS);
        write_file(root, &format!("data/{table}.csv"), csv);
        let row_count = csv.lines().count().saturating_sub(1);
        manifest.push_str(&format!(
            "\n[[tables]]\nname = \"{table}\"\nmode = \"partial\"\nformat = \"csv\"\n\
             path = \"data/{table}.csv\"\nrow_count = {row_count}\nsha256 = \"{}\"\n",
            sha_hex(csv)
        ));
    }
    write_file(root, "manifest.toml", &manifest);
}

/// One migration project with a `[[data_tables]]` policy per table.
fn write_project(root: &Path) {
    fs::create_dir_all(root.join("migrations")).unwrap();
    let mut text = String::from(
        "default_author = \"tester\"\n\n\
         [engine]\nkind = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    );
    for table in TABLES {
        text.push_str(&format!(
            "\n[[data_tables]]\ntable = \"{table}\"\nkey_columns = [\"Id\"]\n"
        ));
    }
    write_file(root, "migrate.toml", &text);
}

fn datasync_args(
    source: &Path,
    target: &Path,
    output: &Path,
    project: &Path,
    jobs: usize,
) -> DatasyncArgs {
    DatasyncArgs {
        source: source.into(),
        target: target.into(),
        output: output.into(),
        project: project.into(),
        table_prefix: None,
        exclude_tables: Vec::new(),
        jobs,
    }
}

/// All files under `root` as sorted `/`-separated relative paths.
fn walk(root: &Path) -> Vec<String> {
    fn rec(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            let name = format!("{prefix}{}", path.file_name().unwrap().to_str().unwrap());
            if path.is_dir() {
                rec(&path, &format!("{name}/"), out);
            } else {
                out.push(name);
            }
        }
    }
    let mut out = Vec::new();
    rec(root, "", &mut out);
    out
}

/// `20261216_010203_dbo_alpha.sql` -> `20261216_010203`.
fn version_of(file_name: &str) -> String {
    let mut parts = file_name.split('_');
    let date = parts.next().expect("date part");
    let time = parts.next().expect("time part");
    format!("{date}_{time}")
}

/// Days from 1970-01-01 (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// A `YYYYMMDD_HHMMSS` version stamp as whole UTC seconds.
fn version_to_unix(version: &str) -> i64 {
    let (date, time) = version.split_once('_').expect("version stamp");
    let year: i64 = date[0..4].parse().unwrap();
    let month: i64 = date[4..6].parse().unwrap();
    let day: i64 = date[6..8].parse().unwrap();
    let hour: i64 = time[0..2].parse().unwrap();
    let minute: i64 = time[2..4].parse().unwrap();
    let second: i64 = time[4..6].parse().unwrap();
    days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second
}

#[test]
fn datasync_parallel_output_is_deterministic() {
    let root = temp_root("deterministic");
    let project = root.join("project");
    write_project(&project);

    // (table, before CSV, after CSV): every table gets at least one
    // update and one insert so each bundle renders all sidecars.
    let tables: &[(&str, &str, &str)] = &[
        (
            "dbo.Alpha",
            "Id,Name\n1,a1-old\n",
            "Id,Name\n1,a1-new\n2,a2-new\n",
        ),
        (
            "dbo.Beta",
            "Id,Name\n10,b1\n12,b12\n",
            "Id,Name\n10,b1-new\n11,b11\n12,b12\n",
        ),
        ("dbo.Gamma", "Id,Name\n20,g1\n", "Id,Name\n20,g2\n"),
    ];
    let source = root.join("source");
    let target = root.join("target");
    let before: Vec<(&str, &str)> = tables.iter().map(|(t, b, _)| (*t, *b)).collect();
    let after: Vec<(&str, &str)> = tables.iter().map(|(t, _, a)| (*t, *a)).collect();
    write_snapshot(&source, &before);
    write_snapshot(&target, &after);

    let out_one = root.join("jobs-1");
    let out_many = root.join("jobs-3");
    run_datasync(datasync_args(&source, &target, &out_one, &project, 1)).unwrap();
    run_datasync(datasync_args(&source, &target, &out_many, &project, 3)).unwrap();

    let files_one = walk(&out_one);
    let files_many = walk(&out_many);
    assert_eq!(files_one.len(), files_many.len());

    // Versions come from the wall clock at run start, so two runs may
    // sit in different seconds. Mask each run's own stamps out of file
    // names and SQL contents; the runs must then be identical.
    let versions_one: Vec<String> = files_one
        .iter()
        .filter(|name| name.ends_with(".sql"))
        .map(|name| version_of(name.rsplit('/').next().unwrap()))
        .collect();
    let versions_many: Vec<String> = files_many
        .iter()
        .filter(|name| name.ends_with(".sql"))
        .map(|name| version_of(name.rsplit('/').next().unwrap()))
        .collect();
    assert_eq!(versions_one.len(), TABLES.len());

    let mask = |text: &str, versions: &[String]| {
        let mut out = text.to_string();
        for version in versions {
            out = out.replace(version, "<VERSION>");
        }
        out
    };

    for (one, many) in files_one.iter().zip(&files_many) {
        assert_eq!(mask(one, &versions_one), mask(many, &versions_many));
        if one.ends_with(".sql") {
            let sql_one = fs::read_to_string(out_one.join(one)).unwrap();
            let sql_many = fs::read_to_string(out_many.join(many)).unwrap();
            assert_eq!(
                mask(&sql_one, &versions_one),
                mask(&sql_many, &versions_many)
            );
        } else {
            // Parquet sidecars: same planned data, same byte length.
            assert_eq!(
                fs::metadata(out_one.join(one)).unwrap().len(),
                fs::metadata(out_many.join(many)).unwrap().len()
            );
        }
    }

    // Versions are assigned from the list index: within a run,
    // consecutive tables get consecutive second stamps.
    let unix_one: Vec<i64> = versions_one.iter().map(|v| version_to_unix(v)).collect();
    let unix_many: Vec<i64> = versions_many.iter().map(|v| version_to_unix(v)).collect();
    for stamps in [&unix_one, &unix_many] {
        for pair in stamps.windows(2) {
            assert_eq!(pair[1], pair[0] + 1, "versions must follow the list index");
        }
    }
    // Across runs the per-index offset is one constant (0 when both
    // runs share a start second); thread timing never shifts it.
    let offset = unix_many[0] - unix_one[0];
    for index in 0..TABLES.len() {
        assert_eq!(unix_many[index] - unix_one[index], offset);
    }
}

#[test]
fn datasync_failure_leaves_no_partial_bundles() {
    let root = temp_root("failure");
    let project = root.join("project");
    write_project(&project);

    let source = root.join("source");
    let target = root.join("target");
    write_snapshot(
        &source,
        &[
            ("dbo.Alpha", "Id,Name\n1,a1-old\n"),
            ("dbo.Beta", "Id,Name\n10,b1\n"),
            ("dbo.Gamma", "Id,Name\n20,g1\n"),
        ],
    );
    write_snapshot(
        &target,
        &[
            ("dbo.Alpha", "Id,Name\n1,a1-new\n"),
            ("dbo.Beta", "Id,Name\n10,b1-new\n"),
            // Duplicate key: planning Gamma fails mid-run, after other
            // workers may already have written their bundles.
            ("dbo.Gamma", "Id,Name\n20,g2\n20,g3\n"),
        ],
    );

    let output = root.join("output");
    let error = run_datasync(datasync_args(&source, &target, &output, &project, 3))
        .expect_err("planning dbo.Gamma must fail");
    let message = format!("{error}");
    assert!(
        message.contains("dbo.Gamma") && message.contains("duplicate key"),
        "unexpected error: {message}"
    );

    // All-or-nothing: no SQL file and no `.data/` sidecar dir written
    // by this run may survive the failure.
    let mut leftovers: Vec<String> = Vec::new();
    if output.exists() {
        for entry in fs::read_dir(&output).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if name.ends_with(".sql") || name.ends_with(".data") || name.ends_with(".data.tmp") {
                leftovers.push(name);
            }
        }
    }
    assert!(
        leftovers.is_empty(),
        "partial bundle set after failure: {leftovers:?}"
    );
}
