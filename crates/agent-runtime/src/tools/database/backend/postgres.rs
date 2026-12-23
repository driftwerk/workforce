//! Postgres-family backend (Postgres, Redshift, Cloud SQL-Postgres, AlloyDB).
//!
//! Reads stream through a server-side cursor in the **text** query protocol, so
//! every value arrives as a string and decodes uniformly via
//! [`text_to_json`] — no per-type binary decoding, and the simple/text path is
//! the Redshift-friendly mode. Each read runs inside a `READ ONLY` transaction
//! with `statement_timeout` set, the defense-in-depth layer beneath the
//! least-privilege database role. The caller's SQL is sent with the extended
//! protocol, where the server takes exactly one statement. Connect, work, and
//! cleanup are each bounded so a dead or slow host can never hang the tool.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use deadpool_postgres::{Manager, ManagerConfig, Object, Pool, RecyclingMethod};
use eyre::{eyre, Result};
use tokio_postgres::config::SslMode;
use tokio_postgres::error::{Severity, SqlState};
use tokio_postgres::{NoTls, SimpleQueryMessage};
use workforce_postgres::HeldTransaction;

use super::{
    leading_keyword, refuse_session_statement, text_to_json, Backend, Engine, ExecOutcome, Flow,
    QueryResult, RowSink, ONE_STATEMENT,
};

const POOL_SIZE: usize = 4;
const CURSOR: &str = "wf_db_cursor";
const FETCH_BATCH: usize = 2_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const PG_SYSTEM_SCHEMAS: &[&str] = &["pg_catalog", "information_schema", "pg_toast"];

/// rustls verifier that accepts any server certificate — encrypt without
/// chain verification for endpoints presenting a private/Cloud-CA cert. Used
/// only when an instance is left at the default `tls_insecure` posture.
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
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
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

fn tls_connector(verify: bool) -> tokio_postgres_rustls::MakeRustlsConnect {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("rustls supports the default protocol versions");
    let config = if verify {
        let mut roots = rustls::RootCertStore::empty();
        if let Ok(certs) = rustls_native_certs::load_native_certs() {
            for cert in certs {
                let _ = roots.add(cert);
            }
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertVerify))
            .with_no_client_auth()
    };
    tokio_postgres_rustls::MakeRustlsConnect::new(config)
}

pub struct PgBackend {
    pool: Pool,
    engine: Engine,
    allow_writes: bool,
}

impl PgBackend {
    /// Build a lazily-connecting pool from a DSN. No connection is opened until
    /// the first query.
    pub fn new(dsn: &str, engine: Engine, allow_writes: bool, tls_insecure: bool) -> Result<Self> {
        let pg_config: tokio_postgres::Config = dsn
            .parse()
            .map_err(|e| eyre!("invalid Postgres connection string: {e}"))?;
        let mgr_config = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        let manager = match pg_config.get_ssl_mode() {
            SslMode::Disable => Manager::from_config(pg_config, NoTls, mgr_config),
            _ => Manager::from_config(pg_config, tls_connector(!tls_insecure), mgr_config),
        };
        let pool = Pool::builder(manager)
            .max_size(POOL_SIZE)
            .build()
            .map_err(|e| eyre!("failed to build Postgres pool: {e}"))?;
        Ok(Self {
            pool,
            engine,
            allow_writes,
        })
    }
}

fn timeout_stmt(timeout: Duration) -> String {
    format!("SET LOCAL statement_timeout = {}", timeout.as_millis())
}

/// Acquire a connection with a bounded wait so a dead host can't hang the tool.
async fn connect(pool: &Pool) -> Result<Object> {
    match tokio::time::timeout(CONNECT_TIMEOUT, pool.get()).await {
        Ok(Ok(client)) => Ok(client),
        Ok(Err(e)) => Err(eyre!("failed to acquire a database connection: {e}")),
        Err(_) => Err(eyre!("timed out connecting to the database")),
    }
}

/// End a transaction that only read, giving its connection back to the pool.
/// There is nothing to lose if it fails or takes too long: the connection is
/// closed.
async fn end_read(tx: HeldTransaction) {
    let _ = tokio::time::timeout(CLEANUP_TIMEOUT, tx.commit()).await;
}

/// The error of a statement that failed in `tx`. One the database refused
/// leaves the connection sound, so it is rolled back and kept; otherwise the
/// connection is closed.
async fn failed(tx: HeldTransaction, e: tokio_postgres::Error) -> eyre::Report {
    if e.as_db_error().is_some() {
        let _ = tokio::time::timeout(CLEANUP_TIMEOUT, tx.rollback()).await;
    }
    statement_error(e)
}

/// What a caller is told of a statement the database refused, or of a failed
/// connection.
fn statement_error(e: tokio_postgres::Error) -> eyre::Report {
    let Some(db) = e.as_db_error() else {
        return e.into();
    };
    // The server's answer to several statements, whose words it translates. One
    // from inside a function names where it was.
    match e.code() == Some(&SqlState::SYNTAX_ERROR) && db.where_().is_none() {
        true => eyre!("{db}. {ONE_STATEMENT}"),
        false => eyre!("{db}"),
    }
}

/// Why a write whose commit failed can't be reported as done.
fn commit_failed(e: &tokio_postgres::Error) -> eyre::Report {
    let Some(db) = e.as_db_error() else {
        return eyre!(
            "the connection failed during the commit ({e}): whether the write was saved is not \
             known, so check before running it again"
        );
    };
    // Redshift and servers before 9.6 send the severity only as a word.
    let refused = match db.parsed_severity() {
        Some(severity) => severity == Severity::Error,
        None => db.severity() == "ERROR",
    };
    match refused {
        true => eyre!("the statement ran, but its commit was refused and nothing was saved: {db}"),
        // The server went away under the commit.
        false => eyre!(
            "the database ended the connection during the commit ({db}): whether the write was \
             saved is not known, so check before running it again"
        ),
    }
}

#[async_trait]
impl Backend for PgBackend {
    fn engine(&self) -> Engine {
        self.engine
    }

    fn allow_writes(&self) -> bool {
        self.allow_writes
    }

    async fn ping(&self) -> Result<()> {
        let client = connect(&self.pool).await?;
        match tokio::time::timeout(CONNECT_TIMEOUT, client.simple_query("SELECT 1")).await {
            Ok(r) => r.map(|_| ()).map_err(eyre::Report::from),
            Err(_) => Err(eyre!("database ping timed out")),
        }
    }

    async fn export(
        &self,
        sql: &str,
        timeout: Duration,
        sink: &mut (dyn RowSink + Send),
    ) -> Result<usize> {
        let client = connect(&self.pool).await?;
        let drive = async {
            let tx = HeldTransaction::begin(client, "BEGIN READ ONLY").await?;
            tx.batch_execute(&timeout_stmt(timeout)).await?;
            let declare = format!("DECLARE {CURSOR} NO SCROLL CURSOR FOR {sql}");
            if let Err(e) = tx.execute_typed(&declare, &[]).await {
                return Err(failed(tx, e).await);
            }
            let mut total = 0usize;
            let mut sent_columns = false;
            loop {
                let fetch = format!("FETCH FORWARD {FETCH_BATCH} FROM {CURSOR}");
                let msgs = match tx.simple_query(&fetch).await {
                    Ok(msgs) => msgs,
                    Err(e) => return Err(failed(tx, e).await),
                };
                let mut fetched = 0usize;
                let mut stop = false;
                for msg in msgs {
                    let SimpleQueryMessage::Row(row) = msg else {
                        continue;
                    };
                    if !sent_columns {
                        let names: Vec<String> =
                            row.columns().iter().map(|c| c.name().to_string()).collect();
                        sink.columns(&names)?;
                        sent_columns = true;
                    }
                    fetched += 1;
                    total += 1;
                    let cells = (0..row.len()).map(|i| text_to_json(row.get(i))).collect();
                    if sink.push(cells)? == Flow::Stop {
                        stop = true;
                        break;
                    }
                }
                if fetched < FETCH_BATCH || stop {
                    break;
                }
            }
            Ok::<_, eyre::Report>((tx, total))
        };
        let outcome = tokio::time::timeout(timeout + CLEANUP_TIMEOUT, drive).await;
        match outcome {
            Ok(read) => {
                let (tx, total) = read?;
                end_read(tx).await;
                Ok(total)
            }
            Err(_) => Err(eyre!(
                "query exceeded the {}ms statement timeout",
                timeout.as_millis()
            )),
        }
    }

    async fn execute(&self, sql: &str, timeout: Duration) -> Result<ExecOutcome> {
        refuse_session_statement(sql)?;
        let client = connect(&self.pool).await?;
        let mut started = false;
        let drive = async {
            let tx = HeldTransaction::begin(client, "BEGIN").await?;
            tx.batch_execute(&timeout_stmt(timeout)).await?;
            started = true;
            match tx.execute_typed(sql, &[]).await {
                Ok(rows_affected) => Ok((tx, ExecOutcome { rows_affected })),
                // Dropped, so rolled back with its connection: a statement
                // can leave the session changed though it failed, by a lock
                // the session holds, say.
                Err(e) => Err(statement_error(e)),
            }
        };
        // Failed or given up, the transaction is dropped, and so rolled back
        // and its connection closed.
        let ran = match tokio::time::timeout(timeout + CLEANUP_TIMEOUT, drive).await {
            Ok(ran) => ran,
            Err(_) => Err(eyre!(
                "statement exceeded the {}ms timeout",
                timeout.as_millis()
            )),
        };
        // An instance set up as Postgres may be Redshift.
        let commits_itself = matches!(leading_keyword(sql).as_deref(), Some("truncate" | "call"));
        let (tx, outcome) = match ran {
            Ok(ran) => ran,
            Err(e) if started && commits_itself => {
                return Err(eyre!(
                    "{e}. Postgres saves nothing of a statement that fails, but Redshift may have \
                     saved some or all of this kind: there, check before running it again."
                ))
            }
            Err(e) => return Err(e),
        };
        // The write is done only once Postgres says so: a deferred constraint
        // is checked here, and the connection can fail here. A write can
        // change its session (a setting, a temporary table, a lock the session
        // holds) for whoever borrows the connection next, reads included, so
        // it is closed rather than given back.
        match tokio::time::timeout(timeout + CLEANUP_TIMEOUT, tx.commit_and_close()).await {
            Ok(Ok(())) => Ok(outcome),
            Ok(Err(e)) => Err(commit_failed(&e)),
            Err(_) => Err(eyre!(
                "the database did not answer the commit in time: whether the write was saved is \
                 not known, so check before running it again"
            )),
        }
    }

    fn system_schemas(&self) -> &'static [&'static str] {
        PG_SYSTEM_SCHEMAS
    }

    /// `EXPLAIN` cannot back a `DECLARE CURSOR`, so run it buffered inside a
    /// read-only transaction; plan output is small.
    async fn explain(&self, sql: &str, timeout: Duration) -> Result<QueryResult> {
        let client = connect(&self.pool).await?;
        let drive = async {
            let tx = HeldTransaction::begin(client, "BEGIN READ ONLY").await?;
            tx.batch_execute(&timeout_stmt(timeout)).await?;
            // With its options in the list, only a statement to plan can follow.
            // Redshift has no list, and no `ANALYZE` to turn off. The server is
            // asked, as a Redshift instance may be configured as Postgres.
            let version = tx.query_typed("SELECT pg_catalog.version()", &[]).await?;
            let version: String = version
                .first()
                .map_or(Ok(String::new()), |v| v.try_get(0))?;
            let explain = match version.contains("Redshift") {
                true => format!("EXPLAIN {sql}"),
                false => format!("EXPLAIN (ANALYZE false) {sql}"),
            };
            let plan = match tx.query_typed(&explain, &[]).await {
                Ok(plan) => plan,
                Err(e) => return Err(failed(tx, e).await),
            };
            let mut result = QueryResult {
                columns: vec!["QUERY PLAN".to_string()],
                ..QueryResult::default()
            };
            for row in plan {
                result.rows.push(vec![text_to_json(row.try_get(0)?)]);
            }
            Ok::<_, eyre::Report>((tx, result))
        };
        let outcome = tokio::time::timeout(timeout + CLEANUP_TIMEOUT, drive).await;
        let (tx, result) =
            outcome.unwrap_or_else(|_| Err(eyre!("EXPLAIN exceeded the statement timeout")))?;
        end_read(tx).await;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, OnceLock};

    use workforce_postgres::test_support::with_test_pool;
    use workforce_postgres::PostgresPool;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(30);

    /// Runs `test` with the connection string of a database of its own, and a
    /// pool that sees the database from other connections.
    async fn with_database<F, Fut>(test: F)
    where
        F: FnOnce(String, PostgresPool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let dsn = Arc::new(OnceLock::new());
        let set = dsn.clone();
        with_test_pool(
            move |config| {
                set.set(config.url.clone().unwrap()).unwrap();
                PostgresPool::from_config(config)
            },
            |other| async move { test(dsn.get().unwrap().clone(), other).await },
        )
        .await;
    }

    fn writing(dsn: &str) -> PgBackend {
        PgBackend::new(dsn, Engine::Postgres, true, true).unwrap()
    }

    /// [`with_database`], with a writing backend on it.
    async fn with_backend<F, Fut>(test: F)
    where
        F: FnOnce(PgBackend, PostgresPool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        with_database(|dsn, other| async move { test(writing(&dsn), other).await }).await;
    }

    async fn saved(other: &PostgresPool) -> Vec<String> {
        let rows = other.get().await.unwrap();
        let rows = rows.query("SELECT v FROM t ORDER BY v", &[]).await.unwrap();
        rows.iter().map(|r| r.get(0)).collect()
    }

    /// A write given up part way is rolled back, not left open on a pooled
    /// connection for the next write's commit to save.
    #[tokio::test]
    async fn a_write_given_up_part_way_is_not_saved_by_the_next() {
        with_backend(|db, other| async move {
            db.execute("CREATE TABLE t (v text)", LIMIT).await.unwrap();
            let given_up = db.execute("INSERT INTO t SELECT 'a' FROM pg_sleep(5)", LIMIT);
            tokio::time::timeout(Duration::from_millis(300), given_up)
                .await
                .expect_err("given up while it runs");
            db.execute("INSERT INTO t VALUES ('b')", LIMIT)
                .await
                .unwrap();
            assert_eq!(saved(&other).await, ["b"]);
        })
        .await;
    }

    /// A read given up part way leaves no read-only transaction for the next
    /// write to run in.
    #[tokio::test]
    async fn a_read_given_up_part_way_does_not_stop_the_next_write() {
        with_backend(|db, other| async move {
            db.execute("CREATE TABLE t (v text)", LIMIT).await.unwrap();
            let given_up = db.query("SELECT pg_sleep(5)", 10, LIMIT);
            tokio::time::timeout(Duration::from_millis(300), given_up)
                .await
                .expect_err("given up while it runs");
            db.execute("INSERT INTO t VALUES ('b')", LIMIT)
                .await
                .unwrap();
            assert_eq!(saved(&other).await, ["b"]);
        })
        .await;
    }

    /// A write whose commit Postgres refuses was not saved, and says so.
    #[tokio::test]
    async fn a_write_whose_commit_is_refused_is_an_error() {
        with_backend(|db, other| async move {
            db.execute(
                "CREATE TABLE t (v text UNIQUE DEFERRABLE INITIALLY DEFERRED)",
                LIMIT,
            )
            .await
            .unwrap();
            db.execute("INSERT INTO t VALUES ('a')", LIMIT)
                .await
                .unwrap();
            let refused = db
                .execute("INSERT INTO t VALUES ('a')", LIMIT)
                .await
                .unwrap_err();
            assert!(
                refused.to_string().contains("nothing was saved"),
                "{refused}"
            );
            assert_eq!(saved(&other).await, ["a"]);
        })
        .await;
    }

    /// The server takes the caller's SQL as one statement, so nothing after a
    /// first one runs.
    #[tokio::test]
    async fn a_read_is_exactly_one_statement() {
        with_backend(|db, _| async move {
            let two = "SELECT 1; SELECT 2";
            assert!(db.query(two, 10, LIMIT).await.is_err(), "query");
            let mut sink = super::super::CollectSink::new(10);
            assert!(db.export(two, LIMIT, &mut sink).await.is_err(), "export");
            assert!(db.explain(two, LIMIT).await.is_err(), "explain");

            let one = db.query("SELECT 'a;b' AS v; -- done", 10, LIMIT).await;
            assert_eq!(one.unwrap().rows, [["a;b"]]);
        })
        .await;
    }

    /// An explained statement is planned, never run.
    #[tokio::test]
    async fn explain_only_plans() {
        with_backend(|db, _| async move {
            let plan = db.explain("SELECT 1 AS v", LIMIT).await.unwrap();
            assert_eq!(plan.columns, ["QUERY PLAN"]);
            assert!(
                plan.rows[0][0].as_str().unwrap().starts_with("Result"),
                "{plan:?}"
            );
            assert!(
                db.explain("ANALYZE SELECT 1", LIMIT).await.is_err(),
                "a statement that would run"
            );
        })
        .await;
    }

    /// A write is exactly one statement, and says what it did.
    #[tokio::test]
    async fn a_write_is_reported_as_it_was_saved() {
        with_backend(|db, other| async move {
            db.execute("CREATE TABLE t (v text)", LIMIT).await.unwrap();
            let done = db.execute("INSERT INTO t VALUES ('a'), ('b')", LIMIT).await;
            assert_eq!(done.unwrap().rows_affected, 2);

            let two = "INSERT INTO t VALUES ('c'); INSERT INTO t VALUES ('d')";
            let refused = db.execute(two, LIMIT).await.unwrap_err().to_string();
            assert!(refused.contains(super::super::ONE_STATEMENT), "{refused}");
            for nothing in ["ROLLBACK", "COMMIT", "BEGIN"] {
                assert!(db.execute(nothing, LIMIT).await.is_err(), "{nothing}");
            }
            assert_eq!(saved(&other).await, ["a", "b"]);
        })
        .await;
    }

    /// A write can change its session, though it fails. Whoever borrows a
    /// connection next, a read included, inherits none of it.
    #[tokio::test]
    async fn a_write_leaves_nothing_of_its_session_behind() {
        with_backend(|db, other| async move {
            let path = "SELECT pg_catalog.set_config('search_path', 'nowhere', false)";
            db.execute(path, LIMIT).await.unwrap();
            let locks = "SELECT 1 / (pg_catalog.pg_advisory_lock(7) IS NULL)::int";
            assert!(db.execute(locks, LIMIT).await.is_err(), "division by zero");

            let path = "SELECT pg_catalog.current_setting('search_path')";
            let read = db.query(path, 10, LIMIT).await.unwrap();
            assert_ne!(read.rows, [["nowhere"]]);
            // A closed connection's session ends a moment after it is let go.
            let other = other.get().await.unwrap();
            let free = "SELECT pg_catalog.pg_try_advisory_lock(7)";
            let mut tries = 0;
            while !other.query_one(free, &[]).await.unwrap().get::<_, bool>(0) {
                tries += 1;
                assert!(tries < 50, "the lock outlived its call");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }

    /// A commit whose answer is lost is reported as neither done nor undone.
    #[tokio::test]
    async fn a_commit_without_an_answer_is_not_known() {
        with_database(|dsn, _| async move {
            let (user, rest) = dsn.split_once('@').unwrap();
            let (server, name) = rest.split_once('/').unwrap();
            let cut = super::super::tests::cut_at_commit(server.to_string()).await;
            // Nothing before the write sends a commit.
            let lost = writing(&format!("{user}@{cut}/{name}"))
                .execute("CREATE TABLE t (v text)", LIMIT)
                .await;
            let lost = lost.unwrap_err().to_string();
            assert!(lost.contains("is not known"), "{lost}");
        })
        .await;
    }
}
