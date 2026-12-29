//! A hub, two copies of the relay and a phone, all real but the relay's
//! address.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use workforce_desk::phone::VIEWS_MAX;
use workforce_desk::store::build_pool;
use workforce_desk::{Desk, NewTerminal};
use workforce_identity::types::IdentityStatus;
use workforce_phone_link::envelope::{Opening, COMPUTER_PATH, PHONE_PATH};
use workforce_phone_link::{
    Access, Connection, Event, Hello, LinkKeys, PublicKey, RoomId, Secret, Welcome,
};
use workforce_phone_relay::testing::{Running, Setup, ADDRESS};
use workforce_phone_relay::Limits;
use workforce_postgres::test_support::with_test_database;
use workforce_postgres::{PostgresConfig, PostgresPool};

use super::testing::{greeted, next_event, soon, OnLink, Way};
use super::*;
use crate::desk_phones::keys::tests::keys_of;
use crate::desk_phones::tests::{hub, Hub, COMPUTER};

mod pairing;

/// A way to an address that can be sent elsewhere or cut, saying nothing.
struct Front {
    at: SocketAddr,
    to: Arc<Mutex<Option<SocketAddr>>>,
    open: Arc<Mutex<CancellationToken>>,
    came: Arc<AtomicUsize>,
}

impl Front {
    async fn of(to: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let front = Self {
            at: listener.local_addr().unwrap(),
            to: Arc::new(Mutex::new(Some(to))),
            open: Arc::default(),
            came: Arc::default(),
        };
        let (to, open, came) = (
            Arc::clone(&front.to),
            Arc::clone(&front.open),
            Arc::clone(&front.came),
        );
        tokio::spawn(async move {
            while let Ok((mut here, _)) = listener.accept().await {
                came.fetch_add(1, Ordering::SeqCst);
                let (to, cut) = (*to.lock(), open.lock().clone());
                let Some(to) = to else { continue };
                tokio::spawn(async move {
                    let Ok(mut there) = TcpStream::connect(to).await else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut here, &mut there) => {}
                        () = cut.cancelled() => {}
                    }
                });
            }
        });
        front
    }

    /// Cuts what is open, and leads to `to` from now on.
    fn lead(&self, to: Option<SocketAddr>) {
        *self.to.lock() = to;
        std::mem::take(&mut *self.open.lock()).cancel();
    }
}

/// The relay the hub's own settings name.
fn configured() -> Configured {
    Ok(ADDRESS.parse().unwrap())
}

const QUICK: Timing = Timing {
    lease: Duration::from_secs(4),
    renew_every: Duration::from_secs(1),
    lease_margin: Duration::from_secs(1),
    look_every: Duration::from_millis(200),
};

/// [`QUICK`], but for a lease no slow machine lets run out.
const PATIENT: Timing = Timing {
    lease: Duration::from_secs(600),
    renew_every: Duration::from_secs(10),
    lease_margin: Duration::from_secs(5),
    look_every: QUICK.look_every,
};

mod hostile;

struct World {
    hub: Hub,
    relays: [Running; 2],
    /// The hub's way to the relay: to its first copy.
    front: Front,
    room: RoomId,
    computer: PublicKey,
}

async fn world(config: &PostgresConfig, dir: &Path) -> World {
    world_with(config, dir, Limits::default()).await
}

/// [`world`], whose relay has `limits`, but never too many attempts.
async fn world_with(config: &PostgresConfig, dir: &Path, limits: Limits) -> World {
    let hub = hub(build_pool(config).unwrap(), dir).await;
    let relay = || Setup {
        limits: Limits {
            attempts_per_address: 10_000,
            attempts_per_computer: 10_000,
            attempts_per_phone: 10_000,
            attempts_per_room: 10_000,
            ..limits
        },
        ..Setup::default()
    };
    let relays = [
        Running::set_up(config, relay()).await,
        Running::set_up(config, relay()).await,
    ];
    let keys = keys_of(hub.phones.state.vault.as_ref().unwrap()).await;
    World {
        front: Front::of(relays[0].public).await,
        room: keys.room().unwrap(),
        computer: keys.link.public(),
        hub,
        relays,
    }
}

impl World {
    /// What a copy of the hub whose Desk is `desk` serves phones with.
    fn phones(&self, desk: Desk) -> Arc<DeskPhones> {
        let ours = &self.hub.phones;
        Arc::new(DeskPhones {
            state: Arc::clone(&ours.state),
            desk,
            realtime: Arc::clone(&ours.realtime),
            speech: Arc::clone(&ours.speech),
            accounts: Arc::clone(&ours.accounts),
            crew: Arc::clone(&ours.crew),
            floor: ours.floor.clone(),
            computer: ours.computer.clone(),
            workspaces: Arc::clone(&ours.workspaces),
            native: Arc::clone(&ours.native),
        })
    }

    fn link(&self, desk: Desk, timing: Timing, wall: fn() -> SystemTime) -> Link {
        Link {
            phones: self.phones(desk),
            relay: ADDRESS.parse().unwrap(),
            configured: configured(),
            timing,
            wall,
            url: format!("ws://{}{COMPUTER_PATH}", self.front.at),
        }
    }

    /// Runs a copy of the hub whose Desk is `desk`, until what this gives is
    /// cancelled.
    fn copy(&self, desk: Desk, timing: Timing, wall: fn() -> SystemTime) -> CancellationToken {
        self.copy_to(self.front.at, desk, timing, wall)
    }

    /// [`World::copy`] dialing what is at `at`.
    fn copy_to(
        &self,
        at: SocketAddr,
        desk: Desk,
        timing: Timing,
        wall: fn() -> SystemTime,
    ) -> CancellationToken {
        let link = Link {
            url: format!("ws://{at}{COMPUTER_PATH}"),
            ..self.link(desk, timing, wall)
        };
        let stop = CancellationToken::new();
        tokio::spawn(link.run(stop.clone()));
        stop
    }

    fn run(&self) -> CancellationToken {
        self.copy(self.hub.phones.desk.clone(), PATIENT, SystemTime::now)
    }

    async fn pair(&self, may_run: bool) -> Handset {
        let (keys, pass) = (LinkKeys::generate().unwrap(), Secret::generate());
        Handset {
            id: self.hub.pair(&keys, pass.clone(), may_run).await,
            keys,
            pass,
            room: self.room,
            computer: self.computer,
            tape: Arc::default(),
        }
    }

    /// Waits until no copy holds the connection.
    async fn free(&self) {
        let (store, copy) = (self.hub.other.store(), Uuid::new_v4());
        soon("the connection to be given up", async {
            while !store
                .phone_link_take(copy, QUICK.lease, true)
                .await
                .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        store
            .phone_link_give_up(copy, Duration::ZERO, None)
            .await
            .unwrap();
    }

    async fn remove(&self, phone: &Handset) {
        let store = self.hub.other.store();
        assert!(store
            .phone_remove(&self.hub.person, phone.id)
            .await
            .unwrap());
    }

    /// Waits until the relay has forgotten every pass it should.
    async fn all_forgotten(&self) {
        soon("the relay to forget", async {
            while !self
                .hub
                .other
                .store()
                .phone_passes()
                .await
                .unwrap()
                .over
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    }
}

struct Handset {
    id: Uuid,
    keys: LinkKeys,
    pass: Secret,
    room: RoomId,
    computer: PublicKey,
    /// Everything the relay passed on, each way.
    tape: Tape,
}

#[derive(Debug)]
enum Turned {
    Told(Welcome),
    Closed(Reason),
}

type Tape = Arc<Mutex<Vec<u8>>>;

/// A phone's socket to the relay at `at`, opened with `opening`.
async fn dial(at: SocketAddr, opening: &Opening, tape: &Tape) -> Way {
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{at}{PHONE_PATH}"))
        .await
        .unwrap();
    let opening = serde_json::to_string(opening).unwrap();
    socket.send(Message::Text(opening.into())).await.unwrap();
    let (mut out, mut back) = socket.split();
    let (says, comes) = mpsc::channel(8);
    let (goes, mut said) = mpsc::channel::<Bytes>(8);
    let (heard, sent) = (Arc::clone(tape), Arc::clone(tape));
    tokio::spawn(async move {
        loop {
            let next = match back.next().await {
                Some(Ok(Message::Binary(message))) => {
                    heard.lock().extend_from_slice(&message);
                    Ok(message)
                }
                Some(Ok(Message::Close(frame))) => {
                    Err(frame.map_or(Reason::Ended, |frame| Reason::from_code(frame.code.into())))
                }
                Some(Ok(_)) => continue,
                Some(Err(_)) | None => Err(Reason::Lost),
            };
            let last = next.is_err();
            if says.send(next).await.is_err() || last {
                return;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(message) = said.recv().await {
            sent.lock().extend_from_slice(&message);
            if out.send(Message::Binary(message)).await.is_err() {
                return;
            }
        }
        let _ = out.close().await;
    });
    Way { comes, goes }
}

fn hello() -> Hello {
    Hello {
        protocol: 1,
        features: Vec::new(),
    }
}

impl Handset {
    /// Comes to the relay at `at`, and stays with what the computer said.
    async fn dial(&self, at: SocketAddr) -> Result<(Connection, Way, Welcome), Reason> {
        self.dial_with(at, hello()).await
    }

    /// [`Handset::dial`], saying `hello`.
    async fn dial_with(
        &self,
        at: SocketAddr,
        hello: Hello,
    ) -> Result<(Connection, Way, Welcome), Reason> {
        let opening = Opening::paired(self.room, self.id, self.pass.clone());
        let mut way = dial(at, &opening, &self.tape).await;
        let access = Access::Paired { phone: self.id };
        let mut link =
            Connection::dial(&self.room, &self.keys, &self.computer, &access, &hello).unwrap();
        let welcome = soon("the computer's answer", greeted(&mut link, &mut way)).await?;
        Ok((link, way, welcome))
    }

    async fn come(&self, relay: &Running) -> Result<OnLink, Turned> {
        match self.dial(relay.public).await {
            Ok((link, way, Welcome::Ready { .. })) => Ok(OnLink::new(link, way)),
            Ok((mut link, mut way, told)) => {
                if link.erased().is_ok() {
                    way.send_all(&mut link).await.unwrap();
                    let ended = soon("the computer to have heard", way.next()).await;
                    assert_eq!(ended, Err(Reason::Ended));
                }
                Err(Turned::Told(told))
            }
            Err(reason) => Err(Turned::Closed(reason)),
        }
    }

    /// Keeps coming until it is let in.
    async fn let_in(&self, relay: &Running) -> OnLink {
        soon("the phone to be let in", async {
            loop {
                match self.come(relay).await {
                    Ok(phone) => return phone,
                    Err(Turned::Closed(_)) => tokio::time::sleep(Duration::from_millis(100)).await,
                    Err(Turned::Told(told)) => panic!("{told:?}"),
                }
            }
        })
        .await
    }

    /// Keeps coming until `turned` says it was turned away as expected.
    async fn turned_away(&self, relay: &Running, turned: impl Fn(&Turned) -> bool) {
        soon("the phone to be turned away", async {
            while !matches!(self.come(relay).await, Err(why) if turned(&why)) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }
}

async fn answers(phone: &OnLink) {
    let answer = phone.ask("GET", "/api/desk/sessions", "").await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

type Terminal = tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>;

async fn next_in(terminal: &mut Terminal) -> Message {
    soon("the terminal", terminal.next())
        .await
        .unwrap()
        .unwrap()
}

/// What the terminal says of `kind` next.
async fn told(terminal: &mut Terminal, kind: &str) -> Value {
    loop {
        if let Message::Text(said) = next_in(terminal).await {
            let said: Value = serde_json::from_str(&said).unwrap();
            if said["type"] == kind {
                return said;
            }
        }
    }
}

async fn shown_until(terminal: &mut Terminal, last: &str) -> String {
    let mut shown = String::new();
    while !shown.contains(last) {
        if let Message::Binary(output) = next_in(terminal).await {
            shown.push_str(&String::from_utf8_lossy(&output));
        }
    }
    shown
}

async fn send(terminal: &mut Terminal, message: Message) {
    terminal.send(message).await.unwrap();
}

impl World {
    /// A new terminal of the hub's, opened on `phone`.
    async fn terminal(&self, phone: &OnLink, dir: &Path) -> Terminal {
        let new = NewTerminal {
            id: None,
            name: None,
            cwd: dir.to_string_lossy().into_owned(),
            env: Default::default(),
        };
        let id = self.hub.phones.desk.create_terminal(new).await.unwrap().id;
        phone.socket(&format!("/api/desk/terminals/{id}/pty")).await
    }
}

fn holds(tape: &[u8], said: &str) -> bool {
    tape.windows(said.len())
        .any(|passed| passed == said.as_bytes())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_asks_and_types_through_either_copy_and_the_relay_can_read_none_of_it() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(true).await;
        for relay in &world.relays {
            let on_link = phone.let_in(relay).await;
            answers(&on_link).await;
            let mut terminal = world.terminal(&on_link, dir.path()).await;
            send(&mut terminal, Message::text(r#"{"type":"claim"}"#)).await;
            send(&mut terminal, Message::Binary("echo pri''vate\n".into())).await;
            shown_until(&mut terminal, "private\r\n").await;
        }

        let look = ["SET search_path TO phone_relay"];
        let pool = PostgresPool::from_config_with_session_init(&config, &look).unwrap();
        let client = pool.get().await.unwrap();
        let mut kept = Vec::new();
        for table in ["relay_rooms", "relay_passes", "relay_attempts"] {
            let rows = client
                .query(&format!("SELECT t::text FROM {table} t"), &[])
                .await
                .unwrap();
            rows.iter()
                .for_each(|row| kept.extend_from_slice(row.get::<_, &str>(0).as_bytes()));
        }
        assert!(holds(&kept, &phone.id.to_string()), "it was looked at");
        let tape = phone.tape.lock();
        assert!(tape.len() > 1000, "it was recorded");
        for said in ["/api/desk", "HTTP/1.1", "private", "claim", "Pocket"] {
            assert!(!holds(&tape, said), "{said}");
            assert!(!holds(&kept, said), "{said}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_whose_copy_of_the_relay_was_killed_goes_to_the_other() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let mut world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(false).await;
        let mut on_link = phone.let_in(&world.relays[1]).await;
        world.front.lead(Some(world.relays[1].public));
        world.relays[0].kill();
        on_link.over().await;
        answers(&phone.let_in(&world.relays[1]).await).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_phone_is_told_until_it_heard_and_then_forgotten() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(true).await;
        let mut on_link = phone.let_in(&world.relays[0]).await;
        world.remove(&phone).await;
        assert_eq!(on_link.over().await, Reason::Ended);

        let store = world.hub.other.store();
        let cut = Front::of(world.relays[0].public).await;
        let (_link, mut way, welcome) = phone.dial(cut.at).await.unwrap();
        assert!(matches!(welcome, Welcome::Removed));
        cut.lead(None);
        assert_eq!(way.comes.recv().await, Some(Err(Reason::Lost)));
        drop(phone.dial(world.relays[1].public).await.unwrap());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            store.phone(phone.id).await.unwrap().is_some(),
            "one that left without a word may not have heard"
        );

        let told = phone.come(&world.relays[1]).await.err();
        assert!(
            matches!(told, Some(Turned::Told(Welcome::Removed))),
            "{told:?}"
        );
        soon("it to count as told", async {
            while store.phone(phone.id).await.unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        world.all_forgotten().await;
        let after = phone.come(&world.relays[0]).await.err();
        assert!(
            matches!(after, Some(Turned::Closed(Reason::Refused))),
            "{after:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_phones_of_an_erased_person_go_with_them() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(true).await;
        let mut on_link = phone.let_in(&world.relays[0]).await;
        let store = world.hub.other.store();
        store.phones_forget(&world.hub.person).await.unwrap();
        on_link.over().await;
        world.all_forgotten().await;
        let after = phone.come(&world.relays[0]).await.err();
        assert!(
            matches!(after, Some(Turned::Closed(Reason::Refused))),
            "{after:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_persons_phone_is_refused_until_they_are_back() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(true).await;
        let mut on_link = phone.let_in(&world.relays[0]).await;
        let people = world.hub.phones.state.identity_store.as_ref().unwrap();
        let stands = |status| {
            let mut person = people
                .get_by_id(world.hub.person.parse().unwrap())
                .unwrap()
                .unwrap();
            person.status = status;
            people.update(&person).unwrap();
        };
        stands(IdentityStatus::Suspended);
        assert_eq!(on_link.over().await, Reason::Refused);
        let refused = phone.come(&world.relays[0]).await.err();
        assert!(
            matches!(refused, Some(Turned::Closed(Reason::Refused))),
            "{refused:?}"
        );
        stands(IdentityStatus::Active);
        answers(&phone.let_in(&world.relays[0]).await).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_types_no_more_in_an_open_terminal_once_it_may_not_run() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(true).await;
        let on_link = phone.let_in(&world.relays[0]).await;
        let mut terminal = world.terminal(&on_link, dir.path()).await;
        let switched = async |on| {
            let store = world.hub.other.store();
            store
                .phone_change(&world.hub.person, phone.id, None, Some(on))
                .await
                .unwrap()
                .unwrap();
        };
        let claim = || Message::text(r#"{"type":"claim"}"#);
        assert_eq!(told(&mut terminal, "readOnly").await["readOnly"], false);
        send(&mut terminal, claim()).await;
        send(&mut terminal, Message::Binary("echo in''time\n".into())).await;
        shown_until(&mut terminal, "intime\r\n").await;

        switched(false).await;
        assert_eq!(told(&mut terminal, "readOnly").await["readOnly"], true);
        send(&mut terminal, claim()).await;
        send(&mut terminal, Message::Binary("echo too''late\n".into())).await;
        let start = json!({ "engine": "claude", "name": "s", "cwd": dir.path() });
        let started = on_link
            .ask("POST", "/api/desk/sessions", &start.to_string())
            .await;
        assert!(started.starts_with("HTTP/1.1 403"), "{started}");

        switched(true).await;
        assert_eq!(told(&mut terminal, "readOnly").await["readOnly"], false);
        send(&mut terminal, claim()).await;
        send(&mut terminal, Message::Binary("echo once''more\n".into())).await;
        let shown = shown_until(&mut terminal, "oncemore\r\n").await;
        assert!(!shown.contains("late"), "{shown}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_person_connects_so_many_phones_at_once() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let relay = &world.relays[0];
        let mut here = Vec::new();
        for _ in 0..4 {
            let phone = world.pair(false).await;
            here.push((phone.let_in(relay).await, phone));
        }
        let fifth = world.pair(false).await;
        fifth
            .turned_away(relay, |why| matches!(why, Turned::Closed(Reason::Full)))
            .await;
        let (left, _) = here.remove(0);
        drop(left);
        answers(&fifth.let_in(relay).await).await;
        answers(&here[0].0).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_the_hub_that_stops_leaves_the_phones_to_another_at_once() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let first = world.copy(world.hub.phones.desk.clone(), PATIENT, SystemTime::now);
        let phone = world.pair(false).await;
        let mut on_link = phone.let_in(&world.relays[0]).await;
        let _second = world.copy(world.hub.other.clone(), PATIENT, SystemTime::now);
        tokio::time::sleep(Duration::from_secs(1)).await;
        answers(&on_link).await;
        assert_eq!(world.front.came.load(Ordering::SeqCst), 1, "one dials");

        first.cancel();
        on_link.over().await;
        answers(&phone.let_in(&world.relays[0]).await).await;
    })
    .await;
}

/// A Desk whose way to Postgres can be cut.
async fn losing(config: PostgresConfig, dir: &Path) -> (Desk, Front) {
    let url = config.url.clone().unwrap();
    let (before, after) = url.rsplit_once('@').unwrap();
    let (postgres, database) = after.split_once('/').unwrap();
    let postgres = tokio::net::lookup_host(postgres)
        .await
        .unwrap()
        .next()
        .unwrap();
    let way = Front::of(postgres).await;
    let through = PostgresConfig {
        url: Some(format!("{before}@{}/{database}", way.at)),
        ..config
    };
    let apart = dir.join("apart");
    std::fs::create_dir_all(&apart).unwrap();
    let desk = crate::desk_crew::tests::desk(build_pool(&through).unwrap(), &apart).await;
    (desk, way)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_comes_while_postgres_cant_be_read_is_told_to_try_again() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let (losing, way) = losing(config, dir.path()).await;
        let _run = world.copy(losing, PATIENT, SystemTime::now);
        let phone = world.pair(false).await;
        drop(phone.let_in(&world.relays[0]).await);
        way.lead(None);
        let turned = phone.come(&world.relays[0]).await.err();
        assert!(
            matches!(turned, Some(Turned::Closed(Reason::Unavailable))),
            "{turned:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_of_another_version_is_told_which_end_is_old() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(false).await;
        drop(phone.let_in(&world.relays[0]).await);
        let at = world.relays[0].public;
        for (protocol, phones) in [(0, true), (2, false)] {
            let says = Hello {
                protocol,
                ..hello()
            };
            let (_link, mut way, welcome) = phone.dial_with(at, says).await.unwrap();
            let told = match welcome {
                Welcome::UpdatePhone => true,
                Welcome::UpdateComputer => false,
                other => panic!("{other:?}"),
            };
            assert_eq!(told, phones);
            assert_eq!(soon("the end", way.next()).await, Err(Reason::Ended));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phones_sockets_take_only_small_messages() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(false).await;
        let on_link = phone.let_in(&world.relays[0]).await;
        for mut socket in [
            on_link.socket("/api/desk/events").await,
            on_link.socket("/ws/desk").await,
            world.terminal(&on_link, dir.path()).await,
        ] {
            send(&mut socket, Message::Binary(vec![b' '; 64 * 1024].into())).await;
            send(&mut socket, Message::Ping("still here".into())).await;
            soon("an answer", async {
                while !matches!(socket.next().await.unwrap().unwrap(), Message::Pong(_)) {}
            })
            .await;
            let _ = socket
                .send(Message::Binary(vec![b' '; 64 * 1024 + 1].into()))
                .await;
            soon("the socket to end", async {
                while matches!(socket.next().await, Some(Ok(_))) {}
            })
            .await;
        }
        answers(&on_link).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_has_so_many_views_open_at_once() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(false).await;
        let on_link = phone.let_in(&world.relays[0]).await;
        let mut views = vec![on_link.socket("/api/desk/events").await];
        while views.len() < VIEWS_MAX {
            views.push(world.terminal(&on_link, dir.path()).await);
        }
        let one_more = async || {
            let stream = on_link.open(Bytes::new()).await;
            tokio_tungstenite::client_async("ws://phone/api/desk/events", stream).await
        };
        match one_more().await {
            Err(tokio_tungstenite::tungstenite::Error::Http(answer)) => {
                assert_eq!(answer.status().as_u16(), 429);
            }
            other => panic!("{other:?}"),
        }
        drop(views.pop());
        soon("a view that closed to leave room", async {
            while one_more().await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        answers(&on_link).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_that_shuts_down_waits_until_its_connection_is_given_up() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let run = world.copy(world.hub.phones.desk.clone(), PATIENT, SystemTime::now);
        let phone = world.pair(false).await;
        let _on_link = phone.let_in(&world.relays[0]).await;
        assert!(crate::shutdown::settling() > 0);
        run.cancel();
        assert!(crate::shutdown::settled(Duration::from_secs(30)).await);
        let (store, next) = (world.hub.other.store(), Uuid::new_v4());
        assert!(store
            .phone_link_take(next, QUICK.lease, false)
            .await
            .unwrap());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_the_hub_that_loses_postgres_gives_way_to_another() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let (losing, way) = losing(config, dir.path()).await;

        let _first = world.copy(losing, QUICK, SystemTime::now);
        let phone = world.pair(false).await;
        let mut on_link = phone.let_in(&world.relays[0]).await;
        let _second = world.copy(world.hub.other.clone(), QUICK, SystemTime::now);
        way.lead(None);
        on_link.over().await;
        answers(&phone.let_in(&world.relays[0]).await).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_that_slept_connects_anew() {
    static SLEPT: AtomicU64 = AtomicU64::new(0);
    fn wall() -> SystemTime {
        SystemTime::now() + Duration::from_secs(SLEPT.load(Ordering::SeqCst))
    }
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.copy(world.hub.phones.desk.clone(), PATIENT, wall);
        let phone = world.pair(false).await;
        let mut on_link = phone.let_in(&world.relays[0]).await;
        SLEPT.store(60, Ordering::SeqCst);
        on_link.over().await;
        answers(&phone.let_in(&world.relays[0]).await).await;
        assert!(world.front.came.load(Ordering::SeqCst) >= 2);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_dials_only_a_relay_that_is_set_and_only_once_a_phone_is_paired() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let run = world.run();
        tokio::time::sleep(5 * QUICK.look_every).await;
        assert_eq!(world.front.came.load(Ordering::SeqCst), 0);
        let phone = world.pair(false).await;
        answers(&phone.let_in(&world.relays[0]).await).await;
        run.cancel();
        world.free().await;

        let dialed = world.front.came.load(Ordering::SeqCst);
        for relay in [None, Some(format!("http://{}", world.front.at))] {
            let phones = Arc::clone(&world.hub.phones);
            start(phones, relay_of(&relays(relay)), CancellationToken::new());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(world.front.came.load(Ordering::SeqCst), dialed);
    })
    .await;
}

/// The settings of a hub whose relay is `relay`.
fn relays(relay: Option<String>) -> DeskPhonesConfig {
    DeskPhonesConfig {
        relay,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_told_which_computer_it_reached_and_whether_it_may_run_things() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let phone = world.pair(false).await;
        // From here on the relay knows its pass, as it does a real phone's.
        drop(phone.let_in(&world.relays[0]).await);
        let store = world.hub.other.store();
        for may in [false, true] {
            let changed = store.phone_change(&world.hub.person, phone.id, None, Some(may));
            changed.await.unwrap().unwrap();
            let (_, _, welcome) = phone.dial(world.relays[0].public).await.unwrap();
            let Welcome::Ready {
                computer, may_run, ..
            } = welcome
            else {
                panic!("{welcome:?}");
            };
            assert_eq!((computer.as_deref(), may_run), (Some(COMPUTER), may));
        }
        assert!(!holds(&phone.tape.lock(), COMPUTER));
    })
    .await;
}

#[test]
fn a_relay_that_cant_be_one_is_told_from_none() {
    let why = |relay: Option<&str>| relay_of(&relays(relay.map(str::to_string))).err();
    assert_eq!(why(None), Some(NoRelay::Unset));
    assert_eq!(why(Some("relay.example.com")), Some(NoRelay::Malformed));
    assert_eq!(why(Some("https://relay.example.com")), None);
}

#[test]
fn a_reason_to_wait_longer_is_waited_for() {
    let quick = |over| wait(&QUICK, over, 1);
    assert_eq!(quick(Over::Slept), Duration::ZERO);
    assert_eq!(quick(Over::Elsewhere), QUICK.look_every);
    assert!(quick(Over::Closed(Reason::Lost)) < Duration::from_secs(2));
    assert!(quick(Over::Closed(Reason::Replaced)) >= Duration::from_secs(60));
    assert!(quick(Over::Closed(Reason::Unused)) >= Duration::from_secs(300));
    assert!(quick(Over::Closed(Reason::TooManyNew)) >= Duration::from_secs(1800));
}

#[test]
fn only_connections_that_failed_make_the_next_wait_longer() {
    let short = Duration::from_secs(1);
    let lost = Over::Closed(Reason::Lost);
    assert_eq!(in_a_row(3, lost, short), 4);
    assert_eq!(in_a_row(3, lost, STEADY), 1);
    assert_eq!(in_a_row(3, Over::Slept, short), 3);
    assert_eq!(in_a_row(3, Over::Elsewhere, short), 0);
}
