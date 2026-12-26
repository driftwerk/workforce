//! Transcripts kept off the CLI's home: a boss's one conversation (DW-868)
//! goes on in the same transcript on any replica, and in a fresh home.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use eyre::Result;
use workforce_common::session::{EngineSlot, Session};

use super::CliKind;
use crate::coding_engine::codex;
use crate::coding_sandbox::CodingSandbox;

/// Where a conversation's transcripts are kept between turns.
#[async_trait]
pub trait TranscriptKeeper: Send + Sync {
    /// Puts `session`'s kept transcript `slot` of `cli` back as `file` when
    /// it isn't there; whether it is there now.
    async fn restore(
        &self,
        session: &Session,
        cli: CliKind,
        slot: &EngineSlot,
        file: &dyn TranscriptFile,
    ) -> Result<bool>;

    /// Keeps transcript `slot` as `file` holds it once a turn of `session`
    /// answered in it; [`Kept::Outgrown`] when it is too long to keep, so
    /// the next turn starts a fresh one.
    async fn keep(
        &self,
        session: &Session,
        cli: CliKind,
        slot: &EngineSlot,
        file: &dyn TranscriptFile,
    ) -> Result<Kept>;

    /// What a fresh transcript opens with, besides its catch-up, when
    /// `session`'s conversation lost the one it had: what it is owed whole,
    /// unless `task` gives it already.
    async fn afresh(&self, _session: &Session, _task: &str) -> Result<Option<OwedAgain>> {
        Ok(None)
    }
}

/// What a conversation is owed whole once its context starts over, and the
/// person's words that gives whole, by the key of the notice that gave
/// them, each with the time it is given under.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwedAgain {
    pub text: String,
    pub words: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    Kept,
    Outgrown,
}

/// One transcript where its CLI goes on in it.
#[async_trait]
pub trait TranscriptFile: Send + Sync {
    /// How long it is, or `None` when there is none.
    async fn size(&self) -> Result<Option<u64>>;
    /// It whole, or `None` when there is none; one longer than `max_bytes`
    /// is an error.
    async fn read(&self, max_bytes: usize) -> Result<Option<Vec<u8>>>;
    /// Puts `bytes` in its place, for the CLI's next round to go on in.
    async fn write(&self, bytes: &[u8]) -> Result<()>;
    /// Where it is, as a log names it.
    fn shown(&self) -> String;
}

/// Where `cli` keeps transcript `slot` of a round run in `sandbox` on a hub
/// whose data directory is `data_dir`; `None` for one that isn't kept (a
/// Codex thread on the coding worker, whose keyed home keeps it).
pub fn transcript_file<'a>(
    cli: CliKind,
    sandbox: &'a dyn CodingSandbox,
    slot: &EngineSlot,
    data_dir: &Path,
) -> Option<Box<dyn TranscriptFile + 'a>> {
    match cli {
        CliKind::ClaudeCode => Some(Box::new(InSandbox {
            sandbox,
            path: claude_transcript(sandbox, slot),
        })),
        CliKind::Codex => codex::Rollout::of(sandbox, slot.id, data_dir)
            .map(|rollout| Box::new(rollout) as Box<dyn TranscriptFile>),
    }
}

/// Where Claude Code keeps transcript `slot` of a round run in `sandbox`.
fn claude_transcript(sandbox: &dyn CodingSandbox, slot: &EngineSlot) -> PathBuf {
    crate::coding_sandbox::claude_projects(&sandbox.home())
        .join(project_dir(sandbox.workdir()))
        .join(format!("{}.jsonl", slot.id))
}

/// A transcript the sandbox's own file calls reach.
struct InSandbox<'a> {
    sandbox: &'a dyn CodingSandbox,
    path: PathBuf,
}

#[async_trait]
impl TranscriptFile for InSandbox<'_> {
    async fn size(&self) -> Result<Option<u64>> {
        self.sandbox.size_of(&self.path).await
    }

    async fn read(&self, max_bytes: usize) -> Result<Option<Vec<u8>>> {
        self.sandbox.read_bytes(&self.path, max_bytes).await
    }

    async fn write(&self, bytes: &[u8]) -> Result<()> {
        self.sandbox.write_bytes(&self.path, bytes).await
    }

    fn shown(&self) -> String {
        self.path.display().to_string()
    }
}

/// Claude Code's folder for the transcripts of rounds run in `workdir`:
/// its path with every character but a letter or a digit made a `-`.
fn project_dir(workdir: &Path) -> String {
    workdir
        .to_string_lossy()
        .chars()
        .map(|c| match c.is_ascii_alphanumeric() {
            true => c,
            false => '-',
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_code_s_folder_is_its_workdir_with_every_other_character_a_dash() {
        assert_eq!(
            project_dir(Path::new("/work/at-1f2e.scope_x")),
            "-work-at-1f2e-scope-x"
        );
    }
}
