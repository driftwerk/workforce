//! Transcripts kept off the CLI's home: a boss's one conversation (DW-868)
//! goes on in the same transcript on any replica, and in a fresh home.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use eyre::Result;
use workforce_common::session::{EngineSlot, Session};

use super::CliKind;
use crate::coding_sandbox::CodingSandbox;

/// Where a conversation's transcripts are kept between turns.
#[async_trait]
pub trait TranscriptKeeper: Send + Sync {
    /// Puts `session`'s kept transcript `slot` back where `cli` looks for it
    /// in `sandbox` when it isn't there; whether it is there now.
    async fn restore(
        &self,
        session: &Session,
        cli: CliKind,
        slot: &EngineSlot,
        sandbox: &dyn CodingSandbox,
    ) -> Result<bool>;

    /// Keeps transcript `slot` as `sandbox` holds it once a turn of
    /// `session` answered in it; [`Kept::Outgrown`] when it is too long to
    /// keep, so the next turn starts a fresh one.
    async fn keep(
        &self,
        session: &Session,
        cli: CliKind,
        slot: &EngineSlot,
        sandbox: &dyn CodingSandbox,
    ) -> Result<Kept>;

    /// What a fresh transcript opens with, besides its catch-up, when
    /// `session`'s conversation lost the one it had: what it is owed whole,
    /// unless `task` gives it already.
    async fn afresh(&self, _session: &Session, _task: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    Kept,
    Outgrown,
}

/// Where `cli` keeps transcript `slot` of a round run in `sandbox`; `None`
/// for a CLI whose transcripts aren't kept yet (Codex's, with local Codex).
pub fn transcript_path(
    cli: CliKind,
    sandbox: &dyn CodingSandbox,
    slot: &EngineSlot,
) -> Option<PathBuf> {
    match cli {
        CliKind::ClaudeCode => Some(
            crate::coding_sandbox::claude_projects(&sandbox.home())
                .join(project_dir(sandbox.workdir()))
                .join(format!("{}.jsonl", slot.id)),
        ),
        CliKind::Codex => None,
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
