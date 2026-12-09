//! Built-in backup and restore.
//!
//! Faro generates dumps itself rather than shelling out to `pg_dump` or
//! `mysqldump`. That keeps the promise of no setup — it works the same on every
//! engine and every machine, with nothing to install — at the cost of being
//! slower on very large databases and not capturing every exotic server-side
//! object. See the README for the honest limits.
//!
//! One important constraint: type names in the generated DDL are the source
//! engine's own (`int8`, `VARCHAR(50)`, `uniqueidentifier`). A dump therefore
//! restores into the same engine, not across engines. Rewriting types between
//! dialects would be guesswork, and guessing wrong about a column type is worse
//! than declining.

use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::driver::{Dialect, Driver};
use crate::error::{FaroError, Result};
use crate::model::{TableDetail, TableKind, TableRef};
use crate::sql;

/// Rows per generated `INSERT`. Large enough that restore is not one statement
/// per row, small enough that a single statement stays parseable by every
/// engine's limits.
const ROWS_PER_INSERT: usize = 200;

/// Rows fetched per query while walking a table.
const FETCH_BATCH: u64 = 2_000;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupOptions {
    /// Tables to include. Empty means every table in the schema.
    #[serde(default)]
    pub tables: Vec<TableRef>,
    #[serde(default = "default_true")]
    pub include_schema: bool,
    #[serde(default = "default_true")]
    pub include_data: bool,
    /// Emit `DROP TABLE IF EXISTS` before each `CREATE`.
    #[serde(default)]
    pub drop_existing: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupResult {
    pub tables: usize,
    pub rows: u64,
    pub bytes: u64,
    pub path: String,
    pub consistent_snapshot: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupProgress {
    pub table: String,
    pub table_index: usize,
    pub table_count: usize,
    pub rows_written: u64,
}

/// Write a dump of `tables` to `path`.
///
/// `on_progress` is called per batch so the UI can show a progress bar; a
/// backup of a large table is otherwise indistinguishable from a hang.
///
/// `cancel` is checked between tables and threaded into each table's row
/// fetches, so a backup of many (or very large) tables can be stopped rather
/// than run to completion regardless of what the caller wants. Catalog calls
/// per table (`describe_table`, `table_ddl`) are not cancellable — the
/// `Driver` trait does not accept a token there — but those are cheap
/// metadata reads, not the source of a runaway backup.
pub async fn write_backup(
    driver: &dyn Driver,
    path: &std::path::Path,
    options: &BackupOptions,
    cancel: tokio_util::sync::CancellationToken,
    on_progress: impl FnMut(BackupProgress) + Send,
) -> Result<BackupResult> {
    write_backup_with_consistency(driver, path, options, cancel, false, on_progress).await
}

pub async fn write_backup_with_consistency(
    driver: &dyn Driver,
    path: &std::path::Path,
    options: &BackupOptions,
    cancel: tokio_util::sync::CancellationToken,
    consistent_snapshot: bool,
    mut on_progress: impl FnMut(BackupProgress) + Send,
) -> Result<BackupResult> {
    let dialect = driver.dialect();

    // A `.sql` dump of a document store would restore nowhere, so this declines
    // rather than writing a file that only looks like a backup.
    if !dialect.is_sql() {
        return Err(FaroError::Other(
            "Backup produces a SQL dump, which does not apply to this database. \
             Export a collection to JSON instead."
                .into(),
        ));
    }

    // Resolve the table list up front so progress can report a total.
    let tables = if options.tables.is_empty() {
        driver
            .list_tables(None)
            .await?
            .into_iter()
            // Views hold no data of their own and their definitions are
            // engine-specific text Faro does not currently read back.
            .filter(|t| t.kind == TableKind::Table)
            .map(|t| TableRef {
                schema: t.schema,
                name: t.name,
            })
            .collect()
    } else {
        options.tables.clone()
    };

    if tables.is_empty() {
        return Err(FaroError::Other("no tables selected to back up".into()));
    }

    // Written aside and moved into place at the end, so a backup that fails or
    // is cancelled leaves no file that looks like a finished one.
    let mut writer = super::writer::DiskWriter::new(path.to_path_buf(), cancel.clone());
    let mut out = super::writer::Buffer::default();

    writeln!(out, "-- Faro backup")?;
    writeln!(
        out,
        "-- Generated {}",
        crate::temporal::format_zoned(time::OffsetDateTime::now_utc())
    )?;
    writeln!(
        out,
        "-- Data consistency: {}",
        if consistent_snapshot {
            "consistent read snapshot"
        } else {
            "best effort; concurrent changes may appear"
        }
    )?;
    writeln!(
        out,
        "-- Type names are the source engine's own, so restore into the same engine."
    )?;
    writeln!(out)?;

    let mut details = Vec::with_capacity(tables.len());
    for table in &tables {
        details.push(driver.describe_table(table).await?);
    }

    // Order parents before children. Without this, a child table's rows are
    // inserted before the parent rows they reference and the restore fails on a
    // foreign key — which is exactly what happens with a plain alphabetical
    // order, where `book_stores` precedes `books`.
    details = order_by_dependency(details);

    // Which tables were written from the engine's own DDL. Recorded here so the
    // secondary-object pass below does not have to ask again — that second
    // `table_ddl` call was a wasted round trip per table.
    let mut used_native_ddl = vec![false; details.len()];

    // Schema first, all of it, before any data. A restore then has every table
    // in place before the first insert, so table order cannot break a
    // foreign key.
    if options.include_schema {
        if options.drop_existing {
            for stmt in drop_statements(&details, dialect) {
                writeln!(out, "{stmt}")?;
                writer.write(out.take()).await?;
            }
        }
        for (index, detail) in details.iter().enumerate() {
            // Prefer the engine's own DDL where it keeps one — it preserves
            // constraints a column-by-column rebuild cannot express.
            let ddl = match driver.table_ddl(&detail.table).await? {
                Some(native) => {
                    used_native_ddl[index] = true;
                    native
                }
                None => create_table_sql(detail, dialect),
            };
            writeln!(out, "{ddl}")?;
            writer.write(out.take()).await?;
        }
    }

    let mut total_rows = 0u64;
    if options.include_data {
        for (index, detail) in details.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(FaroError::Cancelled);
            }
            // Each table's rows sit between its own pre- and post-data
            // statements: SQL Server allows `IDENTITY_INSERT` on for only one
            // table at a time, so it has to be switched off again before the
            // next table's rows begin.
            for stmt in driver.pre_data_sql(&detail.table).await? {
                writeln!(out, "{stmt}")?;
                writer.write(out.take()).await?;
            }
            let written = write_table_data(
                driver,
                &mut out,
                &mut writer,
                detail,
                dialect,
                cancel.clone(),
                |rows| {
                    on_progress(BackupProgress {
                        table: detail.table.name.clone(),
                        table_index: index,
                        table_count: details.len(),
                        rows_written: rows,
                    });
                },
            )
            .await?;
            for stmt in driver.post_data_sql(&detail.table).await? {
                writeln!(out, "{stmt}")?;
                writer.write(out.take()).await?;
            }
            total_rows += written;
        }
    } else if options.include_schema {
        // No rows, but what follows them still applies to an empty table —
        // a Postgres identity column returned to ALWAYS, for one.
        for detail in &details {
            for stmt in driver.post_data_sql(&detail.table).await? {
                writeln!(out, "{stmt}")?;
                writer.write(out.take()).await?;
            }
        }
    }

    // Indexes and foreign keys last: inserting into an unindexed table is much
    // faster, and every referenced row exists by the time constraints apply.
    //
    // What native DDL already covers varies by engine, so what may be re-emitted
    // does too. Foreign keys are inline in every engine's own `CREATE TABLE`, so
    // the `ALTER TABLE` form is always redundant there. Indexes are inline only
    // where the dialect says so — MySQL lists them as `KEY name (col)`, and
    // emitting `CREATE INDEX` for those failed the restore with "Duplicate key
    // name", while SQLite keeps them as separate objects that still need it.
    if options.include_schema {
        let skip_indexes = dialect.native_ddl_includes_indexes();
        let skip_foreign_keys = dialect.native_ddl_includes_foreign_keys();
        for (index, detail) in details.iter().enumerate() {
            let native = used_native_ddl[index];
            for stmt in secondary_objects_sql(detail, dialect) {
                let redundant = native
                    && ((skip_foreign_keys && stmt.starts_with("ALTER TABLE"))
                        || (skip_indexes && stmt.contains("INDEX")));
                if redundant {
                    continue;
                }
                writeln!(out, "{stmt}")?;
                writer.write(out.take()).await?;
            }
        }
    }

    writer.write(out.take()).await?;
    let bytes = writer.finish().await?;

    Ok(BackupResult {
        tables: details.len(),
        rows: total_rows,
        bytes,
        path: path.to_string_lossy().into_owned(),
        consistent_snapshot,
    })
}

/// Page through a table, emitting batched `INSERT`s.
async fn write_table_data(
    driver: &dyn Driver,
    out: &mut super::writer::Buffer,
    writer: &mut super::writer::DiskWriter,
    detail: &TableDetail,
    dialect: &dyn Dialect,
    cancel: tokio_util::sync::CancellationToken,
    on_batch: impl FnMut(u64) + Send,
) -> Result<u64> {
    let qualified = dialect.qualify(detail.table.schema.as_deref(), &detail.table.name);
    // Columns the engine computes are left out: an INSERT may not supply them,
    // and the restored table computes them again.
    let generated = driver.generated_columns(&detail.table).await?;
    let stored: Vec<&crate::model::ColumnDetail> = detail
        .columns
        .iter()
        .filter(|c| !generated.contains(&c.name))
        .collect();
    let columns: Vec<String> = stored
        .iter()
        .map(|c| dialect.quote_ident(&c.name))
        .collect();
    let prefix = format!("INSERT INTO {qualified} ({}) VALUES", columns.join(", "));
    // Read through the dialect, which may render a column in a form that
    // restores more faithfully than its decoded value; see `dump_column`.
    let select_list: Vec<String> = stored.iter().map(|c| dialect.dump_column(c)).collect();

    writeln!(out, "\n-- Data for {}", detail.table.name)?;

    // Paged in a stable order — a partition of the table rather than a
    // resample — and by key where the table has one; see `walk_pages`.
    let prefix = &prefix;
    let (_, _, total, _) = crate::transfer::export::walk_pages_fold(
        driver,
        detail,
        &select_list.join(", "),
        FETCH_BATCH,
        cancel,
        (out, writer, 0u64, on_batch),
        move |(out, writer, mut total, mut on_batch), page| async move {
            if page.rows.is_empty() {
                return Ok((out, writer, total, on_batch));
            }

            // A value Faro could not decode would be dumped as its type name
            // and restored as that string — a backup that silently is not
            // the table.
            for row in &page.rows {
                crate::transfer::export::reject_unsupported(&page.columns, row).map_err(|e| {
                    FaroError::Other(format!("Backup of \"{}\" stopped. {e}", detail.table.name))
                })?;
            }

            for chunk in page.rows.chunks(ROWS_PER_INSERT) {
                let tuples: Vec<String> = chunk
                    .iter()
                    .map(|row| {
                        let values: Vec<String> = row.iter().map(|v| dialect.literal(v)).collect();
                        format!("({})", values.join(", "))
                    })
                    .collect();
                writeln!(out, "{prefix}\n{};", tuples.join(",\n"))?;
            }

            total += page.rows.len() as u64;
            on_batch(total);
            writer.write(out.take()).await?;
            Ok((out, writer, total, on_batch))
        },
    )
    .await?;

    Ok(total)
}

/// `DROP TABLE IF EXISTS` for every table, children before parents.
///
/// `details` arrives parent-first, the order creation needs. Dropping in that
/// same order — as each `DROP` used to sit just before its own `CREATE` — tried
/// to drop a parent while its children still referenced it, which every engine
/// enforcing foreign keys refuses, so restoring over an existing schema failed
/// on its first statement.
pub fn drop_statements(details: &[TableDetail], dialect: &dyn Dialect) -> Vec<String> {
    details
        .iter()
        .rev()
        .map(|d| {
            format!(
                "DROP TABLE IF EXISTS {};",
                dialect.qualify(d.table.schema.as_deref(), &d.table.name)
            )
        })
        .collect()
}

/// Generate `CREATE TABLE` from a table's columns and primary key.
pub fn create_table_sql(detail: &TableDetail, dialect: &dyn Dialect) -> String {
    let mut lines: Vec<String> = detail
        .columns
        .iter()
        .map(|c| {
            let mut line = format!("  {} {}", dialect.quote_ident(&c.name), c.type_name);
            if !c.nullable {
                line.push_str(" NOT NULL");
            }
            if let Some(default) = &c.default {
                // Defaults keep the engine's own syntax (`now()`,
                // `nextval(...)`) rather than being reinterpreted — but a
                // function call has to be parenthesised to be accepted back.
                line.push_str(&format!(" DEFAULT {}", wrap_default(default)));
            }
            line
        })
        .collect();

    if !detail.primary_key.is_empty() {
        let keys: Vec<String> = detail
            .primary_key
            .iter()
            .map(|k| dialect.quote_ident(k))
            .collect();
        lines.push(format!("  PRIMARY KEY ({})", keys.join(", ")));
    }

    format!(
        "CREATE TABLE {} (\n{}\n);",
        dialect.qualify(detail.table.schema.as_deref(), &detail.table.name),
        lines.join(",\n")
    )
}

/// Sort tables so every table follows the ones its foreign keys point at.
///
/// A topological sort over the foreign-key graph, restricted to the tables in
/// the dump — a reference to a table that is not being backed up cannot
/// constrain the order. Self-references are ignored, since a table cannot
/// precede itself.
///
/// Circular references between tables have no valid order; those tables are
/// appended in their original order rather than dropped. The restore may then
/// need foreign keys deferred, which is unavoidable for a genuine cycle.
fn order_by_dependency(details: Vec<TableDetail>) -> Vec<TableDetail> {
    let names: Vec<String> = details.iter().map(|d| d.table.name.clone()).collect();

    // Dependencies of each table, by index, kept only for tables in this dump.
    let deps: Vec<Vec<usize>> = details
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let mut out: Vec<usize> = d
                .foreign_keys
                .iter()
                .filter_map(|fk| names.iter().position(|n| *n == fk.referenced_table.name))
                .filter(|&target| target != i)
                .collect();
            out.sort_unstable();
            out.dedup();
            out
        })
        .collect();

    let count = details.len();
    let mut placed = vec![false; count];
    let mut order: Vec<usize> = Vec::with_capacity(count);

    // Take every table whose dependencies are already placed, one level at a
    // time, until no more can be placed.
    loop {
        let ready: Vec<usize> = (0..count)
            .filter(|&i| !placed[i] && deps[i].iter().all(|&d| placed[d]))
            .collect();
        if ready.is_empty() {
            break;
        }
        for i in ready {
            placed[i] = true;
            order.push(i);
        }
    }

    // Anything left is part of a cycle.
    order.extend((0..count).filter(|&i| !placed[i]));

    let mut slots: Vec<Option<TableDetail>> = details.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

/// Parenthesise a `DEFAULT` unless it is already a bare literal.
///
/// SQLite reports `DEFAULT (datetime('now'))` as `datetime('now')`, stripping
/// the parentheses it then requires back — emitting it verbatim is a syntax
/// error. Wrapping is accepted for expressions by both SQLite and Postgres, so
/// anything that is not obviously a literal gets parentheses.
fn wrap_default(default: &str) -> String {
    let t = default.trim();

    if t.is_empty() {
        return t.to_string();
    }
    // Already parenthesised.
    if t.starts_with('(') && t.ends_with(')') {
        return t.to_string();
    }
    // A quoted string literal.
    if t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2 {
        return t.to_string();
    }
    // A number, with optional sign and decimal point.
    let numeric_body = t.strip_prefix('-').unwrap_or(t);
    if !numeric_body.is_empty() && numeric_body.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return t.to_string();
    }
    // A keyword literal.
    if matches!(
        t.to_ascii_uppercase().as_str(),
        "NULL" | "TRUE" | "FALSE" | "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME"
    ) {
        return t.to_string();
    }

    format!("({t})")
}

/// Indexes and foreign keys, emitted after the data is loaded.
pub fn secondary_objects_sql(detail: &TableDetail, dialect: &dyn Dialect) -> Vec<String> {
    let qualified = dialect.qualify(detail.table.schema.as_deref(), &detail.table.name);
    let mut out = Vec::new();

    for index in &detail.indexes {
        // Constraint-backed indexes are created by the table definition, not by
        // CREATE INDEX. Re-emitting one either duplicates it or, on SQLite,
        // fails outright because the name is reserved.
        if index.is_primary || index.is_constraint || index.columns.is_empty() {
            continue;
        }
        let columns: Vec<String> = index
            .columns
            .iter()
            .map(|c| dialect.quote_ident(c))
            .collect();
        out.push(format!(
            "CREATE {}INDEX {} ON {} ({});",
            if index.is_unique { "UNIQUE " } else { "" },
            dialect.quote_ident(&index.name),
            qualified,
            columns.join(", ")
        ));
    }

    for fk in &detail.foreign_keys {
        if fk.columns.is_empty() || fk.referenced_columns.is_empty() {
            continue;
        }
        let local: Vec<String> = fk.columns.iter().map(|c| dialect.quote_ident(c)).collect();
        let remote: Vec<String> = fk
            .referenced_columns
            .iter()
            .map(|c| dialect.quote_ident(c))
            .collect();
        out.push(format!(
            "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({});",
            qualified,
            dialect.quote_ident(&fk.name),
            local.join(", "),
            dialect.qualify(
                fk.referenced_table.schema.as_deref(),
                &fk.referenced_table.name
            ),
            remote.join(", ")
        ));
    }

    out
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    pub statements: usize,
    pub failed: usize,
    /// Messages from statements that failed, when not stopping on error.
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreOptions {
    /// Abort at the first failure. On by default: a restore that limps past
    /// errors leaves a database nobody can trust.
    #[serde(default = "default_true")]
    pub stop_on_error: bool,
}

/// Describe what happened to the statements already run, when a restore
/// stops partway — either because `stop_on_error` hit a failure, or because
/// the caller cancelled. Both abandon the rest of the script and need to say
/// the same thing about what is left applied, so the rollback attempt and its
/// wording live in exactly one place.
async fn abort_outcome(driver: &dyn Driver, atomic: bool, applied: usize, total: usize) -> String {
    if !atomic {
        return format!("{applied} of {total} statements had run and remain applied.");
    }
    match driver.rollback().await {
        Ok(_) => "Nothing was applied — the database is as it was.".to_string(),
        // Say so plainly. Believing a failed restore left no trace, when it
        // did, is worse than knowing it is half-applied.
        Err(e) => format!(
            "The rollback then failed too ({e}), so {applied} statements \
             may remain applied. Check the database before retrying."
        ),
    }
}

/// Execute a dump file against a connection.
///
/// Statements are split with the same lexer the editor uses, so dollar-quoted
/// bodies and embedded semicolons survive.
///
/// `cancel` is threaded into each statement's `execute`, so a slow statement
/// can be interrupted mid-flight, not just skipped between statements. It
/// stops the restore unconditionally — unlike a statement failure, cancelling
/// is a direct request from the user and is honoured regardless of
/// `stop_on_error`. `BEGIN`/`ROLLBACK`/`COMMIT` deliberately use a fresh,
/// non-cancellable token: those are near-instant, and interrupting a rollback
/// partway could leave the database worse off than letting it finish.
pub async fn restore(
    driver: &dyn Driver,
    script: &str,
    options: &RestoreOptions,
    cancel: tokio_util::sync::CancellationToken,
    on_progress: impl FnMut(usize, usize),
) -> Result<RestoreResult> {
    // Comment-only fragments survive the split — the dump's own header is one.
    // Dropping them here means the count reported to the user is the number of
    // statements that will actually run, and that a file of nothing but
    // comments is correctly recognized as having no SQL in it.
    let rules = driver.dialect().lex_rules();
    let statements = sql::executable_statements(script, rules);
    let total = statements.len();
    let explicit_transactions = statements
        .iter()
        .any(|statement| controls_transaction(statement, rules));
    restore_statements(
        driver,
        futures::stream::iter(statements.into_iter().map(Ok)),
        total,
        explicit_transactions,
        options,
        cancel,
        on_progress,
    )
    .await
}

fn controls_transaction(statement: &str, rules: sql::LexRules) -> bool {
    let words = sql::bare_words_up_to(statement, rules, 2, false);
    matches!(
        words.first().map(String::as_str),
        Some("BEGIN" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE")
    ) || (words.first().is_some_and(|word| word == "START")
        && words.get(1).is_some_and(|word| word == "TRANSACTION"))
}

pub(crate) struct PreparedDump {
    file: std::fs::File,
    rules: sql::LexRules,
    explicit_transactions: bool,
    pub total: usize,
    pub bytes: u64,
    pub has_schema: bool,
    pub first_lines: Vec<String>,
}

pub(crate) async fn prepare_dump(
    path: std::path::PathBuf,
    rules: sql::LexRules,
    prepare_cancel: tokio_util::sync::CancellationToken,
) -> Result<PreparedDump> {
    use std::io::{Read, Seek, Write};

    tokio::task::spawn_blocking(move || {
        let mut source = std::fs::File::open(path)?;
        let mut prepared = tempfile::tempfile()?;
        let mut buffer = [0; 64 * 1024];
        loop {
            if prepare_cancel.is_cancelled() {
                return Err(FaroError::Cancelled);
            }
            let count = source.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            prepared.write_all(&buffer[..count])?;
        }
        let bytes = prepared.stream_position()?;
        prepared.rewind()?;
        let mut header = Vec::new();
        (&mut prepared).take(4096).read_to_end(&mut header)?;
        let first_lines = String::from_utf8_lossy(&header)
            .lines()
            .take(6)
            .map(|line| line.chars().take(512).collect())
            .collect();
        prepared.rewind()?;
        let mut has_schema = false;
        let mut total = 0;
        let mut explicit_transactions = false;
        super::sql_file::visit_sql(&mut prepared, rules, &prepare_cancel, |statement| {
            total += 1;
            let words = sql::bare_words_up_to(statement, rules, 2, false);
            has_schema |= words.first().is_some_and(|word| word == "CREATE")
                && words.get(1).is_some_and(|word| word == "TABLE");
            explicit_transactions |= controls_transaction(statement, rules);
            Ok(())
        })?;
        prepared.rewind()?;
        Ok(PreparedDump {
            file: prepared,
            rules,
            total,
            explicit_transactions,
            bytes,
            has_schema,
            first_lines,
        })
    })
    .await
    .map_err(|error| FaroError::Io(error.to_string()))?
}

pub(crate) async fn restore_file(
    driver: &dyn Driver,
    prepared: PreparedDump,
    options: &RestoreOptions,
    cancel: tokio_util::sync::CancellationToken,
    on_progress: impl FnMut(usize, usize),
) -> Result<RestoreResult> {
    let PreparedDump {
        mut file,
        rules,
        total,
        explicit_transactions,
        ..
    } = prepared;
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let read_cancel = cancel.clone();
    let reader = tokio::task::spawn_blocking(move || {
        let result = super::sql_file::visit_sql(&mut file, rules, &read_cancel, |statement| {
            sender
                .blocking_send(Ok(statement.to_owned()))
                .map_err(|_| FaroError::Cancelled)
        });
        if let Err(error) = result {
            let _ = sender.blocking_send(Err(error));
        }
    });
    let statements = futures::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|statement| (statement, receiver))
    });
    let result = restore_statements(
        driver,
        statements,
        total,
        explicit_transactions,
        options,
        cancel,
        on_progress,
    )
    .await;
    reader
        .await
        .map_err(|error| FaroError::Io(error.to_string()))?;
    result
}

async fn restore_statements(
    driver: &dyn Driver,
    statements: impl futures::Stream<Item = Result<String>>,
    total: usize,
    explicit_transactions: bool,
    options: &RestoreOptions,
    cancel: tokio_util::sync::CancellationToken,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<RestoreResult> {
    use futures::StreamExt;

    if total == 0 {
        return Err(FaroError::Other(
            "the file contains no SQL statements".into(),
        ));
    }
    let mut failed = 0;
    let mut errors = Vec::new();
    let dialect = driver.dialect();
    let atomic =
        options.stop_on_error && dialect.supports_transactions() && dialect.ddl_is_transactional();
    if atomic && explicit_transactions {
        return Err(FaroError::Other(
            "This script controls its own transactions. Disable “Stop at the first error” to run it without Faro’s atomic restore wrapper.".into(),
        ));
    }
    if atomic {
        driver
            .execute(
                dialect.begin_statement(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await?;
    }

    let mut statements = std::pin::pin!(statements);
    let mut index = 0;
    while let Some(statement) = statements.next().await {
        let result = match statement {
            Ok(statement) => driver.execute(&statement, cancel.clone()).await,
            Err(FaroError::Cancelled) => Err(FaroError::Cancelled),
            Err(error) => {
                let outcome = abort_outcome(driver, atomic, index, total).await;
                return Err(FaroError::Other(format!(
                    "{error}\n\nRestore stopped. {outcome}"
                )));
            }
        };

        // Cancellation always stops the restore, regardless of stop_on_error
        // — that flag is about how to react to a *statement failing*, not
        // about whether a user's cancel request gets honoured.
        if let Err(FaroError::Cancelled) = result {
            let outcome = abort_outcome(driver, atomic, index, total).await;
            return Err(FaroError::Other(format!("Restore cancelled.\n\n{outcome}")));
        }

        if let Err(e) = result {
            failed += 1;
            let message = format!("statement {}: {e}", index + 1);
            if options.stop_on_error {
                let outcome = abort_outcome(driver, atomic, index, total).await;
                return Err(FaroError::Other(format!(
                    "{message}\n\nRestore stopped. {outcome}"
                )));
            }
            if errors.len() < 100 {
                errors.push(message.chars().take(4096).collect());
            }
        }

        index += 1;
        on_progress(index, total);
    }

    if cancel.is_cancelled() {
        let outcome = abort_outcome(driver, atomic, total, total).await;
        return Err(FaroError::Other(format!("Restore cancelled.\n\n{outcome}")));
    }
    if index != total {
        let outcome = abort_outcome(driver, atomic, index, total).await;
        return Err(FaroError::Other(format!(
            "The dump ended unexpectedly. {outcome}"
        )));
    }
    if atomic {
        driver
            .execute("COMMIT", tokio_util::sync::CancellationToken::new())
            .await?;
    }

    Ok(RestoreResult {
        statements: total,
        failed,
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::dialect::{hex_bytes_x, paginate_limit_offset, quote_double};
    use crate::model::{ColumnDetail, ForeignKey, IndexInfo};

    struct TestDialect;
    impl Dialect for TestDialect {
        fn quote_ident(&self, i: &str) -> String {
            quote_double(i)
        }
        fn paginate(&self, sql: &str, l: u64, o: u64) -> String {
            paginate_limit_offset(sql, l, o)
        }
        fn quote_bytes(&self, b: &[u8]) -> String {
            hex_bytes_x(b)
        }
    }

    fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>) -> ColumnDetail {
        ColumnDetail {
            name: name.into(),
            type_name: ty.into(),
            nullable,
            default: default.map(String::from),
            is_primary_key: false,
            ordinal: 0,
        }
    }

    fn detail() -> TableDetail {
        TableDetail {
            table: TableRef {
                schema: None,
                name: "books".into(),
            },
            kind: TableKind::Table,
            columns: vec![
                col("id", "integer", false, None),
                col("title", "varchar(200)", false, None),
                col("created", "timestamptz", true, Some("now()")),
            ],
            primary_key: vec!["id".into()],
            foreign_keys: vec![ForeignKey {
                name: "books_author_fk".into(),
                columns: vec!["author_id".into()],
                referenced_table: TableRef {
                    schema: None,
                    name: "authors".into(),
                },
                referenced_columns: vec!["id".into()],
            }],
            indexes: vec![
                IndexInfo {
                    name: "books_pkey".into(),
                    columns: vec!["id".into()],
                    is_unique: true,
                    is_primary: true,
                    is_constraint: true,
                },
                IndexInfo {
                    name: "books_title_idx".into(),
                    columns: vec!["title".into()],
                    is_unique: false,
                    is_primary: false,
                    is_constraint: false,
                },
            ],
        }
    }

    #[test]
    fn create_table_includes_columns_types_and_key() {
        let sql = create_table_sql(&detail(), &TestDialect);
        assert!(sql.starts_with("CREATE TABLE \"books\" ("), "{sql}");
        assert!(sql.contains(r#""id" integer NOT NULL"#), "{sql}");
        assert!(sql.contains(r#""title" varchar(200) NOT NULL"#), "{sql}");
        assert!(sql.contains(r#"PRIMARY KEY ("id")"#), "{sql}");
        assert!(sql.ends_with(");"), "{sql}");
    }

    #[test]
    fn nullable_columns_omit_not_null() {
        let sql = create_table_sql(&detail(), &TestDialect);
        assert!(
            sql.contains(r#""created" timestamptz DEFAULT (now())"#),
            "{sql}"
        );
        assert!(!sql.contains("timestamptz NOT NULL"), "{sql}");
    }

    #[test]
    fn defaults_stay_expressions_rather_than_becoming_strings() {
        // `now()` is an expression, not a literal — quoting it would turn the
        // default into the string "now()". It is parenthesised instead, which is
        // what both SQLite and Postgres accept back.
        let sql = create_table_sql(&detail(), &TestDialect);
        assert!(sql.contains("DEFAULT (now())"), "{sql}");
        assert!(!sql.contains("DEFAULT 'now()'"), "{sql}");
    }

    #[test]
    fn a_table_without_a_primary_key_omits_the_clause() {
        let mut d = detail();
        d.primary_key.clear();
        let sql = create_table_sql(&d, &TestDialect);
        assert!(!sql.contains("PRIMARY KEY"), "{sql}");
    }

    #[test]
    fn secondary_objects_skip_the_primary_key_index() {
        // The PRIMARY KEY clause already created it; a second CREATE would fail.
        let out = secondary_objects_sql(&detail(), &TestDialect);
        assert!(!out.iter().any(|s| s.contains("books_pkey")), "{out:#?}");
        assert!(
            out.iter().any(|s| s.contains("books_title_idx")),
            "{out:#?}"
        );
    }

    #[test]
    fn secondary_objects_emit_indexes_and_foreign_keys() {
        let out = secondary_objects_sql(&detail(), &TestDialect);
        assert!(
            out.iter()
                .any(|s| s == r#"CREATE INDEX "books_title_idx" ON "books" ("title");"#),
            "{out:#?}"
        );
        assert!(out
            .iter()
            .any(|s| s.contains("ADD CONSTRAINT \"books_author_fk\" FOREIGN KEY")));
        assert!(out
            .iter()
            .any(|s| s.contains(r#"REFERENCES "authors" ("id")"#)));
    }

    #[test]
    fn unique_indexes_are_marked_unique() {
        let mut d = detail();
        d.indexes[1].is_unique = true;
        let out = secondary_objects_sql(&d, &TestDialect);
        assert!(
            out.iter().any(|s| s.starts_with("CREATE UNIQUE INDEX")),
            "{out:#?}"
        );
    }

    fn named(name: &str, refs: &[&str]) -> TableDetail {
        TableDetail {
            table: TableRef {
                schema: None,
                name: name.into(),
            },
            kind: TableKind::Table,
            columns: vec![col("id", "integer", false, None)],
            primary_key: vec!["id".into()],
            foreign_keys: refs
                .iter()
                .map(|r| ForeignKey {
                    name: format!("{name}_{r}_fk"),
                    columns: vec!["id".into()],
                    referenced_table: TableRef {
                        schema: None,
                        name: (*r).into(),
                    },
                    referenced_columns: vec!["id".into()],
                })
                .collect(),
            indexes: vec![],
        }
    }

    fn order_of(details: Vec<TableDetail>) -> Vec<String> {
        order_by_dependency(details)
            .into_iter()
            .map(|d| d.table.name)
            .collect()
    }

    #[test]
    fn dependency_order_puts_parents_before_children() {
        // Alphabetical order puts book_stores before books, which fails on a
        // foreign key during restore. This is the bug the sort exists to fix.
        let out = order_of(vec![
            named("book_stores", &["books"]),
            named("books", &["authors"]),
            named("authors", &[]),
        ]);
        assert_eq!(out, vec!["authors", "books", "book_stores"]);
    }

    #[test]
    fn tables_are_dropped_children_first() {
        // Creation is parent-first; dropping in that order is refused while a
        // child still references the parent.
        let ordered = order_by_dependency(vec![
            named("book_stores", &["books"]),
            named("books", &["authors"]),
            named("authors", &[]),
        ]);
        assert_eq!(
            drop_statements(&ordered, &TestDialect),
            vec![
                r#"DROP TABLE IF EXISTS "book_stores";"#,
                r#"DROP TABLE IF EXISTS "books";"#,
                r#"DROP TABLE IF EXISTS "authors";"#,
            ]
        );
    }

    #[test]
    fn tables_with_no_relationships_keep_their_order() {
        let out = order_of(vec![named("a", &[]), named("b", &[]), named("c", &[])]);
        assert_eq!(out, vec!["a", "b", "c"]);
    }

    #[test]
    fn a_self_reference_does_not_deadlock_the_sort() {
        // A table cannot be required to precede itself.
        let out = order_of(vec![named("employees", &["employees"])]);
        assert_eq!(out, vec!["employees"]);
    }

    #[test]
    fn references_to_tables_outside_the_dump_are_ignored() {
        // A selective backup should not be reordered by a table it excludes.
        let out = order_of(vec![named("orders", &["customers"])]);
        assert_eq!(out, vec!["orders"]);
    }

    #[test]
    fn a_cycle_still_emits_every_table() {
        // No valid order exists, but silently dropping tables would be far
        // worse than emitting them in an imperfect order.
        let out = order_of(vec![named("a", &["b"]), named("b", &["a"])]);
        assert_eq!(out.len(), 2);
        assert!(out.contains(&"a".to_string()) && out.contains(&"b".to_string()));
    }

    #[test]
    fn a_longer_chain_is_fully_ordered() {
        let out = order_of(vec![
            named("d", &["c"]),
            named("c", &["b"]),
            named("b", &["a"]),
            named("a", &[]),
        ]);
        assert_eq!(out, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn constraint_backed_indexes_are_never_recreated() {
        // SQLite reserves sqlite_autoindex_* names and refuses CREATE INDEX.
        let mut d = detail();
        d.indexes.push(IndexInfo {
            name: "sqlite_autoindex_books_1".into(),
            columns: vec!["title".into()],
            is_unique: true,
            is_primary: false,
            is_constraint: true,
        });
        let out = secondary_objects_sql(&d, &TestDialect);
        assert!(
            !out.iter().any(|s| s.contains("sqlite_autoindex")),
            "{out:#?}"
        );
    }

    #[test]
    fn expression_defaults_are_parenthesised_but_literals_are_not() {
        // SQLite reports `DEFAULT (datetime('now'))` without its parentheses,
        // then rejects the value if they are not put back.
        assert_eq!(wrap_default("datetime('now')"), "(datetime('now'))");
        assert_eq!(
            wrap_default("nextval('s'::regclass)"),
            "(nextval('s'::regclass))"
        );

        // Literals are already valid and stay as they are.
        assert_eq!(wrap_default("1"), "1");
        assert_eq!(wrap_default("-2.5"), "-2.5");
        assert_eq!(wrap_default("'abc'"), "'abc'");
        assert_eq!(wrap_default("NULL"), "NULL");
        assert_eq!(wrap_default("CURRENT_TIMESTAMP"), "CURRENT_TIMESTAMP");
        // Already wrapped, so not wrapped twice.
        assert_eq!(wrap_default("(datetime('now'))"), "(datetime('now'))");
    }

    #[test]
    fn identifiers_are_quoted_throughout_the_ddl() {
        let mut d = detail();
        d.table.name = "we\"ird".into();
        d.columns[0].name = "col\"umn".into();
        d.primary_key = vec!["col\"umn".into()];

        let sql = create_table_sql(&d, &TestDialect);
        assert!(sql.contains(r#""we""ird""#), "{sql}");
        assert!(sql.contains(r#""col""umn""#), "{sql}");
    }
}
