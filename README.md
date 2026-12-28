<p align="center">
  <img src="resources/faro.svg" alt="Faro logo" width="96" height="96">
</p>

<p align="center">
  <a href="https://github.com/salvatorecorvaglia/faro/releases/latest"><img src="https://img.shields.io/github/v/release/salvatorecorvaglia/faro?label=release&style=flat-square&labelColor=14161b&color=397dbf" alt="Release"></a>
  <a href="https://github.com/salvatorecorvaglia/faro/releases"><img src="https://img.shields.io/github/downloads/salvatorecorvaglia/faro/total?label=downloads&style=flat-square&labelColor=14161b&color=449160" alt="Downloads"></a>
  <a href="https://github.com/salvatorecorvaglia/faro"><img src="https://img.shields.io/github/stars/salvatorecorvaglia/faro?label=stars&logo=github&logoColor=white&style=flat-square&labelColor=14161b&color=af7928" alt="Stars"></a>
  <a href="https://github.com/salvatorecorvaglia/faro/commits/main"><img src="https://img.shields.io/github/last-commit/salvatorecorvaglia/faro?label=last%20commit&style=flat-square&labelColor=14161b&color=c3437b" alt="Last commit"></a>
  <a href="https://github.com/salvatorecorvaglia/faro/blob/main/LICENSE"><img src="https://img.shields.io/github/license/salvatorecorvaglia/faro?label=license&style=flat-square&labelColor=14161b&color=6850d8" alt="License"></a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Windows-x64-397dbf?style=flat-square&labelColor=14161b" alt="Windows x64">
  <img src="https://img.shields.io/badge/macOS-Apple%20Silicon%20%7C%20Intel-c3437b?style=flat-square&labelColor=14161b&logo=apple&logoColor=white" alt="macOS Apple Silicon | Intel">
  <img src="https://img.shields.io/badge/Linux-x64%20%7C%20ARM64-af7928?style=flat-square&labelColor=14161b&logo=linux&logoColor=white" alt="Linux x64 | ARM64">
  <img src="https://img.shields.io/badge/built%20with-Rust%20%C2%B7%20Tauri%20%C2%B7%20React-6850d8?style=flat-square&labelColor=14161b" alt="Built with Rust · Tauri · React">
</p>

# Faro

**Fast, clean, cross-platform database client**

**Faro** is a lightweight, high-performance desktop application that provides a unified, intuitive interface to connect, query, edit, import/export, and manage relational, analytical, and document databases without requiring external command-line utilities.

![Faro editor](images/overview.png)

---

## Features ✨

- ⚡ **Multi-Engine Support**: Native drivers for **PostgreSQL**, **MySQL**, **MariaDB**, **SQLite**, **DuckDB**, **MongoDB**, **ClickHouse**, and **Microsoft SQL Server (MSSQL)** with configurable SSL/TLS connection modes, including verified HTTPS for ClickHouse unless TLS is disabled.
- 🛡️ **Read-Only Mode & Safety**: SQL validation and engine-supported read-only settings help prevent accidental writes. This is not an authorization boundary: use database credentials with restricted privileges when writes must be impossible.
- 🔒 **Secure Credential Storage**: Native OS password manager integration (macOS Keychain, Windows Credential Manager, Linux Secret Service via system `keyring`) with dynamic runtime re-probing and synchronized session fallback handling.
- 📝 **Advanced SQL Editor & Command Palette**: Built with CodeMirror 6 featuring schema-aware autocompletion, configurable per-tab row limits, query formatting (`sql-formatter`), multi-query execution, and a keyboard-first Command Palette (`Cmd+K` / `Ctrl+K`).
- 📊 **Virtualized Data Grid & High Precision**: Lightning-fast table rendering for massive datasets using `@tanstack/react-virtual`, complete with inline DML editing, dirty-state protection against accidental navigation loss, high-precision `BigDecimal` numerical decoding with normalized zero-stripping formatting, dynamic filtering, and column sorting.
- 📂 **Flexible Import, Export & Transfer**: Streamed exports and batched imports (bounded chunk processing for large CSV/TSV files with background cancellation support, formula injection sanitization, and pre-import confirmation prompts), Excel (`.xlsx`), JSON, and raw SQL dumps.
- ⚙️ **Embedded Databases**: Full zero-config support for embedded SQLite (`rusqlite`) and analytical DuckDB (`duckdb-rs`) workloads directly inside the client process.
- 🔄 **Automatic Application Updates**: Built-in update notifications and one-click upgrades powered by `tauri-plugin-updater` with native toast animations.
- 🎨 **Modern Interface**: Designed with Tailwind CSS v4 and dynamic resizable panels (`react-resizable-panels`) for an uncluttered user experience.

---

## 🗄️ Supported Database Engines

| Database Engine        | Type                | Connection Protocol / Driver                      | Test Suite Port |
| :--------------------- | :------------------ | :------------------------------------------------ | :-------------- |
| **PostgreSQL**         | Relational          | Native (`sqlx-postgres`)                          | `55432`         |
| **MySQL**              | Relational          | Native (`sqlx-mysql`)                             | `53306`         |
| **MariaDB**            | Relational          | Native (`sqlx-mysql`)                             | `53307`         |
| **SQLite**             | Embedded Relational | Bundled (`rusqlite` / `sqlx-sqlite`)              | Local file      |
| **DuckDB**             | Embedded Analytical | Bundled (`duckdb-rs`)                             | Local file      |
| **MongoDB**            | Document / NoSQL    | Native (`mongodb` Rust driver + BSON parser)      | `57017`         |
| **ClickHouse**         | Analytical Columnar | HTTP Interface (`reqwest`)                        | `58123`         |
| **SQL Server (MSSQL)** | Relational          | Native TDS (`tiberius` with `native-tls` + `bb8`) | `51433`         |

> **SQL Server read-only mode:** Faro checks statements and sets `ApplicationIntent=ReadOnly`. SQL Server uses this setting for routing according to the deployment. Use database credentials with restricted write privileges when writes must be impossible.

---

## Quick Start 🚀

### Installation

1. **Clone the repository**:

   ```bash
   git clone https://github.com/salvatorecorvaglia/faro.git
   cd faro
   ```

2. **Install frontend dependencies**:

   ```bash
   pnpm install
   ```

3. **Launch Faro in development mode**:

   ```bash
   pnpm tauri dev
   ```

   _This starts the Vite development server on `http://localhost:1420` and launches the native desktop client window with Hot Module Replacement (HMR)._

---

## Contributing 🤝

Contributions are welcome! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## Changelog 📜

Detailed release history and version changes can be found in [CHANGELOG.md](CHANGELOG.md).

## Security 🔐

If you discover a security vulnerability, please see our [Security Policy](SECURITY.md).

## License 📝

Distributed under the MIT License. See [LICENSE](LICENSE) for more information.

## Author ✍️

[Salvatore Corvaglia](https://github.com/salvatorecorvaglia)

## Project website

The standalone landing page lives in [site](site/index.html). Open `site/index.html` directly to preview it. The screenshots show Faro with fictional data.

To publish after merging into `main`, open **Settings → Pages**, choose **GitHub Actions** as the source, then run the **Pages** workflow on `main`. GitHub Pages serves the site at `https://salvatorecorvaglia.github.io/faro/`. No desktop build is required.
