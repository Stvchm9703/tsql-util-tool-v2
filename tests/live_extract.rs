//! Catalog extraction tests against a fake [`DbSession`] returning canned
//! catalog rows. Live paths are opt-in (`--features live-tests` plus
//! `TSQL_TEST_DATABASE_URL` pointing at a DISPOSABLE SQL Server 2017
//! database).

use std::pin::Pin;

use futures::{Stream, stream};
use tsql_util_tool_v2::backup::extract_descriptions;
use tsql_util_tool_v2::db::{DbRow, DbSession, DbValue};
use tsql_util_tool_v2::description::TypeDescription;
use tsql_util_tool_v2::error::ToolError;

/// Fake session answering each catalog query with canned rows: the first
/// marker contained in the SQL text selects the response. Markers are listed
/// most-specific first (constraint and index queries also join `sys.columns`,
/// so the plain `sys.columns` marker must be matched last).
struct CatalogFake {
    /// (SQL substring marker, rows) pairs, matched in order.
    responses: Vec<(&'static str, Vec<DbRow>)>,
    /// Every SQL text received, in call order.
    queries: Vec<String>,
}

impl CatalogFake {
    fn new(responses: Vec<(&'static str, Vec<DbRow>)>) -> Self {
        Self {
            responses,
            queries: Vec::new(),
        }
    }
}

impl DbSession for CatalogFake {
    async fn begin(&mut self) -> Result<(), ToolError> {
        Ok(())
    }
    async fn execute(&mut self, _sql: &str, _params: &[DbValue]) -> Result<u64, ToolError> {
        Ok(0)
    }
    async fn query(&mut self, sql: &str, _params: &[DbValue]) -> Result<Vec<DbRow>, ToolError> {
        self.queries.push(sql.to_string());
        for (marker, rows) in &self.responses {
            if sql.contains(marker) {
                return Ok(rows.clone());
            }
        }
        Ok(Vec::new())
    }
    async fn commit(&mut self) -> Result<(), ToolError> {
        Ok(())
    }
    async fn rollback(&mut self) -> Result<(), ToolError> {
        Ok(())
    }
    fn stream_rows<'a>(
        &'a mut self,
        sql: &'a str,
    ) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
        self.queries.push(sql.to_string());
        Box::pin(stream::empty())
    }
}

/// Build one row from ordered (name, value) pairs.
fn row(pairs: &[(&str, DbValue)]) -> DbRow {
    DbRow {
        columns: pairs.iter().map(|(c, _)| c.to_string()).collect(),
        values: pairs.iter().map(|(_, v)| v.clone()).collect(),
    }
}

fn text(s: &str) -> DbValue {
    DbValue::Text(s.to_string())
}
fn int(n: i64) -> DbValue {
    DbValue::I64(n)
}
fn bit(b: bool) -> DbValue {
    DbValue::Bool(b)
}
fn null() -> DbValue {
    DbValue::Null
}

/// Catalog rows for one small table `dbo.items`.
fn items_column_rows(type_override: Option<&str>) -> Vec<DbRow> {
    vec![
        row(&[
            ("schema_name", text("dbo")),
            ("object_name", text("items")),
            ("column_name", text("id")),
            ("type_name", text(type_override.unwrap_or("int"))),
            ("max_length", int(4)),
            ("precision", int(10)),
            ("scale", int(0)),
            ("is_nullable", bit(false)),
            ("identity_seed", int(1)),
            ("identity_increment", int(1)),
            ("default_definition", null()),
            ("computed_definition", null()),
        ]),
        row(&[
            ("schema_name", text("dbo")),
            ("object_name", text("items")),
            ("column_name", text("name")),
            ("type_name", text("nvarchar")),
            ("max_length", int(100)),
            ("precision", int(0)),
            ("scale", int(0)),
            ("is_nullable", bit(true)),
            ("identity_seed", null()),
            ("identity_increment", null()),
            ("default_definition", text("('n')")),
            ("computed_definition", null()),
        ]),
    ]
}

/// Provenance: a view over `dbo.items AS i` keeps column sources.
#[tokio::test]
async fn backup_view_provenance() {
    let fake = CatalogFake::new(vec![
        ("sys.types", vec![]),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        ("sys.indexes", vec![]),
        ("sys.columns", items_column_rows(None)),
        (
            "sys.sql_modules",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("object_name", text("v_items")),
                ("object_kind", text("V")),
                (
                    "body",
                    text(
                        "CREATE VIEW dbo.v_items AS SELECT i.id AS item_id, i.name FROM dbo.items AS i",
                    ),
                ),
            ])],
        ),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ]);
    let mut session = fake;
    let set = extract_descriptions(&mut session).await.unwrap();

    assert_eq!(set.views.len(), 1);
    let v = &set.views[0];
    assert_eq!(
        v.body,
        "CREATE VIEW dbo.v_items AS SELECT i.id AS item_id, i.name FROM dbo.items AS i"
    );
    assert_eq!(v.columns.len(), 2, "alias-expanded view columns recorded");

    let c0 = &v.columns[0];
    assert_eq!(c0.name, "item_id");
    assert_eq!(c0.source_schema, "dbo");
    assert_eq!(c0.source_object, "items");
    assert_eq!(c0.source_column, "id");
    assert_eq!(c0.source_kind, "table");

    let c1 = &v.columns[1];
    assert_eq!(c1.name, "name");
    assert_eq!(c1.source_column, "name");
    assert_eq!(c1.source_kind, "table");
}

/// Supported object kinds: table types, alias types, indexes and constraints.
#[tokio::test]
async fn extracts_table_types_and_indexes() {
    let fake = CatalogFake::new(vec![
        (
            "sys.types",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("type_name", text("ItemCode")),
                ("base_type", text("varchar")),
                ("is_nullable", bit(true)),
                ("max_length", int(20)),
                ("precision", int(0)),
                ("scale", int(0)),
            ])],
        ),
        (
            "sys.table_types",
            vec![
                row(&[
                    ("schema_name", text("dbo")),
                    ("type_name", text("ItemTable")),
                    ("column_name", text("id")),
                    ("column_type", text("int")),
                    ("max_length", int(4)),
                    ("precision", int(10)),
                    ("scale", int(0)),
                    ("is_nullable", bit(false)),
                ]),
                row(&[
                    ("schema_name", text("dbo")),
                    ("type_name", text("ItemTable")),
                    ("column_name", text("label")),
                    ("column_type", text("ItemCode")),
                    ("max_length", int(20)),
                    ("precision", int(0)),
                    ("scale", int(0)),
                    ("is_nullable", bit(true)),
                ]),
            ],
        ),
        (
            "sys.key_constraints",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("object_name", text("items")),
                ("constraint_name", text("PK_items")),
                ("constraint_type", text("PK")),
                ("column_name", text("id")),
            ])],
        ),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        (
            "sys.indexes",
            vec![
                row(&[
                    ("schema_name", text("dbo")),
                    ("object_name", text("items")),
                    ("index_name", text("IX_items_name")),
                    ("is_unique", bit(false)),
                    ("type_desc", text("NONCLUSTERED")),
                    ("filter_definition", null()),
                    ("is_included_column", bit(false)),
                    ("is_descending_key", bit(true)),
                    ("column_name", text("name")),
                ]),
                row(&[
                    ("schema_name", text("dbo")),
                    ("object_name", text("items")),
                    ("index_name", text("IX_items_name")),
                    ("is_unique", bit(false)),
                    ("type_desc", text("NONCLUSTERED")),
                    ("filter_definition", null()),
                    ("is_included_column", bit(true)),
                    ("is_descending_key", bit(false)),
                    ("column_name", text("id")),
                ]),
            ],
        ),
        ("sys.columns", items_column_rows(None)),
        ("sys.sql_modules", vec![]),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ]);
    let mut session = fake;
    let set = extract_descriptions(&mut session).await.unwrap();

    // alias type present with decoded base type
    let alias = set
        .types
        .iter()
        .find_map(|t| match t {
            TypeDescription::Alias(a) if a.name == "ItemCode" => Some(a),
            _ => None,
        })
        .expect("alias type extracted");
    assert_eq!(alias.base_type, "varchar(20)");

    // table type present with its columns, alias type accepted
    let table_type = set
        .types
        .iter()
        .find_map(|t| match t {
            TypeDescription::Table(tt) if tt.name == "ItemTable" => Some(tt),
            _ => None,
        })
        .expect("table type extracted");
    assert_eq!(table_type.columns.len(), 2);
    assert_eq!(table_type.columns[1].data_type, "ItemCode");

    // table columns decoded with identity and defaults
    assert_eq!(set.tables.len(), 1);
    let t = &set.tables[0];
    assert_eq!(t.name, "items");
    assert_eq!(t.columns[1].data_type, "nvarchar(50)");
    assert!(t.columns[1].nullable);
    assert_eq!(t.columns[1].default.as_deref(), Some("('n')"));
    let id = &t.columns[0];
    assert_eq!(id.data_type, "int");
    assert!(!id.nullable);
    assert_eq!(
        id.identity.as_ref().map(|i| (i.seed, i.increment)),
        Some((1, 1))
    );

    // primary key constraint recorded
    assert_eq!(t.constraints.len(), 1);
    assert_eq!(t.constraints[0].constraint_type, "PRIMARY KEY");
    assert_eq!(t.constraints[0].name, "PK_items");
    assert_eq!(t.constraints[0].columns, vec!["id".to_string()]);

    // index with key and included columns
    assert_eq!(set.indexes.len(), 1);
    let ix = &set.indexes[0];
    assert_eq!(ix.name, "IX_items_name");
    assert_eq!(ix.table, "items");
    assert!(!ix.clustered);
    assert!(!ix.unique);
    assert_eq!(ix.columns.len(), 1);
    assert_eq!(ix.columns[0].name, "name");
    assert_eq!(ix.columns[0].direction, "desc");
    assert_eq!(ix.include, vec!["id".to_string()]);
}

/// An unknown column type is an error naming the object and column, never a
/// fabricated definition.
#[tokio::test]
async fn unknown_catalog_type_is_error() {
    let fake = CatalogFake::new(vec![
        ("sys.types", vec![]),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        ("sys.indexes", vec![]),
        ("sys.columns", items_column_rows(Some("futuretype"))),
        ("sys.sql_modules", vec![]),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ]);
    let mut unsupported_catalog = fake;
    assert!(
        extract_descriptions(&mut unsupported_catalog)
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// Opt-in live gate: requires TSQL_TEST_DATABASE_URL and --features live-tests.
// ---------------------------------------------------------------------------

#[cfg(feature = "live-tests")]
mod live {
    use super::*;
    use tsql_util_tool_v2::backup::{BackupOptions, backup_database, plan_backup};
    use tsql_util_tool_v2::db::{SqlServerConfig, SqlServerSession, connect_sqlserver};

    fn live_config() -> SqlServerConfig {
        let Ok(url) = std::env::var("TSQL_TEST_DATABASE_URL") else {
            panic!("live-tests require TSQL_TEST_DATABASE_URL (disposable SQL Server 2017)");
        };
        SqlServerConfig::from_connection_string(&url).unwrap()
    }

    #[tokio::test]
    async fn live_extract_smoke() {
        let cfg = live_config();
        let mut session: SqlServerSession = connect_sqlserver(&cfg).await.unwrap();
        let set = extract_descriptions(&mut session).await.unwrap();
        // Meta must be a SQL Server 2017 (level 140) description.
        assert!(set.engine().is_ok());
    }

    /// The `backup --plan-only` estimate path against a real server: the
    /// plan covers exactly the tables the options select, and the
    /// `sys.dm_db_partition_stats` estimate of every table matches the
    /// row count the actual dump validates. Run against a DISPOSABLE
    /// database.
    #[tokio::test]
    async fn live_plan_backup_matches_the_dumped_manifest() {
        let cfg = live_config();
        // One session for the plan (catalog + estimates), `jobs` sessions
        // for the dump, exactly as the CLI opens them.
        let opts = BackupOptions {
            skip_data: false,
            table_prefix: String::new(),
            exclude_tables: Vec::new(),
            emit_sql: false,
            db_name: cfg.database.clone(),
            jobs: 2,
            chunk_rows: tsql_util_tool_v2::data::DEFAULT_CHUNK_ROWS,
            split_tables: false,
            from_db_snapshot: false,
        };
        let dest = std::env::temp_dir().join(format!("tsql-live-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);

        let mut plan_session: SqlServerSession = connect_sqlserver(&cfg).await.unwrap();
        let plan = plan_backup(&mut [plan_session], &opts).await.unwrap();
        assert!(!plan.tables.is_empty(), "the live database has tables");
        assert!(plan.fully_estimated(), "every table got a row estimate");

        let (mut sessions, _) = {
            let mut sessions = Vec::new();
            for _ in 0..opts.jobs {
                sessions.push(connect_sqlserver(&cfg).await.unwrap());
            }
            (sessions, ())
        };
        let manifest = backup_database(&mut sessions, &dest, &opts).await.unwrap();
        std::fs::remove_dir_all(&dest).ok();

        // Same tables, and each estimate equals the validated row count.
        let planned: Vec<&str> = plan.tables.iter().map(|t| t.table.as_str()).collect();
        let dumped: Vec<&str> = manifest.tables.iter().map(|t| t.table.as_str()).collect();
        assert_eq!(planned, dumped);
        for entry in &manifest.tables {
            let estimated = plan
                .tables
                .iter()
                .find(|t| t.table == entry.table)
                .expect("plan covers every dumped table")
                .rows
                .expect("estimate present");
            assert_eq!(
                estimated, entry.row_count,
                "estimate of {} must match the dump",
                entry.table
            );
        }
    }
}
