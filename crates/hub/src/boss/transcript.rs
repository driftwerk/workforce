//! A boss conversation's CLI transcript, kept in its store after every turn
//! and put back on any replica, or in a fresh home, before the next.

use std::io::Read;
use std::sync::Arc;

use async_trait::async_trait;
use eyre::{eyre, Result};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use workforce_common::session::{EngineSlot, Session};

use super::store::Transcript;
use super::BossStore;
use crate::agent_turn::kept::{transcript_path, Kept, TranscriptKeeper};
use crate::coding_sandbox::CodingSandbox;
use crate::hub_core::subscriptions::CliKind;

/// The longest transcript kept; a longer one is left, and its conversation
/// goes on in a fresh one given its work again.
pub const MOST: usize = 64 * 1024 * 1024;

/// Keeps transcripts in the boss store; what a fresh one is owed has its
/// times read in `tz`.
pub struct KeptTranscripts {
    pub store: Arc<dyn BossStore>,
    pub tz: chrono_tz::Tz,
}

/// The conversation `session` is: a boss conversation's id is its session's.
fn conversation_of(session: &Session) -> Result<Uuid> {
    session
        .id
        .parse()
        .map_err(|_| eyre!("the boss's session {} has no conversation's id", session.id))
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn compress(bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(zstd::encode_all(bytes, 0)?)
}

/// `kept`'s file as it was, or `None` when its copy is damaged.
fn unpack(kept: &Transcript) -> Option<Vec<u8>> {
    let size = usize::try_from(kept.size)
        .ok()
        .filter(|&size| size <= MOST)?;
    let mut bytes = Vec::with_capacity(size);
    zstd::stream::read::Decoder::new(kept.body.as_slice())
        .ok()?
        .take(MOST as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() == size && sha256(&bytes) == kept.sha256).then_some(bytes)
}

#[async_trait]
impl TranscriptKeeper for KeptTranscripts {
    /// The kept copy is the transcript: a file in the home that isn't as it
    /// was kept (one left by a turn on another replica since, or one never
    /// kept) is put back as it was.
    async fn restore(
        &self,
        session: &Session,
        cli: CliKind,
        slot: &EngineSlot,
        sandbox: &dyn CodingSandbox,
    ) -> Result<bool> {
        let Some(path) = transcript_path(cli, sandbox, slot) else {
            return Ok(false);
        };
        let here = sandbox.size_of(&path).await?;
        let kept = self
            .store
            .transcript(conversation_of(session)?, cli)
            .await?
            .filter(|t| t.thread == slot.id.to_string());
        let Some(kept) = kept else {
            return Ok(here.is_some());
        };
        if here == u64::try_from(kept.size).ok() {
            return Ok(true);
        }
        match unpack(&kept) {
            Some(bytes) => {
                sandbox.write_bytes(&path, &bytes).await?;
                Ok(true)
            }
            None => {
                tracing::warn!(thread = %kept.thread, "the kept transcript is damaged; the conversation goes on in the one here, or a fresh one given its work again");
                Ok(here.is_some())
            }
        }
    }

    async fn keep(
        &self,
        session: &Session,
        cli: CliKind,
        slot: &EngineSlot,
        sandbox: &dyn CodingSandbox,
    ) -> Result<Kept> {
        let Some(path) = transcript_path(cli, sandbox, slot) else {
            return Ok(Kept::Kept);
        };
        match sandbox.size_of(&path).await? {
            None => {
                tracing::warn!(path = %path.display(), "the CLI left no transcript where it keeps them; this conversation's can't be put back elsewhere");
                return Ok(Kept::Kept);
            }
            Some(size) if size > MOST as u64 => return Ok(Kept::Outgrown),
            Some(_) => {}
        }
        let bytes = sandbox
            .read_bytes(&path, MOST)
            .await?
            .ok_or_else(|| eyre!("the transcript at {} went", path.display()))?;
        let conversation = conversation_of(session)?;
        let sha256 = sha256(&bytes);
        let same = self
            .store
            .transcript(conversation, cli)
            .await?
            .is_some_and(|t| t.thread == slot.id.to_string() && t.sha256 == sha256);
        if same {
            return Ok(Kept::Kept);
        }
        let turn = self
            .store
            .conversation(conversation)
            .await?
            .ok_or_else(|| eyre!("the boss conversation {conversation} is gone"))?
            .turns;
        self.store
            .keep_transcript(&Transcript {
                conversation,
                engine: cli,
                thread: slot.id.to_string(),
                body: compress(&bytes)?,
                sha256,
                size: i64::try_from(bytes.len())?,
                turn,
                kept_at: self.store.now().await?,
            })
            .await?;
        Ok(Kept::Kept)
    }

    #[cfg(feature = "postgres")]
    async fn afresh(&self, session: &Session, task: &str) -> Result<Option<String>> {
        if task.contains(super::work::WHOLE) {
            return Ok(None);
        }
        super::runner::owed_whole(self.store.as_ref(), conversation_of(session)?, self.tz)
            .await
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use parking_lot::Mutex;

    use super::*;
    use crate::boss::store::MemoryBossStore;
    use crate::boss::BossKey;
    use crate::coding_sandbox::{DirEntry, ExecOutcome, SandboxCommand};
    use crate::projects::setup::SetupReport;

    /// A home whose files are kept in memory: a replica's, or a fresh one.
    #[derive(Default)]
    struct Home(Mutex<HashMap<PathBuf, Vec<u8>>>);

    #[async_trait]
    impl CodingSandbox for Home {
        fn workdir(&self) -> &Path {
            Path::new("/work/at-1")
        }
        fn setup(&self) -> &[SetupReport] {
            &[]
        }
        fn hub_tool_patterns(&self) -> Vec<String> {
            Vec::new()
        }
        fn fresh(&self) -> bool {
            true
        }
        async fn exec(&self, _: SandboxCommand) -> Result<ExecOutcome> {
            unreachable!()
        }
        async fn read(&self, _: &Path, _: usize) -> Result<Option<String>> {
            unreachable!()
        }
        async fn write(&self, _: &Path, _: &str) -> Result<()> {
            unreachable!()
        }
        async fn list(&self, _: &Path) -> Result<Vec<DirEntry>> {
            unreachable!()
        }
        fn home(&self) -> PathBuf {
            PathBuf::from("/home/agent")
        }
        fn placement(&self) -> Option<crate::claude_code::RemotePlacement> {
            None
        }
        async fn size_of(&self, path: &Path) -> Result<Option<u64>> {
            Ok(self.0.lock().get(path).map(|b| b.len() as u64))
        }
        async fn read_bytes(&self, path: &Path, _: usize) -> Result<Option<Vec<u8>>> {
            Ok(self.0.lock().get(path).cloned())
        }
        async fn write_bytes(&self, path: &Path, bytes: &[u8]) -> Result<()> {
            self.0.lock().insert(path.to_path_buf(), bytes.to_vec());
            Ok(())
        }
    }

    fn kept(bytes: &[u8]) -> Transcript {
        Transcript {
            conversation: Uuid::nil(),
            engine: CliKind::ClaudeCode,
            thread: "t".into(),
            body: compress(bytes).unwrap(),
            sha256: sha256(bytes),
            size: i64::try_from(bytes.len()).unwrap(),
            turn: 1,
            kept_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn a_transcript_comes_back_as_it_was_kept_and_a_damaged_one_never() {
        let bytes = b"{\"type\":\"user\"}\n".repeat(1000);
        let whole = kept(&bytes);
        assert!(whole.body.len() < bytes.len());
        assert_eq!(unpack(&whole), Some(bytes.clone()));

        let flipped = Transcript {
            sha256: sha256(b"other"),
            ..whole.clone()
        };
        let cut = Transcript {
            body: whole.body[..whole.body.len() / 2].to_vec(),
            ..whole.clone()
        };
        let huge = Transcript {
            size: i64::MAX,
            ..whole.clone()
        };
        let shorter = Transcript {
            size: whole.size - 1,
            ..whole
        };
        for damaged in [flipped, cut, huge, shorter] {
            assert_eq!(unpack(&damaged), None);
        }
    }

    #[tokio::test]
    async fn a_kept_transcript_is_put_back_in_a_fresh_home_and_only_its_own() {
        let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
        let c = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
            .await
            .unwrap();
        store.begin_turn(c.id).await.unwrap();
        let keeper = KeptTranscripts {
            store: Arc::clone(&store),
            tz: chrono_tz::UTC,
        };
        let mut session = Session::new("desk", "kingsley", "desk");
        session.id = c.id.to_string();
        let slot = EngineSlot::fresh();
        let path = transcript_path(CliKind::ClaudeCode, &Home::default(), &slot).unwrap();
        assert_eq!(
            path,
            PathBuf::from(format!(
                "/home/agent/.claude/projects/-work-at-1/{}.jsonl",
                slot.id
            ))
        );

        let ran = Home::default();
        keeper
            .keep(&session, CliKind::ClaudeCode, &slot, &ran)
            .await
            .unwrap();
        assert!(
            store
                .transcript(c.id, CliKind::ClaudeCode)
                .await
                .unwrap()
                .is_none(),
            "the CLI left none: nothing is kept, and the turn stands"
        );
        let lines = b"{\"type\":\"assistant\"}\n".repeat(500);
        ran.write_bytes(&path, &lines).await.unwrap();
        assert_eq!(
            keeper
                .keep(&session, CliKind::ClaudeCode, &slot, &ran)
                .await
                .unwrap(),
            Kept::Kept
        );

        let fresh = Home::default();
        assert!(keeper
            .restore(&session, CliKind::ClaudeCode, &slot, &fresh)
            .await
            .unwrap());
        assert_eq!(
            fresh.read_bytes(&path, MOST).await.unwrap(),
            Some(lines.clone())
        );

        let later = [lines, b"{\"type\":\"user\"}\n".to_vec()].concat();
        fresh.write_bytes(&path, &later).await.unwrap();
        store.begin_turn(c.id).await.unwrap();
        keeper
            .keep(&session, CliKind::ClaudeCode, &slot, &fresh)
            .await
            .unwrap();
        assert!(keeper
            .restore(&session, CliKind::ClaudeCode, &slot, &ran)
            .await
            .unwrap());
        assert_eq!(
            ran.read_bytes(&path, MOST).await.unwrap(),
            Some(later),
            "a home a turn elsewhere left behind is put back as kept"
        );

        let other = EngineSlot::fresh();
        let empty = Home::default();
        assert!(
            !keeper
                .restore(&session, CliKind::ClaudeCode, &other, &empty)
                .await
                .unwrap(),
            "another transcript's copy is never put back as this one"
        );
        assert!(
            !keeper
                .restore(&session, CliKind::Codex, &slot, &empty)
                .await
                .unwrap(),
            "Codex's aren't kept yet"
        );
    }
}
