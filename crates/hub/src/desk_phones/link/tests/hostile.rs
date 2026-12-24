//! A hub whose relay does as it likes.

use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::WebSocketStream;
use workforce_phone_link::envelope::{text, ConnectionNo, FromComputer, Nonce, ToComputer};
use workforce_phone_link::{Event, Who, LINK_VERSION, MAX_MESSAGE};

use super::*;

struct Relay(TcpListener);

/// One connection of the hub's to it.
struct Hold(WebSocketStream<TcpStream>);

impl Relay {
    async fn new() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }

    /// A copy of the hub's that dials it.
    fn dialed_by(&self, world: &World, desk: &Desk) -> CancellationToken {
        let at = self.0.local_addr().unwrap();
        world.copy_to(at, desk.clone(), PATIENT, SystemTime::now)
    }

    /// The next connection, let in with a word from a newer relay before each
    /// one it knows.
    async fn entered(&self, passes: Vec<Who>) -> Hold {
        let (socket, _) = soon("the hub to dial", self.0.accept()).await.unwrap();
        let mut hold = Hold(tokio_tungstenite::accept_async(socket).await.unwrap());
        hold.newer().await;
        let nonce = Nonce([7; 32]);
        hold.tell(&ToComputer::Challenge { nonce }).await;
        assert!(matches!(hold.told().await, FromComputer::Prove { .. }));
        hold.newer().await;
        hold.tell(&ToComputer::Ready { passes }).await;
        hold
    }

    async fn is_left_alone_for(&self, a_while: Duration) -> bool {
        tokio::time::timeout(a_while, self.0.accept())
            .await
            .is_err()
    }
}

impl Hold {
    async fn say(&mut self, message: Message) {
        self.0.send(message).await.unwrap();
    }

    async fn newer(&mut self) {
        self.say(Message::text(r#"{"kind":"newer","than":"this"}"#))
            .await;
    }

    async fn tell(&mut self, message: &ToComputer) {
        self.say(Message::text(text(message).unwrap())).await;
    }

    async fn open(&mut self, connection: u32, who: Who, version: u8) {
        let connection = ConnectionNo(connection);
        self.tell(&ToComputer::Opened {
            connection,
            who,
            version,
        })
        .await;
    }

    async fn next(&mut self) -> Option<Message> {
        soon("the hub to say more", self.0.next())
            .await
            .and_then(Result::ok)
    }

    async fn told(&mut self) -> FromComputer {
        loop {
            match self.next().await.expect("the hub is still there") {
                Message::Text(said) => return serde_json::from_str(&said).unwrap(),
                Message::Binary(_) => panic!("no phone is there"),
                _ => {}
            }
        }
    }

    /// How the hub closes the next connection it closes.
    async fn closed(&mut self) -> (u32, Reason) {
        loop {
            if let FromComputer::Close { connection, reason } = self.told().await {
                return (connection.0, reason);
            }
        }
    }

    /// Closes the connection for `reason`.
    async fn close(mut self, reason: Reason) {
        let code = reason.code().into();
        let reason = "".into();
        self.say(Message::Close(Some(CloseFrame { code, reason })))
            .await;
        self.left().await;
    }

    /// Waits until the hub is gone.
    async fn left(mut self) {
        while self.next().await.is_some() {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_phones_own_word_counts_as_told() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let phone = world.pair(false).await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let mut hold = relay.entered(vec![Who::Phone(phone.id)]).await;
        world.remove(&phone).await;

        hold.open(1, Who::Phone(phone.id), LINK_VERSION).await;
        let hello = Hello {
            protocol: 1,
            features: Vec::new(),
        };
        let access = Access::Paired { phone: phone.id };
        let mut link =
            Connection::dial(&world.room, &phone.keys, &world.computer, &access, &hello).unwrap();
        let now = std::time::Instant::now;
        let welcome = loop {
            while let Some(message) = link.outgoing(now()).unwrap() {
                hold.say(Message::Binary(ConnectionNo(1).wrap(&message)))
                    .await;
            }
            let Message::Binary(message) = hold.next().await.expect("an answer") else {
                continue;
            };
            let (_, message) = ConnectionNo::unwrap(&message).unwrap();
            if let Some(Event::Welcomed(welcome)) = link.receive(&message, now()).unwrap() {
                break welcome;
            }
        };
        assert!(matches!(welcome, Welcome::Removed));
        let connection = ConnectionNo(1);
        for said in [
            ToComputer::Sent {
                connection,
                messages: 32,
            },
            ToComputer::Closed {
                connection,
                reason: Reason::Ended,
            },
        ] {
            hold.tell(&said).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let store = world.hub.other.store();
        assert!(store.phone(phone.id).await.unwrap().is_some());
        assert!(store.phone_passes().await.unwrap().over.is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_no_phone_sends_ends_the_connection_to_the_relay() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let phone = world.pair(false).await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        for size in [0, MAX_MESSAGE + 1] {
            let mut hold = relay.entered(vec![Who::Phone(phone.id)]).await;
            let message = ConnectionNo(1).wrap(&vec![7; size]);
            hold.say(Message::Binary(message)).await;
            hold.left().await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_relay_opens_is_let_in_only_so_far() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let phone = world.pair(false).await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let mut hold = relay.entered(vec![Who::Phone(phone.id)]).await;
        let ours = Who::Phone(phone.id);
        for (who, version, why) in [
            (ours, LINK_VERSION - 1, Reason::UpdatePhone),
            (ours, LINK_VERSION + 1, Reason::UpdateComputer),
            (Who::Phone(Uuid::new_v4()), LINK_VERSION, Reason::Refused),
            (Who::Offer(Uuid::new_v4()), LINK_VERSION, Reason::Refused),
        ] {
            hold.open(1, who, version).await;
            assert_eq!(hold.closed().await, (1, why));
        }

        let strangers = 200;
        for connection in 100..100 + strangers {
            hold.open(connection, Who::Phone(Uuid::new_v4()), LINK_VERSION)
                .await;
        }
        let mut looked_up = 0;
        for _ in 0..strangers {
            match hold.closed().await.1 {
                Reason::Refused => looked_up += 1,
                Reason::TooMany => {}
                other => panic!("{other:?}"),
            }
        }
        assert!((1..50).contains(&looked_up), "{looked_up}");

        for connection in 1001..=1017 {
            hold.open(connection, ours, LINK_VERSION).await;
        }
        assert_eq!(hold.closed().await, (1017, Reason::Full));

        for connection in 2000..2100 {
            hold.open(connection, ours, LINK_VERSION).await;
        }
        let mut too_many = 0;
        for _ in 0..100 {
            too_many += u32::from(hold.closed().await.1 == Reason::TooMany);
        }
        assert!(too_many > 0, "a phone's own openings are counted too");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_the_relay_asked_for_holds_for_every_copy_until_a_phone_changes() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let phone = world.pair(false).await;
        let _copies =
            [&world.hub.phones.desk, &world.hub.other].map(|desk| relay.dialed_by(&world, desk));
        let hold = relay.entered(vec![Who::Phone(phone.id)]).await;
        hold.close(Reason::Replaced).await;
        assert!(relay.is_left_alone_for(Duration::from_secs(3)).await);

        world.pair(false).await;
        relay.entered(vec![Who::Phone(phone.id)]).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_leaves_the_relay_once_no_phone_may_come() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let phone = world.pair(false).await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let who = Who::Phone(phone.id);
        let mut hold = relay.entered(vec![who]).await;
        let store = world.hub.other.store();
        store.phones_forget(&world.hub.person).await.unwrap();
        assert_eq!(hold.told().await, FromComputer::Remove { who });
        hold.tell(&ToComputer::Done { who }).await;
        hold.left().await;
        world.free().await;
        assert!(relay.is_left_alone_for(Duration::from_secs(1)).await);
        assert!(store.phone_passes().await.unwrap().over.is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_during_a_connection_ends_the_wait_after_it() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let first = world.pair(false).await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let mut hold = relay.entered(vec![Who::Phone(first.id)]).await;
        let second = world.pair(false).await;
        let asked = hold.told().await;
        assert!(matches!(asked, FromComputer::Register { phone, .. } if phone == second.id));
        hold.close(Reason::Replaced).await;
        relay.entered(Vec::new()).await;
    })
    .await;
}
