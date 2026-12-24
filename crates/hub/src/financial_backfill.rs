//! The backfill for bank and financial details older paths kept in plain
//! text. What is stored now is masked or sealed as it is written; this
//! finds what was written before and moves it into the person's sealed
//! memory, then reports what it changed and what it had to leave.
//!
//! Nothing a person kept is ever lost: a memory or a notes file is changed
//! only after every identifier the change removes is sealed, with the words
//! around it, to the person it belongs to. One that belongs to no one (an
//! agent's own notes, a memory kept for no person), or that can't be sealed
//! here, is left as it is and counted. The floor's and Desk's shared places'
//! rows are copies shown to others, masked in place.
//!
//! It runs once a boot on the leader (one instance of a fleet at a time),
//! per agent for its memories and notes, and once for the floor and
//! Desk's shared places; on demand, an administrator runs it on the leader
//! too. One run at a time in the process: runs queue. Every step is
//! idempotent: masked text matches no detector and what is sealed already
//! is not sealed again, so a run cut short by a change of leader is
//! finished by the next. Sessions are swept by the scheduled scrub
//! ([`crate::session_redaction`]), which starts again from the first
//! session for this.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use eyre::Result;
use serde::Serialize;
use workforce_common::financial;
use workforce_core::types::AgentId;
use workforce_memory::store::MemoryStore;
use workforce_memory::types::MemoryFilter;

use crate::hub_core::leader_gate::LeaderGate;
use crate::sealed::{Owner, SealedMemory};

/// Held by the run under way: runs in one process queue.
static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A person's memories one backfill looks through at most.
const MEMORIES_MOST: usize = 10_000;

/// What a backfill changed, and what it had to leave.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BackfillReport {
    /// Memories moved to their person's sealed memory, their plain copy
    /// purged, or their tags masked once sealed.
    pub memories_sealed: usize,
    /// A person's memories left as they are: nothing is kept sealed here,
    /// or the person keeps as much sealed as one may.
    pub memories_left: usize,
    /// Notes files rewritten masked once what they held was sealed.
    pub notes_sealed: usize,
    /// Notes files left as they are: they belong to no one, or what they
    /// hold couldn't be sealed.
    pub notes_left: usize,
    /// Floor rows (turns, gists, paragraphs) rewritten masked.
    pub floor_rows_masked: usize,
    /// Desk's shared places' rows rewritten masked.
    pub desk_rows_masked: usize,
}

impl BackfillReport {
    pub fn merged(self, other: Self) -> Self {
        Self {
            memories_sealed: self.memories_sealed + other.memories_sealed,
            memories_left: self.memories_left + other.memories_left,
            notes_sealed: self.notes_sealed + other.notes_sealed,
            notes_left: self.notes_left + other.notes_left,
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
            memories_left = report.memories_left,
            notes_sealed = report.notes_sealed,
            notes_left = report.notes_left,
            floor_rows_masked = report.floor_rows_masked,
            desk_rows_masked = report.desk_rows_masked,
            "bank details kept in plain text were sealed or masked"
        );
    }
}

/// `agent`'s backfill: its people's memories and notes files.
pub async fn run(
    memory: &dyn MemoryStore,
    sealed: Option<&SealedMemory>,
    agent: &AgentId,
    workspace: &Path,
) -> Result<BackfillReport> {
    let _running = RUNNING.lock().await;
    let mut sealer = Sealer {
        sealed,
        agent,
        kept: HashMap::new(),
    };
    let (memories_sealed, memories_left) = memories(memory, &mut sealer).await?;
    let (notes_sealed, notes_left) = notes(workspace, &mut sealer).await?;
    Ok(BackfillReport {
        memories_sealed,
        memories_left,
        notes_sealed,
        notes_left,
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

/// Seals to a person what an agent kept of theirs, each content once: what
/// they keep sealed already is read once a person, and not kept again.
struct Sealer<'a> {
    sealed: Option<&'a SealedMemory>,
    agent: &'a AgentId,
    kept: HashMap<String, HashSet<String>>,
}

impl Sealer<'_> {
    /// Keeps `content` sealed private to `identity`, unless it is kept so
    /// already: whether it is now sealed (not when nothing is kept sealed
    /// here, or they keep all they may).
    async fn seal(&mut self, identity: &str, content: &str) -> Result<bool> {
        let Some(sealed) = self.sealed else {
            return Ok(false);
        };
        let owner = Owner {
            identity: identity.to_string(),
            agent: self.agent.as_str().to_string(),
        };
        if !self.kept.contains_key(identity) {
            let contents = sealed
                .items(&owner)
                .await?
                .into_iter()
                .map(|item| item.content)
                .collect();
            self.kept.insert(identity.to_string(), contents);
        }
        let contents = self.kept.entry(identity.to_string()).or_default();
        if contents.contains(content) {
            return Ok(true);
        }
        let private = [workforce_common::seal::PRIVATE.to_string()].into();
        let kept = sealed.keep(&owner, &private, content).await?.is_some();
        if kept {
            contents.insert(content.to_string());
        }
        Ok(kept)
    }

    /// Seals every one of `contents` to `identity`: whether all are sealed.
    async fn seal_all(&mut self, identity: &str, contents: &[String]) -> Result<bool> {
        for content in contents {
            if !self.seal(identity, content).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Moves each person's memories that hold an identifier into their sealed
/// memory: what one says is sealed with each of its tags that holds an
/// identifier, as one item; then its plain copy is purged, or, when its tags
/// alone hold one, those are masked. Nothing is changed before it is sealed,
/// so a crash in between leaves it twice, never lost. Memories kept for no
/// person are left: they are no one's to seal. How many it sealed, and how
/// many it left.
async fn memories(memory: &dyn MemoryStore, sealer: &mut Sealer<'_>) -> Result<(usize, usize)> {
    let agent = sealer.agent.clone();
    let mut counts = (0, 0);
    for identity in memory.identities(&agent).await? {
        let listed = memory
            .list(MemoryFilter {
                owner: Some(agent.clone()),
                identity_id: Some(identity.clone()),
                include_polluted: true,
                limit: Some(MEMORIES_MOST),
                ..MemoryFilter::default()
            })
            .await?;
        if listed.len() >= MEMORIES_MOST {
            tracing::warn!(
                target: "sentinel.audit",
                agent = %agent,
                looked_through = listed.len(),
                "bank detail backfill looked through as many of a person's memories as one list holds; those past them were not"
            );
        }
        for plain in listed {
            let in_content = financial::contains(&plain.content);
            let tags: Vec<&str> = plain
                .tags
                .iter()
                .map(String::as_str)
                .filter(|t| financial::contains(t))
                .collect();
            if !in_content && tags.is_empty() {
                continue;
            }
            let whole = std::iter::once(plain.content.as_str())
                .chain(tags)
                .collect::<Vec<_>>()
                .join("\n");
            let sealed = sealer.seal(&identity, &whole).await?;
            match (sealed, in_content) {
                (false, _) => {}
                (true, true) => {
                    memory
                        .purge_memories(std::slice::from_ref(&plain.id))
                        .await?;
                }
                (true, false) => {
                    let masked = plain
                        .tags
                        .iter()
                        .map(|t| financial::masked_text(t))
                        .collect();
                    memory.update_tags(&plain.id, masked).await?;
                }
            }
            match sealed {
                true => counts.0 += 1,
                false => counts.1 += 1,
            }
        }
    }
    Ok(counts)
}

/// Seals what the notes files under `workspace` hold, each passage masking
/// changes ([`passages`]) to the person the file is theirs
/// (`memory/users/<id>/…`, `users/<id>.md`), then rewrites the file masked.
/// A file that is no one's (`MEMORY.md`, the agent's shared `memory/`), or
/// whose passages couldn't be told or sealed, is left. How many it sealed,
/// and how many it left.
async fn notes(workspace: &Path, sealer: &mut Sealer<'_>) -> Result<(usize, usize)> {
    let root = workspace.to_path_buf();
    let files = tokio::task::spawn_blocking(move || held(&root)).await?;
    let mut counts = (0, 0);
    for (path, text) in files {
        let masked = financial::masked_text(&text);
        let sealed = match (owner_of(workspace, &path), passages(&text, &masked)) {
            (Some(identity), Some(passages)) => {
                sealer.seal_all(&identity, &passages).await?
                    && tokio::task::spawn_blocking(move || rewritten(&path, &text, &masked))
                        .await??
            }
            _ => false,
        };
        match sealed {
            true => counts.0 += 1,
            false => counts.1 += 1,
        }
    }
    Ok(counts)
}

/// The passages of `text` that hold all `masked`, its masked form, takes
/// out: every line masking changed, from the line its label is on. A label
/// and its number may be on two lines, so a passage starts as low as
/// masking it alone still changes its last line as masking the whole text
/// did; a line with no words before an identifier found without a label
/// starts at the words above it. Passages that touch are one, so a sort code
/// stays with the account number under it. `None` when a changed line is in
/// no such passage.
fn passages(text: &str, masked: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let after: Vec<&str> = masked.split('\n').collect();
    if lines.len() != after.len() {
        return None;
    }
    let mut found: Vec<(usize, usize)> = Vec::new();
    for at in (0..lines.len()).filter(|&i| lines[i] != after[i]) {
        let labelled = (0..=at).rev().find(|&from| {
            let alone = lines[from..=at].join("\n");
            financial::mask(&alone).rsplit('\n').next() == Some(after[at])
        })?;
        let mut from = match labelled == at && unnamed(after[at]) {
            true => (0..at)
                .rev()
                .find(|&i| lines[i].contains(char::is_alphabetic))
                .unwrap_or(at),
            false => labelled,
        };
        while let Some((start, _)) = found.pop_if(|(_, to)| *to + 1 >= from) {
            from = from.min(start);
        }
        found.push((from, at));
    }
    Some(
        found
            .into_iter()
            .map(|(from, to)| lines[from..=to].join("\n").trim_end().to_string())
            .collect(),
    )
}

/// Whether `line`, masked, has no words before its first masked identifier.
fn unnamed(line: &str) -> bool {
    line.split_once("••")
        .is_some_and(|(before, _)| !before.contains(char::is_alphabetic))
}

/// The notes files under `workspace` that hold an identifier, with what
/// they say.
fn held(workspace: &Path) -> Vec<(PathBuf, String)> {
    std::iter::once(workspace.join("MEMORY.md"))
        .chain(walk(&workspace.join("memory")))
        .chain(walk(&workspace.join("users")))
        .filter(|path| path.extension().is_some_and(|e| e == "md"))
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            financial::contains(&text).then_some((path, text))
        })
        .collect()
}

/// The person a notes file under `workspace` is theirs: `memory/users/<id>/…`
/// or `users/<id>.md`.
fn owner_of(workspace: &Path, path: &Path) -> Option<String> {
    let parts: Vec<&str> = path
        .strip_prefix(workspace)
        .ok()?
        .components()
        .map(|c| match c {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Option<_>>()?;
    match parts.as_slice() {
        ["memory", "users", identity, _, ..] => Some(identity.to_string()),
        ["users", file] => file.strip_suffix(".md").map(str::to_string),
        _ => None,
    }
}

/// Writes `masked` over `path` if it still says `read`: a line a turn
/// added since is never lost, and the next run seals it. Whether it wrote.
fn rewritten(path: &Path, read: &str, masked: &str) -> Result<bool> {
    let temp = path.with_extension("md.masking");
    std::fs::write(&temp, masked)?;
    match std::fs::read_to_string(path)? == read {
        true => {
            std::fs::rename(&temp, path)?;
            Ok(true)
        }
        false => {
            std::fs::remove_file(&temp)?;
            Ok(false)
        }
    }
}

/// Every file under `dir`, however deep.
pub(crate) fn walk(dir: &Path) -> Vec<PathBuf> {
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
    use workforce_memory::types::{Memory, MemoryLayer};

    const IBAN: &str = "GB82 WEST 1234 5698 7654 32";

    fn sam() -> Owner {
        Owner {
            identity: "sam".into(),
            agent: "robin".into(),
        }
    }

    async fn kept(store: &InMemoryStore, content: String, identity: Option<&str>) {
        let mut memory = Memory::new(content, MemoryLayer::Episodic, AgentId::new("robin"));
        memory.identity_id = identity.map(str::to_string);
        store.remember(memory).await.unwrap();
    }

    async fn contents(store: &InMemoryStore) -> Vec<String> {
        let mut found: Vec<String> = store
            .list(MemoryFilter {
                owner: Some(AgentId::new("robin")),
                system_unscoped: true,
                ..MemoryFilter::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.content)
            .collect();
        found.sort();
        found
    }

    async fn backfilled(
        store: &InMemoryStore,
        sealed: Option<&SealedMemory>,
        dir: &Path,
    ) -> BackfillReport {
        run(store, sealed, &AgentId::new("robin"), dir)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_person_s_memory_is_sealed_and_the_plain_copy_purged() {
        let store = InMemoryStore::new();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        kept(&store, format!("pay rent to {IBAN}"), Some("sam")).await;
        kept(&store, "rent is due on the 1st".into(), Some("sam")).await;
        let dir = tempfile::tempdir().unwrap();
        let report = backfilled(&store, Some(&sealed), dir.path()).await;
        assert_eq!((report.memories_sealed, report.memories_left), (1, 0));
        assert_eq!(contents(&store).await, ["rent is due on the 1st"]);
        let items = sealed.items(&sam()).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].content, format!("pay rent to {IBAN}"));
        assert!(items[0].scopes.contains(workforce_common::seal::PRIVATE));
        let again = backfilled(&store, Some(&sealed), dir.path()).await;
        assert_eq!(again, BackfillReport::default());
    }

    #[tokio::test]
    async fn what_can_t_be_sealed_is_left_whole() {
        let store = InMemoryStore::new();
        kept(&store, format!("supplier account {IBAN}"), None).await;
        kept(&store, format!("pay rent to {IBAN}"), Some("sam")).await;
        let dir = tempfile::tempdir().unwrap();
        let report = backfilled(&store, None, dir.path()).await;
        assert_eq!((report.memories_sealed, report.memories_left), (0, 1));
        assert_eq!(
            contents(&store).await,
            [
                format!("pay rent to {IBAN}"),
                format!("supplier account {IBAN}")
            ]
        );
    }

    #[tokio::test]
    async fn a_memory_with_an_identifier_only_in_its_tags_has_them_sealed_then_masked() {
        let store = InMemoryStore::new();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        let mut memory = Memory::new("rent is due", MemoryLayer::Episodic, AgentId::new("robin"));
        memory.identity_id = Some("sam".into());
        memory.tags = vec![format!("to {IBAN}")];
        store.remember(memory).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let report = backfilled(&store, Some(&sealed), dir.path()).await;
        assert_eq!((report.memories_sealed, report.memories_left), (1, 0));
        let kept = store
            .list(MemoryFilter::system_unscoped())
            .await
            .unwrap()
            .remove(0);
        assert_eq!(kept.content, "rent is due");
        assert_eq!(kept.tags, ["to •••• 5432"]);
        assert_eq!(
            sealed.items(&sam()).await.unwrap()[0].content,
            format!("rent is due\nto {IBAN}")
        );
    }

    #[tokio::test]
    async fn an_item_sealed_before_a_crash_is_not_sealed_twice() {
        let store = InMemoryStore::new();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        let content = format!("pay rent to {IBAN}");
        let private = [workforce_common::seal::PRIVATE.to_string()].into();
        sealed.keep(&sam(), &private, &content).await.unwrap();
        kept(&store, content, Some("sam")).await;
        let dir = tempfile::tempdir().unwrap();
        let report = backfilled(&store, Some(&sealed), dir.path()).await;
        assert_eq!(report.memories_sealed, 1);
        assert_eq!(sealed.items(&sam()).await.unwrap().len(), 1);
        assert!(contents(&store).await.is_empty());
    }

    #[tokio::test]
    async fn a_person_s_notes_are_sealed_then_masked_and_no_one_s_are_left() {
        let dir = tempfile::tempdir().unwrap();
        let theirs = dir.path().join("memory/users/sam/2026-12-01.md");
        std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        std::fs::write(&theirs, format!("Paid {IBAN}\nNothing else\n")).unwrap();
        let profile = dir.path().join("users/sam.md");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, format!("Rent from {IBAN}\n")).unwrap();
        let shared = dir.path().join("MEMORY.md");
        std::fs::write(&shared, format!("Supplier {IBAN}\n")).unwrap();
        let store = InMemoryStore::new();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        let report = backfilled(&store, Some(&sealed), dir.path()).await;
        assert_eq!((report.notes_sealed, report.notes_left), (2, 1));
        assert_eq!(
            std::fs::read_to_string(&theirs).unwrap(),
            "Paid •••• 5432\nNothing else\n"
        );
        assert_eq!(
            std::fs::read_to_string(&profile).unwrap(),
            "Rent from •••• 5432\n"
        );
        assert_eq!(
            std::fs::read_to_string(&shared).unwrap(),
            format!("Supplier {IBAN}\n")
        );
        let mut items: Vec<String> = sealed
            .items(&sam())
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.content)
            .collect();
        items.sort();
        assert_eq!(items, [format!("Paid {IBAN}"), format!("Rent from {IBAN}")]);
        let again = backfilled(&store, Some(&sealed), dir.path()).await;
        assert_eq!((again.notes_sealed, again.notes_left), (0, 1));
    }

    /// What `sam` keeps sealed, sorted.
    async fn sealed_to_sam(sealed: &SealedMemory) -> Vec<String> {
        let mut items: Vec<String> = sealed
            .items(&sam())
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.content)
            .collect();
        items.sort();
        items
    }

    /// One of sam's notes files saying `text`, backfilled: the report, what
    /// the file says after, and what sam keeps sealed.
    async fn noted(text: &str) -> (BackfillReport, String, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory/users/sam/note.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        let report = backfilled(&InMemoryStore::new(), Some(&sealed), dir.path()).await;
        let after = std::fs::read_to_string(&path).unwrap();
        (report, after, sealed_to_sam(&sealed).await)
    }

    #[tokio::test]
    async fn a_number_on_the_line_under_its_label_is_sealed_with_it() {
        for label in [
            "Account number",
            "Acct",
            "a/c",
            "- account no.",
            "Routing number",
            "Account\nnumber",
        ] {
            let (report, after, sealed) =
                noted(&format!("Rent\n{label}\n12345678\nDue monthly\n")).await;
            assert_eq!((report.notes_sealed, report.notes_left), (1, 0), "{label}");
            assert_eq!(after, format!("Rent\n{label}\n•••• 5678\nDue monthly\n"));
            assert_eq!(sealed, [format!("{label}\n12345678")]);
        }
    }

    #[tokio::test]
    async fn every_number_in_a_file_is_sealed_with_its_label() {
        let (report, after, sealed) = noted(&format!(
            "# Accounts\n\nAccount number\n12345678\n\nPaid {IBAN} in May\n\nAcct\n87654321\n\
             a/c 11223344\nSort code 12-34-56, account no. 55667788\n"
        ))
        .await;
        assert_eq!((report.notes_sealed, report.notes_left), (1, 0));
        assert_eq!(
            after,
            "# Accounts\n\nAccount number\n•••• 5678\n\nPaid •••• 5432 in May\n\nAcct\n•••• 4321\n\
             a/c •••• 3344\nSort code ••-••-••, account no. •••• 7788\n"
        );
        assert_eq!(
            sealed,
            [
                "Account number\n12345678".to_string(),
                "Acct\n87654321\na/c 11223344\nSort code 12-34-56, account no. 55667788"
                    .to_string(),
                format!("Paid {IBAN} in May"),
            ]
        );
    }

    #[tokio::test]
    async fn a_label_and_number_split_inside_a_longer_note_are_sealed_alone() {
        let (report, after, sealed) = noted(
            "Met the landlord on 2026-11-02.\nThey said to use the account number\n\
             12345678 from January, and to\ncall 07700 900123 first.\n",
        )
        .await;
        assert_eq!((report.notes_sealed, report.notes_left), (1, 0));
        assert_eq!(
            after,
            "Met the landlord on 2026-11-02.\nThey said to use the account number\n\
             •••• 5678 from January, and to\ncall 07700 900123 first.\n"
        );
        assert_eq!(
            sealed,
            ["They said to use the account number\n12345678 from January, and to"]
        );
    }

    #[tokio::test]
    async fn a_number_found_without_its_label_is_sealed_with_the_words_above_it() {
        let (report, after, sealed) =
            noted(&format!("Savings IBAN:\n\n{IBAN}\n- 4111 1111 1111 1111\n")).await;
        assert_eq!((report.notes_sealed, report.notes_left), (1, 0));
        assert_eq!(after, "Savings IBAN:\n\n•••• 5432\n- •••• 1111\n");
        assert_eq!(
            sealed,
            [format!("Savings IBAN:\n\n{IBAN}\n- 4111 1111 1111 1111")]
        );
    }

    #[tokio::test]
    async fn the_words_above_a_number_are_the_nearest_ones() {
        const CARD: &str = "4111 1111 1111 1111";
        for (text, kept) in [
            (
                format!("Mum's card\n---\n{CARD}\n"),
                format!("Mum's card\n---\n{CARD}"),
            ),
            (
                format!("Mum's card\n01/27\n{CARD}\n"),
                format!("Mum's card\n01/27\n{CARD}"),
            ),
            (
                format!("Mum's card\n1. {CARD}\n"),
                format!("Mum's card\n1. {CARD}"),
            ),
            (
                format!("Errands\n• Mum's card {CARD}\n"),
                format!("• Mum's card {CARD}"),
            ),
        ] {
            assert_eq!(noted(&text).await.2, [kept]);
        }
    }

    #[test]
    fn a_change_no_passage_accounts_for_has_none() {
        assert_eq!(passages("one\ntwo", "one"), None);
        assert_eq!(passages("one\ntwo", "one\n2"), None);
    }

    /// Sealed memory in which sam keeps all but `free` of what one may.
    async fn nearly_full(free: usize) -> Arc<SealedMemory> {
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        let private = [workforce_common::seal::PRIVATE.to_string()].into();
        for n in free..crate::sealed::SEALED_MAX {
            let content = format!("kept {n}");
            sealed.keep(&sam(), &private, &content).await.unwrap();
        }
        sealed
    }

    #[tokio::test]
    async fn a_file_only_part_of_which_can_be_sealed_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users/sam.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "Account number\n12345678\n\nAcct\n87654321\n";
        std::fs::write(&path, text).unwrap();
        let sealed = nearly_full(1).await;
        let report = backfilled(&InMemoryStore::new(), Some(&sealed), dir.path()).await;
        assert_eq!((report.notes_sealed, report.notes_left), (0, 1));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[tokio::test]
    async fn a_file_with_nothing_to_mask_is_untouched() {
        let text = "Account number:\n\nasked for on 2026-12-01\nAWS account no. 123456789012\n";
        let (report, after, sealed) = noted(text).await;
        assert_eq!(report, BackfillReport::default());
        assert_eq!(after, text);
        assert!(sealed.is_empty());
    }

    #[tokio::test]
    async fn a_number_under_its_label_that_can_t_be_sealed_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users/sam.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "Account number\n12345678\n";
        std::fs::write(&path, text).unwrap();
        let report = backfilled(&InMemoryStore::new(), None, dir.path()).await;
        assert_eq!((report.notes_sealed, report.notes_left), (0, 1));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    /// A memory of sam's holding one identifier in what it says and another
    /// in a tag.
    async fn kept_with_a_tag(store: &InMemoryStore) {
        let mut memory = Memory::new(
            format!("pay rent to {IBAN}"),
            MemoryLayer::Episodic,
            AgentId::new("robin"),
        );
        memory.identity_id = Some("sam".into());
        memory.tags = vec!["rent".into(), "from acct 12345678".into()];
        store.remember(memory).await.unwrap();
    }

    #[tokio::test]
    async fn a_memory_s_matching_tags_are_sealed_before_it_is_purged() {
        let store = InMemoryStore::new();
        let (sealed, _) = crate::sealed::memory_rows::sealed();
        kept_with_a_tag(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let report = backfilled(&store, Some(&sealed), dir.path()).await;
        assert_eq!((report.memories_sealed, report.memories_left), (1, 0));
        assert!(contents(&store).await.is_empty());
        assert_eq!(
            sealed_to_sam(&sealed).await,
            [format!("pay rent to {IBAN}\nfrom acct 12345678")]
        );
    }

    #[tokio::test]
    async fn a_memory_with_a_tag_that_can_t_be_sealed_is_not_purged() {
        let store = InMemoryStore::new();
        let sealed = nearly_full(0).await;
        kept_with_a_tag(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let report = backfilled(&store, Some(&sealed), dir.path()).await;
        assert_eq!((report.memories_sealed, report.memories_left), (0, 1));
        let left = store
            .list(MemoryFilter::system_unscoped())
            .await
            .unwrap()
            .remove(0);
        assert_eq!(left.content, format!("pay rent to {IBAN}"));
        assert_eq!(left.tags, ["rent", "from acct 12345678"]);
    }

    #[test]
    fn a_file_changed_since_it_was_read_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(&path, "added since").unwrap();
        assert!(!rewritten(&path, "as read", "masked").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "added since");
        assert!(!path.with_extension("md.masking").exists());
    }
}
