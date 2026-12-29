//! What the person says from a phone to an agent whose DM runs in turns of
//! its own. A phone that may run things says it into the turn running, as
//! the person's computer does; one that may not waits for a turn of its own,
//! which is what holds the agent to what that phone may have done. The
//! messages waiting on a DM each get their turn in the order they came, and
//! one sent again while it waits is the same message.
//!
//! Whether the phone still reaches the agent is looked at again. For a
//! message with a turn of its own: as that turn is about to begin, once more
//! when it has the DM, and last just before the message is kept there. For
//! one offered to the turn running: as it is offered, and each time that
//! turn's run is about to take it in or, the run having ended without an
//! answer, just before it is kept ([`super::phone_intake`]). A message that
//! turn didn't have is looked at again here once the turn is over: it is
//! said in a turn of its own, or its sender is told why not.
//!
//! What waits is kept in this process alone: its sender is told it isn't
//! kept yet, and sends it again until it is.

use std::collections::HashMap;
use std::sync::Arc;

use eyre::Result;
use futures::FutureExt;
use tokio::sync::{watch, Mutex};
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::SessionStore;
use workforce_desk::phone::{self, speaking, Allowed};

use super::deliver::{theirs_mark, told_when_asked};
use super::CrewHub;
use crate::desk_phones::reach::{Reach, Unreached};
use crate::hub_core::live_turns::TurnBusy;
use crate::live_turns::Unfreed;
use crate::serve::{chat_turn, AgentService};
use crate::shutdown::Settling;
use crate::turn_loop::kept_if::Look;

/// The most messages one DM has waiting.
const WAITING_MAX: usize = 20;
/// How many sessions before a DM's own a message sent again is looked for
/// in: it was sent moments ago, or while the phone was offline.
const EARLIER_SESSIONS: usize = 5;

/// Where a message from a phone is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Said {
    Waiting,
    /// In the DM.
    Kept,
    /// Its phone no longer reaches the agent.
    Refused(Unreached),
    /// It couldn't be said.
    Lost,
}

/// The messages phones sent each DM (an agent's, with its person) that
/// aren't answered yet.
pub(super) type PhoneLines = parking_lot::Mutex<HashMap<(String, String), Line>>;

/// One DM's.
#[derive(Default)]
pub(super) struct Line {
    /// Held by the one whose turn is next or runs: fair, so the rest go in
    /// the order they came.
    turn: Arc<Mutex<()>>,
    /// Each by the mark it is kept under.
    said: HashMap<String, watch::Receiver<Said>>,
}

/// One message's place in its DM's line, given up when this is dropped.
struct Place {
    crew: Arc<CrewHub>,
    dm: (String, String),
    mark: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut lines = self.crew.phone_lines.lock();
        if let Some(line) = lines.get_mut(&self.dm) {
            line.said.remove(&self.mark);
            if line.said.is_empty() {
                lines.remove(&self.dm);
            }
        }
    }
}

/// Whether the DM `head`, or a session it went on from lately, holds the
/// message kept under `mark`, for a turn of it: not a row that only shows
/// it, as a boss's conversation keeps before it is given it.
pub(crate) fn holds(sessions: &dyn SessionStore, head: &str, mark: &str) -> Result<bool> {
    let mut next = sessions.get(head)?;
    for _ in 0..=EARLIER_SESSIONS {
        let Some(session) = next else {
            return Ok(false);
        };
        if session.messages.iter().any(|m| m.asks(mark)) {
            return Ok(true);
        }
        // Asked which of them a turn has only for the few it has at all.
        if sessions.archived_as(&session.id, mark)? {
            let (agent, owner) = (&session.agent_id, &session.owner);
            let asked = sessions.archive_asks(agent, owner, &session.channel, mark)?;
            if asked.is_some() {
                return Ok(true);
            }
        }
        next = match session.prev_session_id() {
            Some(earlier) => sessions.get(earlier)?,
            None => None,
        };
    }
    Ok(false)
}

/// Whether the DM of `owner` with the agent of `service` holds the message
/// kept under `mark`.
fn dm_holds(service: &AgentService, owner: &str, mark: &str) -> Result<bool> {
    let sessions = service.sessions.as_ref();
    let dm = sessions.get_or_create(DESK_CHANNEL, owner, service.agent_id.as_str())?;
    holds(sessions, &dm.id, mark)
}

/// A message from a phone on its way to an agent.
struct Message<'a> {
    service: &'a Arc<AgentService>,
    owner: &'a str,
    phone: Uuid,
    id: &'a str,
    mark: &'a str,
    text: &'a str,
}

impl Message<'_> {
    fn held(&self) -> Result<bool> {
        dm_holds(self.service, self.owner, self.mark)
    }
}

impl CrewHub {
    /// Where the message `id` that `owner` sent the agent of `service` from
    /// `phone` is, as that changes, when it came before: on its way through
    /// this copy of the hub, or in the DM. None for one that is new here.
    pub(crate) fn phone_sent(
        &self,
        service: &AgentService,
        owner: &str,
        phone: Uuid,
        id: Uuid,
    ) -> Result<Option<watch::Receiver<Said>>> {
        let mark = theirs_mark(Some(phone), &id.to_string());
        let dm = (service.agent_id.as_str().to_string(), owner.to_string());
        let on_its_way = self
            .phone_lines
            .lock()
            .get(&dm)
            .and_then(|line| line.said.get(&mark).cloned());
        if on_its_way.is_some() {
            return Ok(on_its_way);
        }
        let held = dm_holds(service, owner, &mark)?;
        Ok(held.then(|| watch::channel(Said::Kept).1))
    }

    /// Has the agent of `service` answer `text`, which `owner` sent it from
    /// `phone` as message `id`: where it is, as that changes. One already on
    /// its way is that one. None when too many wait on its DM.
    pub(crate) fn phone_said(
        &self,
        service: Arc<AgentService>,
        owner: String,
        phone: Uuid,
        id: Uuid,
        text: String,
    ) -> Option<watch::Receiver<Said>> {
        let id = id.to_string();
        let mark = theirs_mark(Some(phone), &id);
        let dm = (service.agent_id.as_str().to_string(), owner.clone());
        let (at, seen) = watch::channel(Said::Waiting);
        let turn = {
            let mut lines = self.phone_lines.lock();
            let line = lines.entry(dm.clone()).or_default();
            if let Some(on_its_way) = line.said.get(&mark) {
                return Some(on_its_way.clone());
            }
            if line.said.len() >= WAITING_MAX {
                return None;
            }
            line.said.insert(mark.clone(), seen.clone());
            Arc::clone(&line.turn)
        };
        let crew = self.me();
        let place = Place {
            crew: Arc::clone(&crew),
            dm,
            mark: mark.clone(),
        };
        let settling = Settling::begin();
        tokio::spawn(speaking(Some(phone), async move {
            let _held = (settling, place);
            let message = Message {
                service: &service,
                owner: &owner,
                phone,
                id: &id,
                mark: &mark,
                text: &text,
            };
            let unsaid = match crew.phone_answered(&message, &turn, &at).await {
                Ok(()) => Said::Lost,
                Err(e) => {
                    tracing::warn!(agent_id = %service.agent_id, error = %format!("{e:#}"), "a phone's message to an agent wasn't answered");
                    let unreached = e.downcast_ref::<Unreached>();
                    unreached.cloned().map_or(Said::Lost, Said::Refused)
                }
            };
            at.send_if_modified(|at| {
                let waited = *at == Said::Waiting;
                if waited {
                    *at = unsaid;
                }
                waited
            });
        }));
        Some(seen)
    }

    /// Has `message` answered: in the turn running when its phone may run
    /// things, else, or when that turn never read it, in one of its own once
    /// it is its `turn` and the DM is free. One the DM holds isn't said
    /// again, nor any whose phone no longer reaches the agent.
    async fn phone_answered(
        &self,
        message: &Message<'_>,
        turn: &Mutex<()>,
        at: &watch::Sender<Said>,
    ) -> Result<()> {
        if message.held()? {
            at.send_replace(Said::Kept);
            return Ok(());
        }
        let mut taken = self.phone_steers(message).await?;
        let _turn = tokio::select! {
            () = self.state.drain_token.cancelled() => return Err(Unfreed::Stopped.into()),
            turn = turn.lock() => turn,
        };
        self.run_dm_turn_queued(message.service, message.owner, move || {
            // In the turn that runs: nothing to do before it ends.
            let waits = std::mem::take(&mut taken);
            async move {
                if waits {
                    return Err(TurnBusy.into());
                }
                if message.held()? {
                    at.send_replace(Said::Kept);
                    return Ok(());
                }
                if self.phone_steers(message).await? {
                    return Err(TurnBusy.into());
                }
                // A turn on another copy may have taken it in, saved it and
                // ended since.
                if message.held()? {
                    at.send_replace(Said::Kept);
                    return Ok(());
                }
                let (asked, heard) = tokio::sync::oneshot::channel();
                let turn = told_when_asked(
                    asked,
                    chat_turn(self.run_dm_turn_as(
                        message.service,
                        message.owner,
                        message.text,
                        message.id.to_string(),
                    )),
                );
                let told = async {
                    if heard.await.is_ok() {
                        at.send_replace(Said::Kept);
                    }
                };
                tokio::join!(turn, told).0.map(drop)
            }
        })
        .await
    }

    /// Offers `message` to the turn running in its DM, when its phone may
    /// run things: whether that turn has it. An error, [`Unreached`], when
    /// the agent doesn't take the phone's messages now.
    async fn phone_steers(&self, message: &Message<'_>) -> Result<bool> {
        let allowed = self.phone_reaches(message.service, message.phone).await?;
        Ok(allowed.may_run
            && self
                .offered(message.service, message.owner, message.mark, message.text)
                .await)
    }

    /// What `phone` may do, read now, when the agent of `service` takes its
    /// messages; else why not.
    pub(crate) async fn phone_reaches(
        &self,
        service: &AgentService,
        phone: Uuid,
    ) -> Result<Allowed, Unreached> {
        let holds = crate::desk_phones::holds(&self.state);
        let allowed = phone::allowed(&self.desk, phone, &holds)
            .await
            .map_err(Unreached::Refused)?;
        Reach::new(&self.state, self, &allowed).talks_with(service.agent_id.as_str())?;
        Ok(allowed)
    }

    /// [`Self::phone_reaches`] as the look a turn's message is kept by.
    pub(super) fn phone_look(&self, service: &Arc<AgentService>, phone: Uuid) -> Look {
        let (crew, service) = (self.me(), Arc::clone(service));
        Arc::new(move || {
            let (crew, service) = (Arc::clone(&crew), Arc::clone(&service));
            async move {
                crew.phone_reaches(&service, phone).await?;
                Ok(())
            }
            .boxed()
        })
    }
}

#[cfg(test)]
mod tests {
    use workforce_common::channels::desk::DeskMark;
    use workforce_common::session::{JsonlSessionStore, SessionMessage};

    use super::*;

    /// A message sent again is found once its session went on without it,
    /// or into another.
    #[test]
    fn a_message_is_held_in_the_archive_and_in_the_sessions_before() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = JsonlSessionStore::new(dir.path()).unwrap();
        let first = sessions.get_or_create(DESK_CHANNEL, "sam", "desk").unwrap();
        let held = |head: &str| holds(&sessions, head, "m1").unwrap();
        assert!(!held(&first.id));
        let said = SessionMessage::user("Don't merge that.", Some("m1"), None, None);
        sessions.append_to_archive(&first.id, &said).unwrap();
        assert!(held(&first.id), "though its live messages lost it");

        let mut next = sessions.get_or_create("cli", "sam", "desk").unwrap();
        assert!(!held(&next.id));
        next.set_prev_session_id(&first.id);
        sessions.save(&next).unwrap();
        assert!(held(&next.id));
        assert!(!holds(&sessions, &next.id, "m2").unwrap());

        // Only shown there, no turn has it.
        let mut shown = SessionMessage::user("Merge it.", Some("m3"), None, None);
        shown.desk = Some(DeskMark {
            noticed: true,
            ..DeskMark::default()
        });
        next.messages.push(shown.clone());
        sessions.save(&next).unwrap();
        sessions.append_to_archive(&next.id, &shown).unwrap();
        assert!(!holds(&sessions, &next.id, "m3").unwrap());
    }
}
