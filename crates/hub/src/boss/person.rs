//! The person's own words in their DM with a boss that runs it as one
//! conversation (DW-868 §8.1): one input to that conversation, recorded as
//! a `person` notice its running turn takes in or its next turn starts on,
//! never a turn of their own beside the boss's. Shown in the DM as they sent
//! them, and kept once however often Desk sends them again.

use std::sync::Arc;

use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{DeskMark, DeskPlace, DeskTurnContext};
use workforce_common::session::{MessageRole, SessionMessage, SessionStore};
use workforce_common::trust::TrustLevel;

use super::store::{Conversation, NewNotice, NoticeKind};
use super::{conversation, Bosses};
use crate::serve::AgentService;

/// Where the person's words come from ([`NewNotice::source`]).
const SOURCE: &str = "desk";

/// What files sent to a boss's conversation are answered with: it reads
/// words alone.
pub(crate) const NO_FILES: &str = "Your boss reads only words in its conversation, so that wasn't sent: give the file to a session, or say what's in it.";

/// What a message that couldn't be kept for the boss is answered with.
const UNKEPT: &str = "That didn't reach your boss just now: send it again.";

/// The person's message in the DM, as Desk sent it.
#[derive(Debug, Clone)]
pub(crate) struct Words<'a> {
    /// Desk's own id for it, which a send again of it names.
    pub id: String,
    /// What the model reads: secrets as markers.
    pub text: &'a str,
    /// What the DM shows.
    pub shown: &'a str,
    /// Its place in the DM, and who said it.
    pub mark: DeskMark,
    pub trust: Option<TrustLevel>,
    /// It replaces the person's latest message.
    pub edit: bool,
}

/// Gives the person's DM message to the conversation `session_id` is, when
/// the boss of `service` runs that DM as one now and `owner` is its person:
/// `None` when it isn't such a DM, or the message is a command or another
/// agent's hand-off, so it runs as any turn does. Else what the person is
/// answered with when it couldn't be given.
pub(crate) async fn given(
    service: &Arc<AgentService>,
    session_id: &str,
    owner: &str,
    desk: &DeskTurnContext,
    words: Words<'_>,
    files: bool,
) -> Option<Result<(), String>> {
    let to_dm = matches!(desk.turn.place, DeskPlace::Dm { thread: None });
    if !to_dm
        || desk.turn.is_hand_off()
        || crate::commands::command_of(words.shown, files).is_some()
    {
        return None;
    }
    let crew = crate::desk_crew::for_service(service)?;
    let bosses = crew.bosses()?;
    let id = session_id.parse::<Uuid>().ok()?;
    let found = match bosses.store.conversation(id).await {
        Ok(found) => found,
        Err(e) => {
            let boss_dm = service
                .sessions
                .get(session_id)
                .ok()
                .flatten()
                .is_some_and(|s| s.is_boss_conversation());
            if !boss_dm {
                return None;
            }
            tracing::warn!(session = session_id, error = %format!("{e:#}"), "the person's message to their boss couldn't be given to its conversation");
            return Some(Err(UNKEPT.into()));
        }
    };
    let c = found.filter(|c| {
        c.key.person == owner
            && c.key.agent == service.agent_id.as_str()
            && conversation::running(&crew, c).is_some()
    })?;
    if files {
        return Some(Err(NO_FILES.into()));
    }
    crew.dm_sent(&c.key.agent);
    Some(
        take(&bosses, service.sessions.as_ref(), &c, words)
            .await
            .map_err(|e| {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's message to their boss wasn't kept");
                UNKEPT.to_string()
            }),
    )
}

/// Gives `words` to `c`: its `person` notice recorded, then their message
/// kept in its DM unless it is there already, their Stop lifted and `c`
/// woken. Given again, nothing is kept twice.
pub(crate) async fn take(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    c: &Conversation,
    words: Words<'_>,
) -> Result<()> {
    bosses.store.record(&notice(c.id, &words)).await?;
    let sid = c.id.to_string();
    let head = || {
        sessions
            .get(&sid)?
            .ok_or_else(|| eyre!("the boss conversation's session {sid} is gone"))
    };
    if !head()?.messages.iter().any(|m| said(m, &words.id)) {
        let message = SessionMessage {
            desk: Some(DeskMark {
                noticed: true,
                ..words.mark
            }),
            ..SessionMessage::user(words.shown, Some(&words.id), None, words.trust)
        };
        let kept = crate::desk_surface::save_on_head(sessions, head, &message)?;
        if let Err(e) = sessions.append_to_archive(&kept, &message) {
            tracing::warn!(session = %kept, error = %e, "archiving the person's message to their boss");
        }
    }
    conversation::person_spoke(bosses, c).await
}

/// Whether `m` is the person's message Desk knows as `id`.
fn said(m: &SessionMessage, id: &str) -> bool {
    m.role == MessageRole::User && m.external_id.as_deref() == Some(id)
}

/// The `person` notice of `words` in conversation `conversation`.
fn notice(conversation: Uuid, words: &Words<'_>) -> NewNotice {
    let text = match words.edit {
        true => format!(
            "(They changed what they wrote to you last; it now reads:)\n{}",
            words.text
        ),
        false => words.text.to_string(),
    };
    NewNotice {
        conversation,
        kind: NoticeKind::Person,
        source: SOURCE.into(),
        about: None,
        dedupe: format!("dm:{}", words.id),
        text,
        at: chrono::Utc::now(),
    }
}

#[cfg(test)]
mod tests;
