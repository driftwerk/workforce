//! Pending sign-in state: what a sign-in keeps between sending the person to
//! a provider and the provider's redirect back, keyed by the random `state`
//! the person carries through it. Short-lived, and taken once.
//!
//! [`SignInStateStore`] keeps opaque payloads per kind of sign-in, so one
//! kind never takes another's state; [`SignInStates`] is the typed view a
//! flow keeps its entries through. Here:
//!
//! - [`InMemorySignInStateStore`]: this process only.
//! - [`SqliteSignInStateStore`]: a file under the hub's data dir, which
//!   survives a restart.
//!
//! The hub adds a Postgres one that every hub instance shares.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use eyre::{eyre, Result, WrapErr};
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// How long a pending OAuth redirect flow waits for its callback.
pub const STATE_TTL: Duration = Duration::from_secs(600);

/// Keeps each sign-in's pending state until its callback takes it.
///
/// Expired entries are never returned, and are pruned as new ones are put;
/// a `take` is single-use across every caller, so a second take of one
/// `state` finds nothing even within its time.
#[async_trait]
pub trait SignInStateStore: Send + Sync {
    /// Keeps `payload` for `kind`'s sign-in `state` for `ttl`, replacing any
    /// kept there.
    async fn put(&self, kind: &str, state: &str, payload: &[u8], ttl: Duration) -> Result<()>;

    /// Removes `kind`'s payload for `state`, returning it while within its
    /// time.
    async fn take(&self, kind: &str, state: &str) -> Result<Option<Vec<u8>>>;
}

/// One kind of sign-in's entries in a [`SignInStateStore`], as `T`.
pub struct SignInStates<T> {
    store: Arc<dyn SignInStateStore>,
    kind: &'static str,
    ttl: Duration,
    of: PhantomData<fn() -> T>,
}

impl<T> Clone for SignInStates<T> {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            kind: self.kind,
            ttl: self.ttl,
            of: PhantomData,
        }
    }
}

impl<T: Serialize + DeserializeOwned> SignInStates<T> {
    pub fn new(store: Arc<dyn SignInStateStore>, kind: &'static str, ttl: Duration) -> Self {
        Self {
            store,
            kind,
            ttl,
            of: PhantomData,
        }
    }

    /// How long an entry waits for its callback.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    pub async fn put(&self, state: &str, entry: &T) -> Result<()> {
        let payload = serde_json::to_vec(entry).wrap_err("encoding sign-in state")?;
        self.store.put(self.kind, state, &payload, self.ttl).await
    }

    pub async fn take(&self, state: &str) -> Result<Option<T>> {
        self.store
            .take(self.kind, state)
            .await?
            .map(|payload| serde_json::from_slice(&payload).wrap_err("decoding sign-in state"))
            .transpose()
    }
}

/// A pending OAuth redirect flow: who started it, for which provider and
/// workspace, and its PKCE verifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateEntry {
    pub provider: String,
    pub uid: String,
    pub workspace: String,
    pub verifier: String,
}

/// The pending OAuth redirect flows of one kind of sign-in.
pub type OAuthStates = SignInStates<StateEntry>;

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Payloads by kind and state, each with when it lapses.
type Entries = HashMap<(String, String), (Vec<u8>, Instant)>;

/// [`SignInStateStore`] in this process's memory.
#[derive(Default)]
pub struct InMemorySignInStateStore {
    entries: Mutex<Entries>,
}

impl InMemorySignInStateStore {
    fn entries(&self) -> Result<std::sync::MutexGuard<'_, Entries>> {
        self.entries
            .lock()
            .map_err(|_| eyre!("sign-in state lock poisoned"))
    }
}

#[async_trait]
impl SignInStateStore for InMemorySignInStateStore {
    async fn put(&self, kind: &str, state: &str, payload: &[u8], ttl: Duration) -> Result<()> {
        let now = Instant::now();
        let mut entries = self.entries()?;
        entries.retain(|_, (_, until)| *until > now);
        entries.insert(
            (kind.to_string(), state.to_string()),
            (payload.to_vec(), now + ttl),
        );
        Ok(())
    }

    async fn take(&self, kind: &str, state: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .entries()?
            .remove(&(kind.to_string(), state.to_string()))
            .filter(|(_, until)| *until > Instant::now())
            .map(|(payload, _)| payload))
    }
}

/// [`SignInStateStore`] in a SQLite file, for a hub that keeps pending
/// sign-ins across a restart (`[oauth_state] backend = "sqlite"`). The file
/// is the hub's own, private to it.
pub struct SqliteSignInStateStore {
    conn: Mutex<Connection>,
}

impl SqliteSignInStateStore {
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path.as_ref())
            .wrap_err_with(|| format!("opening sign-in state database: {:?}", path.as_ref()))?;
        Self::with_connection(conn)
    }

    pub fn in_memory() -> Result<Self> {
        Self::with_connection(Connection::open_in_memory()?)
    }

    /// The schema, once: the table before it (one row per OAuth flow, its
    /// verifier in the clear) goes with whatever it held.
    fn with_connection(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "
            DROP TABLE IF EXISTS oauth_state;
            CREATE TABLE IF NOT EXISTS sign_in_state (
                kind        TEXT NOT NULL,
                state       TEXT NOT NULL,
                payload     BLOB NOT NULL,
                expires_at  INTEGER NOT NULL,
                PRIMARY KEY (kind, state)
            );
            CREATE INDEX IF NOT EXISTS sign_in_state_expires ON sign_in_state (expires_at);
            ",
        )
        .wrap_err("initialising the sign-in state schema")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| eyre!("sign-in state lock poisoned"))
    }
}

#[async_trait]
impl SignInStateStore for SqliteSignInStateStore {
    async fn put(&self, kind: &str, state: &str, payload: &[u8], ttl: Duration) -> Result<()> {
        let conn = self.conn()?;
        let now = now_unix();
        conn.execute(
            "DELETE FROM sign_in_state WHERE expires_at <= ?1",
            params![now],
        )
        .wrap_err("pruning expired sign-in state")?;
        conn.execute(
            "INSERT INTO sign_in_state (kind, state, payload, expires_at) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (kind, state) DO UPDATE SET \
                 payload = excluded.payload, expires_at = excluded.expires_at",
            params![kind, state, payload, now + ttl.as_secs() as i64],
        )
        .wrap_err("keeping sign-in state")?;
        Ok(())
    }

    async fn take(&self, kind: &str, state: &str) -> Result<Option<Vec<u8>>> {
        let taken: Option<(Vec<u8>, bool)> = self
            .conn()?
            .query_row(
                "DELETE FROM sign_in_state WHERE kind = ?1 AND state = ?2 \
                 RETURNING payload, expires_at > ?3",
                params![kind, state, now_unix()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .wrap_err("taking sign-in state")?;
        Ok(taken.and_then(|(payload, live)| live.then_some(payload)))
    }
}

/// What every [`SignInStateStore`] does, run against `a` and `b`: two
/// handles on one store, as two hub instances hold it.
#[cfg(any(test, feature = "test-support"))]
pub mod contract {
    use super::*;

    fn entry(verifier: &str) -> StateEntry {
        StateEntry {
            provider: "google".into(),
            uid: "sarah".into(),
            workspace: "default".into(),
            verifier: verifier.into(),
        }
    }

    /// One instance starts a sign-in and the other completes it, once; a
    /// kind never takes another's state; a state put again is replaced.
    pub async fn shared_and_single_use(a: Arc<dyn SignInStateStore>, b: Arc<dyn SignInStateStore>) {
        let started = OAuthStates::new(a, "google", STATE_TTL);
        let completing = OAuthStates::new(Arc::clone(&b), "google", STATE_TTL);
        let other = OAuthStates::new(b, "spotify", STATE_TTL);

        started.put("s1", &entry("v1")).await.unwrap();
        assert!(other.take("s1").await.unwrap().is_none(), "another kind's");
        assert_eq!(completing.take("s1").await.unwrap(), Some(entry("v1")));
        assert!(completing.take("s1").await.unwrap().is_none(), "once");
        assert!(started.take("s1").await.unwrap().is_none(), "once anywhere");

        started.put("s2", &entry("v1")).await.unwrap();
        started.put("s2", &entry("v2")).await.unwrap();
        assert_eq!(completing.take("s2").await.unwrap(), Some(entry("v2")));
        assert!(completing.take("unknown").await.unwrap().is_none());
    }

    /// An entry past its time is never taken, and the expired go as new
    /// ones are put.
    pub async fn expiry_holds(a: Arc<dyn SignInStateStore>, b: Arc<dyn SignInStateStore>) {
        a.put("google", "short", b"v1", Duration::ZERO)
            .await
            .unwrap();
        a.put("google", "long", b"v2", STATE_TTL).await.unwrap();
        assert!(b.take("google", "short").await.unwrap().is_none());
        assert_eq!(
            b.take("google", "long").await.unwrap(),
            Some(b"v2".to_vec())
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Arc<dyn SignInStateStore> {
        Arc::new(InMemorySignInStateStore::default())
    }

    #[tokio::test]
    async fn in_memory_is_shared_and_single_use() {
        let store = memory();
        contract::shared_and_single_use(Arc::clone(&store), store).await;
    }

    #[tokio::test]
    async fn in_memory_expiry_holds() {
        let store = memory();
        contract::expiry_holds(Arc::clone(&store), store).await;
    }

    #[tokio::test]
    async fn in_memory_put_prunes_the_expired() {
        let store = InMemorySignInStateStore::default();
        store
            .put("google", "stale", b"v1", Duration::ZERO)
            .await
            .unwrap();
        store
            .put("google", "fresh", b"v2", STATE_TTL)
            .await
            .unwrap();
        assert_eq!(store.entries().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sqlite_is_shared_and_single_use() {
        let store: Arc<dyn SignInStateStore> =
            Arc::new(SqliteSignInStateStore::in_memory().unwrap());
        contract::shared_and_single_use(Arc::clone(&store), store).await;
    }

    #[tokio::test]
    async fn sqlite_expiry_holds_and_put_prunes_the_expired() {
        let store = Arc::new(SqliteSignInStateStore::in_memory().unwrap());
        contract::expiry_holds(store.clone(), store.clone()).await;
        store
            .put("google", "stale", b"v1", Duration::ZERO)
            .await
            .unwrap();
        store
            .put("google", "fresh", b"v2", STATE_TTL)
            .await
            .unwrap();
        let count: i64 = store
            .conn()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sign_in_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn sqlite_state_survives_a_restart_and_drops_the_old_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth_state.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE oauth_state (state TEXT PRIMARY KEY, verifier TEXT)")
            .unwrap();
        let states =
            |store: SqliteSignInStateStore| OAuthStates::new(Arc::new(store), "linear", STATE_TTL);
        let entry = StateEntry {
            provider: "linear".into(),
            uid: "sarah".into(),
            workspace: "default".into(),
            verifier: "v1".into(),
        };
        states(SqliteSignInStateStore::new(&path).unwrap())
            .put("s1", &entry)
            .await
            .unwrap();
        let reopened = SqliteSignInStateStore::new(&path).unwrap();
        let old: i64 = reopened
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'oauth_state'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old, 0);
        assert_eq!(states(reopened).take("s1").await.unwrap(), Some(entry));
    }
}
