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
use crate::agent_turn::kept::{Kept, OwedAgain, TranscriptFile, TranscriptKeeper};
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

/// A transcript as it is kept: its bank and financial identifiers masked.
fn masked(bytes: Vec<u8>) -> Vec<u8> {
    match String::from_utf8(bytes) {
        Ok(text) => workforce_common::financial::masked_text(&text).into_bytes(),
        Err(raw) => raw.into_bytes(),
    }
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
        file: &dyn TranscriptFile,
    ) -> Result<bool> {
        let here = file.size().await?;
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
                file.write(&bytes).await?;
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
        file: &dyn TranscriptFile,
    ) -> Result<Kept> {
        match file.size().await? {
            None => {
                tracing::warn!(path = %file.shown(), "the CLI left no transcript where it keeps them; this conversation's can't be put back elsewhere");
                return Ok(Kept::Kept);
            }
            Some(size) if size > MOST as u64 => return Ok(Kept::Outgrown),
            Some(_) => {}
        }
        let bytes = masked(
            file.read(MOST)
                .await?
                .ok_or_else(|| eyre!("the transcript at {} went", file.shown()))?,
        );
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
    async fn afresh(&self, session: &Session, task: &str) -> Result<Option<OwedAgain>> {
        if task.contains(super::work::INDEX) {
            return Ok(None);
        }
        let id = conversation_of(session)?;
        let c = self
            .store
            .conversation(id)
            .await?
            .ok_or_else(|| eyre!("no boss conversation {id}"))?;
        let turn = c.latest_turn();
        let owed = super::runner::owed_again(self.store.as_ref(), &c, Some(&turn), self.tz).await?;
        let promised =
            super::runner::promised(crate::notices::installed().as_deref(), &c, self.tz).await;
        Ok(Some(OwedAgain {
            text: std::iter::once(owed.text)
                .chain(promised.flatten())
                .collect::<Vec<_>>()
                .join("\n\n"),
            ..owed
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use parking_lot::Mutex;

    use super::*;
    use crate::agent_turn::kept::transcript_file;
    use crate::boss::store::MemoryBossStore;
    use crate::boss::BossKey;
    use crate::coding_sandbox::{CodingSandbox, DirEntry, ExecOutcome, SandboxCommand};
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

    /// Where `home` keeps Claude Code's transcript `slot`.
    fn claude<'a>(home: &'a Home, slot: &EngineSlot) -> Box<dyn TranscriptFile + 'a> {
        transcript_file(CliKind::ClaudeCode, home, slot, Path::new("/data")).unwrap()
    }

    /// A conversation of its own in `store`, and its Desk DM's session.
    async fn conversation(store: &Arc<dyn BossStore>) -> Session {
        let c = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
            .await
            .unwrap();
        store.begin_turn(c.id).await.unwrap();
        let mut session = Session::new("desk", "kingsley", "desk");
        session.id = c.id.to_string();
        session
    }

    #[tokio::test]
    async fn a_kept_transcript_is_put_back_in_a_fresh_home_and_only_its_own() {
        let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
        let session = conversation(&store).await;
        let c: Uuid = session.id.parse().unwrap();
        let keeper = KeptTranscripts {
            store: Arc::clone(&store),
            tz: chrono_tz::UTC,
        };
        let slot = EngineSlot::fresh();
        let path = PathBuf::from(format!(
            "/home/agent/.claude/projects/-work-at-1/{}.jsonl",
            slot.id
        ));
        let ran = Home::default();
        assert_eq!(claude(&ran, &slot).shown(), path.display().to_string());

        keeper
            .keep(
                &session,
                CliKind::ClaudeCode,
                &slot,
                claude(&ran, &slot).as_ref(),
            )
            .await
            .unwrap();
        assert!(
            store
                .transcript(c, CliKind::ClaudeCode)
                .await
                .unwrap()
                .is_none(),
            "the CLI left none: nothing is kept, and the turn stands"
        );
        let lines = b"{\"type\":\"assistant\"}\n".repeat(500);
        ran.write_bytes(&path, &lines).await.unwrap();
        assert_eq!(
            keeper
                .keep(
                    &session,
                    CliKind::ClaudeCode,
                    &slot,
                    claude(&ran, &slot).as_ref()
                )
                .await
                .unwrap(),
            Kept::Kept
        );

        let fresh = Home::default();
        assert!(keeper
            .restore(
                &session,
                CliKind::ClaudeCode,
                &slot,
                claude(&fresh, &slot).as_ref()
            )
            .await
            .unwrap());
        assert_eq!(
            fresh.read_bytes(&path, MOST).await.unwrap(),
            Some(lines.clone())
        );

        let later = [lines, b"{\"type\":\"user\"}\n".to_vec()].concat();
        fresh.write_bytes(&path, &later).await.unwrap();
        store.begin_turn(c).await.unwrap();
        keeper
            .keep(
                &session,
                CliKind::ClaudeCode,
                &slot,
                claude(&fresh, &slot).as_ref(),
            )
            .await
            .unwrap();
        assert!(keeper
            .restore(
                &session,
                CliKind::ClaudeCode,
                &slot,
                claude(&ran, &slot).as_ref()
            )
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
                .restore(
                    &session,
                    CliKind::ClaudeCode,
                    &other,
                    claude(&empty, &other).as_ref()
                )
                .await
                .unwrap(),
            "another transcript's copy is never put back as this one"
        );
    }

    #[tokio::test]
    async fn a_codex_thread_is_kept_and_put_back_whole_in_a_fresh_home_on_this_host() {
        let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
        let session = conversation(&store).await;
        let keeper = KeptTranscripts {
            store: Arc::clone(&store),
            tz: chrono_tz::UTC,
        };
        let slot = EngineSlot::fresh();
        let data = tempfile::tempdir().unwrap();
        let sandbox = Home::default();
        let rollout = || transcript_file(CliKind::Codex, &sandbox, &slot, data.path()).unwrap();
        let home = data.path().join(format!("codex-homes/.codex-{}", slot.id));
        let thread = "019a0000-0000-7000-8000-00000000000b";
        let lines = format!(
            "{}\n{}\n",
            serde_json::json!({"type": "session_meta", "payload": {"id": thread}}),
            serde_json::json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": 900, "cached_input_tokens": 400, "output_tokens": 70}
            }}}),
        );
        let dated = home.join(format!(
            "sessions/2026/12/11/rollout-2026-12-11T10-00-00-{thread}.jsonl"
        ));
        std::fs::create_dir_all(dated.parent().unwrap()).unwrap();
        std::fs::write(&dated, &lines).unwrap();
        std::fs::write(home.join("thread-id"), thread).unwrap();

        keeper
            .keep(&session, CliKind::Codex, &slot, rollout().as_ref())
            .await
            .unwrap();
        std::fs::remove_dir_all(&home).unwrap();
        assert!(keeper
            .restore(&session, CliKind::Codex, &slot, rollout().as_ref())
            .await
            .unwrap());

        assert_eq!(
            std::fs::read_to_string(home.join(format!("sessions/rollout-{thread}.jsonl"))).unwrap(),
            lines,
            "where Codex finds a thread by its id"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("thread-id")).unwrap(),
            thread
        );
        let used: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("thread-usage")).unwrap())
                .unwrap();
        assert_eq!(used["thread"], thread);
        assert_eq!(
            (
                used["used"]["input"].as_u64(),
                used["used"]["cached"].as_u64(),
                used["used"]["output"].as_u64()
            ),
            (Some(900), Some(400), Some(70)),
            "the next round is billed what it adds, not the thread's whole"
        );
        assert!(
            keeper
                .restore(&session, CliKind::Codex, &slot, rollout().as_ref())
                .await
                .unwrap(),
            "found where it was put"
        );
    }

    /// A rollout of `thread` whose usage so far is `input` tokens in.
    fn rollout_of(thread: &str, input: u64) -> String {
        format!(
            "{}\n{}\n",
            serde_json::json!({"type": "session_meta", "payload": {"id": thread}}),
            serde_json::json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": input, "cached_input_tokens": 0, "output_tokens": 1}
            }}}),
        )
    }

    #[tokio::test]
    async fn a_codex_home_a_turn_elsewhere_left_behind_goes_on_in_the_kept_thread_where_it_is() {
        let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
        let session = conversation(&store).await;
        let keeper = KeptTranscripts {
            store: Arc::clone(&store),
            tz: chrono_tz::UTC,
        };
        let slot = EngineSlot::fresh();
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let sandbox = Home::default();
        let thread = "019a0000-0000-7000-8000-00000000000c";
        let home_in = |data: &Path| data.join(format!("codex-homes/.codex-{}", slot.id));
        let dated = format!("sessions/2026/12/11/rollout-2026-12-11T10-00-00-{thread}.jsonl");
        for data in [here.path(), there.path()] {
            let home = home_in(data);
            std::fs::create_dir_all(home.join(&dated).parent().unwrap()).unwrap();
            std::fs::write(home.join(&dated), rollout_of(thread, 100)).unwrap();
            std::fs::write(home.join("thread-id"), thread).unwrap();
        }
        let later = [rollout_of(thread, 100), rollout_of(thread, 250)].concat();
        std::fs::write(home_in(there.path()).join(&dated), &later).unwrap();
        keeper
            .keep(
                &session,
                CliKind::Codex,
                &slot,
                transcript_file(CliKind::Codex, &sandbox, &slot, there.path())
                    .unwrap()
                    .as_ref(),
            )
            .await
            .unwrap();

        assert!(keeper
            .restore(
                &session,
                CliKind::Codex,
                &slot,
                transcript_file(CliKind::Codex, &sandbox, &slot, here.path())
                    .unwrap()
                    .as_ref(),
            )
            .await
            .unwrap());

        let home = home_in(here.path());
        assert_eq!(
            std::fs::read_to_string(home.join(&dated)).unwrap(),
            later,
            "the thread Codex has filed here is the one brought up to date"
        );
        assert!(!home
            .join(format!("sessions/rollout-{thread}.jsonl"))
            .exists());
        let used: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("thread-usage")).unwrap())
                .unwrap();
        assert_eq!(
            used["used"]["input"].as_u64(),
            Some(250),
            "what the thread used by the turn elsewhere"
        );
    }

    #[tokio::test]
    async fn a_codex_rollout_that_doesnt_open_on_its_thread_is_never_kept() {
        let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
        let session = conversation(&store).await;
        let c: Uuid = session.id.parse().unwrap();
        let keeper = KeptTranscripts {
            store: Arc::clone(&store),
            tz: chrono_tz::UTC,
        };
        let slot = EngineSlot::fresh();
        let data = tempfile::tempdir().unwrap();
        let sandbox = Home::default();
        let home = data.path().join(format!("codex-homes/.codex-{}", slot.id));
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        for (thread, rollout) in [
            ("019a-d1", rollout_of("019a-other", 1)),
            ("-019a-d2", rollout_of("-019a-d2", 1)),
        ] {
            std::fs::write(
                home.join(format!("sessions/rollout-{thread}.jsonl")),
                rollout,
            )
            .unwrap();
            std::fs::write(home.join("thread-id"), thread).unwrap();

            assert_eq!(
                keeper
                    .keep(
                        &session,
                        CliKind::Codex,
                        &slot,
                        transcript_file(CliKind::Codex, &sandbox, &slot, data.path())
                            .unwrap()
                            .as_ref(),
                    )
                    .await
                    .unwrap(),
                Kept::Kept
            );
            assert!(
                store.transcript(c, CliKind::Codex).await.unwrap().is_none(),
                "{thread}: no later turn elsewhere is ever handed it"
            );
        }
    }
}
