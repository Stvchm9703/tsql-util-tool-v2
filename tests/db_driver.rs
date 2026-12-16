//! Driver proof tests for the transactional [`DbSession`] layer.
//!
//! Offline paths run against the `FakeSession` test double; live paths are
//! opt-in (`--features live-tests` plus `TSQL_TEST_DATABASE_URL` pointing at
//! a DISPOSABLE SQL Server 2017 database).

mod common;

use common::FakeSession;
use tsql_util_tool_v2::db::{DbSession, DbValue};
use tsql_util_tool_v2::error::ToolError;

#[tokio::test]
async fn rollback_does_not_commit_insert() {
    let mut s = FakeSession::new();
    s.begin().await.unwrap();
    let inserted = s
        .execute(
            "INSERT INTO people (name) VALUES (@P1)",
            &[DbValue::Text("x".to_string())],
        )
        .await
        .unwrap();
    assert_eq!(inserted, 1);
    s.rollback().await.unwrap();

    // rolled-back state: nothing pending, nothing committed
    assert_eq!(s.pending_writes, 0);
    assert_eq!(s.committed_writes, 0);

    let rows = s
        .query("SELECT COUNT(*) AS cnt FROM people", &[])
        .await
        .unwrap();
    let count = match &rows[0].values[0] {
        DbValue::I64(n) => *n,
        other => panic!("expected integer count, got {other:?}"),
    };
    assert_eq!(count, 0, "rows_after_rollback must be 0");
}

#[tokio::test]
async fn rejects_wrong_server_compatibility() {
    let mut s = FakeSession::new();
    s.compat_level = 100; // server below the required 140

    let result = s
        .execute("INSERT INTO people (id) VALUES (@P1)", &[DbValue::I64(1)])
        .await;
    match result {
        Err(ToolError::EngineMismatch(_)) => {}
        Err(other) => panic!("expected EngineMismatch, got {other:?}"),
        Ok(_) => panic!("write must be rejected on a low-compatibility server"),
    }
    // reads are still allowed on a low-compatibility server
    s.query("SELECT COUNT(*) FROM people", &[]).await.unwrap();
}

#[tokio::test]
async fn bound_quote_is_data() {
    let mut s = FakeSession::new();
    let sql = "INSERT INTO people (name) VALUES (@P1)";
    let value = DbValue::Text("O'Brien".to_string());
    s.execute(sql, std::slice::from_ref(&value)).await.unwrap();

    let (recorded_sql, recorded_params) = &s.calls[0];
    assert_eq!(recorded_sql, sql, "SQL text must be unchanged");
    assert!(
        !recorded_sql.contains("O'Brien"),
        "value must never be concatenated into SQL"
    );
    assert!(
        recorded_params.contains(&value),
        "value must travel as a bound parameter"
    );
}

#[cfg(feature = "live-tests")]
fn live_config() -> Result<tsql_util_tool_v2::db::SqlServerConfig, String> {
    let url = std::env::var("TSQL_TEST_DATABASE_URL")
        .map_err(|_| "TSQL_TEST_DATABASE_URL not set; skipping live test".to_string())?;
    tsql_util_tool_v2::db::SqlServerConfig::from_connection_string(&url)
        .map_err(|e| format!("invalid TSQL_TEST_DATABASE_URL: {e}"))
}

#[cfg(feature = "live-tests")]
#[tokio::test]
async fn live_rollback_does_not_commit_insert() {
    use tsql_util_tool_v2::db::connect_sqlserver;
    let Ok(cfg) = live_config() else {
        eprintln!("TSQL_TEST_DATABASE_URL not set; skipping live test");
        return;
    };
    let mut s = connect_sqlserver(&cfg).await.expect("connect_sqlserver");
    s.execute(
        "IF OBJECT_ID('dbo.tsql_t2p1a') IS NOT NULL DROP TABLE dbo.tsql_t2p1a",
        &[],
    )
    .await
    .expect("cleanup");
    s.execute(
        "CREATE TABLE dbo.tsql_t2p1a (id INT NOT NULL, name NVARCHAR(64) NULL)",
        &[],
    )
    .await
    .expect("create table");
    s.begin().await.expect("begin");
    s.execute(
        "INSERT INTO dbo.tsql_t2p1a (id, name) VALUES (@P1, @P2)",
        &[DbValue::I64(1), DbValue::Text("O'Brien".to_string())],
    )
    .await
    .expect("insert");
    s.rollback().await.expect("rollback");

    let rows = s
        .query("SELECT COUNT_BIG(*) AS cnt FROM dbo.tsql_t2p1a", &[])
        .await
        .expect("count");
    let rows_after_rollback = match rows.first().and_then(|r| r.get("cnt")) {
        Some(DbValue::I64(n)) => *n,
        other => panic!("expected integer count, got {other:?}"),
    };
    assert_eq!(rows_after_rollback, 0);
}

#[cfg(feature = "live-tests")]
#[tokio::test]
async fn live_bound_quote_is_data() {
    use tsql_util_tool_v2::db::connect_sqlserver;
    let Ok(cfg) = live_config() else {
        eprintln!("TSQL_TEST_DATABASE_URL not set; skipping live test");
        return;
    };
    let mut s = connect_sqlserver(&cfg).await.expect("connect_sqlserver");
    s.execute(
        "IF OBJECT_ID('dbo.tsql_t2p1b') IS NOT NULL DROP TABLE dbo.tsql_t2p1b",
        &[],
    )
    .await
    .expect("cleanup");
    s.execute(
        "CREATE TABLE dbo.tsql_t2p1b (id INT NOT NULL, name NVARCHAR(64) NULL)",
        &[],
    )
    .await
    .expect("create table");
    s.begin().await.expect("begin");
    s.execute(
        "INSERT INTO dbo.tsql_t2p1b (id, name) VALUES (@P1, @P2)",
        &[DbValue::I64(1), DbValue::Text("O'Brien".to_string())],
    )
    .await
    .expect("insert");
    s.commit().await.expect("commit");

    let rows = s
        .query(
            "SELECT name FROM dbo.tsql_t2p1b WHERE id = @P1",
            &[DbValue::I64(1)],
        )
        .await
        .expect("select");
    match rows.first().and_then(|r| r.get("name")) {
        Some(DbValue::Text(name)) => assert_eq!(name, "O'Brien"),
        other => panic!("expected one row with the bound name, got {other:?}"),
    }
}
