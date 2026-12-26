//! Contract tests for the version-2 description model and TOML reader/writer.

use std::path::PathBuf;

use tsql_util_tool_v2::{
    Column, DESCRIPTION_SCHEMA_VERSION, DescriptionSet, Engine, MetaDescription,
    ProcedureDescription, SchemaCoverage, TableDescription, ViewColumn, ViewColumnsOrigin,
    ViewDescription, read_description, write_description,
};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tsql_desc_test_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn sample_set() -> DescriptionSet {
    let raw_body = "SELECT 1\r\nGO\r\n".to_string();
    DescriptionSet {
        meta: Some(MetaDescription {
            schema_version: DESCRIPTION_SCHEMA_VERSION,
            engine: "sqlserver".to_string(),
            dialect: "tsql".to_string(),
            compatibility_level: 140,
            ..Default::default()
        }),
        tables: vec![TableDescription {
            schema: "dbo".to_string(),
            name: "Users".to_string(),
            columns: vec![Column {
                name: "Id".to_string(),
                data_type: "int".to_string(),
                nullable: false,
                ..Default::default()
            }],
            constraints: Vec::new(),
            dependencies_references: Vec::new(),
        }],
        views: vec![ViewDescription {
            schema: "dbo".to_string(),
            name: "ActiveUsers".to_string(),
            body: raw_body.clone(),
            columns: vec![ViewColumn {
                name: "Id".to_string(),
                source_schema: "dbo".to_string(),
                source_object: "Users".to_string(),
                source_column: "Id".to_string(),
                source_kind: "table".to_string(),
                ..Default::default()
            }],
            dependencies_references: vec!["dbo.Users".to_string()],
            ..Default::default()
        }],
        procedures: vec![ProcedureDescription {
            schema: "dbo".to_string(),
            name: "DoThing".to_string(),
            body: raw_body,
            parameters: Vec::new(),
            dependencies_references: Vec::new(),
        }],
        functions: Vec::new(),
        indexes: Vec::new(),
        types: Vec::new(),
        synonyms: Vec::new(),
    }
}

#[test]
fn round_trip_v2_preserves_raw_sql() {
    let root = temp_root("roundtrip");
    let set = sample_set();

    write_description(&root, &set).expect("write_description failed");
    let back = read_description(&root).expect("read_description failed");

    assert_eq!(back, set, "round-trip must preserve the whole set");
    assert_eq!(
        back.meta.as_ref().expect("meta present").schema_version,
        DESCRIPTION_SCHEMA_VERSION
    );
    assert_eq!(
        back.engine().expect("engine"),
        Engine::SqlServer {
            compatibility_level: 140
        }
    );

    // Raw bodies keep every byte including CRLF and the trailing GO.
    assert_eq!(back.views[0].body, "SELECT 1\r\nGO\r\n");
    assert_eq!(back.procedures[0].body, "SELECT 1\r\nGO\r\n");

    // Per-object files exist at the documented layout.
    assert!(root.join("meta.toml").is_file());
    assert!(root.join("tables").join("dbo.Users.toml").is_file());
    assert!(root.join("views").join("dbo.ActiveUsers.toml").is_file());
    assert!(root.join("procedures").join("dbo.DoThing.toml").is_file());
}

#[test]
fn rejects_schema_v1_or_unknown() {
    for version in ["1", "99", "missing", "not-a-number"] {
        let root = temp_root(&format!("v{version}"));
        std::fs::create_dir_all(&root).expect("mkdir");
        let meta = match version {
            "not-a-number" => "engine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\nschema_version = \"two\"\n".to_string(),
            "missing" => "engine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n".to_string(),
            v => format!(
                "schema_version = {v}\nengine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n"
            ),
        };
        std::fs::write(root.join("meta.toml"), meta).expect("write meta");
        assert!(
            read_description(&root).is_err(),
            "version {version} must be rejected"
        );
    }
}

#[test]
fn engine_pair_rejects_mismatch() {
    assert!(Engine::from_config_pair("postgres", "tsql", 140).is_err());
    assert!(Engine::from_config_pair("sqlserver", "postgres", 140).is_err());
    assert!(Engine::from_config_pair("sqlserver", "tsql", 150).is_err());
    assert!(Engine::from_config_pair("sqlserver", "tsql", 140).is_ok());
}

#[test]
fn path_escape_rejected() {
    let root = temp_root("escape");
    let mut set = sample_set();
    set.tables[0].name = "..\\evil".to_string();

    assert!(write_description(&root, &set).is_err());
    // Nothing was written at all (validation happens before any write).
    assert!(!root.join("tables").exists());
    assert!(!root.exists() || std::fs::read_dir(&root).expect("read_dir").count() == 0);
}

#[test]
fn coverage_round_trips_in_meta_toml() {
    let root = temp_root("coverage");
    let mut set = sample_set();
    set.meta = Some(MetaDescription {
        coverage: Some(SchemaCoverage {
            include: vec!["dbo".to_string(), "sales".to_string()],
            exclude: vec!["dbo.tmp".to_string()],
        }),
        ..Default::default()
    });

    write_description(&root, &set).expect("write_description failed");
    let back = read_description(&root).expect("read_description failed");
    assert_eq!(back, set, "coverage must survive the round trip");

    let meta_text = std::fs::read_to_string(root.join("meta.toml")).expect("meta.toml");
    assert!(meta_text.contains("[coverage]"), "{meta_text}");
    assert!(
        meta_text.contains("include = [\"dbo\", \"sales\"]"),
        "{meta_text}"
    );
    assert!(meta_text.contains("exclude = [\"dbo.tmp\"]"), "{meta_text}");
    assert!(meta_text.contains("schema_version = 2"), "{meta_text}");

    // Empty coverage lists round-trip too.
    let root2 = temp_root("coverage_empty");
    let mut set2 = sample_set();
    set2.meta = Some(MetaDescription {
        coverage: Some(SchemaCoverage::default()),
        ..Default::default()
    });
    write_description(&root2, &set2).expect("write_description failed");
    let back2 = read_description(&root2).expect("read_description failed");
    assert_eq!(
        back2.meta.expect("meta present").coverage,
        Some(SchemaCoverage::default()),
        "empty coverage lists must round-trip"
    );
}

#[test]
fn meta_without_coverage_is_unchanged() {
    let root = temp_root("nocov");
    let set = sample_set();

    write_description(&root, &set).expect("write_description failed");
    let back = read_description(&root).expect("read_description failed");

    // Legacy read: coverage is None everywhere.
    assert_eq!(back.meta.as_ref().expect("meta").coverage, None);

    // The new key never appears in the output when absent.
    let meta_text = std::fs::read_to_string(root.join("meta.toml")).expect("meta.toml");
    assert!(!meta_text.contains("coverage"), "{meta_text}");

    // Writing the legacy read-back is byte-identical to the first write.
    let root2 = temp_root("nocov_rw");
    write_description(&root2, &back).expect("write_description failed");
    for file in [
        "meta.toml",
        "tables/dbo.Users.toml",
        "views/dbo.ActiveUsers.toml",
        "procedures/dbo.DoThing.toml",
    ] {
        let a = std::fs::read(root.join(file)).expect("first write");
        let b = std::fs::read(root2.join(file)).expect("rewrite");
        assert_eq!(a, b, "{file} must be byte-identical after read+rewrite");
    }
}

#[test]
fn view_field_metadata_round_trips() {
    let root = temp_root("viewmeta");
    let mut set = sample_set();
    set.views[0].columns_origin = Some(ViewColumnsOrigin::Catalog);
    set.views[0].columns[0].ordinal = Some(1);
    set.views[0].columns[0].data_type = Some("int".to_string());
    set.views[0].columns[0].nullable = Some(false);

    write_description(&root, &set).expect("write_description failed");
    let back = read_description(&root).expect("read_description failed");
    assert_eq!(back, set, "view field metadata must survive the round trip");

    let view_text = std::fs::read_to_string(root.join("views").join("dbo.ActiveUsers.toml"))
        .expect("view file");
    assert!(
        view_text.contains("columns_origin = \"catalog\""),
        "{view_text}"
    );
    assert!(view_text.contains("ordinal = 1"), "{view_text}");
    assert!(view_text.contains("data_type = \"int\""), "{view_text}");
    // nullable = false is a set value and must be written (only None is skipped).
    assert!(view_text.contains("nullable = false"), "{view_text}");
}

#[test]
fn legacy_view_file_reads_with_none_metadata() {
    let root = temp_root("legacy_view");
    std::fs::create_dir_all(root.join("views")).expect("mkdir");
    std::fs::write(
        root.join("meta.toml"),
        "schema_version = 2\nengine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .expect("write meta");
    // A snapshots-style legacy view file: no columns_origin, no per-column metadata.
    std::fs::write(
        root.join("views").join("dbo.ActiveUsers.toml"),
        "[view]\nschema = \"dbo\"\nname = \"ActiveUsers\"\nbody = \"SELECT 1\\r\\nGO\\r\\n\"\n\
         \n[[view.columns]]\nname = \"Id\"\nsource_schema = \"dbo\"\nsource_object = \"Users\"\nsource_column = \"Id\"\nsource_kind = \"table\"\n\
         \n[dependencies]\nreferences = [\"dbo.Users\"]\n",
    )
    .expect("write view");

    let back = read_description(&root).expect("legacy view file must load");
    assert_eq!(back.views.len(), 1);
    let view = &back.views[0];
    assert_eq!(view.columns_origin, None);
    assert_eq!(view.columns[0].ordinal, None);
    assert_eq!(view.columns[0].data_type, None);
    assert_eq!(view.columns[0].nullable, None);
    assert_eq!(view.dependencies_references, vec!["dbo.Users".to_string()]);
}

#[test]
fn unknown_columns_origin_is_rejected() {
    let root = temp_root("badorigin");
    std::fs::create_dir_all(root.join("views")).expect("mkdir");
    std::fs::write(
        root.join("meta.toml"),
        "schema_version = 2\nengine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .expect("write meta");
    std::fs::write(
        root.join("views").join("dbo.ActiveUsers.toml"),
        "[view]\nschema = \"dbo\"\nname = \"ActiveUsers\"\nbody = \"SELECT 1\"\ncolumns_origin = \"banana\"\n",
    )
    .expect("write view");

    let err = read_description(&root).expect_err("unknown columns_origin must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("dbo.ActiveUsers.toml"),
        "error must name the file: {msg}"
    );
    assert!(
        msg.contains("catalog") && msg.contains("parser"),
        "error must name the valid variants: {msg}"
    );
}
