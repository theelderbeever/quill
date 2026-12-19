//! Execution integration tests for sqlite.
#[path = "support/execution.rs"]
mod execution;

use execution::{TestResult, failures, metrics, nulls, rows};
use quill_core::query::*;
use quill_providers::{Connect, sqlite::*};

#[tokio::test]
async fn sqlite_execution() -> TestResult {
    let pool = SqliteConnectionPool::connect(&SqliteSettings {
        databases: Vec::new(),
        path: SqliteDatabase::Memory,
        busy_timeout_ms: 5000,
        params: Default::default(),
    })
    .await?;
    let request = QueryRequest::new(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<2500) SELECT CAST(42 AS INTEGER) AS bound FROM n",
    );
    rows(&pool, request, 2500).await?;
    rows(&pool, QueryRequest::new("SELECT 42 WHERE false"), 0).await?;
    nulls(&pool, "SELECT CAST(NULL AS INTEGER)").await?;
    let (_, measured) = metrics(&pool, QueryRequest::new("SELECT 42")).await?;
    assert_eq!(measured.client.delivered_rows, 1);
    assert_eq!(measured.server, None);
    failures(&pool, "SELECT missing_execution_column", "SELECT 42").await
}

#[tokio::test]
async fn sqlite_bindings_scripts_and_empty_columns() -> TestResult {
    use quill_core::value::Value;
    use quill_providers::ConnectionPool;
    let pool = SqliteConnectionPool::connect(&SqliteSettings {
        path: SqliteDatabase::Memory,
        databases: Vec::new(),
        busy_timeout_ms: 5000,
        params: Default::default(),
    })
    .await?;
    assert!(pool.capabilities().positional_parameters);
    let mut request = QueryRequest::new("SELECT ? AS bound");
    request
        .bindings
        .positional
        .push(ParameterInput::new(Some("integer"), Some("42")));
    rows(&pool, request, 1).await?;
    let empty =
        execution::single(&pool, "SELECT CAST(NULL AS INTEGER) AS value WHERE false").await?;
    assert_eq!(empty.columns.ok_or("empty results keep columns")?.len(), 1);
    let sets = execution::collect(
        &pool,
        QueryRequest::new(
            "CREATE TABLE t (id INTEGER, label TEXT, data BLOB); \
             INSERT INTO t VALUES (1, 'a', x'ff00'), (2, NULL, NULL); \
             SELECT * FROM t ORDER BY id",
        ),
    )
    .await?;
    assert_eq!(sets.len(), 3);
    assert_eq!(sets[1].affected_rows, Some(2));
    assert_eq!(
        sets[2].rows[0].to_vec(),
        [
            Value::Int(1),
            Value::Text("a".into()),
            Value::Bytes(vec![0xff, 0])
        ]
    );
    assert_eq!(sets[2].rows[1][1], Value::Null);
    Ok(())
}

async fn memory() -> Result<SqliteConnectionPool, quill_core::error::Error> {
    SqliteConnectionPool::connect(&SqliteSettings {
        path: SqliteDatabase::Memory,
        databases: Vec::new(),
        busy_timeout_ms: 5000,
        params: Default::default(),
    })
    .await
}

#[tokio::test]
async fn sqlite_binds_by_affinity_from_text() -> TestResult {
    use execution::{bound, param};
    use quill_core::value::Value;
    let pool = memory().await?;
    let request = bound(
        "SELECT typeof(?), typeof(?), typeof(?), ?, typeof(?), ?",
        vec![
            param("INTEGER", Some("42")),
            param("real", Some("1.5")),
            param("blob", Some(r"\xff00")),
            param("boolean", Some("true")),
            ParameterInput::new(None, Some("2026-01-02")),
            param("bigint", None),
        ],
    );
    let set = execution::collect(&pool, request).await?;
    assert_eq!(
        set[0].rows[0].to_vec(),
        [
            Value::Text("integer".into()),
            Value::Text("real".into()),
            Value::Text("blob".into()),
            Value::Int(1),
            Value::Text("text".into()),
            Value::Null,
        ]
    );
    let invalid = execution::outcome(&pool, bound("SELECT ?", vec![param("int", Some("x"))]));
    assert!(matches!(
        invalid.await,
        Err(quill_core::error::Error::Parameter { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn sqlite_describes_counts_and_reports_mismatches() -> TestResult {
    use execution::{bound, outcome, param};
    use quill_providers::ConnectionPool;
    let pool = memory().await?;
    let specs = pool.describe_parameters("SELECT ?, :name, ?3").await?;
    assert_eq!(specs.len(), 3);
    assert_eq!(specs[2].key, ParameterKey::nth(2));
    assert!(specs.iter().all(|s| s.native_type.is_none()));
    // sqlx prepares SQLite scripts without complaint, so closing the
    // parameter window gives no early warning for them.
    assert!(pool.describe_parameters("SELECT 1; SELECT 2").await.is_ok());
    let one = || param("int", Some("1"));
    // Recorded driver behavior: SQLite leaves unbound parameters NULL, sqlx
    // ignores surplus values, and bound scripts run.
    outcome(&pool, bound("SELECT ?, ?", vec![one()])).await?;
    outcome(&pool, bound("SELECT ?", vec![one(), one()])).await?;
    outcome(&pool, bound("SELECT ?; SELECT ?", vec![one(), one()])).await?;
    Ok(())
}
