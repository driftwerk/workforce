//! A session asked to close or stop whose process hasn't ended yet, kept so
//! that a hub started meanwhile still does it. Saved before the process is
//! told to end, and let go of once the record of its end is written or the
//! session is started again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{finish, Desk, HeldSet, Persist, State};
use crate::holder::Held;
use crate::model::{Engine, Origin, SessionRecord, SessionState};
use crate::pty::Pty;
use crate::store::DeskStore;

/// What the keys they are kept under begin with, one for each session
/// ([`DeskStore::state`]).
const KEPT: &str = "sessions.end_asked.";

/// Where what was asked of session `id` is kept.
pub(super) fn key(id: Uuid) -> String {
    format!("{KEPT}{id}")
}

/// What the last hub was asked to close or stop and didn't record as ended.
/// An error when it can't be read: those sessions would run again.
pub(super) async fn kept(store: &DeskStore) -> eyre::Result<HashMap<Uuid, EndAsked>> {
    let listed = store.list_state(KEPT, true).await?;
    Ok(listed
        .into_iter()
        .filter_map(|e| {
            let id = e.key.strip_prefix(KEPT)?.parse::<Uuid>().ok()?;
            match serde_json::from_value::<EndAsked>(e.value?) {
                Ok(asked) => Some((id, asked)),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "what was asked of a session's end can't be read");
                    None
                }
            }
        })
        .collect())
}

/// How long a session's end waits for its request to be saved: past it, or
/// when it can't be, the session ends all the same.
const KEPT_WITHIN: Duration = Duration::from_secs(1);

/// What was asked of a session, and of which of its processes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct EndAsked {
    /// To close it; else to stop it.
    pub(super) close: bool,
    /// The holder's terminal its process runs in; none for the hub's own
    /// child, which ends with the hub.
    pub(super) terminal: Option<Uuid>,
    pub(super) at: DateTime<Utc>,
}

/// What a hub that starts does with the requests the last one left.
#[derive(Default)]
pub(super) struct LeftAsked {
    /// The sessions to record as closed or stopped.
    pub(super) ending: HashSet<Uuid>,
    /// Those whose process is still there, or may be.
    there: HashSet<Uuid>,
    /// Those asked of a process the session no longer runs in.
    dropped: Vec<Uuid>,
}

impl LeftAsked {
    /// Sorts `asked` by what the holder still has, taking the processes to
    /// end out of `held` so they aren't taken back. A session started again
    /// since it was asked (under a hub that knew nothing of the request) is
    /// left as it is, and its request dropped.
    pub(super) fn sort(asked: &mut HashMap<Uuid, EndAsked>, held: &mut HeldSet) -> Self {
        let mut left = Self::default();
        asked.retain(|id, a| {
            let started_since = held
                .sessions
                .get(id)
                .is_some_and(|h| Some(h.id) != a.terminal)
                || held
                    .strays
                    .iter()
                    .any(|h| Some(h.id) != a.terminal && ran_since(h, *id, a.at));
            if started_since {
                left.dropped.push(*id);
                return false;
            }
            if held.sessions.remove(id).is_some() || (held.unread && a.terminal.is_some()) {
                left.there.insert(*id);
            }
            true
        });
        left
    }

    /// Whether `r`, whose end was asked, is to be recorded so: not one that
    /// runs in a terminal now, unless the process asked to end is there.
    pub(super) fn ends(&mut self, r: &SessionRecord) -> bool {
        let ends =
            self.there.contains(&r.id) || (r.origin == Origin::Desk && r.terminal_id.is_none());
        if ends {
            self.ending.insert(r.id);
        }
        ends
    }
}

/// Whether `h` is a process of session `id` started after `at`.
fn ran_since(h: &Held, id: Uuid, at: DateTime<Utc>) -> bool {
    let started = h
        .meta
        .get("startedAt")
        .and_then(|v| serde_json::from_value::<DateTime<Utc>>(v.clone()).ok());
    h.meta["kind"].as_str() == Some("session")
        && h.meta["session"].as_str() == Some(id.to_string().as_str())
        && started.is_some_and(|started| started > at)
}

/// Waits, for at most [`KEPT_WITHIN`], until what was asked of `id` is saved.
async fn until_kept(id: Uuid, kept: oneshot::Receiver<()>) {
    match tokio::time::timeout(KEPT_WITHIN, kept).await {
        Ok(Ok(())) => {}
        Ok(_) => {
            tracing::warn!(session = %id, "couldn't save what was asked of a session's end; going on")
        }
        Err(_) => {
            tracing::warn!(session = %id, "saving what was asked of a session's end is slow; going on")
        }
    }
}

impl Desk {
    /// Sends what is asked of `id` now to be saved, in the order of Desk's
    /// other saves: called with Desk's state held, so no older one is
    /// written last. What it returns hears once it is written.
    fn save_end_asked(&self, st: &State, id: Uuid) -> oneshot::Receiver<()> {
        let (done, kept) = oneshot::channel();
        let asked = st.end_asked.get(&id).cloned();
        self.persist(Persist::EndAsked(id, asked, Some(done)));
        kept
    }

    /// Keeps that session `id`, whose process runs in `terminal`, was asked
    /// to close, or to stop; what says when it is saved. A close stays one
    /// when a stop is asked after it.
    pub(super) fn ask_end(
        &self,
        st: &mut State,
        id: Uuid,
        close: bool,
        terminal: Option<Uuid>,
    ) -> oneshot::Receiver<()> {
        let close = close
            || st
                .end_asked
                .get(&id)
                .is_some_and(|a| a.close && a.terminal == terminal);
        let at = Utc::now();
        st.end_asked.insert(
            id,
            EndAsked {
                close,
                terminal,
                at,
            },
        );
        self.save_end_asked(st, id)
    }

    /// Ends `id`'s process once what was asked is saved. By itself: a caller
    /// that goes away leaves no session asked to end and never told.
    /// What it returns is told once the wait is over.
    pub(super) fn end_once_kept(
        &self,
        id: Uuid,
        pty: Arc<Pty>,
        kept: oneshot::Receiver<()>,
    ) -> oneshot::Receiver<()> {
        let (told, waited) = oneshot::channel();
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            pty.kill();
            return waited;
        };
        let desk = self.clone();
        rt.spawn(async move {
            until_kept(id, kept).await;
            let _ = told.send(());
            pty.kill();
            desk.stop_firmly(id, &pty);
        });
        waited
    }

    /// [`Self::end_once_kept`] for a session this stopping hub has let go
    /// of, whose process the holder may still run in `terminal`. The next
    /// hub records it.
    pub(super) fn end_let_go(
        &self,
        id: Uuid,
        terminal: Option<Uuid>,
        kept: oneshot::Receiver<()>,
    ) -> oneshot::Receiver<()> {
        let (told, waited) = oneshot::channel();
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return waited;
        };
        let desk = self.clone();
        rt.spawn(async move {
            until_kept(id, kept).await;
            let _ = told.send(());
            let Some(terminal) = terminal else { return };
            if let Err(e) = desk.end_held_in(id, Some(terminal)).await {
                tracing::warn!(session = %id, error = %e, "a session stopped as the hub stops wasn't ended; left for the next hub");
            }
        });
        waited
    }

    /// Keeps that `id` was asked to close, for the process the holder runs
    /// for it and this hub doesn't hold.
    pub(super) async fn ask_close_held(&self, id: Uuid) {
        let Some(holder) = self.holder().await else {
            return;
        };
        let Ok(held) = Self::held_running(&holder, id).await else {
            return;
        };
        let Some(h) = held.first() else { return };
        let kept = self.ask_end(&mut self.0.state.lock(), id, true, Some(h.id));
        until_kept(id, kept).await;
    }

    /// Lets go of what was asked of `id`, when it is what `of` says: called
    /// once the change that records its end is sent, which is written first.
    pub(super) fn end_asked_done(&self, id: Uuid, of: impl FnOnce(&EndAsked) -> bool) {
        let mut st = self.0.state.lock();
        if st.end_asked.get(&id).is_some_and(of) {
            self.end_asked_gone(&mut st, id);
        }
    }

    /// Lets go of what was asked of `id`, if anything was, with Desk's state
    /// already held.
    pub(super) fn end_asked_gone(&self, st: &mut State, id: Uuid) {
        if st.end_asked.remove(&id).is_some() {
            drop(self.save_end_asked(st, id));
        }
    }

    /// `id` is about to be started again: what was asked of its process
    /// before is not asked of the next.
    pub(super) async fn end_asked_over(&self, id: Uuid) {
        let kept = {
            let mut st = self.0.state.lock();
            if st.end_asked.remove(&id).is_none() {
                return;
            }
            self.save_end_asked(&st, id)
        };
        until_kept(id, kept).await;
    }

    /// At start: records the sessions the last hub was asked to close or
    /// stop as closed or stopped, and ends what still runs of them.
    pub(super) fn end_left_asked(&self, left: LeftAsked) {
        let asked = {
            let st = self.0.state.lock();
            for id in &left.dropped {
                drop(self.save_end_asked(&st, *id));
            }
            st.end_asked.clone()
        };
        for (id, a) in asked {
            let there = left.there.contains(&id);
            if left.ending.contains(&id) {
                self.change(id, |r, _| {
                    r.state = match a.close {
                        true => finish::closed(finish::Finish::Ended),
                        false => SessionState::Stopped,
                    };
                    r.restore_offer = false;
                    if there {
                        // The holder's process, so Desk's.
                        r.origin = Origin::Desk;
                        r.external_pid = None;
                    }
                });
            }
            match a.terminal.filter(|_| there) {
                Some(terminal) => {
                    tokio::spawn(self.clone().end_left_there(id, terminal));
                }
                None => self.end_asked_done(id, |_| true),
            }
        }
    }

    /// Ends the process in `terminal` that `id` was asked to end with before
    /// this hub started; the request is kept until it has ended.
    async fn end_left_there(self, id: Uuid, terminal: Uuid) {
        if self.holder().await.is_none() {
            tracing::warn!(session = %id, "no PTY holder to end a closed or stopped session's process with; left for the next start");
            return;
        }
        if let Err(e) = self.end_held_in(id, Some(terminal)).await {
            tracing::warn!(session = %id, error = %e, "a closed or stopped session's process wasn't ended; left for the next start");
            return;
        }
        {
            let lock = self.run_lock(id);
            let _ending = lock.lock().await;
            let (again, engine) = {
                let st = self.0.state.lock();
                (
                    st.live.contains_key(&id) || st.starting.contains(&id),
                    st.records.get(&id).map(|r| r.engine),
                )
            };
            if !again {
                if engine == Some(Engine::Devin) {
                    self.devin_ended(id).await;
                }
                self.claude_ended(id);
            }
        }
        self.end_asked_done(id, |a| a.terminal == Some(terminal));
    }
}
