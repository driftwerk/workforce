//! Copies of the relay against a real Postgres, with computers and phones on
//! real sockets.

use std::future::Future;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Serialize;
use socket2::SockRef;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;
use uuid::Uuid;
use workforce_phone_link::envelope::{
    challenge_message, ConnectionNo, FromComputer, Opening, PassHash, Reason, RelayAddress,
    RelayKey, RelaySignature, ToComputer, COMPUTER_PATH, CONNECTION_WINDOW, PHONE_PATH,
};
use workforce_phone_link::{
    Access, Admission, Connection, Event, Hello, LinkKeys, Priority, RoomId, Secret, Welcome, Who,
    LINK_VERSION, MAX_MESSAGE,
};
use workforce_phone_relay::testing::{Running, Setup, ADDRESS};
use workforce_phone_relay::{without_contents, Limits, Timing};
use workforce_postgres::test_support::with_test_database;
use workforce_postgres::{PostgresConfig, PostgresPool};

/// Longer than anything here takes unless it is broken.
const SOON: Duration = Duration::from_secs(20);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const COPY_PATH: &str = "/v1/copy";

/// More than may wait between a phone and its computer, on the relay and at
/// the end that stopped reading. The system alone would hold several times it.
const MOST_HELD: usize = 1024 * 1024;

async fn soon<T>(what: &str, answer: impl Future<Output = T>) -> T {
    timeout(SOON, answer)
        .await
        .unwrap_or_else(|_| panic!("waited too long for {what}"))
}

/// So many tests at once, or their pools would fill the one Postgres.
static TURNS: Semaphore = Semaphore::const_new(8);

/// The database, and a pool of the test's own to look into it with.
async fn with_database<F, Fut>(test: F)
where
    F: FnOnce(PostgresConfig, PostgresPool) -> Fut,
    Fut: Future<Output = ()>,
{
    let _turn = TURNS.acquire().await.unwrap();
    with_test_database(|config| async move {
        let look = ["SET search_path TO phone_relay"];
        let pool = PostgresPool::from_config_with_session_init(&config, &look).unwrap();
        test(config, pool).await;
    })
    .await;
}

async fn say(socket: &mut Socket, message: &impl Serialize) {
    let text = serde_json::to_string(message).unwrap();
    socket.send(Message::Text(text.into())).await.unwrap();
}

/// The next text or binary message, or why the socket was closed.
async fn next(socket: &mut Socket) -> Result<Message, Reason> {
    let said = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(frame))) => {
                    let code = frame.map(|frame| frame.code.into());
                    return Err(code.map_or(Reason::Ended, Reason::from_code));
                }
                Some(Ok(message)) => return Ok(message),
                Some(Err(_)) | None => return Err(Reason::Lost),
            }
        }
    };
    soon("a message", said).await
}

struct Key(Ed25519KeyPair);

impl Key {
    fn generate() -> Self {
        let seed: [u8; 32] = rand::random();
        Self(Ed25519KeyPair::from_seed_unchecked(&seed).unwrap())
    }

    fn public(&self) -> [u8; 32] {
        self.0.public_key().as_ref().try_into().unwrap()
    }

    fn room(&self) -> RoomId {
        RoomId::of(&self.public())
    }

    async fn prove(&self, copy: &Running, relay: &str) -> Socket {
        let (mut socket, _) = connect_async(copy.url(COMPUTER_PATH)).await.unwrap();
        let challenge = next(&mut socket).await.unwrap();
        let Ok(ToComputer::Challenge { nonce }) =
            serde_json::from_str(challenge.to_text().unwrap())
        else {
            panic!("{challenge:?}");
        };
        let relay: RelayAddress = relay.parse().unwrap();
        let signed = challenge_message(&nonce, &self.room(), &relay);
        let proof = FromComputer::Prove {
            key: RelayKey(self.public()),
            signature: RelaySignature(self.0.sign(&signed).as_ref().try_into().unwrap()),
        };
        say(&mut socket, &proof).await;
        socket
    }
}

fn offering(offer: Uuid, secret: &Secret, seconds: u32) -> FromComputer {
    FromComputer::Offer {
        offer,
        pass: PassHash::of_offer(secret),
        seconds,
    }
}

#[derive(Debug)]
struct Computer {
    socket: Socket,
    room: RoomId,
    passes: Vec<Who>,
}

impl Computer {
    async fn connect(copy: &Running, key: &Key) -> Self {
        Self::try_connect(copy, key).await.unwrap()
    }

    async fn try_connect(copy: &Running, key: &Key) -> Result<Self, Reason> {
        let mut computer = Self {
            socket: key.prove(copy, ADDRESS).await,
            room: key.room(),
            passes: Vec::new(),
        };
        match computer.told().await? {
            ToComputer::Ready { passes } => computer.passes = passes,
            other => panic!("{other:?}"),
        }
        Ok(computer)
    }

    async fn heard(&mut self) -> Result<Heard, Reason> {
        next(&mut self.socket).await.map(|message| match message {
            Message::Text(text) => Heard::Told(serde_json::from_str(&text).unwrap()),
            Message::Binary(message) => {
                let (connection, message) = ConnectionNo::unwrap(&message).unwrap();
                Heard::From(connection, message)
            }
            other => panic!("{other:?}"),
        })
    }

    async fn told(&mut self) -> Result<ToComputer, Reason> {
        self.heard().await.map(|heard| match heard {
            Heard::Told(told) => told,
            other => panic!("{other:?}"),
        })
    }

    async fn sent(&mut self) -> (ConnectionNo, Bytes) {
        match self.heard().await {
            Ok(Heard::From(connection, message)) => (connection, message),
            other => panic!("{other:?}"),
        }
    }

    async fn ask(&mut self, message: FromComputer) -> Result<(), Reason> {
        say(&mut self.socket, &message).await;
        match self.told().await? {
            ToComputer::Done { .. } => Ok(()),
            ToComputer::NotDone { reason, .. } => Err(reason),
            other => panic!("{other:?}"),
        }
    }

    async fn pair(&mut self) -> Paired {
        let paired = Paired {
            room: self.room,
            phone: Uuid::new_v4(),
            pass: Secret::generate(),
        };
        self.ask(FromComputer::Register {
            phone: paired.phone,
            pass: PassHash::of_phone(&paired.pass),
        })
        .await
        .unwrap();
        paired
    }

    async fn offer(&mut self) -> (Uuid, Secret) {
        let (offer, secret) = (Uuid::new_v4(), Secret::generate());
        self.ask(offering(offer, &secret, 120)).await.unwrap();
        (offer, secret)
    }

    async fn opened(&mut self, by: Who) -> ConnectionNo {
        match self.told().await {
            Ok(ToComputer::Opened {
                connection,
                who,
                version,
            }) => {
                assert_eq!((who, version), (by, LINK_VERSION));
                connection
            }
            other => panic!("{other:?}"),
        }
    }

    async fn closed(&mut self, connection: ConnectionNo) -> Reason {
        loop {
            match self.heard().await {
                Ok(Heard::Told(ToComputer::Closed {
                    connection: closed,
                    reason,
                })) if closed == connection => return reason,
                Ok(Heard::Told(ToComputer::Sent { .. }) | Heard::From(..)) => {}
                other => panic!("{other:?}"),
            }
        }
    }

    async fn send(&mut self, connection: ConnectionNo, message: &[u8]) {
        let message = Message::Binary(connection.wrap(message));
        soon("the relay to read", self.socket.send(message))
            .await
            .unwrap();
    }
}

#[derive(Debug)]
enum Heard {
    Told(ToComputer),
    From(ConnectionNo, Bytes),
}

struct Paired {
    room: RoomId,
    phone: Uuid,
    pass: Secret,
}

impl Paired {
    fn who(&self) -> Who {
        Who::Phone(self.phone)
    }

    fn opening(&self) -> Opening {
        Opening::paired(self.room, self.phone, self.pass.clone())
    }

    async fn come(&self, copy: &Running) -> Socket {
        come(copy, &self.opening()).await
    }

    async fn come_back(&self, copy: &Running, computer: &mut Computer) -> (Socket, ConnectionNo) {
        let phone = self.come(copy).await;
        let connection = computer.opened(self.who()).await;
        (phone, connection)
    }
}

/// A whole visit: `paired` comes to `copy`, talks and leaves.
async fn visit(copy: &Running, computer: &mut Computer, paired: &Paired) {
    let (mut phone, connection) = paired.come_back(copy, computer).await;
    talk(computer, connection, &mut phone).await;
    phone.close(None).await.unwrap();
    assert_eq!(computer.closed(connection).await, Reason::Ended);
}

async fn come(copy: &Running, opening: &Opening) -> Socket {
    let (mut socket, _) = connect_async(copy.url(PHONE_PATH)).await.unwrap();
    say(&mut socket, opening).await;
    socket
}

async fn why_closed(socket: &mut Socket) -> Reason {
    loop {
        if let Err(reason) = next(socket).await {
            return reason;
        }
    }
}

async fn refused_with(copy: &Running, opening: &Opening) -> Reason {
    why_closed(&mut come(copy, opening).await).await
}

/// Attempts are counted by the minute: waits for one with room for a test.
async fn a_fresh_minute() {
    let into = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        % 60;
    if into > 30 {
        tokio::time::sleep(Duration::from_secs(61 - into)).await;
    }
}

fn binary(message: &[u8]) -> Message {
    Message::Binary(Bytes::copy_from_slice(message))
}

/// Messages pass both ways and nothing else reaches either end.
async fn talk(computer: &mut Computer, connection: ConnectionNo, phone: &mut Socket) {
    for message in [b"one".as_slice(), b"two", &[7; MAX_MESSAGE]] {
        phone.send(binary(message)).await.unwrap();
        let (from, heard) = computer.sent().await;
        assert_eq!((from, heard.as_ref()), (connection, message));
        computer.send(connection, message).await;
        assert_eq!(next(phone).await.unwrap(), binary(message));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_reaches_its_computer_through_either_copy() {
    with_database(|config, _| async move {
        let (here, there) = (Running::usual(&config).await, Running::usual(&config).await);
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        assert!(computer.passes.is_empty());
        let paired = computer.pair().await;
        for copy in [&here, &there] {
            let (mut phone, connection) = paired.come_back(copy, &mut computer).await;
            talk(&mut computer, connection, &mut phone).await;

            computer.send(connection, b"last").await;
            let close = FromComputer::Close {
                connection,
                reason: Reason::UpdatePhone,
            };
            say(&mut computer.socket, &close).await;
            assert_eq!(next(&mut phone).await.unwrap(), binary(b"last"));
            assert_eq!(next(&mut phone).await, Err(Reason::UpdatePhone));
            assert_eq!(computer.closed(connection).await, Reason::UpdatePhone);
            computer.send(connection, b"too late").await;

            visit(copy, &mut computer, &paired).await;

            let mut newer = serde_json::to_value(paired.opening()).unwrap();
            newer["version"] = (LINK_VERSION + 1).into();
            let (mut phone, _) = connect_async(copy.url(PHONE_PATH)).await.unwrap();
            say(&mut phone, &newer).await;
            let Ok(ToComputer::Opened {
                connection,
                version,
                ..
            }) = computer.told().await
            else {
                panic!("a newer phone wasn't announced");
            };
            assert_eq!(version, LINK_VERSION + 1, "for the computer to judge");
            let close = FromComputer::Close {
                connection,
                reason: Reason::UpdateComputer,
            };
            say(&mut computer.socket, &close).await;
            assert_eq!(why_closed(&mut phone).await, Reason::UpdateComputer);
            assert_eq!(computer.closed(connection).await, Reason::UpdateComputer);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_moves_to_another_copy_takes_its_room_along() {
    with_database(|config, _| async move {
        let timing = Timing {
            renew_every: Duration::from_millis(500),
            ..Timing::default()
        };
        let here = Running::start(&config, Limits::default(), timing.clone()).await;
        let there = Running::start(&config, Limits::default(), timing).await;
        let key = Key::generate();
        let mut before = Computer::connect(&here, &key).await;
        let paired = before.pair().await;
        let (mut old_phone, _) = paired.come_back(&here, &mut before).await;

        let mut after = Computer::connect(&there, &key).await;
        assert_eq!(
            after.passes,
            vec![paired.who()],
            "what was registered stays"
        );
        assert_eq!(why_closed(&mut old_phone).await, Reason::Away);
        assert_eq!(why_closed(&mut before.socket).await, Reason::Replaced);
        for copy in [&here, &there] {
            visit(copy, &mut after, &paired).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_leaves_gives_up_its_room() {
    with_database(|config, pool| async move {
        let copy = Running::usual(&config).await;
        drop(Computer::connect(&copy, &Key::generate()).await);
        let client = pool.get().await.unwrap();
        let held = "SELECT FROM relay_rooms WHERE lease_until > now()";
        soon("the room to be given up", async {
            while !client.query(held, &[]).await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_connection_can_change_nothing() {
    with_database(|config, _| async move {
        let (here, there) = (Running::usual(&config).await, Running::usual(&config).await);
        let key = Key::generate();
        let mut before = Computer::connect(&here, &key).await;
        let (removed, kept) = (before.pair().await, before.pair().await);
        let mut after = Computer::connect(&there, &key).await;
        let who = removed.who();
        after.ask(FromComputer::Remove { who }).await.unwrap();

        let pass = PassHash::of_phone(&removed.pass);
        let again = FromComputer::Register {
            phone: removed.phone,
            pass,
        };
        assert_eq!(before.ask(again).await, Err(Reason::Replaced));
        let remove = FromComputer::Remove { who: kept.who() };
        assert_eq!(before.ask(remove).await, Err(Reason::Replaced));
        for copy in [&here, &there] {
            assert_eq!(
                refused_with(copy, &removed.opening()).await,
                Reason::Refused
            );
            visit(copy, &mut after, &kept).await;
        }

        let _again = Computer::connect(&there, &key).await;
        assert_eq!(
            why_closed(&mut after.socket).await,
            Reason::Replaced,
            "on its own copy, at once"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_killed_mid_stream_leaves_the_other_working() {
    with_database(|config, _| async move {
        let (mut here, there) = (Running::usual(&config).await, Running::usual(&config).await);
        let key = Key::generate();
        let mut computer = Computer::connect(&here, &key).await;
        let paired = computer.pair().await;
        let (mut phone, connection) = paired.come_back(&there, &mut computer).await;
        talk(&mut computer, connection, &mut phone).await;
        computer.send(connection, b"on its way").await;
        here.kill();

        assert_eq!(why_closed(&mut phone).await, Reason::Away);
        assert_eq!(why_closed(&mut computer.socket).await, Reason::Lost);
        assert_eq!(
            refused_with(&there, &paired.opening()).await,
            Reason::Away,
            "its lease hasn't run out, and it doesn't answer"
        );
        let mut computer = Computer::connect(&there, &key).await;
        visit(&there, &mut computer, &paired).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_registered_pass_opens_a_room() {
    with_database(|config, _| async move {
        let (here, there) = (Running::usual(&config).await, Running::usual(&config).await);
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let mut other = Computer::connect(&here, &Key::generate()).await;
        let (paired, elsewhere) = (computer.pair().await, other.pair().await);
        let strange = |room, phone| Opening::paired(room, phone, Secret::generate());
        for copy in [&here, &there] {
            for opening in [
                strange(computer.room, paired.phone),
                strange(Key::generate().room(), paired.phone),
                Opening::paired(computer.room, elsewhere.phone, elsewhere.pass.clone()),
                Opening::paired(computer.room, Uuid::new_v4(), paired.pass.clone()),
                Opening::offer(computer.room, paired.phone, &paired.pass),
            ] {
                assert_eq!(refused_with(copy, &opening).await, Reason::Refused);
            }
        }

        let (mut near, first) = paired.come_back(&here, &mut computer).await;
        let (mut far, second) = paired.come_back(&there, &mut computer).await;
        assert_eq!(why_closed(&mut near).await, Reason::Replaced);
        assert_eq!(computer.closed(first).await, Reason::Replaced);
        let who = paired.who();
        say(&mut computer.socket, &FromComputer::Remove { who }).await;
        assert_eq!(why_closed(&mut far).await, Reason::Refused);
        let told = [
            computer.told().await.unwrap(),
            computer.told().await.unwrap(),
        ];
        let reason = Reason::Refused;
        assert!(told.contains(&ToComputer::Done { who }), "{told:?}");
        assert!(
            told.contains(&ToComputer::Closed {
                connection: second,
                reason
            }),
            "{told:?}"
        );
        for copy in [&here, &there] {
            assert_eq!(refused_with(copy, &paired.opening()).await, Reason::Refused);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_key_of_a_room_holds_it_and_only_for_this_relay() {
    with_database(|config, _| async move {
        let copy = Running::usual(&config).await;
        let key = Key::generate();
        let mut elsewhere = key.prove(&copy, "https://other.example.com").await;
        assert_eq!(why_closed(&mut elsewhere).await, Reason::Refused);

        let (mut socket, _) = connect_async(copy.url(COMPUTER_PATH)).await.unwrap();
        let earlier = next(&mut socket).await.unwrap();
        let forged = FromComputer::Prove {
            key: RelayKey(key.public()),
            signature: RelaySignature([1; 64]),
        };
        say(&mut socket, &forged).await;
        assert_eq!(why_closed(&mut socket).await, Reason::Refused);

        let (mut socket, _) = connect_async(copy.url(COMPUTER_PATH)).await.unwrap();
        let challenge = next(&mut socket).await.unwrap();
        assert_ne!(challenge, earlier, "a signature is of use once");
        let who = Who::Phone(Uuid::new_v4());
        say(&mut socket, &FromComputer::Remove { who }).await;
        assert_eq!(why_closed(&mut socket).await, Reason::Broke);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offer_opens_one_connection_within_its_time() {
    with_database(|config, _| async move {
        let timing = Timing {
            offer_lasts: Duration::from_secs(10),
            ..Timing::default()
        };
        let offer_lasts = timing.offer_lasts;
        let here = Running::start(&config, Limits::default(), timing.clone()).await;
        let there = Running::start(&config, Limits::default(), timing).await;
        let key = Key::generate();
        let mut computer = Computer::connect(&here, &key).await;

        let (offer, secret) = computer.offer().await;
        let opening = Opening::offer(computer.room, offer, &secret);
        let (mut near, mut far) = (come(&here, &opening).await, come(&there, &opening).await);
        let connection = computer.opened(Who::Offer(offer)).await;
        computer.send(connection, b"welcome").await;
        let (near, far) = tokio::join!(next(&mut near), next(&mut far));
        let answers = [near, far];
        assert!(answers.contains(&Ok(binary(b"welcome"))), "{answers:?}");
        assert!(answers.contains(&Err(Reason::Refused)), "{answers:?}");
        assert_eq!(refused_with(&there, &opening).await, Reason::Refused);

        let mut computer = Computer::connect(&here, &key).await;
        let (offer, secret) = computer.offer().await;
        let opening = Opening::offer(computer.room, offer, &secret);
        computer.socket.close(None).await.unwrap();
        assert_eq!(why_closed(&mut computer.socket).await, Reason::Ended);
        assert_eq!(refused_with(&there, &opening).await, Reason::Away);
        let mut computer = Computer::connect(&there, &key).await;
        assert_eq!(computer.passes, vec![Who::Offer(offer)]);
        let _pairing = come(&here, &opening).await;
        computer.opened(Who::Offer(offer)).await;

        let (offer, secret) = computer.offer().await;
        tokio::time::sleep(offer_lasts).await;
        let late = Opening::offer(computer.room, offer, &secret);
        assert_eq!(refused_with(&here, &late).await, Reason::Refused);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computers_phones_are_limited_on_all_copies_together() {
    with_database(|config, _| async move {
        let limits = Limits {
            phones: 2,
            ..Limits::default()
        };
        let here = Running::start(&config, limits.clone(), Timing::default()).await;
        let there = Running::start(&config, limits, Timing::default()).await;
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let (first, second) = (computer.pair().await, computer.pair().await);
        let third = computer.pair().await;
        let (_first, _) = first.come_back(&here, &mut computer).await;
        let (_second, _) = second.come_back(&there, &mut computer).await;
        for copy in [&here, &there] {
            assert_eq!(refused_with(copy, &third.opening()).await, Reason::Full);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_has_so_many_phones_and_codes() {
    with_database(|config, _| async move {
        let limits = Limits {
            phone_passes: 1,
            offer_passes: 1,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let phone = || FromComputer::Register {
            phone: Uuid::new_v4(),
            pass: PassHash::of_phone(&Secret::generate()),
        };
        let code = || offering(Uuid::new_v4(), &Secret::generate(), 60);
        for (first, another) in [(phone(), phone()), (code(), code())] {
            assert_eq!(computer.ask(first).await, Ok(()));
            assert_eq!(computer.ask(another).await, Err(Reason::Full));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_uses_up_its_own_attempts_and_nobody_elses() {
    with_database(|config, _| async move {
        let limits = Limits {
            attempts_per_phone: 3,
            attempts_per_room: 7,
            ..Limits::default()
        };
        let here = Running::start(&config, limits.clone(), Timing::default()).await;
        let there = Running::start(&config, limits, Timing::default()).await;
        a_fresh_minute().await;
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let (hostile, victim) = (computer.pair().await, computer.pair().await);
        for _ in 0..8 {
            let guess = Opening::paired(computer.room, victim.phone, Secret::generate());
            assert_eq!(refused_with(&there, &guess).await, Reason::Refused);
        }
        for copy in [&here, &there, &here] {
            visit(copy, &mut computer, &hostile).await;
        }
        for copy in [&here, &there, &here, &there] {
            let again = refused_with(copy, &hostile.opening()).await;
            assert_eq!(again, Reason::TooMany);
        }
        for copy in [&here, &there] {
            visit(copy, &mut computer, &victim).await;
        }
        assert_eq!(
            refused_with(&here, &victim.opening()).await,
            Reason::TooMany,
            "its third, but the eighth of the room"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_keeps_connecting_is_turned_away() {
    with_database(|config, _| async move {
        let limits = Limits {
            attempts_per_computer: 2,
            ..Limits::default()
        };
        let here = Running::start(&config, limits.clone(), Timing::default()).await;
        let there = Running::start(&config, limits, Timing::default()).await;
        a_fresh_minute().await;
        let key = Key::generate();
        for copy in [&here, &there] {
            Computer::connect(copy, &key).await;
        }
        for copy in [&here, &there] {
            let again = Computer::try_connect(copy, &key).await;
            assert_eq!(again.unwrap_err(), Reason::TooMany);
        }
        Computer::connect(&here, &Key::generate()).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_brings_so_many_new_computers_an_hour() {
    with_database(|config, _| async move {
        let limits = Limits {
            rooms_per_address: 2,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        a_fresh_minute().await;
        let known = Key::generate();
        for key in [&known, &Key::generate()] {
            Computer::connect(&copy, key).await;
        }
        let another = Computer::try_connect(&copy, &Key::generate()).await;
        assert_eq!(another.unwrap_err(), Reason::TooManyNew);
        Computer::connect(&copy, &known).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn clients_behind_a_trusted_proxy_are_counted_apart() {
    with_database(|config, _| async move {
        let setup = Setup {
            limits: Limits {
                attempts_per_address: 3,
                ..Limits::default()
            },
            proxies: &["127.0.0.0/8"],
            ..Setup::default()
        };
        let copy = Running::set_up(&config, setup).await;
        a_fresh_minute().await;
        let come_from = |address: &'static str| {
            let mut request = copy.url(PHONE_PATH).into_client_request().unwrap();
            let said = address.parse().unwrap();
            request.headers_mut().insert("x-forwarded-for", said);
            async move { connect_async(request).await.is_ok() }
        };
        for _ in 0..3 {
            assert!(come_from("203.0.113.7:51234").await);
        }
        assert!(!come_from("203.0.113.7:51235").await);
        assert!(come_from("203.0.113.8").await);
    })
    .await;
}

/// How many of `most` sockets asked for open together.
async fn open_together(copy: &Running, most: usize) -> Vec<Socket> {
    let mut open = Vec::new();
    for _ in 0..most {
        match connect_async(copy.url(PHONE_PATH)).await {
            Ok((socket, _)) => open.push(socket),
            Err(Error::Http(answer)) => assert_eq!(answer.status(), 429),
            Err(other) => panic!("{other:?}"),
        }
    }
    open
}

#[tokio::test(flavor = "multi_thread")]
async fn sockets_are_limited_in_all_and_from_each_address() {
    with_database(|config, _| async move {
        for (sockets, sockets_per_address) in [(2, 100), (100, 2)] {
            let limits = Limits {
                sockets,
                sockets_per_address,
                ..Limits::default()
            };
            let copy = Running::start(&config, limits, Timing::default()).await;
            assert_eq!(open_together(&copy, 5).await.len(), 2);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_computer_keeps_its_place_until_its_socket_is_closed() {
    with_database(|config, _| async move {
        let limits = Limits {
            sockets_per_address: 1,
            ..Limits::default()
        };
        let timing = Timing {
            linger: Duration::from_secs(10),
            ..Timing::default()
        };
        let copy = Running::start(&config, limits, timing).await;
        let refused = Key::generate()
            .prove(&copy, "https://another.example.com")
            .await;
        let let_in = timeout(Duration::from_secs(2), async {
            while connect_async(copy.url(COMPUTER_PATH)).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(let_in.is_err(), "it is still open");
        drop(refused);
        soon("its place", async {
            while connect_async(copy.url(COMPUTER_PATH)).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_phone_keeps_its_place_only_until_its_socket_is_closed() {
    with_database(|config, _| async move {
        let limits = Limits {
            sockets_per_address: 1,
            ..Limits::default()
        };
        let timing = Timing {
            linger: Duration::from_secs(2),
            ..Timing::default()
        };
        let linger = timing.linger;
        let copy = Running::start(&config, limits, timing).await;
        let nobody = Paired {
            room: Key::generate().room(),
            phone: Uuid::new_v4(),
            pass: Secret::generate(),
        };
        let started = Instant::now();
        let _refused = nobody.come(&copy).await;
        soon("its place", async {
            while connect_async(copy.url(PHONE_PATH)).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(started.elapsed() >= linger, "it was still open");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_cant_take_the_sockets_of_computers_that_have_phones() {
    with_database(|config, _| async move {
        // On a copy of its own, so that none of these sockets is still open
        // on the one that fills up.
        let before = Running::usual(&config).await;
        let key = Key::generate();
        let mut computer = Computer::connect(&before, &key).await;
        let paired = computer.pair().await;
        visit(&before, &mut computer, &paired).await;

        let limits = Limits {
            sockets: 20,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let first = Key::generate();
        let mut strangers = vec![Computer::connect(&copy, &first).await];
        for _ in 1..16 {
            strangers.push(Computer::connect(&copy, &Key::generate()).await);
        }
        for refused in [&Key::generate(), &first] {
            let refused = Computer::try_connect(&copy, refused).await;
            assert_eq!(refused.unwrap_err(), Reason::Unavailable);
        }
        let unseen = strangers[0].pair().await;
        let mut computer = Computer::connect(&copy, &key).await;
        let refused = refused_with(&copy, &unseen.opening()).await;
        assert_eq!(refused, Reason::Unavailable);
        let (mut phone, connection) = paired.come_back(&copy, &mut computer).await;
        talk(&mut computer, connection, &mut phone).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_asks_without_end_is_slowed() {
    with_database(|config, _| async move {
        let limits = Limits {
            asks_at_once: 5,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let key = Key::generate();
        let started = Instant::now();
        for asks in [5, 3] {
            let mut computer = Computer::connect(&copy, &key).await;
            for _ in 0..asks {
                computer.pair().await;
            }
        }
        let took = started.elapsed();
        assert!(took > Duration::from_millis(2500), "3 s of it in {took:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_asks_too_much_at_once_is_read_no_further() {
    with_database(|config, _| async move {
        let limits = Limits {
            asks_at_once: 1,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let paired = computer.pair().await;
        let (mut phone, connection) = paired.come_back(&copy, &mut computer).await;
        for _ in 0..40 {
            let who = Who::Phone(Uuid::new_v4());
            say(&mut computer.socket, &FromComputer::Remove { who }).await;
        }
        computer.send(connection, b"after forty more").await;
        computer.told().await.unwrap();
        let heard = timeout(Duration::from_secs(1), next(&mut phone)).await;
        assert!(heard.is_err(), "{heard:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_phone_goes_before_what_its_computer_asked_earlier() {
    with_database(|config, _| async move {
        let limits = Limits {
            asks_at_once: 1,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let paired = computer.pair().await;
        let (mut phone, connection) = paired.come_back(&copy, &mut computer).await;
        for _ in 0..5 {
            let asked = FromComputer::Register {
                phone: Uuid::new_v4(),
                pass: PassHash::of_phone(&Secret::generate()),
            };
            say(&mut computer.socket, &asked).await;
        }
        let who = paired.who();
        say(&mut computer.socket, &FromComputer::Remove { who }).await;
        let mut done = 0;
        let reason = loop {
            match computer.told().await.unwrap() {
                ToComputer::Done { .. } => done += 1,
                ToComputer::Closed {
                    connection: closed,
                    reason,
                } if closed == connection => break reason,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(reason, Reason::Refused);
        assert!(done < 5, "it waited for all that was asked before");
        assert_eq!(why_closed(&mut phone).await, Reason::Refused);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_comes_back_before_it_is_removed_is_closed_again() {
    with_database(|config, _| async move {
        let limits = Limits {
            asks_at_once: 1,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let paired = computer.pair().await;
        for _ in 0..10 {
            let asked = FromComputer::Register {
                phone: Uuid::new_v4(),
                pass: PassHash::of_phone(&Secret::generate()),
            };
            say(&mut computer.socket, &asked).await;
        }
        let mut phone = paired.come(&copy).await;
        let who = paired.who();
        let opened = |told| matches!(told, ToComputer::Opened { .. });
        while !opened(computer.told().await.unwrap()) {}
        say(&mut computer.socket, &FromComputer::Remove { who }).await;
        assert_eq!(why_closed(&mut phone).await, Reason::Refused);
        let mut phone = paired.come(&copy).await;
        while !opened(computer.told().await.unwrap()) {}
        assert_eq!(why_closed(&mut phone).await, Reason::Refused);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offers_time_runs_while_it_waits_to_be_registered() {
    with_database(|config, _| async move {
        let limits = Limits {
            asks_at_once: 1,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        for _ in 0..4 {
            let asked = FromComputer::Register {
                phone: Uuid::new_v4(),
                pass: PassHash::of_phone(&Secret::generate()),
            };
            say(&mut computer.socket, &asked).await;
        }
        let (offer, secret) = (Uuid::new_v4(), Secret::generate());
        say(&mut computer.socket, &offering(offer, &secret, 1)).await;
        for _ in 0..4 {
            let told = computer.told().await.unwrap();
            assert!(matches!(told, ToComputer::Done { .. }), "{told:?}");
        }
        let late = ToComputer::NotDone {
            who: Who::Offer(offer),
            reason: Reason::Refused,
        };
        assert_eq!(computer.told().await.unwrap(), late);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_no_phone_can_come_to_is_closed() {
    with_database(|config, _| async move {
        let timing = Timing {
            renew_every: Duration::from_millis(200),
            unused_within: Duration::from_secs(5),
            ..Timing::default()
        };
        let unused_within = timing.unused_within;
        let copy = Running::start(&config, Limits::default(), timing).await;
        let mut idle = Computer::connect(&copy, &Key::generate()).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let paired = computer.pair().await;
        assert_eq!(why_closed(&mut idle.socket).await, Reason::Unused);
        tokio::time::sleep(unused_within).await;
        visit(&copy, &mut computer, &paired).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_relay_sweeps() {
    with_database(|config, pool| async move {
        let timing = Timing {
            sweep_every: Duration::from_millis(200),
            ..Timing::default()
        };
        let _copy = Running::start(&config, Limits::default(), timing).await;
        let client = pool.get().await.unwrap();
        client
            .batch_execute(
                "INSERT INTO relay_attempts VALUES ('old', now() - interval '1 hour', 1)",
            )
            .await
            .unwrap();
        soon("a sweep", async {
            while !client
                .query("SELECT FROM relay_attempts", &[])
                .await
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    })
    .await;
}

/// Stands where a copy is dialed and passes everything on to the one that
/// listens at `to`, keeping what was sent there first.
async fn between(to: impl Future<Output = SocketAddr> + Send + 'static) -> (SocketAddr, Overheard) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let (hear, overheard) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let to = to.await;
        let (socket, _) = listener.accept().await.unwrap();
        let dialer = tokio_tungstenite::accept_async(socket).await.unwrap();
        let (copy, _) = connect_async(format!("ws://{to}/v1/copy")).await.unwrap();
        let ((mut to_dialer, mut from_dialer), (mut to_copy, mut from_copy)) =
            (dialer.split(), copy.split());
        let nonce = from_copy.next().await.unwrap().unwrap();
        to_dialer.send(nonce).await.unwrap();
        let proof = from_dialer.next().await.unwrap().unwrap();
        hear.send(proof.clone()).unwrap();
        to_copy.send(proof).await.unwrap();
        tokio::join!(from_copy.forward(to_dialer), from_dialer.forward(to_copy))
    });
    (at, overheard)
}

type Overheard = tokio::sync::oneshot::Receiver<Message>;

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_takes_phones_only_from_one_that_has_its_key() {
    with_database(|config, _| async move {
        let here = Running::usual(&config).await;
        let setup = Setup {
            secret: Some("another key that is just as long as the first"),
            ..Setup::default()
        };
        let stranger = Running::set_up(&config, setup).await;
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let paired = computer.pair().await;
        assert_eq!(
            refused_with(&stranger, &paired.opening()).await,
            Reason::Unavailable
        );
        visit(&here, &mut computer, &paired).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copys_proof_is_of_no_use_again_or_at_another_copy() {
    with_database(|config, pool| async move {
        let there = Running::usual(&config).await;
        let (known, listens) = tokio::sync::oneshot::channel();
        let (at, overheard) = between(async { listens.await.unwrap() }).await;
        let setup = Setup {
            dialed_at: Some(at.to_string()),
            ..Setup::default()
        };
        let here = Running::set_up(&config, setup).await;
        known.send(here.copies).unwrap();
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let paired = computer.pair().await;
        visit(&there, &mut computer, &paired).await;
        let proof = overheard.await.unwrap();
        let url = format!("ws://{}/v1/copy", here.copies);
        let (mut again, _) = connect_async(url).await.unwrap();
        next(&mut again).await.unwrap();
        again.send(proof).await.unwrap();
        assert_eq!(why_closed(&mut again).await, Reason::Unavailable);

        let honest = Running::usual(&config).await;
        let mut computer = Computer::connect(&honest, &Key::generate()).await;
        let paired = computer.pair().await;
        visit(&there, &mut computer, &paired).await;
        let to = honest.copies;
        let (elsewhere, _overheard) = between(async move { to }).await;
        say_it_is_at(&pool, computer.room, elsewhere).await;
        assert_eq!(
            refused_with(&there, &paired.opening()).await,
            Reason::Unavailable,
            "the proof was for the address that was dialed"
        );
    })
    .await;
}

/// Stands where a copy is dialed. From `hush` on, nothing that the one at `to`
/// says gets back, not even that it is there; what it is sent still arrives.
async fn heard_until(
    hush: CancellationToken,
    to: impl Future<Output = SocketAddr> + Send + 'static,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let to = to.await;
        let (dialer, _) = listener.accept().await.unwrap();
        let copy = TcpStream::connect(to).await.unwrap();
        let ((mut from_dialer, mut to_dialer), (mut from_copy, mut to_copy)) =
            (dialer.into_split(), copy.into_split());
        let back = async {
            tokio::select! {
                _ = tokio::io::copy(&mut from_copy, &mut to_dialer) => {}
                () = hush.cancelled() => {}
            }
        };
        tokio::join!(back, tokio::io::copy(&mut from_dialer, &mut to_copy))
    });
    at
}

/// Has the copies look for the computer of `room` at `address`.
async fn say_it_is_at(pool: &PostgresPool, room: RoomId, address: SocketAddr) {
    let client = pool.get().await.unwrap();
    client
        .execute(
            "UPDATE relay_rooms SET copy = $1 WHERE room = $2",
            &[&address.to_string(), &room.0.as_slice()],
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_waits_only_so_long_for_a_copy_that_says_nothing() {
    with_database(|config, pool| async move {
        let timing = Timing {
            answer_within: Duration::from_secs(3),
            ..Timing::default()
        };
        let here = Running::usual(&config).await;
        let there = Running::start(&config, Limits::default(), timing).await;
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let paired = computer.pair().await;
        for upgrades in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = listener.local_addr().unwrap();
            let silent = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let _socket = match upgrades {
                    true => Ok(tokio_tungstenite::accept_async(socket).await.unwrap()),
                    false => Err(socket),
                };
                std::future::pending::<()>().await;
            });
            say_it_is_at(&pool, computer.room, at).await;
            let reason = refused_with(&there, &paired.opening()).await;
            assert_eq!(reason, Reason::Away, "upgrades: {upgrades}");
            silent.abort();
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_too_large_from_another_copy_goes_no_further() {
    with_database(|config, pool| async move {
        let (here, there) = (Running::usual(&config).await, Running::usual(&config).await);
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let paired = computer.pair().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        say_it_is_at(&pool, computer.room, listener.local_addr().unwrap()).await;
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut copy = tokio_tungstenite::accept_async(socket).await.unwrap();
            copy.send(binary(&[0; 32])).await.unwrap();
            copy.next().await.unwrap().unwrap();
            let _ = copy.send(binary(&[0; 4 * MAX_MESSAGE])).await;
            std::future::pending::<()>().await;
        });
        let mut phone = paired.come(&there).await;
        assert_eq!(next(&mut phone).await, Err(Reason::Away));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_are_answered_only_where_they_listen() {
    with_database(|config, _| async move {
        let copy = Running::usual(&config).await;
        let Err(Error::Http(answer)) = connect_async(copy.url(COPY_PATH)).await else {
            panic!("a copy was let in from outside");
        };
        assert_eq!(answer.status(), 404);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_hears_that_the_way_between_copies_went_silent() {
    with_database(|config, _| async move {
        let timing = Timing {
            ping_every: Duration::from_millis(200),
            quiet_within: Duration::from_secs(3),
            ..Timing::default()
        };
        // To notice the silence, write that it is over and wait to be heard.
        let told_within = timing.quiet_within + timing.write_within + timing.linger;
        let there = Running::start(&config, Limits::default(), timing).await;
        let (known, listens) = tokio::sync::oneshot::channel();
        let hush = CancellationToken::new();
        let at = heard_until(hush.clone(), async { listens.await.unwrap() }).await;
        let setup = Setup {
            limits: Limits {
                phones: 1,
                ..Limits::default()
            },
            dialed_at: Some(at.to_string()),
            ..Setup::default()
        };
        let here = Running::set_up(&config, setup).await;
        known.send(here.copies).unwrap();
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let (paired, other) = (computer.pair().await, computer.pair().await);
        let (mut phone, connection) = paired.come_back(&there, &mut computer).await;
        hush.cancel();
        let told = async { tokio::join!(why_closed(&mut phone), computer.closed(connection)) };
        let told = timeout(told_within, told).await;
        assert_eq!(told, Ok((Reason::Away, Reason::Lost)));
        visit(&here, &mut computer, &other).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_isnt_a_copy_can_open_only_so_many_sockets_to_one() {
    with_database(|config, _| async move {
        let limits = Limits {
            copies_arriving: 3,
            ..Limits::default()
        };
        let timing = Timing {
            answer_within: Duration::from_secs(60),
            ..Timing::default()
        };
        let here = Running::start(&config, limits, timing).await;
        let there = Running::usual(&config).await;
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let (first, second) = (computer.pair().await, computer.pair().await);
        let url = format!("ws://{}/v1/copy", here.copies);
        let mut arriving = Vec::new();
        for _ in 0..2 {
            arriving.push(connect_async(&url).await.unwrap().0);
        }
        // Copies that have proved themselves don't count.
        let (_first, _) = first.come_back(&there, &mut computer).await;
        let (_second, _) = second.come_back(&there, &mut computer).await;
        arriving.push(connect_async(&url).await.unwrap().0);
        let Err(Error::Http(answer)) = connect_async(&url).await else {
            panic!("one more was let in");
        };
        assert_eq!(answer.status(), 503);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_has_a_share_of_the_copy_port_until_its_sockets_are_closed() {
    with_database(|config, _| async move {
        let limits = Limits {
            copies_arriving_per_address: 1,
            ..Limits::default()
        };
        let timing = Timing {
            linger: Duration::from_secs(10),
            ..Timing::default()
        };
        let copy = Running::start(&config, limits, timing).await;
        let url = format!("ws://{}/v1/copy", copy.copies);
        let (mut socket, _) = connect_async(&url).await.unwrap();
        next(&mut socket).await.unwrap();
        assert!(connect_async(&url).await.is_err());
        socket.send(binary(&[0; 64])).await.unwrap();
        let let_in = timeout(Duration::from_secs(2), async {
            while connect_async(&url).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(let_in.is_err(), "the refused one is still open");
        drop(socket);
        soon("its place", async {
            while connect_async(&url).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_that_keeps_trying_is_turned_away() {
    with_database(|config, pool| async move {
        let limits = Limits {
            attempts_per_address: 3,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let mut refused = 0;
        for n in 0..12 {
            let mut request = copy.url(PHONE_PATH).into_client_request().unwrap();
            let said = format!("203.0.113.{n}").parse().unwrap();
            request.headers_mut().insert("x-forwarded-for", said);
            match connect_async(request).await {
                Ok(_) => {}
                Err(Error::Http(answer)) => {
                    assert_eq!(answer.status(), 429);
                    refused += 1;
                }
                Err(other) => panic!("{other:?}"),
            }
        }
        assert!(refused >= 6, "{refused}: what it says of itself is ignored");
        let client = pool.get().await.unwrap();
        let written = client
            .query_one("SELECT max(attempts) FROM relay_attempts", &[])
            .await
            .unwrap();
        assert_eq!(
            written.get::<_, i32>(0),
            4,
            "the rest cost Postgres nothing"
        );
        assert_eq!(copy.health().await, 200);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_breaks_the_protocol_or_goes_quiet_is_closed() {
    with_database(|config, _| async move {
        let timing = Timing {
            ping_every: Duration::from_millis(200),
            quiet_within: Duration::from_secs(3),
            ..Timing::default()
        };
        let copy = Running::start(&config, Limits::default(), timing).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let paired = computer.pair().await;
        for broken in [Message::Text("{}".into()), binary(&[0; MAX_MESSAGE + 1])] {
            let (mut phone, connection) = paired.come_back(&copy, &mut computer).await;
            phone.send(broken).await.unwrap();
            assert_eq!(why_closed(&mut phone).await, Reason::Broke);
            assert_eq!(computer.closed(connection).await, Reason::Broke);
        }

        let (mut phone, connection) = paired.come_back(&copy, &mut computer).await;
        // Closed before all of it was read, so this end may not hear why.
        let _ = phone.send(binary(&[0; 4 * MAX_MESSAGE])).await;
        assert_eq!(computer.closed(connection).await, Reason::Lost);

        let (mut phone, connection) = paired.come_back(&copy, &mut computer).await;
        let both_listen = async { tokio::join!(next(&mut phone), next(&mut computer.socket)) };
        let heard = timeout(Duration::from_secs(5), both_listen).await;
        assert!(heard.is_err(), "answering pings is enough: {heard:?}");
        assert_eq!(
            computer.closed(connection).await,
            Reason::Quiet,
            "unread pings aren't answered"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_never_says_who_it_is_is_closed() {
    with_database(|config, _| async move {
        let timing = Timing {
            answer_within: Duration::from_millis(200),
            ..Timing::default()
        };
        let copy = Running::start(&config, Limits::default(), timing).await;
        let to_a_copy = format!("ws://{}{COPY_PATH}", copy.copies);
        for url in [copy.url(COMPUTER_PATH), copy.url(PHONE_PATH), to_a_copy] {
            let (mut socket, _) = connect_async(&url).await.unwrap();
            assert_eq!(why_closed(&mut socket).await, Reason::Quiet, "{url}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_held_to_its_speed_each_way() {
    with_database(|config, _| async move {
        let limits = Limits {
            bytes_per_second: 64 * 1024,
            ..Limits::default()
        };
        let here = Running::start(&config, limits.clone(), Timing::default()).await;
        let there = Running::start(&config, limits, Timing::default()).await;
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let paired = computer.pair().await;
        let message = [1; 16 * 1024];
        for copy in [&here, &there] {
            let (mut phone, connection) = paired.come_back(copy, &mut computer).await;
            let started = Instant::now();
            for _ in 0..12 {
                computer.send(connection, &message).await;
            }
            for _ in 0..12 {
                next(&mut phone).await.unwrap();
            }
            let down = started.elapsed();
            let told = computer.told().await;
            assert!(matches!(told, Ok(ToComputer::Sent { .. })), "{told:?}");
            let started = Instant::now();
            for _ in 0..12 {
                phone.send(binary(&message)).await.unwrap();
            }
            for _ in 0..12 {
                computer.sent().await;
            }
            for took in [down, started.elapsed()] {
                assert!(took > Duration::from_millis(1800), "3 s of it in {took:?}");
            }
            phone.close(None).await.unwrap();
            computer.closed(connection).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_stops_reading_holds_up_nobody_else() {
    with_database(|config, _| async move {
        let limits = Limits {
            bytes_per_second: 64 * 1024 * 1024,
            ..Limits::default()
        };
        let timing = Timing {
            write_within: Duration::from_secs(3),
            ..Timing::default()
        };
        let write_within = timing.write_within;
        let here = Running::start(&config, limits.clone(), timing.clone()).await;
        let there = Running::start(&config, limits, timing).await;
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let (stuck, moving) = (computer.pair().await, computer.pair().await);
        for copy in [&here, &there] {
            let (_unread, stuck_at) = stuck.come_back(copy, &mut computer).await;
            let (mut phone, moving_at) = moving.come_back(&there, &mut computer).await;

            // As a computer does: no more than the relay says went.
            let message = [1; MAX_MESSAGE];
            let mut may_send = CONNECTION_WINDOW;
            let mut sent = 0;
            loop {
                for _ in 0..std::mem::take(&mut may_send) {
                    computer.send(stuck_at, &message).await;
                    sent += 1;
                }
                let said = timeout(Duration::from_millis(500), computer.told()).await;
                match said {
                    Ok(Ok(ToComputer::Sent {
                        connection,
                        messages,
                    })) => {
                        assert_eq!(connection, stuck_at);
                        may_send += messages as usize;
                    }
                    Err(_) => break,
                    other => panic!("{other:?}"),
                }
            }
            assert!(
                sent * MAX_MESSAGE < MOST_HELD,
                "{sent} messages went to a phone that reads none"
            );

            let started = Instant::now();
            computer.send(moving_at, b"to the other").await;
            assert_eq!(next(&mut phone).await.unwrap(), binary(b"to the other"));
            assert!(started.elapsed() < write_within);

            for _ in 0..=CONNECTION_WINDOW {
                computer.send(stuck_at, &message).await;
            }
            let reason = computer.closed(stuck_at).await;
            assert!(
                matches!(reason, Reason::Broke | Reason::TooSlow),
                "{reason:?}"
            );
            computer.send(moving_at, b"still there").await;
            assert_eq!(next(&mut phone).await.unwrap(), binary(b"still there"));
            phone.close(None).await.unwrap();
            computer.closed(moving_at).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_is_held_to_the_speed_of_all_its_phones() {
    with_database(|config, _| async move {
        let limits = Limits {
            bytes_per_second: 8 * 1024,
            ..Limits::default()
        };
        let copy = Running::start(&config, limits, Timing::default()).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let started = Instant::now();
        for _ in 0..16 {
            computer.send(ConnectionNo(7), &[1; MAX_MESSAGE]).await;
        }
        computer.pair().await;
        let took = started.elapsed();
        assert!(took > Duration::from_secs(2), "3.5 s of it in {took:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_stops_reading_is_closed() {
    with_database(|config, _| async move {
        let timing = Timing {
            write_within: Duration::from_millis(500),
            ..Timing::default()
        };
        let here = Running::start(&config, Limits::default(), timing.clone()).await;
        let there = Running::start(&config, Limits::default(), timing).await;
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let paired = computer.pair().await;
        for copy in [&here, &there] {
            let (_unread, connection) = paired.come_back(copy, &mut computer).await;
            let mut may_send = CONNECTION_WINDOW;
            let reason = loop {
                for _ in 0..std::mem::take(&mut may_send) {
                    computer.send(connection, &[1; MAX_MESSAGE]).await;
                }
                match computer.told().await.unwrap() {
                    ToComputer::Sent { messages, .. } => may_send += messages as usize,
                    ToComputer::Closed { reason, .. } => break reason,
                    other => panic!("{other:?}"),
                }
            };
            assert_eq!(reason, Reason::TooSlow);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_waits_for_a_closed_phone_is_sent_for_a_moment_only() {
    with_database(|config, _| async move {
        let limits = Limits {
            bytes_per_second: 8 * 1024,
            ..Limits::default()
        };
        let timing = Timing {
            write_within: Duration::from_millis(500),
            ..Timing::default()
        };
        let copy = Running::start(&config, limits, timing).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let paired = computer.pair().await;
        let (_phone, connection) = paired.come_back(&copy, &mut computer).await;
        // Half a minute of it at the phone's speed.
        for _ in 0..CONNECTION_WINDOW {
            computer.send(connection, &[1; MAX_MESSAGE]).await;
        }
        let close = FromComputer::Close {
            connection,
            reason: Reason::Ended,
        };
        say(&mut computer.socket, &close).await;
        let closed = soon("the phone to be let go", computer.closed(connection)).await;
        assert_eq!(closed, Reason::Ended);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn little_is_held_for_a_computer_that_stops_reading() {
    with_database(|config, _| async move {
        let limits = Limits {
            bytes_per_second: 64 * 1024 * 1024,
            ..Limits::default()
        };
        let here = Running::start(&config, limits.clone(), Timing::default()).await;
        let there = Running::start(&config, limits, Timing::default()).await;
        for copy in [&here, &there] {
            let mut computer = Computer::connect(&here, &Key::generate()).await;
            let paired = computer.pair().await;
            let (mut phone, _) = paired.come_back(copy, &mut computer).await;
            let MaybeTlsStream::Plain(own) = phone.get_ref() else {
                panic!("a test's sockets are plain");
            };
            SockRef::from(own).set_send_buffer_size(16 * 1024).unwrap();

            let message = binary(&[1; MAX_MESSAGE]);
            let mut sent = 0;
            while let Ok(went) =
                timeout(Duration::from_millis(500), phone.send(message.clone())).await
            {
                went.unwrap();
                sent += 1;
                assert!(
                    sent * MAX_MESSAGE < MOST_HELD,
                    "a phone sent {sent} messages to a computer that reads none"
                );
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_loses_postgres_gives_up_its_rooms_before_their_lease_ends() {
    with_database(|config, pool| async move {
        let timing = Timing {
            lease: Duration::from_secs(8),
            renew_every: Duration::from_secs(1),
            ..Timing::default()
        };
        let copy = Running::start(&config, Limits::default(), timing).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let paired = computer.pair().await;
        let (mut phone, _) = paired.come_back(&copy, &mut computer).await;
        assert_eq!(copy.health().await, 200);

        let mut client = pool.get().await.unwrap();
        let locked = client.transaction().await.unwrap();
        locked
            .batch_execute("LOCK TABLE relay_rooms IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let lost = Instant::now();
        let left = "SELECT extract(epoch FROM lease_until - clock_timestamp())::float8 \
                    FROM relay_rooms";
        let left = locked.query_one(left, &[]).await.unwrap().get(0);
        let left = Duration::from_secs_f64(left);
        let (phone_why, computer_why) =
            tokio::join!(why_closed(&mut phone), why_closed(&mut computer.socket));
        let took = lost.elapsed();
        assert!(took < left, "closed after {took:?} of the {left:?} left");
        assert_eq!(phone_why, Reason::Away);
        assert_eq!(computer_why, Reason::Unavailable);
        soon("the health to say so", async {
            while copy.health().await != 503 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        locked.rollback().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_stops_sends_everyone_to_another() {
    with_database(|config, _| async move {
        let (mut here, there) = (Running::usual(&config).await, Running::usual(&config).await);
        let key = Key::generate();
        let mut computer = Computer::connect(&here, &key).await;
        let (near, far) = (computer.pair().await, computer.pair().await);
        let (mut near_phone, _) = near.come_back(&here, &mut computer).await;
        let (mut far_phone, _) = far.come_back(&there, &mut computer).await;
        let mut elsewhere = Computer::connect(&there, &Key::generate()).await;
        let visiting = elsewhere.pair().await;
        let (mut visitor, through) = visiting.come_back(&here, &mut elsewhere).await;

        here.stop.cancel();
        let (near_why, far_why, visitor_why, computer_why) = tokio::join!(
            why_closed(&mut near_phone),
            why_closed(&mut far_phone),
            why_closed(&mut visitor),
            why_closed(&mut computer.socket),
        );
        assert_eq!(
            [near_why, far_why, visitor_why, computer_why],
            [Reason::Restarting; 4]
        );
        assert_eq!(elsewhere.closed(through).await, Reason::Restarting);
        soon("the copy to stop", here.stopped.take().unwrap())
            .await
            .unwrap();
        assert!(TcpStream::connect(here.public).await.is_err());

        assert_eq!(refused_with(&there, &near.opening()).await, Reason::Away);
        let mut computer = Computer::connect(&there, &key).await;
        visit(&there, &mut computer, &near).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_stops_whatever_is_still_open() {
    with_database(|config, _| async move {
        let timing = Timing {
            stop_within: Duration::from_millis(200),
            ..Timing::default()
        };
        let mut copy = Running::start(&config, Limits::default(), timing).await;
        let mut unfinished = TcpStream::connect(copy.public).await.unwrap();
        unfinished
            .write_all(b"GET /health HTTP/1.1\r\n")
            .await
            .unwrap();
        // The copy has taken it once it has answered one that came later.
        assert_eq!(copy.health().await, 200);
        copy.stop.cancel();
        soon("the copy to stop", copy.stopped.take().unwrap())
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_only_copy_that_was_killed_and_started_again_is_just_away() {
    with_database(|config, _| async move {
        let alone = || {
            let setup = Setup {
                secret: None,
                ..Setup::default()
            };
            Running::set_up(&config, setup)
        };
        let mut before = alone().await;
        let key = Key::generate();
        let mut computer = Computer::connect(&before, &key).await;
        let paired = computer.pair().await;
        visit(&before, &mut computer, &paired).await;
        before.kill();

        let after = alone().await;
        assert_eq!(refused_with(&after, &paired.opening()).await, Reason::Away);
        let mut computer = Computer::connect(&after, &key).await;
        visit(&after, &mut computer, &paired).await;
    })
    .await;
}

/// Stands before Postgres. Each time it is told to, it stops passing on what
/// the connections open by then carry, without closing them, as a firewall
/// does.
async fn before_postgres(to: String) -> (SocketAddr, tokio::sync::watch::Sender<u32>) {
    use tokio::io::copy_bidirectional;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let (cut, cutting) = tokio::sync::watch::channel(0);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (to, mut cutting) = (to.clone(), cutting.clone());
            let cuts = *cutting.borrow_and_update();
            tokio::spawn(async move {
                let mut postgres = TcpStream::connect(to).await.unwrap();
                let cut = async { drop(cutting.wait_for(|now| *now > cuts).await) };
                tokio::select! {
                    _ = copy_bidirectional(&mut socket, &mut postgres) => {}
                    () = cut => std::future::pending().await,
                }
            });
        }
    });
    (at, cut)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_finds_postgres_again_after_its_connections_went_silent() {
    with_database(|config, pool| async move {
        let url = config.url.clone().unwrap();
        let (user, rest) = url.rsplit_once('@').unwrap();
        let (host, name) = rest.split_once('/').unwrap();
        let (at, cut) = before_postgres(host.to_owned()).await;
        let through = PostgresConfig {
            url: Some(format!("{user}@{at}/{name}")),
            pool_size: 8,
            ..config
        };
        let timing = Timing {
            renew_every: Duration::from_secs(1),
            ..Timing::default()
        };
        let copy = Running::start(&through, Limits::default(), timing).await;
        // Opens several of the pool's connections.
        futures::future::join_all((0..20).map(|_| open_together(&copy, 1))).await;
        let _computer = Computer::connect(&copy, &Key::generate()).await;
        let client = pool.get().await.unwrap();
        let renewed = || async {
            let lease = "SELECT lease_until::text FROM relay_rooms";
            let lease = || async {
                let row = client.query_one(lease, &[]).await.unwrap();
                row.get::<_, String>(0)
            };
            let before = lease().await;
            while lease().await == before {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        soon("a renewal", renewed()).await;
        cut.send_modify(|cuts| *cuts += 1);
        soon("a renewal on a new connection", renewed()).await;
        assert_eq!(copy.health().await, 200);
        let key = Key::generate();
        let reconnected = async {
            while connect_async(copy.url(COMPUTER_PATH)).await.is_err() {}
            Computer::connect(&copy, &key).await
        };
        let mut computer = soon("a computer to connect", reconnected).await;
        let paired = computer.pair().await;
        visit(&copy, &mut computer, &paired).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_phone_hears_why_when_a_copy_stops() {
    with_database(|config, _| async move {
        let limits = Limits {
            bytes_per_second: 64 << 20,
            ..Limits::default()
        };
        for _ in 0..4 {
            let copy = Running::start(&config, limits.clone(), Timing::default()).await;
            let mut computer = Computer::connect(&copy, &Key::generate()).await;
            let mut phones = Vec::new();
            for _ in 0..4 {
                let paired = computer.pair().await;
                phones.push(paired.come_back(&copy, &mut computer).await.0);
            }
            // The computer reads nothing, so in the end every phone waits for it.
            futures::future::join_all(phones.iter_mut().map(|phone| async {
                let message = || binary(&[1; MAX_MESSAGE]);
                let quiet = Duration::from_millis(300);
                while timeout(quiet, phone.send(message())).await.is_ok() {}
            }))
            .await;
            copy.stop.cancel();
            let heard = futures::future::join_all(phones.iter_mut().map(why_closed)).await;
            assert_eq!(heard, [Reason::Restarting; 4]);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_cant_choose_what_its_computer_is_told() {
    with_database(|config, _| async move {
        let (here, there) = (Running::usual(&config).await, Running::usual(&config).await);
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let paired = computer.pair().await;
        for copy in [&here, &there] {
            let (mut phone, connection) = paired.come_back(copy, &mut computer).await;
            let saying = CloseFrame {
                code: Reason::Replaced.code().into(),
                reason: "".into(),
            };
            phone.close(Some(saying)).await.unwrap();
            assert_eq!(computer.closed(connection).await, Reason::Ended);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offer_registered_again_gets_no_second_use_and_no_more_time() {
    with_database(|config, pool| async move {
        let copy = Running::usual(&config).await;
        let mut computer = Computer::connect(&copy, &Key::generate()).await;
        let (offer, secret) = computer.offer().await;
        let who = Who::Offer(offer);
        let _pairing = come(&copy, &Opening::offer(computer.room, offer, &secret)).await;
        computer.opened(who).await;
        let again = computer.ask(offering(offer, &secret, 60)).await;
        assert_eq!(again, Err(Reason::Refused));
        say(&mut computer.socket, &FromComputer::Remove { who }).await;
        for _ in ["done", "closed"] {
            computer.told().await.unwrap();
        }
        let again = computer.ask(offering(offer, &secret, 60)).await;
        assert_eq!(again, Err(Reason::Refused), "nor by removing it");

        let client = pool.get().await.unwrap();
        let (unknown, secret) = (Uuid::new_v4(), Secret::generate());
        let who = Who::Offer(unknown);
        computer.ask(FromComputer::Remove { who }).await.unwrap();
        let after = computer.ask(offering(unknown, &secret, 60)).await;
        assert_eq!(after, Err(Reason::Refused), "nor after being removed first");

        let (offer, secret) = (Uuid::new_v4(), Secret::generate());
        computer.ask(offering(offer, &secret, 60)).await.unwrap();
        computer.ask(offering(offer, &secret, 120)).await.unwrap();
        client
            .batch_execute(
                "UPDATE relay_passes SET expires_at = expires_at - interval '60 seconds'",
            )
            .await
            .unwrap();
        let opening = Opening::offer(computer.room, offer, &secret);
        assert_eq!(
            refused_with(&copy, &opening).await,
            Reason::Refused,
            "said again, it lasts no longer"
        );
    })
    .await;
}

/// Everything the relay was given, gave and wrote down.
#[derive(Clone, Default)]
struct Tape(Arc<Mutex<Vec<u8>>>);

impl Tape {
    fn add(&self, bytes: &[u8]) {
        self.0.lock().unwrap().extend_from_slice(bytes);
    }

    fn holds(&self, bytes: &[u8]) -> bool {
        let tape = self.0.lock().unwrap();
        tape.windows(bytes.len()).any(|window| window == bytes)
    }
}

impl Write for Tape {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.add(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Sends what `from` has to send, and takes what arrives, until `done`.
async fn drive(
    link: &mut Connection,
    tape: &Tape,
    socket: &mut Socket,
    connection: Option<ConnectionNo>,
    done: impl Fn(&Event) -> bool,
) -> Event {
    loop {
        while let Some(message) = link.outgoing(Instant::now()).unwrap() {
            tape.add(&message);
            let message = match connection {
                Some(connection) => Message::Binary(connection.wrap(&message)),
                None => Message::Binary(message.into()),
            };
            socket.send(message).await.unwrap();
        }
        let message = match next(socket).await.unwrap() {
            Message::Binary(message) => message,
            Message::Text(text) => {
                tape.add(text.as_bytes());
                continue;
            }
            other => panic!("{other:?}"),
        };
        tape.add(&message);
        let message = match connection {
            Some(_) => ConnectionNo::unwrap(&message).unwrap().1,
            None => message,
        };
        match link.receive(&message, Instant::now()).unwrap() {
            Some(event) if done(&event) => return event,
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_the_relay_handles_or_keeps_says_what_was_said() {
    const ASKED: &[u8] = b"approve the deploy to example.com";
    const ANSWERED: &[u8] = b"the deploy to example.com was approved";
    let log = Tape::default();
    let writer = log.clone();
    let everything = "trace,tokio_postgres::query=trace,tungstenite::protocol=trace";
    let log_to = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_filter(without_contents(everything.parse().unwrap()));
    let _ = tracing_subscriber::registry().with(log_to).try_init();
    with_database(|config, pool| async move {
        let (here, there) = (Running::usual(&config).await, Running::usual(&config).await);
        let key = Key::generate();
        let mut computer = Computer::connect(&here, &key).await;
        let paired = computer.pair().await;
        let (phone_keys, computer_keys) =
            (LinkKeys::generate().unwrap(), LinkKeys::generate().unwrap());
        let hello = Hello {
            protocol: 1,
            features: Vec::new(),
        };
        let access = Access::Paired {
            phone: paired.phone,
        };
        let admission = Admission::Paired {
            phone: paired.phone,
            key: phone_keys.public(),
        };
        let room = computer.room;
        let mut dialed =
            Connection::dial(&room, &phone_keys, &computer_keys.public(), &access, &hello).unwrap();
        let mut answered = Connection::answer(&room, &computer_keys, &admission).unwrap();

        // The phone is on the copy its computer isn't on, so what passes
        // between the copies is these messages too.
        let (mut phone, connection) = paired.come_back(&there, &mut computer).await;
        let tape = Tape::default();
        let on_phone = async {
            drive(&mut dialed, &tape, &mut phone, None, |event| {
                matches!(event, Event::Welcomed(_))
            })
            .await;
            let head = Bytes::from_static(ASKED);
            dialed.open(Priority::Urgent, head).unwrap();
            drive(&mut dialed, &tape, &mut phone, None, |event| {
                matches!(event, Event::Data(..))
            })
            .await
        };
        let on_computer = async {
            let socket = &mut computer.socket;
            drive(&mut answered, &tape, socket, Some(connection), |event| {
                matches!(event, Event::Greeted(_))
            })
            .await;
            let ready = Welcome::Ready {
                protocol: 1,
                features: Vec::new(),
                computer: None,
                may_run: false,
                paired: None,
            };
            answered.welcome(&ready).unwrap();
            let opened = drive(&mut answered, &tape, socket, Some(connection), |event| {
                matches!(event, Event::Opened { .. })
            })
            .await;
            let Event::Opened { stream, head, .. } = opened else {
                unreachable!()
            };
            answered.send(stream, Bytes::from_static(ANSWERED)).unwrap();
            while let Some(message) = answered.outgoing(Instant::now()).unwrap() {
                tape.add(&message);
                let message = Message::Binary(connection.wrap(&message));
                socket.send(message).await.unwrap();
            }
            head
        };
        let (heard, asked) = tokio::join!(on_phone, on_computer);
        assert_eq!(asked, ASKED, "it arrived");
        assert!(matches!(heard, Event::Data(_, data) if data == ANSWERED));

        let (offer, secret) = computer.offer().await;
        let opening = Opening::offer(room, offer, &secret);
        tape.add(serde_json::to_string(&opening).unwrap().as_bytes());
        let _pairing = come(&there, &opening).await;
        computer.opened(Who::Offer(offer)).await;

        let kept = Tape::default();
        let client = pool.get().await.unwrap();
        for table in ["relay_rooms", "relay_passes", "relay_attempts"] {
            let rows = client
                .query(&format!("SELECT t::text FROM {table} t"), &[])
                .await
                .unwrap();
            assert!(!rows.is_empty(), "{table}");
            rows.iter()
                .for_each(|row| kept.add(row.get::<_, &str>(0).as_bytes()));
        }

        let said = [ASKED, ANSWERED, b"example.com was"];
        let base64 = |secret: &Secret| {
            serde_json::to_value(secret)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        };
        let hex =
            |bytes: &[u8]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
        for seen in [&tape, &kept, &log] {
            for said in said {
                assert!(!seen.holds(said));
            }
            assert!(!seen.holds(base64(&secret).as_bytes()));
            assert!(!seen.holds(secret.offer_key().as_bytes()));
            assert!(!seen.holds(hex(secret.offer_key().as_bytes()).as_bytes()));
        }
        for pass in [&paired.pass, &secret.offer_pass()] {
            let pass = base64(pass);
            assert!(!kept.holds(pass.as_bytes()) && !log.holds(pass.as_bytes()));
        }
        let id = serde_json::to_value(room).unwrap();
        assert!(log.holds(b"a computer connected"), "the log was read");
        assert!(!log.holds(id.as_str().unwrap().as_bytes()));
        assert!(!log.holds(hex(&room.0).as_bytes()));
        assert!(!log.holds(format!("{room:?}").as_bytes()));
        assert!(!log.holds(paired.phone.to_string().as_bytes()));
        assert!(kept.holds(paired.phone.to_string().as_bytes()));
        assert!(!kept.holds(b"127.0.0.1/"), "no client address is kept");
    })
    .await;
}
