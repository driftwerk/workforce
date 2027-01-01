//! The turns running on this instance that the person in the conversation can
//! still steer: stop, follow up on, or answer an approval for.
//!
//! A turn registers before its setup, so a stop that lands during setup is
//! seen, and stays registered until it has settled — record ended, transcript
//! annotated, fleet-wide claim released. A stop is acknowledged only then, so
//! the message a client sends right after stopping never meets the dying turn.
//! With a NATS bus the registry also listens on each live turn's control
//! subject, so a client connected to another instance reaches it.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use workforce_agent::origins::TurnOrigins;
use workforce_agent::runner::{InjectedMessage, ProgressEvent, RunResult};
use workforce_agent::tools::approval::SelfServe;
use workforce_common::cost::CostTracker;
use workforce_core::desk::{
    DeskPlace, DeskTurnContext, TurnPhase, TurnProgress, TurnSnapshot, TurnStamp,
};
use workforce_core::origin::MessageOrigin;
use workforce_nats::chat::{TurnControl, TurnControlReply, REFUSED_BUSY, REFUSED_NEWER};

use super::turn_progress::ProgressFold;
use crate::serve::TurnInbox;

/// What every refusal of a second live turn on a session tells the user.
pub const TURN_STILL_RUNNING: &str =
    "a turn for this conversation is still running — cancel it or wait for it to finish";

/// How long a stop waits for the turn to settle before reporting it unsettled.
pub const SETTLE_WAIT: Duration = Duration::from_secs(8);

/// How long a finished turn's last progress events may take to go out.
pub const FORWARD_DRAIN: Duration = Duration::from_secs(5);

/// How long registering for control may wait on the bus before the turn runs
/// reachable from this instance only.
const LISTEN_WAIT: Duration = Duration::from_secs(2);

/// Follow-ups and approval answers that may queue for a busy turn.
const INBOX_BUFFER: usize = 32;

/// Progress events relayed ahead of a slow forwarder.
pub const RELAY_BUFFER: usize = 64;

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// A second turn for a session that already has one live on this instance.
#[derive(Debug)]
pub struct TurnBusy;

impl std::fmt::Display for TurnBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(TURN_STILL_RUNNING)
    }
}

impl std::error::Error for TurnBusy {}

/// A turn the person stopped before it answered.
#[derive(Debug)]
pub struct TurnStopped;

impl std::fmt::Display for TurnStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the turn was stopped")
    }
}

impl std::error::Error for TurnStopped {}

#[derive(Debug)]
pub enum Control {
    Cancel,
    /// Stop the turn unless something the person said has reached it since
    /// the message `id`, other than what is `known`.
    CancelMessage {
        id: String,
        known: Vec<String>,
    },
    /// Put a snapshot of the live Desk turn into its progress stream.
    Snapshot,
    Inject(InjectedMessage),
    /// A person's follow-up, from the Desk place it names, if any. One
    /// sent to `queue` waits for the turn instead of steering it.
    FollowUp {
        message: InjectedMessage,
        place: Option<DeskPlace>,
        queue: bool,
        /// Where it came from.
        origin: Option<MessageOrigin>,
    },
}

impl From<TurnControl> for Control {
    fn from(control: TurnControl) -> Self {
        match control {
            TurnControl::Cancel => Self::Cancel,
            TurnControl::CancelMessage { id, known } => Self::CancelMessage { id, known },
            TurnControl::Snapshot => Self::Snapshot,
            TurnControl::FollowUp {
                text,
                user,
                place,
                queue,
                id,
                origin,
            } => Self::FollowUp {
                message: InjectedMessage::UserMessage {
                    text,
                    user,
                    external_id: id,
                },
                place,
                queue,
                origin,
            },
            TurnControl::Approval {
                request_id,
                approved,
                user,
                choice,
            } => Self::Inject(InjectedMessage::ApprovalResponse {
                request_id,
                approved,
                user,
                choice,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Settled,
    Injected,
    NotLive,
    /// The stop was delivered but the turn had not settled within
    /// [`SETTLE_WAIT`].
    Unsettled,
    /// A follow-up from another Desk place than the live turn's, or one
    /// sent to queue: it waits for the turn to end rather than steering it.
    Busy,
    /// The stop of a message whose turn has newer words of the person's:
    /// nothing was stopped.
    Newer,
}

impl Applied {
    pub fn applied(self) -> bool {
        matches!(self, Self::Settled | Self::Injected)
    }

    /// Why a control the turn is live for was not applied, as another
    /// instance is told it.
    fn refused(self) -> Option<&'static str> {
        match self {
            Self::Busy => Some(REFUSED_BUSY),
            Self::Newer => Some(REFUSED_NEWER),
            _ => None,
        }
    }
}

/// How a driven turn ended.
#[derive(Debug)]
pub enum Ending {
    Finished(eyre::Result<Box<RunResult>>),
    /// Stopped by the person before its answer settled.
    Stopped,
    /// The turn's task panicked, or was aborted by something other than a stop.
    Failed(String),
}

/// A person's follow-up a live turn took in, as it arrived: what they said,
/// the client's id for it, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heard {
    pub text: String,
    pub user: String,
    pub external_id: Option<String>,
    pub at: chrono::DateTime<chrono::Utc>,
    /// Where it came from.
    pub origin: Option<MessageOrigin>,
}

/// The follow-ups a live turn took in, in the order they arrived. Kept
/// beside the turn rather than in its run, so they are saved however the
/// turn ends: a run that fails returns none of what it absorbed, and one
/// that arrives after the run last looked was still told to the person as
/// taken in.
#[derive(Debug, Clone, Default)]
pub struct HeardLog {
    heard: Arc<Mutex<Vec<Heard>>>,
    /// The clients' ids of all that arrived, those taken out since too, but
    /// for those the turn may not have: none for one sent without.
    arrived: Arc<Mutex<Vec<Option<String>>>>,
    /// The clients' ids of those the turn was begun with, not handed.
    begun_with: Arc<Mutex<Vec<String>>>,
    cut: Arc<Mutex<Cut>>,
    untaken: Untaken,
    /// Whether the turn may have a message, by its id, of those looked at.
    lets: Arc<Mutex<HashMap<String, bool>>>,
    kept: Arc<Kept>,
}

/// What a turn was stopped for.
#[derive(Debug, Default)]
enum Cut {
    #[default]
    Not,
    /// One message, with what was known to be in the turn then.
    Message(Vec<String>),
    /// All of it, whatever else it was stopped for.
    Whole,
}

/// Whether what a turn leaves of its follow-ups has been kept, once
/// something has undertaken to keep it.
#[derive(Debug, Default)]
struct Kept {
    armed: AtomicBool,
    done: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Heard {
    /// `message` from `origin`, heard now, if it is something a person said:
    /// an approval answer is no message, and the hub's own injections (a
    /// job's result) are no one's.
    fn of(message: &InjectedMessage, origin: Option<MessageOrigin>) -> Option<Self> {
        match message {
            InjectedMessage::UserMessage {
                text,
                user,
                external_id,
            } if user != "system" => Some(Self {
                text: text.clone(),
                user: user.clone(),
                external_id: external_id.clone(),
                at: chrono::Utc::now(),
                origin,
            }),
            _ => None,
        }
    }
}

/// The messages a live turn was handed and hasn't yet taken into its run,
/// oldest first, each the person's words or the hub's own (none): each goes
/// once the run says it took it in ([`ProgressEvent::InjectedMessage`]).
#[derive(Debug, Clone, Default)]
pub struct Untaken(
    Arc<Mutex<VecDeque<Option<Heard>>>>,
    /// Where those it has taken in, and the one it began on, came from.
    Arc<TurnOrigins>,
);

impl Untaken {
    fn handed(&self, heard: Option<Heard>) {
        self.0.lock().push_back(heard);
    }

    /// Takes back the message last handed, which never reached the turn.
    fn unhanded(&self) {
        self.0.lock().pop_back();
    }

    fn took(&self, count: usize) {
        let mut waiting = self.0.lock();
        let taken = count.min(waiting.len());
        let origins = waiting.drain(..taken).flatten().filter_map(|h| h.origin);
        self.1.take_in(origins);
    }

    fn without(&self, id: &str) {
        let is = |heard: &Heard| heard.external_id.as_deref() == Some(id);
        self.0
            .lock()
            .retain(|heard| !heard.as_ref().is_some_and(is));
    }

    /// Whether the message `id` waits on the turn now.
    pub fn waits(&self, id: &str) -> bool {
        let is = |heard: &Heard| heard.external_id.as_deref() == Some(id);
        self.0.lock().iter().flatten().any(is)
    }

    /// The person's words waiting on the turn now, oldest first.
    pub fn waiting(&self) -> Vec<Heard> {
        self.0.lock().iter().flatten().cloned().collect()
    }
}

impl HeardLog {
    /// Hands the turn a message with `send`, noted as `said` if a person
    /// said it. Noted by the time the turn can act on it; one the turn holds
    /// already, by its id, isn't handed to it again. Whether the turn has it.
    fn taking(&self, said: Option<Heard>, send: impl FnOnce() -> bool) -> bool {
        let mut heard = self.heard.lock();
        let held = said.as_ref().is_some_and(|new| {
            new.external_id.is_some() && heard.iter().any(|h| h.external_id == new.external_id)
        });
        if held {
            return true;
        }
        let sent = send();
        if let Some(said) = said.filter(|_| sent) {
            self.arrived.lock().push(said.external_id.clone());
            heard.push(said);
        }
        sent
    }

    /// Notes `said` as arrived, its run never given it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn unread(&self, said: Heard) {
        let mut heard = self.heard.lock();
        self.arrived.lock().push(said.external_id.clone());
        heard.push(said);
    }

    /// The clients' ids of what has arrived so far.
    fn ids(&self) -> Vec<String> {
        self.arrived.lock().iter().flatten().cloned().collect()
    }

    /// What the one that stopped the turn for one message, not as a whole,
    /// knew to be in it.
    pub fn cut_knowing(&self) -> Option<Vec<String>> {
        match &*self.cut.lock() {
            Cut::Message(known) => Some(known.clone()),
            Cut::Not | Cut::Whole => None,
        }
    }

    /// Notes that the turn is stopped as a whole, before it is.
    fn cut_whole(&self) {
        *self.cut.lock() = Cut::Whole;
    }

    /// Notes the messages the turn is begun with after the one it is on, by
    /// their clients' ids where they have one: a stop of an earlier one
    /// leaves the turn alone, as for those that join it.
    pub fn begin_with(&self, ids: Vec<Option<String>>) {
        let _heard = self.heard.lock();
        self.begun_with.lock().extend(ids.iter().flatten().cloned());
        self.arrived.lock().extend(ids);
    }

    /// Whether the turn was begun with the message `id`.
    pub fn begun_with(&self, id: &str) -> bool {
        self.begun_with.lock().iter().any(|with| with == id)
    }

    /// Notes the person's words `id`, which reach the turn otherwise than as
    /// a follow-up, before they do.
    pub fn beside(&self, id: String) {
        let _heard = self.heard.lock();
        self.arrived.lock().push(Some(id));
    }

    /// Cuts the turn begun on `opening` with `cancel`, when it has the
    /// message `id` and all that arrived since is `known`: whether it did,
    /// none when it hasn't that message. Nothing arrives meanwhile.
    fn cut(
        &self,
        opening: Option<&str>,
        id: &str,
        known: &[String],
        cancel: &CancellationToken,
    ) -> Option<bool> {
        let _heard = self.heard.lock();
        let arrived = self.arrived.lock();
        let since = match opening == Some(id) {
            true => 0,
            false => arrived.iter().position(|a| a.as_deref() == Some(id))? + 1,
        };
        let all_known = arrived[since..]
            .iter()
            .all(|a| a.as_ref().is_some_and(|a| known.contains(a)));
        if all_known {
            let mut cut = self.cut.lock();
            if matches!(*cut, Cut::Not) {
                *cut = Cut::Message(known.to_vec());
            }
            cancel.cancel();
        }
        Some(all_known)
    }

    /// Where what the turn has taken in came from, as it does.
    pub fn origins(&self) -> Arc<TurnOrigins> {
        Arc::clone(&self.untaken.1)
    }

    /// What has arrived so far.
    pub fn so_far(&self) -> Vec<Heard> {
        self.heard.lock().clone()
    }

    /// Notes whether the turn may have the message `id`. One it may not is
    /// no longer among what arrived, nor among what waits on the turn.
    pub fn judged(&self, id: &str, lets: bool) {
        let mut heard = self.heard.lock();
        self.lets.lock().insert(id.to_string(), lets);
        if !lets {
            heard.retain(|h| h.external_id.as_deref() != Some(id));
            let mut arrived = self.arrived.lock();
            arrived.retain(|a| a.as_deref() != Some(id));
            self.untaken.without(id);
        }
    }

    /// The ids of the messages the turn may not have, as last noted
    /// ([`Self::judged`]).
    pub fn refused(&self) -> Vec<String> {
        let lets = self.lets.lock();
        let refused = lets.iter().filter(|(_, lets)| !**lets);
        refused.map(|(id, _)| id.clone()).collect()
    }

    /// Whether the turn may have the message `id`, as last noted
    /// ([`Self::judged`]).
    pub fn lets(&self, id: &str) -> Option<bool> {
        self.lets.lock().get(id).copied()
    }

    /// What has arrived so far, taken out of the log.
    pub fn take(&self) -> Vec<Heard> {
        std::mem::take(&mut *self.heard.lock())
    }

    /// Undertakes to keep what the turn leaves: [`Self::settled`] waits for
    /// [`Self::kept`] from here on.
    pub fn arm(&self) {
        self.kept.armed.store(true, Ordering::Release);
    }

    /// What the turn left is kept.
    pub fn kept(&self) {
        self.kept.done.store(true, Ordering::Release);
        self.kept.notify.notify_waiters();
    }

    /// Waits, up to `within`, for what the turn left to be kept, when
    /// something undertook to: until then the session's next turn must not
    /// start, or its question could be saved ahead of them.
    pub async fn settled(&self, within: Duration) {
        if !self.kept.armed.load(Ordering::Acquire) {
            return;
        }
        let done = async {
            loop {
                let notified = self.kept.notify.notified();
                if self.kept.done.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        };
        if tokio::time::timeout(within, done).await.is_err() {
            warn!("a stopped turn's follow-ups were not kept in time");
        }
    }
}

#[derive(Clone)]
struct Entry {
    generation: u64,
    cancel: CancellationToken,
    settled: CancellationToken,
    answered: Arc<AtomicBool>,
    /// Its run is over: what is left is to settle, and let the session go.
    over: Arc<AtomicBool>,
    inject: mpsc::Sender<InjectedMessage>,
    /// The id of the message the turn began on, when it has one.
    opening: Option<Arc<str>>,
    heard: HeardLog,
    untaken: Untaken,
    desk: Option<Arc<DeskLive>>,
}

/// A live turn asked from Desk: its place, and the mirror its relay keeps of
/// what it has said, which a Desk connecting mid-turn is sent.
struct DeskLive {
    place: DeskPlace,
    mirror: Mutex<TurnMirror>,
    asked: tokio::sync::Notify,
}

/// What a live Desk turn has streamed of its answer and what it is doing,
/// folded from its progress events in order.
#[derive(Clone)]
pub struct TurnMirror {
    stamp: TurnStamp,
    since: chrono::DateTime<chrono::Utc>,
    status: TurnPhase,
    text: String,
    /// Where the stream segment now being written starts in `text`.
    segment: usize,
    progress: ProgressFold,
}

impl TurnMirror {
    pub fn new(stamp: TurnStamp) -> Self {
        Self {
            stamp,
            since: chrono::Utc::now(),
            status: TurnPhase::Thinking,
            text: String::new(),
            segment: 0,
            progress: ProgressFold::new(Instant::now()),
        }
    }

    /// Prices what the turn spends at `pricing`'s rates.
    pub fn priced(self, pricing: Option<Arc<CostTracker>>) -> Self {
        Self {
            progress: self.progress.priced(pricing),
            ..self
        }
    }

    /// Fold `event` in: the deltas build the text, a retracted stream
    /// takes back its own segment, and each kind of work names the phase.
    /// Whether the turn's card changed.
    pub fn observe(&mut self, event: &ProgressEvent) -> bool {
        self.phase(event);
        self.progress.observe(event, Instant::now())
    }

    fn phase(&mut self, event: &ProgressEvent) {
        match event {
            ProgressEvent::LlmCall { .. } | ProgressEvent::CompactEnd => {
                self.status = TurnPhase::Thinking
            }
            ProgressEvent::ToolStart { .. } | ProgressEvent::SubActivity { .. } => {
                self.status = TurnPhase::Working
            }
            ProgressEvent::StreamStart => {
                self.segment = self.text.len();
                self.status = TurnPhase::Writing;
            }
            ProgressEvent::StreamDelta { text } => {
                self.text.push_str(text);
                self.status = TurnPhase::Writing;
            }
            ProgressEvent::StreamDiscard { reason } if reason.retracts() => {
                self.text.truncate(self.segment);
            }
            ProgressEvent::CompactStart => self.status = TurnPhase::Tidying,
            ProgressEvent::RateLimited { .. } | ProgressEvent::SlowModelFailover { .. } => {
                self.status = TurnPhase::Waiting
            }
            _ => {}
        }
    }

    pub fn snapshot(&self) -> TurnSnapshot {
        TurnSnapshot {
            stamp: self.stamp.clone(),
            since: self.since,
            status: self.status,
            text: self.text.clone(),
            joined: Vec::new(),
            progress: Some(self.progress()),
        }
    }

    /// The turn's card as it stands.
    pub fn progress(&self) -> TurnProgress {
        self.progress.progress(Instant::now())
    }
}

impl Entry {
    async fn stop(&self) -> Applied {
        self.cancel.cancel();
        self.settles().await
    }

    /// Stops the turn as far as it is on the message `id`.
    async fn stop_message(&self, id: &str, known: &[String]) -> Applied {
        let opening = self.opening.as_deref();
        match self.heard.cut(opening, id, known, &self.cancel) {
            Some(true) => self.settles().await,
            Some(false) => Applied::Newer,
            None => Applied::NotLive,
        }
    }

    async fn settles(&self) -> Applied {
        match tokio::time::timeout(SETTLE_WAIT, self.settled.cancelled()).await {
            Ok(()) => Applied::Settled,
            Err(_) => Applied::Unsettled,
        }
    }

    /// Hand `message` to the turn. A turn whose answer is already out is
    /// wound up instead, so the message starts the next turn once this one
    /// has saved; the hub's own note never winds it up. It waits untaken
    /// from before it is sent, so a run quick to take it in leaves none.
    async fn inject(&self, message: InjectedMessage, origin: Option<MessageOrigin>) -> Applied {
        let said = matches!(message, InjectedMessage::UserMessage { .. });
        let heard = Heard::of(&message, origin);
        if self.is_on(heard.as_ref()) {
            return Applied::Injected;
        }
        if self.cancel.is_cancelled() {
            return Applied::NotLive;
        }
        if self.answered.load(Ordering::Acquire) {
            if !said || heard.is_some() {
                self.stop().await;
            }
            return Applied::NotLive;
        }
        let handed = self.heard.taking(heard.clone(), || {
            if said {
                self.untaken.handed(heard);
            }
            // Looked at again: it may have been cut since, and is never cut
            // while this runs ([`HeardLog::cut`]).
            let sent = !self.cancel.is_cancelled() && self.inject.try_send(message).is_ok();
            if said && !sent {
                self.untaken.unhanded();
            }
            sent
        });
        match handed {
            true => Applied::Injected,
            false => Applied::NotLive,
        }
    }

    /// Whether `heard` is the message the turn began on, sent again: it has
    /// that one however far it has got, though it may not be saved yet.
    fn is_on(&self, heard: Option<&Heard>) -> bool {
        let id = heard.and_then(|heard| heard.external_id.as_deref());
        id.is_some() && id == self.opening.as_deref()
    }

    /// A message sent to wait for the turn: refused as busy while the turn
    /// is still working, so nothing reaches it. A turn whose answer is
    /// already out is wound up, as for a steer, so the message starts the
    /// next turn once this one has saved.
    async fn hold(&self) -> Applied {
        if self.cancel.is_cancelled() {
            return Applied::NotLive;
        }
        if self.answered.load(Ordering::Acquire) {
            self.stop().await;
            return Applied::NotLive;
        }
        Applied::Busy
    }
}

pub struct LiveTurns {
    agent_id: String,
    turns: Mutex<HashMap<String, Entry>>,
    /// The rates a Desk turn's card prices what it spends at.
    pricing: Option<Arc<CostTracker>>,
}

impl LiveTurns {
    pub fn new(agent_id: impl Into<String>) -> Arc<Self> {
        Self::priced(agent_id, None)
    }

    /// A registry whose Desk turns' cards price what they spend at
    /// `pricing`'s rates.
    pub fn priced(agent_id: impl Into<String>, pricing: Option<Arc<CostTracker>>) -> Arc<Self> {
        Arc::new(Self {
            agent_id: agent_id.into(),
            turns: Mutex::new(HashMap::new()),
            pricing,
        })
    }

    /// Register a turn for `session_id`, the Desk turn `desk` if it came from
    /// Desk, or refuse while one is live, with the inbox the turn must run
    /// on. With `nats`, the turn also answers control requests from other
    /// instances.
    pub async fn begin(
        self: &Arc<Self>,
        session_id: &str,
        self_serve: SelfServe,
        desk: Option<&DeskTurnContext>,
        nats: Option<async_nats::Client>,
    ) -> Result<(LiveTurn, TurnInbox), TurnBusy> {
        self.begin_on(session_id, self_serve, desk, None, nats)
            .await
    }

    /// [`Self::begin_on`] for a message a person sent as a chat. To a client a
    /// turn has ended once its answer is out, or it is told so, and the turn
    /// lets the session go only after that: such a turn is waited for,
    /// [`SETTLE_WAIT`] at most. One still working on its answer refuses the
    /// message at once, and so does whichever of several messages waiting
    /// begins first.
    pub async fn begin_next(
        self: &Arc<Self>,
        session_id: &str,
        self_serve: SelfServe,
        desk: Option<&DeskTurnContext>,
        opening: Option<&str>,
        nats: Option<async_nats::Client>,
    ) -> Result<(LiveTurn, TurnInbox), TurnBusy> {
        let ending = {
            let turns = self.turns.lock();
            turns
                .get(session_id)
                .filter(|entry| {
                    entry.over.load(Ordering::Acquire) || entry.answered.load(Ordering::Acquire)
                })
                .map(|entry| entry.settled.clone())
        };
        if let Some(settled) = ending {
            let _ = tokio::time::timeout(SETTLE_WAIT, settled.cancelled()).await;
        }
        self.begin_on(session_id, self_serve, desk, opening, nats)
            .await
    }

    /// [`Self::begin`] on the message that has the id `opening`: one sent
    /// again under it is taken for that message, never a follow-up.
    pub async fn begin_on(
        self: &Arc<Self>,
        session_id: &str,
        self_serve: SelfServe,
        desk: Option<&DeskTurnContext>,
        opening: Option<&str>,
        nats: Option<async_nats::Client>,
    ) -> Result<(LiveTurn, TurnInbox), TurnBusy> {
        let (inject, rx) = mpsc::channel(INBOX_BUFFER);
        let heard = HeardLog::default();
        let entry = Entry {
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            cancel: CancellationToken::new(),
            settled: CancellationToken::new(),
            answered: Arc::new(AtomicBool::new(false)),
            over: Arc::new(AtomicBool::new(false)),
            inject,
            opening: opening.map(Arc::from),
            heard: heard.clone(),
            untaken: heard.untaken.clone(),
            desk: desk.map(|desk| {
                Arc::new(DeskLive {
                    place: desk.turn.place.clone(),
                    mirror: Mutex::new(
                        TurnMirror::new(TurnStamp::from(desk)).priced(self.pricing.clone()),
                    ),
                    asked: tokio::sync::Notify::new(),
                })
            }),
        };
        {
            let mut turns = self.turns.lock();
            if turns.contains_key(session_id) {
                return Err(TurnBusy);
            }
            turns.insert(session_id.to_string(), entry.clone());
        }
        let mut turn = LiveTurn {
            turns: Arc::clone(self),
            ids: vec![session_id.to_string()],
            entry,
            nats,
            pumps: Vec::new(),
        };
        turn.listen(session_id).await;
        Ok((
            turn,
            TurnInbox {
                rx,
                self_serve,
                heard: Some(heard),
                reply_id: desk.map(|desk| desk.reply_id.clone()),
            },
        ))
    }

    /// Forgets the turn live for `session_id`, as a hub that died with it
    /// would: the turn itself runs on unseen, so a test can start another
    /// hub on the same agent as though this process had gone.
    #[cfg(any(test, feature = "test-support"))]
    pub fn forget(&self, session_id: &str) {
        self.turns.lock().remove(session_id);
    }

    /// Whether a turn is live for `session_id` on this instance.
    pub fn running(&self, session_id: &str) -> bool {
        self.turns.lock().contains_key(session_id)
    }

    /// The clients' ids of the follow-ups the turn live for `session_id` on
    /// this instance took in.
    pub fn follow_ups(&self, session_id: &str) -> Vec<String> {
        let turns = self.turns.lock();
        turns
            .get(session_id)
            .map(|entry| entry.heard.ids())
            .unwrap_or_default()
    }

    /// What the turn live for `session_id` on this instance has heard.
    pub fn heard(&self, session_id: &str) -> Option<HeardLog> {
        let turns = self.turns.lock();
        turns.get(session_id).map(|entry| entry.heard.clone())
    }

    /// Once the turn live now for `session_id` on this instance ends: at
    /// once when none is.
    pub async fn ended(&self, session_id: &str) {
        let settled = self
            .turns
            .lock()
            .get(session_id)
            .map(|entry| entry.settled.clone());
        if let Some(settled) = settled {
            settled.cancelled().await;
        }
    }

    /// Steer the live turn for `session_id`. A stop resolves once the turn has
    /// settled. A follow-up from another Desk place than the turn's is
    /// refused as [`Applied::Busy`], so two threads' asks never merge into
    /// one turn, and so is one sent to queue, which waits for the turn.
    pub async fn apply(&self, session_id: &str, control: Control) -> Applied {
        let Some(entry) = self.turns.lock().get(session_id).cloned() else {
            return Applied::NotLive;
        };
        match control {
            Control::Cancel => {
                entry.heard.cut_whole();
                entry.stop().await
            }
            Control::CancelMessage { id, known } => entry.stop_message(&id, &known).await,
            Control::Snapshot => match &entry.desk {
                Some(desk) => {
                    desk.asked.notify_one();
                    Applied::Injected
                }
                None => Applied::NotLive,
            },
            Control::FollowUp { queue: true, .. } => entry.hold().await,
            Control::FollowUp {
                place: Some(place), ..
            } if entry.desk.as_ref().is_some_and(|live| live.place != place) => Applied::Busy,
            Control::FollowUp {
                message, origin, ..
            } => entry.inject(message, origin).await,
            Control::Inject(message) => entry.inject(message, None).await,
        }
    }

    fn unregister(&self, ids: &[String], generation: u64) {
        let mut turns = self.turns.lock();
        ids.iter().for_each(|id| {
            if turns.get(id).is_some_and(|e| e.generation == generation) {
                turns.remove(id);
            }
        });
    }
}

/// What the turn's progress tells its forwarder: whether the answer has
/// settled, and when a stop means nothing more of it should reach the client.
#[derive(Clone)]
pub struct TurnWatch {
    cancel: CancellationToken,
    answered: Arc<AtomicBool>,
    untaken: Untaken,
    heard: HeardLog,
    desk: Option<Arc<DeskLive>>,
}

impl TurnWatch {
    /// Notes `event`; the Desk turn's card when it changed.
    fn note(&self, event: &ProgressEvent) -> Option<ProgressEvent> {
        match event {
            ProgressEvent::AnswerSettled => self.answered.store(true, Ordering::Release),
            ProgressEvent::InjectedMessage { count } => self
                .untaken
                .took(usize::try_from(*count).unwrap_or(usize::MAX)),
            _ => {}
        }
        let desk = self.desk.as_ref()?;
        let mut mirror = desk.mirror.lock();
        mirror
            .observe(event)
            .then(|| ProgressEvent::Progress(mirror.progress()))
    }

    /// The Desk turn as it stands, if it is one.
    fn snapshot(&self) -> Option<TurnSnapshot> {
        self.desk.as_ref().map(|desk| TurnSnapshot {
            joined: self.heard.ids(),
            ..desk.mirror.lock().snapshot()
        })
    }

    /// Resolves when a snapshot of the Desk turn is asked for; never for
    /// any other turn.
    async fn asked(&self) {
        match &self.desk {
            Some(desk) => desk.asked.notified().await,
            None => std::future::pending().await,
        }
    }

    /// Resolves once the turn is stopped before its answer settled; never
    /// after, since an answer on screen still finishes and saves.
    async fn stopped(&self) {
        self.cancel.cancelled().await;
        if self.answered.load(Ordering::Acquire) {
            std::future::pending::<()>().await;
        }
    }
}

/// One registered turn. Dropping it unregisters the turn and marks it
/// settled, so every exit path — a panic included — releases its waiters.
pub struct LiveTurn {
    turns: Arc<LiveTurns>,
    ids: Vec<String>,
    entry: Entry,
    nats: Option<async_nats::Client>,
    pumps: Vec<JoinHandle<()>>,
}

impl LiveTurn {
    /// Waits, a little at most, for what the turn left of its follow-ups to
    /// be kept: the session's turn is held until then.
    pub async fn follow_ups_kept(&self) {
        self.entry.heard.settled(SETTLE_WAIT).await;
    }

    /// How the turn is named to Desk and the ids of the messages that joined
    /// it, for one asked there.
    pub fn asked_as(&self) -> Option<(TurnStamp, Vec<String>)> {
        let desk = self.entry.desk.as_ref()?;
        let stamp = desk.mirror.lock().stamp.clone();
        Some((stamp, self.entry.heard.ids()))
    }

    /// What the person says into the turn, as it arrives.
    pub fn heard_log(&self) -> HeardLog {
        self.entry.heard.clone()
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.entry.cancel.clone()
    }

    /// The turn runs no more, or never will: the session's next message waits
    /// for it to let go ([`LiveTurns::begin_next`]). Said before its client is
    /// told it ended.
    pub fn over(&self) {
        self.entry.over.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.entry.cancel.is_cancelled()
    }

    pub fn watch(&self) -> TurnWatch {
        TurnWatch {
            cancel: self.entry.cancel.clone(),
            answered: Arc::clone(&self.entry.answered),
            untaken: self.entry.untaken.clone(),
            heard: self.entry.heard.clone(),
            desk: self.entry.desk.clone(),
        }
    }

    /// The person's follow-ups the turn hasn't taken into its run yet.
    pub fn untaken(&self) -> Untaken {
        self.entry.untaken.clone()
    }

    /// Also answer to `session_id` — the successor a rollover moved the turn
    /// to — unless another live turn already holds it.
    pub async fn alias(&mut self, session_id: &str) {
        if self.ids.iter().any(|id| id == session_id) {
            return;
        }
        let claimed = {
            let mut turns = self.turns.turns.lock();
            match turns.get(session_id) {
                Some(_) => false,
                None => {
                    turns.insert(session_id.to_string(), self.entry.clone());
                    true
                }
            }
        };
        if claimed {
            self.ids.push(session_id.to_string());
            self.listen(session_id).await;
        }
    }

    /// Await the turn's task, aborting it on a stop that lands before its
    /// answer settled. Abort drops the run with its tool calls, so a long
    /// tool cannot hold the stop.
    pub async fn drive(&self, mut handle: JoinHandle<eyre::Result<RunResult>>) -> Ending {
        let answered = || self.entry.answered.load(Ordering::Acquire);
        let (joined, unanswered) = tokio::select! {
            biased;
            joined = &mut handle => (joined, !answered()),
            () = self.entry.cancel.cancelled() => {
                let unanswered = !answered();
                if unanswered {
                    handle.abort();
                }
                (handle.await, unanswered)
            }
        };
        self.over();
        ending(joined, unanswered && self.is_cancelled())
    }

    async fn listen(&mut self, session_id: &str) {
        let Some(nats) = self.nats.clone() else {
            return;
        };
        let subject = workforce_nats::subjects::turn_control(&self.turns.agent_id, session_id);
        let subscribed = tokio::time::timeout(
            LISTEN_WAIT,
            workforce_nats::client::subscribed(&nats, subject),
        )
        .await;
        match subscribed {
            Ok(Ok(sub)) => self.pumps.push(tokio::spawn(pump(
                Arc::clone(&self.turns),
                nats,
                sub,
                session_id.to_string(),
            ))),
            Ok(Err(e)) => warn!(session_id, error = %e, "Listening for turn control failed"),
            Err(_) => warn!(session_id, "Listening for turn control timed out"),
        }
    }
}

/// What the hub does when a turn ends, for each of its session ids: Desk
/// lets go of the person's Chrome there.
static ON_TURN_END: OnceLock<TurnEnded> = OnceLock::new();

/// What runs for each session id of a turn that ended.
pub type TurnEnded = Box<dyn Fn(&str) + Send + Sync>;

/// Sets what happens when a turn ends, once. False when it was set before.
pub fn on_turn_end(f: TurnEnded) -> bool {
    ON_TURN_END.set(f).is_ok()
}

impl Drop for LiveTurn {
    fn drop(&mut self) {
        if let Some(ended) = ON_TURN_END.get() {
            self.ids.iter().for_each(|id| ended(id));
        }
        self.turns.unregister(&self.ids, self.entry.generation);
        self.entry.settled.cancel();
        self.pumps.iter().for_each(JoinHandle::abort);
    }
}

fn ending(joined: Result<eyre::Result<RunResult>, JoinError>, stopped: bool) -> Ending {
    match joined {
        Ok(Ok(result)) => Ending::Finished(Ok(Box::new(result))),
        Ok(Err(_)) if stopped => Ending::Stopped,
        Ok(Err(e)) => Ending::Finished(Err(e)),
        Err(e) if e.is_cancelled() && stopped => Ending::Stopped,
        Err(e) => Ending::Failed(e.to_string()),
    }
}

/// Pass the turn's progress on, noting when its answer settles, until a stop
/// before that answer silences it. A Desk turn's stream opens with a
/// snapshot, which names it to every consumer, carries one more between two
/// events whenever one is asked for, and follows each event that changes
/// the turn's card with the card. One that ran to its end says its answer is
/// settled, so nothing of it waits for more.
pub async fn relay(
    mut progress_rx: mpsc::Receiver<ProgressEvent>,
    relay_tx: mpsc::Sender<ProgressEvent>,
    watch: TurnWatch,
) {
    if let Some(snapshot) = watch.snapshot() {
        if relay_tx
            .send(ProgressEvent::Snapshot(snapshot))
            .await
            .is_err()
        {
            return;
        }
    }
    loop {
        let events = tokio::select! {
            biased;
            () = watch.stopped() => return,
            () = watch.asked() => match watch.snapshot() {
                Some(snapshot) => vec![ProgressEvent::Snapshot(snapshot)],
                None => continue,
            },
            event = progress_rx.recv() => match event {
                Some(event) => {
                    let card = watch.note(&event);
                    std::iter::once(event).chain(card).collect()
                }
                None => {
                    let _ = relay_tx.send(ProgressEvent::AnswerSettled).await;
                    return;
                }
            },
        };
        for event in events {
            if relay_tx.send(event).await.is_err() {
                return;
            }
        }
    }
}

/// Answer control requests for one live turn. Each request is applied on its
/// own task, so a stop waiting to settle never holds up a follow-up, and the
/// reply outlives this pump if the turn ends mid-request.
async fn pump(
    turns: Arc<LiveTurns>,
    nats: async_nats::Client,
    mut sub: async_nats::Subscriber,
    session_id: String,
) {
    while let Some(msg) = sub.next().await {
        let Some(reply_to) = msg.reply else {
            continue;
        };
        let control = match serde_json::from_slice::<TurnControl>(&msg.payload) {
            Ok(control) => control,
            Err(e) => {
                warn!(session_id = %session_id, error = %e, "Undecodable turn control");
                continue;
            }
        };
        let (turns, nats, session_id) = (Arc::clone(&turns), nats.clone(), session_id.clone());
        tokio::spawn(async move {
            let applied = turns.apply(&session_id, control.into()).await;
            let reply = TurnControlReply {
                applied: applied.applied(),
                refused: applied.refused().map(str::to_string),
            };
            match serde_json::to_vec(&reply) {
                Ok(payload) => {
                    if let Err(e) = nats.publish(reply_to, payload.into()).await {
                        warn!(session_id = %session_id, error = %e, "Replying to turn control failed");
                    }
                }
                Err(e) => warn!(error = %e, "Encoding turn control reply failed"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn follow_up(text: &str) -> Control {
        Control::Inject(InjectedMessage::UserMessage {
            text: text.into(),
            user: "u1".into(),
            external_id: None,
        })
    }

    fn pending() -> JoinHandle<eyre::Result<RunResult>> {
        tokio::spawn(std::future::pending())
    }

    async fn begin(turns: &Arc<LiveTurns>, session_id: &str) -> (LiveTurn, TurnInbox) {
        turns
            .begin(session_id, SelfServe::Unanswerable, None, None)
            .await
            .expect("no live turn yet")
    }

    #[tokio::test]
    async fn a_second_turn_on_a_live_session_is_refused() {
        let turns = LiveTurns::new("allan");
        let (mut first, _inbox) = begin(&turns, "s1").await;
        assert!(turns
            .begin("s1", SelfServe::Answerable, None, None)
            .await
            .is_err());
        first.alias("s2").await;
        assert!(
            turns
                .begin("s2", SelfServe::Answerable, None, None)
                .await
                .is_err(),
            "the rollover alias is live too"
        );
        drop(first);
        assert!(turns
            .begin("s1", SelfServe::Answerable, None, None)
            .await
            .is_ok());
    }

    /// A turn for `s1` whose run is over, still holding the session.
    async fn over(turns: &Arc<LiveTurns>) -> LiveTurn {
        let (turn, _inbox) = begin(turns, "s1").await;
        let run = tokio::spawn(async { Ok(crate::serve::reply_only("done".into())) });
        assert!(matches!(turn.drive(run).await, Ending::Finished(Ok(_))));
        turn
    }

    /// A message sent to `s1`: whether it begins a turn, which it holds.
    fn sent(turns: &Arc<LiveTurns>) -> JoinHandle<Result<(LiveTurn, TurnInbox), TurnBusy>> {
        let turns = Arc::clone(turns);
        tokio::spawn(async move {
            turns
                .begin_next("s1", SelfServe::Unanswerable, None, None, None)
                .await
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_sent_as_a_turn_ends_begins_the_next_once_it_lets_go() {
        let turns = LiveTurns::new("allan");
        let first = over(&turns).await;
        let next = sent(&turns);
        tokio::time::sleep(SETTLE_WAIT / 2).await;
        assert!(!next.is_finished(), "it waits for the turn before it");
        drop(first);
        assert!(next.await.unwrap().is_ok());
    }

    /// A message sent again waits as any does, and the turn it then begins
    /// takes another copy of it for its own.
    #[tokio::test(start_paused = true)]
    async fn a_message_sent_again_waits_and_is_still_the_turns_own() {
        let turns = LiveTurns::new("allan");
        let first = over(&turns).await;
        let next = tokio::spawn({
            let turns = Arc::clone(&turns);
            async move {
                turns
                    .begin_next("s1", SelfServe::Unanswerable, None, Some("again"), None)
                    .await
            }
        });
        tokio::time::sleep(SETTLE_WAIT / 2).await;
        assert!(!next.is_finished(), "it waits for the turn before it");
        drop(first);
        let (_turn, mut inbox) = next.await.unwrap().expect("begun");
        let copy = |id: &str| {
            Control::Inject(InjectedMessage::UserMessage {
                text: "ship it".into(),
                user: "u1".into(),
                external_id: Some(id.into()),
            })
        };
        assert_eq!(turns.apply("s1", copy("again")).await, Applied::Injected);
        assert!(inbox.rx.try_recv().is_err(), "it has that one already");
        assert_eq!(turns.apply("s1", copy("other")).await, Applied::Injected);
        assert!(inbox.rx.try_recv().is_ok());
    }

    /// Web chat takes the answer's end for the turn's, which goes on to check
    /// and save it.
    #[tokio::test(start_paused = true)]
    async fn a_message_sent_once_the_answer_is_out_begins_the_next_turn() {
        let turns = LiveTurns::new("allan");
        let (first, _inbox) = begin(&turns, "s1").await;
        first.watch().note(&ProgressEvent::AnswerSettled);
        let next = sent(&turns);
        tokio::time::sleep(SETTLE_WAIT / 2).await;
        assert!(!next.is_finished(), "it waits for the turn before it");
        assert!(!first.is_cancelled(), "which is left to finish");
        drop(first);
        assert!(next.await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_still_working_refuses_a_message_at_once() {
        let turns = LiveTurns::new("allan");
        let (_first, _inbox) = begin(&turns, "s1").await;
        let asked = tokio::time::Instant::now();
        assert!(sent(&turns).await.unwrap().is_err());
        assert_eq!(asked.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_that_never_lets_go_refuses_a_message_after_the_wait() {
        let turns = LiveTurns::new("allan");
        let _first = over(&turns).await;
        let asked = tokio::time::Instant::now();
        assert!(sent(&turns).await.unwrap().is_err());
        assert!(asked.elapsed() >= SETTLE_WAIT);
    }

    /// One begins, and the other is told the session is busy.
    #[tokio::test(start_paused = true)]
    async fn of_two_messages_waiting_one_begins_and_the_other_is_refused() {
        let turns = LiveTurns::new("allan");
        let first = over(&turns).await;
        let (one, other) = (sent(&turns), sent(&turns));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!one.is_finished() && !other.is_finished());
        drop(first);
        let (one, other) = (one.await.unwrap(), other.await.unwrap());
        assert_ne!(one.is_ok(), other.is_ok());
    }

    /// A stop waits for the turn it stops, and not for a message waiting too.
    #[tokio::test(start_paused = true)]
    async fn a_message_waiting_holds_up_no_stop() {
        let turns = LiveTurns::new("allan");
        let first = over(&turns).await;
        let next = sent(&turns);
        let stop = tokio::spawn({
            let turns = Arc::clone(&turns);
            async move { turns.apply("s1", Control::Cancel).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let let_go = tokio::time::Instant::now();
        drop(first);
        assert_eq!(stop.await.unwrap(), Applied::Settled);
        assert_eq!(let_go.elapsed(), Duration::ZERO);
        assert!(next.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn ended_waits_for_the_live_turn_to_let_go() {
        let turns = LiveTurns::new("allan");
        turns.ended("s1").await;
        let (turn, _inbox) = begin(&turns, "s1").await;
        let waiting = tokio::spawn({
            let turns = Arc::clone(&turns);
            async move { turns.ended("s1").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "a live turn holds it");
        drop(turn);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("the dropped turn lets it go")
            .unwrap();
        assert!(!turns.running("s1"));
    }

    #[tokio::test]
    async fn a_superseded_turn_leaves_its_successor_registered() {
        let turns = LiveTurns::new("allan");
        let (first, _) = begin(&turns, "s1").await;
        let generation = first.entry.generation;
        drop(first);
        let (_second, _inbox) = begin(&turns, "s1").await;
        turns.unregister(&["s1".to_string()], generation);
        assert_eq!(
            turns.apply("s1", follow_up("still here")).await,
            Applied::Injected,
            "a stale unregister does not evict the live turn"
        );
    }

    /// Once a live turn's inbox is closed, a follow-up isn't taken: what the
    /// turn heard is what came before.
    #[tokio::test]
    async fn a_closed_inbox_takes_no_more_follow_ups() {
        let turns = LiveTurns::new("allan");
        let (_turn, inbox) = begin(&turns, "s1").await;
        let first = turns.apply("s1", follow_up("and main")).await;
        assert_eq!(first, Applied::Injected);
        let heard = inbox.heard.clone().unwrap();
        drop(inbox);
        let late = turns.apply("s1", follow_up("and docs")).await;
        assert_eq!(late, Applied::NotLive);
        let heard: Vec<_> = heard.take().into_iter().map(|h| h.text).collect();
        assert_eq!(heard, ["and main"]);
    }

    /// A message the turn may not have is neither heard nor waiting, and
    /// what waits is still counted off in order.
    #[tokio::test]
    async fn a_message_the_turn_may_not_have_leaves_what_it_heard_and_what_waits() {
        let turns = LiveTurns::new("allan");
        let (turn, inbox) = begin(&turns, "s1").await;
        for id in ["c-1", "c-2", "c-3"] {
            let said = InjectedMessage::UserMessage {
                text: format!("said as {id}"),
                user: "u1".into(),
                external_id: Some(id.into()),
            };
            let taken = turns.apply("s1", Control::Inject(said)).await;
            assert_eq!(taken, Applied::Injected);
        }
        let log = turns.heard("s1").expect("live");
        assert_eq!(log.lets("c-2"), None);
        log.judged("c-1", true);
        log.judged("c-2", false);
        assert_eq!(
            (log.lets("c-1"), log.lets("c-2")),
            (Some(true), Some(false))
        );
        assert_eq!(log.refused(), ["c-2"]);
        assert_eq!(log.ids(), ["c-1", "c-3"]);
        turn.watch()
            .note(&ProgressEvent::InjectedMessage { count: 1 });
        let ids = |heard: Vec<Heard>| -> Vec<_> {
            heard.into_iter().filter_map(|h| h.external_id).collect()
        };
        assert_eq!(ids(turn.untaken().waiting()), ["c-3"]);
        assert_eq!(ids(inbox.heard.unwrap().take()), ["c-1", "c-3"]);
    }

    #[tokio::test]
    async fn injection_reaches_the_inbox_until_the_turn_is_stopped() {
        let turns = LiveTurns::new("allan");
        let (turn, mut inbox) = begin(&turns, "s1").await;
        assert_eq!(inbox.self_serve, SelfServe::Unanswerable);
        assert_eq!(
            turns.apply("s1", follow_up("and main")).await,
            Applied::Injected
        );
        assert!(
            matches!(inbox.rx.recv().await, Some(InjectedMessage::UserMessage { text, .. }) if text == "and main")
        );

        turn.entry.cancel.cancel();
        assert_eq!(
            turns.apply("s1", follow_up("too late")).await,
            Applied::NotLive,
            "a dying turn absorbs nothing"
        );
        assert_eq!(turns.apply("nope", Control::Cancel).await, Applied::NotLive);
    }

    /// The turn keeps, beside it, each follow-up it took in as it arrived,
    /// under the client's id for it: an approval answer and the hub's own
    /// injections are no one's message, and a refused one never arrived.
    #[tokio::test]
    async fn the_follow_ups_a_turn_takes_in_are_heard_as_they_arrive() {
        let turns = LiveTurns::new("allan");
        let (turn, inbox) = begin(&turns, "s1").await;
        let heard = inbox.heard.expect("a live turn's inbox logs what it hears");
        let before = chrono::Utc::now();
        assert_eq!(
            turns
                .apply(
                    "s1",
                    Control::from(TurnControl::FollowUp {
                        text: "we talked about it".into(),
                        user: "u1".into(),
                        place: None,
                        queue: false,
                        id: Some("c-2".into()),
                        origin: None,
                    })
                )
                .await,
            Applied::Injected
        );
        turns
            .apply(
                "s1",
                Control::Inject(InjectedMessage::UserMessage {
                    text: "job finished".into(),
                    user: "system".into(),
                    external_id: None,
                }),
            )
            .await;
        turns
            .apply(
                "s1",
                Control::from(TurnControl::Approval {
                    request_id: "r1".into(),
                    approved: true,
                    user: "u1".into(),
                    choice: None,
                }),
            )
            .await;
        turn.entry.cancel.cancel();
        assert_eq!(
            turns.apply("s1", follow_up("too late")).await,
            Applied::NotLive
        );
        let taken = heard.take();
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!(
            (taken[0].text.as_str(), taken[0].external_id.as_deref()),
            ("we talked about it", Some("c-2"))
        );
        assert!(taken[0].at >= before && taken[0].at <= chrono::Utc::now());
        assert!(heard.take().is_empty(), "taken once");
    }

    /// One sent again under its id is the message the turn has, which it is
    /// known to have before it can act on it; one with no id is always new.
    #[tokio::test]
    async fn a_follow_up_sent_again_under_its_id_reaches_the_turn_once() {
        let turns = LiveTurns::new("allan");
        let (turn, mut inbox) = begin(&turns, "s1").await;
        let named = |id: Option<&str>| {
            Control::from(TurnControl::FollowUp {
                text: "don't merge that".into(),
                user: "u1".into(),
                place: None,
                queue: false,
                id: id.map(str::to_string),
                origin: None,
            })
        };
        assert!(turns.follow_ups("s1").is_empty());
        for id in [Some("c-1"), Some("c-1"), None, None, Some("c-2")] {
            assert_eq!(turns.apply("s1", named(id)).await, Applied::Injected);
        }
        assert_eq!(turns.follow_ups("s1"), ["c-1", "c-2"]);
        assert_eq!(turn.untaken().waiting().len(), 4, "it waits once too");
        let given = std::iter::from_fn(|| inbox.rx.try_recv().ok()).count();
        assert_eq!(given, 4);
        drop(turn);
        assert!(turns.follow_ups("s1").is_empty(), "gone with the turn");
    }

    /// The message a turn began on, sent again before the turn has saved it
    /// or as it ends, is no follow-up: not handed to it, nor left by it to
    /// be saved again.
    #[tokio::test]
    async fn the_message_a_turn_began_on_sent_again_is_no_follow_up() {
        let turns = LiveTurns::new("allan");
        let (turn, mut inbox) = turns
            .begin_on("s1", SelfServe::Unanswerable, None, Some("c-1"), None)
            .await
            .unwrap();
        let named = |id: &str| {
            Control::from(TurnControl::FollowUp {
                text: "don't merge that".into(),
                user: "u1".into(),
                place: None,
                queue: false,
                id: Some(id.to_string()),
                origin: None,
            })
        };
        assert_eq!(turns.apply("s1", named("c-1")).await, Applied::Injected);
        assert!(inbox.rx.try_recv().is_err());
        assert!(turns.follow_ups("s1").is_empty());
        assert!(turn.untaken().waiting().is_empty());

        assert_eq!(turns.apply("s1", named("c-2")).await, Applied::Injected);
        assert!(inbox.rx.try_recv().is_ok(), "another is one");
        turn.entry.cancel.cancel();
        assert_eq!(turns.apply("s1", named("c-1")).await, Applied::Injected);
        assert_eq!(turns.apply("s1", named("c-3")).await, Applied::NotLive);
        let left = inbox.heard.unwrap().take();
        let left: Vec<_> = left.iter().map(|h| h.external_id.as_deref()).collect();
        assert_eq!(left, [Some("c-2")]);
    }

    /// A person's follow-up waits on the turn from when it is handed to it
    /// until the run says it took it in, oldest first; the hub's own
    /// injections never wait.
    #[tokio::test]
    async fn a_follow_up_waits_on_the_turn_until_its_run_takes_it_in() {
        let turns = LiveTurns::new("agent");
        let (turn, _inbox) = begin(&turns, "s1").await;
        let untaken = turn.untaken();
        for text in ["first", "second"] {
            assert_eq!(turns.apply("s1", follow_up(text)).await, Applied::Injected);
        }
        turns
            .apply(
                "s1",
                Control::Inject(InjectedMessage::UserMessage {
                    text: "job finished".into(),
                    user: "system".into(),
                    external_id: None,
                }),
            )
            .await;
        let texts = |u: &Untaken| u.waiting().into_iter().map(|h| h.text).collect::<Vec<_>>();
        assert_eq!(texts(&untaken), ["first", "second"]);
        assert!(
            !turn.is_cancelled(),
            "what the person writes never stops it"
        );

        turn.watch()
            .note(&ProgressEvent::InjectedMessage { count: 1 });
        assert_eq!(texts(&untaken), ["second"]);
        turn.watch()
            .note(&ProgressEvent::InjectedMessage { count: 2 });
        assert!(untaken.waiting().is_empty());
        assert_eq!(
            turns.apply("s1", follow_up("third")).await,
            Applied::Injected
        );
        assert_eq!(
            texts(&untaken),
            ["third"],
            "the hub's own was taken with it"
        );
        turn.watch()
            .note(&ProgressEvent::InjectedMessage { count: 5 });
        assert!(untaken.waiting().is_empty(), "never more than waits");
    }

    /// A follow-up is among where the turn's messages came from once its run
    /// has it, not before.
    #[test]
    fn a_follow_ups_origin_is_the_turns_once_it_is_taken_in() {
        use workforce_core::origin::{App, Mode};
        let typed = MessageOrigin::new(App::Desk, Mode::Text);
        let log = HeardLog::default();
        let said = InjectedMessage::UserMessage {
            text: "and the docs?".into(),
            user: "robin".into(),
            external_id: None,
        };
        let origins = log.origins();
        log.untaken.handed(Heard::of(&said, Some(typed)));
        assert!(origins.so_far().is_empty());
        log.untaken.took(1);
        assert_eq!(origins.so_far(), [typed]);
    }

    /// The session's turn is held until what a turn left of its follow-ups
    /// is kept, once something undertook to keep it; otherwise not at all.
    #[tokio::test]
    async fn the_turn_waits_for_its_left_follow_ups_to_be_kept() {
        let log = HeardLog::default();
        tokio::time::timeout(Duration::from_millis(50), log.settled(SETTLE_WAIT))
            .await
            .expect("nothing undertook to keep them: no wait");
        log.arm();
        let keeper = log.clone();
        let started = tokio::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            keeper.kept();
        });
        log.settled(SETTLE_WAIT).await;
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(started.elapsed() < SETTLE_WAIT);
    }

    #[tokio::test]
    async fn a_message_after_the_answer_winds_the_turn_up_instead() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begin(&turns, "s1").await;
        turn.watch().note(&ProgressEvent::AnswerSettled);
        let offered = tokio::spawn({
            let turns = Arc::clone(&turns);
            async move { turns.apply("s1", follow_up("next question")).await }
        });
        let reviews = turn.cancel_token();
        let ending = turn
            .drive(tokio::spawn(async move {
                reviews.cancelled().await;
                Ok(crate::serve::reply_only("done".into()))
            }))
            .await;
        assert!(turn.is_cancelled(), "the reviews still running are stopped");
        assert!(
            matches!(ending, Ending::Finished(Ok(_))),
            "the answer is kept"
        );
        drop(turn);
        assert_eq!(offered.await.unwrap(), Applied::NotLive);
    }

    #[tokio::test]
    async fn the_hub_s_own_note_after_the_answer_never_winds_the_turn_up() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begin(&turns, "s1").await;
        turn.watch().note(&ProgressEvent::AnswerSettled);
        let note = Control::Inject(InjectedMessage::UserMessage {
            text: "replied quickly".into(),
            user: "system".into(),
            external_id: None,
        });
        assert_eq!(turns.apply("s1", note).await, Applied::NotLive);
        assert!(!turn.is_cancelled());
    }

    #[tokio::test]
    async fn a_stop_resolves_only_once_the_turn_has_settled() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begin(&turns, "s1").await;
        let stopping = tokio::spawn({
            let turns = Arc::clone(&turns);
            async move { turns.apply("s1", Control::Cancel).await }
        });
        let ending = turn.drive(pending()).await;
        assert!(matches!(ending, Ending::Stopped));
        assert!(!stopping.is_finished(), "not acknowledged before settling");
        drop(turn);
        assert_eq!(stopping.await.unwrap(), Applied::Settled);
        assert_eq!(turns.apply("s1", Control::Cancel).await, Applied::NotLive);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_that_cannot_settle_reports_unsettled() {
        let turns = LiveTurns::new("allan");
        let (_turn, _inbox) = begin(&turns, "s1").await;
        assert_eq!(turns.apply("s1", Control::Cancel).await, Applied::Unsettled);
    }

    #[tokio::test]
    async fn a_stop_after_the_answer_settled_lets_the_turn_finish() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begin(&turns, "s1").await;
        turn.watch().note(&ProgressEvent::AnswerSettled);
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = finished.await;
            Ok(crate::serve::reply_only("done".into()))
        });
        turn.entry.cancel.cancel();
        let driving = tokio::spawn(async move { (turn.drive(handle).await, turn) });
        tokio::task::yield_now().await;
        finish.send(()).unwrap();
        let (ending, _turn) = driving.await.unwrap();
        assert!(
            matches!(ending, Ending::Finished(Ok(_))),
            "not aborted once answered"
        );
    }

    #[tokio::test]
    async fn a_cooperative_stop_is_still_a_stop() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begin(&turns, "s1").await;
        turn.entry.cancel.cancel();
        let ending = turn
            .drive(tokio::spawn(async {
                Err(eyre::eyre!("Cancelled by user"))
            }))
            .await;
        assert!(matches!(ending, Ending::Stopped));
    }

    #[tokio::test]
    async fn a_panicking_turn_fails_and_an_error_finishes() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begin(&turns, "s1").await;
        let ending = turn.drive(tokio::spawn(async { panic!("boom") })).await;
        assert!(matches!(ending, Ending::Failed(_)));
        let ending = turn
            .drive(tokio::spawn(async { Err(eyre::eyre!("provider down")) }))
            .await;
        assert!(matches!(ending, Ending::Finished(Err(_))));
    }

    #[tokio::test]
    async fn the_relay_goes_quiet_on_a_stop_before_the_answer() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begin(&turns, "s1").await;
        let (progress_tx, progress_rx) = mpsc::channel(8);
        let (relay_tx, mut relay_rx) = mpsc::channel(8);
        let relaying = tokio::spawn(relay(progress_rx, relay_tx, turn.watch()));
        progress_tx.send(ProgressEvent::StreamStart).await.unwrap();
        assert!(matches!(
            relay_rx.recv().await,
            Some(ProgressEvent::StreamStart)
        ));
        turn.entry.cancel.cancel();
        relaying.await.unwrap();
        let _ = progress_tx.send(ProgressEvent::StreamEnd).await;
        assert!(relay_rx.recv().await.is_none(), "nothing after the stop");
    }

    #[test]
    fn a_stopped_turn_closes_silently() {
        assert!(matches!(
            ending(Ok(Err(eyre::eyre!("aborted"))), true),
            Ending::Stopped
        ));
    }

    #[test]
    fn turn_control_maps_to_injected_messages() {
        assert!(matches!(
            Control::from(TurnControl::Cancel),
            Control::Cancel
        ));
        assert!(matches!(
            Control::from(TurnControl::Approval {
                request_id: "r1".into(),
                approved: false,
                user: "u1".into(),
                choice: None,
            }),
            Control::Inject(InjectedMessage::ApprovalResponse {
                approved: false,
                ..
            })
        ));
        assert!(matches!(
            Control::from(TurnControl::FollowUp {
                text: "hi".into(),
                user: "u1".into(),
                place: Some(DeskPlace::Dm { thread: None }),
                queue: true,
                id: None,
                origin: None,
            }),
            Control::FollowUp {
                message: InjectedMessage::UserMessage {
                    external_id: None,
                    ..
                },
                place: Some(DeskPlace::Dm { thread: None }),
                queue: true,
                origin: None,
            }
        ));
        // The client's id for a follow-up is the one it is saved under.
        assert!(matches!(
            Control::from(TurnControl::FollowUp {
                text: "hi".into(),
                user: "u1".into(),
                place: Some(DeskPlace::Dm { thread: None }),
                queue: false,
                id: Some("c-1".into()),
                origin: None,
            }),
            Control::FollowUp {
                message: InjectedMessage::UserMessage {
                    external_id: Some(ref id),
                    ..
                },
                ..
            } if id == "c-1"
        ));
    }

    fn follow_up_from(place: Option<DeskPlace>) -> Control {
        Control::FollowUp {
            message: InjectedMessage::UserMessage {
                text: "and this".into(),
                user: "u1".into(),
                external_id: None,
            },
            place,
            queue: false,
            origin: None,
        }
    }

    fn queued_from(place: Option<DeskPlace>) -> Control {
        match follow_up_from(place) {
            Control::FollowUp { message, place, .. } => Control::FollowUp {
                message,
                place,
                queue: true,
                origin: None,
            },
            _ => unreachable!(),
        }
    }

    fn room_thread(thread: u128) -> DeskPlace {
        DeskPlace::Room {
            room: uuid::Uuid::from_u128(1),
            name: "Planning".into(),
            thread: Some(uuid::Uuid::from_u128(thread)),
        }
    }

    fn asked_in(place: DeskPlace) -> DeskTurnContext {
        let turn = workforce_core::desk::DeskTurn {
            place,
            speaker: workforce_core::desk::DeskSpeaker::Person,
            hop: 0,
            context: Vec::new(),
            message: None,
            spoken: false,
            voice: None,
            members: Vec::new(),
            edit: None,
            starts_thread: false,
        };
        DeskTurnContext::new(
            turn,
            "desk:room",
            None,
            false,
            Some("ref-1".into()),
            "reply-1".into(),
        )
    }

    #[test]
    fn the_mirror_follows_deltas_retractions_and_what_the_turn_is_doing() {
        use workforce_core::types::StreamDiscardReason;
        let mut mirror = TurnMirror::new(TurnStamp {
            turn_ref: Some("ref-1".into()),
            reply_id: "reply-1".into(),
        });
        let phase = |mirror: &TurnMirror| mirror.snapshot().status;
        assert_eq!(phase(&mirror), TurnPhase::Thinking);
        for event in [
            ProgressEvent::StreamStart,
            ProgressEvent::StreamDelta {
                text: "Checking ".into(),
            },
            ProgressEvent::StreamEnd,
            ProgressEvent::ToolStart {
                name: "github.search".into(),
                round: 1,
                detail: String::new(),
            },
        ] {
            mirror.observe(&event);
        }
        assert_eq!(phase(&mirror), TurnPhase::Working);
        for event in [
            ProgressEvent::StreamStart,
            ProgressEvent::StreamDelta {
                text: "a draft".into(),
            },
            ProgressEvent::StreamDiscard {
                reason: StreamDiscardReason::Interrupted,
            },
            ProgressEvent::RateLimited {
                wait_secs: 3,
                attempt: 1,
            },
        ] {
            mirror.observe(&event);
        }
        assert_eq!(phase(&mirror), TurnPhase::Waiting);
        mirror.observe(&ProgressEvent::StreamStart);
        mirror.observe(&ProgressEvent::StreamDelta {
            text: "the answer".into(),
        });
        let snapshot = mirror.snapshot();
        assert_eq!(snapshot.text, "Checking the answer");
        assert_eq!(snapshot.status, TurnPhase::Writing);
        assert_eq!(snapshot.stamp.reply_id, "reply-1");
    }

    /// A Desk turn's relay opens with a snapshot, and puts one in between
    /// two events when asked; another turn's relay never does.
    #[tokio::test]
    async fn a_desk_turn_s_relay_carries_its_snapshots_in_order() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = turns
            .begin(
                "s1",
                SelfServe::Answerable,
                Some(&asked_in(DeskPlace::Dm { thread: None })),
                None,
            )
            .await
            .unwrap();
        let (progress_tx, progress_rx) = mpsc::channel(8);
        let (relay_tx, mut relayed) = mpsc::channel(8);
        let relaying = tokio::spawn(relay(progress_rx, relay_tx, turn.watch()));
        progress_tx
            .send(ProgressEvent::StreamDelta { text: "Hel".into() })
            .await
            .unwrap();
        let opening = relayed.recv().await.unwrap();
        assert!(
            matches!(&opening, ProgressEvent::Snapshot(s) if s.text.is_empty()),
            "{opening:?}"
        );
        assert!(matches!(
            relayed.recv().await.unwrap(),
            ProgressEvent::StreamDelta { .. }
        ));
        assert_eq!(
            turns.apply("s1", Control::Snapshot).await,
            Applied::Injected
        );
        let asked = relayed.recv().await.unwrap();
        assert!(
            matches!(&asked, ProgressEvent::Snapshot(s) if s.text == "Hel"),
            "{asked:?}"
        );
        drop(progress_tx);
        relaying.await.unwrap();

        let (plain, _inbox) = begin(&turns, "s2").await;
        assert_eq!(turns.apply("s2", Control::Snapshot).await, Applied::NotLive);
        let (progress_tx, progress_rx) = mpsc::channel(8);
        let (relay_tx, mut relayed) = mpsc::channel(8);
        let relaying = tokio::spawn(relay(progress_rx, relay_tx, plain.watch()));
        progress_tx.send(ProgressEvent::StreamStart).await.unwrap();
        drop(progress_tx);
        assert!(matches!(
            relayed.recv().await.unwrap(),
            ProgressEvent::StreamStart
        ));
        relaying.await.unwrap();
    }

    /// A Desk turn's relay follows each event that changes the turn's card
    /// with the card, and passes a streamed delta on alone.
    #[tokio::test]
    async fn a_desk_turn_s_relay_follows_what_changes_its_card_with_the_card() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = turns
            .begin(
                "s1",
                SelfServe::Answerable,
                Some(&asked_in(DeskPlace::Dm { thread: None })),
                None,
            )
            .await
            .unwrap();
        let (progress_tx, progress_rx) = mpsc::channel(8);
        let (relay_tx, mut relayed) = mpsc::channel(8);
        let relaying = tokio::spawn(relay(progress_rx, relay_tx, turn.watch()));
        for event in [
            ProgressEvent::StreamDelta { text: "Hel".into() },
            ProgressEvent::ToolStart {
                name: "web.search".into(),
                round: 1,
                detail: "tower bridge".into(),
            },
        ] {
            progress_tx.send(event).await.unwrap();
        }
        drop(progress_tx);
        let mut kinds = Vec::new();
        while let Some(event) = relayed.recv().await {
            kinds.push(match event {
                ProgressEvent::Snapshot(_) => "snapshot".to_string(),
                ProgressEvent::StreamDelta { .. } => "delta".to_string(),
                ProgressEvent::ToolStart { .. } => "tool".to_string(),
                ProgressEvent::Progress(card) => format!("card:{}", card.steps[0].tool),
                ProgressEvent::AnswerSettled => "settled".to_string(),
                other => format!("{other:?}"),
            });
        }
        assert_eq!(
            kinds,
            ["snapshot", "delta", "tool", "card:web.search", "settled"]
        );
        relaying.await.unwrap();
    }

    #[tokio::test]
    async fn a_follow_up_from_another_place_is_refused_as_busy() {
        let turns = LiveTurns::new("allan");
        let (_turn, mut inbox) = turns
            .begin(
                "s1",
                SelfServe::Answerable,
                Some(&asked_in(room_thread(2))),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            turns
                .apply("s1", follow_up_from(Some(room_thread(3))))
                .await,
            Applied::Busy
        );
        assert!(!Applied::Busy.applied());
        assert!(inbox.rx.try_recv().is_err(), "nothing reached the turn");
        assert_eq!(
            turns
                .apply("s1", follow_up_from(Some(room_thread(2))))
                .await,
            Applied::Injected
        );
        assert_eq!(
            turns.apply("s1", follow_up_from(None)).await,
            Applied::Injected,
            "a surface that names no place steers as before"
        );
        assert!(inbox.rx.try_recv().is_ok() && inbox.rx.try_recv().is_ok());
    }

    /// A message sent to queue never reaches a working turn, from its own
    /// place or none, and a turn that isn't live leaves it to start one.
    #[tokio::test]
    async fn a_queued_message_waits_for_a_working_turn() {
        let turns = LiveTurns::new("allan");
        assert_eq!(
            turns
                .apply("s1", queued_from(Some(DeskPlace::Dm { thread: None })))
                .await,
            Applied::NotLive
        );
        let (_turn, mut inbox) = turns
            .begin(
                "s1",
                SelfServe::Answerable,
                Some(&asked_in(DeskPlace::Dm { thread: None })),
                None,
            )
            .await
            .unwrap();
        for place in [Some(DeskPlace::Dm { thread: None }), None] {
            assert_eq!(turns.apply("s1", queued_from(place)).await, Applied::Busy);
        }
        assert!(inbox.rx.try_recv().is_err(), "nothing reached the turn");
        assert_eq!(
            turns
                .apply("s1", follow_up_from(Some(DeskPlace::Dm { thread: None })))
                .await,
            Applied::Injected,
            "sent now, it steers as before"
        );
    }

    /// A turn whose answer is out is wound up for a queued message, as for
    /// a steer, so the message starts the next turn.
    #[tokio::test]
    async fn a_queued_message_winds_up_a_turn_that_has_answered() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begin(&turns, "s1").await;
        turn.watch().note(&ProgressEvent::AnswerSettled);
        let token = turn.cancel_token();
        let settling = tokio::spawn(async move {
            token.cancelled().await;
            drop(turn);
        });
        assert_eq!(
            turns
                .apply("s1", queued_from(Some(DeskPlace::Dm { thread: None })))
                .await,
            Applied::NotLive
        );
        settling.await.unwrap();
    }

    #[tokio::test]
    async fn a_turn_from_no_place_takes_any_follow_up() {
        let turns = LiveTurns::new("allan");
        let (_turn, _inbox) = begin(&turns, "s1").await;
        assert_eq!(
            turns
                .apply("s1", follow_up_from(Some(DeskPlace::Dm { thread: None })))
                .await,
            Applied::Injected
        );
    }

    fn named(id: Option<&str>) -> Control {
        Control::Inject(InjectedMessage::UserMessage {
            text: "and the docs?".into(),
            user: "u1".into(),
            external_id: id.map(Into::into),
        })
    }

    fn stop_of(id: &str, known: &[&str]) -> Control {
        Control::CancelMessage {
            id: id.into(),
            known: known.iter().map(|k| k.to_string()).collect(),
        }
    }

    async fn begun_on(turns: &Arc<LiveTurns>, id: &str) -> (LiveTurn, TurnInbox) {
        turns
            .begin_on("s1", SelfServe::Unanswerable, None, Some(id), None)
            .await
            .unwrap()
    }

    /// The stop of a message leaves a turn alone that is on another, or
    /// that newer words have joined, with an id or without.
    #[tokio::test]
    async fn the_stop_of_a_message_never_cuts_a_turn_newer_words_are_in() {
        let turns = LiveTurns::new("allan");
        let (turn, _inbox) = begun_on(&turns, "y").await;
        let stopped = turns.apply("s1", stop_of("x", &[])).await;
        assert_eq!(stopped, Applied::NotLive, "another message's turn");
        for id in ["x", "z"] {
            assert_eq!(turns.apply("s1", named(Some(id))).await, Applied::Injected);
        }
        for id in ["x", "y"] {
            let stopped = turns.apply("s1", stop_of(id, &[])).await;
            assert_eq!(stopped, Applied::Newer, "{id}");
            assert!(!stopped.applied());
        }
        turn.heard_log().beside("w".into());
        let stopped = turns.apply("s1", stop_of("z", &[])).await;
        assert_eq!(stopped, Applied::Newer, "reached it otherwise");
        assert_eq!(turns.apply("s1", named(None)).await, Applied::Injected);
        let stopped = turns.apply("s1", stop_of("w", &[])).await;
        assert_eq!(stopped, Applied::Newer, "one without an id");
        assert!(!turn.is_cancelled());
        drop(turn);

        let (turn, _inbox) = begun_on(&turns, "y").await;
        assert_eq!(turns.apply("s1", named(Some("x"))).await, Applied::Injected);
        let stopping = turns.apply("s1", stop_of("y", &["x"]));
        let (stopped, ()) = tokio::join!(stopping, async {
            turn.cancel_token().cancelled().await;
            drop(turn);
        });
        assert_eq!(stopped, Applied::Settled, "what joined it is known");
    }

    /// Stopped as a whole, before the stop of one message or after it, a turn
    /// was stopped for no message.
    #[tokio::test]
    async fn a_turn_stopped_as_a_whole_was_not_stopped_for_one_message() {
        let turns = LiveTurns::new("allan");
        let stops = async |stops: [Control; 2]| {
            let (turn, _inbox) = begun_on(&turns, "x").await;
            let log = turn.heard_log();
            let [first, second] = stops.map(|stop| turns.apply("s1", stop));
            let ends = async {
                turn.cancel_token().cancelled().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                drop(turn);
            };
            let (first, second, ()) = tokio::join!(first, second, ends);
            assert_eq!([first, second], [Applied::Settled; 2]);
            log.cut_knowing()
        };
        let one = || stop_of("x", &["k"]);
        assert_eq!(stops([one(), one()]).await, Some(vec!["k".into()]));
        assert_eq!(stops([Control::Cancel, one()]).await, None);
        assert_eq!(stops([one(), Control::Cancel]).await, None);
    }

    /// A message said as an earlier one is stopped is either in the turn,
    /// which goes on, or left for the next: never in a turn that is cut.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_racing_the_stop_of_another_is_never_in_the_turn_it_cuts() {
        let turns = LiveTurns::new("allan");
        for round in 0..500 {
            let (turn, mut inbox) = begun_on(&turns, "x").await;
            let cut = turn.cancel_token();
            let stopping = tokio::spawn({
                let turns = Arc::clone(&turns);
                async move { turns.apply("s1", stop_of("x", &[])).await }
            });
            if round % 2 == 0 {
                tokio::task::yield_now().await;
            }
            let joined = turns.apply("s1", named(Some("y"))).await;
            if joined == Applied::Injected {
                assert_eq!(stopping.await.unwrap(), Applied::Newer);
                assert!(!cut.is_cancelled() && inbox.rx.try_recv().is_ok());
                drop(turn);
            } else {
                assert_eq!(joined, Applied::NotLive);
                cut.cancelled().await;
                drop(turn);
                assert!(stopping.await.unwrap() != Applied::Newer);
                assert!(inbox.rx.try_recv().is_err());
            }
        }
    }

    /// Against a real NATS server with the hub's streams in place:
    /// `WORKFORCE_TEST_NATS_URL=nats://localhost:4222`.
    #[tokio::test]
    async fn control_reaches_only_a_live_turn_over_nats() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let nats = async_nats::connect(url).await.expect("connect");
        workforce_nats::streams::StreamManager::new(async_nats::jetstream::new(nats.clone()), 1)
            .ensure_all_streams()
            .await
            .expect("streams");
        let turns = LiveTurns::new(format!("allan-{}", uuid::Uuid::new_v4().simple()));
        let request = |control: &TurnControl| {
            let subject = workforce_nats::subjects::turn_control(&turns.agent_id, "s1");
            let payload = serde_json::to_vec(control).unwrap();
            let nats = nats.clone();
            async move { nats.request(subject, payload.into()).await }
        };

        let idle = request(&TurnControl::Cancel).await;
        assert!(
            matches!(&idle, Err(e) if e.kind() == async_nats::RequestErrorKind::NoResponders),
            "nobody holds the turn, and no stream answers in its place: {idle:?}"
        );

        let (turn, _inbox) = turns
            .begin("s1", SelfServe::Unanswerable, None, Some(nats.clone()))
            .await
            .unwrap();
        let stopping = tokio::spawn(request(&TurnControl::Cancel));
        let ending = turn.drive(pending()).await;
        assert!(matches!(ending, Ending::Stopped));
        drop(turn);
        let reply = stopping.await.unwrap().expect("the owner replies");
        let reply: TurnControlReply = serde_json::from_slice(&reply.payload).unwrap();
        assert!(reply.applied);

        let (in_a_room, _inbox) = turns
            .begin(
                "s1",
                SelfServe::Answerable,
                Some(&asked_in(room_thread(2))),
                Some(nats.clone()),
            )
            .await
            .unwrap();
        let elsewhere = TurnControl::FollowUp {
            text: "and this".into(),
            user: "u1".into(),
            place: Some(room_thread(3)),
            queue: false,
            id: None,
            origin: None,
        };
        let reply = request(&elsewhere).await.expect("the owner replies");
        let reply: TurnControlReply = serde_json::from_slice(&reply.payload).unwrap();
        assert_eq!(
            reply,
            TurnControlReply {
                applied: false,
                refused: Some(REFUSED_BUSY.into())
            }
        );

        drop(in_a_room);

        // Another copy of the hub sends the turn the message it began on,
        // which it hasn't saved yet, then one it doesn't have.
        let (_turn, mut inbox) = turns
            .begin_on(
                "s1",
                SelfServe::Unanswerable,
                None,
                Some("c-1"),
                Some(nats.clone()),
            )
            .await
            .unwrap();
        for (id, given) in [("c-1", false), ("c-2", true)] {
            let sent = TurnControl::FollowUp {
                text: "ship it".into(),
                user: "u1".into(),
                place: None,
                queue: false,
                id: Some(id.into()),
                origin: None,
            };
            let reply = request(&sent).await.expect("the owner replies");
            let reply: TurnControlReply = serde_json::from_slice(&reply.payload).unwrap();
            assert!(reply.applied, "{id}");
            assert_eq!(inbox.rx.try_recv().is_ok(), given, "{id}");
        }
        for (id, refused) in [("c-1", Some(REFUSED_NEWER)), ("c-3", None)] {
            let stop = TurnControl::CancelMessage {
                id: id.into(),
                known: Vec::new(),
            };
            let reply = request(&stop).await.expect("the owner replies");
            let reply: TurnControlReply = serde_json::from_slice(&reply.payload).unwrap();
            assert_eq!((reply.applied, reply.refused.as_deref()), (false, refused));
        }
        assert!(!_turn.is_cancelled());
    }
}
