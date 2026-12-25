//! Vaults for other crates' tests.

use std::sync::Arc;
use std::time::Duration;

use workforce_postgres::PostgresConfig;

use super::postgres::{build_pool, PgSettings, PgStore};
use super::targets::GLOBAL_SCOPE;
use super::Vault;

/// The hub's vault in the Postgres of `config`, as one more copy of the hub
/// opens it.
pub async fn postgres_vault(config: &PostgresConfig) -> Arc<Vault> {
    let pool = build_pool(config).expect("the vault's pool");
    let settings = PgSettings {
        sync_interval: Duration::from_millis(50),
        audit_retention_days: 30,
    };
    let store = PgStore::connect(pool, "test-key".into(), settings)
        .await
        .expect("the vault's store connects");
    store
        .init_scope(GLOBAL_SCOPE)
        .await
        .expect("the vault is there");
    store.vault(GLOBAL_SCOPE).await.expect("the vault opens")
}
