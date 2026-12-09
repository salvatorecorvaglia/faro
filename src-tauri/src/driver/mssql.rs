use super::mssql_pool::ConnectionManager;
use async_trait::async_trait;
use bb8::Pool;
use std::time::Instant;
use tiberius::ColumnData;
use tokio_util::sync::CancellationToken;

use super::catalog::{cell_int, cell_text, group_columns};
use super::dialect::{self, Dialect};
use super::Driver;
use crate::error::{FaroError, Result};
use crate::model::{
    ColumnDetail, ColumnInfo, ConnectionConfig, ExecResult, GuardedStatement, IndexInfo,
    QueryOutcome, ResultSet, SchemaInfo, SslMode, TableColumns, TableDetail, TableInfo, TableKind,
    TableRef, Value,
};

pub struct SqlServerDialect;

impl Dialect for SqlServerDialect {
    /// T-SQL adds `[bracketed]` identifiers, where a literal `]` is escaped by
    /// doubling. `\` has no special meaning in a literal.
    fn lex_rules(&self) -> crate::sql::LexRules {
        crate::sql::LexRules::TSQL
    }

    fn snapshot_eq(&self, column: &str, value: &Value, _type_name: &str) -> String {
        match value {
            Value::Float(_) => {
                let kind = if _type_name.eq_ignore_ascii_case("real") {
                    "REAL"
                } else {
                    "FLOAT"
                };
                format!("{column} = CAST({} AS {kind})", self.literal(value))
            }
            Value::Text(text) => {
                let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
                format!(
                    "CONVERT(VARBINARY(MAX), CONVERT(NVARCHAR(MAX), {column})) = {}",
                    self.quote_bytes(&bytes)
                )
            }
            _ => format!("{column} = {}", self.literal(value)),
        }
    }

    fn quote_ident(&self, ident: &str) -> String {
        dialect::quote_bracket(ident)
    }

    /// T-SQL's `TEXT` is a deprecated LOB type that cannot be used as a `CAST`
    /// target for comparison; `NVARCHAR(MAX)` is the modern equivalent.
    fn text_cast_type(&self) -> &'static str {
        "NVARCHAR(MAX)"
    }

    /// SQL Server has no `LIMIT`, and it will not accept the wrapping trick the
    /// other engines use.
    ///
    /// T-SQL rejects `ORDER BY` inside a derived table unless that same `SELECT`
    /// also has `TOP` or `OFFSET`. Wrapping arbitrary user SQL therefore breaks
    /// any query that sorts — and Faro cannot inject `TOP` into the inner text
    /// without parsing it.
    ///
    /// So with no offset the SQL is left completely alone; the row cap is
    /// applied by stopping the result stream instead, which works for every
    /// statement no matter how it is written. With an offset, `OFFSET ... FETCH`
    /// is *appended* rather than wrapped, which is the natural T-SQL form.
    fn paginate_generated(&self, sql: &str, limit: u64, offset: u64) -> String {
        self.paginate(sql, limit, offset)
    }

    fn paginate(&self, sql: &str, limit: u64, offset: u64) -> String {
        let trimmed = sql.trim().trim_end_matches(';');
        if offset == 0 {
            return trimmed.to_string();
        }

        // OFFSET/FETCH requires an ORDER BY. Only Faro-generated browse SQL
        // reaches this path, and its ORDER BY (if any) is at the top level, so
        // a simple check is exact here rather than merely a guess.
        let order = if has_top_level_order_by(trimmed) {
            String::new()
        } else {
            // Satisfies the parser without imposing an order.
            " ORDER BY (SELECT NULL)".to_string()
        };

        format!("{trimmed}{order} OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY")
    }

    fn quote_bytes(&self, bytes: &[u8]) -> String {
        // SQL Server binary literals are 0x-prefixed hex, not X'..'.
        let mut s = String::with_capacity(bytes.len() * 2 + 2);
        s.push_str("0x");
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    /// A bare `BEGIN` opens a statement block in T-SQL, not a transaction.
    fn begin_statement(&self) -> &'static str {
        "BEGIN TRANSACTION"
    }

    /// T-SQL writes booleans as `bit` values.
    fn bool_literal(&self, value: bool) -> &'static str {
        if value {
            "1"
        } else {
            "0"
        }
    }
}

/// SQL Server, via tiberius.
///
/// The asymmetric driver: tiberius is not sqlx, so it brings no pool and no
/// shared query API. `bb8` supplies the pooling and the tokio-util compat layer
/// over the socket. Everything below keeps the same shape as the other drivers
/// so nothing above the `Driver` trait can tell the difference.
pub struct SqlServerDriver {
    /// User SQL. Single connection, so session state is coherent.
    pool: Pool<ConnectionManager>,
    /// Catalog reads only, so schema browsing never queues behind a long query.
    meta: Pool<ConnectionManager>,
    managed: Pool<ConnectionManager>,
    dialect: SqlServerDialect,
    schema: String,
}

impl SqlServerDriver {
    pub async fn connect(config: &ConnectionConfig, password: Option<&str>) -> Result<Self> {
        let mut tds = tiberius::Config::new();
        tds.host(&config.host);
        tds.port(if config.port == 0 { 1433 } else { config.port });
        tds.authentication(tiberius::AuthMethod::sql_server(
            &config.username,
            password.unwrap_or_default(),
        ));
        if !config.database.is_empty() {
            tds.database(&config.database);
        }
        match config.ssl_mode {
            // What the setting says: no encryption. It used to fall in with
            // the arm below, which left tiberius at its default of *required*
            // encryption — so "Disable" failed against a server without TLS
            // and encrypted everywhere else, the opposite of what it offered.
            // A server that insists on encryption refuses this, which is the
            // honest outcome for a setting that asked for none.
            SslMode::Disable => tds.encryption(tiberius::EncryptionLevel::NotSupported),
            // SQL Server images ship a self-signed certificate, so requiring a
            // verified chain would refuse almost every local instance. These
            // modes still encrypt; verification is what is relaxed.
            SslMode::Prefer | SslMode::Require => tds.trust_cert(),
            // Verify modes leave tiberius at its default, which validates the
            // chain against the platform trust store. Previously every arm
            // called `trust_cert()`, so "Require" silently accepted any
            // certificate an attacker cared to present.
            SslMode::VerifyCa | SslMode::VerifyFull => {}
        }

        if config.read_only {
            // Belt and braces alongside Faro's own guard, same as the other
            // SQL engines — but weaker. T-SQL has no session-level
            // `SET TRANSACTION READ ONLY`, so this sets `ApplicationIntent=
            // ReadOnly` on the login instead. Azure SQL Database enforces it
            // server-side (writes fail with error 3906), and an Always On
            // listener uses it to route to a secondary that cannot write
            // regardless. A standalone, non-AG SQL Server — including the
            // Docker image used for local testing — simply ignores the flag
            // and accepts writes anyway, so for that deployment the lexical
            // guard in `sql.rs` remains the only line of defense.
            tds.readonly(true);
        }

        // Probe once directly before building the pool.
        //
        // bb8 retries a failing connection until its timeout expires and then
        // reports "Timed out in bb8", which buries the reason. A wrong password
        // or a database that does not exist should say so — SQL Server tells us
        // exactly that, and this is the only place the message survives.
        probe(&tds).await?;

        let build = |cfg: tiberius::Config| async move {
            Pool::builder()
                .max_size(1)
                .connection_timeout(std::time::Duration::from_secs(15))
                .build(ConnectionManager::new(cfg))
                .await
                .map_err(|e| FaroError::Connection(e.to_string()))
        };

        let pool = build(tds.clone()).await?;
        let meta = build(tds.clone()).await?;
        let managed = build(tds).await?;

        Ok(Self {
            pool,
            meta,
            managed,
            dialect: SqlServerDialect,
            // Faro browses the default schema. `dbo` is SQL Server's, and using
            // it explicitly keeps catalog queries scoped.
            schema: "dbo".to_string(),
        })
    }

    /// Run a query on `pool` and collect it into a `ResultSet`.
    ///
    /// Consumes the stream row by row and stops one past `limit`. That extra row
    /// is what proves truncation, and stopping there is what keeps the row cap
    /// cheap — `into_first_result()` would materialize every row of a large
    /// table before the cap could be applied.
    ///
    /// Open question worth revisiting with a live server: breaking early drops a
    /// `QueryStream` that still has tokens pending, and this pooled connection
    /// then goes back to bb8. `QueryStream` has no `Drop` impl, so nothing
    /// explicitly drains it. In practice this appears to be fine — bb8-tiberius'
    /// own `is_valid` issues `SELECT 1` and drops that stream unread too — but
    /// "appears to be fine" is not the same as verified, and a desynchronized
    /// connection would show up as one query returning another's rows.
    async fn fetch(pool: &Pool<ConnectionManager>, sql: &str, limit: u64) -> Result<ResultSet> {
        Self::fetch_pages(pool, sql, limit, None).await
    }

    async fn fetch_pages(
        pool: &Pool<ConnectionManager>,
        sql: &str,
        limit: u64,
        pages: Option<super::PageSender>,
    ) -> Result<ResultSet> {
        use futures::TryStreamExt;

        let started = Instant::now();
        let mut client = pool
            .get()
            .await
            .map_err(|e| FaroError::Connection(e.to_string()))?;

        let mut stream = client.simple_query(sql).await.map_err(map_err)?;

        let mut columns: Vec<ColumnInfo> = Vec::new();
        let mut data: Vec<Vec<Value>> = Vec::new();
        let mut budget = crate::budget::RowBudget::default();
        let mut seen = 0u64;

        let mut described = false;
        while let Some(item) = stream.try_next().await.map_err(map_err)? {
            let row = match item {
                // Column names come from the metadata token, which arrives
                // before any row — so a query matching nothing still shows its
                // headers instead of a blank grid that reads as broken.
                tiberius::QueryItem::Metadata(meta) => {
                    // A second metadata token opens a second result set, whose
                    // rows would be laid out under the first set's columns.
                    // The grid holds one set, so it stops at the first.
                    if described {
                        break;
                    }
                    described = true;
                    columns = meta
                        .columns()
                        .iter()
                        .map(|c| ColumnInfo {
                            name: c.name().to_string(),
                            type_name: format!("{:?}", c.column_type()).to_lowercase(),
                        })
                        .collect();
                    budget.columns(&columns)?;
                    continue;
                }
                tiberius::QueryItem::Row(row) => row,
            };

            if columns.is_empty() {
                columns = row
                    .columns()
                    .iter()
                    .map(|c| ColumnInfo {
                        name: c.name().to_string(),
                        type_name: format!("{:?}", c.column_type()).to_lowercase(),
                    })
                    .collect();
                budget.columns(&columns)?;
            }

            seen += 1;
            if seen > limit {
                break;
            }
            let row: Vec<Value> = row.cells().map(|(_, cell)| decode_value(cell)).collect();
            if let Some(sender) = &pages {
                if let Some(page) = super::take_full_page(&columns, &mut data, &mut budget, &row) {
                    sender.send(page).await.map_err(|_| FaroError::Cancelled)?;
                }
            }
            budget.push(&row)?;
            data.push(row);
        }

        Ok(ResultSet {
            columns,
            rows: data,
            truncated: seen > limit,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// The table as generated SQL names it, `[schema].[name]`.
    fn qualified(&self, table: &TableRef) -> String {
        self.dialect.qualify(
            Some(table.schema.as_deref().unwrap_or(&self.schema)),
            &table.name,
        )
    }

    /// The table's identity columns, with their seed and increment.
    async fn identity_columns(&self, table: &TableRef) -> Result<Vec<(String, String, String)>> {
        let schema = table.schema.clone().unwrap_or_else(|| self.schema.clone());
        let s_lit = self.dialect.literal(&Value::Text(schema));
        let t_lit = self.dialect.literal(&Value::Text(table.name.clone()));
        let rows = self
            .meta_rows(&format!(
                "SELECT ic.name, CAST(ic.seed_value AS NVARCHAR(40)), \
                        CAST(ic.increment_value AS NVARCHAR(40))
                 FROM sys.identity_columns ic
                 JOIN sys.tables t ON t.object_id = ic.object_id
                 JOIN sys.schemas s ON s.schema_id = t.schema_id
                 WHERE s.name = {s_lit} AND t.name = {t_lit}"
            ))
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    cell_text(r.first()),
                    cell_text(r.get(1)),
                    cell_text(r.get(2)),
                )
            })
            .collect())
    }

    /// Run catalog SQL and hand back the rows as text, which is all the
    /// information_schema queries below need.
    async fn meta_rows(&self, sql: &str) -> Result<Vec<Vec<Value>>> {
        Ok(Self::fetch(&self.meta, sql, u64::MAX).await?.rows)
    }
}

/// Statements that act on the session — its transaction, options or database
/// — and so must run as a batch of their own, not inside `sp_executesql`.
fn is_session_statement(sql: &str) -> bool {
    matches!(
        crate::sql::leading_word(sql).as_deref(),
        Some("BEGIN" | "COMMIT" | "ROLLBACK" | "SAVE" | "SET" | "USE")
    )
}

/// Whether `sql` calls a stored procedure, whose result set `execute` would
/// throw away.
fn is_procedure_call(sql: &str) -> bool {
    matches!(
        crate::sql::leading_word(sql).as_deref(),
        Some("EXEC" | "EXECUTE")
    )
}

/// Whether `sql` ends with an `ORDER BY` that belongs to its outermost query.
///
/// Checks the tail rather than searching the whole string: an `ORDER BY` inside
/// a subquery is followed by that subquery's closing paren, so it never lands
/// last. Good enough because only Faro-generated SQL reaches the offset path.
fn has_top_level_order_by(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    match lower.rfind("order by") {
        // Nothing but the sort key may follow, or the ORDER BY was nested.
        Some(index) => !lower[index..].contains(')'),
        None => false,
    }
}

/// Open one connection and throw it away, purely to surface a real error.
async fn probe(config: &tiberius::Config) -> Result<()> {
    let client = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        ConnectionManager::open(config.clone()),
    )
    .await
    .map_err(|_| FaroError::Connection("SQL Server connection timed out".into()))??;
    let _ = client.close().await;
    Ok(())
}

fn map_err(e: tiberius::error::Error) -> FaroError {
    match &e {
        tiberius::error::Error::Server(token) => FaroError::Database {
            message: token.message().to_string(),
            code: Some(token.code().to_string()),
        },
        _ => FaroError::Database {
            message: e.to_string(),
            code: None,
        },
    }
}

#[async_trait]
impl Driver for SqlServerDriver {
    async fn snapshot_session(&self) -> Result<Option<Box<dyn Driver>>> {
        let state = Self::fetch(
            &self.meta,
            "SELECT snapshot_isolation_state FROM sys.databases WHERE database_id = DB_ID()",
            1,
        )
        .await?;
        if state.rows.first().and_then(|row| row.first()) != Some(&Value::Int(1)) {
            return Ok(None);
        }
        let session = Self {
            pool: self.managed.clone(),
            meta: self.managed.clone(),
            managed: self.managed.clone(),
            dialect: SqlServerDialect,
            schema: self.schema.clone(),
        };
        session
            .execute(
                "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRANSACTION",
                CancellationToken::new(),
            )
            .await?;
        Ok(Some(Box::new(session)))
    }

    async fn end_snapshot(&self) -> Result<()> {
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|error| FaroError::Connection(error.to_string()))?;
        control(
            &mut client,
            "IF @@TRANCOUNT > 0 ROLLBACK; SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        )
        .await
    }

    async fn managed_session(&self) -> Result<Box<dyn Driver>> {
        Ok(Box::new(Self {
            pool: self.managed.clone(),
            meta: self.meta.clone(),
            managed: self.managed.clone(),
            dialect: SqlServerDialect,
            schema: self.schema.clone(),
        }))
    }

    async fn ping(&self) -> Result<()> {
        Self::fetch(&self.pool, "SELECT 1", 1).await.map(|_| ())
    }

    async fn list_schemas(&self) -> Result<Vec<SchemaInfo>> {
        let rows = self
            .meta_rows(
                "SELECT name FROM sys.schemas
                 WHERE name NOT IN ('sys', 'INFORMATION_SCHEMA')
                 ORDER BY name",
            )
            .await?;

        Ok(rows
            .iter()
            .map(|r| {
                let name = cell_text(r.first());
                SchemaInfo {
                    // db_* schemas are SQL Server's built-in database roles.
                    is_system: name.starts_with("db_") || name == "guest",
                    name,
                }
            })
            .collect())
    }

    async fn list_tables(&self, schema: Option<&str>) -> Result<Vec<TableInfo>> {
        let schema = schema.unwrap_or(&self.schema).to_string();
        let quoted = crate::model::Value::Text(schema.clone());
        let literal = self.dialect.literal(&quoted);

        // Row counts come from sys.dm_db_partition_stats, which is an estimate
        // maintained by the engine — a COUNT(*) per table would stall the tree.
        let rows = self
            .meta_rows(&format!(
                "SELECT t.name, 'TABLE' AS kind,
                        ISNULL(SUM(p.row_count), 0) AS est_rows
                 FROM sys.tables t
                 JOIN sys.schemas s ON s.schema_id = t.schema_id
                 LEFT JOIN sys.dm_db_partition_stats p
                        ON p.object_id = t.object_id AND p.index_id IN (0, 1)
                 WHERE s.name = {literal}
                 GROUP BY t.name
                 UNION ALL
                 SELECT v.name, 'VIEW', 0
                 FROM sys.views v
                 JOIN sys.schemas s ON s.schema_id = v.schema_id
                 WHERE s.name = {literal}
                 ORDER BY 1"
            ))
            .await?;

        Ok(rows
            .iter()
            .map(|r| {
                let kind = cell_text(r.get(1));
                TableInfo {
                    schema: Some(schema.clone()),
                    name: cell_text(r.first()),
                    kind: if kind == "VIEW" {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                    estimated_rows: Some(cell_int(r.get(2))),
                }
            })
            .collect())
    }

    async fn describe_table(&self, table: &TableRef) -> Result<TableDetail> {
        let schema = table.schema.clone().unwrap_or_else(|| self.schema.clone());
        let s_lit = self.dialect.literal(&Value::Text(schema.clone()));
        let t_lit = self.dialect.literal(&Value::Text(table.name.clone()));

        let col_rows = self
            .meta_rows(&format!(
                "SELECT c.COLUMN_NAME,
                        c.DATA_TYPE
                          + CASE WHEN c.CHARACTER_MAXIMUM_LENGTH IS NOT NULL
                                 THEN '(' + CASE WHEN c.CHARACTER_MAXIMUM_LENGTH = -1
                                                 THEN 'max'
                                                 ELSE CAST(c.CHARACTER_MAXIMUM_LENGTH AS VARCHAR) END + ')'
                                 ELSE '' END AS type_name,
                        c.IS_NULLABLE,
                        c.COLUMN_DEFAULT,
                        c.ORDINAL_POSITION
                 FROM INFORMATION_SCHEMA.COLUMNS c
                 WHERE c.TABLE_SCHEMA = {s_lit} AND c.TABLE_NAME = {t_lit}
                 ORDER BY c.ORDINAL_POSITION"
            ))
            .await?;

        if col_rows.is_empty() {
            return Err(FaroError::Database {
                message: format!("table \"{}\" not found", table.name),
                code: None,
            });
        }

        // Primary key columns in key order.
        let pk_rows = self
            .meta_rows(&format!(
                "SELECT k.COLUMN_NAME
                 FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS tc
                 JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE k
                      ON k.CONSTRAINT_NAME = tc.CONSTRAINT_NAME
                     AND k.TABLE_SCHEMA = tc.TABLE_SCHEMA
                 WHERE tc.CONSTRAINT_TYPE = 'PRIMARY KEY'
                   AND tc.TABLE_SCHEMA = {s_lit} AND tc.TABLE_NAME = {t_lit}
                 ORDER BY k.ORDINAL_POSITION"
            ))
            .await?;
        let primary_key: Vec<String> = pk_rows.iter().map(|r| cell_text(r.first())).collect();

        let fk_rows = self
            .meta_rows(&format!(
                "SELECT fk.name,
                        pc.name AS col,
                        rs.name AS ref_schema,
                        rt.name AS ref_table,
                        rc.name AS ref_col
                 FROM sys.foreign_keys fk
                 JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id
                 JOIN sys.tables t ON t.object_id = fk.parent_object_id
                 JOIN sys.schemas s ON s.schema_id = t.schema_id
                 JOIN sys.columns pc ON pc.object_id = t.object_id
                                    AND pc.column_id = fkc.parent_column_id
                 JOIN sys.tables rt ON rt.object_id = fk.referenced_object_id
                 JOIN sys.schemas rs ON rs.schema_id = rt.schema_id
                 JOIN sys.columns rc ON rc.object_id = rt.object_id
                                    AND rc.column_id = fkc.referenced_column_id
                 WHERE s.name = {s_lit} AND t.name = {t_lit}
                 ORDER BY fk.name, fkc.constraint_column_id"
            ))
            .await?;

        let foreign_keys = super::fk::group_foreign_keys(
            fk_rows
                .iter()
                .map(|r| super::fk::FkColumnRow {
                    group: cell_text(r.first()),
                    column: cell_text(r.get(1)),
                    referenced_schema: Some(cell_text(r.get(2))),
                    referenced_table: cell_text(r.get(3)),
                    referenced_column: Some(cell_text(r.get(4))),
                })
                .collect(),
            |name| name.clone(),
        );

        let idx_rows = self
            .meta_rows(&format!(
                "SELECT i.name,
                        CAST(i.is_unique AS INT),
                        CAST(i.is_primary_key AS INT),
                        CAST(CASE WHEN i.is_unique_constraint = 1 OR i.is_primary_key = 1
                                  THEN 1 ELSE 0 END AS INT) AS is_constraint,
                        c.name AS col
                 FROM sys.indexes i
                 JOIN sys.tables t ON t.object_id = i.object_id
                 JOIN sys.schemas s ON s.schema_id = t.schema_id
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id
                                          AND ic.index_id = i.index_id
                 JOIN sys.columns c ON c.object_id = t.object_id
                                   AND c.column_id = ic.column_id
                 WHERE s.name = {s_lit} AND t.name = {t_lit} AND i.name IS NOT NULL
                 ORDER BY i.name, ic.key_ordinal"
            ))
            .await?;

        let mut indexes: Vec<IndexInfo> = Vec::new();
        for r in &idx_rows {
            let name = cell_text(r.first());
            let column = cell_text(r.get(4));
            match indexes.iter_mut().find(|i| i.name == name) {
                Some(index) => index.columns.push(column),
                None => indexes.push(IndexInfo {
                    name,
                    columns: vec![column],
                    is_unique: cell_int(r.get(1)) == 1,
                    is_primary: cell_int(r.get(2)) == 1,
                    is_constraint: cell_int(r.get(3)) == 1,
                }),
            }
        }

        let is_view = self
            .meta_rows(&format!(
                "SELECT COUNT(*) FROM sys.views v
                 JOIN sys.schemas s ON s.schema_id = v.schema_id
                 WHERE s.name = {s_lit} AND v.name = {t_lit}"
            ))
            .await?
            .first()
            .map(|r| cell_int(r.first()) > 0)
            .unwrap_or(false);

        Ok(TableDetail {
            table: table.clone(),
            kind: if is_view {
                TableKind::View
            } else {
                TableKind::Table
            },
            columns: col_rows
                .iter()
                .map(|r| {
                    let name = cell_text(r.first());
                    ColumnDetail {
                        is_primary_key: primary_key.contains(&name),
                        name,
                        type_name: cell_text(r.get(1)),
                        nullable: cell_text(r.get(2)).eq_ignore_ascii_case("YES"),
                        default: match r.get(3) {
                            Some(Value::Null) | None => None,
                            other => Some(cell_text(other)),
                        },
                        ordinal: cell_int(r.get(4)) as i32,
                    }
                })
                .collect(),
            primary_key,
            foreign_keys,
            indexes,
        })
    }

    async fn schema_snapshot(&self, schema: Option<&str>) -> Result<Vec<TableColumns>> {
        let schema = schema.unwrap_or(&self.schema).to_string();
        let s_lit = self.dialect.literal(&Value::Text(schema.clone()));

        // One catalog query rather than four per table.
        let rows = self
            .meta_rows(&format!(
                "SELECT TABLE_NAME, COLUMN_NAME
                 FROM INFORMATION_SCHEMA.COLUMNS
                 WHERE TABLE_SCHEMA = {s_lit}
                 ORDER BY TABLE_NAME, ORDINAL_POSITION"
            ))
            .await?;

        Ok(group_columns(
            rows.iter()
                .map(|r| (cell_text(r.first()), cell_text(r.get(1)))),
            Some(schema),
        ))
    }

    async fn query(&self, sql: &str, limit: u64, cancel: CancellationToken) -> Result<ResultSet> {
        let paged = self
            .dialect
            .paginate(sql, crate::driver::probe_limit(limit), 0);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(FaroError::Cancelled),
            res = Self::fetch(&self.pool, &paged, limit) => res,
        }
    }

    async fn stream_query(
        &self,
        sql: &str,
        cancel: CancellationToken,
        pages: super::PageSender,
    ) -> Result<ResultSet> {
        tokio::select! { biased; _ = cancel.cancelled() => Err(FaroError::Cancelled), result = Self::fetch_pages(&self.pool, sql, u64::MAX, Some(pages)) => result }
    }

    async fn execute(&self, sql: &str, cancel: CancellationToken) -> Result<ExecResult> {
        let started = Instant::now();
        let owned = sql.to_string();

        let run = async {
            let mut client = self
                .pool
                .get()
                .await
                .map_err(|e| FaroError::Connection(e.to_string()))?;
            // Session-level statements go out as a plain batch. `execute`
            // wraps every statement in `sp_executesql`, and a statement that
            // changes the transaction count inside it fails with error 266 —
            // so a user's `BEGIN TRANSACTION … COMMIT` script failed, and so
            // did every restore that opened its own transaction. A `SET` or a
            // `USE` in there is scoped to that one call and silently undone.
            // A batch reports no row count, which for these is zero anyway.
            if is_session_statement(&owned) {
                client
                    .simple_query(owned.as_str())
                    .await
                    .map_err(map_err)?
                    .into_results()
                    .await
                    .map_err(map_err)?;
                return Ok(0);
            }
            let result = client.execute(&owned, &[]).await.map_err(map_err)?;
            Ok::<u64, FaroError>(result.rows_affected().iter().sum())
        };

        let rows_affected = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(FaroError::Cancelled),
            res = run => res?,
        };

        Ok(ExecResult {
            rows_affected,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// A procedure call is run as a query, so its result set is shown.
    ///
    /// The default classifier sends anything not led by `SELECT` & co. to
    /// `execute`, which reports a row count and discards rows — so `EXEC
    /// sp_who`, or any procedure returning a result set, showed only
    /// "N rows affected". A procedure that returns nothing still reports so.
    async fn run(&self, sql: &str, limit: u64, cancel: CancellationToken) -> Result<QueryOutcome> {
        if is_procedure_call(sql) {
            let rs = self.query(sql, limit, cancel).await?;
            return Ok(if rs.columns.is_empty() {
                QueryOutcome::Affected(ExecResult {
                    rows_affected: 0,
                    elapsed_ms: rs.elapsed_ms,
                })
            } else {
                QueryOutcome::Rows(rs)
            });
        }
        if super::returns_rows(sql) {
            self.query(sql, limit, cancel).await.map(QueryOutcome::Rows)
        } else {
            self.execute(sql, cancel).await.map(QueryOutcome::Affected)
        }
    }

    /// A `CREATE TABLE` that keeps each column's `IDENTITY(seed, increment)`.
    ///
    /// SQL Server keeps no DDL text, so the generic rebuild was used, and it
    /// dropped the identity property: the restored key column was a plain
    /// `int`, new rows got no value, and the dump's `IDENTITY_INSERT` could not
    /// even be switched on for a table without one.
    async fn table_ddl(&self, table: &TableRef) -> Result<Option<String>> {
        let mut detail = self.describe_table(table).await?;
        if detail.kind != TableKind::Table {
            return Ok(None);
        }
        for (column, seed, increment) in self.identity_columns(table).await? {
            if let Some(c) = detail.columns.iter_mut().find(|c| c.name == column) {
                c.type_name = format!("{} IDENTITY({seed}, {increment})", c.type_name);
                // An identity column has no DEFAULT of its own to carry over.
                c.default = None;
            }
        }
        Ok(Some(crate::transfer::backup::create_table_sql(
            &detail,
            &self.dialect,
        )))
    }

    /// Let the dump insert its own identity values.
    ///
    /// SQL Server refuses an explicit value for an identity column unless
    /// `IDENTITY_INSERT` is on for that table — so a dump of any table keyed
    /// on one failed to restore. It moves the identity on past the highest
    /// value inserted, so new rows continue from there.
    async fn pre_data_sql(&self, table: &TableRef) -> Result<Vec<String>> {
        Ok(if self.identity_columns(table).await?.is_empty() {
            Vec::new()
        } else {
            vec![format!("SET IDENTITY_INSERT {} ON;", self.qualified(table))]
        })
    }

    /// Switched off again straight after the table's rows: SQL Server allows
    /// it on for only one table per session at a time.
    async fn post_data_sql(&self, table: &TableRef) -> Result<Vec<String>> {
        Ok(if self.identity_columns(table).await?.is_empty() {
            Vec::new()
        } else {
            vec![format!(
                "SET IDENTITY_INSERT {} OFF;",
                self.qualified(table)
            )]
        })
    }

    async fn apply_transaction(&self, statements: &[GuardedStatement]) -> Result<u64> {
        if statements.is_empty() {
            return Ok(0);
        }

        let mut client = self
            .managed
            .get()
            .await
            .map_err(|e| FaroError::Connection(e.to_string()))?;

        control(&mut client, "BEGIN TRANSACTION").await?;

        let mut total = 0u64;
        for (index, stmt) in statements.iter().enumerate() {
            let affected: u64 = match client.execute(&stmt.sql, &[]).await {
                Ok(r) => r.rows_affected().iter().sum(),
                Err(e) => return Err(rollback(&mut client, map_err(e)).await),
            };

            if let Some(expected) = stmt.expect {
                if affected != expected {
                    // The same safety net as the other drivers: a statement that
                    // touched the wrong number of rows aborts the whole batch.
                    let guard =
                        super::tx::guard_error(index, Some(statements.len()), expected, affected);
                    return Err(rollback(&mut client, guard).await);
                }
            }
            total += affected;
        }

        // A failing COMMIT must still close the transaction.
        //
        // Returning `?` here dropped `client` straight back into the bb8 pool
        // with the transaction still open, holding its locks — and since the
        // pool has `max_size(1)`, that is the connection every later command
        // gets.
        if let Err(e) = control(&mut client, "COMMIT").await {
            return Err(rollback(&mut client, e).await);
        }

        Ok(total)
    }

    /// Apply an import's statements as they arrive, in one transaction.
    ///
    /// The default buffered every statement first — the whole file, as SQL
    /// text, in memory — which is what the streaming import exists to avoid.
    /// The pool's one connection is held for the duration, as
    /// `apply_transaction` holds it, so nothing else lands inside the open
    /// transaction.
    async fn apply_streaming_cancelled(
        &self,
        mut chunks: tokio::sync::mpsc::Receiver<crate::model::ApplyChunk>,
        cancel: CancellationToken,
    ) -> Result<u64> {
        use crate::model::ApplyChunk;

        if cancel.is_cancelled() {
            return Err(FaroError::Cancelled);
        }
        let mut client = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(FaroError::Cancelled),
            client = self.managed.get() => client.map_err(|e| FaroError::Connection(e.to_string()))?,
        };
        control(&mut client, "BEGIN TRANSACTION").await?;

        let mut total = 0u64;
        let mut index = 0usize;
        let mut done = false;
        while let Some(chunk) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(rollback(&mut client, FaroError::Cancelled).await),
            chunk = chunks.recv() => chunk,
        } {
            let batch = match chunk {
                ApplyChunk::Batch(batch) => batch,
                ApplyChunk::Done => {
                    done = true;
                    break;
                }
            };
            for stmt in &batch {
                if cancel.is_cancelled() {
                    return Err(rollback(&mut client, FaroError::Cancelled).await);
                }
                let affected: u64 = match client.execute(&stmt.sql, &[]).await {
                    Ok(r) => r.rows_affected().iter().sum(),
                    Err(e) => return Err(rollback(&mut client, map_err(e)).await),
                };
                if let Some(expected) = stmt.expect {
                    if affected != expected {
                        let guard = super::tx::guard_error(index, None, expected, affected);
                        return Err(rollback(&mut client, guard).await);
                    }
                }
                total += affected;
                index += 1;
            }
        }

        // Only an explicit `Done` earns a commit; a sender dropped without one
        // means the reader failed partway through the file.
        if cancel.is_cancelled() {
            return Err(rollback(&mut client, FaroError::Cancelled).await);
        }
        if !done {
            let cause = FaroError::Other(
                "the source could not be read to the end, so nothing was applied".into(),
            );
            return Err(rollback(&mut client, cause).await);
        }
        if let Err(e) = control(&mut client, "COMMIT").await {
            return Err(rollback(&mut client, e).await);
        }
        Ok(total)
    }

    fn dialect(&self) -> &dyn Dialect {
        &self.dialect
    }

    async fn close(&self) {
        // bb8 closes its connections when the pool is dropped; there is no
        // explicit shutdown reachable through a shared reference.
    }
}

/// Run a transaction-control statement and consume its result stream.
///
/// Draining is not optional. `simple_query` sends the request and hands back a
/// `QueryStream`; the statement is not complete until that stream is consumed,
/// and dropping it unread leaves the response tokens sitting in the socket for
/// whoever borrows this pooled connection next.
async fn control(
    client: &mut bb8::PooledConnection<'_, ConnectionManager>,
    sql: &'static str,
) -> Result<()> {
    client
        .simple_query(sql)
        .await
        .map_err(map_err)?
        .into_results()
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Roll the transaction back, preserving `cause` as the error the user sees.
///
/// A failing rollback is reported alongside the original cause rather than
/// swallowed: it means the connection is in an unknown state with a transaction
/// possibly still open and holding locks, which the user needs to know about.
/// The cause comes first because it is what they were trying to do.
async fn rollback(
    client: &mut bb8::PooledConnection<'_, ConnectionManager>,
    cause: FaroError,
) -> FaroError {
    match control(client, "ROLLBACK").await {
        Ok(()) => cause,
        Err(e) => FaroError::Other(format!(
            "{cause}\n\nThe rollback then failed too ({e}). \
             This connection may still hold an open transaction — \
             disconnect and reconnect before making further changes."
        )),
    }
}

/// Decode one cell into the engine-agnostic `Value`.
fn decode_value(cell: &ColumnData<'static>) -> Value {
    match cell {
        ColumnData::U8(v) => v.map(|x| Value::Int(x as i64)).unwrap_or(Value::Null),
        ColumnData::I16(v) => v.map(|x| Value::Int(x as i64)).unwrap_or(Value::Null),
        ColumnData::I32(v) => v.map(|x| Value::Int(x as i64)).unwrap_or(Value::Null),
        ColumnData::I64(v) => v.map(Value::Int).unwrap_or(Value::Null),
        ColumnData::F32(v) => v.map(|x| Value::Float(x as f64)).unwrap_or(Value::Null),
        ColumnData::F64(v) => v.map(Value::Float).unwrap_or(Value::Null),
        ColumnData::Bit(v) => v.map(Value::Bool).unwrap_or(Value::Null),
        ColumnData::String(v) => v
            .as_ref()
            .map(|s| Value::Text(s.to_string()))
            .unwrap_or(Value::Null),
        ColumnData::Guid(v) => v.map(|g| Value::Uuid(g.to_string())).unwrap_or(Value::Null),
        ColumnData::Binary(v) => v
            .as_ref()
            .map(|b| Value::Bytes(b.to_vec()))
            .unwrap_or(Value::Null),
        // Rendered rather than converted: DECIMAL/MONEY must not pass through
        // f64, which would round anything past 15 significant digits.
        ColumnData::Numeric(v) => v
            .map(|n| Value::Decimal(n.to_string()))
            .unwrap_or(Value::Null),
        ColumnData::Xml(v) => v
            .as_ref()
            .map(|x| Value::Text(x.to_string()))
            .unwrap_or(Value::Null),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            decode_temporal(cell, TemporalKind::Timestamp)
        }
        // Decode the stored UTC offset alongside the local date and time.
        ColumnData::DateTimeOffset(_) => decode_temporal(cell, TemporalKind::TimestampTz),
        ColumnData::Date(_) => decode_temporal(cell, TemporalKind::Date),
        ColumnData::Time(_) => decode_temporal(cell, TemporalKind::Time),
    }
}

enum TemporalKind {
    Date,
    Time,
    Timestamp,
    /// `datetimeoffset`: a timestamp that knows its UTC offset.
    TimestampTz,
}

/// Decode a temporal column through Tiberius, preserving SQL NULL and decode errors.
fn decode_temporal(cell: &ColumnData<'static>, kind: TemporalKind) -> Value {
    use tiberius::FromSql;
    use time::{Date, OffsetDateTime, PrimitiveDateTime, Time};

    /// `Ok(None)` is a real SQL NULL; `Err` is a decode failure.
    fn resolve<T>(
        decoded: std::result::Result<Option<T>, tiberius::error::Error>,
        type_name: &str,
        render: impl Fn(T) -> Value,
    ) -> Value {
        match decoded {
            Ok(Some(v)) => render(v),
            Ok(None) => Value::Null,
            Err(_) => Value::Unsupported(type_name.to_string()),
        }
    }

    match kind {
        TemporalKind::Date => resolve(Date::from_sql(cell), "date", |d| Value::Date(d.to_string())),
        TemporalKind::Time => resolve(Time::from_sql(cell), "time", |t| {
            Value::Time(crate::temporal::format_time(t))
        }),
        TemporalKind::Timestamp => resolve(PrimitiveDateTime::from_sql(cell), "datetime2", |t| {
            Value::Timestamp(crate::temporal::format_timestamp(t))
        }),
        // Rendered RFC 3339 so the offset survives into the UI and any dump,
        // matching what the Postgres driver does for `timestamptz`.
        TemporalKind::TimestampTz => {
            resolve(OffsetDateTime::from_sql(cell), "datetimeoffset", |t| {
                Value::Timestamp(crate::temporal::format_zoned(t))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_use_brackets_and_escape_them() {
        assert_eq!(SqlServerDialect.quote_ident("my table"), "[my table]");
        // A literal ] is escaped by doubling; without this an identifier could
        // break out of its own brackets.
        assert_eq!(SqlServerDialect.quote_ident("we]ird"), "[we]]ird]");
    }

    #[test]
    fn pagination_without_an_offset_leaves_the_sql_untouched() {
        // Wrapping would break any ORDER BY the caller wrote, so the row cap is
        // applied by stopping the result stream instead.
        let out = SqlServerDialect.paginate("SELECT * FROM t ORDER BY a", 10, 0);
        assert_eq!(out, "SELECT * FROM t ORDER BY a");
    }

    #[test]
    fn pagination_with_an_offset_appends_offset_fetch() {
        let out = SqlServerDialect.paginate("SELECT * FROM t ORDER BY a", 10, 20);
        assert_eq!(
            out,
            "SELECT * FROM t ORDER BY a OFFSET 20 ROWS FETCH NEXT 10 ROWS ONLY"
        );
    }

    #[test]
    fn pagination_supplies_an_order_by_when_the_query_has_none() {
        // OFFSET/FETCH is a syntax error without ORDER BY.
        let out = SqlServerDialect.paginate("SELECT * FROM t", 10, 20);
        assert!(out.contains("ORDER BY (SELECT NULL)"), "{out}");
        assert!(
            out.ends_with("OFFSET 20 ROWS FETCH NEXT 10 ROWS ONLY"),
            "{out}"
        );
    }

    #[test]
    fn pagination_strips_a_trailing_semicolon() {
        let out = SqlServerDialect.paginate("SELECT 1;", 5, 0);
        assert_eq!(out, "SELECT 1");
    }

    #[test]
    fn a_nested_order_by_does_not_count_as_top_level() {
        // Skipping our own ORDER BY here would make OFFSET/FETCH a syntax error.
        assert!(!has_top_level_order_by(
            "SELECT * FROM (SELECT 1 ORDER BY a) q"
        ));
        assert!(has_top_level_order_by("SELECT * FROM t ORDER BY a"));
        assert!(!has_top_level_order_by("SELECT * FROM t"));
    }

    #[test]
    fn booleans_are_written_as_bits() {
        // `TRUE` is an identifier in T-SQL, so a dump using it did not restore.
        assert_eq!(SqlServerDialect.literal(&Value::Bool(true)), "1");
        assert_eq!(SqlServerDialect.literal(&Value::Bool(false)), "0");
    }

    #[test]
    fn binary_literals_use_the_0x_prefix() {
        // X'..' is MySQL/SQLite syntax and a syntax error here.
        assert_eq!(SqlServerDialect.quote_bytes(&[0xde, 0xad]), "0xdead");
    }

    #[test]
    fn schema_qualification_uses_brackets() {
        assert_eq!(
            SqlServerDialect.qualify(Some("dbo"), "users"),
            "[dbo].[users]"
        );
    }
}
