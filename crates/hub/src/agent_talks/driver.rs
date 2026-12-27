//! Moving talks on: one loop per replica, every [`PASS`] and at once when a
//! talk here is given something to send. Each pass claims the open talks
//! due, by a lease kept in Postgres, so a talk is stepped by one replica at
//! a time and any replica picks it up after another stops. A step's every
//! write checks the talk is still open and its lease still the one it
//! claimed, so a Stop or a revoke that lands while a call is out wins (the
//! late reply is not kept), and a step that outlived its lease writes
//! nothing. A message whose step died after sending it is sent again, under
//! the id it had ([`Said`]), so the remote hub never starts it twice.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio_util::sync::CancellationToken;
use workforce_desk::Desk;

use super::peers::{HubPeers, PeerError, Peers, Reach, Turn};
use super::{outbound, tell, Heard, Message, PgTalks, Talk, TalkError, FAILURES_UPDATING};
use crate::gateway::GatewayState;
use crate::remote_mcp::talk_said::Said;

/// How often a replica looks for talks due.
const PASS: Duration = Duration::from_secs(2);
/// How long a replica holds the talks it claimed: longer than a step may
/// take ([`STEP_MAX`]), so no other replica steps a talk while one does.
const LEASE: TimeDelta = TimeDelta::seconds(300);
/// The longest one step may take: a send or a poll, and the session read
/// after a forgotten turn, each with the remote hub's handshake.
const STEP_MAX: Duration = Duration::from_secs(270);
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
    /// It kept a message: a reply, or a line of the hub's.
    Kept(Message),
    /// It ended the talk, its time run out or failed for good, with the
    /// line that says why.
    Ended(Message),
    /// It sent a message and waits on the remote agent's reply.
    Sent,
    /// It polled, and still waits on the remote agent.
    Waiting,
    /// Nothing waits to be sent.
    Idle,
    /// It failed, and is tried again later.
    Retrying,
}

fn ended(line: Option<Message>) -> Step {
    line.map_or(Step::Retrying, Step::Ended)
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
        return Ok(ended(store.timed_out(talk, now).await?));
    }
    let Some(origin) = talk.origin.as_deref() else {
        return Ok(ended(
            store
                .failed(talk, "the hub is no longer linked", 1, now)
                .await?,
        ));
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
                store.idle(talk).await?;
                return Ok(Step::Idle);
            }
            Some(m) => (
                Some(m.seq),
                peers
                    .chat(
                        &at,
                        &Said::new(talk.id, m.seq).to_string(),
                        &outbound(&m.text, m.speaker, name),
                    )
                    .await
                    .map(Polled::Turn),
            ),
        },
    };
    let polled = match heard {
        Ok(polled) => polled,
        Err(e) => {
            return Ok(ended(
                store
                    .failed(talk, &e.to_string(), e.most(session.is_some()), now)
                    .await?,
            ))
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
            .heard(talk, sent, session, heard, now + POLL, now)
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
/// when the remote hub forgot it, and lost only once it stays unanswered, as
/// a hub that restarted picks its turns up again.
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
                    None if talk.failures + 1 < FAILURES_UPDATING => {
                        return Ok(Err(PeerError::Unknown))
                    }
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
    let peers: Arc<dyn Peers> = Arc::new(HubPeers::new(Arc::clone(&state), desk));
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

/// One pass: every talk due claimed, and each stepped once on its own, so
/// a slow hub holds up none of the others.
async fn pass(state: &Arc<GatewayState>, store: &Arc<PgTalks>, peers: &Arc<dyn Peers>) {
    let now = Utc::now();
    let due = match store.due(now, now + LEASE, CLAIMS).await {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!(error = %e, "claiming the talks due");
            return;
        }
    };
    for talk in due {
        let (state, store, peers) = (Arc::clone(state), Arc::clone(store), Arc::clone(peers));
        tokio::spawn(async move { stepped(&state, &store, peers.as_ref(), &talk).await });
    }
}

/// Steps `talk` once, within [`STEP_MAX`], and tells whom it concerns.
async fn stepped(state: &GatewayState, store: &PgTalks, peers: &dyn Peers, talk: &Talk) {
    let name = crate::desk_surface::person_name(state.identity_store.as_ref(), &talk.person);
    let done = tokio::time::timeout(
        STEP_MAX,
        step(store, peers, talk, name.as_deref(), Utc::now()),
    )
    .await;
    match done {
        Ok(Ok(Step::Kept(message) | Step::Ended(message))) => {
            tell::told(state, talk, &message).await;
            super::changed(&talk.person).await;
        }
        Ok(Ok(Step::Sent)) => super::changed(&talk.person).await,
        Ok(Ok(Step::Waiting | Step::Idle | Step::Retrying)) => {}
        Ok(Err(e)) => tracing::warn!(
            talk = %talk.id,
            error = %workforce_common::redact::redact_secrets(&e.to_string()),
            "a talk's step"
        ),
        Err(_) => tracing::warn!(talk = %talk.id, "a talk's step ran out of time"),
    }
}
