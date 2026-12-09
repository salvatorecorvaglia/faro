//! Reading a result set with a row cap, for the sqlx-backed drivers.
//!
//! The cap is applied by **stopping the row stream**, not by rewriting the
//! statement.
//!
//! Wrapping the user's SQL as `SELECT * FROM (<sql>) AS faro_q LIMIT n` looks
//! tidier and keeps the unwanted rows on the server, but it only works for
//! statements that are legal in a `FROM` clause. Two very ordinary cases are
//! not:
//!
//! - `SHOW`, `EXPLAIN`, `DESCRIBE` and `PRAGMA` cannot appear as a derived
//!   table on any engine, so wrapping turned every one of them into a syntax
//!   error the user had no way to explain.
//! - MySQL rejects a derived table whose columns are not uniquely named, so
//!   `SELECT * FROM a JOIN b` failed whenever both tables had an `id`.
//!
//! Stopping the stream works for every statement no matter how it is written,
//! which is the same conclusion the SQL Server and DuckDB drivers had already
//! reached independently. Fetching one row past the limit is what proves the
//! result was truncated, without paying for a `COUNT(*)`.
//!
//! A macro rather than a generic function because sqlx exposes no trait tying a
//! pool to its row type, so the bound cannot be written — the same reason
//! `tx.rs` is a macro.

use futures::TryStreamExt;
use tokio_util::sync::CancellationToken;

use crate::error::{FaroError, Result};
use crate::model::{ColumnInfo, ResultSet, Value};

/// Generate a capped `fetch` for one sqlx pool type.
///
/// `$query` builds the statement: `crate::sqlx::query` (the extended protocol, which
/// returns binary values) or `crate::sqlx::raw_sql` (the simple protocol, which
/// returns every value as the engine's own text).
macro_rules! impl_fetch_capped {
    ($name:ident, $pages_name:ident, $pool:ty, $decode:path, $query:path) => {
        /// Run `sql` and collect at most `limit` rows.
        ///
        /// The statement is passed through untouched, so anything the engine
        /// accepts as a statement works here.
        pub async fn $name(
            pool: &$pool,
            sql: &str,
            limit: u64,
            cancel: CancellationToken,
        ) -> Result<ResultSet> {
            $pages_name(pool, sql, limit, cancel, None).await
        }

        pub async fn $pages_name(
            pool: &$pool,
            sql: &str,
            limit: u64,
            cancel: CancellationToken,
            pages: Option<super::PageSender>,
        ) -> Result<ResultSet> {
            use crate::sqlx::{Column, Row, TypeInfo};

            let started = std::time::Instant::now();

            // AssertSqlSafe: running user-authored SQL is the entire purpose of a
            // SQL client. The statement is the user's own, executed against their
            // own credentials, so sqlx's injection guard does not apply. Generated
            // SQL (browse filters, DML) is built with quoted identifiers and
            // escaped literals in the layers above.
            // Checked out up front rather than letting `fetch(pool)` do it, so a
            // cancel cannot land mid-checkout — see `pool::acquire`.
            let mut conn = crate::driver::pool::acquire(pool, &cancel).await?;
            let mut stream = $query(crate::sqlx::AssertSqlSafe(sql.to_string())).fetch(&mut *conn);

            let mut columns: Vec<ColumnInfo> = Vec::new();
            let mut rows: Vec<Vec<Value>> = Vec::new();
            let mut seen = 0u64;
            let mut budget = crate::budget::RowBudget::default();

            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(FaroError::Cancelled),
                    row = stream.try_next() => row?,
                };
                let Some(row) = next else { break };

                // Column metadata comes off the first row; sqlx does not expose
                // it before the statement has produced one.
                if columns.is_empty() {
                    columns = row
                        .columns()
                        .iter()
                        .map(|c| ColumnInfo {
                            name: c.name().to_string(),
                            type_name: c.type_info().name().to_string(),
                        })
                        .collect();
                    budget.columns(&columns)?;
                }

                seen += 1;
                if seen > limit {
                    // The extra row proves truncation; it is not returned.
                    break;
                }

                let row: Vec<Value> = (0..columns.len()).map(|i| $decode(&row, i)).collect();
                if let Some(sender) = &pages {
                    if let Some(page) =
                        super::take_full_page(&columns, &mut rows, &mut budget, &row)
                    {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(FaroError::Cancelled),
                            sent = sender.send(page) => sent.map_err(|_| FaroError::Cancelled)?,
                        }
                    }
                }
                budget.push(&row)?;
                rows.push(row);
            }

            // A query that matched nothing still has columns worth showing.
            // sqlx only surfaces column metadata through the row stream, so
            // with zero rows the grid was left with no headers at all — it
            // rendered blank, which reads as "the query is broken" rather than
            // "no rows matched". Describing the statement recovers them.
            //
            // Best effort: preparing runs the statement through the engine's
            // parser, and engine-specific syntax it rejects will fail here. An
            // empty column list is still better than an error.
            drop(stream);
            if columns.is_empty() {
                use crate::sqlx::{Executor, SqlSafeStr, Statement};
                let owned = crate::sqlx::AssertSqlSafe(sql.to_string()).into_sql_str();
                // On the connection already held: going through the pool here
                // would wait forever on its only connection.
                if let Ok(prepared) = (&mut *conn).prepare(owned).await {
                    columns = prepared
                        .columns()
                        .iter()
                        .map(|c| ColumnInfo {
                            name: c.name().to_string(),
                            type_name: c.type_info().name().to_string(),
                        })
                        .collect();
                }
            }

            budget.columns(&columns)?;
            Ok(ResultSet {
                columns,
                rows,
                truncated: seen > limit,
                elapsed_ms: started.elapsed().as_millis() as u64,
            })
        }
    };
}

// Postgres runs user SQL over the simple protocol, so every column arrives as
// Postgres's own text: sqlx's binary decoding knows a fixed set of built-in
// types, and an enum, an interval, an `inet`, a range, most arrays or any
// extension type (PostGIS, hstore…) came back as `Unsupported`. See
// `postgres::decode_text`.
impl_fetch_capped!(
    fetch_capped_pg,
    fetch_pages_pg,
    crate::sqlx::PgPool,
    crate::driver::postgres::decode_value,
    crate::sqlx::raw_sql
);
impl_fetch_capped!(
    fetch_capped_mysql,
    fetch_pages_mysql,
    crate::sqlx::MySqlPool,
    crate::driver::mysql::decode_value,
    crate::sqlx::query
);
