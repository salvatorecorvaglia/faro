//! Live connections and in-flight queries.
//!
//! Holds the open `Driver` per connection id, and a cancellation token per
//! running query so the UI can abort one mid-flight instead of waiting for a
//! runaway statement to finish.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::driver::Driver;
use crate::error::{FaroError, Result};

/// An open connection and the properties of it that outlive any one command.
///
/// `read_only` and `name` live here rather than being re-read from the `Store`
/// on every call: the store is a mutex-guarded SQLite file, and a write guard
/// has to consult the flag before it can refuse anything.
struct Open {
    driver: Arc<dyn Driver>,
    read_only: bool,
    /// The connection's display name, for error messages that name it.
    name: String,
    config: Option<crate::model::ConnectionConfig>,
    credentials_changed: bool,
    operations: Arc<SessionOperations>,
}

type OperationLock = tokio::sync::Mutex<()>;
type OperationLocks<K> = Mutex<HashMap<K, Weak<OperationLock>>>;

fn operation_lock<K: Eq + std::hash::Hash>(
    locks: &OperationLocks<K>,
    key: K,
) -> Arc<OperationLock> {
    let mut locks = locks.lock().unwrap_or_else(|error| error.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = locks.entry(key).or_default();
    lock.upgrade().unwrap_or_else(|| {
        let active = Arc::new(OperationLock::new(()));
        *lock = Arc::downgrade(&active);
        active
    })
}

struct SessionOperations {
    generation: uuid::Uuid,
    lifetime: CancellationToken,
    editor: tokio::sync::Mutex<()>,
    managed: tokio::sync::Mutex<()>,
}

impl Default for SessionOperations {
    fn default() -> Self {
        Self {
            generation: uuid::Uuid::new_v4(),
            lifetime: CancellationToken::new(),
            editor: tokio::sync::Mutex::new(()),
            managed: tokio::sync::Mutex::new(()),
        }
    }
}

pub(crate) struct SessionStatus {
    pub driver: Arc<dyn Driver>,
    pub config: Option<crate::model::ConnectionConfig>,
    pub credentials_changed: bool,
    pub generation: uuid::Uuid,
}

type RunningKey = (String, String);

#[derive(Default)]
pub struct Registry {
    drivers: RwLock<HashMap<String, Open>>,
    /// Guarded by a plain `Mutex`, not the async one.
    ///
    /// Every operation on this map is a lookup or an insert with no `await`
    /// inside, so a blocking lock costs nothing — and it is what lets
    /// [`QueryGuard`]'s `Drop` deregister a finished query, which an async lock
    /// could not do from `Drop` at all.
    running: Mutex<HashMap<RunningKey, CancellationToken>>,
    lifecycle: OperationLocks<String>,
    active_operations: AtomicUsize,
}

impl Registry {
    pub fn has_running_operations(&self) -> bool {
        self.active_operations.load(Ordering::Acquire) != 0
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub async fn lifecycle(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        operation_lock(&self.lifecycle, id.to_string())
            .lock_owned()
            .await
    }

    pub async fn begin_operation(
        &self,
        connection_id: &str,
        query_id: &str,
        writable: bool,
    ) -> Result<(Arc<dyn Driver>, bool, QueryGuard<'_>)> {
        let drivers = self.drivers.read().await;
        let open = drivers
            .get(connection_id)
            .ok_or_else(|| FaroError::NotConnected(connection_id.to_owned()))?;
        if writable && open.read_only {
            return Err(FaroError::read_only(&open.name, None));
        }
        let guard = self.register(connection_id, query_id, open.operations.clone());
        Ok((open.driver.clone(), open.read_only, guard))
    }

    pub async fn insert(
        &self,
        connection_id: String,
        driver: Arc<dyn Driver>,
        read_only: bool,
        name: String,
    ) {
        self.insert_configured(connection_id, driver, read_only, name, None)
            .await;
    }

    pub async fn insert_configured(
        &self,
        connection_id: String,
        driver: Arc<dyn Driver>,
        read_only: bool,
        name: String,
        config: Option<crate::model::ConnectionConfig>,
    ) {
        let entry = Open {
            driver,
            read_only,
            name,
            config,
            credentials_changed: false,
            operations: Arc::default(),
        };
        // Replacing an entry drops the old pool; close it first so its sockets
        // are released rather than left to the Drop impl at an unknown time.
        //
        // The guard is bound and dropped before the await. Written as
        // `if let Some(old) = self.drivers.write().await.insert(..)`, the
        // temporary guard lives to the end of the `if let` block under edition
        // 2021 scoping, so the write lock was held across `close()` — which
        // waits for pool shutdown, blocking every other command meanwhile.
        let replaced = {
            let mut drivers = self.drivers.write().await;
            drivers.insert(connection_id, entry)
        };
        if let Some(old) = replaced {
            old.operations.lifetime.cancel();
            old.driver.close().await;
        }
    }

    pub async fn credentials_changed(&self, connection_id: &str) {
        if let Some(open) = self.drivers.write().await.get_mut(connection_id) {
            open.credentials_changed = true;
        }
    }

    pub async fn status(
        &self,
        connection_id: &str,
    ) -> (bool, Option<crate::model::ConnectionConfig>, bool) {
        self.session_status(connection_id)
            .await
            .map_or((false, None, false), |session| {
                (true, session.config, session.credentials_changed)
            })
    }

    pub(crate) async fn session_status(&self, connection_id: &str) -> Option<SessionStatus> {
        self.drivers
            .read()
            .await
            .get(connection_id)
            .map(|open| SessionStatus {
                driver: open.driver.clone(),
                config: open.config.clone(),
                credentials_changed: open.credentials_changed,
                generation: open.operations.generation,
            })
    }

    pub async fn active_config(
        &self,
        connection_id: &str,
    ) -> Option<crate::model::ConnectionConfig> {
        self.drivers
            .read()
            .await
            .get(connection_id)
            .and_then(|open| open.config.clone())
    }

    /// Driver and safety properties must come from the same registry generation.
    pub async fn session(&self, connection_id: &str) -> Result<(Arc<dyn Driver>, bool)> {
        self.drivers
            .read()
            .await
            .get(connection_id)
            .map(|open| (open.driver.clone(), open.read_only))
            .ok_or_else(|| FaroError::NotConnected(connection_id.to_string()))
    }

    pub async fn get(&self, connection_id: &str) -> Result<Arc<dyn Driver>> {
        self.drivers
            .read()
            .await
            .get(connection_id)
            .map(|o| o.driver.clone())
            .ok_or_else(|| FaroError::NotConnected(connection_id.to_string()))
    }

    /// The driver for a connection that is allowed to be written to.
    ///
    /// Every command that modifies data goes through this rather than `get`, so
    /// "open read-only" is enforced in one place instead of being re-checked —
    /// and eventually forgotten — at each call site. Engines that can enforce it
    /// themselves also do, but this is what makes the promise hold everywhere.
    pub async fn get_writable(&self, connection_id: &str) -> Result<Arc<dyn Driver>> {
        let drivers = self.drivers.read().await;
        let open = drivers
            .get(connection_id)
            .ok_or_else(|| FaroError::NotConnected(connection_id.to_string()))?;

        if open.read_only {
            return Err(FaroError::read_only(&open.name, None));
        }
        Ok(open.driver.clone())
    }

    pub async fn is_read_only(&self, connection_id: &str) -> bool {
        self.drivers
            .read()
            .await
            .get(connection_id)
            .is_some_and(|o| o.read_only)
    }

    pub async fn is_connected(&self, connection_id: &str) -> bool {
        self.drivers.read().await.contains_key(connection_id)
    }

    pub async fn connected_ids(&self) -> Vec<String> {
        self.drivers.read().await.keys().cloned().collect()
    }

    /// Close and forget a connection, cancelling anything still running on it.
    pub async fn remove(&self, connection_id: &str) {
        // Guard dropped before the await; see the note in `insert`.
        let removed = {
            let mut drivers = self.drivers.write().await;
            drivers.remove(connection_id)
        };
        if let Some(open) = removed {
            open.operations.lifetime.cancel();
            open.driver.close().await;
        }
    }

    /// Close every open connection. Called on app exit.
    pub async fn close_all(&self) {
        let ids: Vec<String> = self.drivers.read().await.keys().cloned().collect();
        for id in ids {
            self.remove(&id).await;
        }
    }

    fn register(
        &self,
        connection_id: &str,
        query_id: &str,
        operations: Arc<SessionOperations>,
    ) -> QueryGuard<'_> {
        self.active_operations.fetch_add(1, Ordering::AcqRel);
        let token = operations.lifetime.child_token();
        let key = running_key(connection_id, query_id);
        if let Some(previous) = self.lock_running().insert(key.clone(), token.clone()) {
            previous.cancel();
        }
        QueryGuard {
            registry: self,
            key,
            token,
            operations,
        }
    }

    /// Take the lock, recovering from poisoning rather than panicking.
    ///
    /// A panic elsewhere must not make every later query unrunnable; the map is
    /// only ever left in a consistent state.
    fn lock_running(&self) -> std::sync::MutexGuard<'_, HashMap<RunningKey, CancellationToken>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns false when the query already finished — a benign race when the
    /// user hits Cancel just as results arrive.
    pub fn cancel_query(&self, connection_id: &str, query_id: &str) -> bool {
        match self
            .lock_running()
            .get(&running_key(connection_id, query_id))
        {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    #[cfg(test)]
    fn begin_query(&self, connection_id: &str, query_id: &str) -> QueryGuard<'_> {
        self.register(connection_id, query_id, Arc::default())
    }
}

/// Keeps a running query registered for exactly as long as it is running.
///
/// Dropping it deregisters the query, so no early return can leak the
/// registration — see [`Registry::begin_query`].
pub struct QueryGuard<'a> {
    registry: &'a Registry,
    key: RunningKey,
    token: CancellationToken,
    operations: Arc<SessionOperations>,
}

impl QueryGuard<'_> {
    pub fn require_generation(&self, expected: Option<uuid::Uuid>) -> Result<()> {
        if expected.is_some_and(|generation| generation != self.operations.generation) {
            return Err(FaroError::Conflict(
                "The connection was reopened. Refresh the table before continuing.".into(),
            ));
        }
        Ok(())
    }

    pub async fn submission(&self, managed: bool) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let lock = if managed {
            &self.operations.managed
        } else {
            &self.operations.editor
        };
        tokio::select! {
            biased;
            _ = self.token.cancelled() => Err(FaroError::Cancelled),
            guard = lock.lock() => Ok(guard),
        }
    }

    /// The token to hand the driver, so a runaway statement can be aborted.
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for QueryGuard<'_> {
    fn drop(&mut self) {
        self.registry
            .active_operations
            .fetch_sub(1, Ordering::AcqRel);
        let mut running = self.registry.lock_running();
        if running.get(&self.key) == Some(&self.token) {
            running.remove(&self.key);
        }
    }
}

fn running_key(connection_id: &str, query_id: &str) -> RunningKey {
    (connection_id.to_owned(), query_id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_remains_running_until_the_operation_finishes() {
        let registry = Registry::new();
        let operation = registry.begin_query("c", "q");
        registry.cancel_query("c", "q");
        assert!(operation.token().is_cancelled());
        assert!(
            registry.has_running_operations(),
            "rollback may still be running"
        );
        drop(operation);
        assert!(!registry.has_running_operations());
    }

    #[test]
    fn dropping_a_superseded_operation_cannot_remove_its_replacement() {
        let registry = Registry::new();
        let first = registry.begin_query("c", "q");
        let second = registry.begin_query("c", "q");
        assert!(first.token().is_cancelled());
        drop(first);
        assert!(registry.cancel_query("c", "q"));
        assert!(second.token().is_cancelled());
    }

    #[tokio::test]
    async fn submissions_serialize_per_connection_and_cancel_while_queued() {
        let registry = Registry::new();
        let operations = Arc::new(SessionOperations::default());
        let first = registry.register("one", "first", operations.clone());
        let other = registry.begin_query("two", "other");
        let queued = registry.register("one", "queued", operations.clone());
        let editor = first.submission(false).await.unwrap();
        let _other = other.submission(false).await.unwrap();
        let _managed = first.submission(true).await.unwrap();

        let pending = queued.submission(false);
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut pending)
                .await
                .is_err()
        );
        operations.lifetime.cancel();
        assert!(matches!(pending.await, Err(FaroError::Cancelled)));
        assert!(first.token().is_cancelled());
        assert!(!other.token().is_cancelled());
        drop(editor);
    }

    #[tokio::test]
    async fn replacing_a_connection_retires_its_generation() {
        let temp = tempfile::tempdir().unwrap();
        rusqlite::Connection::open(temp.path().join("test.db")).unwrap();
        let config = crate::model::ConnectionConfig {
            id: "c".into(),
            name: "test".into(),
            engine: crate::model::Engine::Sqlite,
            host: String::new(),
            port: 0,
            username: String::new(),
            database: String::new(),
            file_path: Some(temp.path().join("test.db").to_string_lossy().into_owned()),
            ssl_mode: crate::model::SslMode::Prefer,
            color: None,
            read_only: false,
        };
        let registry = Registry::new();
        for index in 0..2 {
            let driver = crate::driver::connect(&config, None).await.unwrap();
            if index == 0 {
                registry
                    .insert_configured(
                        "c".into(),
                        Arc::from(driver),
                        false,
                        "test".into(),
                        Some(config.clone()),
                    )
                    .await;
                continue;
            }
            let generation = registry.session_status("c").await.unwrap().generation;
            let (_, _, old) = registry.begin_operation("c", "old", true).await.unwrap();
            let lease = old.submission(false).await.unwrap();
            registry
                .insert_configured(
                    "c".into(),
                    Arc::from(driver),
                    true,
                    "test".into(),
                    Some(config.clone()),
                )
                .await;
            assert_ne!(
                generation,
                registry.session_status("c").await.unwrap().generation
            );
            assert!(old.token().is_cancelled());
            assert!(matches!(
                registry.begin_operation("c", "write", true).await,
                Err(FaroError::ReadOnly(_))
            ));
            let (_, read_only, current) =
                registry.begin_operation("c", "new", false).await.unwrap();
            assert!(read_only);
            assert!(current.submission(false).await.is_ok());
            drop(lease);
            registry.remove("c").await;
            assert!(current.token().is_cancelled());
        }
    }

    #[tokio::test]
    async fn get_unknown_connection_is_not_connected_error() {
        let reg = Registry::new();
        assert!(matches!(
            reg.get("nope").await,
            Err(FaroError::NotConnected(_))
        ));
        assert!(!reg.is_connected("nope").await);
    }

    #[tokio::test]
    async fn cancel_signals_the_token() {
        let reg = Registry::new();
        let query = reg.begin_query("c1", "q1");
        let token = query.token();
        assert!(!token.is_cancelled());

        assert!(reg.cancel_query("c1", "q1"));
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancelling_a_finished_query_is_false_not_panic() {
        let reg = Registry::new();
        drop(reg.begin_query("c1", "q1"));
        assert!(!reg.cancel_query("c1", "q1"));
    }

    #[tokio::test]
    async fn a_query_is_deregistered_even_when_its_command_returns_early() {
        // The leak this guard exists to prevent: `export_table` removed its
        // registration with an ordinary call placed *after* a `?`, so a failure
        // on that path left the token behind for the life of the process.
        let reg = Registry::new();

        fn fails_early(reg: &Registry) -> Result<()> {
            let _query = reg.begin_query("c1", "q1");
            Err(FaroError::Other("something went wrong".into()))
        }

        assert!(fails_early(&reg).is_err());
        assert!(
            !reg.cancel_query("c1", "q1"),
            "the registration outlived the command that made it"
        );
    }

    #[tokio::test]
    async fn queries_are_scoped_per_connection() {
        // Same query id on two connections must not cancel each other.
        let reg = Registry::new();
        // The guards must stay alive: dropping one deregisters its query.
        let qa = reg.begin_query("c1", "shared");
        let qb = reg.begin_query("c2", "shared");
        let a = qa.token();
        let b = qb.token();

        reg.cancel_query("c1", "shared");

        assert!(a.is_cancelled());
        assert!(!b.is_cancelled(), "cancel leaked across connections");
    }
}
