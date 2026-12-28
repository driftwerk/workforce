use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use deadpool::managed::{QueueMode, TimeoutType, Timeouts};
use deadpool::Runtime;
use deadpool_postgres::{
    ClientWrapper, Hook, HookError, Manager, ManagerConfig, Pool, PoolError, RecyclingMethod,
    WeakPool,
};
use tokio_postgres::NoTls;

use super::{PostgresConfig, PostgresError, SslMode};

/// rustls verifier that accepts any server certificate. Used for
/// `sslmode = "require"`: encrypt the connection (defeating passive sniffing)
/// without verifying the peer's certificate chain — appropriate for an in-VPC
/// link to an endpoint presenting a private/AWS-CA cert. `verify-full` (cert
/// verification against a bundled CA) can be added later as a stronger mode.
#[derive(Debug)]
struct NoCertVerify;

impl rustls::client::danger::ServerCertVerifier for NoCertVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        use rustls::SignatureScheme::*;
        vec![
            RSA_PKCS1_SHA256,
            RSA_PKCS1_SHA384,
            RSA_PKCS1_SHA512,
            ECDSA_NISTP256_SHA256,
            ECDSA_NISTP384_SHA384,
            ECDSA_NISTP521_SHA512,
            RSA_PSS_SHA256,
            RSA_PSS_SHA384,
            RSA_PSS_SHA512,
            ED25519,
        ]
    }
}

/// Build the rustls-based TLS connector for `sslmode = "require"`.
/// Pins the ring crypto provider explicitly so it works regardless of which
/// providers other crates enable (avoids the process-default ambiguity panic).
fn require_tls() -> tokio_postgres_rustls::MakeRustlsConnect {
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("rustls supports the default protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(NoCertVerify))
        .with_no_client_auth();
    tokio_postgres_rustls::MakeRustlsConnect::new(config)
}

/// Shared, cloneable Postgres connection pool.
///
/// Internally a `deadpool_postgres::Pool`, which is itself cheap to
/// clone (it holds the inner state behind an `Arc`). Construct one at
/// startup via [`PostgresPool::from_config`] and clone it into each
/// store that needs it.
#[derive(Clone)]
pub struct PostgresPool {
    inner: Pool,
    /// The schema its connections are pinned to, as its log names it.
    schema: Arc<str>,
    /// Its spell of giving borrowers no connection in time, if one is on.
    spell: Arc<Spell>,
}

impl PostgresPool {
    /// Build a pool from the configured connection settings. Errors if
    /// the config can't be turned into a valid `tokio_postgres::Config`
    /// or if the pool builder rejects it.
    pub fn from_config(config: &PostgresConfig) -> Result<Self, PostgresError> {
        Self::from_config_with_session_init(config, &[])
    }

    /// Like [`from_config`] but installs a `post_create` hook that
    /// runs the supplied SQL statements on every freshly-created
    /// connection. Used by individual stores to pin `search_path` to
    /// their schema (e.g. `SET search_path TO telemetry, public`),
    /// guaranteeing every checked-out connection sees its tables
    /// regardless of which order pool reuse happens in. Statements
    /// run via [`tokio_postgres::Client::simple_query`], so they may
    /// not contain placeholders.
    pub fn from_config_with_session_init(
        config: &PostgresConfig,
        session_init: &[&str],
    ) -> Result<Self, PostgresError> {
        let pg_config = config.to_tokio_postgres_config()?;
        let mgr_config = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        // `deadpool_postgres::Manager` is type-erased over the TLS connector,
        // so both arms yield the same `Manager` type.
        let manager = match config.sslmode {
            SslMode::Disable => Manager::from_config(pg_config, NoTls, mgr_config),
            SslMode::Require => Manager::from_config(pg_config, require_tls(), mgr_config),
        };
        let mut builder = Pool::builder(manager)
            .max_size(config.pool_size)
            // The connection last given back is the next one borrowed, so
            // those a pool no longer needs go unused and [`close_idle`]
            // closes them. In turn, light steady use kept every one of them
            // fresh.
            .queue_mode(QueueMode::Lifo)
            .runtime(Runtime::Tokio1)
            .wait_timeout(Some(config.waits.borrow))
            .create_timeout(Some(config.waits.connect));
        if !session_init.is_empty() {
            // Concatenate all init statements into a single
            // `simple_query` call so the hook only does one round-trip
            // per new connection. `simple_query` accepts multiple `;`
            // separated statements.
            // Bounded on its own: the pool's create timeout ends once the
            // connection is signed in, before this runs, and the hook isn't
            // told when that began.
            let combined = session_init.join("; ");
            let within = config.waits.connect;
            builder = builder.post_create(Hook::async_fn(move |client: &mut ClientWrapper, _| {
                let combined = combined.clone();
                Box::pin(async move {
                    tokio::time::timeout(within, client.simple_query(&combined))
                        .await
                        .map_err(|_| HookError::message(UNSET_UP))?
                        .map_err(|e| HookError::message(format!("session init failed: {e}")))?;
                    Ok(())
                })
            }));
        }
        let inner = builder
            .build()
            .map_err(|e| PostgresError::Pool(e.to_string()))?;
        let schema = schema_of(session_init);
        register(schema.clone(), &inner);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(close_idle(inner.weak(), IDLE_SWEEP, IDLE_TIMEOUT));
        }
        Ok(Self {
            inner,
            schema: schema.into(),
            spell: Arc::default(),
        })
    }

    /// Borrow a connection from the pool, within its [`PoolWaits`]: given up
    /// once none is given back or opened in time.
    ///
    /// [`PoolWaits`]: crate::PoolWaits
    pub async fn get(&self) -> Result<deadpool_postgres::Object, PostgresError> {
        Ok(self.borrow(&self.inner.timeouts()).await?)
    }

    /// Borrow a connection as [`Self::get`] does, trying again while the pool
    /// gives none in time, until `within` is spent, or the pool's own borrow
    /// wait when that is longer: for a write that must land, which a pool
    /// busy for a while only delays. Each try waits for a connection to be
    /// given back, and to be opened, no longer than what is left as it
    /// begins; one given back late and then opened, or a new one's session
    /// setup, may run past the deadline by up to the connect wait.
    pub async fn get_within(
        &self,
        within: Duration,
    ) -> Result<deadpool_postgres::Object, PostgresError> {
        let waits = self.inner.timeouts();
        let until = Instant::now() + waits.wait.map_or(within, |borrow| within.max(borrow));
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let held = |wait: Option<Duration>| wait.map(|wait| wait.min(left));
            let timeouts = Timeouts {
                wait: held(waits.wait),
                create: held(waits.create),
                ..waits
            };
            match self.borrow(&timeouts).await {
                Err(error) if starved_by(&error).is_some() && Instant::now() < until => {}
                borrowed => return Ok(borrowed?),
            }
        }
    }

    /// One try at a connection within `timeouts`, a borrower given none in
    /// time told.
    async fn borrow(&self, timeouts: &Timeouts) -> Result<deadpool_postgres::Object, PoolError> {
        let borrowed = self.inner.timeout_get(timeouts).await;
        match &borrowed {
            Ok(_) => self.fed(),
            Err(error) => {
                if let Some(why) = starved_by(error) {
                    self.starving(why);
                }
            }
        }
        borrowed
    }

    /// Says, as a spell of them begins, that a borrower got no connection in
    /// time and `why`, with what the pool held then.
    fn starving(&self, why: &'static str) {
        if !self.spell.starved(Instant::now()) {
            return;
        }
        let status = self.inner.status();
        tracing::warn!(
            schema = %self.schema,
            why,
            max = status.max_size,
            open = status.size,
            free = status.available,
            waiting = status.waiting,
            "a Postgres pool gave a borrower no connection in time: those after it may fail too until it recovers"
        );
    }

    /// Says once a pool's spell of giving no connection in time is over.
    fn fed(&self) {
        if self.spell.fed(Instant::now()) {
            tracing::info!(schema = %self.schema, "a Postgres pool gives connections in time again");
        }
    }

    /// Closes a connection whose server didn't answer in time, and the idle
    /// ones with it: they go to the same server, and one that went without a
    /// word looks as good as any until it is asked something. What is in use
    /// is left to whoever is using it.
    pub fn abandon(&self, connection: deadpool_postgres::Object) {
        drop(deadpool_postgres::Object::take(connection));
        self.inner.retain(|_, _| false);
    }

    /// Quick liveness check (`SELECT 1`). Used at hub startup to fail
    /// fast on a misconfigured connection rather than discovering it on
    /// the first store query.
    pub async fn ping(&self) -> Result<(), PostgresError> {
        let conn = self.get().await?;
        conn.simple_query("SELECT 1").await?;
        Ok(())
    }
}

/// What a new connection's session setup that didn't answer in time is told
/// as.
const UNSET_UP: &str = "session init didn't answer in time";

/// How long a pool must give every borrower a connection in time before its
/// spell of giving none is over.
const SPELL_ENDS: Duration = Duration::from_secs(60);

/// What kept a borrower from a connection, when time did: waiting for one
/// to be given back, or opening or setting up one. A pool checks what is
/// given back without a wait of its own, so that never times out.
fn starved_by(error: &PoolError) -> Option<&'static str> {
    match error {
        PoolError::Timeout(TimeoutType::Wait) => {
            Some("none of its connections was given back in time")
        }
        PoolError::Timeout(TimeoutType::Create) => {
            Some("a new connection wasn't opened and signed in in time")
        }
        PoolError::PostCreateHook(HookError::Message(said)) if *said == UNSET_UP => {
            Some("a new connection's session wasn't set up in time")
        }
        _ => None,
    }
}

/// A pool's spell of giving borrowers no connection in time: begun by the
/// first borrower given none, over once none has been for [`SPELL_ENDS`].
#[derive(Default)]
struct Spell(Mutex<Option<Instant>>);

impl Spell {
    /// Notes a borrower given none at `now`: whether a spell begins.
    fn starved(&self, now: Instant) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(now)
            .is_none()
    }

    /// Notes a borrower given one at `now`: whether a spell is over.
    fn fed(&self, now: Instant) -> bool {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let over = last.is_some_and(|at| now.saturating_duration_since(at) >= SPELL_ENDS);
        if over {
            *last = None;
        }
        over
    }
}

/// How long a connection may sit unused before its pool closes it. A pool
/// opens what its busiest moment asks for; without this it kept every one of
/// them for the life of the process, so each of a hub's pools held its
/// high-water mark and between them they filled the server.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// How often each pool looks for connections unused for [`IDLE_TIMEOUT`].
const IDLE_SWEEP: Duration = Duration::from_secs(60);

/// Closes `pool`'s connections that have been unused for `idle`, every
/// `every`, until the pool is dropped.
async fn close_idle(pool: WeakPool, every: Duration, idle: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let Some(pool) = pool.upgrade() else {
            return;
        };
        pool.retain(|_, metrics| metrics.last_used() < idle);
    }
}

/// Every pool the process has built and not yet dropped, by the schema its
/// connections are pinned to.
static POOLS: LazyLock<Mutex<Vec<(String, WeakPool)>>> = LazyLock::new(Mutex::default);

fn register(schema: String, pool: &Pool) {
    let mut pools = POOLS.lock().unwrap_or_else(|e| e.into_inner());
    pools.retain(|(_, pool)| pool.upgrade().is_some());
    pools.push((schema, pool.weak()));
}

/// The schema a pool's `SET search_path TO …` pins, else `public`.
fn schema_of(session_init: &[&str]) -> String {
    session_init
        .iter()
        .find_map(|statement| statement.trim().strip_prefix("SET search_path TO "))
        .and_then(|path| path.split(',').next())
        .map(|schema| schema.trim().to_string())
        .filter(|schema| !schema.is_empty())
        .unwrap_or_else(|| "public".to_string())
}

/// The pools of one schema: how many there are, the most connections they
/// may open between them, and how many they hold now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolShare {
    pub schema: String,
    pub pools: usize,
    pub max: usize,
    pub open: usize,
}

/// The process's pools against the server's `max_connections`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolBudget {
    /// By schema, the largest share first.
    pub shares: Vec<PoolShare>,
    /// `max_connections`, less the slots kept for superusers.
    pub allowed: usize,
}

impl PoolBudget {
    /// The live pools' shares, against `allowed` connections.
    pub fn now(allowed: usize) -> Self {
        let pools = POOLS.lock().unwrap_or_else(|e| e.into_inner());
        let mut shares: Vec<PoolShare> = Vec::new();
        for (schema, pool) in pools.iter() {
            let Some(pool) = pool.upgrade() else {
                continue;
            };
            let status = pool.status();
            match shares.iter_mut().find(|share| share.schema == *schema) {
                Some(share) => {
                    share.pools += 1;
                    share.max += status.max_size;
                    share.open += status.size;
                }
                None => shares.push(PoolShare {
                    schema: schema.clone(),
                    pools: 1,
                    max: status.max_size,
                    open: status.size,
                }),
            }
        }
        shares.sort_by(|a, b| b.max.cmp(&a.max).then_with(|| a.schema.cmp(&b.schema)));
        Self { shares, allowed }
    }

    /// The most connections the pools may open between them.
    pub fn max(&self) -> usize {
        self.shares.iter().map(|share| share.max).sum()
    }

    /// The connections the pools hold now.
    pub fn open(&self) -> usize {
        self.shares.iter().map(|share| share.open).sum()
    }

    /// Whether the pools may open more connections than the server allows.
    pub fn exceeds(&self) -> bool {
        self.max() > self.allowed
    }

    /// The shares as `schema=max`, and `/pools` when a schema has more than
    /// one pool, for the log.
    pub fn by_schema(&self) -> String {
        self.shares
            .iter()
            .map(|share| match share.pools {
                1 => format!("{}={}", share.schema, share.max),
                n => format!("{}={}/{n}", share.schema, share.max),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Says how many connections the process's pools may open between them
/// against the `max_connections` of the server they share, and warns when
/// that is more than it allows: one pool's busy moment can then be refused
/// for another's idle connections. Asks the server through any live pool;
/// `None` when there is none or it can't be asked (said in the log).
pub async fn check_budget() -> Option<PoolBudget> {
    let pool = {
        let pools = POOLS.lock().unwrap_or_else(|e| e.into_inner());
        pools.iter().find_map(|(_, pool)| pool.upgrade())?
    };
    // Bounded: on a server already full, the pool would wait for ever and
    // the hub would never start listening.
    let asked = tokio::time::timeout(BUDGET_WAIT, allowed_connections(&pool)).await;
    let allowed = match asked {
        Ok(Ok(allowed)) => allowed,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "the Postgres connection budget could not be checked");
            return None;
        }
        Err(_) => {
            tracing::warn!(
                waited = ?BUDGET_WAIT,
                "the Postgres connection budget could not be checked: no connection was free"
            );
            return None;
        }
    };
    let budget = PoolBudget::now(allowed);
    if budget.exceeds() {
        tracing::warn!(
            pools_max = budget.max(),
            open = budget.open(),
            allowed = budget.allowed,
            by_schema = %budget.by_schema(),
            "the hub's Postgres pools may open more connections than the server allows; raise max_connections or lower [postgres] pool_size"
        );
    } else {
        tracing::info!(
            pools_max = budget.max(),
            open = budget.open(),
            allowed = budget.allowed,
            by_schema = %budget.by_schema(),
            "the hub's Postgres pools fit the server's connections"
        );
    }
    Some(budget)
}

/// How long [`check_budget`] waits to ask the server.
const BUDGET_WAIT: Duration = Duration::from_secs(5);

/// `max_connections` less `superuser_reserved_connections`.
async fn allowed_connections(pool: &Pool) -> Result<usize, PostgresError> {
    let conn = pool.get().await?;
    let mut settings = [0usize; 2];
    for (setting, name) in settings
        .iter_mut()
        .zip(["max_connections", "superuser_reserved_connections"])
    {
        let row = conn.query_one(&format!("SHOW {name}"), &[]).await?;
        *setting = row
            .get::<_, String>(0)
            .parse()
            .map_err(|e| PostgresError::Query(format!("{name}: {e}")))?;
    }
    Ok(settings[0].saturating_sub(settings[1]))
}

impl std::fmt::Debug for PostgresPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresPool").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn share(schema: &str, pools: usize, max: usize) -> PoolShare {
        PoolShare {
            schema: schema.into(),
            pools,
            max,
            open: 0,
        }
    }

    #[test]
    fn a_pool_is_named_by_the_schema_its_search_path_pins() {
        assert_eq!(schema_of(&["SET search_path TO floor, public"]), "floor");
        assert_eq!(
            schema_of(&["SET statement_timeout = 5", "SET search_path TO artifacts"]),
            "artifacts"
        );
        assert_eq!(schema_of(&[]), "public");
    }

    /// The pools exceed the budget only when, between them, they may open
    /// more than the server allows.
    #[test]
    fn the_budget_is_exceeded_by_the_sum_of_the_pools_maxima() {
        let budget = PoolBudget {
            shares: vec![share("sessions", 1, 16), share("telemetry", 3, 21)],
            allowed: 37,
        };
        assert_eq!(budget.max(), 37);
        assert!(!budget.exceeds());
        assert_eq!(budget.by_schema(), "sessions=16 telemetry=21/3");
        let over = PoolBudget {
            allowed: 36,
            ..budget
        };
        assert!(over.exceeds());
    }
}

#[cfg(all(test, feature = "test-support"))]
mod budget_pg_tests {
    use super::*;
    use crate::test_support::with_test_pool;
    use crate::PostgresConfig;

    /// A pool counts toward the budget while it lives, under its schema,
    /// and the server is asked what it allows.
    #[tokio::test]
    async fn a_live_pool_is_in_the_budget_and_a_dropped_one_is_not() {
        let config = std::sync::Arc::new(Mutex::new(None::<PostgresConfig>));
        let kept = std::sync::Arc::clone(&config);
        let build = move |cfg: &PostgresConfig| {
            *kept.lock().unwrap() = Some(cfg.clone());
            PostgresPool::from_config(cfg)
        };
        with_test_pool(build, |_pool| async move {
            let cfg = config.lock().unwrap().clone().unwrap();
            let probe = PostgresPool::from_config_with_session_init(
                &PostgresConfig {
                    pool_size: 3,
                    ..cfg
                },
                &["SET search_path TO budget_probe, public"],
            )
            .unwrap();
            let counted = |budget: &PoolBudget| {
                budget
                    .shares
                    .iter()
                    .find(|share| share.schema == "budget_probe")
                    .map_or(0, |share| share.max)
            };
            let budget = check_budget().await.expect("the server is asked");
            assert!(budget.allowed > 0);
            assert!(counted(&budget) >= 3);
            drop(probe);
            let after = PoolBudget::now(budget.allowed);
            assert_eq!(counted(&after) + 3, counted(&budget));
        })
        .await;
    }

    /// Connections unused for longer than the idle limit are closed; the
    /// pool opens new ones when next asked, and the sweep ends once the pool
    /// is dropped.
    #[tokio::test]
    async fn idle_connections_are_closed() {
        let config = std::sync::Arc::new(Mutex::new(None::<PostgresConfig>));
        let kept = std::sync::Arc::clone(&config);
        let build = move |cfg: &PostgresConfig| {
            *kept.lock().unwrap() = Some(cfg.clone());
            PostgresPool::from_config(cfg)
        };
        with_test_pool(build, |_pool| async move {
            let cfg = config.lock().unwrap().clone().unwrap();
            let pool = PostgresPool::from_config(&cfg).unwrap();
            let held = (pool.get().await.unwrap(), pool.get().await.unwrap());
            drop(held);
            assert_eq!(pool.inner.status().size, 2);
            let closing = tokio::spawn(close_idle(
                pool.inner.weak(),
                Duration::from_millis(20),
                Duration::from_millis(50),
            ));
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(pool.inner.status().size, 0);
            pool.ping().await.unwrap();
            drop(pool);
            tokio::time::timeout(Duration::from_secs(5), closing)
                .await
                .expect("the sweep ends once its pool is dropped")
                .unwrap();
        })
        .await;
    }

    /// One query at a time, however steady, keeps one connection: the rest
    /// of what a busy moment opened goes unused and is closed.
    #[tokio::test]
    async fn steady_use_of_one_connection_does_not_keep_the_others_open() {
        let config = std::sync::Arc::new(Mutex::new(None::<PostgresConfig>));
        let kept = std::sync::Arc::clone(&config);
        let build = move |cfg: &PostgresConfig| {
            *kept.lock().unwrap() = Some(cfg.clone());
            PostgresPool::from_config(cfg)
        };
        with_test_pool(build, |_pool| async move {
            let cfg = config.lock().unwrap().clone().unwrap();
            let pool = PostgresPool::from_config(&PostgresConfig {
                pool_size: 4,
                ..cfg
            })
            .unwrap();
            let mut busy = Vec::new();
            for _ in 0..4 {
                busy.push(pool.get().await.unwrap());
            }
            drop(busy);
            assert_eq!(pool.inner.status().size, 4);
            let closing = tokio::spawn(close_idle(
                pool.inner.weak(),
                Duration::from_millis(50),
                Duration::from_millis(500),
            ));
            for _ in 0..100 {
                pool.ping().await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // A slow machine may have let even the last one be closed.
            pool.ping().await.unwrap();
            assert_eq!(pool.inner.status().size, 1);
            closing.abort();
        })
        .await;
    }
}

#[cfg(test)]
mod wait_tests {
    use super::*;
    use crate::{PoolWaits, PostgresConfig};

    /// Settings for a server at `port` on this machine, given up on within
    /// `connect`.
    fn at(port: u16, connect: Duration) -> PostgresConfig {
        PostgresConfig {
            enabled: true,
            host: Some("127.0.0.1".into()),
            port: Some(port),
            database: Some("silent".into()),
            user: Some("silent".into()),
            waits: PoolWaits {
                connect,
                ..PoolWaits::default()
            },
            ..PostgresConfig::default()
        }
    }

    /// A server that takes the connection and never says a word, as one
    /// that is stuck does: the borrower is told so in time, not left
    /// waiting for ever.
    #[tokio::test]
    async fn a_server_that_never_answers_is_given_up_within_the_connect_wait() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let taking = tokio::spawn(async move {
            let mut taken = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                taken.push(socket);
            }
        });
        let pool = PostgresPool::from_config(&at(port, Duration::from_millis(200))).unwrap();
        let borrowed = tokio::time::timeout(Duration::from_secs(5), pool.get())
            .await
            .expect("given up within the connect wait");
        let error = borrowed.err().expect("no connection from a silent server");
        assert!(
            error.to_string().contains("Timeout"),
            "told it timed out: {error}"
        );
        taking.abort();
    }
}

#[cfg(test)]
mod spell_tests {
    use super::*;

    #[test]
    fn a_spell_begins_once_and_is_over_only_after_a_quiet_minute() {
        let spell = Spell::default();
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        assert!(!spell.fed(t0), "no spell to end");
        assert!(spell.starved(t0), "the first begins one");
        assert!(!spell.starved(at(1)), "the next is the same spell");
        assert!(!spell.fed(at(30)), "too soon after the last");
        assert!(!spell.fed(at(60)), "still a minute from the last");
        assert!(spell.fed(at(61)), "a quiet minute ends it");
        assert!(!spell.fed(at(62)), "ended once");
        assert!(spell.starved(at(63)), "a new one begins");
    }

    #[test]
    fn only_running_out_of_time_starves_a_borrower() {
        let starved = |error: PoolError| starved_by(&error).is_some();
        assert!(starved(PoolError::Timeout(TimeoutType::Wait)));
        assert!(starved(PoolError::Timeout(TimeoutType::Create)));
        assert!(starved(PoolError::PostCreateHook(HookError::message(
            UNSET_UP
        ))));
        assert!(!starved(PoolError::PostCreateHook(HookError::message(
            "session init failed: denied"
        ))));
        assert!(!starved(PoolError::Closed));
    }
}

#[cfg(all(test, feature = "test-support"))]
mod wait_pg_tests {
    use super::*;
    use crate::test_support::with_test_database;
    use crate::{PoolWaits, PostgresConfig};

    const SHORT: Duration = Duration::from_millis(200);
    const BOUND: Duration = Duration::from_secs(5);

    /// One connection, held: the next borrower is told there was none in
    /// time, and once it is given back, the one after has it.
    #[tokio::test]
    async fn a_borrower_is_given_up_once_none_is_given_back_in_time() {
        with_test_database(|config| async move {
            let pool = PostgresPool::from_config(&PostgresConfig {
                pool_size: 1,
                waits: PoolWaits {
                    borrow: SHORT,
                    ..PoolWaits::default()
                },
                ..config
            })
            .unwrap();
            let held = pool.get().await.unwrap();
            let waited = tokio::time::timeout(BOUND, pool.get())
                .await
                .expect("given up within the borrow wait");
            assert!(waited.is_err(), "no connection while the one is held");
            assert!(waited
                .err()
                .and_then(|e| match e {
                    PostgresError::Pool(said) => Some(said),
                    _ => None,
                })
                .is_some_and(|said| said.contains("waiting for a slot")));
            assert!(pool.spell.0.lock().unwrap().is_some());
            drop(held);
            tokio::time::timeout(BOUND, pool.ping())
                .await
                .expect("the connection given back is lent")
                .unwrap();
        })
        .await;
    }

    /// A write that must land waits out a pool busy longer than its borrow
    /// wait, and is given up as its own wait is spent, not a try later.
    #[tokio::test]
    async fn a_borrower_that_must_land_waits_out_a_busy_pool() {
        with_test_database(|config| async move {
            let pool = PostgresPool::from_config(&PostgresConfig {
                pool_size: 1,
                waits: PoolWaits {
                    borrow: Duration::from_secs(1),
                    ..PoolWaits::default()
                },
                ..config
            })
            .unwrap();
            let held = pool.get().await.unwrap();
            let began = Instant::now();
            let given_up =
                tokio::time::timeout(BOUND, pool.get_within(Duration::from_millis(1200)))
                    .await
                    .expect("given up once its own wait is spent");
            assert!(given_up.is_err(), "no connection while the one is held");
            let waited = began.elapsed();
            assert!(
                waited > Duration::from_secs(1) && waited < Duration::from_millis(1800),
                "given up as its wait was spent: {waited:?}"
            );

            let waiting = tokio::spawn({
                let pool = pool.clone();
                async move { pool.get_within(BOUND).await.map(drop) }
            });
            tokio::time::sleep(SHORT * 3).await;
            drop(held);
            tokio::time::timeout(BOUND, waiting)
                .await
                .expect("lent the connection once it is given back")
                .unwrap()
                .unwrap();
        })
        .await;
    }

    /// A new connection's setup that never ends is given up within the
    /// connect wait: the pool's own create timeout ends before it runs.
    #[tokio::test]
    async fn a_session_init_that_never_answers_is_given_up_within_the_connect_wait() {
        with_test_database(|config| async move {
            let pool = PostgresPool::from_config_with_session_init(
                &PostgresConfig {
                    waits: PoolWaits {
                        connect: SHORT,
                        ..PoolWaits::default()
                    },
                    ..config
                },
                &["SELECT pg_sleep(10)"],
            )
            .unwrap();
            let borrowed = tokio::time::timeout(BOUND, pool.get())
                .await
                .expect("given up within the connect wait");
            let error = borrowed
                .err()
                .expect("no connection whose setup never ends");
            assert!(
                error.to_string().contains("didn't answer"),
                "told its setup didn't answer: {error}"
            );
        })
        .await;
    }
}

#[cfg(test)]
mod tls_tests {
    use super::*;

    /// Connect over TLS to an SSL-enabled Postgres in `require` mode. Skips
    /// unless `WORKFORCE_TLS_TEST_URL` (a `postgres://…` to a TLS server) is set.
    #[tokio::test]
    async fn require_mode_pings_over_tls() {
        let Ok(url) = std::env::var("WORKFORCE_TLS_TEST_URL") else {
            eprintln!("WORKFORCE_TLS_TEST_URL unset — skipping");
            return;
        };
        let cfg = PostgresConfig {
            enabled: true,
            url: Some(url),
            sslmode: SslMode::Require,
            ..Default::default()
        };
        let pool = PostgresPool::from_config(&cfg).expect("build tls pool");
        pool.ping().await.expect("ping over TLS");
    }
}
