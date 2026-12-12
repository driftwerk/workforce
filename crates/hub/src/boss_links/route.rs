//! A boss link's crew calls from whichever replica runs its boss's turn to
//! the one holding its engine's uplink (DW-868 §9.3): over NATS request and
//! reply on [`subjects::boss_link`] where the hub has a bus, within this
//! process where it runs alone. Only the holder answers, so no responders
//! means the engine isn't connected; a replica that takes a link tells the
//! one it took it from, so one socket holds it fleet-wide. Nothing waits in
//! memory alone: a call lost with its holder ends in the caller's wait.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eyre::Result;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;
use workforce_nats::subjects;

use super::uplink::CallResult;

/// The most bytes of an answer carried back between replicas: past it, the
/// engine's answer is said too large.
const MAX_REPLY: usize = 768 * 1024;

/// One crew call for a link, bound to whose it is: the holder answers only
/// when its socket's link is that person's, agent's and group's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkCall {
    pub id: Uuid,
    pub link: Uuid,
    pub person: Uuid,
    pub agent: String,
    pub group_key: String,
    pub tool: String,
    pub input: Value,
}

/// What a replica says on a link's subject.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LinkControl {
    Call(LinkCall),
    /// The link's socket `socket` holds it now.
    Taken {
        socket: Uuid,
    },
}

/// Why a call reached no engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreached {
    /// No replica holds the link's socket.
    Offline,
    /// Its holder didn't answer in time.
    Late,
}

/// The replica holding a link's socket.
#[async_trait]
pub trait Holder: Send + Sync {
    /// Sends `call` down the socket and waits for its result; `None` when
    /// the socket no longer holds the link, so the holder that does
    /// answers instead.
    async fn answer(&self, call: LinkCall) -> Option<CallResult>;
    /// Another socket, `socket`, took the link.
    fn taken(&self, socket: Uuid);
}

/// Held while a socket holds a link: its subscription ends when dropped.
pub struct Hold {
    _held: Box<dyn Send + Sync>,
}

#[async_trait]
pub trait LinkBus: Send + Sync {
    /// Answers `link`'s calls with `holder` for socket `socket`, telling any
    /// other holder it is taken, until the hold is dropped.
    async fn hold(&self, link: Uuid, socket: Uuid, holder: Arc<dyn Holder>) -> Result<Hold>;
    /// Asks whichever replica holds `call`'s link, waiting at most `within`.
    async fn ask(&self, call: &LinkCall, within: Duration) -> Result<CallResult, Unreached>;
}

/// The link bus of a hub: NATS when it has it, else this process.
pub fn of_hub(nats: Option<async_nats::Client>) -> Arc<dyn LinkBus> {
    match nats {
        Some(nats) => Arc::new(NatsLinks(nats)),
        None => Arc::new(LocalLinks::default()),
    }
}

/// `result` as it crosses between replicas: an answer too large to carry
/// is said so.
fn carried(result: CallResult) -> Vec<u8> {
    let bytes = serde_json::to_vec(&Reply::from(result)).unwrap_or_default();
    match bytes.len() <= MAX_REPLY {
        true => bytes,
        false => serde_json::to_vec(&Reply::Err(TOO_LARGE.into())).unwrap_or_default(),
    }
}

const TOO_LARGE: &str = "The engine's answer was too large to pass on.";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Ok(Value),
    Err(String),
}

impl From<CallResult> for Reply {
    fn from(r: CallResult) -> Self {
        match r {
            Ok(v) => Self::Ok(v),
            Err(e) => Self::Err(e),
        }
    }
}

impl From<Reply> for CallResult {
    fn from(r: Reply) -> Self {
        match r {
            Reply::Ok(v) => Ok(v),
            Reply::Err(e) => Err(e),
        }
    }
}

/// Links held across replicas, over NATS.
struct NatsLinks(async_nats::Client);

#[async_trait]
impl LinkBus for NatsLinks {
    async fn hold(&self, link: Uuid, socket: Uuid, holder: Arc<dyn Holder>) -> Result<Hold> {
        let subject = subjects::boss_link(&link.to_string());
        let mut sub = self.0.subscribe(subject.clone()).await?;
        self.0.flush().await?;
        let taken = serde_json::to_vec(&LinkControl::Taken { socket })?;
        self.0.publish(subject, taken.into()).await?;
        let nats = self.0.clone();
        let pump = tokio::spawn(async move {
            while let Some(msg) = sub.next().await {
                match serde_json::from_slice::<LinkControl>(&msg.payload) {
                    Ok(LinkControl::Taken { socket: by }) if by != socket => holder.taken(by),
                    Ok(LinkControl::Taken { .. }) => {}
                    Ok(LinkControl::Call(call)) => {
                        let Some(reply) = msg.reply else { continue };
                        let (holder, nats) = (Arc::clone(&holder), nats.clone());
                        tokio::spawn(async move {
                            let Some(answer) = holder.answer(call).await.map(carried) else {
                                return;
                            };
                            if let Err(e) = nats.publish(reply, answer.into()).await {
                                tracing::warn!(%link, error = %e, "a boss call's answer couldn't be sent back to its replica");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!(%link, error = %e, "a boss link's message couldn't be read")
                    }
                }
            }
        });
        Ok(Hold {
            _held: Box::new(AbortOnDropHandle::new(pump)),
        })
    }

    async fn ask(&self, call: &LinkCall, within: Duration) -> Result<CallResult, Unreached> {
        let payload = serde_json::to_vec(&LinkControl::Call(call.clone())).map_err(|e| {
            tracing::warn!(link = %call.link, error = %e, "a boss call couldn't be written for its replica");
            Unreached::Offline
        })?;
        let request = async_nats::Request::new()
            .payload(payload.into())
            .timeout(Some(within));
        let subject = subjects::boss_link(&call.link.to_string());
        match self.0.send_request(subject, request).await {
            Ok(msg) => serde_json::from_slice::<Reply>(&msg.payload)
                .map(CallResult::from)
                .map_err(|e| {
                    tracing::warn!(link = %call.link, error = %e, "a boss call's answer from its replica couldn't be read");
                    Unreached::Late
                }),
            Err(e) => Err(match e.kind() {
                async_nats::RequestErrorKind::TimedOut => Unreached::Late,
                async_nats::RequestErrorKind::NoResponders => Unreached::Offline,
                _ => {
                    tracing::warn!(link = %call.link, error = %e, "a boss call reached no replica");
                    Unreached::Offline
                }
            }),
        }
    }
}

/// Each link's holders in this process, the latest last, by socket.
type Holders = Arc<parking_lot::Mutex<HashMap<Uuid, Vec<(Uuid, Arc<dyn Holder>)>>>>;

/// Links held within this process: a hub that runs alone, or replicas a
/// test runs side by side.
#[derive(Default)]
pub struct LocalLinks {
    held: Holders,
}

/// A link's place among [`LocalLinks`], given back when dropped.
struct LocalHold {
    held: Holders,
    link: Uuid,
    socket: Uuid,
}

impl Drop for LocalHold {
    fn drop(&mut self) {
        let mut held = self.held.lock();
        if let Some(holders) = held.get_mut(&self.link) {
            holders.retain(|(s, _)| *s != self.socket);
            if holders.is_empty() {
                held.remove(&self.link);
            }
        }
    }
}

#[async_trait]
impl LinkBus for LocalLinks {
    async fn hold(&self, link: Uuid, socket: Uuid, holder: Arc<dyn Holder>) -> Result<Hold> {
        let others: Vec<Arc<dyn Holder>> = {
            let mut held = self.held.lock();
            let holders = held.entry(link).or_default();
            let others = holders.iter().map(|(_, h)| Arc::clone(h)).collect();
            holders.push((socket, holder));
            others
        };
        others.iter().for_each(|h| h.taken(socket));
        Ok(Hold {
            _held: Box::new(LocalHold {
                held: Arc::clone(&self.held),
                link,
                socket,
            }),
        })
    }

    async fn ask(&self, call: &LinkCall, within: Duration) -> Result<CallResult, Unreached> {
        let holder = self
            .held
            .lock()
            .get(&call.link)
            .and_then(|h| h.last().map(|(_, h)| Arc::clone(h)))
            .ok_or(Unreached::Offline)?;
        tokio::time::timeout(within, holder.answer(call.clone()))
            .await
            .map_err(|_| Unreached::Late)?
            .ok_or(Unreached::Offline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo {
        taken: parking_lot::Mutex<Vec<Uuid>>,
        wait: Duration,
    }

    #[async_trait]
    impl Holder for Echo {
        async fn answer(&self, call: LinkCall) -> Option<CallResult> {
            tokio::time::sleep(self.wait).await;
            Some(Ok(serde_json::json!({ "tool": call.tool })))
        }
        fn taken(&self, socket: Uuid) {
            self.taken.lock().push(socket);
        }
    }

    fn echo(wait: Duration) -> Arc<Echo> {
        Arc::new(Echo {
            taken: Default::default(),
            wait,
        })
    }

    fn call(link: Uuid) -> LinkCall {
        LinkCall {
            id: Uuid::new_v4(),
            link,
            person: Uuid::new_v4(),
            agent: "allan".into(),
            group_key: "k".into(),
            tool: "crew.overview".into(),
            input: serde_json::json!({}),
        }
    }

    async fn holds_and_hands_over(bus: Arc<dyn LinkBus>) {
        let link = Uuid::new_v4();
        let within = Duration::from_secs(2);
        assert_eq!(
            bus.ask(&call(link), within).await,
            Err(Unreached::Offline),
            "nobody holds it"
        );
        let (first, second) = (echo(Duration::ZERO), echo(Duration::ZERO));
        let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
        let held = bus.hold(link, one, first.clone()).await.unwrap();
        assert_eq!(
            bus.ask(&call(link), within).await.unwrap().unwrap()["tool"],
            "crew.overview"
        );
        let taken = bus.hold(link, two, second.clone()).await.unwrap();
        for _ in 0..50 {
            if !first.taken.lock().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(*first.taken.lock(), [two], "the first holder is told");
        assert!(second.taken.lock().is_empty(), "never told of itself");
        drop((held, taken));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            bus.ask(&call(link), within).await,
            Err(Unreached::Offline),
            "let go"
        );
        let slow = bus
            .hold(link, one, echo(Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(
            bus.ask(&call(link), Duration::from_millis(200)).await,
            Err(Unreached::Late)
        );
        drop(slow);
    }

    #[tokio::test]
    async fn a_link_is_reached_through_its_holder_alone_in_the_process() {
        holds_and_hands_over(Arc::new(LocalLinks::default())).await;
    }

    /// Over a real NATS (`WORKFORCE_TEST_NATS_URL`), as two hub replicas.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_is_reached_through_its_holder_alone_over_nats() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        holds_and_hands_over(of_hub(Some(async_nats::connect(&url).await.unwrap()))).await;
    }

    #[test]
    fn an_answer_too_large_to_carry_is_said_so() {
        let big = "x".repeat(MAX_REPLY + 1);
        let back: Reply = serde_json::from_slice(&carried(Ok(serde_json::json!(big)))).unwrap();
        assert_eq!(CallResult::from(back), Err(TOO_LARGE.to_string()));
        let small: Reply = serde_json::from_slice(&carried(Err("no".into()))).unwrap();
        assert_eq!(CallResult::from(small), Err("no".to_string()));
    }
}
