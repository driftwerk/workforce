//! The hub's other replicas, as the job runner reaches them (DW-864).
//!
//! Job files live on the data directory every replica mounts, so any
//! replica can list a job and read its result. What a running job needs
//! from its runner is not on disk: its cancel token, its chain's driver and
//! its output streamer live in the memory of the replica that started it.
//! A cancel, chain cancel or stream toggle asked on another replica is
//! fanned out here, as the cross-instance stop is: every replica hears it,
//! the one holding the job acts on it and answers.

use std::time::Duration;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::runner::JobRunner;

/// The subject every replica listens on.
const SUBJECT: &str = "workforce.hub.jobs.ask";

/// How long an asker waits for the replica holding the job. Answers are
/// token flips and map reads; the wait only pads the round trip.
const ANSWER_WAIT: Duration = Duration::from_secs(2);

/// What one replica asks of the one holding a job or chain.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "ask", rename_all = "snake_case")]
pub enum PeerAsk {
    Cancel { job_id: String },
    CancelChain { chain_id: String },
    Stream { job_id: String, enabled: bool },
    StreamStatus { job_id: String },
}

/// The holding replica's answer: whether it did it, or, for a stream
/// status, whether streaming is on.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerAnswer {
    pub done: bool,
}

/// How a job runner reaches the runners of the same agent on the hub's
/// other replicas.
#[async_trait::async_trait]
pub trait JobPeers: Send + Sync {
    /// The answer of the replica holding what `ask` names for agent
    /// `agent_id`; `None` when none answers.
    async fn ask(&self, agent_id: &str, ask: &PeerAsk) -> Option<PeerAnswer>;
}

#[derive(Serialize, Deserialize)]
struct Request {
    agent_id: String,
    origin: String,
    #[serde(flatten)]
    ask: PeerAsk,
}

/// The replicas over plain NATS.
pub struct NatsPeers {
    nats: async_nats::Client,
}

#[async_trait::async_trait]
impl JobPeers for NatsPeers {
    async fn ask(&self, agent_id: &str, ask: &PeerAsk) -> Option<PeerAnswer> {
        let payload = serde_json::to_vec(&Request {
            agent_id: agent_id.to_string(),
            origin: workforce_common::instance::process_instance_id().to_string(),
            ask: ask.clone(),
        })
        .ok()?;
        let inbox = self.nats.new_inbox();
        let mut answers = match self.nats.subscribe(inbox.clone()).await {
            Ok(sub) => sub,
            Err(error) => {
                warn!(%error, "Asking the other replicas about a job failed");
                return None;
            }
        };
        if let Err(error) = self
            .nats
            .publish_with_reply(SUBJECT, inbox, payload.into())
            .await
        {
            warn!(%error, "Asking the other replicas about a job failed");
            return None;
        }
        let answer = tokio::time::timeout(ANSWER_WAIT, answers.next())
            .await
            .ok()??;
        serde_json::from_slice(&answer.payload).ok()
    }
}

/// Answers the other replicas' asks about this replica's jobs, and asks
/// them about theirs, for the whole process.
pub fn serve(nats: async_nats::Client) -> tokio::task::JoinHandle<()> {
    super::runner::connect_all_peers(std::sync::Arc::new(NatsPeers { nats: nats.clone() }));
    tokio::spawn(async move {
        let mut asks = match nats.subscribe(SUBJECT).await {
            Ok(sub) => sub,
            Err(error) => {
                warn!(%error, "Jobs can't be reached from the hub's other replicas: NATS refused the subscription");
                return;
            }
        };
        while let Some(msg) = asks.next().await {
            let Ok(request) = serde_json::from_slice::<Request>(&msg.payload) else {
                continue;
            };
            if request.origin == workforce_common::instance::process_instance_id() {
                continue;
            }
            let Some(reply) = msg.reply else { continue };
            let nats = nats.clone();
            tokio::spawn(async move {
                if let Some(answer) = answer_for(&request.agent_id, &request.ask).await {
                    if let Ok(payload) = serde_json::to_vec(&answer) {
                        let _ = nats.publish(reply, payload.into()).await;
                    }
                }
            });
        }
    })
}

/// The answer of whichever of this replica's runners for `agent_id` holds
/// what `ask` names.
pub(crate) async fn answer_for(agent_id: &str, ask: &PeerAsk) -> Option<PeerAnswer> {
    for runner in JobRunner::live(agent_id) {
        if let Some(answer) = runner.answer(ask).await {
            return Some(answer);
        }
    }
    None
}
