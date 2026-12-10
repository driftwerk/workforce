//! Pasted-secret markers shared between hub replicas (DW-864).
//!
//! The secret cache ([`crate::secret_cache`]) is read inline at every text
//! boundary, so its reads stay in process memory. With several hub
//! instances, a turn that follows a paste may land on another one; this
//! module copies the cache's writes there:
//!
//!  * every capture (and every re-share a lookup makes past half the TTL)
//!    is sealed and put into a JetStream KV bucket held in NATS memory,
//!    expiring with the marker TTL;
//!  * every forget and purge deletes its key;
//!  * each replica watches the bucket, last value per key first, so one
//!    that boots mid-conversation (a rolling deploy) gets the live
//!    markers too, and applies what the others wrote to its own map.
//!
//! The record (cleartext, label, preview and source) is sealed with
//! AES-256-GCM under a subkey of the vault master key, bound to its KV key
//! so a sealed record can't be replayed under another session. Nothing
//! here ever logs a value.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use uuid::Uuid;
use workforce_common::secret::Secret;
use workforce_common::secret_marker::{MarkerId, SecretSource};
use workforce_crypto::{derive_subkey, MasterKey, Sealed, Zeroizing};

use crate::secret_cache::InMemorySecretCache;

/// The KV bucket the markers are shared through.
const BUCKET: &str = "workforce_secret_markers";

/// The subkey's domain label: never reused for anything else.
const SEAL_INFO: &[u8] = b"workforce/secret-markers/v1";

/// One cache record as the other replicas are told of it.
pub struct SharedRecord<'a> {
    /// The key it is stored under: a session key, or a channel scope for a
    /// named secret.
    pub scope: &'a str,
    pub id: &'a MarkerId,
    pub label: &'a str,
    pub preview: &'a str,
    pub source: &'a SecretSource,
    pub secret: &'a str,
}

/// Where the cache tells the other replicas of its writes. Called inline
/// from the cache's synchronous methods, so it must not block.
pub trait MarkerShare: Send + Sync {
    fn put(&self, record: &SharedRecord<'_>);
    fn delete(&self, scope: &str, id: &MarkerId);
}

/// A scope as it appears in a KV key: session keys carry `:`, which KV
/// keys refuse, and need not be readable there.
pub(crate) fn scope_hash(scope: &str) -> String {
    hex::encode(Sha256::digest(scope.as_bytes()))
}

/// The KV key of `id` in `scope`. Marker ids are `[a-z0-9_]`, all valid
/// in a KV key.
fn kv_key(scope: &str, id: &MarkerId) -> String {
    format!("{}.{}", scope_hash(scope), id.as_str())
}

#[derive(Serialize)]
struct WireOut<'a> {
    origin: Uuid,
    scope: &'a str,
    id: &'a MarkerId,
    label: &'a str,
    preview: &'a str,
    source: &'a SecretSource,
    secret: &'a str,
}

#[derive(Deserialize)]
struct WireIn {
    origin: Uuid,
    scope: String,
    id: MarkerId,
    label: String,
    preview: String,
    source: SecretSource,
    secret: String,
}

/// Seals records for the bucket and opens them, under a subkey of the
/// vault master key every replica shares.
pub struct MarkerSeal(MasterKey);

impl MarkerSeal {
    pub fn from_vault_key(vault_key: &str) -> Self {
        Self(MasterKey::from_bytes(&derive_subkey(
            vault_key.as_bytes(),
            SEAL_INFO,
        )))
    }

    /// `record`, sent by `origin`, as its KV key and sealed bytes.
    fn seal(&self, origin: Uuid, record: &SharedRecord<'_>) -> Option<(String, Vec<u8>)> {
        let key = kv_key(record.scope, record.id);
        let plain = Zeroizing::new(
            serde_json::to_vec(&WireOut {
                origin,
                scope: record.scope,
                id: record.id,
                label: record.label,
                preview: record.preview,
                source: record.source,
                secret: record.secret,
            })
            .ok()?,
        );
        match self.0.seal(key.as_bytes(), &plain) {
            Ok(sealed) => Some((key, sealed.to_bytes())),
            Err(_) => {
                warn!(target: "sentinel.audit", "sealing a secret marker for the other replicas failed");
                None
            }
        }
    }

    /// The record sealed under `key`, when it opens and names that key.
    fn open(&self, key: &str, bytes: &[u8]) -> Option<WireIn> {
        let sealed = Sealed::from_bytes(bytes).ok()?;
        let plain = self.0.open(key.as_bytes(), &sealed).ok()?;
        let wire: WireIn = serde_json::from_slice(&plain).ok()?;
        (kv_key(&wire.scope, &wire.id) == key).then_some(wire)
    }
}

/// What one replica hears from the bucket.
pub(crate) enum Heard<'a> {
    Put {
        bytes: &'a [u8],
        age: Duration,
    },
    /// A delete made at the given wall-clock time.
    Delete(std::time::SystemTime),
}

/// Applies what `key` heard to `cache`, unless `me` sent it.
pub(crate) fn receive(
    cache: &InMemorySecretCache,
    seal: &MarkerSeal,
    me: Uuid,
    key: &str,
    heard: Heard<'_>,
) {
    match heard {
        Heard::Put { bytes, age } => {
            let Some(wire) = seal.open(key, bytes) else {
                warn!(
                    target: "sentinel.audit",
                    "a shared secret marker would not open: is the vault key the same on every replica?"
                );
                return;
            };
            if wire.origin == me {
                return;
            }
            cache.apply_shared(
                &wire.scope,
                wire.id,
                Secret::new(wire.secret),
                wire.label,
                wire.preview,
                wire.source,
                age,
            );
        }
        Heard::Delete(at) => {
            if let Some((hash, id)) = key.split_once('.') {
                cache.apply_shared_delete(hash, id, at);
            }
        }
    }
}

enum Write {
    Put(String, Vec<u8>),
    Delete(String),
}

/// The bucket as a [`MarkerShare`]: writes go out in order on one task.
struct KvShare {
    me: Uuid,
    seal: Arc<MarkerSeal>,
    writes: mpsc::UnboundedSender<Write>,
}

impl MarkerShare for KvShare {
    fn put(&self, record: &SharedRecord<'_>) {
        if let Some((key, bytes)) = self.seal.seal(self.me, record) {
            let _ = self.writes.send(Write::Put(key, bytes));
        }
    }

    fn delete(&self, scope: &str, id: &MarkerId) {
        let _ = self.writes.send(Write::Delete(kv_key(scope, id)));
    }
}

/// Opens the bucket, creating it held in NATS memory with the cache's TTL
/// as its age limit. Creation fails when it exists with another config;
/// the existing one is opened as it is then.
async fn bucket(
    jetstream: &async_nats::jetstream::Context,
    ttl: Duration,
) -> eyre::Result<async_nats::jetstream::kv::Store> {
    let created = jetstream
        .create_key_value(async_nats::jetstream::kv::Config {
            bucket: BUCKET.to_string(),
            history: 1,
            max_age: ttl,
            storage: async_nats::jetstream::stream::StorageType::Memory,
            ..Default::default()
        })
        .await;
    match created {
        Ok(store) => Ok(store),
        Err(create) => jetstream
            .get_key_value(BUCKET)
            .await
            .map_err(|e| eyre::eyre!("secret marker bucket: {create}; {e}")),
    }
}

/// Shares `cache` with the hub's other replicas through JetStream, sealed
/// under `vault_key`. Returns once the bucket is open; the writer and the
/// watcher run on from there.
pub async fn share_over_nats(
    cache: Arc<InMemorySecretCache>,
    jetstream: async_nats::jetstream::Context,
    vault_key: &str,
) -> eyre::Result<()> {
    let store = bucket(&jetstream, cache.ttl()).await?;
    let seal = Arc::new(MarkerSeal::from_vault_key(vault_key));
    let me = Uuid::new_v4();
    let (writes, mut queued) = mpsc::unbounded_channel::<Write>();

    let writer = store.clone();
    tokio::spawn(async move {
        while let Some(write) = queued.recv().await {
            let done = match write {
                Write::Put(key, bytes) => writer
                    .put(&key, bytes.into())
                    .await
                    .map(|_| ())
                    .err()
                    .map(|e| e.to_string()),
                Write::Delete(key) => writer.delete(&key).await.err().map(|e| e.to_string()),
            };
            if let Some(error) = done {
                warn!(target: "sentinel.audit", %error, "sharing a secret marker with the other replicas failed");
            }
        }
    });

    cache.connect(Arc::new(KvShare {
        me,
        seal: Arc::clone(&seal),
        writes,
    }));

    tokio::spawn(async move {
        loop {
            match store.watch_with_history(">").await {
                Ok(mut entries) => {
                    while let Some(entry) = entries.next().await {
                        let Ok(entry) = entry else { continue };
                        let heard = match entry.operation {
                            async_nats::jetstream::kv::Operation::Put => {
                                let age =
                                    chrono::Utc::now().timestamp() - entry.created.unix_timestamp();
                                Heard::Put {
                                    bytes: &entry.value,
                                    age: Duration::from_secs(age.max(0) as u64),
                                }
                            }
                            _ => Heard::Delete(
                                std::time::UNIX_EPOCH
                                    + Duration::from_secs(
                                        entry.created.unix_timestamp().max(0) as u64
                                    )
                                    + Duration::from_nanos(u64::from(entry.created.nanosecond())),
                            ),
                        };
                        receive(&cache, &seal, me, &entry.key, heard);
                    }
                    debug!("secret marker watch ended; watching again");
                }
                Err(error) => {
                    warn!(%error, "watching the shared secret markers failed");
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });

    info!("Secret markers shared with the hub's other replicas");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Weak;

    use parking_lot::Mutex;
    use workforce_common::secret_marker::SecretCache;

    use super::*;
    use crate::secret_cache::CacheConfig;

    /// Two or more replicas sharing one bucket, delivered at once and in
    /// order: each write sealed by its sender and opened by every other
    /// replica, as the watch delivers it.
    #[derive(Default)]
    struct Fleet {
        /// Each replica, with the seal it opens records with.
        members: Mutex<Vec<(Uuid, Arc<MarkerSeal>, Weak<InMemorySecretCache>)>>,
        /// Every sealed record put on the wire.
        wire: Mutex<Vec<Vec<u8>>>,
    }

    struct Member {
        me: Uuid,
        fleet: Arc<Fleet>,
        seal: Arc<MarkerSeal>,
    }

    impl Member {
        fn deliver(&self, key: &str, bytes: Option<Vec<u8>>) {
            let members = self.fleet.members.lock().clone();
            // The sender's own echo is a no-op in production, where it
            // arrives later; delivered inline it would retake its lock.
            for (id, seal, cache) in members.into_iter().filter(|(id, _, _)| *id != self.me) {
                let Some(cache) = cache.upgrade() else {
                    continue;
                };
                let heard = match &bytes {
                    Some(bytes) => Heard::Put {
                        bytes,
                        age: Duration::ZERO,
                    },
                    None => Heard::Delete(std::time::SystemTime::now()),
                };
                receive(&cache, &seal, id, key, heard);
            }
        }
    }

    impl MarkerShare for Member {
        fn put(&self, record: &SharedRecord<'_>) {
            let (key, bytes) = self.seal.seal(self.me, record).expect("sealed");
            self.fleet.wire.lock().push(bytes.clone());
            self.deliver(&key, Some(bytes));
        }

        fn delete(&self, scope: &str, id: &MarkerId) {
            self.deliver(&kv_key(scope, id), None);
        }
    }

    impl Fleet {
        fn replica(self: &Arc<Self>, vault_key: &str) -> Arc<InMemorySecretCache> {
            let cache = Arc::new(InMemorySecretCache::new(CacheConfig::default()));
            let me = Uuid::new_v4();
            let seal = Arc::new(MarkerSeal::from_vault_key(vault_key));
            cache.connect(Arc::new(Member {
                me,
                fleet: Arc::clone(self),
                seal: Arc::clone(&seal),
            }));
            self.members.lock().push((me, seal, Arc::downgrade(&cache)));
            cache
        }
    }

    const SESSION: &str = "slack:T1:C1:1700000000.000100";
    const PASTED: &str = "sk-ant-pasted-on-one-replica-1234567890";

    fn source() -> SecretSource {
        SecretSource::Slack {
            workspace_id: "T1".into(),
            channel: "C1".into(),
            message_ts: "1700000000.000100".into(),
            user: "U1".into(),
        }
    }

    #[test]
    fn a_paste_on_one_replica_resolves_and_redacts_on_the_other() {
        let fleet = Arc::new(Fleet::default());
        let (here, there) = (fleet.replica("vault-key"), fleet.replica("vault-key"));

        let id = here.capture(SESSION, Secret::new(PASTED.into()), "KEY", source());

        let (secret, consumed) = there
            .lookup(SESSION, &id)
            .expect("resolved on the other replica");
        assert_eq!(secret.expose_secret(), PASTED);
        assert_eq!(consumed.label, "KEY");
        assert_eq!(consumed.source, source());
        let redacted = there.redact_known(SESSION, &format!("the key is {PASTED}"));
        assert!(!redacted.contains(PASTED), "{redacted}");
    }

    #[test]
    fn a_named_secret_set_on_one_replica_is_listed_and_resolved_from_a_thread_on_the_other() {
        let fleet = Arc::new(Fleet::default());
        let (here, there) = (fleet.replica("vault-key"), fleet.replica("vault-key"));
        let name = MarkerId::named("portal_pw").unwrap();

        here.capture_named(
            "slack:T1:C1:slash",
            &name,
            Secret::new("hunter2-but-longer".into()),
            source(),
        );

        assert_eq!(there.list_named(SESSION), vec!["portal_pw".to_string()]);
        let (secret, _) = there
            .lookup(SESSION, &name)
            .expect("resolved from a thread");
        assert_eq!(secret.expose_secret(), "hunter2-but-longer");
    }

    #[test]
    fn a_forget_or_purge_on_one_replica_drops_the_marker_on_the_other() {
        let fleet = Arc::new(Fleet::default());
        let (here, there) = (fleet.replica("vault-key"), fleet.replica("vault-key"));
        let forgotten = here.capture(SESSION, Secret::new(PASTED.into()), "A", source());
        let purged = here.capture("web:desk:1", Secret::new(PASTED.into()), "B", source());

        there.forget(SESSION, &forgotten);
        here.purge_session("web:desk:1");

        assert!(here.lookup(SESSION, &forgotten).is_none());
        assert!(there.lookup(SESSION, &forgotten).is_none());
        assert!(there.lookup("web:desk:1", &purged).is_none());
    }

    #[test]
    fn a_delete_older_than_the_record_leaves_it_be() {
        let fleet = Arc::new(Fleet::default());
        let here = fleet.replica("vault-key");
        let before = std::time::SystemTime::now() - Duration::from_secs(1);
        let id = here.capture(SESSION, Secret::new(PASTED.into()), "KEY", source());
        let seal = MarkerSeal::from_vault_key("vault-key");

        receive(
            &here,
            &seal,
            Uuid::new_v4(),
            &kv_key(SESSION, &id),
            Heard::Delete(before),
        );

        assert!(
            here.lookup(SESSION, &id).is_some(),
            "a late echo dropped a fresh paste"
        );
    }

    #[test]
    fn the_wire_carries_no_cleartext_and_opens_only_under_the_same_vault_key() {
        let fleet = Arc::new(Fleet::default());
        let here = fleet.replica("vault-key");
        let stranger = fleet.replica("another-key");

        let id = here.capture(SESSION, Secret::new(PASTED.into()), "KEY", source());

        for bytes in fleet.wire.lock().iter() {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains(PASTED) && !text.contains("sk-ant"), "{text}");
            assert!(!text.contains(SESSION));
        }
        assert!(stranger.lookup(SESSION, &id).is_none());
    }

    #[test]
    fn a_sealed_record_does_not_open_under_another_key() {
        let seal = MarkerSeal::from_vault_key("vault-key");
        let id = MarkerId::named("portal_pw").unwrap();
        let record = SharedRecord {
            scope: SESSION,
            id: &id,
            label: "KEY",
            preview: "***",
            source: &source(),
            secret: PASTED,
        };
        let (key, bytes) = seal.seal(Uuid::new_v4(), &record).unwrap();
        assert!(seal.open(&key, &bytes).is_some());
        let other = kv_key("slack:T1:C2", &id);
        assert!(
            seal.open(&other, &bytes).is_none(),
            "replayed under another session"
        );
    }

    #[test]
    fn a_record_older_than_the_ttl_is_not_kept() {
        let cache = Arc::new(InMemorySecretCache::new(CacheConfig::default()));
        let seal = MarkerSeal::from_vault_key("vault-key");
        let id = MarkerId::named("portal_pw").unwrap();
        let record = SharedRecord {
            scope: SESSION,
            id: &id,
            label: "KEY",
            preview: "***",
            source: &source(),
            secret: PASTED,
        };
        let (key, bytes) = seal.seal(Uuid::new_v4(), &record).unwrap();
        receive(
            &cache,
            &seal,
            Uuid::new_v4(),
            &key,
            Heard::Put {
                bytes: &bytes,
                age: cache.ttl() + Duration::from_secs(1),
            },
        );
        assert!(cache.lookup(SESSION, &id).is_none());
    }

    /// Two replicas sharing through a real NATS server:
    /// `WORKFORCE_TEST_NATS_URL=nats://localhost:4222` (JetStream on).
    #[tokio::test]
    async fn a_paste_crosses_replicas_through_nats() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let replica = || async {
            let cache = Arc::new(InMemorySecretCache::new(CacheConfig::default()));
            let js = async_nats::jetstream::new(async_nats::connect(&url).await.unwrap());
            share_over_nats(Arc::clone(&cache), js, "vault-key")
                .await
                .unwrap();
            cache
        };
        let here = replica().await;
        let there = replica().await;
        let session = format!("web:test:{}", Uuid::new_v4());

        let id = here.capture(&session, Secret::new(PASTED.into()), "KEY", source());
        let mut found = None;
        for _ in 0..50 {
            found = there.lookup(&session, &id);
            if found.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(found.expect("crossed").0.expose_secret(), PASTED);

        here.forget(&session, &id);
        for _ in 0..50 {
            if there.lookup(&session, &id).is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the forget did not cross");
    }
}
