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
            None => return Err(eyre!("the CLI left no transcript at {}", path.display())),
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
    use super::*;

    #[test]
    fn a_transcript_comes_back_as_it_was_kept() {
        let bytes = b"{\"type\":\"user\"}\n".repeat(1000);
        let body = compress(&bytes).unwrap();
        assert!(body.len() < bytes.len());
        assert_eq!(decompress(&body, bytes.len()).unwrap(), bytes);
    }
}
