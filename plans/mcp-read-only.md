# Read-only enforcement for `quill-mcp`

Status: draft

## Goal

`quill-mcp` must not be able to mutate data or schema: no `INSERT`, `UPDATE`,
`DELETE`, `MERGE`, `TRUNCATE`, DDL, `GRANT`, `COPY FROM`, procedure calls with side
effects, and so on. Read queries, including read-only CTEs, must keep working.

## Non-goals

- Classifying SQL with a parser as the security boundary. A parser can be added
  later for friendlier errors (see "Optional pre-check").
- Protecting against an MCP client that has direct database credentials. The
  boundary covers only connections quill builds.

## Threat model: what a read-only check must catch

Each of these looks like a read but can mutate data or escape the check:

- Data-modifying CTEs (Postgres): `WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d`
- Volatile user functions that write: `SELECT my_fn()`
- New connections that get around session state: `dblink_exec`, `postgres_fdw`
- Admin functions: `pg_terminate_backend`, `pg_cancel_backend`, `pg_advisory_lock`
- Multiple statements: `COMMIT; SET default_transaction_read_only = off; DELETE ...`
- `COPY ... TO PROGRAM`, `CALL`, `DO`
- Resource exhaustion: `pg_sleep`, cartesian joins, unbounded result sets

## Enforcement layers

1. **Database role (operator-owned, strongest).** Document how to set up a
   read-only role for each engine. quill does not enforce this, but it is the
   only layer that SQL text cannot get around.
2. **Driver-enforced read-only session (quill-owned).** Each driver uses a mechanism
   that the engine itself enforces. This plan is mostly about this layer.
3. **Optional parser pre-check (UX only).** Reject non-query statements early with
   a clear message. Never relied on for safety.

## Design

### `ReadOnlyPool` newtype in `quill-providers`

The read-only guarantee is established once, when the pool is constructed, and
carried in the type afterwards. `quill-mcp` accepts only `ReadOnlyPool`, never
`Arc<dyn ConnectionPool>`.

```rust
/// A pool whose driver enforces read-only sessions at the engine level.
/// Constructed only through [`ConnectReadOnly`].
pub struct ReadOnlyPool(Arc<dyn ConnectionPool>);

pub trait ConnectReadOnly: Connect {
    fn connect_read_only(
        settings: &Self::Settings,
    ) -> impl Future<Output = Result<ReadOnlyPool>> + Send;
}
```

- Drivers implement `ConnectReadOnly` only when they have a real engine-level
  mechanism. A driver without one cannot be given to MCP.
- A read-only pool is always a **separate** pool from the TUI's read-write pool.
  Connections are never shared across modes.
- `ReadOnlyPool` exposes only `execute` and the metadata methods it forwards.

Open: should the read-only state live inside each driver's pool struct (an
`AccessMode` field consulted in `start`) with `ReadOnlyPool` as the type-level
proof, or should each driver have a distinct read-only pool type? The first
option has less duplication; the second makes it impossible to call the wrong
`start` path.

### Multi-statement execution must be disabled in read-only mode

Today Postgres, MySQL and SQLite run unbound SQL through `sqlx::raw_sql`
(`quill-providers/src/postgres/mod.rs:146`, `mysql/mod.rs:248`,
`sqlite/mod.rs:214`). `raw_sql` uses the simple protocol, which accepts multiple
statements, so `COMMIT; ...` could end the read-only transaction. In read-only
mode, always use the prepared path (`sqlx::query(sql)`, even with no bindings).
The extended protocol accepts exactly one statement.

## Per-driver mechanisms

| Driver     | Connect-time                                                        | Per-execute                                              | Notes |
|------------|---------------------------------------------------------------------|----------------------------------------------------------|-------|
| Postgres   | `PgConnectOptions::options([("default_transaction_read_only","on"), ("statement_timeout", ..)])` | `begin_with("BEGIN READ ONLY")`, prepared statement only, always `ROLLBACK` | Temp-table writes are still allowed in a read-only transaction. |
| MySQL      | `SET SESSION transaction_read_only = ON` in `after_connect`, plus `max_execution_time` | `START TRANSACTION READ ONLY`, prepared only, `ROLLBACK`  | Check which statements MySQL's prepared protocol supports. |
| SQLite     | `SqliteConnectOptions::read_only(true)` (open flag)                 | none                                                     | Do not rely on `PRAGMA query_only`, which a query can turn off. Check that `ATTACH`ed databases inherit the read-only flag (`sqlite/mod.rs:89`). |
| ClickHouse | `Client::with_option("readonly", "1")`                              | none                                                     | Level 1 also blocks changing settings, so a query can't turn it off. Add `max_execution_time`. |
| DataFusion | none                                                                | `ctx.sql_with_options(sql, SQLOptions::new().with_allow_ddl(false).with_allow_dml(false).with_allow_statements(false))` | Enforced by the planner. Also make sure the MCP session cannot register new object stores or tables. |
| Cassandra  | none available                                                      | none                                                     | No session read-only mode. Do not implement `ConnectReadOnly`. Revisit if we accept "role grants only" as enough. |

### Postgres in detail

```text
acquire conn (pool built with default_transaction_read_only=on, statement_timeout)
BEGIN READ ONLY
  <single prepared statement>
ROLLBACK
```

- `SET TRANSACTION READ WRITE` is only accepted as the first statement after
  `BEGIN`. Because the user's statement is a single prepared statement that runs
  after quill's `BEGIN READ ONLY`, there is no second statement that could take
  advantage of it.
- A `set_config('transaction_read_only', 'off', true)` call inside a `SELECT`
  fails because the snapshot is already taken.
- Server-side cancellation (`pg_cancel_backend`) is unchanged.

## Resource limits

These are configured settings (in `quill/src/lib.rs` and the schema), not magic
values:

- `mcp.statement_timeout`, applied through each driver's native setting.
- `mcp.max_rows`, enforced client-side in the execution stream. Stop and cancel
  once it is exceeded.

## Optional pre-check

Use `sqlparser` with the driver's dialect and accept only `Statement::Query` and
`Statement::Explain` (without `ANALYZE`). Reject anything else with a clear MCP
error before it reaches the database. Not required for safety; decide after
layer 2 lands.

## Operator documentation

Write role setup recipes for each engine:

- Postgres: `CREATE ROLE quill_mcp LOGIN; GRANT pg_read_all_data TO quill_mcp;`
  `ALTER ROLE quill_mcp SET default_transaction_read_only = on;` Revoke `EXECUTE`
  on `dblink*`, `pg_terminate_backend`, and the `lo_*` functions as needed.
- MySQL: `GRANT SELECT, SHOW VIEW ON db.* TO ...`
- ClickHouse: a settings profile with `readonly = 1`
- Cassandra: `GRANT SELECT ON KEYSPACE ... TO ...`

## Test plan

Integration tests against `docker-compose.yaml` services. Every case must fail
with an engine error and leave the data unchanged:

- `INSERT` / `UPDATE` / `DELETE` / `DROP TABLE` / `CREATE TABLE`
- Postgres data-modifying CTE
- A volatile function that inserts rows
- `COMMIT; DELETE FROM t` (multiple statements)
- `SET TRANSACTION READ WRITE` followed by DML in the same request
- `SELECT set_config('default_transaction_read_only','off',false)`, then DML on
  the next request (checks that the per-execute `BEGIN READ ONLY` still holds)
- ClickHouse `SET readonly = 0`
- SQLite `PRAGMA query_only = OFF`, then `INSERT`
- DataFusion `CREATE EXTERNAL TABLE`, `INSERT INTO`

Positive cases: a plain `SELECT`, a read-only CTE, `EXPLAIN`, and a bound
parameter query.

## Open questions

1. One `ReadOnlyPool` wrapper vs distinct read-only pool types per driver.
2. Cassandra: exclude it, or allow it behind an explicit "trust role grants" opt-in?
3. Should `EXPLAIN ANALYZE` be allowed? It executes the statement, but read-only
   mode still blocks writes.
4. Should the pre-check ship in v1 for error quality?
5. Where does MCP connection config live: reuse existing connections with a
   `read_only` flag, or a separate `[mcp.connections]` section?
