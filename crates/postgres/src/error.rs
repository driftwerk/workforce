use std::fmt;

/// Errors emitted by the shared Postgres infrastructure.
///
/// Wraps the underlying `tokio_postgres`, `deadpool`, and `refinery`
/// error types in a single shape so callers don't have to depend on
/// any of those crates directly. Implements [`std::error::Error`] so
/// eyre's blanket `From<E: std::error::Error>` impl picks it up
/// automatically — call sites that already use `eyre::Result<T>` can
/// stay as-is.
#[derive(Debug)]
pub enum PostgresError {
    Config(String),
    Pool(String),
    Query(String),
    Migration(String),
    /// A statement (a query or a migration's) gave up waiting for a lock,
    /// under `lock_timeout`: `55P03`, `lock_not_available`.
    LockNotAvailable(String),
    /// The pool gave no connection in time: none was given back, or a new
    /// one wasn't opened or set up.
    Starved(String),
    /// A connection couldn't be made, or was lost on the way.
    Connection(String),
    /// The server gave a statement up for a moment's reason: a
    /// serialisation or deadlock, its shutting down or being full, a
    /// cancel, or its standing as a read-only replica during a failover.
    Interrupted(String),
}

impl PostgresError {
    /// Whether this is Postgres giving up on a lock: worth trying again once
    /// whatever held it is done.
    pub fn is_lock_not_available(&self) -> bool {
        matches!(self, Self::LockNotAvailable(_))
    }

    /// Whether what failed may pass if it is tried again.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::LockNotAvailable(_)
                | Self::Starved(_)
                | Self::Connection(_)
                | Self::Interrupted(_)
        )
    }
}

/// Whether `err`, or anything it was caused by, is Postgres giving up on a
/// lock.
fn locked_out(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(err);
    while let Some(e) = cause {
        if e.downcast_ref::<tokio_postgres::Error>()
            .and_then(tokio_postgres::Error::code)
            == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
        {
            return true;
        }
        cause = e.source();
    }
    false
}

impl fmt::Display for PostgresError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(m) => write!(f, "postgres config error: {m}"),
            Self::Pool(m) => write!(f, "postgres pool error: {m}"),
            Self::Query(m) => write!(f, "postgres query error: {m}"),
            Self::Migration(m) => write!(f, "postgres migration error: {m}"),
            Self::LockNotAvailable(m) => write!(f, "postgres lock not available: {m}"),
            Self::Starved(m) => write!(f, "postgres pool gave no connection in time: {m}"),
            Self::Connection(m) => write!(f, "postgres connection failed: {m}"),
            Self::Interrupted(m) => write!(f, "postgres gave the statement up: {m}"),
        }
    }
}

impl std::error::Error for PostgresError {}

impl From<tokio_postgres::Error> for PostgresError {
    fn from(err: tokio_postgres::Error) -> Self {
        let said = err.to_string();
        if locked_out(&err) {
            return Self::LockNotAvailable(said);
        }
        match (lost(&err), err.code().is_some_and(passing)) {
            (true, _) => Self::Connection(said),
            (false, true) => Self::Interrupted(said),
            (false, false) => Self::Query(said),
        }
    }
}

impl From<deadpool_postgres::PoolError> for PostgresError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        let said = err.to_string();
        match pool_lost(&err) {
            Some(true) => Self::Starved(said),
            Some(false) => Self::Connection(said),
            None => Self::Pool(said),
        }
    }
}

impl From<deadpool_postgres::CreatePoolError> for PostgresError {
    fn from(err: deadpool_postgres::CreatePoolError) -> Self {
        Self::Pool(err.to_string())
    }
}

impl From<refinery::Error> for PostgresError {
    fn from(err: refinery::Error) -> Self {
        match locked_out(&err) {
            true => Self::LockNotAvailable(err.to_string()),
            false => Self::Migration(err.to_string()),
        }
    }
}

/// What the server says of a statement it gave up for a moment's reason:
/// a serialisation or deadlock, a lock it didn't wait for, its shutting
/// down or being full, a cancel, or a write it refused as a read-only
/// replica during a failover. Connection failures (`08…`) are told apart
/// by their class.
const PASSING: [tokio_postgres::error::SqlState; 9] = [
    tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE,
    tokio_postgres::error::SqlState::T_R_DEADLOCK_DETECTED,
    tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE,
    tokio_postgres::error::SqlState::ADMIN_SHUTDOWN,
    tokio_postgres::error::SqlState::CRASH_SHUTDOWN,
    tokio_postgres::error::SqlState::CANNOT_CONNECT_NOW,
    tokio_postgres::error::SqlState::TOO_MANY_CONNECTIONS,
    tokio_postgres::error::SqlState::QUERY_CANCELED,
    tokio_postgres::error::SqlState::READ_ONLY_SQL_TRANSACTION,
];

/// Whether `state` is one the server gives a statement up with for a
/// moment's reason.
fn passing(state: &tokio_postgres::error::SqlState) -> bool {
    PASSING.contains(state) || state.code().starts_with("08")
}

/// How tokio-postgres begins telling a connection lost or never made: it
/// keeps its error kinds to itself and only says them.
const LOST: [&str; 3] = [
    "error communicating with the server",
    "error connecting to server",
    "timeout waiting for server",
];

/// Whether `err` is its connection lost or never made, not a statement
/// refused, an encoding, or a sign-in turned down.
fn lost(err: &tokio_postgres::Error) -> bool {
    err.is_closed() || {
        let said = err.to_string();
        err.as_db_error().is_none() && LOST.iter().any(|lost| said.starts_with(lost))
    }
}

/// Of a pool's error, whether it gave no connection in time (`true`) or
/// couldn't make or keep one, the server's restarting or being full
/// included (`false`); `None` for one that fails the same way again: a
/// sign-in refused, a database missing, the pool closed.
fn pool_lost(err: &deadpool_postgres::PoolError) -> Option<bool> {
    match err {
        _ if crate::pool::starved_by(err).is_some() => Some(true),
        deadpool_postgres::PoolError::Backend(e)
        | deadpool_postgres::PoolError::PostCreateHook(deadpool_postgres::HookError::Backend(e))
            if lost(e) || e.code().is_some_and(passing) =>
        {
            Some(false)
        }
        _ => None,
    }
}

/// What an IO error says of a connection lost or never made.
const IO_LOST: [std::io::ErrorKind; 7] = [
    std::io::ErrorKind::ConnectionReset,
    std::io::ErrorKind::ConnectionAborted,
    std::io::ErrorKind::ConnectionRefused,
    std::io::ErrorKind::NotConnected,
    std::io::ErrorKind::BrokenPipe,
    std::io::ErrorKind::TimedOut,
    std::io::ErrorKind::UnexpectedEof,
];

/// Whether `err` is a failure that may pass if what failed is tried again:
/// no connection given in time, one lost or never made, or a statement the
/// server gave up for a moment's reason. A statement it refused, a sign-in
/// turned down, or what can't be encoded or read fails the same way again.
pub fn is_transient(err: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(e) = err.downcast_ref::<PostgresError>() {
        return e.is_transient();
    }
    if let Some(e) = err.downcast_ref::<deadpool_postgres::PoolError>() {
        return pool_lost(e).is_some();
    }
    if let Some(e) = err.downcast_ref::<tokio_postgres::Error>() {
        return lost(e) || e.code().is_some_and(passing);
    }
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|e| IO_LOST.contains(&e.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_may_pass_is_transient() {
        for passing in [
            PostgresError::Starved("no slot in time".into()),
            PostgresError::Connection("reset".into()),
            PostgresError::Interrupted("deadlock".into()),
            PostgresError::LockNotAvailable("held".into()),
        ] {
            assert!(is_transient(&passing), "{passing}");
        }
        for failing in [
            PostgresError::Pool("closed".into()),
            PostgresError::Query("syntax".into()),
            PostgresError::Config("no user".into()),
        ] {
            assert!(!is_transient(&failing), "{failing}");
        }
        assert!(is_transient(&std::io::Error::from(
            std::io::ErrorKind::ConnectionReset
        )));
        assert!(!is_transient(&std::io::Error::from(
            std::io::ErrorKind::InvalidData
        )));
        assert!(!is_transient(&std::fmt::Error));
    }

    #[test]
    fn a_pool_s_error_is_kept_as_what_it_was() {
        use deadpool::managed::TimeoutType;
        use deadpool_postgres::{HookError, PoolError};
        assert!(matches!(
            PostgresError::from(PoolError::Timeout(TimeoutType::Wait)),
            PostgresError::Starved(_)
        ));
        assert!(matches!(
            PostgresError::from(PoolError::PostCreateHook(HookError::message(
                crate::pool::UNSET_UP
            ))),
            PostgresError::Starved(_)
        ));
        assert!(matches!(
            PostgresError::from(PoolError::Closed),
            PostgresError::Pool(_)
        ));
        assert!(matches!(
            PostgresError::from(PoolError::PostCreateHook(HookError::message("denied"))),
            PostgresError::Pool(_)
        ));
    }

    #[test]
    fn a_state_given_up_for_a_moment_passes_and_a_refusal_does_not() {
        use tokio_postgres::error::SqlState;
        for state in [
            SqlState::T_R_SERIALIZATION_FAILURE,
            SqlState::T_R_DEADLOCK_DETECTED,
            SqlState::QUERY_CANCELED,
            SqlState::READ_ONLY_SQL_TRANSACTION,
            SqlState::ADMIN_SHUTDOWN,
            SqlState::CONNECTION_FAILURE,
        ] {
            assert!(passing(&state), "{}", state.code());
        }
        for state in [
            SqlState::INVALID_PASSWORD,
            SqlState::INVALID_CATALOG_NAME,
            SqlState::SYNTAX_ERROR,
            SqlState::UNIQUE_VIOLATION,
        ] {
            assert!(!passing(&state), "{}", state.code());
        }
    }

    /// DW-1302: a connection refused, or lost before the server answered,
    /// is kept as lost and may pass.
    #[tokio::test]
    async fn a_connection_refused_or_lost_is_kept_as_lost() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let refused = tokio_postgres::connect(
            &format!("host=127.0.0.1 port={port} user=nobody connect_timeout=5"),
            tokio_postgres::NoTls,
        )
        .await
        .map(|_| ())
        .expect_err("nothing listens there");
        assert!(lost(&refused), "{refused}");
        assert!(matches!(
            PostgresError::from(refused),
            PostgresError::Connection(_)
        ));

        let (ours, theirs) = tokio::io::duplex(64);
        drop(theirs);
        let cut = tokio_postgres::Config::new()
            .user("nobody")
            .connect_raw(ours, tokio_postgres::NoTls)
            .await
            .map(|_| ())
            .expect_err("the server went before it answered");
        assert!(is_transient(&cut), "{cut}");
        assert!(PostgresError::from(cut).is_transient());
    }

    /// DW-1302: a server restarting or full as a connection is made is
    /// tried again, as any connection that couldn't be made.
    #[tokio::test]
    async fn a_server_restarting_as_it_is_connected_to_may_pass() {
        use tokio::io::AsyncWriteExt;
        let fields: &[u8] = b"SFATAL\0C57P03\0Mthe database system is starting up\0\0";
        let length = i32::try_from(fields.len() + 4).unwrap().to_be_bytes();
        let (ours, mut theirs) = tokio::io::duplex(4096);
        theirs
            .write_all(&[&b"E"[..], &length[..], fields].concat())
            .await
            .unwrap();
        let refused = tokio_postgres::Config::new()
            .user("nobody")
            .connect_raw(ours, tokio_postgres::NoTls)
            .await
            .map(|_| ())
            .expect_err("the server is starting up");
        assert!(refused.as_db_error().is_some(), "{refused}");
        assert!(matches!(
            PostgresError::from(deadpool_postgres::PoolError::Backend(refused)),
            PostgresError::Connection(_)
        ));
    }
}
