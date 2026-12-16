//! Contract tests for the version-2 description model and TOML reader/writer.

use std::path::PathBuf;

use tsql_util_tool_v2::{
    Column, DESCRIPTION_SCHEMA_VERSION, DescriptionSet, Engine, MetaDescription,
    ProcedureDescription, TableDescription, ViewColumn, ViewDescription, read_description,
    write_description,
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
            }],
            dependencies_references: vec!["dbo.Users".to_string()],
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
