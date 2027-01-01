//! What Desk's changes write to its registry: queued as they are made,
//! under the lock they are made under, and written one at a time in that
//! order.
//!
//! A write the database gives up for a moment's reason holds the queue and
//! is tried again, so nothing newer is written before it. One it refuses is
//! kept beside the queue, which goes on, and tried again until it is
//! written or a newer write takes its place. What a refused change tells
//! the bosses is kept apart, until they are told: nothing replaces it.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::Result;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use uuid::Uuid;

use super::end_asked::{self, EndAsked};
use super::terminals::TerminalRecord;
use super::{asks, lifecycle, Desk, DeskError, YOU};
use crate::boss_notice::SessionChange;
use crate::crew::Event;
use crate::floor::{TurnLog, TurnOp};
use crate::given::Given;
use crate::model::{Engine, SessionRecord};
use crate::store::{told_later, DeskStore};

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
    /// deletes it. Its caller hears once that is so, and never does while a
    /// delete of it is still refused.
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
    /// transaction; `done` hears once it is written, however late, and is
    /// dropped when a session of it is there again.
    Forget {
        ids: Vec<Uuid>,
        hidden: Vec<lifecycle::Hidden>,
        /// Whether what Desk remembers of them goes too.
        memory: crate::memory_store::Memory,
        done: Option<oneshot::Sender<()>>,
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
    /// What was asked of a session's end ([`end_asked`]), or that nothing
    /// is any more: that, only once the record saying so is written. `done`
    /// hears once it is written, and is dropped when it is refused.
    EndAsked(Uuid, Option<EndAsked>, Option<oneshot::Sender<()>>),
    /// Told once everything sent before it was tried: whether none of it is
    /// still to be written ([`Desk::flush`]).
    Flush(oneshot::Sender<bool>),
}

impl Persist {
    /// The session whose state this writes.
    fn session(&self) -> Option<Uuid> {
        match self {
            Self::Put(r, _) | Self::Now(r, _) => Some(r.id),
            Self::Closed(id, _)
            | Self::Attention(id, _)
            | Self::Asks(id, _)
            | Self::EndAsked(id, ..) => Some(*id),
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
            (Self::EndAsked(id, ..), Self::EndAsked(o, ..)) => id == o,
            // Not part of the record: it stays to be written when that goes.
            (_, Self::EndAsked(..)) => false,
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
            Self::Begins(_, done)
            | Self::Delete(_, Some(done))
            | Self::EndAsked(.., Some(done))
            | Self::Forget {
                done: Some(done), ..
            } => {
                let _ = done.send(());
            }
            _ => {}
        }
    }

    /// What is kept of it, refused, to be tried again: what says how
    /// something is now. The rest are lines of a log, each of its own.
    fn refused(self) -> Option<Self> {
        match self {
            Self::Delete(id, _) => Some(Self::Delete(id, None)),
            Self::EndAsked(id, asked, _) => Some(Self::EndAsked(id, asked, None)),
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
pub(super) const NOW_WAIT: Duration = Duration::from_secs(30);

impl Desk {
    pub(super) fn persist(&self, op: Persist) {
        let _ = self.0.persist.send(op);
    }

    /// Waits until everything queued so far is written, `within` at most:
    /// whether nothing of it is still to be. What the database refused is
    /// tried once more. Not said here: a line of a log (Activity, who gave a
    /// prompt) it refused, which was let go, and said in the hub's log, then.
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
    /// ([`Self::send_delete`]) once it let go of the session.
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
    /// charge) is spared. An error while that delete is still refused.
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

    /// Whether a removal is written in time, as `written` hears. One that
    /// isn't is still tried until it is.
    pub(super) async fn removal_written(written: oneshot::Receiver<()>) -> bool {
        matches!(tokio::time::timeout(NOW_WAIT, written).await, Ok(Ok(())))
    }

    /// Sends the delete of the record of a session that never ran, or isn't
    /// back after all: under the lock the record leaves Desk under, so
    /// nothing of a next start of `id` goes before it. What it returns hears
    /// once it is written ([`Self::removal_written`]); late or refused, it
    /// is still tried until it is.
    pub(super) fn send_delete(&self, id: Uuid) -> oneshot::Receiver<()> {
        let (done, written) = oneshot::channel();
        self.persist(Persist::Delete(id, Some(done)));
        written
    }
}

/// The first and longest wait before a held write is tried again: the
/// longest well within what the hub's stop gives [`Desk::flush`].
const HELD_WAITS: (Duration, Duration) = (Duration::from_millis(100), Duration::from_secs(2));
/// How often a held write is tried before the database is asked whether it
/// takes any at all: one that does refuses this write alone.
const HELD_TRIES: u32 = 15;
/// The first and longest wait before refused writes are tried again.
const REFUSED_WAITS: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));

/// Writes what Desk's changes send, in order.
pub(super) struct Writer {
    store: Arc<DeskStore>,
    turns: Option<Arc<dyn TurnLog>>,
    /// Refused, each the latest of its kind for what it is of, oldest first.
    refused: Vec<Persist>,
    /// What refused changes tell the bosses, still to be told, in order.
    unheard: Vec<SessionChange>,
}

impl Writer {
    pub(super) fn new(store: Arc<DeskStore>, turns: Option<Arc<dyn TurnLog>>) -> Self {
        Self {
            store,
            turns,
            refused: Vec::new(),
            unheard: Vec::new(),
        }
    }

    /// Whether nothing taken so far is still to be written.
    fn settled(&self) -> bool {
        self.refused.is_empty() && self.unheard.is_empty()
    }

    pub(super) async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Persist>) {
        let mut wait = REFUSED_WAITS.0;
        let mut again = Instant::now() + wait;
        loop {
            if self.settled() {
                wait = REFUSED_WAITS.0;
                again = Instant::now() + wait;
            }
            tokio::select! {
                op = rx.recv() => match op {
                    Some(op) => self.take(op).await,
                    None => return,
                },
                () = tokio::time::sleep_until(again), if !self.settled() => {
                    self.tell(None).await;
                    self.try_refused(None).await;
                    wait = (wait * 2).min(REFUSED_WAITS.1);
                    again = Instant::now() + wait;
                }
            }
        }
    }

    async fn take(&mut self, mut op: Persist) {
        if matches!(&op, Persist::Now(_, done) if done.is_closed()) {
            return;
        }
        if let Persist::Begins(id, _) = &op {
            if !self.deleted(*id).await {
                return;
            }
        }
        self.overrule(&op);
        match &op {
            Persist::Flush(_) => {
                self.tell(None).await;
                self.try_refused(None).await;
            }
            // What was refused of its session goes before it, if it can now.
            _ => {
                if let Some(id) = op.session() {
                    self.tell(Some(id)).await;
                    self.try_refused(Some(id)).await;
                }
            }
        }
        // The bosses hear of its changes in the order they were made.
        if let Persist::Put(r, change) = &mut op {
            if self.unheard.iter().any(|c| c.session.id == r.id) {
                self.unheard.extend(change.take().map(|c| *c));
            }
        }
        let wrote = match self.waits_for_record(&op) {
            true => Err(eyre::eyre!("its session's record isn't written yet")),
            false => self.write(&op).await,
        };
        if wrote.is_ok() {
            self.landed(&op);
        }
        let op = match op {
            Persist::Flush(done) => {
                let _ = done.send(self.settled());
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
                let op = match op {
                    Persist::Put(r, Some(change)) => {
                        self.unheard.push(*change);
                        Persist::Put(r, None)
                    }
                    op => op,
                };
                if let Some(op) = op.refused() {
                    self.keep(op);
                }
            }
        }
    }

    /// `op` is written: nothing refused before it undoes it.
    fn landed(&mut self, op: &Persist) {
        self.refused.retain(|old| !op.replaces(old));
        if let Persist::Put(r, _) | Persist::Now(r, _) = op {
            self.spare(r.id);
        }
    }

    /// Session `id` is there again: a removal refused before forgets it no
    /// more, and who waits to hear it gone never does. What it hides stays
    /// to be hidden.
    fn spare(&mut self, id: Uuid) {
        for old in &mut self.refused {
            if let Persist::Forget { ids, done, .. } = old {
                if ids.contains(&id) {
                    ids.retain(|i| *i != id);
                    *done = None;
                }
            }
        }
    }

    /// Tells the bosses what they are still to be told, in order: all of
    /// it, or what is of one session. One that can never be told is let go.
    async fn tell(&mut self, of: Option<Uuid>) {
        for change in std::mem::take(&mut self.unheard) {
            let id = change.session.id;
            let next =
                of.is_none_or(|of| of == id) && !self.unheard.iter().any(|c| c.session.id == id);
            if next {
                match self.store.notice(&change).await {
                    Ok(()) => continue,
                    Err(e) if !told_later(&e) => {
                        tracing::warn!(
                            session = %id,
                            error = format!("{e:#}"),
                            "a refused change's notices for its bosses were refused too, and let go"
                        );
                        continue;
                    }
                    Err(_) => {}
                }
            }
            self.unheard.push(change);
        }
    }

    /// Has what was refused undo nothing of `op`, sent after it, however
    /// `op` itself goes.
    fn overrule(&mut self, op: &Persist) {
        match op {
            // Its session is there again: a delete meant the one before.
            Persist::Put(r, _) | Persist::Now(r, _) => self
                .refused
                .retain(|old| !matches!(old, Persist::Delete(id, _) if *id == r.id)),
            // What it writes beside the queue would go with a removal of
            // the one before.
            Persist::Begins(id, _) => self.spare(*id),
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
        // Last instead: it may wait for what was refused since.
        if matches!(op, Persist::EndAsked(..)) {
            self.refused.retain(|old| !op.replaces(old));
            self.refused.push(op);
            return;
        }
        let at = self
            .refused
            .iter()
            .position(|old| op.replaces(old))
            .unwrap_or(self.refused.len());
        self.refused.retain(|old| !op.replaces(old));
        self.refused.insert(at, op);
    }

    /// Whether `op` waits for a record that was refused: one it changes,
    /// which may not be there, or the one that says the session ended, when
    /// it lets go of what was asked of that end. Until then the registry
    /// has the session running, and a hub that starts needs the request.
    fn waits_for_record(&self, op: &Persist) -> bool {
        match op {
            Persist::Attention(id, _) => self
                .refused
                .iter()
                .any(|old| matches!(old, Persist::Put(r, _) if r.id == *id)),
            Persist::EndAsked(id, None, _) => self.refused.iter().any(|old| match old {
                // One that runs was started again: nothing is asked of it.
                Persist::Put(r, _) => r.id == *id && !r.state.is_running(),
                Persist::Forget { ids, .. } => ids.contains(id),
                _ => false,
            }),
            _ => false,
        }
    }

    /// Whether no delete of session `id` is left refused, one that was tried
    /// once more. Not let go for a start that may yet write nothing: the
    /// record an earlier one left would stay.
    async fn deleted(&mut self, id: Uuid) -> bool {
        let owed = |old: &Persist| matches!(old, Persist::Delete(of, _) if *of == id);
        let Some(at) = self.refused.iter().position(owed) else {
            return true;
        };
        let op = self.refused.remove(at);
        match self.apply(&op).await {
            Ok(()) => {
                self.landed(&op);
                op.written();
                true
            }
            Err(e) => {
                tracing::warn!(
                    session = %id,
                    error = format!("{e:#}"),
                    "what a failed start left is still refused its delete: no session starts under its id yet"
                );
                self.refused.insert(at, op);
                false
            }
        }
    }

    /// Tries what was refused again, oldest first: all of it, or what is
    /// of one session.
    async fn try_refused(&mut self, of: Option<Uuid>) {
        for op in std::mem::take(&mut self.refused) {
            let tried = (of.is_none() || op.session() == of) && !self.waits_for_record(&op);
            if tried && self.apply(&op).await.is_ok() {
                self.landed(&op);
                op.written();
            } else {
                self.refused.push(op);
            }
        }
    }

    /// Whether the database answers, but takes no write now: a standby
    /// does, while another takes over.
    async fn read_only(&self) -> Result<bool> {
        let client = self.store.pool().get().await?;
        let row = client.query_one("SHOW transaction_read_only", &[]).await?;
        Ok(row.try_get::<_, String>(0)? == "on")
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
            if tries >= HELD_TRIES && matches!(self.read_only().await, Ok(false)) {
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
            Persist::EndAsked(id, asked, _) => {
                let key = end_asked::key(*id);
                match asked {
                    Some(a) => store.put_state(&key, &serde_json::json!(a)).await.map(drop),
                    None => store.delete_state(&key).await.map(drop),
                }
            }
            Persist::Begins(..) | Persist::Flush(_) => Ok(()),
        }
    }
}
