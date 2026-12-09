use std::path::PathBuf;
use tauri::{Emitter, State};

use super::AppState;
use crate::error::Result;
use crate::transfer::backup::{
    self, BackupOptions, BackupProgress, BackupResult, RestoreOptions, RestoreResult,
};

/// Event name the frontend listens on for backup progress.
const BACKUP_PROGRESS: &str = "faro://backup-progress";
const RESTORE_PROGRESS: &str = "faro://restore-progress";

/// Write a dump of the connected database.
///
/// Progress is emitted as events rather than returned at the end: a backup of a
/// large table takes long enough that silence is indistinguishable from a hang.
///
/// `query_id` is registered with the same connection-scoped cancellation
/// registry a query uses, so the existing `cancel_query` command can stop a
/// backup mid-flight too — there is nothing backup-specific about it.
#[tauri::command]
pub async fn backup_database(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    connection_id: String,
    path: String,
    options: BackupOptions,
    query_id: String,
    allow_best_effort: Option<bool>,
) -> Result<BackupResult> {
    let target = PathBuf::from(&path);
    let (driver, _, query) = state
        .registry
        .begin_operation(&connection_id, &query_id, false)
        .await?;

    let _operation = query.submission(true).await?;
    let snapshot = driver.snapshot_session().await?;
    let consistent = snapshot.is_some();
    if !consistent && !allow_best_effort.unwrap_or(false) {
        return Err(crate::error::FaroError::Other(
            "A consistent snapshot is unavailable for this connection. Enable best-effort backup explicitly to continue; concurrent changes may appear in that backup.".into()
        ));
    }
    let reader: &dyn crate::driver::Driver = snapshot.as_deref().unwrap_or(&*driver);
    let result = backup::write_backup_with_consistency(
        reader,
        &target,
        &options,
        query.token(),
        consistent,
        |progress: BackupProgress| {
            let _ = app.emit(
                BACKUP_PROGRESS,
                serde_json::json!({ "queryId": query_id, "progress": progress }),
            );
        },
    )
    .await;
    // Close the read transaction even after cancellation or a disk error.
    if let Some(snapshot) = snapshot {
        let cleanup = snapshot.end_snapshot().await;
        if result.is_ok() {
            cleanup?;
        }
    }
    result.map(|mut result| {
        result.consistent_snapshot = consistent;
        result
    })
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RestoreProgress {
    done: usize,
    total: usize,
}

/// Execute a dump file against the connected database.
#[tauri::command]
pub async fn restore_database(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    connection_id: String,
    path: String,
    options: RestoreOptions,
    query_id: String,
    preparation_id: Option<String>,
) -> Result<RestoreResult> {
    let (driver, _, query) = state
        .registry
        .begin_operation(&connection_id, &query_id, true)
        .await?;
    if !driver.supports_restore() {
        return Err(crate::error::FaroError::Other(
            "Restore is unavailable for this engine.".into(),
        ));
    }
    let prepared = if let Some(preparation_id) = preparation_id {
        let mut slot = state
            .prepared_restore
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !slot.as_ref().is_some_and(|entry| {
            entry.id == preparation_id
                && entry.connection_id.as_deref() == Some(&connection_id)
                && entry.path == path
                && entry
                    .driver
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .is_some_and(|inspected| std::sync::Arc::ptr_eq(&inspected, &driver))
        }) {
            return Err(crate::error::FaroError::Other(
                "Select the dump again before restoring.".into(),
            ));
        }
        slot.take().expect("checked prepared dump").dump
    } else {
        backup::prepare_dump(
            PathBuf::from(&path),
            driver.dialect().lex_rules(),
            query.token(),
        )
        .await?
    };

    let _operation = query.submission(true).await?;
    let driver = driver.managed_session().await?;
    backup::restore_file(
        &*driver,
        prepared,
        &options,
        query.token(),
        |done, total| {
            let _ = app.emit(
            RESTORE_PROGRESS,
            serde_json::json!({ "queryId": query_id, "progress": RestoreProgress { done, total } }),
        );
        },
    )
    .await
}

pub(crate) struct PreparedRestore {
    id: String,
    connection_id: Option<String>,
    path: String,
    driver: Option<std::sync::Weak<dyn crate::driver::Driver>>,
    dump: backup::PreparedDump,
}

/// Prepare a private snapshot so the confirmation and restore use the same bytes.
#[tauri::command]
pub async fn inspect_backup(
    state: State<'_, AppState>,
    path: String,
    connection_id: Option<String>,
) -> Result<BackupFileInfo> {
    let driver = match connection_id.as_deref() {
        Some(id) => Some(state.registry.get(id).await?),
        None => None,
    };
    let rules = driver
        .as_ref()
        .map_or(crate::sql::LexRules::PERMISSIVE, |driver| {
            driver.dialect().lex_rules()
        });
    let dump = backup::prepare_dump(
        PathBuf::from(&path),
        rules,
        tokio_util::sync::CancellationToken::new(),
    )
    .await?;
    let id = uuid::Uuid::new_v4().to_string();
    let info = BackupFileInfo {
        preparation_id: id.clone(),
        statements: dump.total,
        bytes: dump.bytes,
        has_schema: dump.has_schema,
        first_lines: dump.first_lines.clone(),
    };
    *state
        .prepared_restore
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(PreparedRestore {
        id,
        connection_id,
        path,
        driver: driver.as_ref().map(std::sync::Arc::downgrade),
        dump,
    });
    Ok(info)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFileInfo {
    pub preparation_id: String,
    pub statements: usize,
    pub bytes: u64,
    pub has_schema: bool,
    pub first_lines: Vec<String>,
}
