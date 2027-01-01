//! What a boss's quick reply reads while its turn runs (DW-1180): its
//! family's situation board, the person's last words with it and its
//! replies, and the cards of the sessions and work their waiting words
//! name; in a thread of its DM, what was said there alone (DW-1362). Read
//! fresh from the store each time, on the replica running the turn.

use std::sync::{Arc, Weak};
use std::time::Duration;

use chrono::Utc;
use eyre::Result;
use workforce_common::channels::desk::{dm_thread_channel, DeskTarget};
use workforce_common::session::{MessageRole, Session, SessionMessage};

use super::board::{self, BoardRow};
use super::closing::BossTurn;
use super::digest::card_of;
use super::store::{Conversation, Holder, WorkItem};
use super::work::{self, asks};
use super::{person, Bosses};
use crate::desk_crew::CrewHub;
use crate::hub_core::live_turns::{Heard, Untaken};
use crate::quick_reply::{said, waiting, Context, QuickTo, QUICK_AFTER};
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

/// The quick replies of `turn`, `c`'s, live in `service`: each to what the
/// person said in one place, sent there.
pub(crate) struct Replies {
    pub bosses: Bosses,
    pub service: Arc<AgentService>,
    pub c: Conversation,
    /// The crew whose asks of the person they weigh as open, if any.
    pub crew: Option<Weak<CrewHub>>,
    /// Where `c`'s words go, by the thread of the DM they answer in.
    pub told: fn(&Conversation, Option<String>) -> DeskTarget,
    pub turn: Arc<BossTurn>,
    /// What the turn hasn't taken in.
    pub untaken: Untaken,
}

impl Replies {
    /// Sends them while the turn runs in `session_id`, until dropped.
    pub(crate) fn watched(self, session_id: &str) -> tokio_util::task::AbortOnDropHandle<()> {
        let (turn, untaken) = (Arc::clone(&self.turn), self.untaken.clone());
        if turn.heard_again() {
            let sessions = self.service.sessions.as_ref();
            for thread in turn.places() {
                let last = super::deliver::quick_replied(sessions, &self.c, thread.as_deref());
                if let Some(at) = last {
                    turn.replied_quickly(thread, at);
                }
            }
        }
        crate::quick_reply::watch_each(
            move || turn.places(),
            move |thread| self.to(thread),
            session_id.to_string(),
            untaken,
        )
    }

    /// Those to what the person said in `thread` of their DM, or the DM
    /// itself.
    fn to(&self, thread: Option<String>) -> QuickTo {
        let person = self.c.key.person.clone();
        QuickTo {
            service: Arc::clone(&self.service),
            person: person.clone(),
            target: Arc::new({
                let (c, told, thread) = (self.c.clone(), self.told, thread.clone());
                move || told(&c, thread.clone())
            }),
            words: Arc::new({
                let (turn, thread) = (Arc::clone(&self.turn), thread.clone());
                move |heard| {
                    heard
                        .external_id
                        .as_deref()
                        .and_then(|id| turn.person_words_in(id, thread.as_deref()))
                }
            }),
            held: Arc::new({
                let (turn, thread) = (Arc::clone(&self.turn), thread.clone());
                let untaken = self.untaken.clone();
                move || {
                    turn.waiting_words(&person, thread.as_deref(), &untaken.waiting(), Utc::now())
                }
            }),
            after: Arc::new({
                let (c, turn) = (self.c.clone(), Arc::clone(&self.turn));
                move |heard| after(&c, turn.spoken_in(heard.external_id.as_deref()))
            }),
            context: context(
                self.bosses.clone(),
                Arc::clone(&self.service),
                self.c.clone(),
                self.crew.clone(),
                thread.clone(),
            ),
            delivered: Arc::new({
                let turn = Arc::clone(&self.turn);
                move |at| turn.replied_quickly(thread.clone(), at)
            }),
        }
    }
}

/// What a quick reply in `c`, `service`'s, reads, to words said in `thread`
/// of its DM or the DM itself.
pub(crate) fn context(
    bosses: Bosses,
    service: Arc<AgentService>,
    c: Conversation,
    crew: Option<Weak<CrewHub>>,
    thread: Option<String>,
) -> Context {
    let thread = thread.or_else(|| person::own_thread(&c).map(str::to_string));
    Arc::new(move |_, words| {
        let (bosses, service, c, crew, thread) = (
            bosses.clone(),
            Arc::clone(&service),
            c.clone(),
            crew.clone(),
            thread.clone(),
        );
        Box::pin(async move {
            let asked = match thread {
                Some(parent) => asked_in_thread(&service, &c, &parent, &words),
                None => asked(&bosses, &service, &c, crew, &words).await,
            };
            asked
                .inspect_err(|e| tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's quick reply couldn't read where its work stands"))
                .ok()
        })
    })
}

/// What a quick reply to `words`, said in the thread of `c`'s DM on its row
/// `parent`, reads: what was said there, and the words, which quote the
/// message the thread is on. Nothing of the DM nor of another thread.
fn asked_in_thread(
    service: &AgentService,
    c: &Conversation,
    parent: &str,
    words: &[Heard],
) -> Result<String> {
    let sessions = service.sessions.as_ref();
    let thread = match sessions.find(&dm_thread_channel(parent), &c.key.person)? {
        Some(head) => sessions.get(&head.id)?,
        None => None,
    };
    let exchanges = exchanges(thread, |_| true);
    Ok(format!(
        "{}\n\n{}",
        said(&exchanges, EXCHANGES_CHARS),
        waiting(words)
    ))
}

/// What a quick reply to `words`, said in `c`'s DM, reads, nothing of a
/// thread's in it.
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
    let items = store.items(main.id, false).await?;
    let threads: Vec<&WorkItem> = items.iter().filter(|i| from_thread(i, &items)).collect();
    let rows: Vec<BoardRow> = board::rows(store, &main, needs, now)
        .await?
        .into_iter()
        .filter(|r| !threads.iter().any(|item| is_for(r, item)))
        .collect();
    let exchanges = exchanges(service.sessions.get(&c.id.to_string())?, in_dm);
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

/// What the person and the boss said to each other in `session`, of the
/// messages `kept`.
fn exchanges(
    session: Option<Session>,
    kept: impl Fn(&SessionMessage) -> bool,
) -> Vec<SessionMessage> {
    session
        .map(|s| s.messages)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| exchanged(m) && kept(m))
        .collect()
}

/// Whether `m` is the person's words to the boss or its reply to them, not
/// a round or a notice it was given, which may hold words said elsewhere,
/// nor a note of its own.
fn exchanged(m: &SessionMessage) -> bool {
    let mark = m.desk.as_ref();
    match m.role {
        MessageRole::User => {
            mark.is_none_or(|d| d.notice.is_none())
                && !crate::desk_surface::hub_note(m.content.trim())
        }
        MessageRole::Assistant => mark.is_none_or(|d| !d.is_aside() && !d.is_shown_only()),
        _ => false,
    }
}

/// Whether `m`, a message of the DM, is of the DM itself: neither a copy of
/// one in a thread nor the one that started a thread, answered there.
fn in_dm(m: &SessionMessage) -> bool {
    m.desk
        .as_ref()
        .is_none_or(|d| d.thread_of.is_none() && !d.starts_thread)
}

/// Whether `item`, one of `items`, is what the person asked in a thread, or
/// work under it.
fn from_thread(item: &WorkItem, items: &[WorkItem]) -> bool {
    std::iter::successors(Some(item), |i| {
        items.iter().find(|above| Some(above.id) == i.parent)
    })
    .take(items.len())
    .any(|i| asks::thread(i).is_some())
}

/// Whether `row`, a line of the board, is for `item`: the item, the helper
/// on it, the session that holds it or one at work for it.
fn is_for(row: &BoardRow, item: &WorkItem) -> bool {
    let holder = match item.holder {
        Holder::Session(session) => Some(session),
        _ => None,
    };
    row.handle.ends_with(&work::handle(item.id))
        || item
            .work
            .iter()
            .filter_map(|w| board::session_of(&w.session))
            .chain(holder)
            .any(|session| session.to_string() == row.handle)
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
