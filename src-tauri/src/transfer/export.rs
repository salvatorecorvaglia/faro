//! Writing result sets out to files.

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::driver::Dialect;
use crate::error::{FaroError, Result};
use crate::model::{ResultSet, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExportFormat {
    Csv,
    /// Tab-separated. Useful for pasting straight into a spreadsheet.
    Tsv,
    Json,
    /// `INSERT` statements, for moving data into another database.
    Sql,
    Xlsx,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Tsv => "tsv",
            ExportFormat::Json => "json",
            ExportFormat::Sql => "sql",
            ExportFormat::Xlsx => "xlsx",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOptions {
    pub format: ExportFormat,
    #[serde(default = "default_true")]
    pub include_header: bool,
    /// Table name used in generated `INSERT` statements.
    #[serde(default)]
    pub table_name: Option<String>,
    /// Neutralize spreadsheet formulas in CSV and TSV output.
    ///
    /// On by default. Off is for feeding the file to another program that
    /// parses it as data, where the added apostrophe would be noise.
    #[serde(default = "default_true")]
    pub sanitize_formulas: bool,
}

fn default_true() -> bool {
    true
}

/// Largest integer magnitude an f64 represents exactly (2^53). Excel has no
/// integer type, so anything beyond this would be silently rounded on write.
const MAX_EXACT_INT: u64 = 1 << 53;

/// Characters that make a spreadsheet treat a cell as a formula rather than
/// text. `\t`, `\r` and `\n` are here because Excel strips leading whitespace
/// before deciding, so " =1+1" is still a formula to it.
const FORMULA_LEAD: [char; 8] = ['=', '+', '-', '@', ' ', '\t', '\r', '\n'];

/// Prefix a field with `'` if a spreadsheet would otherwise evaluate it.
///
/// CSV has no types, so Excel, LibreOffice and Sheets decide what a cell means
/// from its first character. A value read out of a database — which Faro does
/// not control and which may have been written by someone else — starting with
/// `=` becomes executable on open: `=HYPERLINK(...)` exfiltrates neighbouring
/// cells, and the legacy DDE forms can launch a process. The apostrophe is the
/// conventional fix; every spreadsheet strips it on display and treats the rest
/// as literal text.
///
/// Deliberately *not* applied to XLSX, where the writer sets a real cell type
/// and `write_string` cannot be reinterpreted as a formula.
fn sanitize_formula(field: String) -> String {
    match field.chars().next() {
        Some(c) if FORMULA_LEAD.contains(&c) => {
            let mut out = String::with_capacity(field.len() + 1);
            out.push('\'');
            out.push_str(&field);
            out
        }
        _ => field,
    }
}

/// Whether a cell's rendered text came from someone's data rather than from
/// Faro's own formatting, and so could be a spreadsheet formula.
///
/// Numbers, booleans, dates and ids are rendered by Faro and can only start
/// with `-` as a sign — apostrophizing those turned every negative number in a
/// CSV into the text `'-5`, which no loader reads back as a number.
fn is_free_text(value: &Value) -> bool {
    matches!(
        value,
        Value::Text(_) | Value::Json(_) | Value::Unsupported(_)
    )
}

/// Refuse to write a row holding a value Faro could not read.
///
/// `Value::Unsupported` carries the column's *type name* so the grid can say
/// what it could not show. Written to a file, that name reads as data — every
/// row of an `interval` column would export as the string "interval", and a
/// backup would restore it that way — so the export stops instead, naming the
/// column and how to get its contents out.
pub(crate) fn reject_unsupported(
    columns: &[crate::model::ColumnInfo],
    row: &[Value],
) -> Result<()> {
    let Some((index, Value::Unsupported(type_name))) = row
        .iter()
        .enumerate()
        .find(|(_, v)| matches!(v, Value::Unsupported(_)))
    else {
        return Ok(());
    };
    let column = columns.get(index).map(|c| c.name.as_str()).unwrap_or("?");
    Err(FaroError::Other(format!(
        "Column \"{column}\" has type {type_name}, which Faro cannot read yet, so writing it \
         out would store the type name in place of the data. Nothing was exported for it. \
         Cast the column to text in a query — for example CAST({column} AS TEXT) — and \
         export that result instead."
    )))
}

/// Render a cell for a text-based export.
///
/// NULL becomes an empty field in CSV and TSV, which is the convention every
/// spreadsheet and loader understands. Bytes are hex so the output stays valid
/// text rather than embedding raw binary in a CSV.
fn cell_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bytes(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        Value::Json(j) => j.to_string(),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(cell_text).collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Decimal(d) => d.clone(),
        Value::Text(s)
        | Value::Date(s)
        | Value::Time(s)
        | Value::Timestamp(s)
        | Value::Uuid(s)
        | Value::Unsupported(s) => s.clone(),
    }
}

/// Rows read per query while walking a table.
///
/// Large enough to be efficient, small enough that one query's buffer stays
/// bounded. Whether the *pages* accumulate beyond that depends on the caller:
/// `read_table_paged` does, because XLSX and JSON need the whole set before
/// they can produce a valid file; `export_table_streaming` does not, because
/// CSV, TSV and SQL can each be written one row at a time.
const READ_BATCH: u64 = 5_000;

/// Walk a table page by page, in primary-key order, handing each one to
/// `on_page` as it arrives.
///
/// The one place the paging logic — offsets, the truncation flag, the stable
/// ordering that makes pages a partition of the table rather than five
/// arbitrary samples of it (see `sql::order_by_key`) — is implemented, shared
/// by `read_table_paged` (which accumulates the pages) and
/// `export_table_streaming` (which writes each one straight to disk).
/// Getting this wrong produces a file that looks complete and is not, which
/// is the kind of bug that has to be caught by a test rather than by a user
/// noticing later — so it exists in exactly one place either way.
async fn walk_table_pages<F>(
    driver: &dyn crate::driver::Driver,
    table: &crate::model::TableRef,
    cancel: tokio_util::sync::CancellationToken,
    on_page: F,
) -> Result<()>
where
    F: FnMut(ResultSet) -> Result<()> + Send,
{
    let detail = driver.describe_table(table).await?;
    walk_pages(driver, &detail, "*", READ_BATCH, cancel, on_page).await
}

/// Walk every row of a table in a stable order, `batch` rows per query.
///
/// Shared by export and backup, which used to page separately and identically.
/// `select_list` is the column list to read — `*`, or backup's explicit list.
///
/// Pages continue from the last primary key seen whenever they can (see
/// [`crate::sql::keyset_after`]): a keyed table is read with one index seek per
/// page rather than an `OFFSET` that re-reads every earlier row. A keyless
/// table, or a key whose values cannot be compared exactly, falls back to the
/// offset — which is always the number of rows read so far, so switching mode
/// partway through stays correct.
///
/// Not a single snapshot: rows written to the table while it is being walked
/// may or may not appear. A consistent snapshot would need a transaction on
/// the user's session connection, where Faro's `COMMIT` could end one the user
/// had opened themselves.
pub(crate) async fn walk_pages<F>(
    driver: &dyn crate::driver::Driver,
    detail: &crate::model::TableDetail,
    select_list: &str,
    batch: u64,
    cancel: tokio_util::sync::CancellationToken,
    mut on_page: F,
) -> Result<()>
where
    F: FnMut(ResultSet) -> Result<()> + Send,
{
    walk_pages_fold(
        driver,
        detail,
        select_list,
        batch,
        cancel,
        (),
        |(), page| std::future::ready(on_page(page)),
    )
    .await
}

pub(crate) async fn walk_pages_fold<S, F, Fut>(
    driver: &dyn crate::driver::Driver,
    detail: &crate::model::TableDetail,
    select_list: &str,
    mut batch: u64,
    cancel: tokio_util::sync::CancellationToken,
    mut state: S,
    mut on_page: F,
) -> Result<S>
where
    S: Send,
    F: FnMut(S, ResultSet) -> Fut + Send,
    Fut: std::future::Future<Output = Result<S>> + Send,
{
    let dialect = driver.dialect();
    let qualified = dialect.qualify(detail.table.schema.as_deref(), &detail.table.name);
    if detail.primary_key.is_empty()
        || detail
            .columns
            .iter()
            .any(|column| detail.primary_key.contains(&column.name) && column.nullable)
    {
        let sql = format!("SELECT {select_list} FROM {qualified}");
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let source = driver.stream_query(&sql, cancel, sender);
        let sink = async {
            while let Some(page) = receiver.recv().await {
                state = on_page(state, page).await?;
            }
            Ok(state)
        };
        let (tail, state) = tokio::try_join!(source, sink)?;
        return on_page(state, tail).await;
    }

    let order = crate::sql::stable_order_by(&detail.primary_key, &detail.columns, dialect);
    let mut offset = 0u64;
    let mut after: Option<String> = None;
    loop {
        let filter = after
            .as_deref()
            .map(|condition| format!(" WHERE {condition}"))
            .unwrap_or_default();
        let sql = format!("SELECT {select_list} FROM {qualified}{filter}{order}");
        let skip = if after.is_some() { 0 } else { offset };
        let paged = dialect.paginate_generated(&sql, batch + 1, skip);
        let page = match driver.query(&paged, batch, cancel.clone()).await {
            Ok(page) => page,
            Err(FaroError::ResourceLimit(_)) if batch > 1 => {
                batch = (batch / 2).max(1);
                continue;
            }
            Err(error) => return Err(error),
        };

        let more = page.truncated;
        let count = page.rows.len() as u64;
        after = if more {
            next_keyset(&page, &detail.primary_key, dialect)
        } else {
            None
        };
        state = on_page(state, page).await?;

        if !more || count == 0 {
            break;
        }
        offset += count;
    }
    Ok(state)
}

/// The keyset condition continuing after a page's last row, when it has one.
fn next_keyset(page: &ResultSet, primary_key: &[String], dialect: &dyn Dialect) -> Option<String> {
    let last = page.rows.last()?;
    let values = primary_key
        .iter()
        .map(|key| {
            let index = page.columns.iter().position(|c| &c.name == key)?;
            last.get(index)
        })
        .collect::<Option<Vec<&Value>>>()?;
    crate::sql::keyset_after(primary_key, &values, dialect)
}

/// Read an entire table into one `ResultSet`, a page at a time.
///
/// For XLSX and JSON, which need every row before either can produce a valid
/// file. CSV, TSV and SQL go through `export_table_streaming` instead, which
/// writes each page straight to disk rather than holding the whole table in
/// memory.
pub async fn read_table_paged(
    driver: &dyn crate::driver::Driver,
    table: &crate::model::TableRef,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<ResultSet> {
    read_table_paged_capped(driver, table, cancel, None).await
}

/// [`read_table_paged`], giving up once the table proves larger than
/// `max_rows`.
///
/// For a destination with a hard size limit. Reading all of a table that can
/// never fit — every row held in memory — only to be refused at the end costs
/// the user the whole wait for nothing; this refuses as soon as it knows.
pub async fn read_table_paged_capped(
    driver: &dyn crate::driver::Driver,
    table: &crate::model::TableRef,
    cancel: tokio_util::sync::CancellationToken,
    max_rows: Option<usize>,
) -> Result<ResultSet> {
    let mut combined: Option<ResultSet> = None;
    let mut bytes = 0usize;
    walk_table_pages(driver, table, cancel, |page| {
        bytes = bytes.saturating_add(crate::budget::result_bytes(&page));
        if bytes > crate::budget::MATERIALIZED_BYTES {
            return Err(crate::budget::exceeded("This materialized export"));
        }
        match &mut combined {
            None => combined = Some(page),
            Some(acc) => acc.rows.extend(page.rows),
        }
        let read = combined.as_ref().map_or(0, |c| c.rows.len());
        if let Some(max) = max_rows.filter(|&max| read > max) {
            return Err(too_many_rows_for_xlsx(max));
        }
        Ok(())
    })
    .await?;

    let mut result = combined.unwrap_or(ResultSet {
        columns: vec![],
        rows: vec![],
        truncated: false,
        elapsed_ms: 0,
    });
    // The flag came from the first page, where it meant "more pages follow".
    // Every page has now been read, so the set is complete; leaving it set would
    // tell the caller it was looking at a partial table.
    result.truncated = false;
    Ok(result)
}

/// Export an entire table straight to disk, one page at a time — for CSV,
/// TSV, SQL and JSON, whose writers emit one row at a time and never need the
/// whole table in memory. XLSX still goes through `read_table_paged_capped` +
/// `write_file` (see `export_table` in `commands/transfer.rs`), since a
/// workbook is built whole before it is written.
pub async fn export_table_streaming(
    driver: &dyn crate::driver::Driver,
    table: &crate::model::TableRef,
    path: &Path,
    options: &ExportOptions,
    dialect: Option<&dyn Dialect>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<u64> {
    // A full-table export takes long enough to be cancelled or to fail
    // partway, so it is written aside and moved into place only when done.
    let writer = super::writer::DiskWriter::new(path.to_path_buf(), cancel.clone());
    let buffer = super::writer::Buffer::default();
    let buffer_ref = &buffer;
    let detail = driver.describe_table(table).await?;
    let initial: (_, Option<TableSink>, u64) = (writer, None, 0);
    let (mut writer, sink, total) = walk_pages_fold(
        driver,
        &detail,
        "*",
        READ_BATCH,
        cancel,
        initial,
        move |(mut writer, mut sink, total), page| async move {
            for row in &page.rows {
                reject_unsupported(&page.columns, row)?;
            }
            let output = match sink {
                Some(ref mut output) => output,
                None => sink.insert(TableSink::with_writer(
                    Box::new(buffer_ref.clone()),
                    &page.columns,
                    options,
                    dialect,
                )?),
            };
            for row in &page.rows {
                output.write_row(row)?;
                if buffer_ref.len() >= 64 * 1024 {
                    output.flush()?;
                    writer.write(buffer_ref.take()).await?;
                }
            }
            output.flush()?;
            let total = total + page.rows.len() as u64;
            writer.write(buffer_ref.take()).await?;
            Ok((writer, sink, total))
        },
    )
    .await?;
    if let Some(output) = sink {
        output.finish()?;
    }
    writer.write(buffer.take()).await?;
    writer.finish().await?;
    Ok(total)
}

pub fn write_file(
    path: &Path,
    result: &ResultSet,
    options: &ExportOptions,
    dialect: Option<&dyn Dialect>,
) -> Result<u64> {
    write_file_cancelled(path, result, options, dialect, None)
}

pub(crate) fn write_file_cancelled(
    path: &Path,
    result: &ResultSet,
    options: &ExportOptions,
    dialect: Option<&dyn Dialect>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<u64> {
    // Checked before the file is created, so a refused export leaves nothing
    // behind that could be mistaken for a complete one.
    for row in &result.rows {
        reject_unsupported(&result.columns, row)?;
    }
    // Written aside and moved into place once complete; see `PartialFile`.
    let output = super::PartialFile::new(path)?;
    let written = match options.format {
        ExportFormat::Csv => write_delimited(output.path(), result, options, b','),
        ExportFormat::Tsv => write_delimited(output.path(), result, options, b'\t'),
        ExportFormat::Json => write_json(output.path(), result),
        ExportFormat::Sql => write_sql(output.path(), result, options, dialect),
        ExportFormat::Xlsx => write_xlsx(output.path(), result, options),
    }?;
    if cancel.is_some_and(|token| token.is_cancelled()) {
        return Err(FaroError::Cancelled);
    }
    output.commit()?;
    Ok(written)
}

/// A CSV/TSV destination that can be written to one row at a time.
///
/// Shared by `write_delimited` (a whole `ResultSet` already in hand) and
/// `export_table_streaming` (one page at a time, never accumulated) so the
/// formula-sanitizing and cell-rendering logic exists in exactly one place.
struct DelimitedSink {
    writer: csv::Writer<Box<dyn Write + Send>>,
    sanitize: bool,
}

impl DelimitedSink {
    fn open(
        path: &Path,
        delimiter: u8,
        columns: &[crate::model::ColumnInfo],
        include_header: bool,
        sanitize: bool,
    ) -> Result<Self> {
        Self::with_writer(
            Box::new(super::create_output(path)?),
            delimiter,
            columns,
            include_header,
            sanitize,
        )
    }
    fn with_writer(
        output: Box<dyn Write + Send>,
        delimiter: u8,
        columns: &[crate::model::ColumnInfo],
        include_header: bool,
        sanitize: bool,
    ) -> Result<Self> {
        let mut writer = csv::WriterBuilder::new()
            .delimiter(delimiter)
            .from_writer(output);

        if include_header {
            // Column names are database-supplied too, so they get the same
            // treatment as the data.
            writer
                .write_record(columns.iter().map(|c| {
                    if sanitize {
                        sanitize_formula(c.name.clone())
                    } else {
                        c.name.clone()
                    }
                }))
                .map_err(|e| FaroError::Io(e.to_string()))?;
        }

        Ok(Self { writer, sanitize })
    }

    fn write_row(&mut self, row: &[Value]) -> Result<()> {
        self.writer
            .write_record(row.iter().map(|v| {
                let text = cell_text(v);
                if self.sanitize && is_free_text(v) {
                    sanitize_formula(text)
                } else {
                    text
                }
            }))
            .map_err(|e| FaroError::Io(e.to_string()))
    }

    fn finish(mut self) -> Result<()> {
        self.writer
            .flush()
            .map_err(|e| FaroError::Io(e.to_string()))
    }
}

fn write_delimited(
    path: &Path,
    result: &ResultSet,
    options: &ExportOptions,
    delimiter: u8,
) -> Result<u64> {
    let mut sink = DelimitedSink::open(
        path,
        delimiter,
        &result.columns,
        options.include_header,
        options.sanitize_formulas,
    )?;
    for row in &result.rows {
        sink.write_row(row)?;
    }
    sink.finish()?;
    Ok(result.rows.len() as u64)
}

fn write_json(path: &Path, result: &ResultSet) -> Result<u64> {
    let mut sink = JsonSink::open(path, &result.columns)?;
    for row in &result.rows {
        sink.write_row(row)?;
    }
    sink.finish()?;
    Ok(result.rows.len() as u64)
}

/// A JSON-array destination written one object at a time.
///
/// A JSON array has no length prefix, so nothing about the format needs the
/// whole row set up front — only the old implementation did, building every
/// object in memory beside the rows it came from before writing a byte. A
/// full-table JSON export held the table twice over; now it streams like CSV.
struct JsonSink {
    file: std::io::BufWriter<Box<dyn Write + Send>>,
    /// Object keys, one per column, with duplicate column names made unique
    /// once rather than per row.
    keys: Vec<String>,
    rows: u64,
}

impl JsonSink {
    fn open(path: &Path, columns: &[crate::model::ColumnInfo]) -> Result<Self> {
        Self::with_writer(Box::new(super::create_output(path)?), columns)
    }
    fn with_writer(
        output: Box<dyn Write + Send>,
        columns: &[crate::model::ColumnInfo],
    ) -> Result<Self> {
        let mut file = std::io::BufWriter::new(output);
        file.write_all(b"[")?;

        let mut seen = serde_json::Map::new();
        let keys = columns
            .iter()
            .map(|c| {
                let key = unique_key(&seen, &c.name);
                seen.insert(key.clone(), serde_json::Value::Null);
                key
            })
            .collect();

        Ok(Self {
            file,
            keys,
            rows: 0,
        })
    }

    fn write_row(&mut self, row: &[Value]) -> Result<()> {
        let mut obj = serde_json::Map::with_capacity(self.keys.len());
        for (i, key) in self.keys.iter().enumerate() {
            let value = row
                .get(i)
                .map(json_value)
                .unwrap_or(serde_json::Value::Null);
            obj.insert(key.clone(), value);
        }
        let separator: &[u8] = if self.rows == 0 { b"\n" } else { b",\n" };
        self.file.write_all(separator)?;
        serde_json::to_writer_pretty(&mut self.file, &obj)?;
        self.rows += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        let close: &[u8] = if self.rows == 0 { b"]\n" } else { b"\n]\n" };
        self.file.write_all(close)?;
        self.file.flush()?;
        Ok(())
    }
}

/// JSON representation of a cell.
///
/// Decimals stay strings: emitting them as JSON numbers would round anything
/// past 2^53, which is exactly what the Decimal variant exists to prevent.
fn json_value(value: &Value) -> serde_json::Value {
    use serde_json::Value as J;
    match value {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(i) => J::Number((*i).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(J::Number)
            .unwrap_or(J::Null),
        Value::Json(j) => j.clone(),
        Value::Array(items) => J::Array(items.iter().map(json_value).collect()),
        other => J::String(cell_text(other)),
    }
}

/// SQL permits duplicate column names in a result; a JSON object does not.
fn unique_key(obj: &serde_json::Map<String, serde_json::Value>, name: &str) -> String {
    if !obj.contains_key(name) {
        return name.to_string();
    }
    let mut n = 2;
    while obj.contains_key(&format!("{name}_{n}")) {
        n += 1;
    }
    format!("{name}_{n}")
}

/// A SQL-dump destination that can be written to one row at a time.
///
/// Shared for the same reason as `DelimitedSink`.
struct SqlSink<'a> {
    file: std::io::BufWriter<Box<dyn Write + Send>>,
    prefix: String,
    dialect: Option<&'a dyn Dialect>,
}

impl<'a> SqlSink<'a> {
    fn open(
        path: &Path,
        columns: &[crate::model::ColumnInfo],
        options: &ExportOptions,
        dialect: Option<&'a dyn Dialect>,
    ) -> Result<Self> {
        Self::with_writer(
            Box::new(super::create_output(path)?),
            columns,
            options,
            dialect,
        )
    }
    fn with_writer(
        output: Box<dyn Write + Send>,
        columns: &[crate::model::ColumnInfo],
        options: &ExportOptions,
        dialect: Option<&'a dyn Dialect>,
    ) -> Result<Self> {
        let table = options.table_name.as_deref().unwrap_or("exported_data");
        let quote_ident = |s: &str| match dialect {
            Some(d) => d.quote_ident(s),
            None => format!("\"{}\"", s.replace('"', "\"\"")),
        };
        let column_list: Vec<String> = columns.iter().map(|c| quote_ident(&c.name)).collect();
        let prefix = format!(
            "INSERT INTO {} ({}) VALUES ",
            quote_ident(table),
            column_list.join(", ")
        );
        let file = std::io::BufWriter::new(output);
        Ok(Self {
            file,
            prefix,
            dialect,
        })
    }

    fn write_row(&mut self, row: &[Value]) -> Result<()> {
        let values: Vec<String> = row
            .iter()
            .map(|v| match self.dialect {
                Some(d) => d.literal(v),
                // Fall back to SQLite-style byte literals and standard string
                // quoting when no connection is in play, e.g. exporting a
                // detached result. A dump written without a dialect is
                // standard SQL by definition, so the standard rule is right.
                None => v.to_sql_literal(
                    &crate::driver::dialect::hex_bytes_x,
                    &crate::model::quote_sql_string,
                ),
            })
            .collect();
        writeln!(self.file, "{}({});", self.prefix, values.join(", "))?;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.file.flush()?;
        Ok(())
    }
}

fn write_sql(
    path: &Path,
    result: &ResultSet,
    options: &ExportOptions,
    dialect: Option<&dyn Dialect>,
) -> Result<u64> {
    let mut sink = SqlSink::open(path, &result.columns, options, dialect)?;
    for row in &result.rows {
        sink.write_row(row)?;
    }
    sink.finish()?;
    Ok(result.rows.len() as u64)
}

/// Dispatches to whichever streaming sink `options.format` calls for.
///
/// Everything but `Xlsx` streams — `export_table_streaming` is never called
/// for it, since a workbook is built whole in memory before it is written
/// (see `commands/transfer.rs`).
enum TableSink<'a> {
    Delimited(Box<DelimitedSink>),
    Sql(SqlSink<'a>),
    Json(JsonSink),
}

impl<'a> TableSink<'a> {
    fn with_writer(
        output: Box<dyn Write + Send>,
        columns: &[crate::model::ColumnInfo],
        options: &ExportOptions,
        dialect: Option<&'a dyn Dialect>,
    ) -> Result<Self> {
        match options.format {
            ExportFormat::Csv => Ok(Self::Delimited(Box::new(DelimitedSink::with_writer(
                output,
                b',',
                columns,
                options.include_header,
                options.sanitize_formulas,
            )?))),
            ExportFormat::Tsv => Ok(Self::Delimited(Box::new(DelimitedSink::with_writer(
                output,
                b'\t',
                columns,
                options.include_header,
                options.sanitize_formulas,
            )?))),
            ExportFormat::Sql => Ok(Self::Sql(SqlSink::with_writer(
                output, columns, options, dialect,
            )?)),
            ExportFormat::Json => Ok(Self::Json(JsonSink::with_writer(output, columns)?)),
            // An error rather than `unreachable!`. The invariant is real — see
            // `export_table` — but it is enforced by a `match` in another module,
            // and with `panic = "abort"` in release getting it wrong would take
            // the whole app down rather than failing one export.
            ExportFormat::Xlsx => Err(FaroError::Other(
                "Xlsx cannot be streamed a row at a time; a workbook is built whole \
                 before the first byte can be written"
                    .into(),
            )),
        }
    }

    fn flush(&mut self) -> Result<()> {
        match self {
            Self::Delimited(sink) => sink.writer.flush()?,
            Self::Sql(sink) => sink.file.flush()?,
            Self::Json(sink) => sink.file.flush()?,
        }
        Ok(())
    }

    fn write_row(&mut self, row: &[Value]) -> Result<()> {
        match self {
            Self::Delimited(s) => s.write_row(row),
            Self::Sql(s) => s.write_row(row),
            Self::Json(s) => s.write_row(row),
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            Self::Delimited(s) => s.finish(),
            Self::Sql(s) => s.finish(),
            Self::Json(s) => s.finish(),
        }
    }
}

/// Rows in one Excel worksheet, including the header row.
pub const XLSX_MAX_ROWS: usize = 1_048_576;

fn too_many_rows_for_xlsx(max_data_rows: usize) -> FaroError {
    FaroError::Other(format!(
        "This is more than an Excel worksheet can hold ({max_data_rows} rows plus the \
         header), so nothing was exported. Export to CSV instead — it has no row \
         limit and Excel opens it."
    ))
}

fn write_xlsx(path: &Path, result: &ResultSet, options: &ExportOptions) -> Result<u64> {
    use rust_xlsxwriter::{Format, Workbook};

    // Checked before building anything: the writer only refuses at the row that
    // overflows, after the whole sheet up to it has been assembled.
    let max_data_rows = XLSX_MAX_ROWS - usize::from(options.include_header);
    if result.rows.len() > max_data_rows {
        return Err(too_many_rows_for_xlsx(max_data_rows));
    }

    let mut workbook = Workbook::new();
    let sheet = workbook.add_worksheet();

    let mut row_cursor = 0u32;
    if options.include_header {
        let bold = Format::new().set_bold();
        for (i, col) in result.columns.iter().enumerate() {
            sheet
                .write_string_with_format(0, i as u16, &col.name, &bold)
                .map_err(|e| FaroError::Io(e.to_string()))?;
        }
        // Freeze the header so it stays visible while scrolling a long export.
        sheet
            .set_freeze_panes(1, 0)
            .map_err(|e| FaroError::Io(e.to_string()))?;
        row_cursor = 1;
    }

    for (r, row) in result.rows.iter().enumerate() {
        let excel_row = row_cursor + r as u32;
        for (c, value) in row.iter().enumerate() {
            let col = c as u16;
            // Numbers are written as numbers so they sort and sum in the
            // spreadsheet — but decimals stay text, since Excel's f64 storage
            // would silently round the digits Faro worked to preserve.
            match value {
                // Leave the cell genuinely empty rather than writing "" — a
                // blank and an empty string are different things in a
                // spreadsheet, and formulas treat them differently.
                Value::Null => continue,
                // Excel stores every number as an f64, so an integer past 2^53
                // cannot be written as a number without losing digits — the
                // same reason decimals stay text just below. A BIGINT id is
                // exactly the value where that matters, so it goes as text.
                Value::Int(i) if i.unsigned_abs() <= MAX_EXACT_INT => {
                    sheet.write_number(excel_row, col, *i as f64)
                }
                Value::Int(i) => sheet.write_string(excel_row, col, i.to_string()),
                Value::Float(f) => sheet.write_number(excel_row, col, *f),
                Value::Bool(b) => sheet.write_boolean(excel_row, col, *b),
                other => sheet.write_string(excel_row, col, cell_text(other)),
            }
            .map_err(|e| FaroError::Io(e.to_string()))?;
        }
    }

    workbook
        .save_to_writer(super::create_output(path)?)
        .map_err(|e| FaroError::Io(e.to_string()))?;
    Ok(result.rows.len() as u64)
}

/// Suggest a filename for a result, without illegal path characters.
pub fn suggested_filename(base: &str, format: ExportFormat) -> String {
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = if cleaned.trim_matches('_').is_empty() {
        "export"
    } else {
        cleaned.trim_matches('_')
    };
    format!("{stem}.{}", format.extension())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ColumnInfo;

    fn sample() -> ResultSet {
        ResultSet {
            columns: vec![
                ColumnInfo {
                    name: "id".into(),
                    type_name: "int4".into(),
                },
                ColumnInfo {
                    name: "name".into(),
                    type_name: "text".into(),
                },
                ColumnInfo {
                    name: "amount".into(),
                    type_name: "numeric".into(),
                },
            ],
            rows: vec![
                vec![
                    Value::Int(1),
                    Value::Text("Ada".into()),
                    Value::Decimal("12345678901234567890.12".into()),
                ],
                vec![Value::Int(2), Value::Null, Value::Null],
                vec![
                    Value::Int(3),
                    Value::Text("O'Brien, \"quoted\"".into()),
                    Value::Float(1.5),
                ],
            ],
            truncated: false,
            elapsed_ms: 1,
        }
    }

    fn opts(format: ExportFormat) -> ExportOptions {
        ExportOptions {
            format,
            include_header: true,
            table_name: Some("people".into()),
            sanitize_formulas: true,
        }
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("faro_export_{}_{name}", std::process::id()))
    }

    #[test]
    fn csv_quotes_separators_and_leaves_null_empty() {
        let path = tmp("basic.csv");
        write_file(&path, &sample(), &opts(ExportFormat::Csv), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(text.starts_with("id,name,amount\n"));
        // A comma and a quote inside a value must not break the column layout.
        assert!(text.contains(r#""O'Brien, ""quoted""""#), "{text}");
        // NULL is an empty field, which is what loaders expect.
        assert!(text.contains("2,,\n"), "{text}");
    }

    #[test]
    fn csv_can_omit_the_header() {
        let path = tmp("noheader.csv");
        let mut o = opts(ExportFormat::Csv);
        o.include_header = false;
        write_file(&path, &sample(), &o, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(!text.starts_with("id,name"));
        assert!(text.starts_with("1,Ada"));
    }

    #[test]
    fn csv_preserves_decimal_digits() {
        let path = tmp("decimal.csv");
        write_file(&path, &sample(), &opts(ExportFormat::Csv), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(
            text.contains("12345678901234567890.12"),
            "precision lost: {text}"
        );
    }

    #[test]
    fn tsv_uses_tabs() {
        let path = tmp("basic.tsv");
        write_file(&path, &sample(), &opts(ExportFormat::Tsv), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(text.starts_with("id\tname\tamount\n"), "{text}");
    }

    /// A result whose contents are hostile to a spreadsheet.
    fn formula_sample() -> ResultSet {
        ResultSet {
            columns: vec![ColumnInfo {
                name: "payload".into(),
                type_name: "text".into(),
            }],
            rows: vec![
                vec![Value::Text("=1+1".into())],
                vec![Value::Text(r#"=HYPERLINK("http://evil/","click")"#.into())],
                vec![Value::Text("+1234".into())],
                vec![Value::Text("-1+2".into())],
                vec![Value::Text("@SUM(A1:A9)".into())],
                vec![Value::Text("\t=1+1".into())],
                // The case `FORMULA_LEAD`'s own doc comment names: Excel strips
                // leading whitespace before deciding what a cell is, so a plain
                // space in front of `=` hides a formula from a first-character
                // check that does not list the space.
                vec![Value::Text(" =1+1".into())],
                // Must be left alone: these are ordinary data.
                vec![Value::Text("Ada".into())],
                vec![Value::Text("a=b".into())],
                vec![Value::Null],
            ],
            truncated: false,
            elapsed_ms: 1,
        }
    }

    #[test]
    fn csv_neutralizes_spreadsheet_formulas() {
        let path = tmp("formula.csv");
        write_file(&path, &formula_sample(), &opts(ExportFormat::Csv), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let lines: Vec<&str> = text.lines().skip(1).collect();
        // csv quotes a field once it contains the apostrophe-prefixed comma or
        // quote, so assert on the parsed field rather than the raw line.
        let mut rdr = csv::ReaderBuilder::new()
            .has_headers(true)
            .from_reader(text.as_bytes());
        let fields: Vec<String> = rdr
            .records()
            .map(|r| r.unwrap().get(0).unwrap().to_string())
            .collect();

        assert_eq!(fields[0], "'=1+1");
        assert_eq!(fields[1], r#"'=HYPERLINK("http://evil/","click")"#);
        assert_eq!(fields[2], "'+1234");
        assert_eq!(fields[3], "'-1+2");
        assert_eq!(fields[4], "'@SUM(A1:A9)");
        assert_eq!(fields[5], "'\t=1+1");
        assert_eq!(fields[6], "' =1+1", "a leading space still hides a formula");
        // Untouched.
        assert_eq!(fields[7], "Ada");
        assert_eq!(fields[8], "a=b");
        assert_eq!(fields[9], "");
        assert_eq!(lines.len(), 10);
    }

    #[test]
    fn numbers_are_never_apostrophized() {
        // `-5` is a number, not a formula. Prefixing it made every negative
        // value in a CSV unreadable as a number.
        let rs = ResultSet {
            columns: vec![
                ColumnInfo {
                    name: "i".into(),
                    type_name: "int4".into(),
                },
                ColumnInfo {
                    name: "d".into(),
                    type_name: "numeric".into(),
                },
                ColumnInfo {
                    name: "f".into(),
                    type_name: "float8".into(),
                },
                ColumnInfo {
                    name: "t".into(),
                    type_name: "text".into(),
                },
            ],
            rows: vec![vec![
                Value::Int(-5),
                Value::Decimal("-1.25".into()),
                Value::Float(-0.5),
                Value::Text("-1+2".into()),
            ]],
            truncated: false,
            elapsed_ms: 0,
        };
        let path = tmp("negative.csv");
        write_file(&path, &rs, &opts(ExportFormat::Csv), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        // The text cell is still neutralized; the numbers are left alone.
        assert_eq!(text.lines().nth(1), Some("-5,-1.25,-0.5,'-1+2"), "{text}");
    }

    #[test]
    fn a_value_faro_cannot_read_is_refused_rather_than_written_as_its_type_name() {
        let rs = ResultSet {
            columns: vec![
                ColumnInfo {
                    name: "id".into(),
                    type_name: "int4".into(),
                },
                ColumnInfo {
                    name: "span".into(),
                    type_name: "interval".into(),
                },
            ],
            rows: vec![vec![Value::Int(1), Value::Unsupported("INTERVAL".into())]],
            truncated: false,
            elapsed_ms: 0,
        };
        for format in [
            ExportFormat::Csv,
            ExportFormat::Tsv,
            ExportFormat::Json,
            ExportFormat::Sql,
            ExportFormat::Xlsx,
        ] {
            let path = tmp(&format!("unsupported.{}", format.extension()));
            let _ = std::fs::remove_file(&path);
            let err = write_file(&path, &rs, &opts(format), None).unwrap_err();
            assert!(err.to_string().contains("\"span\""), "{format:?}: {err}");
            assert!(
                err.to_string().contains("CAST(span AS TEXT)"),
                "{format:?}: {err}"
            );
            // Refused before the file was created, so nothing half-written
            // is left to be mistaken for an export.
            assert!(!path.exists(), "{format:?} left a file behind");
        }
    }

    #[test]
    fn a_formula_shaped_column_name_is_neutralized_too() {
        let mut rs = formula_sample();
        rs.columns[0].name = "=cmd".into();
        let path = tmp("formula_header.csv");
        write_file(&path, &rs, &opts(ExportFormat::Csv), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(text.starts_with("'=cmd\n"), "{text}");
    }

    #[test]
    fn formula_sanitizing_can_be_turned_off() {
        let path = tmp("formula_off.csv");
        let options = ExportOptions {
            sanitize_formulas: false,
            ..opts(ExportFormat::Csv)
        };
        write_file(&path, &formula_sample(), &options, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(text.contains("\n=1+1\n"), "{text}");
    }

    #[test]
    fn json_and_sql_exports_are_not_apostrophized() {
        // Only the spreadsheet-facing formats need this; adding an apostrophe
        // to JSON or a SQL literal would corrupt the value.
        let json_path = tmp("formula.json");
        write_file(
            &json_path,
            &formula_sample(),
            &opts(ExportFormat::Json),
            None,
        )
        .unwrap();
        let text = std::fs::read_to_string(&json_path).unwrap();
        let _ = std::fs::remove_file(&json_path);
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed[0]["payload"], "=1+1", "JSON value was altered");

        let sql_path = tmp("formula.sql");
        write_file(&sql_path, &formula_sample(), &opts(ExportFormat::Sql), None).unwrap();
        let text = std::fs::read_to_string(&sql_path).unwrap();
        let _ = std::fs::remove_file(&sql_path);
        // The literal must hold `=1+1`, not `'=1+1`.
        assert!(text.contains(r#"VALUES ('=1+1')"#), "{text}");
        assert!(!text.contains(r#"VALUES ('''=1+1')"#), "{text}");
    }

    #[test]
    fn json_keeps_decimals_as_strings() {
        let path = tmp("basic.json");
        write_file(&path, &sample(), &opts(ExportFormat::Json), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.len(), 3);
        // A JSON number here would round the value past 2^53.
        assert!(parsed[0]["amount"].is_string(), "{}", parsed[0]);
        assert_eq!(parsed[0]["id"], 1);
        assert!(parsed[1]["name"].is_null());
    }

    #[test]
    fn an_empty_json_export_is_an_empty_array() {
        let empty = ResultSet {
            columns: sample().columns,
            rows: vec![],
            truncated: false,
            elapsed_ms: 0,
        };
        let path = tmp("empty_array.json");
        write_file(&path, &empty, &opts(ExportFormat::Json), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        assert!(parsed.is_empty(), "{text}");
    }

    #[test]
    fn json_disambiguates_duplicate_column_names() {
        let mut r = sample();
        r.columns[1].name = "id".into();
        let path = tmp("dupes.json");
        write_file(&path, &r, &opts(ExportFormat::Json), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let parsed: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        // Neither column may be dropped just because SQL allowed the collision.
        assert!(parsed[0].get("id").is_some());
        assert!(parsed[0].get("id_2").is_some());
    }

    #[test]
    fn sql_export_escapes_quotes_and_names_the_table() {
        let path = tmp("basic.sql");
        write_file(&path, &sample(), &opts(ExportFormat::Sql), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(
            text.contains(r#"INSERT INTO "people" ("id", "name", "amount")"#),
            "{text}"
        );
        assert!(text.contains("'O''Brien, \"quoted\"'"), "{text}");
        assert!(text.contains("NULL"), "{text}");
        assert_eq!(text.lines().count(), 3);
    }

    #[test]
    fn xlsx_is_written_and_is_a_real_workbook() {
        let path = tmp("basic.xlsx");
        let rows = write_file(&path, &sample(), &opts(ExportFormat::Xlsx), None).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(rows, 3);
        // xlsx is a zip; the magic bytes confirm a real file was produced.
        assert_eq!(&bytes[..2], b"PK", "not a zip container");
    }

    #[test]
    fn an_empty_result_still_writes_a_valid_file() {
        let empty = ResultSet {
            columns: sample().columns,
            rows: vec![],
            truncated: false,
            elapsed_ms: 0,
        };
        for format in [
            ExportFormat::Csv,
            ExportFormat::Json,
            ExportFormat::Sql,
            ExportFormat::Xlsx,
        ] {
            let path = tmp(&format!("empty.{}", format.extension()));
            let rows = write_file(&path, &empty, &opts(format), None).unwrap();
            assert_eq!(rows, 0);
            assert!(path.exists(), "{format:?} produced no file");
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn suggested_filenames_are_path_safe() {
        assert_eq!(
            suggested_filename("authors", ExportFormat::Csv),
            "authors.csv"
        );
        assert_eq!(
            suggested_filename("public.my table/x", ExportFormat::Json),
            "public_my_table_x.json"
        );
        assert_eq!(suggested_filename("", ExportFormat::Sql), "export.sql");
        assert_eq!(suggested_filename("///", ExportFormat::Csv), "export.csv");
    }

    #[test]
    fn bytes_export_as_hex_rather_than_raw_binary() {
        let r = ResultSet {
            columns: vec![ColumnInfo {
                name: "b".into(),
                type_name: "bytea".into(),
            }],
            rows: vec![vec![Value::Bytes(vec![0xde, 0xad])]],
            truncated: false,
            elapsed_ms: 0,
        };
        let path = tmp("bytes.csv");
        write_file(&path, &r, &opts(ExportFormat::Csv), None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(text.contains("dead"), "{text}");
    }
}
