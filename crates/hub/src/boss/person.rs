//! The person's own words to a boss that runs its DM as one conversation
//! (DW-868 §8.1, §9.4), in that DM or in its Slack thread: one input to that
//! conversation, recorded as a `person` notice its running turn takes in or
//! its next turn starts on, never a turn of their own beside the boss's.
//! Shown in the DM as they sent them, and kept once however often Desk or
//! Slack sends them again.

use std::sync::Arc;

use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{DeskMark, DeskPlace, DeskTurnContext};
use workforce_common::session::{SessionMessage, SessionStore};
use workforce_common::trust::TrustLevel;

use super::store::{Conversation, NewNotice, NoticeKind};
use super::{conversation, notices, Bosses};
use crate::desk_crew::CrewHub;
use crate::serve::AgentService;

/// What files sent to a boss's conversation are answered with: it reads
/// words alone.
pub(crate) const NO_FILES: &str = "Your boss reads only words in its conversation, so that wasn't sent: give the file to a session, or say what's in it.";

/// What an edit sent to a boss's conversation is answered with: its boss
/// may have acted on the words already.
pub(crate) const NO_EDITS: &str =
    "Your boss has that message already, so it wasn't changed: send what changed as a new message.";

/// What a message that couldn't be kept for the boss is answered with.
pub(crate) const UNKEPT: &str = "That wasn't kept just now: send it again.";

/// Where the person said their words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    /// Their DM with the boss in Desk.
    Desk,
    /// The boss's Slack thread with them ([`super::slack`]).
    Slack,
}

impl Via {
    /// Where their notice comes from ([`NewNotice::source`]).
    fn source(self) -> &'static str {
        match self {
            Self::Desk => "desk",
            Self::Slack => "slack",
        }
    }

    /// Their notice's key, by the id the place they said them in gives them.
    fn dedupe(self, id: &str) -> String {
        match self {
            Self::Desk => format!("dm:{id}"),
            Self::Slack => format!("slack:{id}"),
        }
    }

    /// Who the boss reads they are from.
    fn from(self) -> &'static str {
        match self {
            Self::Desk => "the person",
            Self::Slack => "the person, in Slack",
        }
    }
}

/// The person's message to the boss, as Desk or Slack sent it.
#[derive(Debug, Clone)]
pub(crate) struct Words<'a> {
    /// Its own id where it was said, which a send again of it names.
    pub id: String,
    /// What the model reads: secrets as markers.
    pub text: &'a str,
    /// What the DM shows.
    pub shown: &'a str,
    /// Its place in the DM, and who said it.
    pub mark: DeskMark,
    pub trust: Option<TrustLevel>,
    pub via: Via,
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
    let bosses = crew.bosses()?.clone();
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
    if desk.turn.edit.is_some() {
        return Some(Err(NO_EDITS.into()));
    }
    Some(spoke(&crew, &bosses, service.sessions.as_ref(), &c, words).await)
}

/// Gives the person's `words` to `c`, which its boss runs as one
/// conversation ([`take`]), their go-on lifting what holds it back the first
/// time they are kept: else what they are answered with.
pub(crate) async fn spoke(
    crew: &CrewHub,
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    c: &Conversation,
    words: Words<'_>,
) -> Result<(), String> {
    crew.dm_sent(&c.key.agent);
    let said = words.text;
    let new = take(bosses, sessions, c, words).await.map_err(|e| {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's message to their boss wasn't kept");
        UNKEPT.to_string()
    })?;
    if let Some(limits) = crew.conversation_limits().filter(|_| new) {
        match limits.person_wrote(&c.key, said).await {
            Ok(Some(id)) => bosses.bus.kick(id).await,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's go on to their boss wasn't kept")
            }
        }
    }
    Ok(())
}

/// Gives `words` to `c`: its `person` notice recorded, then their message
/// kept in its DM and its archive unless there already, and `c` woken; the
/// first time either is new, their Stop is lifted. Given again, nothing is
/// kept twice, and a Stop put on since stays. Whether they were new.
pub(crate) async fn take(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    c: &Conversation,
    words: Words<'_>,
) -> Result<bool> {
    let noticed = bosses.store.record(&notice(c.id, &words)).await?.is_some();
    let message = row(c.id, words);
    let sid = c.id.to_string();
    let head = || {
        sessions
            .get(&sid)?
            .ok_or_else(|| eyre!("the boss conversation's session {sid} is gone"))
    };
    let current = head()?;
    let shown = !current.messages.iter().any(|m| m.id == message.id);
    let kept = match shown {
        true => crate::desk_surface::save_on_head(sessions, head, &message)?,
        false => current.id,
    };
    if sessions.read_archive_message(&kept, &message.id)?.is_none() {
        if let Err(e) = sessions.append_to_archive(&kept, &message) {
            tracing::warn!(session = %kept, error = %e, "archiving the person's message to their boss");
        }
    }
    let new = noticed || shown;
    match new {
        true => conversation::person_spoke(bosses, c).await?,
        false => bosses.bus.kick(c.id).await,
    }
    Ok(new)
}

/// The DM's row of `words` in conversation `conversation`: its id the same
/// each time Desk sends them, so a save that races another keeps one.
fn row(conversation: Uuid, words: Words<'_>) -> SessionMessage {
    SessionMessage {
        id: Uuid::new_v5(&conversation, words.id.as_bytes()).to_string(),
        desk: Some(DeskMark {
            noticed: true,
            ..words.mark
        }),
        ..SessionMessage::user(words.shown, Some(&words.id), None, words.trust)
    }
}

/// The `person` notice of `words` in conversation `conversation`, their
/// words fenced as theirs.
fn notice(conversation: Uuid, words: &Words<'_>) -> NewNotice {
    NewNotice {
        conversation,
        kind: NoticeKind::Person,
        source: words.via.source().into(),
        about: None,
        dedupe: words.via.dedupe(&words.id),
        text: notices::quoted_own(words.text, words.via.from()),
        at: chrono::Utc::now(),
    }
}

#[cfg(test)]
mod tests;
