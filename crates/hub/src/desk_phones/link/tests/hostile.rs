//! A hub whose relay does as it likes.

use axum::http::StatusCode;
use axum::Router;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::WebSocketStream;
use workforce_phone_link::envelope::{text, ConnectionNo, FromComputer, Nonce, ToComputer};
use workforce_phone_link::{Event, Who, LINK_VERSION, MAX_MESSAGE};

use super::pairing::{answer, introduced, offered, read, state, OFFERS};
use super::*;
use crate::desk_phones::pairing::{served, Pairing};
use crate::desk_phones::tests::ask;

mod choice;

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

    /// The first connection of a hub no phone is paired with, and the code it
    /// is for, once this relay has taken it.
    async fn coded(&self, settings: &Router) -> (Hold, Value) {
        let taken = async {
            let mut hold = self.entered(Vec::new()).await;
            hold.take_offer().await;
            hold
        };
        tokio::join!(taken, offered(settings))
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

    /// Takes the next offer the hub asks it to, and does what it is asked
    /// before that.
    async fn take_offer(&mut self) {
        loop {
            match self.told().await {
                FromComputer::Offer { offer, .. } => {
                    let who = Who::Offer(offer);
                    return self.tell(&ToComputer::Done { who }).await;
                }
                FromComputer::Register { phone, .. } => {
                    let who = Who::Phone(phone);
                    self.tell(&ToComputer::Done { who }).await;
                }
                FromComputer::Remove { who } => self.tell(&ToComputer::Done { who }).await,
                other => panic!("{other:?}"),
            }
        }
    }

    /// Takes the pass of the next phone the hub registers: which it is.
    async fn take_phone(&mut self) -> Uuid {
        let FromComputer::Register { phone, .. } = self.told().await else {
            panic!("a phone's pass comes next");
        };
        let who = Who::Phone(phone);
        self.tell(&ToComputer::Done { who }).await;
        phone
    }

    async fn send_all(&mut self, connection: u32, link: &mut Connection) {
        while let Some(message) = link.outgoing(std::time::Instant::now()).unwrap() {
            let message = ConnectionNo(connection).wrap(&message);
            self.say(Message::Binary(message)).await;
        }
    }

    /// Hands `link` the next message for the phone of `connection`.
    async fn hand(&mut self, connection: u32, link: &mut Connection) -> Option<Event> {
        loop {
            if let Message::Binary(message) = self.next().await.expect("an answer") {
                let (to, message) = ConnectionNo::unwrap(&message).unwrap();
                assert_eq!(to.0, connection);
                return link.receive(&message, std::time::Instant::now()).unwrap();
            }
        }
    }

    /// What happens next to the phone of `connection`.
    async fn event(&mut self, connection: u32, link: &mut Connection) -> Event {
        loop {
            self.send_all(connection, link).await;
            if let Some(event) = self.hand(connection, link).await {
                return event;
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
        let access = Access::Paired { phone: phone.id };
        let mut link =
            Connection::dial(&world.room, &phone.keys, &world.computer, &access, &hello()).unwrap();
        let told = hold.event(1, &mut link).await;
        assert!(matches!(told, Event::Welcomed(Welcome::Removed)));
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

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_paired_during_a_connection_doesnt_end_the_wait_after_it() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        // For the hub to be connected before there is a code.
        let first = world.pair(false).await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let mut hold = relay.entered(vec![Who::Phone(first.id)]).await;
        let settings = world.settings(world.hub.other.clone());
        let ((), offer) = tokio::join!(hold.take_offer(), offered(&settings));
        let (_, mut link) = introduced(&offer);
        hold.open(1, Who::Offer(read(&offer["id"])), LINK_VERSION)
            .await;
        assert!(matches!(hold.event(1, &mut link).await, Event::Words(_)));
        let allowed = answer(&settings, &offer, true).await;
        assert_eq!(allowed.0, StatusCode::NO_CONTENT);
        hold.take_phone().await;
        let told = hold.event(1, &mut link).await;
        assert!(matches!(told, Event::Welcomed(Welcome::Ready { .. })));
        hold.close(Reason::Replaced).await;
        assert!(relay.is_left_alone_for(Duration::from_secs(5)).await);
        // A new code still ends it.
        relay.coded(&settings).await;
    })
    .await;
}

/// That the phone is sent its pass couldn't be kept in time, so it wasn't.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_whose_mark_comes_too_late_is_no_phone() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let settings = world.settings(world.hub.other.clone());
        let (mut hold, offer) = relay.coded(&settings).await;
        let (_, mut link) = introduced(&offer);
        hold.open(1, Who::Offer(read(&offer["id"])), LINK_VERSION)
            .await;
        assert!(matches!(hold.event(1, &mut link).await, Event::Words(_)));
        let allowed = answer(&settings, &offer, true).await;
        assert_eq!(allowed.0, StatusCode::NO_CONTENT);
        let FromComputer::Register { phone, .. } = hold.told().await else {
            panic!("the phone's pass comes next");
        };
        let pool = PostgresPool::from_config_with_session_init(&config, &[]).unwrap();
        let mut slow = pool.get().await.unwrap();
        let slow = slow.transaction().await.unwrap();
        let lock = "SELECT 1 FROM desk.desk_phones WHERE id = $1 FOR UPDATE";
        assert_eq!(slow.execute(lock, &[&phone]).await.unwrap(), 1);
        let who = Who::Phone(phone);
        hold.tell(&ToComputer::Done { who }).await;
        assert_eq!(hold.closed().await, (1, Reason::Unavailable));
        slow.rollback().await.unwrap();
        let over = state(&settings, &offer, &["allowed", "paired"]).await;
        assert_eq!(over["state"], "lost");
        let store = world.hub.other.store();
        assert!(store.phones(&world.hub.person).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_phone_that_comes_by_a_code_changes_nothing_for_the_first() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let settings = world.settings(world.hub.other.clone());
        let (mut hold, offer) = relay.coded(&settings).await;
        let who = Who::Offer(read(&offer["id"]));
        let ((_, mut first), (_, mut second)) = (introduced(&offer), introduced(&offer));
        hold.open(1, who, LINK_VERSION).await;
        hold.open(2, who, LINK_VERSION).await;
        // The second is under way when the first claims the code.
        hold.send_all(2, &mut second).await;
        assert!(hold.hand(2, &mut second).await.is_none());
        let words = hold.event(1, &mut first).await;
        assert!(matches!(words, Event::Words(_)), "{words:?}");
        let waits = state(&settings, &offer, &["ready"]).await;
        assert_eq!(waits["state"], "waiting");

        let words = hold.event(2, &mut second).await;
        assert!(matches!(words, Event::Words(_)), "{words:?}");
        let told = hold.event(2, &mut second).await;
        assert!(matches!(told, Event::Welcomed(Welcome::Declined)));
        assert_eq!(hold.closed().await, (2, Reason::Ended));
        hold.open(3, who, LINK_VERSION).await;
        assert_eq!(hold.closed().await, (3, Reason::Refused));
        tokio::time::sleep(5 * PATIENT.look_every).await;
        assert_eq!(state(&settings, &offer, &[]).await, waits);

        let allowed = answer(&settings, &offer, true).await;
        assert_eq!(allowed.0, StatusCode::NO_CONTENT);
        let phone = hold.take_phone().await;
        let told = hold.event(1, &mut first).await;
        let Event::Welcomed(Welcome::Ready { paired, .. }) = told else {
            panic!("{told:?}");
        };
        assert_eq!(paired.map(|paired| paired.phone), Some(phone));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_the_relay_used_up_for_nothing_says_why_it_is_over() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        // For the hub to stay connected between the codes.
        world.pair(false).await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let settings = world.settings(world.hub.other.clone());
        let why = async |offer: &Value| {
            let over = state(&settings, offer, &["ready"]).await;
            assert_eq!(over["state"], "ended");
            assert!(over["error"].as_str().unwrap().contains("new code"));
            over["reason"].clone()
        };

        let (mut hold, too_new) = relay.coded(&settings).await;
        let who = Who::Offer(read(&too_new["id"]));
        hold.open(1, who, LINK_VERSION + 1).await;
        assert_eq!(hold.closed().await, (1, Reason::UpdateComputer));
        assert_eq!(why(&too_new).await, "updateComputer");

        let ((), cut_off) = tokio::join!(hold.take_offer(), offered(&settings));
        let who = Who::Offer(read(&cut_off["id"]));
        hold.open(2, who, LINK_VERSION).await;
        let (connection, reason) = (ConnectionNo(2), Reason::Lost);
        hold.tell(&ToComputer::Closed { connection, reason }).await;
        assert_eq!(why(&cut_off).await, "phoneLeft");
    })
    .await;
}

/// It is kept that the phone is sent its pass, and the phone never has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_whose_pass_was_on_its_way_when_the_hub_died_is_kept() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let url = format!("ws://{}{COMPUTER_PATH}", relay.0.local_addr().unwrap());
        let copy = Link {
            url,
            ..world.link(world.hub.phones.desk.clone(), QUICK, SystemTime::now)
        };
        let killed = tokio::spawn(copy.run(CancellationToken::new()));
        let settings = world.settings(world.hub.other.clone());
        let (mut hold, offer) = relay.coded(&settings).await;
        let (_, mut link) = introduced(&offer);
        hold.open(1, Who::Offer(read(&offer["id"])), LINK_VERSION)
            .await;
        assert!(matches!(hold.event(1, &mut link).await, Event::Words(_)));
        let allowed = answer(&settings, &offer, true).await;
        assert_eq!(allowed.0, StatusCode::NO_CONTENT);
        let phone = hold.take_phone().await;
        let paired = json!({ "state": "paired", "phone": phone });
        let not_yet = ["waiting", "allowed"];
        assert_eq!(state(&settings, &offer, &not_yet).await, paired);
        killed.abort();
        drop(hold);

        let _next = relay.dialed_by(&world, &world.hub.other);
        relay.entered(vec![Who::Phone(phone)]).await;
        assert_eq!(state(&settings, &offer, &[]).await, paired);
        let kept = world.hub.other.store().phones(&world.hub.person).await;
        assert_eq!(kept.unwrap().len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_the_relay_asked_for_holds_while_a_code_runs_down() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let _run = relay.dialed_by(&world, &world.hub.phones.desk);
        let settings = served(Pairing {
            ready_within: Duration::from_secs(6),
            ..world.pairing(world.hub.other.clone())
        });
        let closed = async |reason| {
            let hold = relay.entered(Vec::new()).await;
            hold.close(reason).await;
            assert!(relay.is_left_alone_for(Duration::from_secs(5)).await);
        };
        for (reason, code, problem, wait) in [
            (
                Reason::TooManyNew,
                "relay_too_many_new",
                "tooManyNew",
                Some(1500..=1800),
            ),
            (Reason::TooMany, "relay_too_many", "tooMany", Some(1..=60)),
            (Reason::Refused, "relay_not_accepted", "notAccepted", None),
        ] {
            let refused = ask(&settings, "POST", OFFERS, json!({}));
            let ((status, said), ()) = tokio::join!(refused, closed(reason));
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(said["code"], code, "{said}");
            match (wait, said["retryInSeconds"].as_u64()) {
                (Some(wait), Some(seconds)) => assert!(wait.contains(&seconds), "{said}"),
                (wait, seconds) => assert!(wait.is_none() && seconds.is_none(), "{said}"),
            }
            let path = "/api/desk/phones/relay";
            let (_, link) = ask(&settings, "GET", path, Value::Null).await;
            assert_eq!(link["problem"], problem, "{link}");
        }

        let settings = world.settings(world.hub.other.clone());
        let (hold, offer) = relay.coded(&settings).await;
        hold.close(Reason::Replaced).await;
        assert!(relay.is_left_alone_for(Duration::from_secs(5)).await);
        assert_eq!(state(&settings, &offer, &[]).await["state"], "ready");
    })
    .await;
}
