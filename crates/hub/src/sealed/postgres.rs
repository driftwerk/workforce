//! Sealed memory's rows in the `sealed_memory` schema, shared by every hub
//! instance. Nothing is cached: a data key is read with its rows each time,
//! so what one instance deletes is gone for every other at once.

use std::collections::BTreeMap;
use std::path::Path;

use async_trait::async_trait;
use eyre::{Context, Result};
use uuid::Uuid;
use workforce_common::settings::WorkforceConfig;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::{keys, Inserted, Owner, SealedMemory, SealedRow, SealedRows, WrappedKey, SEALED_MAX};

// Own directory, never a subdir of another embed root — refinery's
// embed_migrations is recursive.
mod embedded {
    refinery::embed_migrations!("migrations_sealed_memory");
}

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

const SEARCH_PATH: &str = "SET search_path TO sealed_memory, public";

pub const SCHEMA: &str = "sealed_memory";

pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
    PostgresPool::from_config_with_session_init(config, &[SEARCH_PATH])
}

/// `pool`'s schema, migrated.
pub async fn migrated(pool: PostgresPool) -> Result<PostgresPool> {
    MigrationRunner::run(
        &pool,
        &[MigrationSet::new(
            SCHEMA,
            Box::new(Migrations) as Box<dyn MigrationRun>,
        )],
    )
    .await
    .context("running sealed memory migrations")?;
    Ok(pool)
}

/// The vault master key and a migrated pool, when `config` has both
/// Postgres on and a vault master key.
async fn configured(config: &WorkforceConfig) -> Result<Option<(PostgresPool, String)>> {
    let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) else {
        tracing::info!("Sealed memory needs Postgres: nothing is kept sealed on this hub");
        return Ok(None);
    };
    let Some(secret) = crate::vault::Vault::read_master_key(
        config.vault.key_file.as_deref().map(Path::new),
        Path::new(&config.hub.data_dir),
    )?
    else {
        tracing::warn!(
            "No vault master key to seal memory with: nothing is kept sealed on this hub"
        );
        return Ok(None);
    };
    let pool = migrated(build_pool(pg).context("building the sealed memory pool")?).await?;
    Ok(Some((pool, secret)))
}

/// The hub's sealed memory, when it has Postgres, a vault master key, and
/// a root key that key opens.
pub async fn open(config: &WorkforceConfig) -> Result<Option<SealedMemory>> {
    let Some((pool, secret)) = configured(config).await? else {
        return Ok(None);
    };
    open_with(pool, &secret).await
}

/// Sealed memory over `pool`'s migrated schema, under the root key
/// `secret` opens.
pub async fn open_with(pool: PostgresPool, secret: &str) -> Result<Option<SealedMemory>> {
    match keys::open_root(&pool, secret).await? {
        Some(root) => {
            tracing::info!("Using Postgres sealed memory");
            Ok(Some(SealedMemory::new(
                std::sync::Arc::new(PostgresSealedRows { pool }),
                root,
            )))
        }
        None => {
            tracing::error!(
                "Sealed memory's root key isn't opened by this vault key (it changed without \
                 `workforce vault rotate-key`): nothing is kept or recalled sealed until it is"
            );
            Ok(None)
        }
    }
}

/// Lets `new_passphrase` open sealed memory as the configured vault key
/// does: run beside `workforce vault rotate-key`.
pub async fn rotate(config: &WorkforceConfig, new_passphrase: &str) -> Result<()> {
    match configured(config).await? {
        Some((pool, secret)) => keys::rotate(&pool, &secret, new_passphrase).await,
        None => Ok(()),
    }
}

/// Stops every passphrase but the configured vault key opening sealed
/// memory: run beside `workforce vault retire-key`.
pub async fn retire(config: &WorkforceConfig) -> Result<usize> {
    match configured(config).await? {
        Some((pool, secret)) => keys::retire(&pool, &secret).await,
        None => Ok(0),
    }
}

/// Each insert locks its data key's row, so keeps of one person with one
/// agent count and insert one at a time (never past [`SEALED_MAX`]), and
/// none lands once a shred has taken the key.
pub struct PostgresSealedRows {
    pool: PostgresPool,
}

fn wrapped_key(row: &tokio_postgres::Row) -> Result<WrappedKey> {
    Ok(WrappedKey {
        key_id: row.try_get("key_id")?,
        nonce: row.try_get("nonce")?,
        wrapped: row.try_get("wrapped")?,
    })
}

fn sealed_row(row: &tokio_postgres::Row) -> Result<SealedRow> {
    Ok(SealedRow {
        id: row.try_get("item_id")?,
        key_id: row.try_get("key_id")?,
        seal: row.try_get::<_, Vec<String>>("seal")?.into_iter().collect(),
        nonce: row.try_get("nonce")?,
        ciphertext: row.try_get("ciphertext")?,
        kept_at: row.try_get("kept_at")?,
    })
}

const KEY_OF: &str =
    "SELECT key_id, nonce, wrapped FROM data_keys WHERE identity_id = $1 AND agent_id = $2";

#[async_trait]
impl SealedRows for PostgresSealedRows {
    async fn data_key(&self, owner: &Owner, fresh: &WrappedKey) -> Result<WrappedKey> {
        let client = self.pool.get().await?;
        for _ in 0..3 {
            client
                .execute(
                    "INSERT INTO data_keys (key_id, identity_id, agent_id, nonce, wrapped) \
                     VALUES ($1, $2, $3, $4, $5) ON CONFLICT (identity_id, agent_id) DO NOTHING",
                    &[
                        &fresh.key_id,
                        &owner.identity,
                        &owner.agent,
                        &fresh.nonce,
                        &fresh.wrapped,
                    ],
                )
                .await?;
            if let Some(row) = client
                .query_opt(KEY_OF, &[&owner.identity, &owner.agent])
                .await?
            {
                return wrapped_key(&row);
            }
        }
        eyre::bail!("a sealed memory data key kept being deleted as it was made")
    }

    async fn insert(&self, owner: &Owner, row: &SealedRow) -> Result<Inserted> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let keyed = tx
            .query_opt(
                "SELECT 1 FROM data_keys WHERE key_id = $1 AND identity_id = $2 AND agent_id = $3 \
                 FOR UPDATE",
                &[&row.key_id, &owner.identity, &owner.agent],
            )
            .await?;
        if keyed.is_none() {
            return Ok(Inserted::KeyGone);
        }
        let held: i64 = tx
            .query_one(
                "SELECT count(*) FROM items WHERE identity_id = $1 AND agent_id = $2",
                &[&owner.identity, &owner.agent],
            )
            .await?
            .get(0);
        if usize::try_from(held)? >= SEALED_MAX {
            return Ok(Inserted::Full);
        }
        let seal: Vec<&str> = row.seal.iter().map(String::as_str).collect();
        tx.execute(
            "INSERT INTO items \
             (item_id, key_id, identity_id, agent_id, seal, nonce, ciphertext, kept_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &[
                &row.id,
                &row.key_id,
                &owner.identity,
                &owner.agent,
                &seal,
                &row.nonce,
                &row.ciphertext,
                &row.kept_at,
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(Inserted::Kept)
    }

    async fn rows(&self, owner: &Owner) -> Result<Option<(WrappedKey, Vec<SealedRow>)>> {
        let mut client = self.pool.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;
        let Some(key) = tx
            .query_opt(KEY_OF, &[&owner.identity, &owner.agent])
            .await?
        else {
            return Ok(None);
        };
        let rows = tx
            .query(
                "SELECT item_id, key_id, seal, nonce, ciphertext, kept_at FROM items \
                 WHERE identity_id = $1 AND agent_id = $2 ORDER BY kept_at DESC, item_id",
                &[&owner.identity, &owner.agent],
            )
            .await?
            .iter()
            .map(sealed_row)
            .collect::<Result<Vec<_>>>()?;
        tx.commit().await?;
        Ok(Some((wrapped_key(&key)?, rows)))
    }

    async fn delete(&self, owner: &Owner, id: Uuid) -> Result<bool> {
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                "DELETE FROM items WHERE item_id = $1 AND identity_id = $2 AND agent_id = $3",
                &[&id, &owner.identity, &owner.agent],
            )
            .await?
            > 0)
    }

    async fn shred(&self, owner: &Owner) -> Result<usize> {
        self.shred_where(
            "identity_id = $1 AND agent_id = $2",
            &[&owner.identity, &owner.agent],
        )
        .await
    }

    async fn shred_identity(&self, identity: &str) -> Result<usize> {
        self.shred_where("identity_id = $1", &[&identity]).await
    }

    async fn identity_counts(&self, agent: &str) -> Result<BTreeMap<String, usize>> {
        self.pool
            .get()
            .await?
            .query(
                "SELECT identity_id, count(*) AS held FROM items WHERE agent_id = $1 \
                 GROUP BY identity_id",
                &[&agent],
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get("identity_id")?,
                    usize::try_from(row.try_get::<_, i64>("held")?)?,
                ))
            })
            .collect()
    }
}

impl PostgresSealedRows {
    /// Deletes the data keys `filter` picks, and so their items: how many
    /// items went.
    async fn shred_where(
        &self,
        filter: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<usize> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let items = tx
            .execute(&format!("DELETE FROM items WHERE {filter}"), params)
            .await?;
        tx.execute(&format!("DELETE FROM data_keys WHERE {filter}"), params)
            .await?;
        tx.commit().await?;
        Ok(usize::try_from(items)?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use workforce_common::seal::Scopes;
    use workforce_postgres::test_support::with_test_pool;

    const SECRET: &str = "a vault passphrase";

    fn owner(identity: &str) -> Owner {
        Owner {
            identity: identity.into(),
            agent: "robin".into(),
        }
    }

    fn scopes(names: &[&str]) -> Scopes {
        names.iter().map(|n| n.to_string()).collect()
    }

    async fn instance(pool: &PostgresPool, secret: &str) -> Option<SealedMemory> {
        open_with(pool.clone(), secret).await.unwrap()
    }

    async fn count(pool: &PostgresPool, table: &str) -> i64 {
        pool.get()
            .await
            .unwrap()
            .query_one(&format!("SELECT count(*) FROM {table}"), &[])
            .await
            .unwrap()
            .get(0)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rows_hold_no_plaintext_and_replicas_share_one_root_and_one_key() {
        with_test_pool(build_pool, |pool| async move {
            let pool = migrated(pool).await.unwrap();
            let (a, b) = tokio::join!(instance(&pool, SECRET), instance(&pool, SECRET));
            let (a, b) = (a.unwrap(), b.unwrap());
            assert_eq!(count(&pool, "root_wraps").await, 1, "one root however many start");
            let ann = owner("ann");
            let (bank, private) = (scopes(&["bank"]), scopes(&["private"]));
            let (x, y) = tokio::join!(
                a.keep(&ann, &bank, "rent leaves NatWest on the 3rd"),
                b.keep(&ann, &private, "seeing a cardiologist"),
            );
            x.unwrap().unwrap();
            y.unwrap().unwrap();
            assert_eq!(count(&pool, "data_keys").await, 1, "one data key per person and agent");
            let seen: Vec<String> = b.items(&ann).await.unwrap().into_iter().map(|i| i.content).collect();
            assert_eq!(seen.len(), 2);
            assert!(seen.contains(&"rent leaves NatWest on the 3rd".to_string()));

            let client = pool.get().await.unwrap();
            let dump: String = client
                .query_one(
                    "SELECT string_agg(encode(ciphertext, 'escape') || encode(nonce, 'escape'), '') \
                     FROM items",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert!(!dump.contains("NatWest") && !dump.contains("cardiologist"));
            let keys: Vec<u8> = client
                .query_one("SELECT wrapped FROM data_keys", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(keys.len(), workforce_crypto::KEY_LEN + workforce_crypto::TAG_LEN);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_resealed_or_moved_in_the_database_does_not_open() {
        with_test_pool(build_pool, |pool| async move {
            let pool = migrated(pool).await.unwrap();
            let memory = instance(&pool, SECRET).await.unwrap();
            let (ann, bob) = (owner("ann"), owner("bob"));
            memory
                .keep(&ann, &scopes(&["bank"]), "overdrawn")
                .await
                .unwrap();
            memory
                .keep(&bob, &scopes(&["private"]), "bob's")
                .await
                .unwrap();
            let client = pool.get().await.unwrap();
            client
                .execute(
                    "UPDATE items SET seal = ARRAY['private'] WHERE identity_id = 'ann'",
                    &[],
                )
                .await
                .unwrap();
            assert!(
                memory.items(&ann).await.unwrap().is_empty(),
                "a widened seal doesn't open"
            );
            client
                .execute(
                    "UPDATE items SET identity_id = 'bob', key_id = \
                     (SELECT key_id FROM data_keys WHERE identity_id = 'bob') \
                     WHERE identity_id = 'ann'",
                    &[],
                )
                .await
                .unwrap();
            let bobs: Vec<String> = memory
                .items(&bob)
                .await
                .unwrap()
                .into_iter()
                .map(|i| i.content)
                .collect();
            assert_eq!(bobs, ["bob's"], "ann's row under bob's key doesn't open");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_delete_on_one_replica_holds_on_the_other_and_forget_all_shreds_the_key() {
        with_test_pool(build_pool, |pool| async move {
            let pool = migrated(pool).await.unwrap();
            let a = instance(&pool, SECRET).await.unwrap();
            let b = instance(&pool, SECRET).await.unwrap();
            let ann = owner("ann");
            let one = a
                .keep(&ann, &scopes(&["private"]), "one")
                .await
                .unwrap()
                .unwrap();
            a.keep(&ann, &scopes(&["private"]), "two").await.unwrap();
            a.keep(&owner("bob"), &scopes(&["private"]), "bob's")
                .await
                .unwrap();
            assert!(b
                .forget(&ann, super::super::parse_id(&one.id).unwrap())
                .await
                .unwrap());
            assert_eq!(a.items(&ann).await.unwrap().len(), 1);
            assert_eq!(b.forget_all(&ann).await.unwrap(), 1);
            assert!(a.items(&ann).await.unwrap().is_empty());
            assert_eq!(
                count(&pool, "data_keys").await,
                1,
                "ann's key is gone, bob's stays"
            );
            let again = a
                .keep(&ann, &scopes(&["private"]), "three")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                b.items(&ann).await.unwrap(),
                vec![again],
                "a new key after the shred"
            );
            assert_eq!(b.erase_identity("bob").await.unwrap(), 1);
            assert_eq!(count(&pool, "data_keys").await, 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_keep_past_the_cap_is_refused() {
        with_test_pool(build_pool, |pool| async move {
            let pool = migrated(pool).await.unwrap();
            let memory = instance(&pool, SECRET).await.unwrap();
            let ann = owner("ann");
            memory
                .keep(&ann, &scopes(&["private"]), "first")
                .await
                .unwrap()
                .unwrap();
            pool.get()
                .await
                .unwrap()
                .execute(
                    "INSERT INTO items \
                     (item_id, key_id, identity_id, agent_id, seal, nonce, ciphertext) \
                     SELECT gen_random_uuid(), key_id, identity_id, agent_id, seal, nonce, \
                     ciphertext FROM items, generate_series(2, $1)",
                    &[&i32::try_from(SEALED_MAX).unwrap()],
                )
                .await
                .unwrap();
            assert_eq!(
                memory
                    .keep(&ann, &scopes(&["private"]), "one more")
                    .await
                    .unwrap(),
                None
            );
            assert!(memory
                .keep(&owner("bob"), &scopes(&["private"]), "bob's")
                .await
                .unwrap()
                .is_some());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rotation_keeps_seals_readable_and_retirement_never_strands_them() {
        with_test_pool(build_pool, |pool| async move {
            let pool = migrated(pool).await.unwrap();
            let old = instance(&pool, SECRET).await.unwrap();
            let ann = owner("ann");
            old.keep(&ann, &scopes(&["bank"]), "kept before the rotation")
                .await
                .unwrap();
            assert!(
                instance(&pool, "a new passphrase").await.is_none(),
                "never a second root"
            );
            assert_eq!(count(&pool, "root_wraps").await, 1);

            keys::rotate(&pool, SECRET, "a new passphrase")
                .await
                .unwrap();
            keys::rotate(&pool, SECRET, "a new passphrase")
                .await
                .unwrap();
            assert_eq!(
                count(&pool, "root_wraps").await,
                2,
                "rotating twice wraps once"
            );
            let new = instance(&pool, "a new passphrase").await.unwrap();
            assert_eq!(
                new.items(&ann).await.unwrap()[0].content,
                "kept before the rotation"
            );
            assert!(
                instance(&pool, SECRET).await.is_some(),
                "the old key works until retired"
            );

            assert!(keys::retire(&pool, "a third passphrase").await.is_err());
            assert!(keys::rotate(&pool, "a third passphrase", "a fourth")
                .await
                .is_err());
            assert_eq!(keys::retire(&pool, "a new passphrase").await.unwrap(), 1);
            assert!(instance(&pool, SECRET).await.is_none());
            let retired = Arc::new(instance(&pool, "a new passphrase").await.unwrap());
            assert_eq!(retired.items(&ann).await.unwrap().len(), 1);
        })
        .await;
    }
}
