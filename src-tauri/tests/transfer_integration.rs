//! Round-tripping real data out to a file and back into a database.
//!
//! The plan's exit criterion for this phase: export a table to CSV, import it
//! back, and get the same values. Run `./scripts/seed.sh` first.

use faro_lib::driver::{self, Driver};
use faro_lib::model::{ConnectionConfig, Engine, GuardedStatement, SslMode, TableRef, Value};
use faro_lib::transfer::export::{self, ExportFormat, ExportOptions};
use faro_lib::transfer::import::{self, ImportFormat};
use tokio_util::sync::CancellationToken;

struct Fixture {
    db: std::path::PathBuf,
    files: Vec<std::path::PathBuf>,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .join("tests/fixtures/faro_test.db");
        if !source.exists() {
            return None;
        }
        let db =
            std::env::temp_dir().join(format!("faro_transfer_{tag}_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        std::fs::copy(&source, &db).ok()?;
        Some(Self { db, files: vec![] })
    }

    fn file(&mut self, name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("faro_transfer_{}_{name}", std::process::id()));
        self.files.push(p.clone());
        p
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.db);
        for f in &self.files {
            let _ = std::fs::remove_file(f);
        }
    }
}

async fn open(f: &Fixture) -> Box<dyn Driver> {
    let config = ConnectionConfig {
        id: "t".into(),
        name: "t".into(),
        engine: Engine::Sqlite,
        host: String::new(),
        port: 0,
        username: String::new(),
        database: String::new(),
        file_path: Some(f.db.to_string_lossy().into_owned()),
        ssl_mode: SslMode::Prefer,
        color: None,
        read_only: false,
    };
    driver::connect(&config, None)
        .await
        .expect("connect failed")
}

macro_rules! fixture_or_skip {
    ($tag:expr) => {
        match Fixture::new($tag) {
            Some(f) => f,
            None => {
                eprintln!("skipping: run ./scripts/seed.sh to create the fixture");
                return;
            }
        }
    };
}

/// SQLite is schema-less as far as Faro is concerned, so `schema` stays `None`.
fn table(name: &str) -> TableRef {
    TableRef {
        schema: None,
        name: name.into(),
    }
}

fn opts(format: ExportFormat, table: &str) -> ExportOptions {
    ExportOptions {
        format,
        include_header: true,
        table_name: Some(table.into()),
        sanitize_formulas: true,
    }
}

#[tokio::test]
async fn a_table_round_trips_through_csv() {
    let mut f = fixture_or_skip!("roundtrip");
    let d = open(&f).await;

    // Export every author.
    let source = d
        .query(
            "SELECT id, name, email, bio FROM authors ORDER BY id",
            100,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let path = f.file("authors.csv");
    let written = export::write_file(
        &path,
        &source,
        &opts(ExportFormat::Csv, "authors"),
        Some(d.dialect()),
    )
    .unwrap();
    assert_eq!(written, 5);

    // Read it back and confirm the file describes what left the database.
    let (columns, rows) = import::read_rows(&path, ImportFormat::Csv, true).unwrap();
    assert_eq!(columns, vec!["id", "name", "email", "bio"]);
    assert_eq!(rows.len(), 5);

    // Import into a fresh table and compare values.
    d.execute(
        "CREATE TABLE authors_copy (id INTEGER PRIMARY KEY, name TEXT, email TEXT, bio TEXT)",
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let statements: Vec<GuardedStatement> = rows
        .iter()
        .map(|row| {
            let values: Vec<String> = row
                .iter()
                .map(|v| {
                    if v.is_empty() {
                        "NULL".to_string()
                    } else {
                        format!("'{}'", v.replace('\'', "''"))
                    }
                })
                .collect();
            GuardedStatement {
                sql: format!(
                    "INSERT INTO authors_copy (id, name, email, bio) VALUES ({})",
                    values.join(", ")
                ),
                expect: None,
            }
        })
        .collect();

    d.apply_transaction(&statements).await.unwrap();

    let copied = d
        .query(
            "SELECT id, name FROM authors_copy ORDER BY id",
            100,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(copied.rows.len(), 5);
    assert_eq!(copied.rows[0][1], Value::Text("Ada Lovelace".into()));

    // The awkward values must have survived the whole trip.
    let names: Vec<String> = copied
        .rows
        .iter()
        .filter_map(|r| match &r[1] {
            Value::Text(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert!(
        names.iter().any(|n| n == "Ken O'Brien"),
        "apostrophe lost: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.contains('Ó')),
        "unicode lost: {names:?}"
    );
}

#[tokio::test]
async fn null_survives_a_csv_round_trip_as_null() {
    let mut f = fixture_or_skip!("nulls");
    let d = open(&f).await;

    // `bio` is NULL for one author; it must come back NULL, not as "".
    let source = d
        .query(
            "SELECT id, bio FROM authors ORDER BY id",
            100,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let null_count = source.rows.iter().filter(|r| r[1] == Value::Null).count();
    assert!(null_count > 0, "fixture should contain a NULL bio");

    let path = f.file("nulls.csv");
    export::write_file(&path, &source, &opts(ExportFormat::Csv, "authors"), None).unwrap();

    let (_, rows) = import::read_rows(&path, ImportFormat::Csv, true).unwrap();
    let empties = rows.iter().filter(|r| r[1].is_empty()).count();
    assert_eq!(
        empties, null_count,
        "NULLs did not come back as empty fields"
    );
}

#[tokio::test]
async fn exporting_a_table_reads_past_the_first_page() {
    let mut f = fixture_or_skip!("paging");
    let d = open(&f).await;

    // access_log has 5000 rows — well past the 1000-row page the grid holds.
    // Exporting what is on screen would silently truncate to a fifth.
    //
    // Goes through the production helper rather than re-implementing the paging
    // loop here: a test that rebuilds the logic it is checking cannot catch the
    // logic being wrong.
    let combined = export::read_table_paged(&*d, &table("access_log"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(combined.rows.len(), 5000, "paged export lost rows");
    assert!(
        !combined.truncated,
        "every page was read, so the set is complete"
    );

    let path = f.file("access.csv");
    let written = export::write_file(
        &path,
        &combined,
        &opts(ExportFormat::Csv, "access_log"),
        None,
    )
    .unwrap();
    assert_eq!(written, 5000);

    let (_, rows) = import::read_rows(&path, ImportFormat::Csv, true).unwrap();
    assert_eq!(rows.len(), 5000);
}

#[tokio::test]
async fn a_paged_export_is_a_partition_of_the_table_not_a_resample() {
    let f = fixture_or_skip!("paging_distinct");
    let d = open(&f).await;

    // Build a keyed table larger than one read batch (5000), so the export has
    // to cross a page boundary.
    for sql in [
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, label TEXT)",
        "INSERT INTO wide (id, label) SELECT value, 'row-' || value \
         FROM (WITH RECURSIVE seq(value) AS \
               (SELECT 1 UNION ALL SELECT value + 1 FROM seq WHERE value < 12000) \
               SELECT value FROM seq)",
    ] {
        d.execute(sql, CancellationToken::new())
            .await
            .expect("could not build the wide table");
    }

    let exported = export::read_table_paged(&*d, &table("wide"), CancellationToken::new())
        .await
        .unwrap();

    // Counting rows is not enough: pages that overlap would duplicate some rows
    // and skip others while still totalling the right number. The property that
    // actually matters is that every id appears exactly once.
    let id_col = exported
        .columns
        .iter()
        .position(|c| c.name == "id")
        .expect("id column");
    let mut ids: Vec<i64> = exported
        .rows
        .iter()
        .map(|r| match &r[id_col] {
            Value::Int(n) => *n,
            other => panic!("expected an integer id, got {other:?}"),
        })
        .collect();

    assert_eq!(ids.len(), 12_000, "wrong number of rows exported");
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len(),
        12_000,
        "the pages overlapped: some rows were exported twice and others not at all"
    );
    assert_eq!(*ids.first().unwrap(), 1);
    assert_eq!(*ids.last().unwrap(), 12_000);
}

#[tokio::test]
async fn keyless_export_keeps_duplicates_and_exceeds_the_display_cap() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keyless.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE keyless (label TEXT, item INTEGER);
         WITH RECURSIVE seq(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < 105000)
         INSERT INTO keyless SELECT 'same', n % 7 FROM seq;",
        )
        .unwrap();
    let fixture = Fixture { db, files: vec![] };
    let driver = open(&fixture).await;
    let path = dir.path().join("keyless.csv");
    let rows = export::export_table_streaming(
        &*driver,
        &table("keyless"),
        &path,
        &opts(ExportFormat::Csv, "keyless"),
        Some(driver.dialect()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(rows, 105_001);
    let mut counts = [0; 7];
    for row in csv::Reader::from_path(path).unwrap().records() {
        let row = row.unwrap();
        assert_eq!(&row[0], "same");
        counts[row[1].parse::<usize>().unwrap()] += 1;
    }
    assert_eq!(
        counts,
        [15_001, 15_000, 15_000, 15_000, 15_000, 15_000, 15_000]
    );
}

#[tokio::test]
async fn a_streamed_export_is_a_partition_of_the_table_too() {
    // Same property as `a_paged_export_is_a_partition_of_the_table_not_a_resample`,
    // checked against the file `export_table_streaming` writes directly —
    // it must not silently disagree with the accumulate-then-write path it
    // replaced for CSV/TSV/SQL just because nothing is held in memory here.
    let mut f = fixture_or_skip!("paging_streamed");
    let d = open(&f).await;

    for sql in [
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, label TEXT)",
        "INSERT INTO wide (id, label) SELECT value, 'row-' || value \
         FROM (WITH RECURSIVE seq(value) AS \
               (SELECT 1 UNION ALL SELECT value + 1 FROM seq WHERE value < 12000) \
               SELECT value FROM seq)",
    ] {
        d.execute(sql, CancellationToken::new())
            .await
            .expect("could not build the wide table");
    }

    let path = f.file("wide_streamed.csv");
    let written = export::export_table_streaming(
        &*d,
        &table("wide"),
        &path,
        &opts(ExportFormat::Csv, "wide"),
        Some(d.dialect()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(written, 12_000, "wrong number of rows reported as written");

    let (header, rows) = import::read_rows(&path, ImportFormat::Csv, true).unwrap();
    let id_col = header.iter().position(|c| c == "id").expect("id column");
    let mut ids: Vec<i64> = rows
        .iter()
        .map(|r| r[id_col].parse::<i64>().expect("id should be numeric"))
        .collect();

    assert_eq!(ids.len(), 12_000, "wrong number of rows in the file");
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len(),
        12_000,
        "the pages overlapped: some rows were written twice and others not at all"
    );
    assert_eq!(*ids.first().unwrap(), 1);
    assert_eq!(*ids.last().unwrap(), 12_000);
}

#[tokio::test]
async fn a_streamed_export_of_an_empty_table_still_writes_a_header() {
    let mut f = fixture_or_skip!("paging_streamed_empty");
    let d = open(&f).await;

    d.execute(
        "CREATE TABLE empty_table (id INTEGER PRIMARY KEY, label TEXT)",
        CancellationToken::new(),
    )
    .await
    .expect("could not create the empty table");

    let path = f.file("empty_streamed.csv");
    let written = export::export_table_streaming(
        &*d,
        &table("empty_table"),
        &path,
        &opts(ExportFormat::Csv, "empty_table"),
        Some(d.dialect()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(written, 0);

    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        text, "id,label\n",
        "an empty table should still get a header row"
    );
}

#[tokio::test]
async fn json_export_round_trips_through_the_importer() {
    let mut f = fixture_or_skip!("json");
    let d = open(&f).await;

    let source = d
        .query(
            "SELECT id, name FROM authors ORDER BY id",
            100,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let path = f.file("authors.json");
    export::write_file(&path, &source, &opts(ExportFormat::Json, "authors"), None).unwrap();

    let (columns, rows) = import::read_rows(&path, ImportFormat::Json, true).unwrap();
    assert_eq!(columns, vec!["id", "name"]);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0][1], "Ada Lovelace");
}

#[tokio::test]
async fn sql_export_is_valid_sql_the_database_accepts() {
    let mut f = fixture_or_skip!("sqlfmt");
    let d = open(&f).await;

    let source = d
        .query(
            "SELECT id, name, email, bio FROM authors ORDER BY id",
            100,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let path = f.file("authors.sql");
    export::write_file(
        &path,
        &source,
        &opts(ExportFormat::Sql, "authors_copy"),
        Some(d.dialect()),
    )
    .unwrap();

    d.execute(
        "CREATE TABLE authors_copy (id INTEGER PRIMARY KEY, name TEXT, email TEXT, bio TEXT)",
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // Feeding the generated statements straight back is the real test of the
    // quoting and escaping.
    let text = std::fs::read_to_string(&path).unwrap();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        d.execute(line.trim_end_matches(';'), CancellationToken::new())
            .await
            .unwrap_or_else(|e| panic!("generated SQL was rejected: {e}\n{line}"));
    }

    let copied = d
        .query(
            "SELECT COUNT(*) FROM authors_copy",
            1,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(copied.rows[0][0], Value::Int(5));
}

#[tokio::test]
async fn xlsx_export_reads_back_through_calamine() {
    let mut f = fixture_or_skip!("xlsx");
    let d = open(&f).await;

    let source = d
        .query(
            "SELECT id, name FROM authors ORDER BY id",
            100,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let path = f.file("authors.xlsx");
    export::write_file(&path, &source, &opts(ExportFormat::Xlsx, "authors"), None).unwrap();

    let (columns, rows) = import::read_rows(&path, ImportFormat::Xlsx, true).unwrap();
    assert_eq!(columns, vec!["id", "name"]);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0][1], "Ada Lovelace");
}

// -- Streaming apply ------------------------------------------------------
//
// Import feeds statements to the driver over a channel instead of building
// every one first, so that a file larger than memory can still be loaded. The
// property that has to survive that change is the one the command promises:
// all of it lands, or none of it does.

mod streaming {
    use faro_lib::driver::{self, Driver};
    use faro_lib::model::{ApplyChunk, ConnectionConfig, Engine, GuardedStatement, SslMode};
    use tokio_util::sync::CancellationToken;

    async fn open_in_memory() -> Box<dyn Driver> {
        let config = ConnectionConfig {
            id: "test".into(),
            name: "test".into(),
            engine: Engine::Sqlite,
            host: String::new(),
            port: 0,
            username: String::new(),
            database: String::new(),
            file_path: Some(":memory:".into()),
            ssl_mode: SslMode::Prefer,
            color: None,
            read_only: false,
        };
        driver::connect(&config, None).await.expect("connect")
    }

    fn insert(n: i64) -> GuardedStatement {
        GuardedStatement {
            sql: format!("INSERT INTO t(n) VALUES ({n})"),
            expect: None,
        }
    }

    async fn count(d: &dyn Driver) -> i64 {
        let rows = d
            .query("SELECT COUNT(*) FROM t", 10, CancellationToken::new())
            .await
            .expect("count");
        match rows.rows.first().and_then(|r| r.first()) {
            Some(faro_lib::model::Value::Int(n)) => *n,
            other => panic!("unexpected count cell: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_batch_lands_when_the_producer_finishes() {
        let d = open_in_memory().await;
        d.execute("CREATE TABLE t(n INTEGER)", CancellationToken::new())
            .await
            .expect("create");

        let (tx, rx) = tokio::sync::mpsc::channel::<ApplyChunk>(2);
        let producer = tokio::spawn(async move {
            for batch in 0..5 {
                let stmts = (0..10).map(|n| insert(batch * 10 + n)).collect();
                tx.send(ApplyChunk::Batch(stmts)).await.expect("send");
            }
            tx.send(ApplyChunk::Done).await.expect("done");
        });

        d.apply_streaming(rx).await.expect("apply");
        producer.await.expect("producer");

        assert_eq!(count(&*d).await, 50, "not every batch was committed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_is_committed_when_the_producer_gives_up() {
        // The reason `Done` is an explicit message rather than the channel
        // simply closing. A producer that fails halfway — a malformed row, a
        // cancelled import — drops its sender, and that is indistinguishable
        // from success unless the successful case says so. Committing there
        // would commit half a file.
        let d = open_in_memory().await;
        d.execute("CREATE TABLE t(n INTEGER)", CancellationToken::new())
            .await
            .expect("create");

        let (tx, rx) = tokio::sync::mpsc::channel::<ApplyChunk>(2);
        let producer = tokio::spawn(async move {
            tx.send(ApplyChunk::Batch((0..10).map(insert).collect()))
                .await
                .expect("send");
            // Give up without sending Done.
            drop(tx);
        });

        let err = d.apply_streaming(rx).await.expect_err("should not commit");
        producer.await.expect("producer");

        assert!(
            err.to_string().contains("nothing was applied"),
            "unhelpful error: {err}"
        );
        assert_eq!(count(&*d).await, 0, "a partial import was committed");
    }
}

#[tokio::test]
async fn a_streamed_json_export_is_valid_and_complete_across_pages() {
    // JSON used to be built whole in memory before a byte was written. Streamed,
    // the array has to stay valid JSON across page boundaries — one missing or
    // extra comma between pages and the file does not parse at all.
    let mut f = fixture_or_skip!("paging_json");
    let d = open(&f).await;

    for sql in [
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, label TEXT)",
        "INSERT INTO wide (id, label) SELECT value, 'row-' || value \
         FROM (WITH RECURSIVE seq(value) AS \
               (SELECT 1 UNION ALL SELECT value + 1 FROM seq WHERE value < 12000) \
               SELECT value FROM seq)",
    ] {
        d.execute(sql, CancellationToken::new())
            .await
            .expect("could not build the wide table");
    }

    let path = f.file("wide_streamed.json");
    let written = export::export_table_streaming(
        &*d,
        &table("wide"),
        &path,
        &opts(ExportFormat::Json, "wide"),
        Some(d.dialect()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(written, 12_000);

    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
            .expect("the streamed JSON did not parse");
    let mut ids: Vec<i64> = parsed.iter().map(|o| o["id"].as_i64().unwrap()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 12_000, "rows were lost or repeated across pages");
    assert_eq!(parsed[0]["label"], "row-1");
}

#[tokio::test]
async fn a_table_too_large_for_a_worksheet_is_refused_while_reading() {
    // Excel holds 1,048,576 rows. Reading every row of a larger table into
    // memory only to be refused at the end wasted the whole wait; the capped
    // read stops as soon as the table proves too big.
    let f = fixture_or_skip!("xlsx_cap");
    let d = open(&f).await;

    let err = export::read_table_paged_capped(
        &*d,
        &table("access_log"),
        CancellationToken::new(),
        Some(100),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("Excel"), "{err}");

    // Within the cap, it reads the table as usual.
    let all = export::read_table_paged_capped(
        &*d,
        &table("access_log"),
        CancellationToken::new(),
        Some(10_000),
    )
    .await
    .unwrap();
    assert_eq!(all.rows.len(), 5000);
}

#[tokio::test]
async fn keyset_paging_over_a_composite_text_key_is_still_a_partition() {
    // Paging continues from the last key seen rather than by offset. With a
    // composite key, a page boundary falls in the middle of one `region`'s run
    // of rows; continuing from just `region` would skip the rest of that run.
    let f = fixture_or_skip!("keyset_composite");
    let d = open(&f).await;

    for sql in [
        "CREATE TABLE sales (region TEXT, seq INTEGER, amount INTEGER, \
         PRIMARY KEY (region, seq))",
        // 4 regions × 3000 rows: 12 000 rows, crossing two 5000-row pages
        // partway through a region.
        "INSERT INTO sales (region, seq, amount) \
         SELECT r.name, s.value, s.value * 10 \
         FROM (SELECT 'north' AS name UNION ALL SELECT 'south' \
               UNION ALL SELECT 'east' UNION ALL SELECT 'o''west') r \
         CROSS JOIN (WITH RECURSIVE seq(value) AS \
               (SELECT 1 UNION ALL SELECT value + 1 FROM seq WHERE value < 3000) \
               SELECT value FROM seq) s",
    ] {
        d.execute(sql, CancellationToken::new())
            .await
            .expect("could not build the sales table");
    }

    let exported = export::read_table_paged(&*d, &table("sales"), CancellationToken::new())
        .await
        .unwrap();

    let mut keys: Vec<(String, i64)> = exported
        .rows
        .iter()
        .map(|r| match (&r[0], &r[1]) {
            (Value::Text(region), Value::Int(seq)) => (region.clone(), *seq),
            other => panic!("unexpected key shape {other:?}"),
        })
        .collect();
    assert_eq!(keys.len(), 12_000, "wrong number of rows exported");
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 12_000, "keyset paging skipped or repeated rows");
}
