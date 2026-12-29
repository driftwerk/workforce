//! Optional Postgres backend infrastructure shared by every workforce
//! store that opts into Postgres.
//!
//! [`PostgresConfig`] is always available so it can sit in
//! `WorkforceConfig` regardless of cargo features. The runtime types
//! ([`PostgresPool`], [`PostgresError`], the migration runner) are
//! gated behind the `postgres` cargo feature so default builds stay
//! slim. See `docs/POSTGRES.md` for the migration roadmap.
//!
//! ## Per-store pool architecture
//!
//! Each store builds its own [`PostgresPool`] from this crate's
//! `PostgresConfig` using `PostgresPool::from_config_with_session_init`
//! so it can pin `search_path` to its own schema via a deadpool
//! `post_create` hook. Pools are not literally shared between stores —
//! sharing one pool across stores with different schemas would mean
//! fighting Postgres' per-session `search_path`.
//!
//! So that the pools fit the server between them: a store is built once
//! per process (a hub's agents share it), a store that is seldom asked
//! takes [`PostgresConfig::small`], every pool closes the connections it
//! has not used for [`IDLE_TIMEOUT`], and [`check_budget`] says at startup
//! how many the pools may open against the server's `max_connections`.
//!
//! ## Why this is its own crate (not a module of `workforce-common`)
//!
//! `workforce-common` already depends on `workforce-pairing` for the
//! `PairingConfig` type that lives in `WorkforceConfig`. Per-store
//! crates like `workforce-pairing` and `workforce-identity` need
//! Postgres support, so they need to depend on the postgres
//! infrastructure — but they can't depend on `workforce-common`
//! without creating a cycle. Hence: a separate, dependency-free crate.

mod config;
pub use config::{
    default_backend_connect_timeout_secs, PoolWaits, PostgresConfig, SslMode, SMALL_POOL_SIZE,
};

#[cfg(feature = "postgres")]
mod error;
#[cfg(feature = "postgres")]
mod held;
#[cfg(feature = "postgres")]
mod migrations;
#[cfg(feature = "postgres")]
mod pool;

#[cfg(feature = "postgres")]
pub use error::{is_transient, PostgresError};

/// Whether `error`, or what caused it, may pass if what failed is tried
/// again ([`is_transient`]).
#[cfg(feature = "postgres")]
pub fn passes(error: &eyre::Report) -> bool {
    error.chain().any(is_transient)
}

/// Whether `error` may pass if what failed is tried again: only a Postgres
/// store's failures do.
#[cfg(not(feature = "postgres"))]
pub fn passes(_error: &eyre::Report) -> bool {
    false
}

/// Whether `error`, or what caused it, is a store's own failure that may
/// pass: as [`passes`], but not a network's that isn't Postgres's.
#[cfg(feature = "postgres")]
pub fn store_away(error: &eyre::Report) -> bool {
    error
        .chain()
        .any(|cause| !cause.is::<std::io::Error>() && is_transient(cause))
}

/// Whether `error` is a store's own failure that may pass: only a Postgres
/// store's do.
#[cfg(not(feature = "postgres"))]
pub fn store_away(_error: &eyre::Report) -> bool {
    false
}

/// Whether `error`, or what caused it, is a pool giving no connection in
/// time.
#[cfg(feature = "postgres")]
pub fn starved(error: &eyre::Report) -> bool {
    error
        .chain()
        .any(|cause| matches!(cause.downcast_ref(), Some(PostgresError::Starved(_))))
}

/// Whether `error` is a pool giving no connection in time: only a Postgres
/// store has one.
#[cfg(not(feature = "postgres"))]
pub fn starved(_error: &eyre::Report) -> bool {
    false
}
#[cfg(feature = "postgres")]
pub use held::HeldTransaction;
#[cfg(feature = "postgres")]
pub use migrations::{run_embedded, MigrationRun, MigrationRunner, MigrationSet};
#[cfg(feature = "postgres")]
pub use pool::{check_budget, PoolBudget, PoolShare, PostgresPool, IDLE_TIMEOUT};

/// Session statement that makes every transaction on a connection
/// read-only: for offline readers that must not change a live install.
pub const READ_ONLY_SESSION: &str = "SET default_transaction_read_only = on";

/// Session statement that has Postgres give up on any one statement of a
/// connection after `within`, a wait for a lock included: whoever asked is
/// told so as of any failure that may pass, and what it was writing is
/// rolled back. Migrations run without it ([`MigrationRunner`]). Never less
/// than a millisecond: to Postgres, 0 is no limit at all.
#[cfg(feature = "postgres")]
pub fn statement_limit(within: std::time::Duration) -> String {
    format!("SET statement_timeout TO {}", within.as_millis().max(1))
}

/// Lifts [`statement_limit`] for the transaction it is run in alone, however
/// that ends: for work on all there is of something at once, which cut off
/// would be cut off again each time it is tried.
pub const UNLIMITED: &str = "SET LOCAL statement_timeout = 0";

#[cfg(feature = "test-support")]
pub mod test_support;

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_statement_limit_is_never_none() {
        for (within, millis) in [
            (Duration::ZERO, 1),
            (Duration::from_micros(999), 1),
            (Duration::from_secs(30), 30_000),
        ] {
            assert_eq!(
                statement_limit(within),
                format!("SET statement_timeout TO {millis}")
            );
        }
    }

    #[test]
    fn only_a_store_is_away() {
        let store = eyre::Report::new(PostgresError::Interrupted("cut".into()));
        assert!(store_away(&store.wrap_err("reading it")));
        let network = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let network = eyre::Report::new(network);
        assert!(passes(&network) && !store_away(&network));
        assert!(!store_away(&eyre::eyre!("refused")));
    }
}
