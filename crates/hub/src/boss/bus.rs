//! How a boss conversation is woken when a notice is recorded for it: a
//! kick on the hub's bus. Over NATS where the hub has it, so every replica
//! hears every kick; in this process on a hub that runs alone. A kick lost
//! on the way is caught by the runner's sweep.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use futures::stream::BoxStream;
use futures::StreamExt;
use tokio::sync::broadcast;
use uuid::Uuid;

/// Kicks a hub-wide fan-out holds for a slow listener before it skips them.
const BACKLOG: usize = 1024;

#[async_trait]
pub trait BossBus: Send + Sync {
    /// Wakes `conversation` on every instance.
    async fn kick(&self, conversation: Uuid);
    /// Every kick from now on, on any instance.
    async fn kicks(&self) -> Result<BoxStream<'static, Uuid>>;
}

/// The bus of a hub: NATS when it has it, else this process.
pub fn of_hub(nats: Option<async_nats::Client>) -> Arc<dyn BossBus> {
    match nats {
        Some(nats) => Arc::new(NatsBus(nats)),
        None => Arc::new(LocalBus::default()),
    }
}

/// Kicks within this process.
pub struct LocalBus(broadcast::Sender<Uuid>);

impl Default for LocalBus {
    fn default() -> Self {
        Self(broadcast::channel(BACKLOG).0)
    }
}

#[async_trait]
impl BossBus for LocalBus {
    async fn kick(&self, conversation: Uuid) {
        let _ = self.0.send(conversation);
    }

    async fn kicks(&self) -> Result<BoxStream<'static, Uuid>> {
        Ok(
            futures::stream::unfold(self.0.subscribe(), |mut rx| async move {
                loop {
                    match rx.recv().await {
                        Ok(id) => return Some((id, rx)),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            })
            .boxed(),
        )
    }
}

/// Kicks over NATS, heard by every replica.
struct NatsBus(async_nats::Client);

#[async_trait]
impl BossBus for NatsBus {
    async fn kick(&self, conversation: Uuid) {
        let subject = workforce_nats::subjects::boss_kick(&conversation.to_string());
        if let Err(e) = self.0.publish(subject, Default::default()).await {
            tracing::warn!(%conversation, error = %e, "a boss conversation's kick wasn't sent; its sweep wakes it");
        }
    }

    async fn kicks(&self) -> Result<BoxStream<'static, Uuid>> {
        let subscribed = self
            .0
            .subscribe(workforce_nats::subjects::boss_kicks())
            .await?;
        Ok(subscribed
            .filter_map(|msg| async move {
                msg.subject
                    .rsplit('.')
                    .next()
                    .and_then(|id| id.parse().ok())
            })
            .boxed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_kick_reaches_every_listener_in_the_process() {
        let bus = LocalBus::default();
        let (mut a, mut b) = (bus.kicks().await.unwrap(), bus.kicks().await.unwrap());
        let id = Uuid::new_v4();
        bus.kick(id).await;
        assert_eq!(a.next().await, Some(id));
        assert_eq!(b.next().await, Some(id));
    }

    /// Over a real NATS (`WORKFORCE_TEST_NATS_URL`), as two hub replicas.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_kick_on_one_replica_is_heard_on_the_other() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let one = of_hub(Some(async_nats::connect(&url).await.unwrap()));
        let other = of_hub(Some(async_nats::connect(&url).await.unwrap()));
        let mut heard = other.kicks().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let id = Uuid::new_v4();
        one.kick(id).await;
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), heard.next()).await;
        assert_eq!(got.unwrap(), Some(id));
    }
}
