//! Node Invoke Tool — lets agents invoke device capabilities on connected clients.
//!
//! When an agent needs access to a device capability (camera, location, notifications, etc.),
//! it calls this tool. The tool sends a `node_invoke` request over the broadcast channel to
//! the WebSocket clients of the person the turn runs as. The device client executes the
//! command and sends back a `node_invoke_result`, which is matched by `invoke_id` and
//! returned to the agent when it comes from that same person's connection.
//!
//! **Several replicas.** A call waits on the replica its turn runs on, while
//! the person's device may be connected to any. With a bus
//! ([`PendingInvokes::serve`] over NATS), the request goes to every replica,
//! the asking one included, and each hands it to that person's connections
//! there, saying so when it had anyone to hand it to: no word from any within
//! `REPLY_WITHIN` means no device is connected. A result reaching a replica
//! that isn't waiting on it is carried to every replica, and the one waiting
//! takes it when it came from the asked person's connection. Without a bus,
//! all of it happens on this replica alone.
//!
//! Not the node relay: that reaches the one connection of a node registered
//! by its key, answering `node_tool_call`s, while a device here is any chat
//! connection of the person's, so moving onto it would need the device
//! clients changed.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use eyre::Result;
use futures::StreamExt;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use tracing::{info, warn};
use workforce_agent::tools::{Tool, ToolResult};
use workforce_gateway_client::protocol::NodeInvokeResult;

use crate::broadcast::BroadcastMessage;

const ASKED_SUBJECT: &str = "workforce.node_invoke.asked";
const ANSWERED_SUBJECT: &str = "workforce.node_invoke.answered";
/// How long the replicas are given to say they handed a request on, or that
/// one took a result.
const REPLY_WITHIN: Duration = Duration::from_secs(2);
const RESUBSCRIBE_AFTER: Duration = Duration::from_secs(5);

/// A request for the connections of `owner`, as every replica reads it.
#[derive(Debug, Serialize, Deserialize)]
struct Asked {
    owner: String,
    request: String,
}

impl Asked {
    /// Hands this to `owner`'s connections on `broadcast_tx`: whether it had
    /// anyone listening.
    fn hand(&self, broadcast_tx: &broadcast::Sender<BroadcastMessage>) -> bool {
        broadcast_tx
            .send(BroadcastMessage::node_invoke(
                &self.owner,
                self.request.clone(),
            ))
            .is_ok()
    }
}

/// A device's result, with the person whose connection sent it.
#[derive(Debug, Serialize, Deserialize)]
struct Answered {
    sender: String,
    result: NodeInvokeResult,
}

/// How the hub's replicas reach each other's device connections.
#[async_trait]
trait Bus: Send + Sync {
    /// Hands `asked` to its person's connections on every replica: whether
    /// any replica had anyone to hand it to.
    async fn ask(&self, asked: &Asked) -> Result<bool>;
    /// Carries `answered` to every replica: whether the one waiting on it
    /// took it.
    async fn answer(&self, answered: &Answered) -> bool;
}

/// The replicas, over NATS.
struct NatsBus(async_nats::Client);

impl NatsBus {
    /// Whether any replica replied to `body` on `subject` in time.
    async fn replied(&self, subject: &'static str, body: &impl Serialize) -> Result<bool> {
        let payload = serde_json::to_vec(body)?;
        match tokio::time::timeout(REPLY_WITHIN, self.0.request(subject, payload.into())).await {
            Ok(reply) => Ok(reply.map(|_| true)?),
            Err(_) => Ok(false),
        }
    }
}

#[async_trait]
impl Bus for NatsBus {
    async fn ask(&self, asked: &Asked) -> Result<bool> {
        self.replied(ASKED_SUBJECT, asked).await
    }

    async fn answer(&self, answered: &Answered) -> bool {
        self.replied(ANSWERED_SUBJECT, answered)
            .await
            .unwrap_or_else(|e| {
                warn!(
                    invoke_id = %answered.result.invoke_id,
                    error = %e,
                    "Carrying a device's result to the hub's other replicas failed"
                );
                false
            })
    }
}

fn read<T: DeserializeOwned>(payload: &[u8]) -> Option<T> {
    serde_json::from_slice(payload)
        .inspect_err(|e| warn!(error = %e, "An unreadable node invoke from another replica"))
        .ok()
}

/// The invocations awaiting a device's answer, by invoke id, each with the
/// person whose turn asked: a camera or a location is that person's, so only
/// their devices are asked and only their connections may answer.
#[derive(Default)]
pub struct PendingInvokes {
    waiting: Mutex<HashMap<String, PendingInvoke>>,
    bus: OnceLock<Arc<dyn Bus>>,
}

struct PendingInvoke {
    owner: String,
    reply: oneshot::Sender<NodeInvokeResult>,
}

/// A call's wait for its answer: the call is forgotten however the wait
/// ends.
struct Expected<'a> {
    pending: &'a PendingInvokes,
    invoke_id: String,
    answered: oneshot::Receiver<NodeInvokeResult>,
}

impl Drop for Expected<'_> {
    fn drop(&mut self) {
        self.pending.waiting.lock().remove(&self.invoke_id);
    }
}

impl PendingInvokes {
    /// Reaches every replica's device connections over NATS from now on:
    /// requests from any replica are handed to this one's connections on
    /// `broadcast_tx`, and results carried here reach the calls waiting
    /// here, for as long as the hub runs.
    pub fn serve(
        self: &Arc<Self>,
        nats: async_nats::Client,
        broadcast_tx: broadcast::Sender<BroadcastMessage>,
    ) -> JoinHandle<()> {
        self.connect(Arc::new(NatsBus(nats.clone())));
        let pending = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                match pending.relay(&nats, &broadcast_tx).await {
                    Ok(()) => warn!("Node invokes from other replicas ended; subscribing again"),
                    Err(e) => warn!(error = %e, "Relaying node invokes between replicas failed"),
                }
                tokio::time::sleep(RESUBSCRIBE_AFTER).await;
            }
        })
    }

    fn connect(&self, bus: Arc<dyn Bus>) {
        if self.bus.set(bus).is_err() {
            warn!("Node invoke bus already connected; keeping the first");
        }
    }

    async fn relay(
        &self,
        nats: &async_nats::Client,
        broadcast_tx: &broadcast::Sender<BroadcastMessage>,
    ) -> Result<()> {
        let mut asked = nats.subscribe(ASKED_SUBJECT).await?;
        let mut answered = nats.subscribe(ANSWERED_SUBJECT).await?;
        loop {
            let (msg, took) = tokio::select! {
                Some(msg) = asked.next() => {
                    let took = read::<Asked>(&msg.payload).is_some_and(|a| a.hand(broadcast_tx));
                    (msg, took)
                }
                Some(msg) = answered.next() => {
                    let took = read::<Answered>(&msg.payload)
                        .is_some_and(|a| self.fulfil(&a.sender, a.result));
                    (msg, took)
                }
                else => return Ok(()),
            };
            if let (true, Some(reply)) = (took, msg.reply) {
                if let Err(e) = nats.publish(reply, Default::default()).await {
                    warn!(error = %e, "Replying to another replica's node invoke failed");
                }
            }
        }
    }

    fn expect(&self, invoke_id: &str, owner: &str) -> Expected<'_> {
        let (reply, answered) = oneshot::channel();
        self.waiting.lock().insert(
            invoke_id.to_string(),
            PendingInvoke {
                owner: owner.to_string(),
                reply,
            },
        );
        Expected {
            pending: self,
            invoke_id: invoke_id.to_string(),
            answered,
        }
    }

    /// Hands `asked` to its person's connections, on every replica when
    /// there is a bus: whether anyone was listening.
    async fn ask(&self, asked: &Asked, broadcast_tx: &broadcast::Sender<BroadcastMessage>) -> bool {
        let Some(bus) = self.bus.get() else {
            return asked.hand(broadcast_tx);
        };
        bus.ask(asked).await.unwrap_or_else(|e| {
            warn!(error = %e, "Asking the hub's other replicas for a device failed; asking this one's alone");
            asked.hand(broadcast_tx)
        })
    }

    /// Hand `result`, from a connection of `sender`'s, to the call awaiting
    /// it, on this replica or, over the bus, another; anyone else's answer
    /// is refused and the call keeps waiting for its own device.
    pub async fn answer(&self, sender: Option<&str>, result: NodeInvokeResult) -> bool {
        let Some(sender) = sender else {
            return false;
        };
        let here = self.waiting.lock().contains_key(&result.invoke_id);
        match (here, self.bus.get()) {
            (false, Some(bus)) => {
                bus.answer(&Answered {
                    sender: sender.to_string(),
                    result,
                })
                .await
            }
            _ => self.fulfil(sender, result),
        }
    }

    fn fulfil(&self, sender: &str, result: NodeInvokeResult) -> bool {
        let mut waiting = self.waiting.lock();
        let theirs = waiting
            .get(&result.invoke_id)
            .is_some_and(|invoke| invoke.owner == sender);
        theirs
            && waiting
                .remove(&result.invoke_id)
                .is_some_and(|invoke| invoke.reply.send(result).is_ok())
    }
}

/// Agent tool that invokes a device capability on a connected node (iOS/Android/desktop client).
///
/// Supported commands:
/// - `camera.snap` — capture a photo from the device camera
/// - `camera.list` — list available cameras
/// - `location.get` — get the device's current GPS location
/// - `system.notify` — send a local notification on the device
pub struct NodeInvokeTool {
    broadcast_tx: broadcast::Sender<BroadcastMessage>,
    node_invoke_pending: Arc<PendingInvokes>,
}

impl NodeInvokeTool {
    pub fn new(
        broadcast_tx: broadcast::Sender<BroadcastMessage>,
        node_invoke_pending: Arc<PendingInvokes>,
    ) -> Self {
        Self {
            broadcast_tx,
            node_invoke_pending,
        }
    }
}

#[derive(Deserialize)]
struct NodeInvokeInput {
    command: String,
    #[serde(default)]
    params: Option<serde_json::Value>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[async_trait]
impl Tool for NodeInvokeTool {
    fn name(&self) -> &str {
        "node_invoke"
    }

    fn description(&self) -> &str {
        "Invoke capability on a connected device (camera, notify, etc)"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The device capability command to invoke (e.g",
                    "enum": ["camera.snap", "camera.list", "camera.clip", "location.get", "system.notify"]
                },
                "params": {
                    "type": "object",
                    "description": "Command-specific parameters"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Timeout in seconds (default: 15)",
                    "default": 15
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolResult> {
        let start = Instant::now();
        let input: NodeInvokeInput = serde_json::from_value(input)
            .map_err(|e| eyre::eyre!("Invalid node_invoke input: {}", e))?;

        let invoke_id = uuid::Uuid::new_v4().to_string();
        let timeout = Duration::from_secs(input.timeout_secs.unwrap_or(15));

        info!(
            invoke_id = %invoke_id,
            command = %input.command,
            "Sending node invoke request to connected device"
        );

        // Build the invoke request payload that the client will parse from the content field.
        let request_payload = serde_json::json!({
            "invoke_id": invoke_id,
            "command": input.command,
            "params": input.params,
            "timeout_ms": timeout.as_millis() as u64,
        });
        let content = serde_json::to_string(&request_payload)?;

        let Some(owner) = crate::user_config::current_identity_id() else {
            return Ok(ToolResult::failure(
                "A device belongs to a person, and this turn runs as nobody.",
                start.elapsed().as_millis() as u64,
            ));
        };

        // Expect the answer before asking (avoids race condition).
        let mut expected = self.node_invoke_pending.expect(&invoke_id, &owner);

        // Session-less, so it reaches the person's device whichever
        // conversation the turn runs in — and nobody else's.
        let asked = Asked {
            owner,
            request: content,
        };
        if !self
            .node_invoke_pending
            .ask(&asked, &self.broadcast_tx)
            .await
        {
            return Ok(ToolResult::failure(
                "No device clients connected. The user needs to connect a device (e.g. the Driftwerk iOS app) to use this capability.",
                start.elapsed().as_millis() as u64,
            ));
        }

        // Wait for the device to respond.
        match tokio::time::timeout(timeout, &mut expected.answered).await {
            Ok(Ok(result)) => {
                let elapsed = start.elapsed().as_millis() as u64;
                if result.ok {
                    info!(
                        invoke_id = %result.invoke_id,
                        command = %input.command,
                        duration_ms = elapsed,
                        "Node invoke succeeded"
                    );
                    Ok(ToolResult::success(
                        result.payload.unwrap_or(serde_json::Value::Null),
                        elapsed,
                    ))
                } else {
                    let error = result
                        .error
                        .unwrap_or_else(|| "Unknown device error".to_string());
                    warn!(
                        invoke_id = %result.invoke_id,
                        command = %input.command,
                        error = %error,
                        "Node invoke failed"
                    );
                    Ok(ToolResult::failure(error, elapsed))
                }
            }
            Ok(Err(_)) => Ok(ToolResult::failure(
                "Device disconnected before responding to the invoke request.",
                start.elapsed().as_millis() as u64,
            )),
            Err(_) => {
                warn!(
                    invoke_id = %invoke_id,
                    command = %input.command,
                    timeout_secs = timeout.as_secs(),
                    "Node invoke timed out"
                );
                Ok(ToolResult::failure(
                    format!(
                        "Device did not respond within {} seconds. The device may not support the '{}' command, or the app may be in the background.",
                        timeout.as_secs(),
                        input.command
                    ),
                    start.elapsed().as_millis() as u64,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Weak;

    use serde_json::json;
    use tokio::sync::mpsc;
    use workforce_agent::runner::CURRENT_USER_ID;

    use super::*;

    fn result(invoke_id: &str) -> NodeInvokeResult {
        serde_json::from_value(json!({
            "type": "node_invoke_result",
            "invoke_id": invoke_id,
            "ok": true,
        }))
        .unwrap()
    }

    fn replica() -> NodeInvokeTool {
        NodeInvokeTool::new(broadcast::channel(16).0, Arc::default())
    }

    /// A connection of `person`'s on `replica`, answering each request
    /// handed to it, as `sender`, with the command it was asked; what each
    /// answer came to is sent on the returned channel.
    fn device(
        replica: &NodeInvokeTool,
        person: &str,
        sender: &str,
    ) -> mpsc::UnboundedReceiver<bool> {
        let mut frames = replica.broadcast_tx.subscribe();
        let pending = Arc::clone(&replica.node_invoke_pending);
        let (person, sender) = (person.to_string(), sender.to_string());
        let (told, outcomes) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(frame) = frames.recv().await {
                if frame.target_identity.as_deref() != Some(person.as_str()) {
                    continue;
                }
                let request: serde_json::Value = serde_json::from_str(&frame.content).unwrap();
                let answer = NodeInvokeResult {
                    payload: Some(request["command"].clone()),
                    ..result(request["invoke_id"].as_str().unwrap())
                };
                if told
                    .send(pending.answer(Some(&sender), answer).await)
                    .is_err()
                {
                    return;
                }
            }
        });
        outcomes
    }

    async fn invoke(tool: &NodeInvokeTool, person: &str, timeout_secs: u64) -> ToolResult {
        let input = json!({ "command": "location.get", "timeout_secs": timeout_secs });
        CURRENT_USER_ID
            .scope(person.to_string(), tool.execute(input))
            .await
            .unwrap()
    }

    async fn nothing_more(outcomes: &mut mpsc::UnboundedReceiver<bool>) -> bool {
        tokio::time::timeout(Duration::from_millis(200), outcomes.recv())
            .await
            .is_err()
    }

    /// Replicas that reach each other directly, as NATS carries them.
    #[derive(Default)]
    struct Fleet(Mutex<Vec<(Weak<PendingInvokes>, broadcast::Sender<BroadcastMessage>)>>);

    impl Fleet {
        fn replicas<const N: usize>(self: &Arc<Self>) -> [NodeInvokeTool; N] {
            std::array::from_fn(|_| {
                let tool = replica();
                tool.node_invoke_pending
                    .connect(Arc::clone(self) as Arc<dyn Bus>);
                self.0.lock().push((
                    Arc::downgrade(&tool.node_invoke_pending),
                    tool.broadcast_tx.clone(),
                ));
                tool
            })
        }

        fn each(&self) -> Vec<(Arc<PendingInvokes>, broadcast::Sender<BroadcastMessage>)> {
            self.0
                .lock()
                .iter()
                .filter_map(|(pending, tx)| Some((pending.upgrade()?, tx.clone())))
                .collect()
        }
    }

    #[async_trait]
    impl Bus for Fleet {
        async fn ask(&self, asked: &Asked) -> Result<bool> {
            Ok(self
                .each()
                .iter()
                .fold(false, |handed, (_, tx)| asked.hand(tx) | handed))
        }

        async fn answer(&self, answered: &Answered) -> bool {
            self.each()
                .iter()
                .any(|(pending, _)| pending.fulfil(&answered.sender, answered.result.clone()))
        }
    }

    #[tokio::test]
    async fn only_the_person_a_device_was_asked_for_answers_the_call() {
        let pending = PendingInvokes::default();
        let mut expected = pending.expect("i1", "alice");

        assert!(!pending.answer(Some("bob"), result("i1")).await);
        assert!(!pending.answer(None, result("i1")).await);
        assert!(!pending.answer(Some("alice"), result("unknown")).await);
        assert!(
            expected.answered.try_recv().is_err(),
            "the call is still waiting"
        );

        assert!(pending.answer(Some("alice"), result("i1")).await);
        assert_eq!((&mut expected.answered).await.unwrap().invoke_id, "i1");
        assert!(
            !pending.answer(Some("alice"), result("i1")).await,
            "answered once"
        );
    }

    /// Alice's turn runs on one replica while her phone is connected to the
    /// other: the request reaches it once, and its answer comes back.
    #[tokio::test]
    async fn a_turn_on_one_replica_is_answered_by_a_device_on_another() {
        let fleet = Arc::new(Fleet::default());
        let [turn, held] = fleet.replicas();
        let mut answered = device(&held, "alice", "alice");

        let done = invoke(&turn, "alice", 5).await;

        assert!(done.success, "{:?}", done.error);
        assert_eq!(done.output, json!("location.get"));
        assert_eq!(answered.recv().await, Some(true));
        assert!(nothing_more(&mut answered).await, "asked once");
        assert!(turn.node_invoke_pending.waiting.lock().is_empty());
    }

    /// With a bus, the turn's own replica hears its request as every other
    /// replica does, and its device is asked once.
    #[tokio::test]
    async fn a_device_on_the_turn_s_own_replica_is_asked_once() {
        let fleet = Arc::new(Fleet::default());
        let [turn, _other] = fleet.replicas();
        let mut answered = device(&turn, "alice", "alice");

        assert!(invoke(&turn, "alice", 5).await.success);
        assert_eq!(answered.recv().await, Some(true));
        assert!(nothing_more(&mut answered).await, "asked once");
    }

    /// Bob's connection on the other replica can't answer Alice's call, nor
    /// can a second device of hers once the first has.
    #[tokio::test]
    async fn only_the_asked_person_answers_from_another_replica() {
        let fleet = Arc::new(Fleet::default());
        let [turn, held] = fleet.replicas();
        let mut expected = turn.node_invoke_pending.expect("i1", "alice");
        let other = &held.node_invoke_pending;

        assert!(!other.answer(Some("bob"), result("i1")).await);
        assert!(!other.answer(None, result("i1")).await);
        assert!(
            expected.answered.try_recv().is_err(),
            "the call is still waiting"
        );

        assert!(other.answer(Some("alice"), result("i1")).await);
        assert!(
            !other.answer(Some("alice"), result("i1")).await,
            "answered once"
        );
        assert_eq!((&mut expected.answered).await.unwrap().invoke_id, "i1");
    }

    /// No replica has anyone to ask: the call fails at once rather than
    /// waiting out its timeout.
    #[tokio::test]
    async fn with_nobody_on_any_replica_the_call_fails_at_once() {
        let fleet = Arc::new(Fleet::default());
        let [turn, _other] = fleet.replicas();
        let started = Instant::now();

        let done = invoke(&turn, "alice", 15).await;

        assert!(!done.success);
        assert!(done
            .error
            .unwrap()
            .starts_with("No device clients connected"));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(turn.node_invoke_pending.waiting.lock().is_empty());
    }

    /// Without a bus, the replica's own connections alone are asked.
    #[tokio::test]
    async fn without_a_bus_the_replica_s_own_connections_are_asked() {
        let tool = replica();
        let nobody = invoke(&tool, "alice", 15).await;
        assert!(nobody
            .error
            .unwrap()
            .starts_with("No device clients connected"));

        let mut answered = device(&tool, "alice", "alice");
        let done = invoke(&tool, "alice", 5).await;
        assert!(done.success, "{:?}", done.error);
        assert_eq!(answered.recv().await, Some(true));
    }

    /// A call nobody answers is forgotten when it times out.
    #[tokio::test]
    async fn an_unanswered_call_is_forgotten() {
        let tool = replica();
        let _silent = tool.broadcast_tx.subscribe();

        let done = invoke(&tool, "alice", 1).await;

        assert!(done.error.unwrap().starts_with("Device did not respond"));
        assert!(tool.node_invoke_pending.waiting.lock().is_empty());
    }

    async fn served(url: &str) -> NodeInvokeTool {
        let tool = replica();
        tool.node_invoke_pending.serve(
            async_nats::connect(url).await.unwrap(),
            tool.broadcast_tx.clone(),
        );
        tool
    }

    /// Two replicas over a real NATS server:
    /// `WORKFORCE_TEST_NATS_URL=nats://localhost:4222`.
    #[tokio::test]
    async fn over_nats_a_device_on_another_replica_answers() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let (turn, held) = (served(&url).await, served(&url).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let person = uuid::Uuid::new_v4().to_string();
        let mut answered = device(&held, &person, &person);

        let done = invoke(&turn, &person, 5).await;

        assert!(done.success, "{:?}", done.error);
        assert_eq!(done.output, json!("location.get"));
        assert_eq!(answered.recv().await, Some(true));
        assert!(nothing_more(&mut answered).await, "asked once");
    }
}
