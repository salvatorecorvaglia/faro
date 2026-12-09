use crate::sqlx::mysql::{MySqlConnectOptions, MySqlPool, MySqlRow, MySqlSslMode};
use crate::sqlx::{AssertSqlSafe, Row, TypeInfo, ValueRef};
use async_trait::async_trait;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use super::dialect::{self, Dialect};
use super::Driver;
use crate::error::{FaroError, Result};
use crate::model::{
    ColumnDetail, ConnectionConfig, ExecResult, GuardedStatement, IndexInfo, ResultSet, SchemaInfo,
    SslMode, TableColumns, TableDetail, TableInfo, TableKind, TableRef, Value,
};

pub struct MySqlDialect;

impl Dialect for MySqlDialect {
    /// MySQL and MariaDB read `\` as an escape inside a string literal, accept
    /// `"` as a second string delimiter absent `ANSI_QUOTES`, and quote
    /// identifiers with backticks.
    fn lex_rules(&self) -> crate::sql::LexRules {
        crate::sql::LexRules::MYSQL
    }

    fn snapshot_eq(&self, column: &str, value: &Value, _type_name: &str) -> String {
        match value {
            Value::Text(text) => format!(
                "CAST({column} AS BINARY) = CAST({} AS BINARY)",
                self.quote_string(text)
            ),
            _ => format!("{column} = {}", self.literal(value)),
        }
    }

    fn quote_ident(&self, ident: &str) -> String {
        dialect::quote_backtick(ident)
    }

    fn paginate(&self, sql: &str, limit: u64, offset: u64) -> String {
        dialect::paginate_limit_offset(sql, limit, offset)
    }

    fn quote_bytes(&self, bytes: &[u8]) -> String {
        dialect::hex_bytes_x(bytes)
    }

    /// MySQL and MariaDB honour backslash escapes inside string literals unless
    /// `NO_BACKSLASH_ESCAPES` is set, which it is not by default. Faro does not
    /// set it either, because doing so would change how the *user's* own SQL
    /// behaves; escaping correctly here is the fix that stays out of their way.
    fn quote_string(&self, s: &str) -> String {
        crate::model::quote_sql_string_backslash(s)
    }

    /// MySQL has no `TEXT` target for `CAST`; `CHAR` is the text cast.
    fn text_cast_type(&self) -> &'static str {
        "CHAR"
    }

    /// `SHOW CREATE TABLE` lists secondary indexes inline as `KEY name (col)`.
    fn native_ddl_includes_indexes(&self) -> bool {
        true
    }

    /// MySQL conflates "database" and "schema": a connection's schema *is* its
    /// database. Faro presents the current database as the one schema, so
    /// generated SQL stays unqualified and cannot accidentally reach across
    /// databases.
    fn supports_schemas(&self) -> bool {
        false
    }

    /// MySQL commits implicitly on every DDL statement, so a dump containing
    /// `CREATE TABLE` cannot be restored atomically no matter what transaction
    /// is open around it.
    fn ddl_is_transactional(&self) -> bool {
        false
    }
}

pub struct MySqlDriver {
    /// User SQL. Single connection, so session state is coherent.
    pool: MySqlPool,
    /// Catalog reads only, so schema browsing never queues behind a long query.
    meta: MySqlPool,
    managed: MySqlPool,
    dialect: MySqlDialect,
    /// The connected database, used to scope catalog queries.
    database: String,
}

impl MySqlDriver {
    pub async fn connect(config: &ConnectionConfig, password: Option<&str>) -> Result<Self> {
        let mut opts = MySqlConnectOptions::new()
            .host(&config.host)
            .port(if config.port == 0 { 3306 } else { config.port })
            .username(&config.username)
            .ssl_mode(match config.ssl_mode {
                SslMode::Disable => MySqlSslMode::Disabled,
                SslMode::Prefer => MySqlSslMode::Preferred,
                // `Required` encrypts without validating; the Verify modes are
                // the ones that actually authenticate the server.
                SslMode::Require => MySqlSslMode::Required,
                SslMode::VerifyCa => MySqlSslMode::VerifyCa,
                SslMode::VerifyFull => MySqlSslMode::VerifyIdentity,
            });

        if !config.database.is_empty() {
            opts = opts.database(&config.database);
        }
        if let Some(pw) = password {
            opts = opts.password(pw);
        }

        // Belt and braces alongside Faro's own guard: this makes the server
        // reject writes that a leading-keyword check cannot spot. It applies
        // to the session, so it also covers the implicit transaction around
        // each autocommit statement.
        //
        // Run on every connection the session pool opens, not once here: a
        // one-off `SET` was lost as soon as the pool replaced a dropped
        // connection, leaving the lexical guard as the only defence. Only the
        // user-SQL pool needs it; `meta` runs Faro's own catalog reads, which
        // are reads by construction.
        let session_init = config
            .read_only
            .then_some("SET SESSION TRANSACTION READ ONLY");

        // See `driver::pool::dual_pool` for why user SQL gets one connection
        // and catalog reads get their own.
        let (pool, meta) = super::pool::dual_pool::<crate::sqlx::MySql>(
            opts.clone(),
            Some(std::time::Duration::from_secs(15)),
            session_init,
        )
        .await?;

        // Resolve the database from the server rather than trusting the config:
        // it may have been omitted, and every catalog query needs it.
        let database: String = crate::sqlx::query("SELECT DATABASE()")
            .fetch_one(&meta)
            .await
            .ok()
            .and_then(|r| r.get::<Option<String>, _>(0))
            .unwrap_or_else(|| config.database.clone());

        let managed = super::pool::managed_pool::<crate::sqlx::MySql>(opts, session_init).await?;

        Ok(Self {
            pool,
            meta,
            managed,
            dialect: MySqlDialect,
            database,
        })
    }
}

#[async_trait]
impl Driver for MySqlDriver {
    async fn validate_atomic_write(&self, table: &TableRef) -> Result<()> {
        let engine: Option<Option<String>> = crate::sqlx::query_scalar(
            "SELECT ENGINE FROM information_schema.tables WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND TABLE_TYPE = 'BASE TABLE'",
        )
        .bind(table.schema.as_deref().unwrap_or(&self.database))
        .bind(&table.name)
        .fetch_optional(&self.meta)
        .await?;
        if engine
            .flatten()
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case("InnoDB"))
        {
            return Ok(());
        }
        Err(crate::error::FaroError::Other(
            "Managed edits and imports require an InnoDB table so Faro can roll back failed writes.".into(),
        ))
    }

    async fn snapshot_session(&self) -> Result<Option<Box<dyn Driver>>> {
        // Nontransactional tables cannot participate in an InnoDB snapshot.
        let unsupported: i64 = crate::sqlx::query_scalar(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = ? AND table_type = 'BASE TABLE' AND COALESCE(engine, '') <> 'InnoDB'"
        ).bind(&self.database).fetch_one(&self.meta).await?;
        if unsupported != 0 {
            return Ok(None);
        }
        let session = Self {
            pool: self.managed.clone(),
            meta: self.managed.clone(),
            managed: self.managed.clone(),
            dialect: MySqlDialect,
            database: self.database.clone(),
        };
        let mut connection = session.pool.acquire().await?;
        crate::sqlx::raw_sql("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *connection)
            .await?;
        crate::sqlx::raw_sql("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")
            .execute(&mut *connection)
            .await?;
        drop(connection);
        Ok(Some(Box::new(session)))
    }

    async fn managed_session(&self) -> Result<Box<dyn Driver>> {
        Ok(Box::new(Self {
            pool: self.managed.clone(),
            meta: self.meta.clone(),
            managed: self.managed.clone(),
            dialect: MySqlDialect,
            database: self.database.clone(),
        }))
    }

    async fn ping(&self) -> Result<()> {
        crate::sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    async fn list_schemas(&self) -> Result<Vec<SchemaInfo>> {
        // The connected database is the only namespace Faro browses. Listing
        // every database on the server would invite writing across them by
        // accident.
        Ok(vec![SchemaInfo {
            name: self.database.clone(),
            is_system: false,
        }])
    }

    async fn list_tables(&self, _schema: Option<&str>) -> Result<Vec<TableInfo>> {
        let rows = crate::sqlx::query(
            r#"
            SELECT table_name AS name, table_type AS kind,
                   CAST(table_rows AS SIGNED) AS est_rows
            FROM information_schema.tables
            WHERE table_schema = ?
            ORDER BY table_name
            "#,
        )
        .bind(&self.database)
        .fetch_all(&self.meta)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| {
                let kind: String = r.get("kind");
                TableInfo {
                    schema: None,
                    name: r.get("name"),
                    kind: if kind.eq_ignore_ascii_case("VIEW") {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                    // information_schema.table_rows is an estimate for InnoDB,
                    // which is what makes it cheap enough to read here.
                    //
                    // CAST(... AS SIGNED) in the query above: information_schema
                    // declares this UNSIGNED, and its width differs between
                    // MySQL and MariaDB, so casting is what keeps one Rust type
                    // working on both.
                    estimated_rows: r.get::<Option<i64>, _>("est_rows"),
                }
            })
            .collect())
    }

    async fn describe_table(&self, table: &TableRef) -> Result<TableDetail> {
        let col_rows = crate::sqlx::query(
            r#"
            SELECT column_name AS name,
                   column_type AS type_name,
                   is_nullable AS nullable,
                   column_default AS default_expr,
                   CAST(ordinal_position AS SIGNED) AS ordinal,
                   column_key AS col_key
            FROM information_schema.columns
            WHERE table_schema = ? AND table_name = ?
            ORDER BY ordinal_position
            "#,
        )
        .bind(&self.database)
        .bind(&table.name)
        .fetch_all(&self.meta)
        .await?;

        if col_rows.is_empty() {
            return Err(FaroError::Database {
                message: format!("table \"{}\" not found", table.name),
                code: None,
            });
        }

        // Primary key columns in key order, which is what generated DML needs.
        let pk_rows = crate::sqlx::query(
            r#"
            SELECT column_name AS name
            FROM information_schema.key_column_usage
            WHERE table_schema = ? AND table_name = ? AND constraint_name = 'PRIMARY'
            ORDER BY ordinal_position
            "#,
        )
        .bind(&self.database)
        .bind(&table.name)
        .fetch_all(&self.meta)
        .await?;
        let primary_key: Vec<String> = pk_rows.iter().map(|r| r.get("name")).collect();

        let fk_rows = crate::sqlx::query(
            r#"
            SELECT k.constraint_name AS name,
                   k.column_name AS column_name,
                   k.referenced_table_name AS ref_table,
                   k.referenced_column_name AS ref_column
            FROM information_schema.key_column_usage k
            WHERE k.table_schema = ? AND k.table_name = ?
              AND k.referenced_table_name IS NOT NULL
            ORDER BY k.constraint_name, k.ordinal_position
            "#,
        )
        .bind(&self.database)
        .bind(&table.name)
        .fetch_all(&self.meta)
        .await?;

        let foreign_keys = super::fk::group_foreign_keys(
            fk_rows
                .iter()
                .map(|r| super::fk::FkColumnRow {
                    group: r.get::<String, _>("name"),
                    column: r.get("column_name"),
                    referenced_schema: None,
                    referenced_table: r.get("ref_table"),
                    referenced_column: Some(r.get("ref_column")),
                })
                .collect(),
            |name| name.clone(),
        );

        let idx_rows = crate::sqlx::query(
            r#"
            SELECT index_name AS name,
                   CAST(non_unique AS SIGNED) AS non_unique,
                   column_name AS column_name
            FROM information_schema.statistics
            WHERE table_schema = ? AND table_name = ?
            ORDER BY index_name, seq_in_index
            "#,
        )
        .bind(&self.database)
        .bind(&table.name)
        .fetch_all(&self.meta)
        .await?;

        let mut indexes: Vec<IndexInfo> = Vec::new();
        for r in &idx_rows {
            let name: String = r.get("name");
            let column: Option<String> = r.get("column_name");
            let non_unique: i64 = r.get("non_unique");

            match indexes.iter_mut().find(|i| i.name == name) {
                Some(index) => {
                    if let Some(c) = column {
                        index.columns.push(c);
                    }
                }
                None => {
                    let is_primary = name == "PRIMARY";
                    indexes.push(IndexInfo {
                        name: name.clone(),
                        columns: column.into_iter().collect(),
                        is_unique: non_unique == 0,
                        is_primary,
                        // MySQL creates an index for every UNIQUE constraint and
                        // for the primary key; information_schema does not
                        // distinguish those from a plain CREATE INDEX, so a
                        // unique index is treated as constraint-backed. Emitting
                        // a duplicate is the worse error.
                        is_constraint: is_primary || non_unique == 0,
                    });
                }
            }
        }

        // Aliased deliberately: MySQL returns information_schema columns in
        // upper case, and sqlx looks them up case-sensitively, so an unaliased
        // `table_type` is not found by that name.
        let kind_row = crate::sqlx::query(
            "SELECT table_type AS kind FROM information_schema.tables
             WHERE table_schema = ? AND table_name = ?",
        )
        .bind(&self.database)
        .bind(&table.name)
        .fetch_optional(&self.meta)
        .await?;
        let is_view = kind_row
            .map(|r| r.get::<String, _>("kind").eq_ignore_ascii_case("VIEW"))
            .unwrap_or(false);

        Ok(TableDetail {
            table: table.clone(),
            kind: if is_view {
                TableKind::View
            } else {
                TableKind::Table
            },
            columns: col_rows
                .into_iter()
                .map(|r| {
                    let name: String = r.get("name");
                    ColumnDetail {
                        is_primary_key: primary_key.contains(&name),
                        name,
                        type_name: r.get("type_name"),
                        nullable: r.get::<String, _>("nullable").eq_ignore_ascii_case("YES"),
                        default: r.get("default_expr"),
                        ordinal: r.get::<i64, _>("ordinal") as i32,
                    }
                })
                .collect(),
            primary_key,
            foreign_keys,
            indexes,
        })
    }

    /// MySQL exposes the original DDL through `SHOW CREATE TABLE`, which is far
    /// more faithful than a rebuild — `AUTO_INCREMENT`, charsets, collations and
    /// `ON UPDATE` clauses all survive.
    async fn table_ddl(&self, table: &TableRef) -> Result<Option<String>> {
        let quoted = self.dialect.quote_ident(&table.name);
        let row = crate::sqlx::query(AssertSqlSafe(format!("SHOW CREATE TABLE {quoted}")))
            .fetch_optional(&self.meta)
            .await?;

        Ok(row.and_then(|r| {
            // The second column holds the statement; its name differs between
            // tables ("Create Table") and views ("Create View").
            r.try_get::<String, _>(1).ok().map(|sql| {
                let trimmed = sql.trim().trim_end_matches(';').to_string();
                format!("{trimmed};")
            })
        }))
    }

    async fn schema_snapshot(&self, _schema: Option<&str>) -> Result<Vec<TableColumns>> {
        // One catalog query for every table's columns, rather than four per
        // table through the default walk.
        let rows = crate::sqlx::query(
            r#"
            SELECT table_name AS name, column_name AS column_name
            FROM information_schema.columns
            WHERE table_schema = ?
            ORDER BY table_name, ordinal_position
            "#,
        )
        .bind(&self.database)
        .fetch_all(&self.meta)
        .await?;

        Ok(super::catalog::group_columns(
            rows.iter().map(|r| {
                (
                    r.get::<String, _>("name"),
                    r.get::<String, _>("column_name"),
                )
            }),
            None,
        ))
    }

    /// Run a statement and cap the rows as they arrive.
    ///
    /// Passing the SQL through untouched matters especially here: MySQL refuses a
    /// derived table whose columns are not uniquely named, so the old wrapping
    /// broke `SELECT * FROM a JOIN b` whenever both tables had an `id`. See
    /// `driver::fetch`.
    async fn query(&self, sql: &str, limit: u64, cancel: CancellationToken) -> Result<ResultSet> {
        super::fetch::fetch_capped_mysql(&self.pool, sql, limit, cancel).await
    }

    async fn stream_query(
        &self,
        sql: &str,
        cancel: CancellationToken,
        pages: super::PageSender,
    ) -> Result<ResultSet> {
        super::fetch::fetch_pages_mysql(&self.pool, sql, u64::MAX, cancel, Some(pages)).await
    }

    async fn execute(&self, sql: &str, cancel: CancellationToken) -> Result<ExecResult> {
        let started = Instant::now();
        let owned = sql.to_string();
        let mut conn = super::pool::acquire(&self.pool, &cancel).await?;
        let res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(FaroError::Cancelled),
            res = crate::sqlx::raw_sql(AssertSqlSafe(owned)).execute(&mut *conn) => res?,
        };
        Ok(ExecResult {
            rows_affected: res.rows_affected(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    async fn apply_transaction(&self, statements: &[GuardedStatement]) -> Result<u64> {
        super::tx::apply_guarded_mysql(&self.managed, statements).await
    }

    async fn apply_streaming_cancelled(
        &self,
        chunks: tokio::sync::mpsc::Receiver<crate::model::ApplyChunk>,
        cancel: CancellationToken,
    ) -> Result<u64> {
        super::tx::apply_streaming_mysql(&self.managed, chunks, cancel).await
    }

    fn dialect(&self) -> &dyn Dialect {
        &self.dialect
    }

    async fn close(&self) {
        self.pool.close().await;
        self.meta.close().await;
        self.managed.close().await;
    }
}

/// Decode one cell.
///
/// MySQL reports types by name (`INT`, `VARCHAR`, `DATETIME`). Unsigned
/// integers are handled separately because a `BIGINT UNSIGNED` near its maximum
/// does not fit an `i64`.
pub(super) fn decode_value(row: &MySqlRow, idx: usize) -> Value {
    let raw = match row.try_get_raw(idx) {
        Ok(r) => r,
        Err(_) => return Value::Null,
    };
    if raw.is_null() {
        return Value::Null;
    }

    let type_name = raw.type_info().name().to_uppercase();

    match type_name.as_str() {
        "BOOLEAN" | "BOOL" => row.try_get::<bool, _>(idx).map(Value::Bool),
        // MySQL has no real boolean; TINYINT(1) is the convention, but a plain
        // TINYINT holding 0-255 is a number, so it stays an integer here.
        "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => {
            row.try_get::<i64, _>(idx).map(Value::Int)
        }
        "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED" | "INT UNSIGNED" => {
            row.try_get::<u32, _>(idx).map(|v| Value::Int(v as i64))
        }
        "BIGINT UNSIGNED" => row
            .try_get::<u64, _>(idx)
            // Past i64::MAX it is kept as text rather than silently wrapping
            // into a negative number.
            .map(|v| match i64::try_from(v) {
                Ok(n) => Value::Int(n),
                Err(_) => Value::Decimal(v.to_string()),
            }),
        "FLOAT" => row.try_get::<f32, _>(idx).map(|v| Value::Float(v as f64)),
        "DOUBLE" => row.try_get::<f64, _>(idx).map(Value::Float),
        // Decoded through `BigDecimal`; see the matching comment in the
        // Postgres driver. `rust_decimal` tops out around 28 significant
        // digits, while MySQL DECIMAL allows 65, so it silently rounded.
        "DECIMAL" | "NEWDECIMAL" => row
            .try_get::<bigdecimal::BigDecimal, _>(idx)
            .map(|v| Value::Decimal(v.normalized().to_plain_string())),
        "DATE" => row
            .try_get::<time::Date, _>(idx)
            .map(|v| Value::Date(v.to_string())),
        "TIME" => row
            .try_get::<time::Time, _>(idx)
            .map(|v| Value::Time(crate::temporal::format_time(v))),
        "DATETIME" => row
            .try_get::<time::PrimitiveDateTime, _>(idx)
            .map(|v| Value::Timestamp(crate::temporal::format_timestamp(v))),
        "TIMESTAMP" => row
            .try_get::<time::OffsetDateTime, _>(idx)
            .map(|v| Value::Timestamp(crate::temporal::format_zoned(v))),
        "JSON" => row.try_get::<serde_json::Value, _>(idx).map(Value::Json),
        "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BINARY" | "VARBINARY" => {
            row.try_get::<Vec<u8>, _>(idx).map(Value::Bytes)
        }
        // TEXT, VARCHAR, CHAR, ENUM, SET and anything unrecognized. MySQL
        // renders most types as text, so this is a safe landing place.
        _ => row
            .try_get::<String, _>(idx)
            .map(Value::Text)
            .or_else(|_| row.try_get::<Vec<u8>, _>(idx).map(Value::Bytes)),
    }
    .unwrap_or(Value::Unsupported(type_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_use_backticks() {
        assert_eq!(MySqlDialect.quote_ident("my table"), "`my table`");
    }

    #[test]
    fn an_embedded_backtick_is_doubled() {
        // The classic injection seam for backtick quoting.
        assert_eq!(MySqlDialect.quote_ident("we`ird"), "`we``ird`");
    }

    #[test]
    fn mysql_is_presented_as_schema_less() {
        // A connection's database *is* its schema, so qualifying would let
        // generated SQL reach across databases.
        assert!(!MySqlDialect.supports_schemas());
        assert_eq!(MySqlDialect.qualify(Some("app"), "users"), "`users`");
    }

    #[test]
    fn blob_literals_use_the_x_prefix() {
        assert_eq!(MySqlDialect.quote_bytes(&[0xff, 0x00]), "X'ff00'");
    }

    #[test]
    fn pagination_wraps_the_original_query() {
        let out = MySqlDialect.paginate("SELECT * FROM t LIMIT 5", 10, 0);
        assert_eq!(
            out,
            "SELECT * FROM (SELECT * FROM t LIMIT 5\n) AS faro_q LIMIT 10"
        );
    }
}
