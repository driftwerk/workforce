//! Conducting a live turn: running it to its end on this instance, settling
//! its stop, and the events that close it for a chat client. The registry the
//! turn lives in is [`crate::hub_core::live_turns`].

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::mpsc;
use tracing::warn;
use workforce_agent::runner::{ProgressEvent, ServedLog};
use workforce_common::channels::desk::DeskTurnContext;
use workforce_core::code_citation::CodeCitation;
use workforce_nats::chat::ChatProgress;

use crate::broadcast::BroadcastMessage;
use crate::hub_core::live_turns::{relay, FORWARD_DRAIN, RELAY_BUFFER};
pub(crate) use crate::hub_core::live_turns::{Ending, LiveTurn, LiveTurns};
use crate::quick_reply::QuickTo;
use crate::serve::{AgentService, MessageProgress};

/// The messages a turn cut by a restart answered, as the turn that goes on
/// with it is to be on them.
pub(crate) struct PickedUp {
    /// The turn that goes on, named by the first of them.
    pub(crate) desk: DeskTurnContext,
    /// What each is kept in the session under, oldest first: the one the
    /// turn began on, then those that joined it.
    pub(crate) opening: String,
    pub(crate) joined: Vec<Option<String>>,
}

/// What a conducted turn came to.
pub(crate) struct Conducted {
    pub session_id: String,
    pub ending: Ending,
    code_citations: Vec<CodeCitation>,
    served: ServedLog,
}

impl Conducted {
    /// The events that close the turn for a chat client. A stopped turn closes
    /// silently: the client already finalized it, and a late `stream_end`
    /// would land on the reply to its next message.
    pub(crate) fn closing(&self, svc: &AgentService) -> Vec<ChatProgress> {
        match &self.ending {
            Ending::Finished(Ok(result)) => crate::chat_worker::after_answer(
                self.code_citations.clone(),
                crate::subscription::route_line(svc, &result.model, self.served.served().as_ref()),
            )
            .collect(),
            Ending::Finished(Err(e)) => vec![ChatProgress::Error {
                message: format!("Agent error: {e}"),
                about: None,
            }],
            Ending::Stopped => Vec::new(),
            Ending::Failed(e) => vec![ChatProgress::Error {
                message: format!("Agent task failed: {e}"),
                about: None,
            }],
        }
    }
}

/// What the next turn is told of one that was stopped: why, and what it
/// had got through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Handover {
    pub(crate) directive: &'static str,
    pub(crate) notes: Vec<String>,
}

impl Default for Handover {
    fn default() -> Self {
        Self {
            directive: crate::slack_manager::INTERRUPTED_DIRECTIVE,
            notes: Vec::new(),
        }
    }
}

/// Run a started turn to its end and settle it: its progress goes to
/// `forward` until a stop silences it, a stop before the answer aborts
/// the run, and the claim is released before this returns. What the person
/// writes meanwhile joins the turn and, when it waits too long, is replied
/// to quickly through `quick` ([`crate::quick_reply`]). The caller sends
/// the closing events, then drops the turn — which is what acknowledges a
/// stop.
pub(crate) async fn conduct<Fut>(
    turn: &mut LiveTurn,
    svc: &AgentService,
    progress: MessageProgress,
    forward: impl FnOnce(mpsc::Receiver<ProgressEvent>) -> Fut,
    quick: Option<QuickTo>,
) -> Conducted
where
    Fut: Future<Output = ()> + Send + 'static,
{
    let quickly =
        quick.map(|to| crate::quick_reply::watch(to, progress.session_id.clone(), turn.untaken()));
    conduct_handing_over(turn, svc, progress, forward, quickly, Handover::default).await
}

/// [`conduct`], its quick replies watched by `quickly` until its run ends,
/// a stopped turn handed over to the next as `handover` says once it has
/// stopped.
pub(crate) async fn conduct_handing_over<Fut>(
    turn: &mut LiveTurn,
    svc: &AgentService,
    progress: MessageProgress,
    forward: impl FnOnce(mpsc::Receiver<ProgressEvent>) -> Fut,
    quickly: Option<tokio_util::task::AbortOnDropHandle<()>>,
    handover: impl FnOnce() -> Handover,
) -> Conducted
where
    Fut: Future<Output = ()> + Send + 'static,
{
    let MessageProgress {
        progress_rx,
        handle,
        session_id,
        turn_token,
        turn_claim_id,
        code_citations,
        served,
        ..
    } = progress;
    turn.alias(&session_id).await;
    let (relay_tx, relay_rx) = mpsc::channel(RELAY_BUFFER);
    let relay = tokio::spawn(relay(progress_rx, relay_tx, turn.watch()));
    let forwarder = tokio::spawn(forward(relay_rx));
    let ending = turn.drive(handle).await;
    drop(quickly);
    if matches!(ending, Ending::Stopped) {
        forwarder.abort();
    } else if tokio::time::timeout(FORWARD_DRAIN, forwarder)
        .await
        .is_err()
    {
        warn!(session_id = %session_id, "Progress forwarder outlived its turn");
    }
    relay.abort();
    if matches!(ending, Ending::Stopped) {
        let Handover { directive, notes } = handover();
        crate::slack_manager::hand_over(svc, &session_id, Some(&turn_token), directive, notes)
            .await;
    }
    // Follow-ups a stopped turn leaves are saved before its claim goes, so
    // no next turn's question lands ahead of them.
    turn.follow_ups_kept().await;
    #[cfg(feature = "postgres")]
    crate::desk_crew::phone_said::turn_over(svc, turn, &ending).await;
    if let Some(claim_id) = turn_claim_id {
        crate::session_turn_claim::release_claim(&svc.sessions, &session_id, &claim_id).await;
    }
    Conducted {
        session_id,
        ending,
        code_citations,
        served,
    }
}

/// Why [`when_free`] gave up before its attempt ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unfreed {
    /// Another turn held the session past the wait.
    Busy,
    /// Told to stop waiting: the hub is shutting down.
    Stopped,
}

impl std::fmt::Display for Unfreed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "the conversation stayed busy",
            Self::Stopped => "the hub is shutting down",
        })
    }
}

impl std::error::Error for Unfreed {}

/// How often a session another instance holds is looked at again.
const RECHECK: Duration = Duration::from_millis(500);

/// Runs `attempt`, and again each time another turn held the session
/// `session` names ([`crate::session_turn_claim::held`]), once that turn has
/// let it go ([`let_go`]). Gives up past `within`, or once `stop` resolves.
pub(crate) async fn when_free<T, Fut>(
    service: &AgentService,
    session: impl Fn() -> Option<String>,
    within: Duration,
    stop: impl Future<Output = ()>,
    mut attempt: impl FnMut() -> Fut,
) -> eyre::Result<T>
where
    Fut: Future<Output = eyre::Result<T>>,
{
    let began = tokio::time::Instant::now();
    let deadline = began + within;
    let mut stop = std::pin::pin!(stop);
    loop {
        match attempt().await {
            Err(e) if crate::session_turn_claim::held(&e) => waits(&e, began, within),
            done => return done,
        }
        let session = session();
        let claimed = || {
            let (sessions, session) = (Arc::clone(&service.sessions), session.clone());
            async move {
                tokio::task::spawn_blocking(move || {
                    session.is_some_and(|s| {
                        sessions
                            .turn_claim_holder(&s)
                            .is_ok_and(|holder| holder.is_some())
                    })
                })
                .await
                .unwrap_or(false)
            }
        };
        tokio::select! {
            () = &mut stop => return Err(Unfreed::Stopped.into()),
            () = tokio::time::sleep_until(deadline) => return Err(Unfreed::Busy.into()),
            () = let_go(&service.live_turns, session.as_deref(), claimed) => {}
        }
    }
}

/// Says that a turn waits on `held`, the turn holding its session,
/// `began` waiting up to `within`.
fn waits(held: &eyre::Report, began: tokio::time::Instant, within: Duration) {
    let claim = held
        .chain()
        .find_map(|c| c.downcast_ref::<crate::session_turn_claim::TurnClaimHeld>());
    tracing::info!(
        holder = claim.and_then(|c| c.holder.as_deref()),
        expires_in_secs = claim.and_then(|c| c.expires_in_secs),
        waited_ms = began.elapsed().as_millis(),
        within_ms = within.as_millis(),
        "a turn waits for the one holding its session"
    );
}

/// Once the turn holding `session` lets it go: the end of the one live on
/// this instance, then the release of any claim on it (`claimed`), looked at
/// every [`RECHECK`]. With no session to watch, a [`RECHECK`] later.
async fn let_go<Claimed>(live: &LiveTurns, session: Option<&str>, claimed: impl Fn() -> Claimed)
where
    Claimed: Future<Output = bool>,
{
    let Some(session) = session else {
        return tokio::time::sleep(RECHECK).await;
    };
    live.ended(session).await;
    while claimed().await {
        tokio::time::sleep(RECHECK).await;
    }
}

/// How often a running turn says it still runs.
const ALIVE: Duration = Duration::from_secs(15);

/// What each of a running turn's alive beats says beside its start: the
/// thread of the DM a boss's own turn answers in, and what it is doing once
/// it has said nothing for a while.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Beat {
    pub(crate) thread: Option<String>,
    pub(crate) doing: Option<workforce_core::desk::Doing>,
}

/// Where a turn no connection asked for shows, from its start to its end, so
/// Desk shows it working and offers Stop (a boss's in its DM, a request's
/// pass in its conversation, a message from the person's phone): to the
/// Desk connections of every replica by the hub's bus, where it has one,
/// else to this one's.
#[derive(Clone)]
pub(crate) enum Shown {
    Bus {
        nats: async_nats::Client,
        /// The session's, and that of the one the turn rolled over from.
        subjects: Vec<String>,
    },
    Here(broadcast::Sender<BroadcastMessage>),
}

impl Shown {
    pub(crate) fn of(
        broadcast: &broadcast::Sender<BroadcastMessage>,
        service: &AgentService,
        sid: &str,
    ) -> Self {
        match service.nats() {
            Some(nats) => Self::Bus {
                nats,
                subjects: vec![progress_subject(service, sid)],
            },
            None => Self::Here(broadcast.clone()),
        }
    }

    /// This turn, rolled over from `old` into `new`: a DM left open on `old`
    /// still hears it.
    pub(crate) fn rolled(self, service: &AgentService, old: &str, new: &str) -> Self {
        match self {
            Self::Bus { nats, .. } => Self::Bus {
                nats,
                subjects: [new, old].map(|sid| progress_subject(service, sid)).into(),
            },
            Self::Here(tx) => Self::Here(both(tx, old.to_string())),
        }
    }

    pub(crate) async fn say(&self, sid: &str, progress: ChatProgress) {
        match self {
            Self::Bus { nats, subjects } => {
                for subject in subjects {
                    crate::chat_worker::publish_progress(nats, subject, progress.clone()).await;
                }
            }
            Self::Here(tx) => {
                if let Some(message) = crate::gateway::chat_progress_to_broadcast(progress, sid) {
                    let _ = tx.send(message);
                }
            }
        }
    }

    /// Says every [`ALIVE`] that the turn, begun now, still runs, and its
    /// `beat` as it stands, until dropped: Desk shows it working from that
    /// alone, between its answers and through its longest calls, where it
    /// answers.
    pub(crate) fn alive(
        &self,
        sid: &str,
        beat: impl Fn() -> Beat + Send + 'static,
    ) -> tokio_util::task::AbortOnDropHandle<()> {
        let (shown, sid, since) = (self.clone(), sid.to_string(), chrono::Utc::now());
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let mut tick = tokio::time::interval(ALIVE);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Beat { thread, doing } = beat();
                shown
                    .say(
                        &sid,
                        ChatProgress::Alive {
                            since,
                            thread,
                            doing,
                        },
                    )
                    .await;
            }
        }))
    }

    /// Close the turn `conducted`, on the message `turn_ref` when on one of
    /// its own, for Desk, its answer kept as `reply_id`:
    /// what closes it for a chat client, then its end. A turn that failed is
    /// said in words by the runner, once it keeps failing: its raw error is
    /// logged, never shown.
    pub(crate) async fn close(
        &self,
        sid: &str,
        conducted: &Conducted,
        svc: &AgentService,
        turn_ref: Option<String>,
        reply_id: Option<String>,
    ) {
        let end = ChatProgress::TurnEnd(workforce_common::channels::desk::TurnEnd {
            turn_ref,
            reply_id,
            command: false,
        });
        let closing = conducted
            .closing(svc)
            .into_iter()
            .filter(|p| !matches!(p, ChatProgress::Error { .. }));
        for p in closing.chain([end]) {
            self.say(sid, p).await;
        }
    }

    /// What passes the turn's progress on, as [`Self::say`] does. `mentions`
    /// are shown on this instance alone.
    pub(crate) fn forward(
        &self,
        sid: &str,
        mentions: Option<crate::gateway::Mentions>,
    ) -> impl FnOnce(mpsc::Receiver<ProgressEvent>) -> BoxFuture<'static, ()> {
        let (shown, sid) = (self.clone(), sid.to_string());
        move |rx| match shown {
            Self::Bus { nats, subjects } => {
                crate::chat_worker::forward_progress(rx, nats, subjects, true).boxed()
            }
            Self::Here(tx) => {
                crate::gateway::forward_local_progress(rx, tx, sid, false, mentions, None).boxed()
            }
        }
    }
}

fn progress_subject(service: &AgentService, sid: &str) -> String {
    workforce_nats::subjects::agent_progress(service.agent_id.as_str(), sid)
}

/// A sender that delivers each message as tagged and again tagged `old`: a
/// DM left open on a session the turn rolled over from still hears it.
fn both(
    tx: broadcast::Sender<BroadcastMessage>,
    old: String,
) -> broadcast::Sender<BroadcastMessage> {
    let (relay, mut rx) = broadcast::channel::<BroadcastMessage>(1024);
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(message) => {
                    let mut copy = message.clone();
                    copy.session_id = old.clone();
                    let _ = tx.send(message);
                    let _ = tx.send(copy);
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            }
        }
    });
    relay
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use workforce_agent::tools::approval::SelfServe;

    use super::*;

    #[tokio::test]
    async fn a_session_is_let_go_once_its_live_turn_ends_and_its_claim_is_released() {
        let live = LiveTurns::new("allan");
        let (turn, _inbox) = live
            .begin("s1", SelfServe::Unanswerable, None, None)
            .await
            .unwrap();
        let claimed = Arc::new(AtomicBool::new(true));
        let waiting = tokio::spawn({
            let (live, claimed) = (Arc::clone(&live), Arc::clone(&claimed));
            async move {
                let claimed = || std::future::ready(claimed.load(Ordering::Acquire));
                let_go(&live, Some("s1"), claimed).await
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(turn);
        tokio::time::sleep(RECHECK + Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "its claim still holds it");
        claimed.store(false, Ordering::Release);
        tokio::time::timeout(RECHECK * 3, waiting)
            .await
            .expect("let go once the claim is released")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_attempt_another_turn_held_is_made_again_once_it_lets_go() {
        let tmp = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        let (turn, _inbox) = service
            .begin_live_turn("s1", SelfServe::Unanswerable, None)
            .await
            .unwrap();
        let (tries, service) = (&AtomicUsize::new(0), &service);
        let attempt = move || async move {
            match tries.fetch_add(1, Ordering::AcqRel) {
                0 => Err(eyre::Report::new(
                    crate::session_turn_claim::TurnClaimHeld {
                        holder: Some("hub-2".into()),
                        expires_in_secs: Some(30),
                    },
                )),
                _ if service.live_turns.running("s1") => {
                    Err(eyre::Report::new(crate::hub_core::live_turns::TurnBusy))
                }
                n => Ok(n),
            }
        };
        let ran = async {
            when_free(
                service,
                || Some("s1".to_string()),
                Duration::from_secs(5),
                std::future::pending(),
                attempt,
            )
            .await
        };
        let ((), ran) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                drop(turn);
            },
            ran
        );
        assert_eq!(ran.unwrap(), 1, "made once more, after the turn ended");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_attempt_gives_up_past_its_wait_or_when_stopped_and_never_retries_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        let (_turn, _inbox) = service
            .begin_live_turn("s1", SelfServe::Unanswerable, None)
            .await
            .unwrap();
        let busy =
            || async { Err::<(), _>(eyre::Report::new(crate::hub_core::live_turns::TurnBusy)) };
        let session = || Some("s1".to_string());
        let waited = when_free(
            &service,
            session,
            Duration::from_millis(200),
            std::future::pending(),
            busy,
        )
        .await;
        assert_eq!(waited.unwrap_err().downcast_ref(), Some(&Unfreed::Busy));
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();
        let stopped = when_free(
            &service,
            session,
            Duration::from_secs(60),
            stop.cancelled(),
            busy,
        )
        .await;
        assert_eq!(stopped.unwrap_err().downcast_ref(), Some(&Unfreed::Stopped));
        let tries = &AtomicUsize::new(0);
        let failed = when_free(
            &service,
            session,
            Duration::from_secs(60),
            std::future::pending(),
            move || async move {
                tries.fetch_add(1, Ordering::AcqRel);
                Err::<(), _>(eyre::eyre!("the model refused"))
            },
        )
        .await;
        assert!(failed.is_err());
        assert_eq!(tries.load(Ordering::Acquire), 1);
    }
}
