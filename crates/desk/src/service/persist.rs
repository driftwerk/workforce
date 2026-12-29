//! What Desk's changes write to its registry: queued as they are made,
//! under the lock they are made under, and written one at a time in that
//! order.
//!
//! A write the database gives up for a moment's reason holds the queue and
//! is tried again, so nothing newer is written before it. One it refuses is
//! kept beside the queue, which goes on, and tried again until it is
//! written or a newer write takes its place.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::Result;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use uuid::Uuid;

use super::terminals::TerminalRecord;
use super::{asks, lifecycle, Desk, DeskError, YOU};
use crate::boss_notice::SessionChange;
use crate::crew::Event;
use crate::floor::{TurnLog, TurnOp};
use crate::given::Given;
use crate::model::{Engine, SessionRecord};
use crate::store::DeskStore;

pub(super) enum Persist {
    Terminal(Box<TerminalRecord>),
    DeleteTerminal(Uuid),
    /// A session's record, with what its change tells the bosses that hear
    /// of it ([`crate::boss_notice`]).
    Put(Box<SessionRecord>, Option<Box<SessionChange>>),
    /// A session's record its caller waits on: tried once, and its caller
    /// told how it went. Not written once nobody waits.
    Now(Box<SessionRecord>, oneshot::Sender<Result<()>>),
    /// A session is about to be written down: nothing sent before this
    /// deletes it. Its caller hears once that is so.
    Begins(Uuid, oneshot::Sender<()>),
    /// The record of a session that never ran goes, its caller told once
    /// that is written.
    Delete(Uuid, Option<oneshot::Sender<()>>),
    /// A session was closed, or runs again when not: its tickets say so
    /// ([`DeskStore::close_session_tickets`]), and a closed one's boss's
    /// word that its work is done goes ([`DeskStore::said_done_forget`]).
    Closed(Uuid, bool),
    Attention(Uuid, DateTime<Utc>),
    /// Sessions forgotten with all Activity says of them and how far they
    /// were read, and the CLI sessions of those removed hidden, in one
    /// transaction; `done` hears whether it was written, and one it hears
    /// was not is never written later.
    Forget {
        ids: Vec<Uuid>,
        hidden: Vec<lifecycle::Hidden>,
        /// Whether what Desk remembers of them goes too.
        memory: crate::memory_store::Memory,
        done: Option<oneshot::Sender<bool>>,
    },
    Unhide(Engine, String),
    Event(Box<Event>),
    Turn(Box<TurnOp>),
    /// Who gave a session a prompt that was typed into it.
    Given(Uuid, Box<Given>),
    /// A session was seen to have a prompt, by its digest.
    Heard(Uuid, Vec<u8>, DateTime<Utc>),
    /// What a session asks the person now (nothing: it asks nothing).
    Asks(Uuid, Vec<asks::KeptAsk>),
    /// Told once everything sent before it was tried: whether all of it is
    /// written.
    Flush(oneshot::Sender<bool>),
}

impl Persist {
    /// The session whose state this writes.
    fn session(&self) -> Option<Uuid> {
        match self {
            Self::Put(r, _) | Self::Now(r, _) => Some(r.id),
            Self::Closed(id, _) | Self::Attention(id, _) | Self::Asks(id, _) => Some(*id),
            _ => None,
        }
    }

    fn terminal(&self) -> Option<Uuid> {
        match self {
            Self::Terminal(t) => Some(t.id),
            Self::DeleteTerminal(id) => Some(*id),
            _ => None,
        }
    }

    /// Whether this takes the place of `old`, sent before it.
    fn replaces(&self, old: &Self) -> bool {
        match (self, old) {
            (Self::Put(r, _) | Self::Now(r, _), Self::Put(o, _)) => r.id == o.id,
            (Self::Closed(id, _), Self::Closed(o, _))
            | (Self::Attention(id, _), Self::Attention(o, _))
            | (Self::Asks(id, _), Self::Asks(o, _)) => id == o,
            (Self::Unhide(engine, cli), Self::Unhide(e, c)) => engine == e && cli == c,
            (Self::Terminal(_) | Self::DeleteTerminal(_), _) => self.terminal() == old.terminal(),
            (Self::Delete(id, _), _) => old.session() == Some(*id),
            (Self::Forget { ids, .. }, _) => old.session().is_some_and(|s| ids.contains(&s)),
            _ => false,
        }
    }

    /// Tells who waits on it that it is written.
    fn written(self) {
        match self {
            Self::Begins(_, done) | Self::Delete(_, Some(done)) => {
                let _ = done.send(());
            }
            Self::Forget {
                done: Some(done), ..
            } => {
                let _ = done.send(true);
            }
            _ => {}
        }
    }

    /// What is kept of it, refused, to be tried again: what says how
    /// something is now. The rest are lines of a log, each of its own.
    fn refused(self) -> Option<Self> {
        match self {
            Self::Forget {
                ids,
                hidden,
                memory,
                done,
            } => {
                // Who hears it wasn't written goes by that, so it stands.
                let heard = done.is_some_and(|done| done.send(false).is_ok());
                (!heard).then_some(Self::Forget {
                    ids,
                    hidden,
                    memory,
                    done: None,
                })
            }
            Self::Delete(id, _) => Some(Self::Delete(id, None)),
            Self::Now(..)
            | Self::Begins(..)
            | Self::Event(_)
            | Self::Turn(_)
            | Self::Given(..)
            | Self::Heard(..)
            | Self::Flush(_) => None,
            op => Some(op),
        }
    }
}

/// How long a caller waits for what it sent to be written.
const NOW_WAIT: Duration = Duration::from_secs(30);

impl Desk {
    pub(super) fn persist(&self, op: Persist) {
        let _ = self.0.persist.send(op);
    }

    /// Waits until everything queued so far is written, `within` at most:
    /// whether all of it is. What the database refuses is tried once more.
    pub async fn flush(&self, within: Duration) -> bool {
        let (done, wrote) = oneshot::channel();
        self.persist(Persist::Flush(done));
        matches!(tokio::time::timeout(within, wrote).await, Ok(Ok(true)))
    }

    /// Returns once the queue has been through everything sent to be written
    /// so far, refused or not; fails the test when that takes over 30
    /// seconds.
    #[cfg(test)]
    pub(super) async fn persisted(&self) {
        let (done, wrote) = oneshot::channel();
        self.persist(Persist::Flush(done));
        tokio::time::timeout(Duration::from_secs(30), wrote)
            .await
            .expect("Desk's queued saves weren't through after 30 seconds")
            .expect("Desk's save queue ended before its saves were through");
    }

    /// Writes session `id`'s record as it is now, in its place among its
    /// other writes, and says how that went. One that failed may still have
    /// been written: the caller has it deleted
    /// ([`Self::delete_record`]) once it let go of the session.
    pub(super) async fn save_now(&self, id: Uuid) -> Result<(), DeskError> {
        let (done, wrote) = oneshot::channel();
        {
            // Sent under the lock its changes are, so none is overtaken.
            let st = self.0.state.lock();
            let r = st.records.get(&id).ok_or(DeskError::NotFound)?;
            self.persist(Persist::Now(Box::new(r.clone()), done));
        }
        match tokio::time::timeout(NOW_WAIT, wrote).await {
            Ok(Ok(wrote)) => wrote.map_err(DeskError::Internal),
            _ => Err(DeskError::Internal(eyre::eyre!(
                "the session couldn't be written down in time"
            ))),
        }
    }

    /// Waits until no delete left by an earlier start of session `id` that
    /// failed can still come: what this one writes beside the queue (its
    /// charge) is spared.
    pub(super) async fn begins(&self, id: Uuid) -> Result<(), DeskError> {
        let (done, ready) = oneshot::channel();
        self.persist(Persist::Begins(id, done));
        match tokio::time::timeout(NOW_WAIT, ready).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(DeskError::Internal(eyre::eyre!(
                "Desk's registry can't be written now"
            ))),
        }
    }

    /// Whether a removal was written, as `written` hears. One late is still
    /// written once it can be.
    pub(super) async fn removal_written(written: oneshot::Receiver<bool>) -> bool {
        matches!(tokio::time::timeout(NOW_WAIT, written).await, Ok(Ok(true)))
    }

    /// Deletes the record of a session that never ran, after what was sent
    /// of it before.
    pub(super) async fn delete_record(&self, id: Uuid) {
        let (done, wrote) = oneshot::channel();
        self.persist(Persist::Delete(id, Some(done)));
        // Late or refused, it is still tried until it is written.
        let _ = tokio::time::timeout(NOW_WAIT, wrote).await;
    }
}

/// The first and longest wait before a held write is tried again: the
/// longest well within what the hub's stop gives [`Desk::flush`].
const HELD_WAITS: (Duration, Duration) = (Duration::from_millis(100), Duration::from_secs(2));
/// How often a held write is tried before the database is asked whether it
/// answers at all: one that does refuses this write alone.
const HELD_TRIES: u32 = 15;
/// The first and longest wait before refused writes are tried again.
const REFUSED_WAITS: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));

/// Writes what Desk's changes send, in order.
pub(super) struct Writer {
    store: Arc<DeskStore>,
    turns: Option<Arc<dyn TurnLog>>,
    /// Refused, each the latest of its kind for what it is of, oldest first.
    refused: Vec<Persist>,
}

impl Writer {
    pub(super) fn new(store: Arc<DeskStore>, turns: Option<Arc<dyn TurnLog>>) -> Self {
        Self {
            store,
            turns,
            refused: Vec::new(),
        }
    }

    pub(super) async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Persist>) {
        let mut wait = REFUSED_WAITS.0;
        let mut again = Instant::now() + wait;
        loop {
            if self.refused.is_empty() {
                wait = REFUSED_WAITS.0;
                again = Instant::now() + wait;
            }
            tokio::select! {
                op = rx.recv() => match op {
                    Some(op) => self.take(op).await,
                    None => return,
                },
                () = tokio::time::sleep_until(again), if !self.refused.is_empty() => {
                    self.try_refused(None).await;
                    wait = (wait * 2).min(REFUSED_WAITS.1);
                    again = Instant::now() + wait;
                }
            }
        }
    }

    async fn take(&mut self, op: Persist) {
        if matches!(&op, Persist::Now(_, done) if done.is_closed()) {
            return;
        }
        self.overrule(&op);
        match &op {
            Persist::Flush(_) => self.try_refused(None).await,
            // What was refused of its session goes before it, if it can now.
            _ => {
                if let Some(id) = op.session() {
                    self.try_refused(Some(id)).await;
                }
            }
        }
        let wrote = match self.waits_for_record(&op) {
            true => Err(eyre::eyre!("its session's record isn't written yet")),
            false => self.write(&op).await,
        };
        if wrote.is_ok() {
            self.refused.retain(|old| !op.replaces(old));
        }
        let op = match op {
            Persist::Flush(done) => {
                let _ = done.send(self.refused.is_empty());
                return;
            }
            Persist::Now(_, done) => {
                let _ = done.send(wrote);
                return;
            }
            op => op,
        };
        match wrote {
            Ok(()) => op.written(),
            Err(e) => {
                // The whole chain: the outermost context alone ("saving desk
                // session") never says why.
                tracing::error!(error = format!("{e:#}"), "desk registry write failed");
                if let Some(op) = op.refused() {
                    self.keep(op);
                }
            }
        }
    }

    /// Has what was refused undo nothing of `op`, sent after it, however
    /// `op` itself goes.
    fn overrule(&mut self, op: &Persist) {
        match op {
            // Its session is there again: a delete meant the one before.
            Persist::Put(..) | Persist::Now(..) | Persist::Begins(..) => {
                let begun = match op {
                    Persist::Begins(id, _) => Some(*id),
                    _ => op.session(),
                };
                self.refused
                    .retain(|old| !matches!(old, Persist::Delete(id, _) if Some(*id) == begun));
            }
            // Tracked again: forgotten still, but not hidden.
            Persist::Unhide(engine, cli) => {
                for old in &mut self.refused {
                    if let Persist::Forget { hidden, .. } = old {
                        hidden.retain(|h| h.engine != *engine || h.cli_session_id != *cli);
                    }
                }
            }
            Persist::Forget { hidden, .. } => self.refused.retain(|old| {
                !matches!(old, Persist::Unhide(engine, cli)
                    if hidden.iter().any(|h| h.engine == *engine && h.cli_session_id == *cli))
            }),
            _ => {}
        }
    }

    /// Keeps `op`, refused, in the place of what it replaces.
    fn keep(&mut self, op: Persist) {
        let at = self
            .refused
            .iter()
            .position(|old| op.replaces(old))
            .unwrap_or(self.refused.len());
        self.refused.retain(|old| !op.replaces(old));
        self.refused.insert(at, op);
    }

    /// Whether `op` changes a record that was refused, so may not be there.
    fn waits_for_record(&self, op: &Persist) -> bool {
        let Persist::Attention(id, _) = op else {
            return false;
        };
        self.refused
            .iter()
            .any(|old| matches!(old, Persist::Put(r, _) if r.id == *id))
    }

    /// Tries what was refused again, oldest first: all of it, or what is
    /// of one session.
    async fn try_refused(&mut self, of: Option<Uuid>) {
        for op in std::mem::take(&mut self.refused) {
            let tried = (of.is_none() || op.session() == of) && !self.waits_for_record(&op);
            if !tried || self.apply(&op).await.is_err() {
                self.refused.push(op);
            }
        }
    }

    /// Writes `op`, again for as long as the database gives it up for a
    /// moment's reason.
    async fn write(&self, op: &Persist) -> Result<()> {
        let (mut wait, longest) = HELD_WAITS;
        let mut tries = 1;
        loop {
            let e = match self.apply(op).await {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            // A caller waiting on it hears how its one try went.
            if matches!(op, Persist::Now(..)) || !workforce_postgres::passes(&e) {
                return Err(e);
            }
            if tries >= HELD_TRIES && self.store.pool().ping().await.is_ok() {
                return Err(e);
            }
            if tries == 1 || tries % HELD_TRIES == 0 {
                tracing::warn!(
                    error = format!("{e:#}"),
                    tries,
                    "desk's registry can't be written now; trying again"
                );
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(longest);
            tries += 1;
        }
    }

    async fn apply(&self, op: &Persist) -> Result<()> {
        let store = &self.store;
        match op {
            Persist::Put(r, change) => store.put_noticed(r, change.as_deref()).await,
            Persist::Now(r, _) => store.put(r).await,
            Persist::Delete(id, _) => store.delete(*id).await,
            Persist::Closed(id, closed) => {
                store
                    .close_session_tickets(&id.to_string(), *closed)
                    .await?;
                match closed {
                    true => store.said_done_forget(*id).await,
                    false => Ok(()),
                }
            }
            Persist::Attention(id, at) => store.set_attention(*id, *at).await,
            Persist::Forget {
                ids,
                hidden,
                memory,
                ..
            } => store
                .remove_sessions(ids, hidden, YOU, *memory)
                .await
                .map(drop),
            Persist::Unhide(engine, cli) => store.unhide(*engine, cli).await,
            Persist::Event(e) => store.add_event(e).await,
            Persist::Terminal(t) => store.put_terminal(t).await,
            Persist::DeleteTerminal(id) => store.delete_terminal(*id).await,
            Persist::Turn(op) => {
                if let Some(turns) = &self.turns {
                    turns.send(TurnOp::clone(op));
                }
                Ok(())
            }
            Persist::Given(session, given) => store.put_given(*session, given).await,
            Persist::Heard(session, digest, at) => store.given_heard(*session, digest, *at).await,
            Persist::Asks(session, asks) => store.put_open_asks(*session, asks).await,
            Persist::Begins(..) | Persist::Flush(_) => Ok(()),
        }
    }
}
