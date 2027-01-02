//! Remote MCP across the hub's replicas.
//!
//! An `agent.chat` turn that outlives its wait, the approval prompts it
//! raises, and a direct call parked on its caller's approval live in the
//! memory of the replica that started them: they hold a running task, its
//! channels and the call's gates, which no other process can take over. The
//! routes are stateless, so the `agent.poll`, `approval.decide` or
//! `approval.status` that follows may land on any replica.
//!
//! With NATS, the replica holding one subscribes to its subject (a turn by
//! its id, a prompt or a parked call by its request id) before the id is
//! handed out, and lets go with it. A replica that holds nothing for an id
//! asks that subject ([`Ask`]) for the caller it authenticated, and the
//! holder answers through the code a local call runs, so every owner,
//! agent-reach and acting-agent check is made where the state is. With
//! nobody subscribed the ask fails at once; a holder that has since let go
//! answers that it holds nothing, staying subscribed to a request it let go
//! of a little while to do it. Only ids the hub mints (UUIDs) become
//! subjects. Without NATS everything stays on the replica, as before.
//!
//! Each replica admits at most its own count of a person's running turns
//! ([`super::agent_tools::ChatTurns::admit`]): the cap bounds the tasks and
//! memory one process takes on, which is per replica by nature, where a
//! fleet-wide count would need a shared counter a replica that died could
//! leave held.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use workforce_agent::tools::ToolResult;
use workforce_common::settings::RemoteMcpConfig;

use super::agent_tools::{poll_here, reach_agent, AgentToolsContext, Kind};
use super::approvals::{decide_here, status_here, Decision, StatusArgs};
use super::session_context::session_context;

/// How long a replica is given to start answering for what it holds.
const HOLD_WAIT: Duration = Duration::from_secs(2);
/// How long a holder is given to answer, past what the ask itself waits.
const ANSWER_MARGIN: Duration = Duration::from_secs(10);
/// How long a replica stays subscribed to a request it has let go of, to
/// answer that it holds nothing.
const LINGER: Duration = Duration::from_secs(5);
/// The longest a subscription outlasts its holding, whatever the bus does.
const RETIRE_WAIT: Duration = Duration::from_secs(10);
/// Asks carried to this replica and not yet taken up.
const INBOX: usize = 64;
/// What the subject of a [`Key::Turn`] starts with.
const TURN_SUBJECTS: &str = "workforce.hub.remote_mcp.turn.";

const NO_WORD: &str = "The hub instance holding this didn't answer in time, so what became of it is unknown here: check again with agent.poll or approval.status.";
const TOO_LARGE: &str = "The answer is too large to carry between the hub's instances. A turn's reply is saved to its session: read it with agent.history.";

/// Something one replica holds that its caller may come back for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    Turn(String),
    /// A turn's approval prompt or a parked call.
    Request(String),
}

impl Key {
    /// Its subject: only an id the hub minted has one, so nothing a caller
    /// types becomes a wildcard or another token of a subject.
    fn subject(&self) -> Option<String> {
        let (kind, id) = match self {
            Key::Turn(id) => ("turn", id),
            Key::Request(id) => ("request", id),
        };
        Uuid::parse_str(id)
            .ok()
            .filter(|uuid| uuid.to_string() == *id)
            .map(|uuid| format!("workforce.hub.remote_mcp.{kind}.{uuid}"))
    }
}

/// How long `subject` lingers once let go of. A turn's doesn't: a talk's
/// turn takes its id from its message, so the same subject can be held
/// again, by any replica, and a lingering one would answer over it. A
/// request's id is new each time.
fn linger_for(subject: &str) -> Duration {
    if subject.starts_with(TURN_SUBJECTS) {
        Duration::ZERO
    } else {
        LINGER
    }
}

/// What one replica asks the holder of a [`Key`], for the caller it
/// authenticated.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asking {
    pub caller: String,
    pub ask: Ask,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case")]
pub enum Ask {
    Poll {
        turn_id: String,
    },
    /// A talk's turn, apart from [`Ask::Poll`], which a replica from before
    /// there were talks asks only for its caller's own `agent.chat`.
    PollTalk {
        turn_id: String,
    },
    Decide(Decision),
    Status(StatusArgs),
}

impl Ask {
    fn key(&self) -> Key {
        match self {
            Ask::Poll { turn_id } | Ask::PollTalk { turn_id } => Key::Turn(turn_id.clone()),
            Ask::Decide(decision) => Key::Request(decision.request_id.clone()),
            Ask::Status(status) => Key::Request(status.request_id.clone()),
        }
    }

    /// How long its holder may take: a decision waits on its turn, or runs
    /// the call it allows.
    fn patience(&self, config: &RemoteMcpConfig) -> Duration {
        match self {
            Ask::Decide(_) => Duration::from_secs(config.chat_max_wait_secs) + ANSWER_MARGIN,
            Ask::Poll { .. } | Ask::PollTalk { .. } | Ask::Status(_) => ANSWER_MARGIN,
        }
    }
}

/// `ask` answered from what this replica holds: `None` when it holds nothing
/// for it.
pub(super) async fn answer_here(
    ctx: &AgentToolsContext,
    caller: &str,
    ask: &Ask,
) -> Option<ToolResult> {
    match ask {
        Ask::Poll { turn_id } => poll_here(ctx, Kind::Chat, caller, turn_id).await,
        Ask::PollTalk { turn_id } => poll_here(ctx, Kind::Talk, caller, turn_id).await,
        Ask::Decide(decision) => decide_here(ctx, caller, decision).await,
        Ask::Status(status) => status_here(ctx, caller, status),
    }
}

/// Another replica's ask, answered here. A decision runs in its caller's
/// session on the agent it came through, as on the caller's own replica: a
/// call it allows runs as them.
async fn answer(ctx: &AgentToolsContext, Asking { caller, ask }: Asking) -> Option<ToolResult> {
    let Ask::Decide(decision) = &ask else {
        return answer_here(ctx, &caller, &ask).await;
    };
    let service = match reach_agent(ctx, &caller, Some(&decision.agent)) {
        Ok(service) => service,
        Err(refused) => return Some(refused),
    };
    match session_context(&service, &caller).await {
        Ok(scope) => scope.scope(answer_here(ctx, &caller, &ask)).await,
        Err(e) => Some(ToolResult::failure(
            format!("session unavailable: {e:#}"),
            0,
        )),
    }
}

/// An ask carried to this replica, and where its answer goes.
pub struct Asked {
    asking: Asking,
    reply: oneshot::Sender<Option<ToolResult>>,
}

/// The asks carried to this replica, for [`serve`].
pub type Inbox = mpsc::Receiver<Asked>;

/// How the replicas reach each other.
#[async_trait]
pub trait Bus: Send + Sync {
    /// Takes the asks for `subject` into this replica's inbox until the
    /// holding drops; `None` when it can't.
    async fn hold(&self, subject: String) -> Option<Holding>;
    /// The answer of the replica holding `subject`: `None` when none does.
    async fn ask(&self, subject: String, asking: &Asking, within: Duration) -> Option<ToolResult>;
}

/// Answering for one subject, until this drops.
pub struct Holding(Option<Box<dyn FnOnce() + Send + Sync>>);

impl Holding {
    fn new(release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(release)))
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

/// This replica's way to the others: none without a bus.
#[derive(Clone, Default)]
pub struct Fleet(Option<Arc<dyn Bus>>);

impl Fleet {
    pub fn over(bus: Arc<dyn Bus>) -> Self {
        Self(Some(bus))
    }

    async fn hold(&self, key: &Key) -> Option<Holding> {
        let (bus, subject) = self.0.as_ref().zip(key.subject())?;
        bus.hold(subject).await
    }

    /// What the replica holding `ask`'s subject answers for `caller`:
    /// `None` when none does.
    pub(super) async fn ask(
        &self,
        caller: &str,
        ask: Ask,
        config: &RemoteMcpConfig,
    ) -> Option<ToolResult> {
        let (bus, subject) = self.0.as_ref().zip(ask.key().subject())?;
        let within = ask.patience(config);
        let asking = Asking {
            caller: caller.to_string(),
            ask,
        };
        bus.ask(subject, &asking, within).await
    }
}

/// What one turn or parked call answers for across the fleet.
#[derive(Default)]
pub struct Holdings(Mutex<HashMap<Key, Holding>>);

impl Holdings {
    /// Answer for `key` from now on, once the bus has it.
    pub async fn hold(&self, fleet: &Fleet, key: Key) {
        if let Some(holding) = fleet.hold(&key).await {
            self.0.lock().insert(key, holding);
        }
    }

    pub fn release(&self, key: &Key) {
        self.0.lock().remove(key);
    }
}

/// Answer the asks carried to this replica, each on its own task, while its
/// tools live.
pub fn serve(ctx: Weak<AgentToolsContext>, mut inbox: Inbox) {
    tokio::spawn(async move {
        while let Some(Asked { asking, reply }) = inbox.recv().await {
            let Some(ctx) = ctx.upgrade() else {
                return;
            };
            tokio::spawn(async move {
                let _ = reply.send(answer(&ctx, asking).await);
            });
        }
    });
}

/// The replicas over NATS.
pub struct NatsBus {
    nats: async_nats::Client,
    inbox: mpsc::Sender<Asked>,
}

impl NatsBus {
    pub fn new(nats: async_nats::Client) -> (Self, Inbox) {
        let (inbox, asked) = mpsc::channel(INBOX);
        (Self { nats, inbox }, asked)
    }

    /// [`Bus::hold`], with the task that answers for the subject.
    async fn hold_pumped(&self, subject: String) -> Option<(Holding, JoinHandle<()>)> {
        let subscribed = tokio::time::timeout(
            HOLD_WAIT,
            workforce_nats::client::subscribed(&self.nats, subject.clone()),
        )
        .await;
        match subscribed {
            Ok(Ok(sub)) => {
                let (release, released) = oneshot::channel();
                let linger = linger_for(&subject);
                let pump = pump(self.nats.clone(), sub, self.inbox.clone(), released, linger);
                let holding = Holding::new(move || {
                    let _ = release.send(());
                });
                Some((holding, tokio::spawn(pump)))
            }
            Ok(Err(e)) => {
                tracing::warn!(subject = %subject, error = %e, "remote MCP: other hub instances can't reach this one's turn or call");
                None
            }
            Err(_) => {
                tracing::warn!(subject = %subject, "remote MCP: subscribing for other hub instances timed out");
                None
            }
        }
    }
}

#[async_trait]
impl Bus for NatsBus {
    async fn hold(&self, subject: String) -> Option<Holding> {
        let (holding, _pump) = self.hold_pumped(subject).await?;
        Some(holding)
    }

    async fn ask(&self, subject: String, asking: &Asking, within: Duration) -> Option<ToolResult> {
        let body = match serde_json::to_vec(asking) {
            Ok(body) => body,
            Err(e) => {
                return Some(ToolResult::failure(
                    format!("could not encode the ask: {e}"),
                    0,
                ))
            }
        };
        let request = async_nats::Request::new()
            .payload(body.into())
            .timeout(Some(within));
        match self.nats.send_request(subject, request).await {
            Ok(reply) => serde_json::from_slice(&reply.payload)
                .unwrap_or_else(|_| Some(ToolResult::failure(NO_WORD, 0))),
            Err(e) if e.kind() == async_nats::RequestErrorKind::NoResponders => None,
            Err(e) => {
                tracing::warn!(error = %e, "remote MCP: asking another hub instance failed");
                Some(ToolResult::failure(NO_WORD, 0))
            }
        }
    }
}

/// Carry each ask on a held subject to the inbox, and its answer back,
/// until `released`; then [`retire`] the subscription. Each answer is sent
/// from its own task, so it outlives this pump when the holding drops
/// mid-ask.
async fn pump(
    nats: async_nats::Client,
    mut sub: async_nats::Subscriber,
    inbox: mpsc::Sender<Asked>,
    mut released: oneshot::Receiver<()>,
    linger: Duration,
) {
    // An ask taken off the subscription that the release found still here.
    let mut left = None;
    loop {
        let msg = tokio::select! {
            biased;
            _ = &mut released => break,
            msg = sub.next() => msg,
        };
        let Some(msg) = msg else {
            return;
        };
        let (Some(to), Ok(asking)) = (msg.reply, serde_json::from_slice::<Asking>(&msg.payload))
        else {
            continue;
        };
        let room = tokio::select! {
            biased;
            _ = &mut released => None,
            room = inbox.reserve() => match room {
                Ok(room) => Some(room),
                Err(_) => return,
            },
        };
        let Some(room) = room else {
            // Let go while this one waited for room.
            left = Some(to);
            break;
        };
        let (reply, answered) = oneshot::channel();
        room.send(Asked { asking, reply });
        let nats = nats.clone();
        tokio::spawn(async move {
            if let Ok(answer) = answered.await {
                answer_to(&nats, to, &answer).await;
            }
        });
    }
    let retired = tokio::time::timeout(RETIRE_WAIT, retire(&nats, &mut sub, left, linger));
    if retired.await.is_err() {
        tracing::warn!("remote MCP: letting go of a subject timed out");
    }
}

/// Answer what still arrives on a subject let go of: nothing is held for it.
///
/// Dropping the subscription at once would leave an ask NATS had already
/// taken for it unanswered, and its asker waiting out its whole limit: NATS
/// saw a listener, so it says nothing of no responders. Draining alone
/// doesn't close that: the client forgets a draining subscription without
/// waiting to hear that the server has, so the subscription first lingers
/// for the asks that follow close on the release.
async fn retire(
    nats: &async_nats::Client,
    sub: &mut async_nats::Subscriber,
    left: Option<async_nats::Subject>,
    linger: Duration,
) {
    if let Some(to) = left {
        answer_to(nats, to, &None).await;
    }
    let lingered = tokio::time::sleep(linger);
    tokio::pin!(lingered);
    loop {
        tokio::select! {
            _ = &mut lingered => break,
            msg = sub.next() => match msg {
                Some(msg) => say_nothing_held(nats, msg).await,
                None => return,
            },
        }
    }
    if let Err(e) = sub.drain().await {
        tracing::warn!(error = %e, "remote MCP: letting go of a subject failed");
        return;
    }
    while let Some(msg) = sub.next().await {
        say_nothing_held(nats, msg).await;
    }
}

async fn say_nothing_held(nats: &async_nats::Client, msg: async_nats::Message) {
    if let Some(to) = msg.reply {
        answer_to(nats, to, &None).await;
    }
}

/// Send `answer` to `to`, or say it was too large to carry.
async fn answer_to(
    nats: &async_nats::Client,
    to: async_nats::Subject,
    answer: &Option<ToolResult>,
) {
    let encoded = |answer: &Option<ToolResult>| serde_json::to_vec(answer).unwrap_or_default();
    match nats.publish(to.clone(), encoded(answer).into()).await {
        Err(e) if e.kind() == async_nats::PublishErrorKind::MaxPayloadExceeded => {
            let too_large = Some(ToolResult::failure(TOO_LARGE, 0));
            if let Err(e) = nats.publish(to, encoded(&too_large).into()).await {
                tracing::warn!(error = %e, "remote MCP: answering another hub instance failed");
            }
        }
        Err(e) => tracing::warn!(error = %e, "remote MCP: answering another hub instance failed"),
        Ok(()) => {}
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    use serde::de::DeserializeOwned;

    /// Replicas that reach each other in memory, as NATS carries them: every
    /// ask and answer crosses as JSON.
    #[derive(Default)]
    pub(crate) struct Replicas(Mutex<HashMap<String, mpsc::Sender<Asked>>>);

    impl Replicas {
        /// One more replica: its way to the others, and its inbox.
        pub(crate) fn join(self: &Arc<Self>) -> (Fleet, Inbox) {
            let (inbox, asked) = mpsc::channel(INBOX);
            let replica = Replica {
                replicas: Arc::clone(self),
                inbox,
            };
            (Fleet::over(Arc::new(replica)), asked)
        }
    }

    struct Replica {
        replicas: Arc<Replicas>,
        inbox: mpsc::Sender<Asked>,
    }

    fn carried<T: Serialize + DeserializeOwned>(value: &T) -> T {
        serde_json::from_slice(&serde_json::to_vec(value).expect("encodes")).expect("decodes")
    }

    #[async_trait]
    impl Bus for Replica {
        async fn hold(&self, subject: String) -> Option<Holding> {
            self.replicas
                .0
                .lock()
                .insert(subject.clone(), self.inbox.clone());
            let replicas = Arc::clone(&self.replicas);
            Some(Holding::new(move || {
                replicas.0.lock().remove(&subject);
            }))
        }

        async fn ask(
            &self,
            subject: String,
            asking: &Asking,
            within: Duration,
        ) -> Option<ToolResult> {
            let holder = self.replicas.0.lock().get(&subject).cloned()?;
            let (reply, answered) = oneshot::channel();
            let asked = Asked {
                asking: carried(asking),
                reply,
            };
            holder.send(asked).await.ok()?;
            match tokio::time::timeout(within, answered).await {
                Ok(Ok(answer)) => carried(&answer),
                _ => Some(ToolResult::failure(NO_WORD, 0)),
            }
        }
    }

    /// Two replicas over a real NATS (`WORKFORCE_TEST_NATS_URL`), when there
    /// is one to test against.
    pub(crate) async fn over_nats() -> Option<[(Fleet, Inbox); 2]> {
        let url = std::env::var("WORKFORCE_TEST_NATS_URL").ok()?;
        let replica = || async {
            let (bus, inbox) = NatsBus::new(async_nats::connect(&url).await.expect("connect"));
            (Fleet::over(Arc::new(bus)), inbox)
        };
        Some([replica().await, replica().await])
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn only_a_minted_id_has_a_subject() {
        let id = Uuid::new_v4().to_string();
        assert_eq!(
            Key::Turn(id.clone()).subject(),
            Some(format!("workforce.hub.remote_mcp.turn.{id}"))
        );
        assert_eq!(
            Key::Request(id.clone()).subject(),
            Some(format!("workforce.hub.remote_mcp.request.{id}"))
        );
        for typed in [
            "*",
            ">",
            "a.b",
            "",
            &id.to_uppercase(),
            &id.replace('-', ""),
            &format!("{{{id}}}"),
        ] {
            assert_eq!(Key::Turn(typed.to_string()).subject(), None, "{typed}");
        }
    }

    #[test]
    fn only_a_requests_subject_lingers() {
        let id = Uuid::new_v4().to_string();
        let subject = |key: Key| key.subject().unwrap();
        assert_eq!(linger_for(&subject(Key::Request(id.clone()))), LINGER);
        assert_eq!(linger_for(&subject(Key::Turn(id))), Duration::ZERO);
    }

    #[test]
    fn an_ask_crosses_as_tagged_json() {
        let ask = Ask::Poll {
            turn_id: "t".into(),
        };
        let asking = Asking {
            caller: "alice".into(),
            ask,
        };
        let json = serde_json::to_value(&asking).unwrap();
        assert_eq!(json["ask"]["ask"], "poll");
        assert_eq!(json["ask"]["turn_id"], "t");
        let back: Asking = serde_json::from_value(json).unwrap();
        assert_eq!(back.caller, "alice");
        assert!(matches!(back.ask, Ask::Poll { turn_id } if turn_id == "t"));

        let talk = serde_json::to_value(Ask::PollTalk {
            turn_id: "t".into(),
        })
        .unwrap();
        assert_eq!(talk["ask"], "poll_talk", "never taken for a chat's");
    }

    /// The holder answers what is asked of a subject it holds, for as long
    /// as it holds it; with nobody holding it, the ask fails at once.
    async fn a_held_subject_is_answered_by_its_holder(
        [(holder, mut inbox), (asker, _)]: [(Fleet, Inbox); 2],
    ) {
        tokio::spawn(async move {
            while let Some(Asked { asking, reply }) = inbox.recv().await {
                let _ = reply.send(Some(ToolResult::success(
                    serde_json::json!({ "for": asking.caller }),
                    0,
                )));
            }
        });
        let config = RemoteMcpConfig::default();
        let turn_id = Uuid::new_v4().to_string();
        let poll = || Ask::Poll {
            turn_id: turn_id.clone(),
        };
        assert!(asker.ask("alice", poll(), &config).await.is_none());

        let held = Holdings::default();
        held.hold(&holder, Key::Turn(turn_id.clone())).await;
        let answered = asker.ask("alice", poll(), &config).await.expect("held");
        assert_eq!(answered.output["for"], "alice");
        let talk = Ask::PollTalk {
            turn_id: turn_id.clone(),
        };
        let answered = asker.ask("alice", talk, &config).await.expect("held");
        assert_eq!(answered.output["for"], "alice");

        held.release(&Key::Turn(turn_id.clone()));
        // NATS drops the subscription a moment after the holding goes.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let started = std::time::Instant::now();
        assert!(asker.ask("alice", poll(), &config).await.is_none());
        assert!(started.elapsed() < ANSWER_MARGIN, "a miss fails at once");
    }

    #[tokio::test]
    async fn in_memory_a_held_subject_is_answered_by_its_holder() {
        let replicas = Arc::new(Replicas::default());
        a_held_subject_is_answered_by_its_holder([replicas.join(), replicas.join()]).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn over_nats_a_held_subject_is_answered_by_its_holder() {
        if let Some(replicas) = over_nats().await {
            a_held_subject_is_answered_by_its_holder(replicas).await;
        }
    }

    /// A holder over a real NATS whose inbox has room for one ask, and
    /// another replica's client to ask it from.
    async fn narrow_holder(url: &str) -> (NatsBus, Inbox, async_nats::Client) {
        let connect = || async { async_nats::connect(url).await.expect("connect") };
        let (inbox, asked) = mpsc::channel(1);
        let holder = NatsBus {
            nats: connect().await,
            inbox,
        };
        (holder, asked, connect().await)
    }

    /// A round trip to the server: it has taken in what `nats` sent before
    /// this, and what it had for `nats` has arrived.
    async fn round_trip(nats: &async_nats::Client) {
        let refused = nats
            .request(nats.new_inbox(), Default::default())
            .await
            .expect_err("nobody listens");
        assert_eq!(refused.kind(), async_nats::RequestErrorKind::NoResponders);
    }

    async fn next_reply(replies: &mut async_nats::Subscriber) -> Option<ToolResult> {
        let reply = tokio::time::timeout(Duration::from_secs(5), replies.next())
            .await
            .expect("answered promptly")
            .expect("subscribed");
        serde_json::from_slice(&reply.payload).expect("decodes")
    }

    /// Asks NATS has already delivered when the holding drops, one waiting
    /// for the inbox and one not yet read, are answered that nothing is held.
    #[tokio::test(flavor = "multi_thread")]
    async fn over_nats_asks_delivered_before_a_release_are_answered() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let (holder, mut inbox, asker) = narrow_holder(&url).await;
        let request_id = Uuid::new_v4().to_string();
        let subject = Key::Request(request_id.clone()).subject().unwrap();
        let holding = holder.hold(subject.clone()).await.expect("held");

        let replies_to = asker.new_inbox();
        let mut replies = asker.subscribe(replies_to.clone()).await.unwrap();
        let asking = serde_json::to_vec(&Asking {
            caller: "alice".into(),
            ask: Ask::Status(StatusArgs {
                request_id,
                turn_id: None,
            }),
        })
        .unwrap();
        for _ in 0..3 {
            asker
                .publish_with_reply(subject.clone(), replies_to.clone(), asking.clone().into())
                .await
                .unwrap();
        }
        round_trip(&asker).await;
        round_trip(&holder.nats).await;

        tokio::time::timeout(Duration::from_secs(5), async {
            while inbox.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first is taken up");

        drop(holding);
        // The first is in the inbox; the pump answers the others itself.
        for _ in 0..2 {
            assert!(next_reply(&mut replies).await.is_none());
        }
        let first = inbox.recv().await.expect("the first ask");
        first.reply.send(None).expect("still awaited");
        assert!(next_reply(&mut replies).await.is_none());
    }

    async fn ended(pump: JoinHandle<()>) {
        tokio::time::timeout(RETIRE_WAIT + Duration::from_secs(5), pump)
            .await
            .expect("the pump ends")
            .expect("without a panic");
    }

    /// With no ask waiting, a release still ends the pump and its
    /// subscription. An ask that follows close on it is answered meanwhile.
    #[tokio::test(flavor = "multi_thread")]
    async fn over_nats_a_release_ends_the_pump_and_its_subscription() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let (holder, mut inbox, asker) = narrow_holder(&url).await;
        let subject = Key::Request(Uuid::new_v4().to_string()).subject().unwrap();
        let (holding, pump) = holder.hold_pumped(subject.clone()).await.expect("held");

        drop(holding);
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            asker.request(subject.clone(), "{}".into()),
        )
        .await
        .expect("answered promptly")
        .expect("still subscribed");
        assert_eq!(&reply.payload[..], b"null");
        assert!(inbox.try_recv().is_err(), "not carried to the replica");

        ended(pump).await;
        round_trip(&holder.nats).await;
        let refused = asker
            .request(subject, "{}".into())
            .await
            .expect_err("unsubscribed");
        assert_eq!(refused.kind(), async_nats::RequestErrorKind::NoResponders);
    }

    /// With the server gone, a release still ends the pump.
    #[tokio::test(flavor = "multi_thread")]
    async fn over_nats_a_release_ends_the_pump_with_the_server_gone() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let upstream = url.trim_start_matches("nats://").to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let through = format!("nats://{}", listener.local_addr().unwrap());
        let (cut, mut was_cut) = oneshot::channel::<()>();
        let proxy = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                _ = &mut was_cut => {}
            }
        });
        let (holder, _inbox) = NatsBus::new(async_nats::connect(&through).await.expect("connect"));
        let subject = Key::Request(Uuid::new_v4().to_string()).subject().unwrap();
        let (holding, pump) = holder.hold_pumped(subject).await.expect("held");

        cut.send(()).unwrap();
        proxy.await.unwrap();
        drop(holding);
        ended(pump).await;
    }

    #[tokio::test]
    async fn without_a_bus_nothing_is_held_or_asked() {
        let fleet = Fleet::default();
        let id = Uuid::new_v4().to_string();
        assert!(fleet.hold(&Key::Turn(id.clone())).await.is_none());
        let ask = Ask::Poll { turn_id: id };
        assert!(fleet
            .ask("alice", ask, &RemoteMcpConfig::default())
            .await
            .is_none());
    }
}
