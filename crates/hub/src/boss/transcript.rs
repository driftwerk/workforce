//! A boss conversation's CLI transcript, kept in its store after every turn
//! and put back on any replica, or in a fresh home, before the next.

use std::io::{Read, Write};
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

/// Keeps transcripts in the boss store.
pub struct KeptTranscripts(pub Arc<dyn BossStore>);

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
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(bytes)?;
    Ok(gz.finish()?)
}

fn decompress(body: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(size);
    flate2::read::GzDecoder::new(body)
        .take(MOST as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[async_trait]
impl TranscriptKeeper for KeptTranscripts {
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
        if sandbox.size_of(&path).await?.is_some() {
            return Ok(true);
        }
        let kept = self
            .0
            .transcript(conversation_of(session)?, cli)
            .await?
            .filter(|t| t.thread == slot.id.to_string());
        let Some(kept) = kept else {
            return Ok(false);
        };
        let bytes = decompress(&kept.body, usize::try_from(kept.size)?)?;
        if sha256(&bytes) != kept.sha256 {
            return Err(eyre!("the kept transcript {} is damaged", kept.thread));
        }
        sandbox.write_bytes(&path, &bytes).await?;
        Ok(true)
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
            .0
            .transcript(conversation, cli)
            .await?
            .is_some_and(|t| t.thread == slot.id.to_string() && t.sha256 == sha256);
        if same {
            return Ok(Kept::Kept);
        }
        let turn = self
            .0
            .conversation(conversation)
            .await?
            .ok_or_else(|| eyre!("the boss conversation {conversation} is gone"))?
            .turns;
        self.0
            .keep_transcript(&Transcript {
                conversation,
                engine: cli,
                thread: slot.id.to_string(),
                body: compress(&bytes)?,
                sha256,
                size: i64::try_from(bytes.len())?,
                turn,
                kept_at: self.0.now().await?,
            })
            .await?;
        Ok(Kept::Kept)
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

    #[test]
    fn a_transcript_comes_back_as_it_was_kept() {
        let bytes = b"{\"type\":\"user\"}\n".repeat(1000);
        let body = compress(&bytes).unwrap();
        assert!(body.len() < bytes.len());
        assert_eq!(decompress(&body, bytes.len()).unwrap(), bytes);
    }

    #[tokio::test]
    async fn a_kept_transcript_is_put_back_in_a_fresh_home_and_only_its_own() {
        let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
        let c = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
            .await
            .unwrap();
        store.begin_turn(c.id).await.unwrap();
        let keeper = KeptTranscripts(Arc::clone(&store));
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
        assert_eq!(fresh.read_bytes(&path, MOST).await.unwrap(), Some(lines));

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
