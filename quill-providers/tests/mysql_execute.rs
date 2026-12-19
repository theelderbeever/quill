//! Execution integration tests for mysql.
#[path = "support/execution.rs"]
mod execution;

use execution::{
    TestResult, bound, driver_error, failures, metrics, nulls, outcome, param, rows, tls,
};
use quill_core::query::*;
use quill_providers::{Connect, mysql::*};
use serde_secret::SecretSource;

async fn pool() -> quill_core::error::Result<MysqlConnectionPool> {
    MysqlConnectionPool::connect(&MysqlSettings {
        host: "localhost".into(),
        port: 3306,
        database: "quill_test".into(),
        user: "quill".into(),
        password: Some(SecretSource::Literal("password".into())),
        tls: tls(),
        params: Default::default(),
    })
    .await
}

#[tokio::test]
#[ignore = "requires Docker Compose MySQL"]
async fn mysql_execution() -> TestResult {
    let pool = pool().await?;
    let request = QueryRequest::new(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<50) SELECT CAST(42 AS SIGNED) AS bound FROM n a CROSS JOIN n b",
    );
    rows(&pool, request, 2500).await?;
    nulls(&pool, "SELECT CAST(NULL AS SIGNED)").await?;
    let (_, measured) = metrics(&pool, QueryRequest::new("SELECT CAST(42 AS SIGNED)")).await?;
    assert_eq!(measured.client.delivered_rows, 1);
    assert_eq!(measured.server, None);
    rows(
        &pool,
        QueryRequest::new("SELECT CAST(42 AS SIGNED) WHERE false"),
        0,
    )
    .await?;
    failures(
        &pool,
        "SELECT missing_execution_column",
        "SELECT CAST(42 AS SIGNED)",
    )
    .await
}

#[tokio::test]
#[ignore = "requires Docker Compose MySQL"]
async fn mysql_binds_from_text_and_describes_counts() -> TestResult {
    use quill_core::value::Value;
    use quill_providers::ConnectionPool;
    let pool = pool().await?;
    let request = bound(
        "SELECT ? + 1, ?, HEX(?), ?, ? IS NULL",
        vec![
            param("bigint", Some("41")),
            param("decimal", Some("1.50")),
            param("varbinary", Some(r"\xabcd")),
            param("date", Some("2026-01-02")),
            param("int", None),
        ],
    );
    let set = execution::collect(&pool, request).await?;
    assert_eq!(set[0].rows[0][0], Value::Int(42));
    assert_eq!(set[0].rows[0][2], Value::Text("ABCD".into()));
    assert_eq!(set[0].rows[0][4], Value::Int(1));
    let specs = pool.describe_parameters("SELECT ?, ?").await?;
    assert_eq!(specs.len(), 2);
    assert!(
        pool.describe_parameters("SELECT 1; SELECT 2")
            .await
            .is_err()
    );
    let one = || param("int", Some("1"));
    driver_error(outcome(&pool, bound("SELECT ?, ?", vec![one()])).await)?;
    driver_error(outcome(&pool, bound("SELECT ?", vec![one(), one()])).await)
}
