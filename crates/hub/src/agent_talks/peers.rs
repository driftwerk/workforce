//! Reaching a talk's remote agent: its linked hub's `talk.send`, `talk.poll`
//! and `talk.history`, called through that hub's remote MCP as the person,
//! with the token Desk keeps for it (never a new one: minting revokes the
//! board sync's). Never its `agent.chat`, even where the token allows it:
//! that turn would have all the person's powers there.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use workforce_desk::board_sync::{Remote, RemoteError};
use workforce_desk::Desk;

use super::{FAILURES_MAX, FAILURES_UPDATING};
use crate::desk_board_sync::{HubRemote, NO_AGENT_LETS_YOU_IN};
use crate::gateway::GatewayState;

/// Whom a step reaches: the person's linked `hub`, known by `origin` when
/// the talk was allowed, and the agent `peer` there.
#[derive(Debug, Clone, Copy)]
pub struct Reach<'a> {
    pub person: &'a str,
    pub hub: &'a str,
    pub origin: &'a str,
    pub peer: &'a str,
}

/// Where a remote turn stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Turn {
    Done {
        session: String,
        reply: String,
    },
    Running {
        session: String,
        turn: String,
    },
    /// It waits on the person's OK on that hub.
    Waiting {
        session: String,
        turn: String,
    },
}

/// Why a step reached no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PeerError {
    /// Trying again won't help: the hub is unlinked or moved, its token is
    /// refused, or the agent doesn't let the person in.
    #[error("{0}")]
    Gone(String),
    /// The remote hub no longer holds the turn (it restarted): its reply,
    /// if any, is in the session.
    #[error("the remote turn is no longer held")]
    Unknown,
    /// The hub offers no such agent, or takes no talks. Before a talk began
    /// there it won't; once one has, a replica not updated yet may have
    /// answered.
    #[error("{0}")]
    Missing(String),
    #[error("{0}")]
    Again(String),
}

impl PeerError {
    /// How many steps in a row may fail like this before the talk does,
    /// `begun` once its hub has kept a session of it.
    pub fn most(&self, begun: bool) -> i32 {
        match self {
            Self::Gone(_) => 1,
            _ if begun => FAILURES_UPDATING,
            Self::Missing(_) => 1,
            Self::Unknown | Self::Again(_) => FAILURES_MAX,
        }
    }
}

/// A talk's transport.
#[async_trait]
pub trait Peers: Send + Sync {
    /// Sends `message` to `at`'s peer in its remote `session`, or a new one.
    async fn chat(
        &self,
        at: &Reach<'_>,
        message: &str,
        session: Option<&str>,
    ) -> Result<Turn, PeerError>;

    async fn poll(&self, at: &Reach<'_>, turn: &str) -> Result<Turn, PeerError>;

    /// The last reply in the remote `session`.
    async fn last_reply(&self, at: &Reach<'_>, session: &str) -> Result<Option<String>, PeerError>;
}

/// How long a send waits on the remote hub for its reply before it is
/// polled for.
const CHAT_WAIT_SECONDS: u64 = 20;
/// How many of a session's last messages are read for its last reply.
const HISTORY_READ: u64 = 10;
/// The longest a call to a linked hub takes.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The remote turn `answer` of `talk.send` or `talk.poll` tells of.
pub fn turn_of(answer: &Value) -> Result<Turn, PeerError> {
    let text = |key: &str| answer.get(key).and_then(Value::as_str).map(str::to_string);
    let session = text("session_id").ok_or_else(|| odd("no session"))?;
    match answer.get("status").and_then(Value::as_str) {
        Some("done") => Ok(Turn::Done {
            session,
            reply: text("reply").unwrap_or_default(),
        }),
        Some("running") => Ok(Turn::Running {
            session,
            turn: text("turn_id").ok_or_else(|| odd("no turn"))?,
        }),
        Some("approval_required") => Ok(Turn::Waiting {
            session,
            turn: text("turn_id").ok_or_else(|| odd("no turn"))?,
        }),
        _ => Err(odd("an unknown status")),
    }
}

/// The last reply among `talk.history`'s `answer`.
pub fn last_reply_of(answer: &Value) -> Option<String> {
    answer
        .get("messages")
        .and_then(Value::as_array)?
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .and_then(|m| m.get("content").and_then(Value::as_str))
        .map(str::to_string)
}

/// A linked hub's `answer` to a call, unless the hub parked the call for
/// the person's OK there: trying again would ask them again each time.
pub fn answered(answer: Value) -> Result<Value, PeerError> {
    match answer.get("status").and_then(Value::as_str) {
        Some("approval_pending") => Err(PeerError::Gone(
            "the hub asks for the person's OK before the agent may be reached: once it's given there, ask again".into(),
        )),
        _ => Ok(answer),
    }
}

fn odd(what: &str) -> PeerError {
    PeerError::Again(format!("the hub answered with {what}"))
}

/// What a linked hub's refusal means for a talk, in this hub's own words:
/// the remote hub's are outside data, so they are logged, never put in a
/// line a model reads.
pub fn peer_error(e: RemoteError) -> PeerError {
    let gone = |why: &str| PeerError::Gone(why.into());
    let again = |why: &str| PeerError::Again(why.into());
    match e {
        RemoteError::NoToken => gone("the hub turned the person's token away"),
        RemoteError::Refused(why) if why == NO_AGENT_LETS_YOU_IN => PeerError::Gone(why),
        RemoteError::Missing(_) => {
            PeerError::Missing("that agent isn't there for the person, or its hub doesn't take talks: it needs updating, or its admin has them off".into())
        }
        RemoteError::Failed(said) if said.starts_with("unknown turn") => PeerError::Unknown,
        // It ran: sent again, it would do again whatever it did.
        RemoteError::Failed(said) if said.starts_with("turn failed") => {
            gone("the agent there couldn't finish its answer")
        }
        RemoteError::Offline(_) => again("the hub didn't answer"),
        RemoteError::RateLimited { .. } => again("the hub asked to be called less often"),
        other => {
            tracing::warn!(
                said = %workforce_common::redact::redact_secrets(&other.to_string()),
                "a linked hub turned a talk's call away"
            );
            match other {
                RemoteError::Failed(_) => again("the hub couldn't pass the message on"),
                _ => gone("the hub refused the talk"),
            }
        }
    }
}

/// Linked hubs, reached through their remote MCP.
pub struct HubPeers {
    state: Arc<GatewayState>,
    desk: Desk,
    http: Arc<reqwest::Client>,
}

impl HubPeers {
    pub fn new(state: Arc<GatewayState>, desk: Desk) -> Self {
        let http = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            state,
            desk,
            http: Arc::new(http),
        }
    }

    /// `at`'s peer, through its hub as linked now: refused once the hub is
    /// unlinked or has moved since the talk was allowed.
    async fn remote(&self, at: &Reach<'_>) -> Result<HubRemote, PeerError> {
        let linked = super::link(&self.state, &self.desk, at.person, at.hub)
            .await
            .ok_or_else(|| PeerError::Gone("the hub is no longer linked".into()))?;
        if linked.origin != at.origin {
            return Err(PeerError::Gone(
                "the hub moved since the talk was allowed".into(),
            ));
        }
        HubRemote::for_talk(&linked.url, &linked.token, Arc::clone(&self.http), at.peer)
            .map_err(peer_error)
    }

    async fn call(&self, at: &Reach<'_>, tool: &str, args: Value) -> Result<Value, PeerError> {
        self.remote(at)
            .await?
            .call(tool, args)
            .await
            .map_err(peer_error)
            .and_then(answered)
    }
}

#[async_trait]
impl Peers for HubPeers {
    async fn chat(
        &self,
        at: &Reach<'_>,
        message: &str,
        session: Option<&str>,
    ) -> Result<Turn, PeerError> {
        let args = json!({
            "message": message,
            "session": session.unwrap_or("new"),
            "wait_seconds": CHAT_WAIT_SECONDS,
        });
        turn_of(&self.call(at, "talk.send", args).await?)
    }

    async fn poll(&self, at: &Reach<'_>, turn: &str) -> Result<Turn, PeerError> {
        turn_of(
            &self
                .call(at, "talk.poll", json!({ "turn_id": turn }))
                .await?,
        )
    }

    async fn last_reply(&self, at: &Reach<'_>, session: &str) -> Result<Option<String>, PeerError> {
        let args = json!({ "session_id": session, "last_n": HISTORY_READ });
        Ok(last_reply_of(&self.call(at, "talk.history", args).await?))
    }
}
