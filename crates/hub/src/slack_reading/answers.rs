//! The person's answers to their drafts, wherever they give them (the
//! draft's card or their Needs you list): send it, as written or as they
//! edited it, don't send it, or show it again. Each moves a draft only by a
//! write that names the state it leaves, so only the replica whose write
//! took it sends the draft, tells its agent and audits the post.

use uuid::Uuid;

use super::bots::HubBots;
use super::post::after;
use super::sending::{Draft, DraftState, Rule, SendRule};
use super::tell::{told, Done};
use super::Reader;
use crate::gateway::GatewayState;

/// What the person answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Post it, as `text` when they edited it; `always` keeps posting to
    /// that place in that voice without asking, once it went.
    Send {
        text: Option<String>,
        always: bool,
    },
    Discard,
    Restore,
}

/// What came of an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answered {
    /// It moved the draft, now as it stands.
    Moved(Draft),
    /// The draft had moved on already, to where it stands.
    Settled(Draft),
    /// The person has no such draft.
    Gone,
}

impl Reader {
    /// `person`'s `answer` to their draft `id`.
    pub async fn answer(
        &self,
        state: &GatewayState,
        person: &str,
        id: Uuid,
        answer: Answer,
    ) -> eyre::Result<Answered> {
        let moved = match &answer {
            Answer::Send { text, always } => {
                match self.store.claim(person, id, text.as_deref()).await? {
                    Some(claimed) => Some(self.sent(state, person, claimed, *always).await),
                    None => None,
                }
            }
            Answer::Discard => self.store.discard(person, id).await?,
            Answer::Restore => self.store.restore(person, id).await?,
        };
        let Some(draft) = moved else {
            return Ok(match self.store.draft(person, id).await? {
                Some(draft) => Answered::Settled(draft),
                None => Answered::Gone,
            });
        };
        after(state, &draft).await;
        let done = match answer {
            Answer::Send { text: Some(_), .. } => Some(Done::Edited),
            Answer::Send { text: None, .. } => Some(Done::Sent),
            Answer::Discard => Some(Done::Discarded),
            Answer::Restore => None,
        };
        if let Some(done) = done {
            told(state, &draft, done).await;
        }
        Ok(Answered::Moved(draft))
    }

    /// Posts `claimed`, which `person` claimed to send, with their own
    /// sign-ins and their agent's own bots; `always` keeps sending there
    /// without asking once it went.
    async fn sent(
        &self,
        state: &GatewayState,
        person: &str,
        claimed: Draft,
        always: bool,
    ) -> Draft {
        let all = crate::desk_connections::installed()
            .map(|c| c.slack_workspaces(person, Some(&claimed.agent)))
            .unwrap_or_default();
        let name = crate::desk_surface::person_name(state.identity_store.as_ref(), person);
        let done = self
            .send(
                &HubBots(state.slack.get().cloned()),
                &all,
                claimed,
                name.as_deref(),
            )
            .await;
        if always && done.state == DraftState::Sent {
            let rule = SendRule {
                team: done.team.clone(),
                target: done.target.clone(),
                target_name: done.target_name.clone(),
                voice: done.voice,
                rule: Rule::Send,
            };
            if let Err(e) = self.store.keep_rule(person, &rule).await {
                tracing::warn!(error = %format!("{e:#}"), "a rule to post without asking wasn't kept");
            }
        }
        done
    }
}
