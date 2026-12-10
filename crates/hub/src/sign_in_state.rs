//! Pending sign-in state every hub instance shares (DW-862).
//!
//! A sign-in's callback may land on any instance behind the load balancer,
//! so what its start kept (a PKCE verifier, a nonce, whose it is and where
//! its tokens go) must be readable from all of them. One store holds it for
//! every flow, each under its own kind: OIDC login, the Google, FreeAgent and
//! Spotify setups, MCP servers' OAuth, and Desk's Connections.
//!
//! - With `[postgres]` on, rows in the `sign_in_state` schema. A payload is
//!   sealed (AES-256-GCM, as the vault seals) under a key Argon2id derives
//!   from the vault's master key over a salt kept in the schema, so every
//!   instance derives the same key and the database alone opens nothing;
//!   each seal is bound to its kind and state, so a payload moved to another
//!   row doesn't open. Expiry is the database's clock, and a take is one
//!   `DELETE … RETURNING`, so a state is used once however many instances
//!   race for it.
//! - Otherwise `[oauth_state] backend = "sqlite"` keeps it in a file under
//!   the data dir, and by default it is this process's memory.
//!
//! The hub opens it at startup, before any agent is built, and [`install`]s
//! it for every flow to share.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use eyre::{eyre, Result, WrapErr};
use tracing::info;
use workforce_common::settings::WorkforceConfig;
use workforce_oauth_client::{
    InMemorySignInStateStore, OAuthStates, SignInStateStore, SqliteSignInStateStore, STATE_TTL,
};

static INSTALLED: OnceLock<Arc<dyn SignInStateStore>> = OnceLock::new();

/// This process's store: the one the hub installed, else its memory.
pub fn store() -> Arc<dyn SignInStateStore> {
    Arc::clone(INSTALLED.get_or_init(|| Arc::new(InMemorySignInStateStore::default())))
}

/// Makes `store` the one every flow in this process keeps its state in.
/// Fails once any flow has used another, whose entries would be lost.
pub fn install(store: Arc<dyn SignInStateStore>) -> Result<()> {
    INSTALLED
        .set(store)
        .map_err(|_| eyre!("sign-in state was kept in memory before the hub's store was installed"))
}

/// The pending OAuth redirect flows of `kind`.
pub fn oauth(kind: &'static str) -> OAuthStates {
    OAuthStates::new(store(), kind, STATE_TTL)
}

/// The store `config` calls for: Postgres when it is on and the vault's
/// master key can seal for it, else as `[oauth_state]` says.
pub async fn open(config: &WorkforceConfig) -> Result<Arc<dyn SignInStateStore>> {
    #[cfg(feature = "postgres")]
    if let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) {
        match crate::vault::Vault::read_master_key(
            config.vault.key_file.as_deref().map(Path::new),
            Path::new(&config.hub.data_dir),
        )? {
            Some(secret) => {
                info!("Using Postgres sign-in state store");
                return Ok(Arc::new(
                    postgres::PostgresSignInStateStore::new(pg, &secret)
                        .await
                        .context("opening the Postgres sign-in state store")?,
                ));
            }
            None => tracing::warn!(
                "No vault master key to seal sign-in state with: a sign-in completes only on \
                 the hub instance that started it"
            ),
        }
    }
    match config.oauth_state.backend.as_str() {
        "sqlite" => {
            let path = Path::new(&config.hub.data_dir).join("oauth_state.db");
            info!(path = %path.display(), "Using SQLite sign-in state store");
            workforce_common::private_fs::ensure_private_sqlite(&path)?;
            Ok(Arc::new(SqliteSignInStateStore::new(&path).with_context(
                || {
                    format!(
                        "opening the SQLite sign-in state store at {}",
                        path.display()
                    )
                },
            )?))
        }
        _ => {
            info!("Using in-memory sign-in state store");
            Ok(Arc::new(InMemorySignInStateStore::default()))
        }
    }
}

#[cfg(feature = "postgres")]
pub mod postgres {
    use std::time::Duration;

    use async_trait::async_trait;
    use eyre::{Context, Result};
    use workforce_crypto::{KdfParams, MasterKey, Sealed};
    use workforce_oauth_client::SignInStateStore;
    use workforce_postgres::{
        MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
    };
    use zeroize::Zeroizing;

    // Own directory, never a subdir of another embed root — refinery's
    // embed_migrations is recursive.
    mod embedded {
        refinery::embed_migrations!("migrations_sign_in_state");
    }

    struct Migrations;

    #[async_trait]
    impl MigrationRun for Migrations {
        async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
            workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
            Ok(())
        }
    }

    const SEARCH_PATH: &str = "SET search_path TO sign_in_state, public";

    /// What a seal is bound to: its kind and state.
    fn aad(kind: &str, state: &str) -> Vec<u8> {
        [
            b"workforce-sign-in-state/v1\0",
            kind.as_bytes(),
            b"\0",
            state.as_bytes(),
        ]
        .concat()
    }

    pub struct PostgresSignInStateStore {
        pool: PostgresPool,
        key: MasterKey,
    }

    impl PostgresSignInStateStore {
        pub const SCHEMA: &'static str = "sign_in_state";

        pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
            PostgresPool::from_config_with_session_init(config, &[SEARCH_PATH])
        }

        /// The store over `config`'s database, sealing under a key derived
        /// from `secret`, the vault's master key.
        pub async fn new(config: &PostgresConfig, secret: &str) -> Result<Self> {
            let pool = Self::build_pool(config).context("building sign-in state pool")?;
            Self::with_pool(pool, secret).await
        }

        pub async fn with_pool(pool: PostgresPool, secret: &str) -> Result<Self> {
            MigrationRunner::run(
                &pool,
                &[MigrationSet::new(
                    Self::SCHEMA,
                    Box::new(Migrations) as Box<dyn MigrationRun>,
                )],
            )
            .await
            .context("running sign-in state migrations")?;
            let salt = Self::salt(&pool).await?;
            let secret = Zeroizing::new(secret.to_string());
            let key = tokio::task::spawn_blocking(move || {
                MasterKey::derive(&secret, &salt, KdfParams::default())
            })
            .await?
            .context("deriving the sign-in state key")?;
            Ok(Self { pool, key })
        }

        /// The schema's one salt: the first instance to start keeps it.
        async fn salt(pool: &PostgresPool) -> Result<Vec<u8>> {
            let client = pool.get().await?;
            client
                .execute(
                    "INSERT INTO key_salt (salt) VALUES ($1) ON CONFLICT (one) DO NOTHING",
                    &[&workforce_crypto::generate_salt()?.as_slice()],
                )
                .await?;
            Ok(client
                .query_one("SELECT salt FROM key_salt", &[])
                .await?
                .try_get("salt")?)
        }
    }

    #[async_trait]
    impl SignInStateStore for PostgresSignInStateStore {
        async fn put(&self, kind: &str, state: &str, payload: &[u8], ttl: Duration) -> Result<()> {
            let sealed = self.key.seal(&aad(kind, state), payload)?.to_bytes();
            let client = self.pool.get().await?;
            client
                .execute("DELETE FROM pending WHERE expires_at <= now()", &[])
                .await?;
            client
                .execute(
                    "INSERT INTO pending (kind, state, sealed, expires_at) \
                     VALUES ($1, $2, $3, now() + make_interval(secs => $4)) \
                     ON CONFLICT (kind, state) DO UPDATE SET \
                     sealed = EXCLUDED.sealed, expires_at = EXCLUDED.expires_at",
                    &[&kind, &state, &sealed, &ttl.as_secs_f64()],
                )
                .await?;
            Ok(())
        }

        async fn take(&self, kind: &str, state: &str) -> Result<Option<Vec<u8>>> {
            let Some(row) = self
                .pool
                .get()
                .await?
                .query_opt(
                    "DELETE FROM pending WHERE kind = $1 AND state = $2 \
                     RETURNING sealed, expires_at > now() AS live",
                    &[&kind, &state],
                )
                .await?
            else {
                return Ok(None);
            };
            if !row.try_get::<_, bool>("live")? {
                return Ok(None);
            }
            let sealed = Sealed::from_bytes(&row.try_get::<_, Vec<u8>>("sealed")?)?;
            Ok(Some(self.key.open(&aad(kind, state), &sealed)?.to_vec()))
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::Arc;

        use super::*;
        use workforce_oauth_client::sign_in_state_contract as contract;
        use workforce_postgres::test_support::with_test_pool;

        const SECRET: &str = "a vault passphrase";

        /// Two instances over one database.
        async fn instances(
            pool: PostgresPool,
        ) -> (Arc<PostgresSignInStateStore>, Arc<PostgresSignInStateStore>) {
            let a = PostgresSignInStateStore::with_pool(pool.clone(), SECRET)
                .await
                .unwrap();
            let b = PostgresSignInStateStore::with_pool(pool, SECRET)
                .await
                .unwrap();
            (Arc::new(a), Arc::new(b))
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn one_instance_starts_a_sign_in_and_the_other_completes_it_once() {
            with_test_pool(PostgresSignInStateStore::build_pool, |pool| async move {
                let (a, b) = instances(pool).await;
                contract::shared_and_single_use(a, b).await;
            })
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn expiry_holds_across_instances() {
            with_test_pool(PostgresSignInStateStore::build_pool, |pool| async move {
                let (a, b) = instances(pool.clone()).await;
                contract::expiry_holds(a.clone(), b.clone()).await;

                a.put("google", "aged", b"v1", Duration::from_secs(600))
                    .await
                    .unwrap();
                pool.get()
                    .await
                    .unwrap()
                    .execute(
                        "UPDATE pending SET expires_at = now() - interval '1 second'",
                        &[],
                    )
                    .await
                    .unwrap();
                assert!(b.take("google", "aged").await.unwrap().is_none());
                a.put("google", "fresh", b"v2", Duration::from_secs(600))
                    .await
                    .unwrap();
                let left: i64 = pool
                    .get()
                    .await
                    .unwrap()
                    .query_one("SELECT count(*) FROM pending", &[])
                    .await
                    .unwrap()
                    .get(0);
                assert_eq!(left, 1, "the expired go as a new one is put");
            })
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn racing_instances_take_a_state_exactly_once() {
            with_test_pool(PostgresSignInStateStore::build_pool, |pool| async move {
                let (a, b) = instances(pool).await;
                for round in 0..20 {
                    let state = format!("s{round}");
                    a.put("oidc", &state, b"verifier", Duration::from_secs(600))
                        .await
                        .unwrap();
                    let (x, y) = tokio::join!(a.take("oidc", &state), b.take("oidc", &state));
                    let taken = [x.unwrap(), y.unwrap()];
                    assert_eq!(taken.iter().flatten().count(), 1, "round {round}");
                }
            })
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_payload_is_sealed_at_rest_and_bound_to_its_row() {
            with_test_pool(PostgresSignInStateStore::build_pool, |pool| async move {
                let (a, b) = instances(pool.clone()).await;
                let verifier = b"pkce-verifier-0123456789";
                a.put("oidc", "s1", verifier, Duration::from_secs(600))
                    .await
                    .unwrap();
                let client = pool.get().await.unwrap();
                let sealed: Vec<u8> = client
                    .query_one("SELECT sealed FROM pending", &[])
                    .await
                    .unwrap()
                    .get(0);
                assert!(!sealed
                    .windows(verifier.len())
                    .any(|w| w == verifier.as_slice()));

                client
                    .execute("UPDATE pending SET state = 's2'", &[])
                    .await
                    .unwrap();
                assert!(b.take("oidc", "s2").await.is_err(), "moved, it won't open");

                let other = PostgresSignInStateStore::with_pool(pool, "another passphrase")
                    .await
                    .unwrap();
                a.put("oidc", "s3", verifier, Duration::from_secs(600))
                    .await
                    .unwrap();
                assert!(other.take("oidc", "s3").await.is_err(), "another key");
            })
            .await;
        }
    }
}
