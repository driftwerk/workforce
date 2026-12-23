//! Sealed memory (DW-965): what an agent keeps sealed to a sensitive scope
//! ([`workforce_common::seal`]) for one person, recalled only where every
//! scope of its seal may be read ([`crate::personal_access::seal_refusal`]).
//!
//! It is never a [`workforce_memory::store::MemoryStore`] memory, so nothing
//! that reads memory (search, embeddings, consolidation, the vellev mirror
//! and shadow, overview, timeline, MCP serving) ever sees it. Each item is
//! sealed (AES-256-GCM, a fresh nonce each) under a data key of its own
//! person and agent, bound to its key, owner, id and seal; data keys are
//! wrapped by the hub's root key ([`keys`]), which the vault's master key
//! wraps. Deleting all a person sealed with an agent deletes their data key.
//!
//! The hub opens the Postgres store at startup and [`install`]s it; a hub
//! without Postgres or a vault master key keeps nothing sealed.

#[cfg(feature = "postgres")]
pub mod keys;
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "postgres")]
pub mod routes;
pub mod turn;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, SubsecRound, Utc};
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;
use workforce_common::seal::Scopes;
use workforce_crypto::{Dek, MasterKey, Sealed};

/// What a hub that keeps sealed memory, and serves Desk's list of it, says
/// on its link.
pub const FEATURE: &str = "desk.sealed";

/// The most items one person keeps sealed with one agent.
pub const SEALED_MAX: usize = 2000;

/// What a sealed item's id starts with, telling it from a memory's.
pub const ID_PREFIX: &str = "sealed-";

static INSTALLED: OnceLock<Arc<SealedMemory>> = OnceLock::new();

/// This process's sealed memory, once the hub installed it.
pub fn installed() -> Option<Arc<SealedMemory>> {
    INSTALLED.get().cloned()
}

/// Opens the hub's sealed memory and makes it this process's: on Postgres,
/// under the vault master key. Without either, or when this vault key opens
/// no root, nothing is kept sealed on this hub. When it can't be opened
/// just now (Postgres unreachable), it is tried again in the background,
/// so no instance keeps nothing while another keeps it.
pub async fn install(config: &workforce_common::settings::WorkforceConfig) {
    #[cfg(feature = "postgres")]
    if !opened(config).await {
        let config = config.clone();
        tokio::spawn(async move {
            let mut wait = std::time::Duration::from_secs(5);
            loop {
                tokio::time::sleep(wait).await;
                if opened(&config).await {
                    return;
                }
                wait = (wait * 2).min(std::time::Duration::from_secs(300));
            }
        });
    }
    #[cfg(not(feature = "postgres"))]
    let _ = config;
}

/// Whether opening sealed memory came to an end: installed, or not kept on
/// this hub. False when it failed and is worth trying again.
#[cfg(feature = "postgres")]
async fn opened(config: &workforce_common::settings::WorkforceConfig) -> bool {
    match postgres::open(config).await {
        Ok(Some(sealed)) => {
            if INSTALLED.set(Arc::new(sealed)).is_err() {
                tracing::warn!("Sealed memory was installed twice; the first is kept");
            }
            true
        }
        Ok(None) => true,
        Err(e) => {
            tracing::error!(
                error = %format!("{e:#}"),
                "Sealed memory can't be opened yet: nothing is kept sealed on this hub until it is"
            );
            false
        }
    }
}

/// Whose sealed items they are: one person's, with one agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Owner {
    pub identity: String,
    pub agent: String,
}

/// A data key as stored: wrapped by the root key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedKey {
    pub key_id: Uuid,
    pub nonce: Vec<u8>,
    pub wrapped: Vec<u8>,
}

/// A sealed item as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedRow {
    pub id: Uuid,
    pub key_id: Uuid,
    pub seal: Scopes,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub kept_at: DateTime<Utc>,
}

/// What an insert came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inserted {
    Kept,
    /// The owner already keeps [`SEALED_MAX`] items.
    Full,
    /// The row's data key was deleted meanwhile (everything forgotten).
    KeyGone,
}

/// Where sealed rows are kept. Nothing here sees a key or a plaintext.
#[async_trait]
pub trait SealedRows: Send + Sync {
    /// `owner`'s data key: the one stored, else `fresh`, stored now.
    async fn data_key(&self, owner: &Owner, fresh: &WrappedKey) -> Result<WrappedKey>;
    async fn insert(&self, owner: &Owner, row: &SealedRow) -> Result<Inserted>;
    /// `owner`'s data key and rows, newest first; no key, no rows.
    async fn rows(&self, owner: &Owner) -> Result<Option<(WrappedKey, Vec<SealedRow>)>>;
    async fn delete(&self, owner: &Owner, id: Uuid) -> Result<bool>;
    /// Deletes `owner`'s data key and so every row: how many rows went.
    async fn shred(&self, owner: &Owner) -> Result<usize>;
    /// [`Self::shred`] for every agent `identity` sealed anything with.
    async fn shred_identity(&self, identity: &str) -> Result<usize>;
    /// How many items each person keeps with `agent`.
    async fn identity_counts(&self, agent: &str) -> Result<BTreeMap<String, usize>>;
}

/// A sealed item, opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SealedItem {
    pub id: String,
    pub content: String,
    pub scopes: Scopes,
    pub kept_at: DateTime<Utc>,
}

/// The id `id` names, when it is a sealed item's.
pub fn parse_id(id: &str) -> Option<Uuid> {
    id.strip_prefix(ID_PREFIX)?.parse().ok()
}

fn item_id(id: Uuid) -> String {
    format!("{ID_PREFIX}{id}")
}

/// Sealed memory over `rows`, under the hub's root key.
pub struct SealedMemory {
    rows: Arc<dyn SealedRows>,
    root: MasterKey,
}

impl SealedMemory {
    pub fn new(rows: Arc<dyn SealedRows>, root: MasterKey) -> Self {
        Self { rows, root }
    }

    /// Keeps `content` for `owner`, sealed to `seal`; `None` when they
    /// keep [`SEALED_MAX`] already.
    pub async fn keep(
        &self,
        owner: &Owner,
        seal: &Scopes,
        content: &str,
    ) -> Result<Option<SealedItem>> {
        self.keep_at(owner, seal, content, Utc::now().trunc_subsecs(6))
            .await
    }

    async fn keep_at(
        &self,
        owner: &Owner,
        seal: &Scopes,
        content: &str,
        kept_at: DateTime<Utc>,
    ) -> Result<Option<SealedItem>> {
        for _ in 0..2 {
            let dek = self.data_key(owner).await?;
            let row = seal_row(&dek, owner, seal, content, kept_at)?;
            match self.rows.insert(owner, &row).await? {
                Inserted::Kept => {
                    return Ok(Some(SealedItem {
                        id: item_id(row.id),
                        content: content.to_string(),
                        scopes: row.seal,
                        kept_at: row.kept_at,
                    }))
                }
                Inserted::Full => return Ok(None),
                Inserted::KeyGone => continue,
            }
        }
        eyre::bail!("the sealed item's data key was deleted twice while it was kept")
    }

    /// Every item `owner` keeps that opens, newest first. One that doesn't
    /// (moved, resealed or tampered with in the database) is passed over.
    pub async fn items(&self, owner: &Owner) -> Result<Vec<SealedItem>> {
        let Some((wrapped, rows)) = self.rows.rows(owner).await? else {
            return Ok(Vec::new());
        };
        let dek = self.unwrap(&wrapped)?;
        Ok(rows
            .into_iter()
            .filter_map(|row| match open_row(&dek, owner, &row) {
                Ok(item) => Some(item),
                Err(e) => {
                    tracing::warn!(item = %row.id, error = %e, "A sealed item doesn't open; passed over");
                    None
                }
            })
            .collect())
    }

    pub async fn forget(&self, owner: &Owner, id: Uuid) -> Result<bool> {
        self.rows.delete(owner, id).await
    }

    /// Forgets everything `owner` keeps, their data key with it.
    pub async fn forget_all(&self, owner: &Owner) -> Result<usize> {
        self.rows.shred(owner).await
    }

    /// Forgets everything `identity` sealed with any agent.
    pub async fn erase_identity(&self, identity: &str) -> Result<usize> {
        self.rows.shred_identity(identity).await
    }

    /// How many items each person keeps with `agent`.
    pub async fn identity_counts(&self, agent: &str) -> Result<BTreeMap<String, usize>> {
        self.rows.identity_counts(agent).await
    }

    /// Moves everything `from` keeps to `into` (one person's two names,
    /// merged), each item sealed afresh under `into`'s key and only then
    /// forgotten under `from`'s, so a merge stopped part way (`into` full)
    /// leaves nothing twice and picks up where it stopped: how many moved.
    pub async fn reassign(&self, from: &Owner, into: &Owner) -> Result<usize> {
        let items = self.items(from).await?;
        for item in &items {
            if self
                .keep_at(into, &item.scopes, &item.content, item.kept_at)
                .await?
                .is_none()
            {
                eyre::bail!(
                    "{} keeps as much sealed as one may: the rest stays under {}",
                    into.identity,
                    from.identity
                );
            }
            if let Some(id) = parse_id(&item.id) {
                self.rows.delete(from, id).await?;
            }
        }
        self.rows.shred(from).await?;
        Ok(items.len())
    }

    async fn data_key(&self, owner: &Owner) -> Result<Dek> {
        let fresh = Dek::generate()?;
        let Sealed { nonce, ciphertext } = self.root.wrap_dek(&fresh)?;
        let stored = self
            .rows
            .data_key(
                owner,
                &WrappedKey {
                    key_id: fresh.id(),
                    nonce: nonce.to_vec(),
                    wrapped: ciphertext,
                },
            )
            .await?;
        match stored.key_id == fresh.id() {
            true => Ok(fresh),
            false => self.unwrap(&stored),
        }
    }

    fn unwrap(&self, key: &WrappedKey) -> Result<Dek> {
        let sealed = Sealed::from_parts(&key.nonce, &key.wrapped)?;
        Ok(self.root.unwrap_dek(key.key_id, &sealed)?)
    }
}

fn seal_row(
    dek: &Dek,
    owner: &Owner,
    seal: &Scopes,
    content: &str,
    kept_at: DateTime<Utc>,
) -> Result<SealedRow> {
    let id = Uuid::new_v4();
    let Sealed { nonce, ciphertext } =
        dek.seal(&aad(dek.id(), owner, id, seal, kept_at), content.as_bytes())?;
    Ok(SealedRow {
        id,
        key_id: dek.id(),
        seal: seal.clone(),
        nonce: nonce.to_vec(),
        ciphertext,
        kept_at,
    })
}

fn open_row(dek: &Dek, owner: &Owner, row: &SealedRow) -> Result<SealedItem> {
    eyre::ensure!(row.key_id == dek.id(), "sealed under another data key");
    let sealed = Sealed::from_parts(&row.nonce, &row.ciphertext)?;
    let plain = dek.open(
        &aad(row.key_id, owner, row.id, &row.seal, row.kept_at),
        &sealed,
    )?;
    Ok(SealedItem {
        id: item_id(row.id),
        content: String::from_utf8(plain.to_vec())?,
        scopes: row.seal.clone(),
        kept_at: row.kept_at,
    })
}

/// What an item's seal is bound to: its data key, owner, id, seal and when
/// it was kept, each length-framed, so a row moved, resealed or redated in
/// the database never opens.
fn aad(key_id: Uuid, owner: &Owner, id: Uuid, seal: &Scopes, kept_at: DateTime<Utc>) -> Vec<u8> {
    let seal = seal
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(",");
    [
        b"wfsm1".as_slice(),
        key_id.as_bytes(),
        &framed(&owner.identity),
        &framed(&owner.agent),
        id.as_bytes(),
        &framed(&seal),
        &kept_at.timestamp_micros().to_be_bytes(),
    ]
    .concat()
}

fn framed(s: &str) -> Vec<u8> {
    let len = u32::try_from(s.len()).unwrap_or(u32::MAX).to_be_bytes();
    [len.as_slice(), s.as_bytes()].concat()
}

/// The `max` of `items` that best match `query`: those sharing the most of
/// its words, ties to the newest; with a blank query, the newest. Short
/// words and common ones say nothing of what is asked, so they match
/// nothing: a recall about something else never brings a sealed item into
/// the turn.
pub fn rank(items: Vec<SealedItem>, query: &str, max: usize) -> Vec<SealedItem> {
    if query.trim().is_empty() {
        return items.into_iter().take(max).collect();
    }
    let words = words_of(query);
    let mut scored: Vec<(usize, SealedItem)> = items
        .into_iter()
        .map(|item| {
            let have = words_of(&item.content);
            (words.intersection(&have).count(), item)
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|(a, x), (b, y)| b.cmp(a).then(y.kept_at.cmp(&x.kept_at)));
    scored.into_iter().take(max).map(|(_, item)| item).collect()
}

/// Words no recall is about.
const COMMON: &[&str] = &[
    "about", "after", "all", "and", "any", "are", "been", "but", "can", "could", "did", "does",
    "for", "from", "had", "has", "have", "her", "him", "his", "how", "into", "its", "just", "keep",
    "kept", "know", "more", "not", "now", "our", "out", "she", "should", "some", "than", "that",
    "the", "their", "them", "then", "there", "they", "this", "was", "were", "what", "when",
    "where", "which", "who", "why", "will", "with", "would", "you", "your",
];

fn words_of(text: &str) -> std::collections::BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 2)
        .map(str::to_lowercase)
        .filter(|w| !COMMON.contains(&w.as_str()))
        .collect()
}

#[cfg(test)]
pub(crate) mod memory_rows {
    use std::collections::HashMap;

    use parking_lot::Mutex;

    use super::*;

    /// Rows in this process's memory, as Postgres keeps them: what tests of
    /// the tools and routes stand on.
    #[derive(Default)]
    pub(crate) struct MemoryRows {
        keys: Mutex<HashMap<Owner, WrappedKey>>,
        pub(crate) rows: Mutex<Vec<(Owner, SealedRow)>>,
    }

    #[async_trait]
    impl SealedRows for MemoryRows {
        async fn data_key(&self, owner: &Owner, fresh: &WrappedKey) -> Result<WrappedKey> {
            Ok(self
                .keys
                .lock()
                .entry(owner.clone())
                .or_insert_with(|| fresh.clone())
                .clone())
        }

        async fn insert(&self, owner: &Owner, row: &SealedRow) -> Result<Inserted> {
            let keyed = self
                .keys
                .lock()
                .get(owner)
                .is_some_and(|k| k.key_id == row.key_id);
            let mut rows = self.rows.lock();
            Ok(match keyed {
                false => Inserted::KeyGone,
                true if rows.iter().filter(|(o, _)| o == owner).count() >= SEALED_MAX => {
                    Inserted::Full
                }
                true => {
                    rows.push((owner.clone(), row.clone()));
                    Inserted::Kept
                }
            })
        }

        async fn rows(&self, owner: &Owner) -> Result<Option<(WrappedKey, Vec<SealedRow>)>> {
            let Some(key) = self.keys.lock().get(owner).cloned() else {
                return Ok(None);
            };
            let mut rows: Vec<SealedRow> = self
                .rows
                .lock()
                .iter()
                .filter(|(o, _)| o == owner)
                .map(|(_, r)| r.clone())
                .collect();
            rows.sort_by(|a, b| b.kept_at.cmp(&a.kept_at));
            Ok(Some((key, rows)))
        }

        async fn delete(&self, owner: &Owner, id: Uuid) -> Result<bool> {
            let mut rows = self.rows.lock();
            let before = rows.len();
            rows.retain(|(o, r)| !(o == owner && r.id == id));
            Ok(rows.len() < before)
        }

        async fn shred(&self, owner: &Owner) -> Result<usize> {
            self.keys.lock().remove(owner);
            let mut rows = self.rows.lock();
            let before = rows.len();
            rows.retain(|(o, _)| o != owner);
            Ok(before - rows.len())
        }

        async fn shred_identity(&self, identity: &str) -> Result<usize> {
            self.keys.lock().retain(|o, _| o.identity != identity);
            let mut rows = self.rows.lock();
            let before = rows.len();
            rows.retain(|(o, _)| o.identity != identity);
            Ok(before - rows.len())
        }

        async fn identity_counts(&self, agent: &str) -> Result<BTreeMap<String, usize>> {
            Ok(self
                .rows
                .lock()
                .iter()
                .filter(|(o, _)| o.agent == agent)
                .fold(BTreeMap::new(), |mut counts, (o, _)| {
                    *counts.entry(o.identity.clone()).or_default() += 1;
                    counts
                }))
        }
    }

    /// Sealed memory over fresh rows in memory, and the rows.
    pub(crate) fn sealed() -> (Arc<SealedMemory>, Arc<MemoryRows>) {
        let rows = Arc::new(MemoryRows::default());
        let root = MasterKey::from_bytes(&[7u8; workforce_crypto::KEY_LEN]);
        (
            Arc::new(SealedMemory::new(
                Arc::clone(&rows) as Arc<dyn SealedRows>,
                root,
            )),
            rows,
        )
    }
}

#[cfg(test)]
mod leaks_tests;

#[cfg(test)]
mod tests {
    use super::memory_rows::sealed;
    use super::*;

    fn owner(identity: &str, agent: &str) -> Owner {
        Owner {
            identity: identity.into(),
            agent: agent.into(),
        }
    }

    fn scopes(names: &[&str]) -> Scopes {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[tokio::test]
    async fn an_item_is_kept_opened_and_its_rows_hold_no_plaintext() {
        let (memory, rows) = sealed();
        let ann = owner("ann", "robin");
        let kept = memory
            .keep(&ann, &scopes(&["bank"]), "rent is due on the 3rd")
            .await
            .unwrap()
            .unwrap();
        assert!(kept.id.starts_with(ID_PREFIX));
        assert_eq!(memory.items(&ann).await.unwrap(), vec![kept]);
        let stored = rows.rows.lock();
        let (_, row) = &stored[0];
        assert!(
            !row.ciphertext.windows(4).any(|w| w == b"rent"),
            "no plaintext at rest"
        );
        assert_eq!(row.nonce.len(), workforce_crypto::NONCE_LEN);
    }

    #[tokio::test]
    async fn each_person_and_agent_sees_only_their_own() {
        let (memory, _) = sealed();
        memory
            .keep(&owner("ann", "robin"), &scopes(&["private"]), "ann's")
            .await
            .unwrap();
        assert!(memory
            .items(&owner("bob", "robin"))
            .await
            .unwrap()
            .is_empty());
        assert!(memory.items(&owner("ann", "lex")).await.unwrap().is_empty());
        assert_eq!(memory.items(&owner("ann", "robin")).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_row_moved_or_resealed_does_not_open() {
        let (memory, rows) = sealed();
        let ann = owner("ann", "robin");
        memory
            .keep(&ann, &scopes(&["bank"]), "balance is low")
            .await
            .unwrap();
        memory
            .keep(&ann, &scopes(&["private"]), "seeing a doctor")
            .await
            .unwrap();
        rows.rows.lock()[0].1.seal = scopes(&["private"]);
        let left = memory.items(&ann).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].content, "seeing a doctor");

        let bob = owner("bob", "robin");
        memory
            .keep(&bob, &scopes(&["private"]), "bob's")
            .await
            .unwrap();
        let moved = rows.rows.lock()[1].1.clone();
        rows.rows.lock().push((bob.clone(), moved));
        assert_eq!(
            memory.items(&bob).await.unwrap().len(),
            1,
            "ann's row under bob's name doesn't open"
        );
    }

    #[tokio::test]
    async fn forget_deletes_one_and_forget_all_shreds_the_key() {
        let (memory, rows) = sealed();
        let ann = owner("ann", "robin");
        let one = memory
            .keep(&ann, &scopes(&["private"]), "one")
            .await
            .unwrap()
            .unwrap();
        memory
            .keep(&ann, &scopes(&["private"]), "two")
            .await
            .unwrap();
        memory
            .keep(&owner("ann", "lex"), &scopes(&["private"]), "lex's")
            .await
            .unwrap();
        assert!(memory
            .forget(&ann, parse_id(&one.id).unwrap())
            .await
            .unwrap());
        assert!(!memory
            .forget(&owner("bob", "robin"), parse_id(&one.id).unwrap())
            .await
            .unwrap());
        assert_eq!(memory.items(&ann).await.unwrap().len(), 1);
        assert_eq!(memory.forget_all(&ann).await.unwrap(), 1);
        assert!(
            rows.rows(&ann).await.unwrap().is_none(),
            "the data key went too"
        );
        assert_eq!(memory.items(&owner("ann", "lex")).await.unwrap().len(), 1);
        assert_eq!(memory.erase_identity("ann").await.unwrap(), 1);
        assert!(memory.items(&owner("ann", "lex")).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_merge_moves_every_item_sealed_afresh_and_counts_follow() {
        let (memory, _) = sealed();
        let (old, new) = (owner("ann-slack", "robin"), owner("ann", "robin"));
        let kept = memory
            .keep(&old, &scopes(&["bank"]), "overdrawn")
            .await
            .unwrap()
            .unwrap();
        memory
            .keep(&new, &scopes(&["private"]), "dentist")
            .await
            .unwrap();
        assert_eq!(
            memory.identity_counts("robin").await.unwrap(),
            BTreeMap::from([("ann".to_string(), 1), ("ann-slack".to_string(), 1)])
        );
        assert_eq!(memory.reassign(&old, &new).await.unwrap(), 1);
        let moved = memory.items(&new).await.unwrap();
        assert_eq!(moved.len(), 2);
        assert!(moved.iter().any(|i| i.content == "overdrawn"
            && i.scopes == kept.scopes
            && i.kept_at == kept.kept_at));
        assert!(memory.items(&old).await.unwrap().is_empty());
        assert_eq!(memory.identity_counts("robin").await.unwrap().len(), 1);
    }

    #[test]
    fn ranking_prefers_the_most_words_shared_then_the_newest() {
        let at = |s: i64| DateTime::<Utc>::from_timestamp(s, 0).unwrap();
        let item = |content: &str, s: i64| SealedItem {
            id: item_id(Uuid::new_v4()),
            content: content.into(),
            scopes: scopes(&["private"]),
            kept_at: at(s),
        };
        let items = vec![
            item("Rent goes out on the 3rd", 3),
            item("The rent account is NatWest", 2),
            item("Dentist on Friday", 1),
        ];
        let found: Vec<String> = rank(items.clone(), "which account pays the rent?", 5)
            .into_iter()
            .map(|i| i.content)
            .collect();
        assert_eq!(
            found,
            ["The rent account is NatWest", "Rent goes out on the 3rd"]
        );
        assert_eq!(rank(items.clone(), " ", 2).len(), 2);
        assert!(rank(items.clone(), "holiday", 5).is_empty());
        assert!(
            rank(items, "what's on the go for us?", 5).is_empty(),
            "short and common words match nothing"
        );
    }

    #[test]
    fn only_a_sealed_id_parses() {
        let id = Uuid::new_v4();
        assert_eq!(parse_id(&item_id(id)), Some(id));
        assert_eq!(parse_id(&id.to_string()), None);
        assert_eq!(parse_id("sealed-nope"), None);
    }
}
