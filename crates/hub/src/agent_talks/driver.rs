//! Moving talks on: one loop per replica, every [`PASS`] and at once when a
//! talk here is given something to send. Each pass claims the open talks
//! due, by a lease kept in Postgres, so a talk is stepped by one replica at
//! a time and any replica picks it up after another stops. A step's every
//! write checks the talk is still open, so a Stop or a revoke that lands
//! while a call is out wins: the late reply is not kept.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio_util::sync::CancellationToken;
use workforce_desk::Desk;

use super::peers::{HubPeers, PeerError, Peers, Reach, Turn};
use super::{outbound, tell, Heard, Message, PgTalks, Talk, TalkError};
use crate::gateway::GatewayState;

/// How often a replica looks for talks due.
const PASS: Duration = Duration::from_secs(2);
/// How long a replica holds the talks it claimed.
const LEASE: TimeDelta = TimeDelta::seconds(90);
/// The most talks one pass claims.
const CLAIMS: i64 = 8;
/// How long a running remote turn waits before it is polled again.
const POLL: TimeDelta = TimeDelta::seconds(3);

static KICK: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Wakes this replica's loop at once: a talk here has something to send.
pub(crate) fn kick() {
    KICK.notify_one();
}

/// What a step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Its time ran out: it stopped.
    Stopped,
    /// It kept a message: a reply, or a line of the hub's.
    Kept(Message),
    /// It sent a message and waits on the remote agent's reply.
    Sent,
    /// It polled, and still waits on the remote agent.
    Waiting,
    /// Nothing waits to be sent.
    Idle,
    /// It failed, for good when `true`.
    Failed(bool),
}

/// Moves `talk` on by one step at `now`, through `peers`, its words sent
/// for the person named `name`.
pub async fn step(
    store: &PgTalks,
    peers: &dyn Peers,
    talk: &Talk,
    name: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Step, TalkError> {
    if talk.ends_at.is_some_and(|ends| ends <= now) {
        store.timed_out(talk.id, now).await?;
        return Ok(Step::Stopped);
    }
    let Some(origin) = talk.origin.as_deref() else {
        let ended = store
            .failed(talk.id, "the hub is no longer linked", true, now)
            .await?;
        return Ok(Step::Failed(ended));
    };
    let at = Reach {
        person: &talk.person,
        hub: &talk.hub,
        origin,
        peer: &talk.peer,
    };
    let session = talk.remote_session.as_deref();
    let (sent, heard) = match talk.remote_turn.as_deref() {
        Some(turn) => (None, polled(store, peers, &at, talk, turn).await?),
        None => match store.queued(talk.id).await? {
            None => {
                store.idle(talk.id).await?;
                return Ok(Step::Idle);
            }
            Some(m) => (
                Some(m.seq),
                peers
                    .chat(&at, &outbound(&m.text, m.speaker, name), session)
                    .await
                    .map(Polled::Turn),
            ),
        },
    };
    let polled = match heard {
        Ok(polled) => polled,
        Err(e) => {
            let ended = store
                .failed(talk.id, &e.to_string(), e.fatal(), now)
                .await?;
            return Ok(Step::Failed(ended));
        }
    };
    let waiting = format!(
        "{} is waiting for your OK on {} before it answers.",
        talk.peer, talk.hub
    );
    let lost = format!(
        "{}'s reply was lost when {} restarted: say it again if it's still needed.",
        talk.peer, talk.hub
    );
    let (session, heard) = match &polled {
        Polled::Turn(Turn::Done { session, reply }) => (session.as_str(), Heard::Reply(reply)),
        Polled::Turn(Turn::Running { session, turn }) => (session.as_str(), Heard::Running(turn)),
        Polled::Turn(Turn::Waiting { session, turn }) => (
            session.as_str(),
            Heard::Waiting {
                turn,
                line: &waiting,
            },
        ),
        Polled::Lost { session } => (session.as_str(), Heard::Lost(&lost)),
    };
    Ok(
        match store
            .heard(talk.id, sent, session, heard, now + POLL, now)
            .await?
        {
            Some(kept) => Step::Kept(kept),
            None if sent.is_some() => Step::Sent,
            None => Step::Waiting,
        },
    )
}

/// What a step learned of a remote turn: where it stands (a turn the hub
/// forgot as it restarted is done when its reply is in the session), or
/// lost.
enum Polled {
    Turn(Turn),
    /// The hub forgot the turn, and no new reply is in the session.
    Lost {
        session: String,
    },
}

/// Where `talk`'s running remote turn `turn` stands: read from its session
/// when the remote hub forgot it.
async fn polled(
    store: &PgTalks,
    peers: &dyn Peers,
    at: &Reach<'_>,
    talk: &Talk,
    turn: &str,
) -> Result<Result<Polled, PeerError>, TalkError> {
    let session = talk.remote_session.clone().unwrap_or_default();
    Ok(match peers.poll(at, turn).await {
        Err(PeerError::Unknown) => match peers.last_reply(at, &session).await {
            Ok(last) => {
                let kept = store.kept_reply(talk.id).await?;
                Ok(match last.filter(|reply| Some(reply) != kept.as_ref()) {
                    Some(reply) => Polled::Turn(Turn::Done { session, reply }),
                    None => Polled::Lost { session },
                })
            }
            Err(e) => Err(e),
        },
        other => other.map(Polled::Turn),
    })
}

/// Starts this replica's loop over the hub's talks, once they are opened,
/// until `cancel`.
pub fn drive(state: Arc<GatewayState>, desk: Desk, cancel: CancellationToken) {
    let peers = HubPeers::new(Arc::clone(&state), desk);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(PASS) => {}
                () = KICK.notified() => {}
            }
            if let Some(store) = super::installed() {
                pass(&state, &store, &peers).await;
            }
        }
    });
}

/// One pass: every talk due, stepped once.
async fn pass(state: &GatewayState, store: &PgTalks, peers: &dyn Peers) {
    let now = Utc::now();
    let due = match store.due(now, now + LEASE, CLAIMS).await {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!(error = %e, "claiming the talks due");
            return;
        }
    };
    futures::future::join_all(due.iter().map(|talk| async move {
        let name = crate::desk_surface::person_name(state.identity_store.as_ref(), &talk.person);
        match step(store, peers, talk, name.as_deref(), Utc::now()).await {
            Ok(Step::Kept(message)) => {
                tell::told(state, talk, &message).await;
                super::changed(&talk.person).await;
            }
            Ok(Step::Sent | Step::Stopped | Step::Failed(true)) => {
                super::changed(&talk.person).await
            }
            Ok(Step::Waiting | Step::Idle | Step::Failed(false)) => {}
            Err(e) => tracing::warn!(
                talk = %talk.id,
                error = %workforce_common::redact::redact_secrets(&e.to_string()),
                "a talk's step"
            ),
        }
    }))
    .await;
}
