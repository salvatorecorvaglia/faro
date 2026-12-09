//! The database abstraction. Everything above this module is engine-agnostic.

mod catalog;
mod clickhouse;
pub mod dialect;
#[cfg(feature = "duckdb-engine")]
mod duckdb;
mod fetch;
mod fk;
mod mongo;
mod mssql;
mod mssql_pool;
mod mysql;
mod pool;
mod postgres;
mod sqlite;
mod tx;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::error::Result;
use crate::model::{
    ApplyChunk, BrowseOptions, ConnectionConfig, Engine, ExecResult, GuardedStatement,
    QueryOutcome, ResultSet, SchemaInfo, TableColumns, TableDetail, TableInfo, TableRef,
};

pub use dialect::Dialect;

/// One live connection to one database.
///
/// Implementations own their own pool. Every feature in the app — browsing,
/// querying, export, backup — goes through this trait, so adding an engine
/// never requires touching UI or command code.
#[async_trait]
pub trait Driver: Send + Sync {
    /// Start a dedicated consistent read transaction. The caller must hold
    /// the managed-operation lease and end it with ROLLBACK on all outcomes.
    async fn snapshot_session(&self) -> Result<Option<Box<dyn Driver>>> {
        Ok(None)
    }

    /// Roll back this session, accounting for engines that already aborted it.
    async fn rollback(&self) -> Result<()> {
        self.execute("ROLLBACK", CancellationToken::new()).await?;
        Ok(())
    }

    /// Close a read snapshot and restore any session isolation settings.
    async fn end_snapshot(&self) -> Result<()> {
        self.rollback().await
    }

    fn supports_whole_table_export(&self) -> bool {
        self.dialect().is_sql()
    }

    fn supports_restore(&self) -> bool {
        self.dialect().supports_transactions()
    }

    /// Validate that Faro can roll back managed writes to this target.
    async fn validate_atomic_write(&self, _table: &TableRef) -> Result<()> {
        if self.dialect().supports_transactions() {
            Ok(())
        } else {
            Err(crate::error::FaroError::Other(
                "This engine does not support atomic table writes.".into(),
            ))
        }
    }

    /// An operation-scoped view of the isolated managed session.
    async fn managed_session(&self) -> Result<Box<dyn Driver>> {
        Err(crate::error::FaroError::Other(
            "This engine has no managed SQL session".into(),
        ))
    }

    /// Cheap round-trip used to validate credentials and detect dropped links.
    async fn ping(&self) -> Result<()>;

    async fn list_schemas(&self) -> Result<Vec<SchemaInfo>>;

    /// Tables and views in `schema`. `None` for engines without schemas.
    async fn list_tables(&self, schema: Option<&str>) -> Result<Vec<TableInfo>>;

    /// Columns, primary key, foreign keys and indexes for one table.
    async fn describe_table(&self, table: &TableRef) -> Result<TableDetail>;

    /// The engine's own `CREATE TABLE` text, when it keeps one.
    ///
    /// Preferred by backup over Faro's reconstructed DDL, because it is exactly
    /// faithful: it keeps `AUTOINCREMENT`, inline `UNIQUE`, `CHECK` constraints,
    /// generated columns and collations that a column-by-column rebuild cannot
    /// express. `None` means the engine does not expose it and the generic path
    /// is used instead.
    async fn table_ddl(&self, _table: &TableRef) -> Result<Option<String>> {
        Ok(None)
    }

    /// Statements a restore must run before a table's rows go in — allowing
    /// explicit identity values, say. Empty by default.
    async fn pre_data_sql(&self, _table: &TableRef) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Statements a restore must run after a table's rows are in — resetting a
    /// sequence past the restored keys, say. Empty by default.
    async fn post_data_sql(&self, _table: &TableRef) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Columns the engine computes itself, which an `INSERT` may not supply —
    /// a backup leaves them out of its data. Empty by default.
    async fn generated_columns(&self, _table: &TableRef) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Every table in `schema` with its column names, for editor autocomplete.
    ///
    /// The default walks `describe_table`, which is correct but costs several
    /// round trips per table — fine for SQLite, painful on a database with
    /// hundreds of tables. Engines that can answer in one catalog query should
    /// override; Postgres does.
    async fn schema_snapshot(&self, schema: Option<&str>) -> Result<Vec<TableColumns>> {
        let tables = self.list_tables(schema).await?;
        let mut out = Vec::with_capacity(tables.len());
        for t in tables {
            let table = TableRef {
                schema: t.schema.clone(),
                name: t.name.clone(),
            };
            // Skip tables that fail to describe (dropped mid-walk, or no
            // permission) rather than losing autocomplete for the whole schema.
            if let Ok(detail) = self.describe_table(&table).await {
                out.push(TableColumns {
                    schema: t.schema,
                    name: t.name,
                    columns: detail.columns.into_iter().map(|c| c.name).collect(),
                });
            }
        }
        Ok(out)
    }

    /// Run a statement that returns rows.
    ///
    /// Implementations must honour `cancel` so a runaway query can be aborted
    /// from the UI rather than blocking a pool slot until it finishes.
    async fn query(&self, sql: &str, limit: u64, cancel: CancellationToken) -> Result<ResultSet>;

    /// Deliver bounded pages from one SELECT and return its final page.
    async fn stream_query(
        &self,
        sql: &str,
        cancel: CancellationToken,
        _pages: PageSender,
    ) -> Result<ResultSet> {
        let result = self.query(sql, MAX_PAGE, cancel).await?;
        if result.truncated {
            return Err(crate::budget::exceeded("This single-pass table copy"));
        }
        Ok(result)
    }

    /// Run a statement that returns no rows.
    async fn execute(&self, sql: &str, cancel: CancellationToken) -> Result<ExecResult>;

    /// Read a page of one table, with sorting and filtering applied by the
    /// engine rather than over the fetched rows.
    ///
    /// The default composes SQL, which is right for every SQL engine. MongoDB
    /// overrides it: there is no `SELECT` to compose, and translating a document
    /// query into SQL only to translate it back would be inventing a dialect
    /// nobody speaks.
    async fn browse(
        &self,
        table: &TableRef,
        options: &BrowseOptions,
        cancel: CancellationToken,
    ) -> Result<ResultSet> {
        let detail = self.describe_table(table).await?;
        let known: Vec<&str> = detail.columns.iter().map(|c| c.name.as_str()).collect();
        let limit = clamp_limit(options.limit);
        let sql = crate::sql::build_browse_sql(
            table,
            options,
            &known,
            &detail.primary_key,
            self.dialect(),
            limit,
        );
        self.query(&sql, limit, cancel).await
    }

    /// Apply statements atomically, verifying each affects the rows it should.
    ///
    /// Everything commits or nothing does. A statement whose `expect` does not
    /// match the rows it actually touched aborts the batch: too few means the
    /// row moved or vanished under the user, too many means the key was not
    /// unique. Half-applying either would leave the data in a state nobody
    /// asked for.
    async fn apply_transaction(&self, statements: &[GuardedStatement]) -> Result<u64>;

    async fn apply_transaction_cancelled(
        &self,
        statements: &[GuardedStatement],
        cancel: CancellationToken,
    ) -> Result<u64> {
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        sender
            .send(ApplyChunk::Batch(statements.to_vec()))
            .await
            .map_err(|e| crate::error::FaroError::Other(e.to_string()))?;
        sender
            .send(ApplyChunk::Done)
            .await
            .map_err(|e| crate::error::FaroError::Other(e.to_string()))?;
        self.apply_streaming_cancelled(receiver, cancel).await
    }

    /// Apply statements that arrive over time, all inside one transaction.
    ///
    /// For import, where the statements are generated from a file being read in
    /// bounded batches. [`apply_transaction`](Self::apply_transaction) takes a
    /// finished slice, so using it means holding every statement — and so the
    /// whole file, as SQL text — in memory before the first one runs. The
    /// channel's bound is what actually caps that: the reader stops once the
    /// applier falls behind.
    ///
    /// Commits only on [`ApplyChunk::Done`]. A sender dropped without it means
    /// the producer gave up, so the transaction rolls back.
    ///
    /// The default buffers and delegates, which is correct but gives up the
    /// memory bound; the sqlx-backed engines override it. An engine that cannot
    /// stream is no worse off than before.
    async fn apply_streaming(
        &self,
        chunks: tokio::sync::mpsc::Receiver<ApplyChunk>,
    ) -> Result<u64> {
        self.apply_streaming_cancelled(chunks, CancellationToken::new())
            .await
    }

    async fn apply_streaming_cancelled(
        &self,
        mut chunks: tokio::sync::mpsc::Receiver<ApplyChunk>,
        cancel: CancellationToken,
    ) -> Result<u64> {
        let mut all = Vec::new();
        let mut done = false;
        while let Some(chunk) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(crate::error::FaroError::Cancelled),
            chunk = chunks.recv() => chunk,
        } {
            match chunk {
                ApplyChunk::Batch(batch) => all.extend(batch),
                ApplyChunk::Done => {
                    done = true;
                    break;
                }
            }
        }
        if !done {
            return Err(crate::error::FaroError::Other(
                "the source could not be read to the end, so nothing was applied".into(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(crate::error::FaroError::Cancelled);
        }
        self.apply_transaction(&all).await
    }

    /// Run a statement without knowing in advance whether it returns rows.
    ///
    /// The default classifies with [`returns_rows`], which reads the leading
    /// keyword and looks for `RETURNING`. That covers the common cases; engines
    /// with better introspection can override.
    async fn run(&self, sql: &str, limit: u64, cancel: CancellationToken) -> Result<QueryOutcome> {
        if returns_rows(sql) {
            self.query(sql, limit, cancel).await.map(QueryOutcome::Rows)
        } else {
            self.execute(sql, cancel).await.map(QueryOutcome::Affected)
        }
    }

    fn dialect(&self) -> &dyn Dialect;

    /// Close the pool. Called when the user disconnects or quits.
    async fn close(&self);
}

pub type PageSender = tokio::sync::mpsc::Sender<ResultSet>;

pub(super) fn take_full_page(
    columns: &[crate::model::ColumnInfo],
    rows: &mut Vec<Vec<crate::model::Value>>,
    budget: &mut crate::budget::RowBudget,
    next: &[crate::model::Value],
) -> Option<ResultSet> {
    if rows.is_empty() || (rows.len() < 5_000 && budget.fits(next)) {
        return None;
    }
    budget.clear_rows();
    Some(ResultSet {
        columns: columns.to_vec(),
        rows: std::mem::take(rows),
        truncated: false,
        elapsed_ms: 0,
    })
}

/// Default page size when the caller does not name one.
pub const DEFAULT_PAGE: u64 = 1_000;

/// The most rows any single request may return.
///
/// Every row crosses the IPC boundary as a tagged JSON value and is then held
/// in the tab's store, so an unbounded page is an out-of-memory condition, not
/// merely a slow one — and with `panic = "abort"` in release, an allocation
/// failure takes the whole app down rather than surfacing as an error.
pub const MAX_PAGE: u64 = 100_000;

/// Clamp a caller-supplied row limit into something safe to execute.
///
/// The limit arrives over IPC as a `u64` and was previously used unchecked, so
/// a value near `u64::MAX` both asked the engine for the entire table and
/// overflowed the `limit + 1` truncation probe — which wraps to `LIMIT 0` in
/// release and silently returns nothing.
pub fn clamp_limit(limit: Option<u64>) -> u64 {
    limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE)
}

/// One row past `limit`, for detecting truncation without a `COUNT(*)`.
///
/// Saturating so it cannot wrap; callers pass this straight into `LIMIT`.
pub fn probe_limit(limit: u64) -> u64 {
    limit.saturating_add(1)
}

/// The statement's leading keyword, upper-cased.
///
/// Read with the SQL lexer rather than by splitting on whitespace. Splitting
/// made the keyword of `-- note\nSELECT …` the `--` of its comment, so a
/// commented query was classified as returning nothing: it went to `execute`,
/// its rows were thrown away, and a read-only connection refused it outright.
fn leading_keyword(sql: &str) -> String {
    crate::sql::leading_word(sql).unwrap_or_default()
}

/// Guess whether a statement produces a result set.
///
/// `WITH` is included because CTEs usually feed a SELECT.
///
/// `RETURNING` is checked explicitly. Postgres, SQLite and DuckDB all let an
/// `INSERT`, `UPDATE` or `DELETE` return the affected rows, and classifying
/// those by leading keyword alone sent them to `execute`, which reports a row
/// count and throws the result set away — so `INSERT … RETURNING id` showed
/// "1 row affected" and never the id. The check reads bare tokens so a column
/// named `returning`, or the word inside a string literal, does not trigger it.
pub fn returns_rows(sql: &str) -> bool {
    if matches!(
        leading_keyword(sql).as_str(),
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "REPLACE"
    ) {
        return crate::sql::bare_words(sql).iter().any(|w| w == "RETURNING");
    }

    matches!(
        leading_keyword(sql).as_str(),
        "SELECT"
            | "WITH"
            | "SHOW"
            | "EXPLAIN"
            | "DESCRIBE"
            | "DESC"
            | "PRAGMA"
            | "VALUES"
            | "TABLE"
    )
}

/// Whether `sql` may legally be used as a derived table — `SELECT * FROM (<sql>)`.
///
/// Only matters for the drivers that cap a result by rewriting the statement.
/// `SHOW`, `EXPLAIN`, `DESCRIBE` and `PRAGMA` all return rows but none of them is
/// a query expression, so wrapping one is a syntax error on every engine. Their
/// results are inherently small — a table list, a query plan — so leaving them
/// uncapped costs nothing.
///
/// A leading `(` counts: a parenthesised `SELECT`, or a `UNION` of them, nests
/// fine.
pub fn is_wrappable(sql: &str) -> bool {
    let trimmed = sql.trim_start();
    trimmed.starts_with('(')
        || matches!(
            leading_keyword(trimmed).as_str(),
            "SELECT" | "WITH" | "VALUES" | "TABLE"
        )
}

/// Open a connection for `config`, using `password` from the keychain.
///
/// Several engines share a driver. CockroachDB and Redshift speak the
/// PostgreSQL wire protocol, and MariaDB speaks MySQL's, so they reuse those
/// drivers rather than duplicating them — they remain distinct `Engine`
/// variants so their default ports and displayed names stay truthful.
pub async fn connect(config: &ConnectionConfig, password: Option<&str>) -> Result<Box<dyn Driver>> {
    match config.engine {
        Engine::Postgres | Engine::CockroachDb | Engine::Redshift => Ok(Box::new(
            postgres::PostgresDriver::connect(config, password).await?,
        )),
        Engine::MySql | Engine::MariaDb => Ok(Box::new(
            mysql::MySqlDriver::connect(config, password).await?,
        )),
        Engine::SqlServer => Ok(Box::new(
            mssql::SqlServerDriver::connect(config, password).await?,
        )),
        Engine::ClickHouse => Ok(Box::new(
            clickhouse::ClickHouseDriver::connect(config, password).await?,
        )),
        Engine::MongoDb => Ok(Box::new(
            mongo::MongoDriver::connect(config, password).await?,
        )),
        Engine::Sqlite => Ok(Box::new(sqlite::SqliteDriver::connect(config).await?)),
        #[cfg(feature = "duckdb-engine")]
        Engine::DuckDb => Ok(Box::new(duckdb::DuckDbDriver::connect(config).await?)),
        // Compiled out by `--no-default-features`, where DuckDB is genuinely
        // unavailable rather than merely unimplemented.
        #[cfg(not(feature = "duckdb-engine"))]
        Engine::DuckDb => Err(crate::error::FaroError::UnsupportedEngine(
            "DuckDB (this build was compiled without it)".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_row_returning_statements() {
        assert!(returns_rows("SELECT 1"));
        assert!(returns_rows("  \n select * from t"));
        assert!(returns_rows("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(returns_rows("(SELECT 1) UNION (SELECT 2)"));
        assert!(returns_rows("EXPLAIN SELECT 1"));
        assert!(returns_rows("PRAGMA table_info(t)"));
    }

    #[test]
    fn a_leading_comment_does_not_hide_the_keyword() {
        assert!(returns_rows("-- all users\nSELECT * FROM users"));
        assert!(returns_rows("/* hint */ SELECT 1"));
        assert!(returns_rows("-- a\n/* b */\n(SELECT 1) UNION (SELECT 2)"));
        assert!(!returns_rows("-- tidy up\nDELETE FROM t"));
        assert!(returns_rows(
            "-- insert\nINSERT INTO t VALUES (1) RETURNING id"
        ));

        assert!(is_wrappable("-- all users\nSELECT * FROM users"));
        assert!(!is_wrappable("-- plan\nEXPLAIN SELECT 1"));
    }

    #[test]
    fn classifies_non_row_statements() {
        assert!(!returns_rows("INSERT INTO t VALUES (1)"));
        assert!(!returns_rows("UPDATE t SET a = 1"));
        assert!(!returns_rows("CREATE TABLE t (a int)"));
        assert!(!returns_rows(""));
    }

    #[test]
    fn query_expressions_are_wrappable() {
        assert!(is_wrappable("SELECT 1"));
        assert!(is_wrappable("  \n select * from t"));
        assert!(is_wrappable("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(is_wrappable("(SELECT 1) UNION (SELECT 2)"));
        assert!(is_wrappable("VALUES (1), (2)"));
    }

    #[test]
    fn row_returning_commands_are_not_wrappable() {
        // These all return rows, but none is a query expression: wrapping one in
        // `SELECT * FROM (...)` is a syntax error on every engine, which is what
        // used to make them impossible to run.
        for sql in [
            "SHOW TABLES",
            "show databases",
            "PRAGMA table_info(t)",
            "EXPLAIN SELECT 1",
            "EXPLAIN ANALYZE SELECT 1",
            "DESCRIBE users",
            "DESC users",
        ] {
            assert!(
                returns_rows(sql),
                "{sql} should still be treated as row-returning"
            );
            assert!(!is_wrappable(sql), "{sql} must not be wrapped");
        }
    }

    #[test]
    fn statements_that_return_nothing_are_not_wrappable() {
        // Not strictly required — they never reach `query` — but wrapping one
        // would be nonsense, so the predicate should say so.
        assert!(!is_wrappable("INSERT INTO t VALUES (1)"));
        assert!(!is_wrappable("CREATE TABLE t (a int)"));
        assert!(!is_wrappable(""));
    }

    #[test]
    fn a_missing_limit_becomes_the_default_page() {
        assert_eq!(clamp_limit(None), DEFAULT_PAGE);
    }

    #[test]
    fn an_enormous_limit_is_clamped_rather_than_trusted() {
        // The limit arrives over IPC. Unclamped, u64::MAX asked the engine for
        // the whole table and then overflowed the truncation probe.
        assert_eq!(clamp_limit(Some(u64::MAX)), MAX_PAGE);
        assert_eq!(clamp_limit(Some(MAX_PAGE + 1)), MAX_PAGE);
    }

    #[test]
    fn a_zero_limit_still_asks_for_one_row() {
        // LIMIT 0 would look like an empty table rather than an empty page.
        assert_eq!(clamp_limit(Some(0)), 1);
    }

    #[test]
    fn ordinary_limits_pass_through() {
        assert_eq!(clamp_limit(Some(1)), 1);
        assert_eq!(clamp_limit(Some(500)), 500);
        assert_eq!(clamp_limit(Some(MAX_PAGE)), MAX_PAGE);
    }

    #[test]
    fn the_truncation_probe_cannot_wrap() {
        // `limit + 1` wrapped to 0 in release, which silently returned nothing.
        assert_eq!(probe_limit(10), 11);
        assert_eq!(probe_limit(u64::MAX), u64::MAX);
    }
}
