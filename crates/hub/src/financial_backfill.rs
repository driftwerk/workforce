//! The backfill for bank and financial details older paths kept in plain
//! text. What is stored now is masked or sealed as it is written; this
//! finds what was written before and moves it to sealed memory or masks
//! it, then reports what it changed.
//!
//! It runs once a boot on the leader (one instance of a fleet at a time),
//! per agent for its memories and notes, and once for the floor and
//! Desk's shared places; on demand, an administrator runs it on the leader
//! too. One run at a time in the process: runs queue. Every step is
//! idempotent: masked text matches no detector, a masked copy's id is
//! named by the memory it replaces, and what is sealed already is not
//! sealed again, so a run cut short by a change of leader is finished by
//! the next. Sessions are swept by the scheduled scrub
//! ([`crate::session_redaction`]), which starts again from the first
//! session for this.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use eyre::Result;
use serde::Serialize;
use workforce_common::financial;
use workforce_core::types::AgentId;
use workforce_memory::store::MemoryStore;
use workforce_memory::types::{Memory, MemoryFilter, MemoryId};

use crate::hub_core::leader_gate::LeaderGate;
use crate::sealed::{Owner, SealedMemory};

/// Held by the run under way: runs in one process queue.
static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Memories one agent's backfill looks through at most.
const MEMORIES_MOST: usize = 10_000;

/// What a backfill changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BackfillReport {
    /// Memories moved to sealed memory, their plain copy purged.
    pub memories_sealed: usize,
    /// Memories kept again masked, their plain copy purged.
    pub memories_masked: usize,
    /// Notes files rewritten masked.
    pub notes_masked: usize,
    /// Floor rows (turns, gists, paragraphs) rewritten masked.
    pub floor_rows_masked: usize,
    /// Desk's shared places' rows rewritten masked.
    pub desk_rows_masked: usize,
}

impl BackfillReport {
    pub fn merged(self, other: Self) -> Self {
        Self {
            memories_sealed: self.memories_sealed + other.memories_sealed,
            memories_masked: self.memories_masked + other.memories_masked,
            notes_masked: self.notes_masked + other.notes_masked,
            floor_rows_masked: self.floor_rows_masked + other.floor_rows_masked,
            desk_rows_masked: self.desk_rows_masked + other.desk_rows_masked,
        }
    }

    fn changed(&self) -> bool {
        *self != Self::default()
    }
}

/// Starts `agent`'s backfill once the boot settles, on the leader only;
/// the first agent's also backfills the floor and Desk's shared places.
pub fn spawn(
    memory: Arc<dyn MemoryStore>,
    agent: AgentId,
    workspace: PathBuf,
    gate: Arc<LeaderGate>,
) {
    static SHARED: OnceLock<()> = OnceLock::new();
    tokio::spawn(async move {
        if !gate.wait_boot_singleton().await {
            return;
        }
        let shared = match SHARED.set(()) {
            Ok(()) => shared().await,
            Err(()) => Ok(BackfillReport::default()),
        };
        let sealed = crate::sealed::installed();
        let own = run(&*memory, sealed.as_deref(), &agent, &workspace).await;
        match (own, shared) {
            (Ok(own), Ok(shared)) => logged(&agent, own.merged(shared)),
            (Err(e), _) | (_, Err(e)) => tracing::warn!(
                target: "sentinel.audit",
                agent = %agent,
                error = %format!("{e:#}"),
                "bank detail backfill failed; the next boot tries again"
            ),
        }
    });
}

fn logged(agent: &AgentId, report: BackfillReport) {
    if report.changed() {
        tracing::info!(
            target: "sentinel.audit",
            agent = %agent,
            memories_sealed = report.memories_sealed,
            memories_masked = report.memories_masked,
            notes_masked = report.notes_masked,
            floor_rows_masked = report.floor_rows_masked,
            desk_rows_masked = report.desk_rows_masked,
            "bank details kept in plain text were sealed or masked"
        );
    }
}

/// `agent`'s backfill: its memories and its notes files.
pub async fn run(
    memory: &dyn MemoryStore,
    sealed: Option<&SealedMemory>,
    agent: &AgentId,
    workspace: &Path,
) -> Result<BackfillReport> {
    let _running = RUNNING.lock().await;
    let (memories_sealed, memories_masked) = memories(memory, sealed, agent).await?;
    let notes = workspace.to_path_buf();
    let notes_masked = tokio::task::spawn_blocking(move || notes_files(&notes)).await??;
    Ok(BackfillReport {
        memories_sealed,
        memories_masked,
        notes_masked,
        ..BackfillReport::default()
    })
}

/// The floor's and Desk's shared places' backfill, where they are open.
pub async fn shared() -> Result<BackfillReport> {
    let _running = RUNNING.lock().await;
    let floor_rows_masked = match crate::floor::installed() {
        Some(floor) => floor.store.mask_stored().await?,
        None => not_open("floor"),
    };
    let desk_rows_masked = match crate::desk_driver::desk() {
        Some(desk) => desk.store().mask_stored().await?,
        None => not_open("desk"),
    };
    Ok(BackfillReport {
        floor_rows_masked,
        desk_rows_masked,
        ..BackfillReport::default()
    })
}

/// Says `store` isn't open, so the next run backfills it: none masked.
fn not_open(store: &str) -> usize {
    tracing::info!(
        target: "sentinel.audit",
        store,
        "bank detail backfill passed over a store that isn't open on this instance"
    );
    0
}

/// How a plain memory holding an identifier is put right.
enum Fix {
    Sealed,
    Masked,
}

/// Moves `agent`'s memories that hold an identifier: a person's to their
/// sealed memory, sealed private; any other (or where nothing is kept
/// sealed) kept again masked. The plain copy is purged only after its
/// replacement is kept, so a crash in between leaves it twice, never lost.
async fn memories(
    memory: &dyn MemoryStore,
    sealed: Option<&SealedMemory>,
    agent: &AgentId,
) -> Result<(usize, usize)> {
    let found: Vec<Memory> = memory
        .list(MemoryFilter {
            owner: Some(agent.clone()),
            system_unscoped: true,
            include_polluted: true,
            limit: Some(MEMORIES_MOST),
            ..MemoryFilter::default()
        })
        .await?
        .into_iter()
        .filter(|m| {
            financial::contains(&m.content) || m.tags.iter().any(|t| financial::contains(t))
        })
        .collect();
    let mut kept: HashMap<Owner, HashSet<String>> = HashMap::new();
    let mut counts = (0, 0);
    for plain in found {
        let fix = match (sealed, plain.identity_id.as_deref()) {
            (Some(sealed), Some(identity)) => {
                let owner = Owner {
                    identity: identity.to_string(),
                    agent: agent.as_str().to_string(),
                };
                seal(sealed, owner, &plain.content, &mut kept).await?
            }
            _ => None,
        };
        let fix = match fix {
            Some(fix) => fix,
            None => {
                let copy = masked(&plain);
                if memory.get(&copy.id).await?.is_none() {
                    memory.remember(copy).await?;
                }
                Fix::Masked
            }
        };
        memory
            .purge_memories(std::slice::from_ref(&plain.id))
            .await?;
        match fix {
            Fix::Sealed => counts.0 += 1,
            Fix::Masked => counts.1 += 1,
        }
    }
    Ok(counts)
}

/// Keeps `content` sealed private for `owner`, unless it is kept sealed
/// already (a run cut short after sealing): `None` when they keep all they
/// may.
async fn seal(
    sealed: &SealedMemory,
    owner: Owner,
    content: &str,
    kept: &mut HashMap<Owner, HashSet<String>>,
) -> Result<Option<Fix>> {
    if !kept.contains_key(&owner) {
        let contents = sealed
            .items(&owner)
            .await?
            .into_iter()
            .map(|item| item.content)
            .collect();
        kept.insert(owner.clone(), contents);
    }
    let contents = kept.entry(owner.clone()).or_default();
    if contents.contains(content) {
        return Ok(Some(Fix::Sealed));
    }
    let private = [workforce_common::seal::PRIVATE.to_string()].into();
    Ok(sealed.keep(&owner, &private, content).await?.map(|_| {
        contents.insert(content.to_string());
        Fix::Sealed
    }))
}

/// `plain` as a new memory, its identifiers masked, its id named by
/// `plain`'s so every run makes the same one.
fn masked(plain: &Memory) -> Memory {
    Memory {
        id: MemoryId(
            uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_OID,
                format!("masked:{}", plain.id.0).as_bytes(),
            )
            .to_string(),
        ),
        content: financial::masked_text(&plain.content),
        tags: plain
            .tags
            .iter()
            .map(|t| financial::masked_text(t))
            .collect(),
        ..plain.clone()
    }
}

/// Rewrites masked the notes files under `workspace` that hold an
/// identifier (its `MEMORY.md`, and everything under `memory/` and
/// `users/`): how many it rewrote.
fn notes_files(workspace: &Path) -> Result<usize> {
    let files = std::iter::once(workspace.join("MEMORY.md"))
        .chain(walk(&workspace.join("memory")))
        .chain(walk(&workspace.join("users")))
        .filter(|path| path.extension().is_some_and(|e| e == "md"));
    files.into_iter().try_fold(0, |rewritten, path| {
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Ok(rewritten);
        };
        match financial::mask(&text) {
            std::borrow::Cow::Owned(masked) => {
                let temp = path.with_extension("md.masking");
                std::fs::write(&temp, masked)?;
                std::fs::rename(&temp, &path)?;
                Ok(rewritten + 1)
            }
            std::borrow::Cow::Borrowed(_) => Ok(rewritten),
        }
    })
}

/// Every file under `dir`, however deep.
fn walk(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .flat_map(|e| match e.path().is_dir() {
                    true => walk(&e.path()),
                    false => vec![e.path()],
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_memory::in_memory::InMemoryStore;
    use workforce_memory::types::MemoryLayer;

    const IBAN: &str = "GB82 WEST 1234 5698 7654 32";

    async fn kept(store: &InMemoryStore, content: String, identity: Option<&str>) {
        let mut memory = Memory::new(content, MemoryLayer::Episodic, AgentId::new("kat"));
        memory.identity_id = identity.map(str::to_string);
        store.remember(memory).await.unwrap();
    }

    async fn contents(store: &InMemoryStore) -> Vec<String> {
        store
            .list(MemoryFilter {
                owner: Some(AgentId::new("kat")),
                system_unscoped: true,
                ..MemoryFilter::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.content)
            .collect()
    }

    #[tokio::test]
    async fn a_person_s_memory_is_sealed_and_the_plain_copy_purged() {
        let store = InMemoryStore::new();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        kept(&store, format!("pay rent to {IBAN}"), Some("sam")).await;
        kept(&store, "rent is due on the 1st".into(), Some("sam")).await;
        let dir = tempfile::tempdir().unwrap();
        let report = run(&store, Some(&sealed), &AgentId::new("kat"), dir.path())
            .await
            .unwrap();
        assert_eq!((report.memories_sealed, report.memories_masked), (1, 0));
        assert_eq!(contents(&store).await, ["rent is due on the 1st"]);
        let owner = Owner {
            identity: "sam".into(),
            agent: "kat".into(),
        };
        let items = sealed.items(&owner).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].content, format!("pay rent to {IBAN}"));
        assert!(items[0].scopes.contains(workforce_common::seal::PRIVATE));
        let again = run(&store, Some(&sealed), &AgentId::new("kat"), dir.path())
            .await
            .unwrap();
        assert_eq!(again, BackfillReport::default());
    }

    #[tokio::test]
    async fn a_memory_that_can_t_be_sealed_is_kept_masked() {
        let store = InMemoryStore::new();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        kept(&store, format!("supplier account {IBAN}"), None).await;
        let dir = tempfile::tempdir().unwrap();
        let report = run(&store, Some(&sealed), &AgentId::new("kat"), dir.path())
            .await
            .unwrap();
        assert_eq!((report.memories_sealed, report.memories_masked), (0, 1));
        assert_eq!(contents(&store).await, ["supplier account •••• 5432"]);
    }

    #[tokio::test]
    async fn an_item_sealed_before_a_crash_is_not_sealed_twice() {
        let store = InMemoryStore::new();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        let owner = Owner {
            identity: "sam".into(),
            agent: "kat".into(),
        };
        let content = format!("pay rent to {IBAN}");
        let private = [workforce_common::seal::PRIVATE.to_string()].into();
        sealed.keep(&owner, &private, &content).await.unwrap();
        kept(&store, content, Some("sam")).await;
        let dir = tempfile::tempdir().unwrap();
        let report = run(&store, Some(&sealed), &AgentId::new("kat"), dir.path())
            .await
            .unwrap();
        assert_eq!(report.memories_sealed, 1);
        assert_eq!(sealed.items(&owner).await.unwrap().len(), 1);
        assert!(contents(&store).await.is_empty());
    }

    #[tokio::test]
    async fn a_masked_copy_kept_before_a_crash_is_not_kept_twice() {
        let store = InMemoryStore::new();
        kept(&store, format!("supplier account {IBAN}"), None).await;
        let plain = store
            .list(MemoryFilter::system_unscoped())
            .await
            .unwrap()
            .remove(0);
        store.remember(masked(&plain)).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let report = run(&store, None, &AgentId::new("kat"), dir.path())
            .await
            .unwrap();
        assert_eq!(report.memories_masked, 1);
        assert_eq!(contents(&store).await, ["supplier account •••• 5432"]);
    }

    #[tokio::test]
    async fn notes_files_are_rewritten_masked_once() {
        let dir = tempfile::tempdir().unwrap();
        let daily = dir.path().join("memory").join("2026-12-01.md");
        std::fs::create_dir_all(daily.parent().unwrap()).unwrap();
        std::fs::write(&daily, format!("Paid {IBAN}\n")).unwrap();
        std::fs::write(dir.path().join("MEMORY.md"), "Nothing private\n").unwrap();
        let store = InMemoryStore::new();
        let report = run(&store, None, &AgentId::new("kat"), dir.path())
            .await
            .unwrap();
        assert_eq!(report.notes_masked, 1);
        assert_eq!(std::fs::read_to_string(&daily).unwrap(), "Paid •••• 5432\n");
        let again = run(&store, None, &AgentId::new("kat"), dir.path())
            .await
            .unwrap();
        assert_eq!(again.notes_masked, 0);
    }
}
