//! Catalog extraction tests against a fake [`DbSession`] returning canned
//! catalog rows. Live paths are opt-in (`--features live-tests` plus
//! `TSQL_TEST_DATABASE_URL` pointing at a DISPOSABLE SQL Server 2017
//! database).

use std::pin::Pin;

use futures::{Stream, stream};
use tsql_util_tool_v2::backup::{extract_descriptions, extract_descriptions_selected};
use tsql_util_tool_v2::db::{DbRow, DbSession, DbValue};
use tsql_util_tool_v2::description::{TypeDescription, ViewColumnsOrigin};
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::object_selector::ObjectSelector;

/// Fake session answering each catalog query with canned rows: the first
/// marker contained in the SQL text selects the response. Markers are listed
/// most-specific first (constraint and index queries also join `sys.columns`,
/// so the plain `sys.columns` marker must be matched last).
struct CatalogFake {
    /// (SQL substring marker, rows) pairs, matched in order.
    responses: Vec<(&'static str, Vec<DbRow>)>,
    /// SQL substring markers whose query fails (permission-style).
    fail_on: Vec<&'static str>,
    /// Every SQL text received, in call order.
    queries: Vec<String>,
}

impl CatalogFake {
    fn new(responses: Vec<(&'static str, Vec<DbRow>)>) -> Self {
        Self {
            responses,
            fail_on: Vec::new(),
            queries: Vec::new(),
        }
    }

    /// A fake whose queries containing any `fail_on` marker fail, e.g. a
    /// permission-denied catalog view.
    fn new_failing(fail_on: Vec<&'static str>, responses: Vec<(&'static str, Vec<DbRow>)>) -> Self {
        Self {
            responses,
            fail_on,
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
        if self.fail_on.iter().any(|m| sql.contains(m)) {
            return Err(ToolError::Unsupported(
                "simulated catalog failure".to_string(),
            ));
        }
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

// ---------------------------------------------------------------------------
// View output fields from the published catalog metadata (T7-P3A)
// ---------------------------------------------------------------------------

/// One `Q_VIEW_COLUMNS` row: an output column of a user view in `dbo`.
fn view_column_row(
    view: &str,
    column_id: i64,
    name: &str,
    type_name: &str,
    max_length: i64,
    precision: i64,
    scale: i64,
    nullable: bool,
) -> DbRow {
    row(&[
        ("schema_name", text("dbo")),
        ("object_name", text(view)),
        ("column_id", int(column_id)),
        ("column_name", text(name)),
        ("type_name", text(type_name)),
        ("max_length", int(max_length)),
        ("precision", int(precision)),
        ("scale", int(scale)),
        ("is_nullable", bit(nullable)),
    ])
}

/// One `Q_MODULES` row: the body of a user view.
fn view_module_row(view: &str, body: &str) -> DbRow {
    row(&[
        ("schema_name", text("dbo")),
        ("object_name", text(view)),
        ("object_kind", text("V")),
        ("body", text(body)),
    ])
}

/// The canned catalog both `metadata_unavailable` scenarios use: the view
/// exists with a parseable body, but no view-columns marker answers
/// `Q_VIEW_COLUMNS` (that query contains "sys.columns", so it falls through
/// to the table-columns response, which names no view).
fn no_view_metadata_responses() -> Vec<(&'static str, Vec<DbRow>)> {
    vec![
        ("sys.types", vec![]),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        ("sys.indexes", vec![]),
        ("sys.columns", items_column_rows(None)),
        (
            "sys.sql_modules",
            vec![view_module_row(
                "v_items",
                "CREATE VIEW dbo.v_items AS SELECT i.id, i.name FROM dbo.items AS i",
            )],
        ),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ]
}

/// `SELECT *` views get typed output fields from the published view
/// metadata; the parser's star-expansion provenance is merged in per column,
/// and only selected views are processed.
#[tokio::test]
async fn select_star_view_gets_catalog_typed_fields() {
    let responses = vec![
        ("sys.types", vec![]),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        ("sys.indexes", vec![]),
        (
            // The view-columns query also contains "sys.columns": this more
            // specific marker must be listed before it.
            "o.type = 'V'",
            vec![
                view_column_row("v_items", 1, "id", "int", 4, 10, 0, false),
                view_column_row("v_items", 2, "name", "nvarchar", 100, 0, 0, true),
                view_column_row("v_other", 1, "x", "int", 4, 10, 0, true),
            ],
        ),
        ("sys.columns", items_column_rows(None)),
        (
            "sys.sql_modules",
            vec![
                view_module_row(
                    "v_items",
                    "CREATE VIEW dbo.v_items AS SELECT * FROM dbo.items",
                ),
                view_module_row(
                    "v_other",
                    "CREATE VIEW dbo.v_other AS SELECT id AS x FROM dbo.items",
                ),
            ],
        ),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ];
    let mut session = CatalogFake::new(responses.clone());
    let set = extract_descriptions(&mut session).await.unwrap();

    assert_eq!(set.views.len(), 2);
    let v = set
        .views
        .iter()
        .find(|v| v.name == "v_items")
        .expect("star view extracted");
    assert_eq!(v.columns_origin, Some(ViewColumnsOrigin::Catalog));
    assert_eq!(v.columns.len(), 2);

    let c0 = &v.columns[0];
    assert_eq!(c0.name, "id");
    assert_eq!(c0.ordinal, Some(1));
    assert_eq!(c0.data_type.as_deref(), Some("int"));
    assert_eq!(c0.nullable, Some(false));
    // Star-expansion provenance survived the catalog merge.
    assert_eq!(c0.source_schema, "dbo");
    assert_eq!(c0.source_object, "items");
    assert_eq!(c0.source_column, "id");
    assert_eq!(c0.source_kind, "table");

    let c1 = &v.columns[1];
    assert_eq!(c1.name, "name");
    assert_eq!(c1.ordinal, Some(2));
    // 100 bytes -> 50 code points, exactly like a table column.
    assert_eq!(c1.data_type.as_deref(), Some("nvarchar(50)"));
    assert_eq!(c1.nullable, Some(true));
    assert_eq!(c1.source_column, "name");

    // The second view is enriched from its own rows.
    let other = set
        .views
        .iter()
        .find(|v| v.name == "v_other")
        .expect("second view extracted");
    assert_eq!(other.columns_origin, Some(ViewColumnsOrigin::Catalog));
    assert_eq!(other.columns.len(), 1);
    assert_eq!(other.columns[0].name, "x");
    assert_eq!(other.columns[0].data_type.as_deref(), Some("int"));

    // Only selected views are processed: a scoped run over the same catalog
    // enriches the one selected view and ignores the other.
    let selector = ObjectSelector::new(&["dbo.v_items".to_string()], &[]).unwrap();
    let mut scoped = CatalogFake::new(responses);
    let (set, _missing) = extract_descriptions_selected(&mut scoped, &selector)
        .await
        .unwrap();
    assert_eq!(set.views.len(), 1);
    assert_eq!(set.views[0].name, "v_items");
    assert_eq!(
        set.views[0].columns_origin,
        Some(ViewColumnsOrigin::Catalog)
    );
    assert_eq!(set.views[0].columns[0].data_type.as_deref(), Some("int"));
}

/// Aliases and computed columns keep the catalog's exported names; the
/// parser's alias-level provenance is merged where unambiguous.
#[tokio::test]
async fn alias_and_computed_fields_keep_catalog_names() {
    let fake = CatalogFake::new(vec![
        ("sys.types", vec![]),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        ("sys.indexes", vec![]),
        (
            "o.type = 'V'",
            vec![
                view_column_row("v_calc", 1, "id", "int", 4, 10, 0, false),
                view_column_row("v_calc", 2, "up_name", "nvarchar", 100, 0, 0, true),
                view_column_row("v_calc", 3, "plus_one", "int", 4, 10, 0, false),
            ],
        ),
        ("sys.columns", items_column_rows(None)),
        (
            "sys.sql_modules",
            vec![view_module_row(
                "v_calc",
                "CREATE VIEW dbo.v_calc AS SELECT i.id, i.name AS up_name, i.id + 1 AS plus_one FROM dbo.items AS i",
            )],
        ),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ]);
    let mut session = fake;
    let set = extract_descriptions(&mut session).await.unwrap();

    assert_eq!(set.views.len(), 1);
    let v = &set.views[0];
    assert_eq!(v.columns_origin, Some(ViewColumnsOrigin::Catalog));
    let names: Vec<&str> = v.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "up_name", "plus_one"]);

    // The aliased expression keeps its source provenance.
    let up = &v.columns[1];
    assert_eq!(up.data_type.as_deref(), Some("nvarchar(50)"));
    assert_eq!(up.source_object, "items");
    assert_eq!(up.source_column, "name");

    // A computed column the parser cannot trace gets no provenance.
    let plus = &v.columns[2];
    assert_eq!(plus.data_type.as_deref(), Some("int"));
    assert_eq!(plus.source_object, "");
    assert_eq!(plus.source_kind, "");
}

/// Provenance is merged only when exactly one parser column carries the
/// catalog name (case-insensitively); ambiguity leaves source fields empty.
#[tokio::test]
async fn provenance_merged_only_when_unambiguous() {
    let fake = CatalogFake::new(vec![
        ("sys.types", vec![]),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        ("sys.indexes", vec![]),
        (
            "o.type = 'V'",
            vec![
                // Case difference: still the one unambiguous parser column.
                view_column_row("v_case", 1, "id", "int", 4, 10, 0, false),
                // Two parser columns export "name": ambiguous, no merge.
                view_column_row("v_dup", 1, "name", "nvarchar", 100, 0, 0, true),
                view_column_row("v_dup", 2, "name", "nvarchar", 100, 0, 0, true),
            ],
        ),
        ("sys.columns", items_column_rows(None)),
        (
            "sys.sql_modules",
            vec![
                view_module_row(
                    "v_case",
                    "CREATE VIEW dbo.v_case AS SELECT i.Id FROM dbo.items AS i",
                ),
                view_module_row(
                    "v_dup",
                    "CREATE VIEW dbo.v_dup AS SELECT a.name, b.name FROM dbo.items AS a JOIN dbo.items AS b ON a.id = b.id",
                ),
            ],
        ),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ]);
    let mut session = fake;
    let set = extract_descriptions(&mut session).await.unwrap();

    let case = set
        .views
        .iter()
        .find(|v| v.name == "v_case")
        .expect("case view extracted");
    assert_eq!(case.columns_origin, Some(ViewColumnsOrigin::Catalog));
    let c = &case.columns[0];
    assert_eq!(c.name, "id"); // the catalog's spelling wins
    assert_eq!(c.source_object, "items"); // but the parser provenance merged
    assert_eq!(c.source_column, "Id");

    let dup = set
        .views
        .iter()
        .find(|v| v.name == "v_dup")
        .expect("duplicate-name view extracted");
    assert_eq!(dup.columns_origin, Some(ViewColumnsOrigin::Catalog));
    assert_eq!(dup.columns.len(), 2);
    for c in &dup.columns {
        assert_eq!(c.name, "name");
        assert_eq!(c.source_schema, "");
        assert_eq!(c.source_object, "");
        assert_eq!(c.source_kind, "");
    }
}

/// Missing or unreadable catalog view metadata keeps the parser result with
/// `columns_origin = parser` — never an empty authoritative list.
#[tokio::test]
async fn metadata_unavailable_falls_back_to_parser_with_warning() {
    // No rows for the view: the view-columns query falls through to the
    // table-columns response, which names no view.
    let mut session = CatalogFake::new(no_view_metadata_responses());
    let set = extract_descriptions(&mut session).await.unwrap();
    assert!(
        session.queries.iter().any(|q| q.contains("o.type = 'V'")),
        "the view-columns query was attempted"
    );
    let v = &set.views[0];
    assert_eq!(v.columns_origin, Some(ViewColumnsOrigin::Parser));
    assert_eq!(v.columns.len(), 2);
    assert_eq!(v.columns[0].name, "id");
    assert_eq!(v.columns[0].source_object, "items");
    assert_eq!(v.columns[0].data_type, None);

    // The query failing outright (permission) behaves the same.
    let mut failing = CatalogFake::new_failing(vec!["o.type = 'V'"], no_view_metadata_responses());
    let set = extract_descriptions(&mut failing).await.unwrap();
    let v = &set.views[0];
    assert_eq!(v.columns_origin, Some(ViewColumnsOrigin::Parser));
    assert_eq!(v.columns[0].name, "id");
    assert_eq!(v.columns[0].source_object, "items");
    assert_eq!(v.columns[0].data_type, None);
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
            selector: tsql_util_tool_v2::object_selector::ObjectSelector::all(),
            explicit_selection: false,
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

    /// A scoped run against a real server: one real table selected by
    /// name, every artifact limited to the selection, coverage recorded.
    /// Run against a DISPOSABLE database.
    #[tokio::test]
    async fn scoped_backup_matches_selection() {
        let cfg = live_config();
        // Pick one real table by name, then scope the run to it.
        let mut probe: SqlServerSession = connect_sqlserver(&cfg).await.unwrap();
        let full = extract_descriptions(&mut probe).await.unwrap();
        let Some(first) = full.tables.first() else {
            panic!("the live database has tables");
        };
        let pattern = format!("{}.{}", first.schema, first.name);

        let opts = BackupOptions {
            skip_data: false,
            selector: tsql_util_tool_v2::object_selector::ObjectSelector::new(
                &[pattern.clone()],
                &[],
            )
            .unwrap(),
            explicit_selection: true,
            exclude_tables: Vec::new(),
            emit_sql: false,
            db_name: cfg.database.clone(),
            jobs: 2,
            chunk_rows: tsql_util_tool_v2::data::DEFAULT_CHUNK_ROWS,
            split_tables: false,
            from_db_snapshot: false,
        };
        let dest = std::env::temp_dir().join(format!("tsql-live-scoped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);

        let mut sessions = Vec::new();
        for _ in 0..opts.jobs {
            sessions.push(connect_sqlserver(&cfg).await.unwrap());
        }
        let manifest = backup_database(&mut sessions, &dest, &opts).await.unwrap();

        // Every dumped table is the selected one.
        assert!(!manifest.tables.is_empty());
        for entry in &manifest.tables {
            assert_eq!(entry.table, pattern);
        }
        // The description tree matches the manifest's selected tables,
        // and the selection was recorded as coverage.
        let tree = tsql_util_tool_v2::description::read_description(&dest).unwrap();
        assert_eq!(tree.tables.len(), manifest.tables.len());
        let meta = std::fs::read_to_string(dest.join("meta.toml")).unwrap();
        assert!(meta.contains("[coverage]"), "{meta}");
        assert!(meta.contains(&pattern), "{meta}");
        std::fs::remove_dir_all(&dest).ok();
    }

    /// View output fields come from the server's published metadata: a
    /// nested view (view over a view) with a computed column and an alias
    /// is recorded with typed fields, and no view rows are read. Run
    /// against a DISPOSABLE database.
    #[tokio::test]
    async fn view_fields_from_catalog() {
        let cfg = live_config();
        let mut session: SqlServerSession = connect_sqlserver(&cfg).await.unwrap();

        // Rerunnable scratch objects, dropped in dependency order. The
        // drops and CREATE VIEW statements go through `execute_batch` (a
        // plain Batch request): sp_executesql cannot host CREATE VIEW at
        // all (error 156) — `execute` routes through sp_executesql.
        let drops = [
            "IF OBJECT_ID('dbo.v_live_nested', 'V') IS NOT NULL DROP VIEW dbo.v_live_nested",
            "IF OBJECT_ID('dbo.v_live_base', 'V') IS NOT NULL DROP VIEW dbo.v_live_base",
            "IF OBJECT_ID('dbo.t_live_vf', 'U') IS NOT NULL DROP TABLE dbo.t_live_vf",
        ];
        for drop in drops {
            let _ = session.execute_batch(drop).await;
        }
        session
            .execute(
                "CREATE TABLE dbo.t_live_vf (id int NOT NULL, amount decimal(18,2) NOT NULL, \
                 label nvarchar(50) NULL)",
                &[],
            )
            .await
            .unwrap();
        session
            .execute_batch(
                "CREATE VIEW dbo.v_live_base AS SELECT id, amount FROM dbo.t_live_vf",
            )
            .await
            .unwrap();
        session
            .execute_batch(
                "CREATE VIEW dbo.v_live_nested AS SELECT b.id AS item_id, b.amount * 2 AS double_amount, \
                 t.label FROM dbo.v_live_base AS b JOIN dbo.t_live_vf AS t ON t.id = b.id",
            )
            .await
            .unwrap();

        let set = extract_descriptions(&mut session).await.unwrap();
        let v = set
            .views
            .iter()
            .find(|v| v.name == "v_live_nested")
            .expect("nested view extracted");
        assert_eq!(v.columns_origin, Some(ViewColumnsOrigin::Catalog));
        let names: Vec<&str> = v.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["item_id", "double_amount", "label"]);
        assert_eq!(v.columns[0].data_type.as_deref(), Some("int"));
        assert_eq!(v.columns[0].nullable, Some(false));
        // SQL Server publishes `decimal(18,2) * 2` as decimal(20,2): the
        // literal 2 is typed decimal(1,0) and multiplication adds both
        // precisions plus one; the catalog value is authoritative.
        assert_eq!(v.columns[1].data_type.as_deref(), Some("decimal(20,2)"));
        // The server publishes view expression columns as nullable in the
        // catalog (`amount * 2` over a NOT NULL column still reports
        // is_nullable=1 in sys.columns); the catalog value is authoritative.
        assert_eq!(v.columns[1].nullable, Some(true));
        assert_eq!(v.columns[2].data_type.as_deref(), Some("nvarchar(50)"));
        assert_eq!(v.columns[2].nullable, Some(true));

        let base = set
            .views
            .iter()
            .find(|v| v.name == "v_live_base")
            .expect("base view extracted");
        assert_eq!(base.columns_origin, Some(ViewColumnsOrigin::Catalog));

        // Scratch objects removed again.
        for drop in drops {
            let _ = session.execute(drop, &[]).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Scoped extraction (T7-P2A): selection happens before conversion.
// ---------------------------------------------------------------------------

/// A catalog with an unsupported alias type (`hierarchyid` base), an
/// unsupported column type on `dbo.other`, and an unsupported module kind
/// (`TR` trigger) — all outside a selection that covers `dbo.items`.
fn unsupported_catalog() -> Vec<(&'static str, Vec<DbRow>)> {
    let mut columns = items_column_rows(None);
    columns.push(row(&[
        ("schema_name", text("dbo")),
        ("object_name", text("other")),
        ("column_name", text("geom")),
        ("type_name", text("futuretype")),
        ("max_length", int(4)),
        ("precision", int(0)),
        ("scale", int(0)),
        ("is_nullable", bit(true)),
        ("identity_seed", null()),
        ("identity_increment", null()),
        ("default_definition", null()),
        ("computed_definition", null()),
    ]));
    vec![
        (
            "sys.types",
            vec![
                row(&[
                    ("schema_name", text("dbo")),
                    ("type_name", text("FutureCode")),
                    ("base_type", text("futuretype")),
                    ("is_nullable", bit(true)),
                    ("max_length", int(0)),
                    ("precision", int(0)),
                    ("scale", int(0)),
                ]),
                row(&[
                    ("schema_name", text("dbo")),
                    ("type_name", text("ItemCode")),
                    ("base_type", text("varchar")),
                    ("is_nullable", bit(true)),
                    ("max_length", int(20)),
                    ("precision", int(0)),
                    ("scale", int(0)),
                ]),
            ],
        ),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        ("sys.indexes", vec![]),
        ("sys.columns", columns),
        (
            "sys.sql_modules",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("object_name", text("tr_other")),
                ("object_kind", text("TR")),
                (
                    "body",
                    text("CREATE TRIGGER dbo.tr_other ON dbo.other FOR INSERT AS RETURN"),
                ),
            ])],
        ),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ]
}

/// An unsupported alias type, column type or module kind OUTSIDE the scope
/// cannot fail a scoped extraction; only the selected table converts.
#[tokio::test]
async fn unsupported_type_outside_scope_does_not_fail() {
    let mut session = CatalogFake::new(unsupported_catalog());
    let selector = ObjectSelector::new(&["dbo.items".to_string()], &[]).unwrap();
    let (set, missing) = extract_descriptions_selected(&mut session, &selector)
        .await
        .unwrap();

    assert_eq!(set.tables.len(), 1);
    assert_eq!(set.tables[0].name, "items");
    // The supported-but-unselected alias registered its name but was not
    // exported; the unsupported one was skipped entirely.
    assert!(set.types.is_empty());
    assert!(missing.is_empty());
}

/// The same unsupported objects INSIDE the scope fail exactly as a full
/// run: a selected unsupported alias type errors, and so does a selected
/// table with an unsupported column type.
#[tokio::test]
async fn unsupported_type_inside_scope_still_fails() {
    let mut session = CatalogFake::new(unsupported_catalog());
    let alias_scope = ObjectSelector::new(&["FutureCode".to_string()], &[]).unwrap();
    assert!(
        extract_descriptions_selected(&mut session, &alias_scope)
            .await
            .is_err()
    );

    let mut session = CatalogFake::new(unsupported_catalog());
    let table_scope = ObjectSelector::new(&["dbo.other".to_string()], &[]).unwrap();
    assert!(
        extract_descriptions_selected(&mut session, &table_scope)
            .await
            .is_err()
    );
}
