//! The hub's root key for sealed memory: random, made once, and kept only
//! wrapped, one wrap per vault passphrase that may open it (a key Argon2id
//! derives from the passphrase over the wrap's own salt and cost). So a
//! vault key rotation (`workforce vault rotate-key`) adds a wrap, and its
//! retirement drops the old one, and no sealed item is ever re-encrypted.
//! Every hub instance opens the same root with the same passphrase; the
//! first to start makes it, under a lock every instance takes.

use deadpool_postgres::GenericClient;
use eyre::{bail, Result};
use rand::RngCore;
use uuid::Uuid;
use workforce_crypto::{KdfParams, MasterKey, Sealed, Zeroizing, KEY_LEN};
use workforce_postgres::PostgresPool;

const ROOT_AAD: &[u8] = b"workforce-sealed-memory/root/v1";

/// Taken by whoever reads or changes the wraps, so one root is ever made.
const LOCK: &str = "SELECT pg_advisory_xact_lock(hashtext('sealed_memory.root'))";

/// One wrap of the root key, as stored.
struct Wrap {
    wrap_id: Uuid,
    salt: Vec<u8>,
    params: KdfParams,
    sealed: Sealed,
}

impl Wrap {
    fn from_row(row: &tokio_postgres::Row) -> Result<Self> {
        let cost =
            |column: &str| -> Result<u32> { Ok(u32::try_from(row.try_get::<_, i32>(column)?)?) };
        Ok(Self {
            wrap_id: row.try_get("wrap_id")?,
            salt: row.try_get("salt")?,
            params: KdfParams {
                m_kib: cost("m_kib")?,
                t: cost("t_cost")?,
                p: cost("p_cost")?,
            },
            sealed: Sealed::from_parts(
                &row.try_get::<_, Vec<u8>>("nonce")?,
                &row.try_get::<_, Vec<u8>>("wrapped")?,
            )?,
        })
    }
}

/// The key `passphrase` derives over `salt` at `params`, off the runtime's
/// threads.
async fn kek(passphrase: &str, salt: Vec<u8>, params: KdfParams) -> Result<MasterKey> {
    let passphrase = Zeroizing::new(passphrase.to_string());
    Ok(
        tokio::task::spawn_blocking(move || MasterKey::derive(&passphrase, &salt, params))
            .await??,
    )
}

/// The root key `wrap` holds, when `passphrase` opens it.
async fn open_wrap(passphrase: &str, wrap: &Wrap) -> Result<Option<Zeroizing<[u8; KEY_LEN]>>> {
    if !wrap.params.usable() {
        return Ok(None);
    }
    let kek = kek(passphrase, wrap.salt.clone(), wrap.params).await?;
    Ok(kek.open(ROOT_AAD, &wrap.sealed).ok().and_then(|raw| {
        let key: [u8; KEY_LEN] = raw.as_slice().try_into().ok()?;
        Some(Zeroizing::new(key))
    }))
}

async fn wraps(client: &impl GenericClient) -> Result<Vec<Wrap>> {
    client
        .query(
            "SELECT wrap_id, salt, m_kib, t_cost, p_cost, nonce, wrapped FROM root_wraps \
             ORDER BY created_at",
            &[],
        )
        .await?
        .iter()
        .map(Wrap::from_row)
        .collect()
}

/// Stores `root` wrapped under the key `passphrase` derives over a fresh salt.
async fn insert_wrap(
    client: &impl GenericClient,
    passphrase: &str,
    root: &[u8; KEY_LEN],
) -> Result<()> {
    let params = KdfParams::default();
    let salt = workforce_crypto::generate_salt()?.to_vec();
    let Sealed { nonce, ciphertext } = kek(passphrase, salt.clone(), params)
        .await?
        .seal(ROOT_AAD, root)?;
    let cost = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    client
        .execute(
            "INSERT INTO root_wraps (wrap_id, salt, m_kib, t_cost, p_cost, nonce, wrapped) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &Uuid::new_v4(),
                &salt,
                &cost(params.m_kib),
                &cost(params.t),
                &cost(params.p),
                &nonce.as_slice(),
                &ciphertext,
            ],
        )
        .await?;
    Ok(())
}

/// The first wrap of `wraps` that `passphrase` opens, and its root.
async fn opened<'a>(
    passphrase: &str,
    wraps: &'a [Wrap],
) -> Result<Option<(&'a Wrap, Zeroizing<[u8; KEY_LEN]>)>> {
    for wrap in wraps {
        if let Some(root) = open_wrap(passphrase, wrap).await? {
            return Ok(Some((wrap, root)));
        }
    }
    Ok(None)
}

/// The root key `passphrase` opens, made now when there is none yet;
/// `None` when there is one this passphrase doesn't open (the vault key
/// changed without `rotate-key`), which is never replaced. A root is never
/// made while data keys another wrapped are stored: it would open none.
pub async fn open_root(pool: &PostgresPool, passphrase: &str) -> Result<Option<MasterKey>> {
    let mut client = pool.get().await?;
    let tx = client.transaction().await?;
    tx.execute(LOCK, &[]).await?;
    let stored = wraps(&tx).await?;
    let root = match stored.is_empty() {
        true => {
            let orphaned: bool = tx
                .query_one("SELECT EXISTS (SELECT 1 FROM data_keys)", &[])
                .await?
                .get(0);
            if orphaned {
                bail!("sealed memory's data keys are stored but its root key's wraps are gone");
            }
            let mut root = Zeroizing::new([0u8; KEY_LEN]);
            rand::rngs::OsRng.try_fill_bytes(root.as_mut())?;
            insert_wrap(&tx, passphrase, &root).await?;
            Some(root)
        }
        false => opened(passphrase, &stored).await?.map(|(_, root)| root),
    };
    tx.commit().await?;
    Ok(root.map(|root| MasterKey::from_bytes(&root)))
}

/// Lets `new` open the root key `current` opens too: a wrap of it under
/// `new`, unless `new` opens it already.
pub async fn rotate(pool: &PostgresPool, current: &str, new: &str) -> Result<()> {
    let mut client = pool.get().await?;
    let tx = client.transaction().await?;
    tx.execute(LOCK, &[]).await?;
    let stored = wraps(&tx).await?;
    if stored.is_empty() {
        return Ok(());
    }
    let Some((_, root)) = opened(current, &stored).await? else {
        bail!("the configured vault key doesn't open sealed memory's root key");
    };
    if opened(new, &stored).await?.is_none() {
        insert_wrap(&tx, new, &root).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Drops every wrap `current` doesn't open: how many went. Refuses when it
/// opens none, which would leave the root, and every sealed item, closed.
pub async fn retire(pool: &PostgresPool, current: &str) -> Result<usize> {
    let mut client = pool.get().await?;
    let tx = client.transaction().await?;
    tx.execute(LOCK, &[]).await?;
    let stored = wraps(&tx).await?;
    if stored.is_empty() {
        return Ok(0);
    }
    let mut foreign = Vec::new();
    let mut kept = 0;
    for wrap in &stored {
        match open_wrap(current, wrap).await? {
            Some(_) => kept += 1,
            None => foreign.push(wrap.wrap_id),
        }
    }
    if kept == 0 {
        bail!("the configured vault key doesn't open sealed memory's root key: no wrap retired");
    }
    let gone = tx
        .execute(
            "DELETE FROM root_wraps WHERE wrap_id = ANY($1)",
            &[&foreign],
        )
        .await?;
    tx.commit().await?;
    Ok(usize::try_from(gone)?)
}
