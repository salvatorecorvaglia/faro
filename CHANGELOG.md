# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- Update CodeMirror and the virtualized list dependencies, including
  `@tanstack/react-virtual` `3.15.7`.
- Update Rust dependencies, including `thiserror` `2.0.30`, `async-trait`
  `0.1.96`, and `rust_xlsxwriter` `0.109.0`.
- Remove unused IPC commands for listing saved and active connections.
- Update pnpm to `12.31.0` and Biome to `2.6.12`, and add the Biome schema
  reference to `biome.json`.
- Configure Dependabot cooldowns, grouped minor and patch updates, scoped commit
  messages, and keep test database major upgrades in individual pull requests.
- Fail release publication when `CHANGELOG.md` has no section for the release
  tag.

### Security

- Update `zbus` to `5.19.1` to address `RUSTSEC-2026-0724`.

## [1.4.1] - 2026-12-23

### Added

- Suggest downloads on the website based on the visitor’s operating system
  and CPU architecture.
- Add a GitHub Pages site with a list of supported databases and screenshots of
  the SQL editor and command palette.

### Changed

- Require Node.js `24.15.0` or later.
- Update TypeScript to `7.1.2`.
- Deploy the GitHub Pages site from `site/` with GitHub Actions.
- Update frontend and Rust dependencies, including Playwright `1.66.1`, Vite
  `8.4.4`, Biome `2.6.11`, `rusqlite` `0.44.0`, and `rust_xlsxwriter` `0.106.0`.
- Require successful CI for the tagged commit before building release
  artifacts, allow manual CI runs, and add weekly Dependabot checks for Docker
  Compose files.
- Expand `.gitignore` to exclude local runtime and deployment state, Playwright
  blob reports and caches, and agent tooling directories.
- Rename the test Docker Compose file to `tests/compose.yaml` and update CI,
  scripts, documentation, and live-engine tests to use it.

### Fixed

- Escape backslashes when quoting ClickHouse identifiers and PostgreSQL string
  literals.

## [1.4.0] - 2026-12-11

### Added

- Add a privacy setting to pause query history and draft saving.
- Add cancellation controls for backups, restores, and whole-table exports.

### Changed

- Stream SQL restores with a 64 MiB limit per statement. Restoring from the
  preview runs the same private copy Faro inspected, even if the original
  file changes.
- Stream keyless table exports and backups from a single query in bounded
  batches, preserving duplicate rows across batch boundaries.
- Add arrow-key navigation to workspace tabs and make saved-query actions
  available on keyboard focus.
- Install the browser revisions selected by the Playwright lockfile in CI,
  run dependency audits for releases, and share tested installer staging and
  updater feed generation across workflows.
- Refresh frontend and Rust dependencies, including Playwright 1.65.2,
  Vite 8.4.2, and Calamine 0.40.0.

### Fixed

- Use the connected engine's SQL rules for Run Statement at Cursor. Stop
  execution when the script safety check fails.
- Require InnoDB for managed MySQL and MariaDB edits and imports so failed or
  cancelled writes can roll back.
- Cancel operations owned by a retired connection session, invalidate its
  autocomplete cache, and require a table refresh before applying edits
  after reconnecting.
- Protect staged table edits during reload and import, and restore the
  displayed sort and filter settings when a page request fails.
- Preserve decimal precision when sorting and filtering query results, and
  distinguish columns with duplicate names.
- Show accurate backup scope and transfer availability. MongoDB page export
  remains available, and the UI disables whole-collection export and
  ClickHouse restore.
- Create the SQLite fixture explicitly in the connection replacement
  regression test so it runs on a clean checkout.

## [1.3.2] - 2026-12-02

### Changed

- Replace Faro's direct `chrono` dependency with `time` for SQL driver and
  backup timestamps, preserving fractional precision in query results and dumps.
  DuckDB still pulls in `chrono` through Apache Arrow.
- Update pnpm, CodeMirror, React Virtual, SQL Formatter, React Resizable Panels, and development dependencies. Update Tauri to `2.13.0` and its dialog plugin to `2.9.0`.
- Update DuckDB to `1.20001.0`, ZIP to `9.8.2`, and the Excel libraries Calamine and rust_xlsxwriter to `0.39.0` and `0.105.0`, respectively.

## [1.3.1] - 2026-11-23

### Added

- Add Linux ARM64 desktop release builds, including `linux-aarch64` updater artifacts in CI and release manifests.
- Add a build-time `FARO_DISABLE_UPDATE_CHECK=1` opt-out for the automatic startup update check.

### Changed

- Update Tauri JavaScript API to `2.12.5`, the CLI to `2.12.6`, the Rust runtime to `2.12.7`, tauri-build to `2.7.5`, UUID to `1.29.3`, zip to `9.7.0`, and sqlx-core to `0.9.1`; refresh lockfiles.
- Update rusqlite to `0.43.0`, react-resizable-panels to `4.24.1`, Biome to `2.6.8`, Testing Library user-event to `14.6.12`, and Vitest with V8 coverage to `5.1.1`; refresh Rust and frontend lockfiles and dependency overrides.
- Update sql-formatter to `15.9.1`.
- Add weekly Dependabot checks for GitHub Actions, frontend and Rust dependencies; refresh CI actions.
- Preserve tag-triggered CI runs, skip Rust dependency audits during release checks, and set explicit build and publication timeouts.

### Fixed

- Run required CI checks for Markdown-only pull requests.
- Run browser tests in the matching Playwright `1.65.1` container with preinstalled engines and dependencies to avoid browser setup timeouts.

## [1.3.0] - 2026-11-15

### Added

- Conflict protection for table edits: updates compare the original edited
  values, and deletes compare the original row, before applying changes.
  Changes whose original values cannot be compared safely are refused.
- Consistent snapshot backups where the engine supports them, with explicit
  best-effort consent when a snapshot is unavailable.
- Confirmation before closing, quitting or restarting for an update when tabs
  contain staged edits or database operations are still running.
- Connection status now indicates when saved settings or credentials require
  a reconnect to take effect.
- Browser and native desktop smoke tests, shared frontend/backend IPC contract
  fixtures, and production startup and JavaScript bundle-size checks in CI.

### Changed

- Defer loading the SQL editor, formatter and tab UI to reduce startup assets.
- Sort and filter result pages larger than 2,000 rows in a worker, and virtualize
  columns as well as rows for wide tables.
- Apply estimated memory budgets to results, query runs, cached data and tab
  results; limit materialized workbook and restore inputs and editor submissions.
  These limits govern retained data rather than total process memory.
- Stream JSON imports and ClickHouse responses, bound import batches by bytes
  as well as rows, and move output file I/O to a bounded background writer.
- Serialize editor submissions per connection and give managed edits, imports
  and restores separate sessions to preserve editor transaction ownership.
- Migrate SQLite sessions to bundled `rusqlite` 0.42, use SQLx 0.9 engine crates
  directly for PostgreSQL and MySQL, and replace the SQL Server pool manager
  with one built against Tiberius 0.13.
- Refresh frontend and Rust dependencies and raise the minimum Rust version
  to 1.94.
- Run native macOS smoke tests on macOS 15 and retain native smoke logs and
  reports as CI artifacts when checks fail.
- Improve modal scrolling, focus restoration, platform-specific shortcut labels,
  keyboard access to tab controls, and text contrast in both themes.
- Clarify that read-only mode helps prevent accidental writes; database
  privileges remain necessary to enforce access restrictions.

### Fixed

- Prevent stale query, table, formatting and progress responses from replacing
  newer state, and prevent repeated actions from starting duplicate operations.
- Keep cancelled operations registered until cleanup completes, isolate
  cancellation to the session that owns the work, and await commits already
  issued before reporting their result. SQL Server cancellation waits for the
  executing statement to drain before rollback.
- Keep same-named tables in different schemas independently selectable for
  backups, and require a fresh best-effort decision each time the dialog opens.
- Reject oversized sparse Excel ranges before dense allocation and preserve
  producer errors during streaming imports.
- Report credential deletion failures, retain fallback credentials after failed
  replacement, and clear obsolete fallback values after successful persistence.
- Restore SQL Server isolation settings after snapshot cleanup and use MySQL's
  simple protocol for transaction control.
- Allow Tauri IPC connections through the content security policy so desktop
  commands can reach the backend.
- Embed native smoke-test assets correctly on Windows, keep checks running
  when the test window is obscured, and report startup failures and timeouts
  with page-load and process diagnostics.

### Security

- Detect quoted side-effecting function names in read-only SQL checks.
- Create transfer outputs exclusively inside private temporary directories,
  refuse injected symlinks, and preserve existing destinations when replacement
  fails.

## [1.2.0] - 2026-10-28

### Changed

- Updated frontend and Rust dependencies, including the SQL editor, virtualized
  grid, DuckDB and Excel import/export libraries.
- CI now cancels superseded runs and reports database startup diagnostics when
  integration test services fail to start.
- Require the reusable CI quality checks before packaging releases.
- Update Tokio to `1.54.1` and Biome to `2.6.3`.
- Refresh the application logo and documentation, and use ad-hoc signing for macOS bundles.

### Fixed

- Pinned `rusqlite` to a version that shares the native SQLite library with
  SQLx, avoiding conflicting SQLite library dependencies during builds.
- Pinned the SQL Server driver to the version used by its connection pool.
- Disable sccache on Windows for Rust tests and release builds.

### Security

- Disabled unused Windows authentication dependencies in the SQL Server
  connection pool, removing the vulnerable `rand` 0.7 dependency. SQL Server
  connections continue to use username and password authentication.
- Disable legacy ZIP support in the Tauri updater to remove ZIP dependencies with unpatched advisories, retaining native v2 updates, Rustls TLS and system-proxy support.

## [1.1.0] - 2026-10-16

### Added

- Query tabs now survive a restart: an unsaved query's title, connection, text
  and row limit are restored on the next launch. Table tabs and results are not
  restored, being reopened or re-run in a click.
- Exports of a query's or a table page's results are written from the backend's
  own copy of the rows rather than from the UI, so values the grid only shows as
  a size (large binary data) export faithfully.
- Whole-table JSON exports now stream to disk page by page, like CSV and TSV,
  instead of holding the entire table in memory twice.
- A confirmation before ⌘↵ runs a multi-statement script that writes data or
  schema, which points to ⌘⇧↵ for running only the statement under the cursor.
- Editing a table through a binary primary key now works: keys are sent and
  matched as the value they were read as, not the text the grid displays.
- Per-engine SQL highlighting and quoting in the editor for MySQL, MariaDB and
  SQL Server (backtick and bracket identifiers), alongside Postgres and SQLite.
- SQL Server backups preserve `IDENTITY` columns and restore their values,
  resetting the identity past the highest key inserted.
- Postgres backups rebuild a faithful `CREATE TABLE`, keeping identity and
  generated columns, sequences, `UNIQUE`, `CHECK` and `EXCLUDE` constraints,
  enum types and array columns.
- DuckDB support for nested types (lists, arrays, `STRUCT`, `MAP`, `UNION`) and
  for intervals and temporal values, and working statement cancellation.
- CSV imports detect the field separator from the file, so the semicolon-
  separated files Excel writes in much of Europe import as columns.
- Failed statements now carry the engine's own error code (SQLSTATE or SQL
  Server number), shown beneath the message.
- A disconnect action on a connection is now distinct from deleting it, and
  asks first when it would cancel a running query or strand unsaved changes.
- SQL Server stored procedures are run as queries, so `EXEC` shows its result
  set rather than only a row count.

### Changed

- ⇧↵ no longer runs a query; ⌘↵ is the run shortcut, as Shift-Enter is a newline
  in most other editors.
- "Run statement under cursor" resolves the statement against the editor's live
  document and cursor rather than a debounced hint, so it can no longer run the
  statement the cursor has already left.
- Table tabs remember their page, sort and filters across switches, and show the
  page already loaded instead of re-querying; a superseded load is cancelled.
- Backups and exports are written to a temporary file and moved into place only
  when complete, so a failed or cancelled one leaves no file that looks finished.
- Backups drop tables children-first, and skip redundant foreign keys where the
  engine's own `CREATE TABLE` already declares them.
- Postgres user queries run over the simple protocol, so enums, `inet`, ranges,
  arrays, `interval` and extension types are read instead of showing as
  unsupported.
- Binary values larger than 256 bytes cross to the UI as their size alone, and
  integers beyond JavaScript's safe range cross as exact decimal text rather
  than being silently rounded.
- The pool never retires the session connection, so an open transaction, temp
  tables and session settings survive a long idle period.
- MySQL's read-only session setting is applied to every connection the pool
  opens, not once at connect, so it cannot be lost when a connection is replaced.
- Listing collections and inferring their fields on MongoDB runs concurrently
  rather than one round trip at a time.
- Keychain calls run off the main thread, so a slow or prompting keychain no
  longer freezes the window.
- Quitting waits at most a few seconds for connections to close rather than
  blocking on an unreachable server.

### Fixed

- Statements led by a comment are classified correctly, so a commented `SELECT`
  is no longer run as a write or refused on a read-only connection.
- A cursor resting just after a statement's `;` on the same line now runs that
  statement, not the one on the next line.
- Comment-only fragments are dropped before execution, so a script ending in a
  comment no longer fails on MySQL with "Query was empty".
- The read-only guard now refuses `PRAGMA name(value)` writes and side-effecting
  functions such as `set_config`, `nextval`, `dblink` and the `lo_*` family that
  have no write keyword.
- SQL Server backups write booleans as `bit` values (`1`/`0`) instead of
  `TRUE`/`FALSE`, which failed to restore.
- Postgres arrays are dumped as `'{…}'` text, so typed arrays restore.
- Spreadsheet-formula escaping no longer prefixes numbers, dates or ids, which
  turned every negative number into text.
- Values Faro cannot read are refused on export and backup with an explanation,
  rather than being written out as the column's type name.
- Excel exports refuse a table larger than a worksheet up front, before writing.
- Grid edits no longer treat `interval`, `point` or array columns as integers
  and emit an unquoted number where the engine needs quoted text.
- A paginated query ending in a line comment no longer swallows the closing
  parenthesis and fails to parse.

### Removed

- The `export_result` command, replaced by `export_cached`.

### Security

- Read-only connections are enforced beyond the leading keyword: a write can no
  longer hide behind a `PRAGMA` call or a side-effecting function, and MySQL's
  session read-only setting cannot be lost when the pool replaces a connection.
- MongoDB connections that would not negotiate TLS now say so, since credentials
  would otherwise cross the network in the clear.

## [1.0.0] - 2026-09-24

### Added

- First implementation of Faro.
