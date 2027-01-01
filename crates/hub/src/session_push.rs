//! Pushing what lands in a session outside a live turn to whoever is watching
//! it: an answer a resumed turn saved, or a delivery to a Desk conversation,
//! with its signal to the person's Desk hub links; and the links' signals
//! that a person's floor or plans' usage changed. The turn or delivery runs
//! on whichever replica ran it, while the page or app waiting on it may be
//! connected to any replica, so the push goes over NATS to every replica's
//! gateway broadcast.

use std::sync::OnceLock;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::warn;
use workforce_common::channels::desk::{DeskDelivered, DeskFile, DeskSignal};

use crate::broadcast::BroadcastMessage;

const APPENDED_SUBJECT: &str = "workforce.sessions.appended";

/// What one replica tells the others, on one subject. Untagged, so a
/// replica on the previous build still reads an append it sends.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
enum Relayed {
    Appended {
        session_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<DeskFile>,
    },
    Delivered {
        owner: String,
        delivered: DeskDelivered,
    },
    Signal {
        signal: DeskSignal,
        owner: Option<String>,
    },
    /// How far `owner` has read their conversation with `agent_id` on
    /// `channel` moved.
    ReadChanged {
        owner: String,
        agent_id: String,
        channel: String,
    },
    /// `owner`'s work channel or thread with `agent_id` on `thread` began a
    /// turn they didn't start there, or ended one.
    ChannelTurning {
        owner: String,
        agent_id: String,
        thread: String,
    },
}

impl Relayed {
    fn message(self) -> BroadcastMessage {
        match self {
            Self::Appended {
                session_id,
                text,
                id,
                files,
            } => BroadcastMessage {
                id,
                ..match files.is_empty() {
                    true => BroadcastMessage::new(session_id, "message", text),
                    false => crate::desk_attachments::frame(
                        &session_id,
                        &files,
                        (!text.is_empty()).then_some(text),
                    ),
                }
            },
            Self::Delivered { owner, delivered } => {
                BroadcastMessage::desk_delivered(&owner, delivered)
            }
            Self::Signal { signal, owner } => {
                BroadcastMessage::desk_signal(signal, owner.as_deref())
            }
            Self::ReadChanged {
                owner,
                agent_id,
                channel,
            } => BroadcastMessage::desk_changed_in(DeskSignal::Read, &owner, &agent_id, &channel),
            Self::ChannelTurning {
                owner,
                agent_id,
                thread,
            } => {
                BroadcastMessage::desk_changed_in(DeskSignal::Channels, &owner, &agent_id, &thread)
            }
        }
    }
}

/// Where what lands in a session outside a turn is pushed.
#[derive(Clone)]
pub struct SessionPush {
    nats: Option<async_nats::Client>,
    broadcast_tx: broadcast::Sender<BroadcastMessage>,
}

static INSTALLED: OnceLock<SessionPush> = OnceLock::new();

/// Make `push` the hub's, for the paths that run outside any connection:
/// deliveries from jobs, workflows and heartbeat checks.
pub fn install(push: SessionPush) {
    if INSTALLED.set(push).is_err() {
        warn!("session push already installed; keeping the first");
    }
}

/// The hub's push, once [`install`]ed.
pub fn installed() -> Option<&'static SessionPush> {
    INSTALLED.get()
}

/// A receiver of what the test process's push sends, installing that push,
/// on this process only, the first time. Tests share it, so each looks for
/// its own sessions' frames.
#[cfg(test)]
pub(crate) fn subscribe_for_tests() -> broadcast::Receiver<BroadcastMessage> {
    static SENDER: OnceLock<broadcast::Sender<BroadcastMessage>> = OnceLock::new();
    let sender = SENDER.get_or_init(|| {
        let (tx, _) = broadcast::channel(1024);
        install(SessionPush::new(None, tx.clone()));
        tx
    });
    sender.subscribe()
}

impl SessionPush {
    pub fn new(
        nats: Option<async_nats::Client>,
        broadcast_tx: broadcast::Sender<BroadcastMessage>,
    ) -> Self {
        Self { nats, broadcast_tx }
    }

    /// This replica's gateway broadcast, where what a turn shows goes when
    /// the hub has no bus.
    pub(crate) fn broadcast(&self) -> &broadcast::Sender<BroadcastMessage> {
        &self.broadcast_tx
    }

    /// Push `text` to every connection watching `session_id`. Best effort:
    /// the answer is in the session already, and a client that misses the
    /// push reads it from there.
    pub async fn deliver(&self, session_id: &str, text: &str) {
        self.message(session_id, text, None, &[]).await;
    }

    /// [`Self::deliver`] for a message saved under `id`, which the pushed
    /// frame carries; one carrying `files` is pushed as the frame that
    /// shows them.
    pub async fn message(
        &self,
        session_id: &str,
        text: &str,
        id: Option<&str>,
        files: &[DeskFile],
    ) {
        self.relay(Relayed::Appended {
            session_id: session_id.to_string(),
            text: text.to_string(),
            id: id.map(str::to_string),
            files: files.to_vec(),
        })
        .await;
    }

    /// Tell every Desk hub link of `owner`'s, on every replica, that
    /// `delivered` landed in one of their conversations.
    pub async fn delivered(&self, owner: &str, delivered: DeskDelivered) {
        self.relay(Relayed::Delivered {
            owner: owner.to_string(),
            delivered,
        })
        .await;
    }

    /// Tell every Desk hub link of `owner`'s, on every replica, that
    /// `signal` changed; with no owner, the links of whoever holds this hub.
    pub async fn signal(&self, signal: DeskSignal, owner: Option<&str>) {
        self.relay(Relayed::Signal {
            signal,
            owner: owner.map(str::to_string),
        })
        .await;
    }

    /// Tell every Desk hub link of `owner`'s, on every replica, that how far
    /// they have read their conversation with `agent` on `channel` moved.
    pub async fn read_changed(&self, owner: &str, agent: &str, channel: &str) {
        self.relay(Relayed::ReadChanged {
            owner: owner.to_string(),
            agent_id: agent.to_string(),
            channel: channel.to_string(),
        })
        .await;
    }

    /// Tell every Desk hub link of `owner`'s, on every replica, that their
    /// work channel or thread with `agent` on `thread` began a turn they
    /// didn't start there, or ended one.
    pub async fn channel_turning(&self, owner: &str, agent: &str, thread: &str) {
        self.relay(Relayed::ChannelTurning {
            owner: owner.to_string(),
            agent_id: agent.to_string(),
            thread: thread.to_string(),
        })
        .await;
    }

    async fn relay(&self, relayed: Relayed) {
        let Some(nats) = &self.nats else {
            let _ = self.broadcast_tx.send(relayed.message());
            return;
        };
        let payload = match serde_json::to_vec(&relayed) {
            Ok(payload) => payload,
            Err(e) => {
                warn!(error = %e, "encoding a session push; sending it locally");
                let _ = self.broadcast_tx.send(relayed.message());
                return;
            }
        };
        if let Err(e) = nats.publish(APPENDED_SUBJECT, payload.into()).await {
            warn!(error = %e, "relaying a session push; sending it locally");
            let _ = self.broadcast_tx.send(relayed.message());
        }
    }
}

const RESUBSCRIBE_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// Relay every replica's pushes into this replica's gateway broadcast, for
/// as long as the hub runs.
pub fn spawn_relay(
    nats: async_nats::Client,
    broadcast_tx: broadcast::Sender<BroadcastMessage>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match nats.subscribe(APPENDED_SUBJECT).await {
                Ok(mut pushes) => {
                    while let Some(push) = pushes.next().await {
                        match serde_json::from_slice::<Relayed>(&push.payload) {
                            Ok(relayed) => {
                                let _ = broadcast_tx.send(relayed.message());
                            }
                            Err(e) => warn!(error = %e, "an unreadable session push"),
                        }
                    }
                    warn!("session pushes ended; subscribing again");
                }
                Err(e) => warn!(error = %e, "subscribing to session pushes"),
            }
            tokio::time::sleep(RESUBSCRIBE_AFTER).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::channels::desk::{DeliveryKind, DeskPlace};

    fn delivered() -> DeskDelivered {
        DeskDelivered {
            agent_id: "scout".into(),
            channel: "desk".into(),
            session_id: "s1".into(),
            message_id: "m1".into(),
            kind: DeliveryKind::Reminder,
            place: DeskPlace::Dm { thread: None },
            spoken: false,
        }
    }

    #[tokio::test]
    async fn without_nats_an_answer_goes_to_this_replica_s_connections() {
        let (tx, mut rx) = broadcast::channel(8);
        SessionPush::new(None, tx).deliver("s1", "the answer").await;
        let pushed = rx.recv().await.unwrap();
        assert_eq!(
            (
                pushed.session_id.as_str(),
                pushed.msg_type.as_str(),
                pushed.content.as_str(),
                pushed.id
            ),
            ("s1", "message", "the answer", None)
        );
    }

    #[tokio::test]
    async fn a_delivery_is_a_message_with_its_id_and_a_signal_to_its_owner() {
        let (tx, mut rx) = broadcast::channel(8);
        let push = SessionPush::new(None, tx);
        push.message("s1", "a reminder", Some("m1"), &[]).await;
        push.delivered("person-1", delivered()).await;
        let message = rx.recv().await.unwrap();
        assert_eq!(
            (message.msg_type.as_str(), message.id.as_deref()),
            ("message", Some("m1"))
        );
        let signal = rx.recv().await.unwrap();
        assert_eq!(signal.msg_type, crate::broadcast::DESK_DELIVERED);
        assert_eq!(signal.target_identity.as_deref(), Some("person-1"));
        assert_eq!(signal.delivered, Some(delivered()));
        assert!(signal.session_id.is_empty());
    }

    /// A delivery that carries a file is pushed as the frame that shows it,
    /// with the id it was saved under, on every replica.
    #[tokio::test]
    async fn a_delivered_file_is_pushed_as_the_frame_that_shows_it() {
        let (tx, mut rx) = broadcast::channel(8);
        let report = DeskFile {
            artifact_id: "art_1".into(),
            agent_id: "scout".into(),
            filename: "report.pdf".into(),
            media_type: "application/pdf".into(),
            size: 9,
            width: None,
            height: None,
            caption: None,
        };
        SessionPush::new(None, tx)
            .message(
                "s1",
                "the report",
                Some("m1"),
                std::slice::from_ref(&report),
            )
            .await;
        let pushed = rx.recv().await.unwrap();
        assert_eq!(
            (
                pushed.msg_type.as_str(),
                pushed.content.as_str(),
                pushed.id.as_deref(),
                pushed.agent_id.as_deref()
            ),
            ("image", "the report", Some("m1"), Some("scout"))
        );
        let sent = pushed.attachments.unwrap();
        assert_eq!(
            (sent[0].artifact_id.as_deref(), sent[0].size),
            (Some("art_1"), Some(9))
        );
        let relayed = Relayed::Appended {
            session_id: "s1".into(),
            text: String::new(),
            id: Some("m1".into()),
            files: vec![report],
        };
        assert_eq!(
            serde_json::from_slice::<Relayed>(&serde_json::to_vec(&relayed).unwrap()).unwrap(),
            relayed
        );
    }

    #[test]
    fn pushes_read_the_same_on_every_replica_old_and_new() {
        let appended = Relayed::Appended {
            session_id: "s1".into(),
            text: "the answer".into(),
            id: None,
            files: Vec::new(),
        };
        let wire = serde_json::to_value(&appended).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"session_id": "s1", "text": "the answer"}),
            "an append is what a replica on the previous build sends and reads"
        );
        assert_eq!(serde_json::from_value::<Relayed>(wire).unwrap(), appended);
        let signal = Relayed::Delivered {
            owner: "person-1".into(),
            delivered: delivered(),
        };
        let relayed: Relayed =
            serde_json::from_slice(&serde_json::to_vec(&signal).unwrap()).unwrap();
        assert_eq!(relayed, signal);
        assert_eq!(
            relayed.message().target_identity.as_deref(),
            Some("person-1")
        );
    }

    #[test]
    fn a_signal_reads_as_itself_on_every_replica() {
        for signal in [
            DeskSignal::Floor,
            DeskSignal::Usage,
            DeskSignal::Library,
            DeskSignal::Calendars,
            DeskSignal::Pipelines,
            DeskSignal::Appearance,
            DeskSignal::Voices,
        ] {
            for owner in [Some("person-1".to_string()), None] {
                let relayed = Relayed::Signal {
                    signal,
                    owner: owner.clone(),
                };
                let read: Relayed =
                    serde_json::from_slice(&serde_json::to_vec(&relayed).unwrap()).unwrap();
                assert_eq!(read, relayed);
                let message = read.message();
                assert_eq!(message.msg_type, signal.frame());
                assert_eq!(message.target_identity, owner);
                assert!(message.for_links_only());
            }
        }
        let wire = serde_json::to_value(Relayed::Signal {
            signal: DeskSignal::Usage,
            owner: None,
        })
        .unwrap();
        assert_eq!(wire, serde_json::json!({"signal": "usage", "owner": null}));
    }

    /// A replica on the build before the Library reads its signal as none of
    /// what it knows, so drops it, as it drops any frame it can't read.
    #[test]
    fn a_replica_before_the_library_drops_its_signal() {
        #[derive(Debug, Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Before {
            Floor,
            Usage,
            Read,
            Notices,
            Channels,
        }
        #[derive(Debug, Deserialize)]
        struct Signal {
            signal: Before,
        }
        let wire = serde_json::to_vec(&Relayed::Signal {
            signal: DeskSignal::Library,
            owner: Some("person-1".into()),
        })
        .unwrap();
        assert!(serde_json::from_slice::<Signal>(&wire).is_err());
        let known = serde_json::to_vec(&Relayed::Signal {
            signal: DeskSignal::Usage,
            owner: None,
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<Signal>(&known),
            Ok(Signal {
                signal: Before::Usage
            })
        ));
    }

    /// A replica on the build before calendars drops their signal.
    #[test]
    fn a_replica_before_calendars_drops_their_signal() {
        #[derive(Debug, Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Before {
            Floor,
            Usage,
            Read,
            Notices,
            Channels,
            Library,
        }
        #[derive(Debug, Deserialize)]
        struct Signal {
            signal: Before,
        }
        let wire = serde_json::to_vec(&Relayed::Signal {
            signal: DeskSignal::Calendars,
            owner: Some("person-1".into()),
        })
        .unwrap();
        assert!(serde_json::from_slice::<Signal>(&wire).is_err());
        let known = serde_json::to_vec(&Relayed::Signal {
            signal: DeskSignal::Library,
            owner: None,
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<Signal>(&known),
            Ok(Signal {
                signal: Before::Library
            })
        ));
    }

    /// A read moved on one replica is read as itself on another, never as
    /// a signal or a delivery, and is heard by its person's links alone.
    #[test]
    fn a_read_moved_reads_as_itself_on_every_replica() {
        let relayed = Relayed::ReadChanged {
            owner: "person-1".into(),
            agent_id: "scout".into(),
            channel: "desk".into(),
        };
        let wire = serde_json::to_vec(&relayed).unwrap();
        let read: Relayed = serde_json::from_slice(&wire).unwrap();
        assert_eq!(read, relayed);
        let message = read.message();
        assert_eq!(
            (
                message.msg_type.as_str(),
                message.target_identity.as_deref(),
                message.agent_id.as_deref(),
                message.content.as_str()
            ),
            ("read_changed", Some("person-1"), Some("scout"), "desk")
        );
        assert!(message.for_links_only());
    }

    /// A channel's turn begun on one replica is read as itself on another,
    /// never as a read moved, and is heard by its person's links alone.
    #[test]
    fn a_channels_turn_reads_as_itself_on_every_replica() {
        let relayed = Relayed::ChannelTurning {
            owner: "person-1".into(),
            agent_id: "scout".into(),
            thread: "desk:thread:t-1".into(),
        };
        let wire = serde_json::to_vec(&relayed).unwrap();
        let turning: Relayed = serde_json::from_slice(&wire).unwrap();
        assert_eq!(turning, relayed);
        let message = turning.message();
        assert_eq!(
            (
                message.msg_type.as_str(),
                message.target_identity.as_deref(),
                message.agent_id.as_deref(),
                message.content.as_str()
            ),
            (
                "channels_changed",
                Some("person-1"),
                Some("scout"),
                "desk:thread:t-1"
            )
        );
        assert!(message.for_links_only());
    }

    /// A delivery made on one replica reaches the hub links on another,
    /// against a real NATS server: `WORKFORCE_TEST_NATS_URL=nats://localhost:4222`.
    #[tokio::test]
    async fn a_signal_crosses_to_every_replica() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let (here, _) = broadcast::channel(16);
        let (there, mut heard) = broadcast::channel(16);
        let _relay = spawn_relay(async_nats::connect(&url).await.unwrap(), there);
        let push = SessionPush::new(Some(async_nats::connect(&url).await.unwrap()), here);
        let owner = uuid::Uuid::new_v4().to_string();
        let received = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                push.delivered(&owner, delivered()).await;
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                while let Ok(frame) = heard.try_recv() {
                    if frame.target_identity.as_deref() == Some(owner.as_str()) {
                        return frame;
                    }
                }
            }
        })
        .await
        .expect("the other replica hears it");
        assert_eq!(received.delivered, Some(delivered()));
    }
}
