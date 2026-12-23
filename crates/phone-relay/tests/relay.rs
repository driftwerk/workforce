//! Copies of the relay against a real Postgres, with computers and phones on
//! real sockets.

use std::future::Future;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Serialize;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_phone_link::envelope::{
    challenge_message, ConnectionNo, FromComputer, Opening, PassHash, Reason, RelayAddress,
    RelayKey, RelaySignature, ToComputer, COMPUTER_PATH, CONNECTION_WINDOW, PHONE_PATH,
};
use workforce_phone_link::{
    Access, Admission, Connection, Event, Hello, LinkKeys, Priority, RoomId, Secret, Welcome, Who,
    LINK_VERSION, MAX_MESSAGE,
};
use workforce_phone_relay::{
    run, without_contents, Copy, Limits, Settings, Store, Timing, TrustedProxies,
};
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::{PostgresConfig, PostgresPool};

const ADDRESS: &str = "https://relay.example.com";
const SECRET: &str = "a key that only the copies of one relay share";
/// Longer than anything here takes unless it is broken.
const SOON: Duration = Duration::from_secs(20);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn soon<T>(what: &str, answer: impl Future<Output = T>) -> T {
    timeout(SOON, answer)
        .await
        .unwrap_or_else(|_| panic!("waited too long for {what}"))
}

async fn with_database<F, Fut>(test: F)
where
    F: FnOnce(PostgresConfig, PostgresPool) -> Fut,
    Fut: Future<Output = ()>,
{
    let config = Arc::new(OnceLock::new());
    let given = Arc::clone(&config);
    with_test_pool(
        move |config| {
            given.set(config.clone()).unwrap();
            PostgresPool::from_config_with_session_init(config, &["SET search_path TO phone_relay"])
        },
        |pool| async move { test(config.get().unwrap().clone(), pool).await },
    )
    .await;
}

/// A copy of the relay on a runtime and a pool of its own, so it can be killed
/// as a process is: at once, saying nothing.
struct Running {
    public: SocketAddr,
    stop: CancellationToken,
    stopped: Option<tokio::sync::oneshot::Receiver<()>>,
    runtime: Option<Runtime>,
}

impl Running {
    async fn start(config: &PostgresConfig, limits: Limits, timing: Timing) -> Self {
        Self::start_as(config, limits, timing, true).await
    }

    async fn start_as(
        config: &PostgresConfig,
        limits: Limits,
        timing: Timing,
        with_others: bool,
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let stop = CancellationToken::new();
        let (config, stopping) = (config.clone(), stop.clone());
        let (listening, listens) = tokio::sync::oneshot::channel();
        let (done, stopped) = tokio::sync::oneshot::channel();
        runtime.spawn(async move {
            let store = Store::open(&config).await.unwrap();
            let public = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let copies = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let settings = Settings {
                address: ADDRESS.parse().unwrap(),
                proxies: TrustedProxies::default(),
                copy: with_others
                    .then(|| Copy::new(copies.local_addr().unwrap().to_string(), SECRET).unwrap()),
                limits,
                timing,
            };
            listening.send(public.local_addr().unwrap()).unwrap();
            run(
                settings,
                store,
                public,
                with_others.then_some(copies),
                stopping,
            )
            .await
            .unwrap();
            let _ = done.send(());
        });
        Self {
            public: soon("a copy to start", listens).await.unwrap(),
            stop,
            stopped: Some(stopped),
            runtime: Some(runtime),
        }
    }

    async fn usual(config: &PostgresConfig) -> Self {
        Self::start(config, Limits::default(), Timing::default()).await
    }

    fn url(&self, path: &str) -> String {
        format!("ws://{}{path}", self.public)
    }

    fn kill(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }

    async fn health(&self) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut socket = TcpStream::connect(self.public).await.unwrap();
        socket
            .write_all(b"GET /health HTTP/1.1\r\nhost: relay\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        answer.split(' ').nth(1).unwrap().parse().unwrap()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn say(socket: &mut Socket, message: &impl Serialize) {
    let text = serde_json::to_string(message).unwrap();
    socket.send(Message::Text(text.into())).await.unwrap();
}

/// The next text or binary message, or why the socket was closed.
async fn next(socket: &mut Socket) -> Result<Message, Reason> {
    loop {
        match soon("a message", socket.next()).await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => {
                return Err(
                    frame.map_or(Reason::Ended, |frame| Reason::from_code(frame.code.into()))
                )
            }
            Some(Ok(message)) => return Ok(message),
            Some(Err(_)) | None => return Err(Reason::Lost),
        }
    }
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

struct Computer {
    socket: Socket,
    room: RoomId,
    passes: Vec<Who>,
}

impl Computer {
    async fn connect(copy: &Running, key: &Key) -> Self {
        let mut computer = Self {
            socket: key.prove(copy, ADDRESS).await,
            room: key.room(),
            passes: Vec::new(),
        };
        match computer.told().await {
            Ok(ToComputer::Ready { passes }) => computer.passes = passes,
            other => panic!("{other:?}"),
        }
        computer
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
            who: paired.who(),
            pass: PassHash::of_phone(&paired.pass),
        })
        .await
        .unwrap();
        paired
    }

    async fn offer(&mut self) -> (Uuid, Secret) {
        let (offer, secret) = (Uuid::new_v4(), Secret::generate());
        self.ask(FromComputer::Register {
            who: Who::Offer(offer),
            pass: PassHash::of_offer(&secret),
        })
        .await
        .unwrap();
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
        let again = FromComputer::Register { who, pass };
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
        next(&mut socket).await.unwrap();
        let forged = FromComputer::Prove {
            key: RelayKey(key.public()),
            signature: RelaySignature([1; 64]),
        };
        say(&mut socket, &forged).await;
        assert_eq!(why_closed(&mut socket).await, Reason::Refused);

        let (mut socket, _) = connect_async(copy.url(COMPUTER_PATH)).await.unwrap();
        next(&mut socket).await.unwrap();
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
            offer_lasts: Duration::from_secs(4),
            ..Timing::default()
        };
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
        tokio::time::sleep(Duration::from_secs(5)).await;
        let late = Opening::offer(computer.room, offer, &secret);
        assert_eq!(refused_with(&here, &late).await, Reason::Refused);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn phones_and_attempts_are_limited_on_all_copies_together() {
    with_database(|config, _| async move {
        let limits = Limits {
            phones: 2,
            attempts_per_room: 4,
            ..Limits::default()
        };
        let here = Running::start(&config, limits.clone(), Timing::default()).await;
        let there = Running::start(&config, limits, Timing::default()).await;
        // Attempts are counted by the minute: begin with one's worth of room.
        let into = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            % 60;
        if into > 30 {
            tokio::time::sleep(Duration::from_secs(61 - into)).await;
        }
        let mut computer = Computer::connect(&here, &Key::generate()).await;
        let phones = [
            computer.pair().await,
            computer.pair().await,
            computer.pair().await,
        ];
        for _ in 0..6 {
            let guess = Opening::paired(computer.room, phones[0].phone, Secret::generate());
            assert_eq!(refused_with(&there, &guess).await, Reason::Refused);
        }
        let (_first, _) = phones[0].come_back(&here, &mut computer).await;
        let (_second, _) = phones[1].come_back(&there, &mut computer).await;
        assert_eq!(
            refused_with(&there, &phones[2].opening()).await,
            Reason::Full
        );
        assert_eq!(
            refused_with(&here, &phones[2].opening()).await,
            Reason::Full
        );
        for copy in [&here, &there] {
            assert_eq!(
                refused_with(copy, &phones[0].opening()).await,
                Reason::TooMany,
                "strangers' attempts weren't counted, and these were"
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_that_keeps_trying_is_turned_away() {
    with_database(|config, _| async move {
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
                sent < 4096,
                "{sent} messages went to a phone that reads none"
            );

            let started = Instant::now();
            computer.send(moving_at, b"to the other").await;
            assert_eq!(next(&mut phone).await.unwrap(), binary(b"to the other"));
            assert!(started.elapsed() < Duration::from_secs(1));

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
        assert_eq!(why_closed(&mut phone).await, Reason::Away);
        assert!(
            lost.elapsed() < Duration::from_secs(14),
            "{:?}",
            lost.elapsed()
        );
        assert_eq!(why_closed(&mut computer.socket).await, Reason::Unavailable);
        assert_eq!(copy.health().await, 503);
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
async fn an_only_copy_that_was_killed_and_started_again_is_just_away() {
    with_database(|config, _| async move {
        let alone = || Running::start_as(&config, Limits::default(), Timing::default(), false);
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
    let _ = tracing_subscriber::fmt()
        .with_env_filter(without_contents("trace".parse().unwrap()).unwrap())
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .try_init();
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
