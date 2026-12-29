//! `/ws`, `/ws/agent` and `/ws/desk` alongside the device that signed them in.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;
use workforce_hub::agent_registry::AgentRegistry;
use workforce_identity::sqlite::SqliteIdentityStore;
use workforce_identity::store::IdentityStore;
use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};
use workforce_pairing::{
    ApprovedDevice, DevicePairingService, LetIn, PairingConfig, PairingStore, SqlitePairingStore,
};

use crate::support::{agent_service, serve, token_for, GatewayParts};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How soon a socket and its device agree with nothing said on it, with
/// room for a slow machine.
const SOON: Duration = Duration::from_secs(25);

/// Where a hub keeps its devices and people.
struct Stores {
    devices: Arc<dyn PairingStore>,
    people: Arc<dyn IdentityStore>,
}

fn sqlite() -> Stores {
    Stores {
        devices: Arc::new(SqlitePairingStore::in_memory().unwrap()),
        people: Arc::new(SqliteIdentityStore::in_memory().unwrap()),
    }
}

/// A hub with two people, each with a device: Sam's `mac`, and Robin's
/// `laptop`. Each device's token is its name.
struct Hub {
    addr: SocketAddr,
    sam: Identity,
    /// Written as another copy of the hub writes them: past this one.
    stores: Stores,
    _data: tempfile::TempDir,
}

fn hash(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex().to_string()
}

fn device(id: &str, token: &str) -> ApprovedDevice {
    ApprovedDevice {
        id: id.to_string(),
        device_name: id.to_string(),
        client_id: None,
        scopes: workforce_hub::jwt::device_scopes(),
        token_hash: hash(token),
        created_at: chrono::Utc::now(),
        last_used: None,
        revoked: false,
        expires_at: None,
        let_in: None,
    }
}

async fn hub(stores: Stores) -> Hub {
    let data = tempfile::tempdir().unwrap();
    let service = agent_service(data.path()).await;
    let [sam, _robin] = [("Sam", "mac"), ("Robin", "laptop")].map(|(name, id)| {
        let person = Identity::new(name, IdentityRole::Member)
            .with_linked_id(format!("desktop_device:{id}"), id);
        stores.people.create(&person).unwrap();
        stores.devices.register_device(&device(id, id)).unwrap();
        person
    });
    let state = GatewayParts {
        device_pairing: Some(Arc::new(DevicePairingService::new(
            Arc::clone(&stores.devices),
            PairingConfig {
                device_pairing_enabled: true,
                ..Default::default()
            },
        ))),
        ..GatewayParts::new(
            AgentRegistry::from_parts(
                [("scout".to_string(), service)].into_iter().collect(),
                "scout".into(),
            ),
            Arc::clone(&stores.people),
            data.path().join("skills"),
        )
    }
    .state();
    Hub {
        addr: serve(state).await,
        sam,
        stores,
        _data: data,
    }
}

impl Hub {
    async fn open(&self, path: &str, token: &str) -> Socket {
        let url = format!("ws://{}{path}?token={token}", self.addr);
        tokio_tungstenite::connect_async(url).await.unwrap().0
    }

    async fn chat(&self, token: &str) -> Socket {
        let mut socket = self.open("/ws", token).await;
        assert_eq!(heard(&mut socket).await.unwrap()["type"], "connected");
        socket
    }

    async fn node(&self, token: &str) -> Socket {
        let mut socket = self.open("/ws/agent", token).await;
        let hello = json!({
            "type": "local_agent_hello",
            "agent_node_id": token,
            "name": token,
            "capabilities": ["shell"],
            "tools": [],
        });
        socket
            .send(Message::Text(hello.to_string().into()))
            .await
            .unwrap();
        heard(&mut socket).await.expect("an answer to the hello");
        socket
    }

    async fn desk(&self, token: &str) -> Socket {
        let mut socket = self.open("/ws/desk", token).await;
        assert_eq!(heard(&mut socket).await.unwrap()["type"], "hello");
        socket
    }
}

/// Whether a Desk's link answers its ping, or is over.
async fn answers_a_ping(socket: &mut Socket) -> bool {
    let ping = Message::Text(r#"{"type":"ping"}"#.into());
    let _ = socket.send(ping).await;
    heard(socket)
        .await
        .is_some_and(|said| said["type"] == "pong")
}

/// The next message, none once the connection is over.
async fn heard(socket: &mut Socket) -> Option<Value> {
    let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("a frame or the end in time")?
        .ok()?;
    match frame {
        Message::Text(text) => serde_json::from_str(&text).ok(),
        _ => None,
    }
}

/// Whether a message sent now is answered. Answers to other connections
/// reach every one, so those are read first.
async fn answers(socket: &mut Socket) -> bool {
    while let Ok(Some(Ok(_))) =
        tokio::time::timeout(Duration::from_millis(200), socket.next()).await
    {}
    let ping = Message::Text(r#"{"type":"ping"}"#.into());
    socket.send(ping).await.is_ok() && heard(socket).await.is_some()
}

/// Reads `socket` until it is over.
async fn over(socket: &mut Socket) {
    while let Some(Ok(frame)) = socket.next().await {
        if matches!(frame, Message::Close(_)) {
            return;
        }
    }
}

/// What may become of a device, or its person, while its sockets are open.
#[derive(Clone, Copy, Debug)]
enum Change {
    Gone,
    Old,
    Moved,
    Again,
    Renewed,
    Away,
}

/// Those that leave its person's other connections as they are.
const OF_THE_DEVICE: [Change; 5] = [
    Change::Gone,
    Change::Old,
    Change::Moved,
    Change::Again,
    Change::Renewed,
];

impl Hub {
    fn renew(&self, device: &str, token: &str) {
        let renewed = self
            .stores
            .devices
            .rotate_device_token(device, &hash(token), None);
        renewed.unwrap();
    }

    /// `change` for the mac. The laptop's token is renewed, which its
    /// connections outlast.
    fn change_mac(&self, change: Change) {
        let Stores { devices, people } = &self.stores;
        self.renew("laptop", "laptop-2");
        match change {
            Change::Gone => devices.revoke_device("mac").unwrap(),
            Change::Old => {
                let past = chrono::Utc::now() - chrono::Duration::minutes(1);
                devices
                    .rotate_device_token("mac", &hash("mac"), Some(past))
                    .unwrap();
            }
            Change::Moved => {
                let link = "desktop_device:mac";
                let unlink = |links: &mut HashMap<_, _>| {
                    links.remove(link);
                };
                assert!(people.change_links(self.sam.id, &unlink).unwrap());
                let other = Identity::new("Alex", IdentityRole::Member).with_linked_id(link, "mac");
                people.create(&other).unwrap();
            }
            Change::Again => {
                devices.revoke_device("mac").unwrap();
                devices.register_device(&device("mac", "mac-2")).unwrap();
            }
            Change::Renewed => {
                self.renew("mac", "mac-2");
                self.renew("mac", "mac-3");
            }
            Change::Away => {
                let away = Identity {
                    status: IdentityStatus::Suspended,
                    ..self.sam.clone()
                };
                people.update(&away).unwrap();
            }
        }
    }
}

async fn a_chat_that_is_used(change: Change) {
    let hub = hub(sqlite()).await;
    let mut mac = hub.chat("mac").await;
    let mut laptop = hub.chat("laptop").await;
    let mut signed_in = hub.chat(&token_for(&hub.sam)).await;
    for each in [&mut mac, &mut laptop, &mut signed_in] {
        assert!(answers(each).await);
    }

    hub.change_mac(change);

    assert!(!answers(&mut mac).await);
    assert!(answers(&mut laptop).await);
    assert!(answers(&mut signed_in).await);
}

async fn a_node_that_is_used(change: Change) {
    let hub = hub(sqlite()).await;
    let mut mac = hub.node("mac").await;
    hub.change_mac(change);
    // Within the time a quiet one takes at the least.
    let soon = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let pong = Message::Text(r#"{"type":"pong"}"#.into());
            let _ = mac.send(pong).await;
            let next = tokio::time::timeout(Duration::from_millis(200), mac.next()).await;
            if matches!(next, Ok(None | Some(Err(_) | Ok(Message::Close(_))))) {
                return;
            }
        }
    });
    assert!(soon.await.is_ok());
}

async fn quiet_sockets(stores: Stores, change: Change) {
    let hub = hub(stores).await;
    let open = |device: &'static str| {
        let hub = &hub;
        async move { tokio::join!(hub.chat(device), hub.node(device), hub.desk(device)) }
    };
    let (mut chat, mut node, mut desk) = open("mac").await;
    let (mut other_chat, mut other_node, mut other_desk) = open("laptop").await;

    hub.change_mac(change);

    let all = async { tokio::join!(over(&mut chat), over(&mut node), over(&mut desk)) };
    let others = async {
        tokio::select! {
            () = over(&mut other_chat) => "the chat",
            () = over(&mut other_node) => "the node",
            () = over(&mut other_desk) => "the Desk",
        }
    };
    tokio::select! {
        ended = tokio::time::timeout(SOON, all) => assert!(ended.is_ok(), "in time"),
        which = others => panic!("{which} of the other device is still wanted"),
    }
}

/// `case` for each of `changes`, side by side.
async fn for_each<F: Future<Output = ()> + Send + 'static>(
    changes: impl IntoIterator<Item = Change>,
    case: fn(Change) -> F,
) {
    let running: Vec<_> = changes
        .into_iter()
        .map(|change| (change, tokio::spawn(case(change))))
        .collect();
    let mut failed = Vec::new();
    for (change, ran) in running {
        if ran.await.is_err() {
            failed.push(change);
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn chats_that_are_used() {
    for_each(OF_THE_DEVICE, a_chat_that_is_used).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_are_used() {
    for_each([Change::Gone, Change::Away], a_node_that_is_used).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sockets_that_are_quiet() {
    let changes = OF_THE_DEVICE.into_iter().chain([Change::Away]);
    for_each(changes, |change| quiet_sockets(sqlite(), change)).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn sockets_that_are_quiet_on_postgres() {
    use workforce_identity::postgres::PostgresIdentityStore;
    use workforce_pairing::postgres::PostgresPairingStore;

    let on_postgres = |change| {
        workforce_postgres::test_support::with_test_database(move |config| async move {
            let stores = Stores {
                devices: PostgresPairingStore::new(&config).await.unwrap(),
                people: PostgresIdentityStore::new(&config).await.unwrap(),
            };
            quiet_sockets(stores, change).await;
        })
    };
    tokio::join!(on_postgres(Change::Again), on_postgres(Change::Away));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_desk_that_pings() {
    let hub = hub(sqlite()).await;
    let mut mac = hub.desk("mac").await;
    let last_used = || {
        let mac = hub.stores.devices.get_device_by_id("mac").unwrap();
        mac.unwrap().last_used
    };
    let at_first = last_used();
    assert!(answers_a_ping(&mut mac).await);
    assert!(last_used() > at_first);

    let (begin, begun) = std::sync::mpsc::channel();
    let (end, ended) = std::sync::mpsc::channel::<()>();
    let (people, sam) = (Arc::clone(&hub.stores.people), hub.sam.id);
    let busy = std::thread::spawn(move || {
        people.change_links(sam, &|_| {
            begin.send(()).unwrap();
            let _ = ended.recv();
        })
    });
    begun.recv().unwrap();
    assert!(answers_a_ping(&mut mac).await);
    drop(end);
    assert!(busy.join().unwrap().unwrap());

    hub.stores.devices.revoke_device("mac").unwrap();
    let ends = async { while answers_a_ping(&mut mac).await {} };
    assert!(tokio::time::timeout(SOON, ends).await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_and_the_computer_that_let_it_in() {
    let hub = hub(sqlite()).await;
    let Stores { devices, people } = &hub.stores;
    let phone = ApprovedDevice {
        let_in: Some(LetIn {
            by: "mac".into(),
            key: "k".into(),
        }),
        ..device("phone", "phone")
    };
    devices.register_device(&phone).unwrap();
    let link = |links: &mut HashMap<_, _>| {
        links.insert("ios_device:phone".to_string(), "phone".to_string());
    };
    assert!(people.change_links(hub.sam.id, &link).unwrap());
    let (mut used, mut quiet) = (hub.chat("phone").await, hub.chat("phone").await);
    let mut other = hub.chat("laptop").await;
    assert!(answers(&mut used).await);

    devices.revoke_device("mac").unwrap();

    assert!(!answers(&mut used).await);
    assert!(tokio::time::timeout(SOON, over(&mut quiet)).await.is_ok());
    assert!(answers(&mut other).await);
}
