//! Desk's pool, each connection watched for how long it is held: the pool is
//! small, so one held for long can keep others of Desk's waiting, and is
//! logged by the code that took it. It is logged as it is given back, so one
//! that never is isn't logged at all.

use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::time::{Duration, Instant};

use deadpool_postgres::{ClientWrapper, Object};
use workforce_postgres::{PostgresError, PostgresPool};

/// How long a connection may be held before it is logged.
const LONG: Duration = Duration::from_secs(5);

/// The store's pool, as its reads and writes borrow from it: only watched.
pub(crate) struct DeskPool<'a>(&'a PostgresPool);

impl<'a> DeskPool<'a> {
    pub(crate) fn new(pool: &'a PostgresPool) -> Self {
        Self(pool)
    }

    /// [`PostgresPool::get`], the connection watched from when it is given.
    // Not an `async fn`, which would know only itself as its caller.
    #[track_caller]
    pub(crate) fn get(self) -> impl Future<Output = Result<Held, PostgresError>> + Send + 'a {
        let by = Location::caller();
        let pool = self.0;
        async move {
            let conn = pool.get().await?;
            let since = Instant::now();
            Ok(Held {
                conn,
                watch: Watch { by, since },
            })
        }
    }
}

/// A connection of Desk's pool, given back when this drops.
pub(crate) struct Held {
    conn: Object,
    watch: Watch,
}

impl Held {
    /// The connection itself, for what must own it, and its watch, to be
    /// kept for as long.
    pub(crate) fn into_parts(self) -> (Object, Watch) {
        (self.conn, self.watch)
    }
}

impl Deref for Held {
    type Target = ClientWrapper;

    fn deref(&self) -> &ClientWrapper {
        &self.conn
    }
}

impl DerefMut for Held {
    fn deref_mut(&mut self) -> &mut ClientWrapper {
        &mut self.conn
    }
}

/// Logs, as it drops, a connection that was held for [`LONG`]: where in the
/// code it was taken and for how long, never what was asked of it.
pub(crate) struct Watch {
    by: &'static Location<'static>,
    since: Instant,
}

#[cfg(test)]
impl Watch {
    /// As if held for [`LONG`] already.
    pub(crate) fn held_long(&mut self) {
        self.since -= LONG;
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let held = self.since.elapsed();
        if held >= LONG {
            tracing::warn!(
                by = %self.by,
                seconds = held.as_secs(),
                "a connection of Desk's pool was held for long: others may have waited for it"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::store::{build_pool, DeskStore};
    use crate::testing::Captured;

    #[tokio::test]
    async fn a_connection_held_for_long_is_logged_by_the_code_that_took_it() {
        with_test_pool(build_pool, |pool| async move {
            let store = DeskStore::from_pool(pool);
            let (log, _logging) = Captured::on_this_thread();
            let brief = store.pool().get().await.unwrap();
            drop(brief);
            assert!(!log.text().contains("held for long"), "{}", log.text());

            let line = line!() + 1;
            let mut long = store.pool().get().await.unwrap();
            long.watch.held_long();
            drop(long);
            let said = log.text();
            assert!(said.contains("held for long"), "{said}");
            assert!(said.contains(&format!("{}:{line}:", file!())), "{said}");
        })
        .await;
    }
}
