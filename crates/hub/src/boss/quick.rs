//! What a boss's quick reply reads while its turn runs (DW-1180): its
//! family's situation board, the person's last words with it and its
//! replies, and the cards of the sessions and work their waiting words
//! name. Read fresh from the store each time, on the replica running the
//! turn.

use std::sync::{Arc, Weak};
use std::time::Duration;

use eyre::Result;
use workforce_common::session::{MessageRole, SessionMessage};

use super::board::{self, BoardRow};
use super::digest::card_of;
use super::store::Conversation;
use super::Bosses;
use crate::desk_crew::CrewHub;
use crate::hub_core::live_turns::Heard;
use crate::quick_reply::{said, waiting, Context, QUICK_AFTER};
use crate::serve::AgentService;

/// The hub feature saying a boss's quick replies are worth speaking: each
/// acknowledges what the person said, and its turn's own answer follows.
pub(crate) const FEATURE: &str = "desk_quick_voice";

/// How long the person's words wait in main before a quick reply, and
/// words they said aloud anywhere: an answer heard is owed sooner.
pub(crate) const MAIN_AFTER: Duration = Duration::from_secs(3);
pub(crate) const SPOKEN_AFTER: Duration = Duration::from_millis(1_500);
/// The most characters of the person's last exchanges with the boss read.
const EXCHANGES_CHARS: usize = 6_000;
/// The most cards of what the waiting words name read.
const NAMED: usize = 3;

/// How long words wait in `c` before a quick reply, `spoken` when said
/// aloud.
pub(crate) fn after(c: &Conversation, spoken: bool) -> Duration {
    match (spoken, c.child.is_some()) {
        (true, _) => SPOKEN_AFTER,
        (false, false) => MAIN_AFTER,
        (false, true) => QUICK_AFTER,
    }
}

/// What a quick reply in `c`, `service`'s, reads.
pub(crate) fn context(
    bosses: Bosses,
    service: Arc<AgentService>,
    c: Conversation,
    crew: Option<Weak<CrewHub>>,
) -> Context {
    Arc::new(move |_, words| {
        let (bosses, service, c, crew) = (
            bosses.clone(),
            Arc::clone(&service),
            c.clone(),
            crew.clone(),
        );
        Box::pin(async move {
            asked(&bosses, &service, &c, crew, &words)
                .await
                .inspect_err(|e| tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's quick reply couldn't read where its work stands"))
                .ok()
        })
    })
}

async fn asked(
    bosses: &Bosses,
    service: &AgentService,
    c: &Conversation,
    crew: Option<Weak<CrewHub>>,
    words: &[Heard],
) -> Result<String> {
    let store = bosses.store.as_ref();
    let main = match &c.child {
        Some(child) => store
            .conversation(child.parent)
            .await?
            .unwrap_or_else(|| c.clone()),
        None => c.clone(),
    };
    let tz = crew
        .as_ref()
        .and_then(Weak::upgrade)
        .map_or(chrono_tz::UTC, |crew| crew.desk().timezone());
    let needs = |about: String| {
        let crew = crew.as_ref().and_then(Weak::upgrade);
        async move {
            match crew {
                Some(crew) => crew.still_needs(&about).await,
                None => true,
            }
        }
    };
    let now = store.now().await?;
    let rows = board::rows(store, &main, needs, now).await?;
    let exchanges: Vec<SessionMessage> = service
        .sessions
        .get(&c.id.to_string())?
        .map(|s| s.messages)
        .unwrap_or_default()
        .into_iter()
        .filter(exchanged)
        .collect();
    let cards = named(&rows, words);
    Ok([
        board::render(&rows, now, tz),
        Some(said(&exchanges, EXCHANGES_CHARS)),
        (!cards.is_empty()).then(|| {
            format!(
                "[What their words name, as its sessions' last turns]\n{}",
                cards.join("\n")
            )
        }),
        Some(waiting(words)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n"))
}

/// Whether `m` is the person's words to the boss or its reply to them, not
/// a notice it was given nor a note of its own.
fn exchanged(m: &SessionMessage) -> bool {
    let mark = m.desk.as_ref();
    match m.role {
        MessageRole::User => mark.is_none_or(|d| d.notice.is_none()),
        MessageRole::Assistant => mark.is_none_or(|d| !d.note),
        _ => false,
    }
}

/// The cards of the last turns of the lines of the board `words` name, by
/// their name or handle, the newest first.
fn named(rows: &[BoardRow], words: &[Heard]) -> Vec<String> {
    let said = words
        .iter()
        .map(|h| h.text.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    let mut named: Vec<_> = rows
        .iter()
        .filter_map(|r| r.turn.as_ref().map(|d| (r, d)))
        .filter(|(r, d)| {
            [
                r.name.trim_start_matches('#'),
                r.handle.as_str(),
                d.turn.facts.label.as_str(),
            ]
            .iter()
            .any(|name| name.chars().count() >= 3 && said.contains(&name.to_lowercase()))
        })
        .map(|(_, d)| d)
        .collect();
    named.sort_by(|a, b| b.turn.ended_at.cmp(&a.turn.ended_at));
    named.into_iter().take(NAMED).map(card_of).collect()
}

#[cfg(test)]
mod tests;
