//! `/ws` and `/ws/agent` alongside the device that signed them in.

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
use workforce_identity::types::{Identity, IdentityRole};
use workforce_pairing::{
    ApprovedDevice, DevicePairingService, PairingConfig, PairingStore, SqlitePairingStore,
};

use crate::support::{agent_service, serve, token_for, GatewayParts};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How soon a socket and its device agree with nothing said on it, with
/// room for a slow machine.
const SOON: Duration = Duration::from_secs(25);

/// A hub whose one person has the devices `mac` and `laptop`, each its own
/// token.
struct Hub {
    addr: SocketAddr,
    person: Identity,
    people: Arc<SqliteIdentityStore>,
    /// Written as another copy of the hub writes it: past this one's service.
    devices: Arc<SqlitePairingStore>,
    _data: tempfile::TempDir,
}

async fn hub() -> Hub {
    let data = tempfile::tempdir().unwrap();
    let service = agent_service(data.path()).await;
    let identities = Arc::new(SqliteIdentityStore::in_memory().unwrap());
    let person = Identity::new("Sam", IdentityRole::Member)
        .with_linked_id("desktop_device:mac", "mac")
        .with_linked_id("desktop_device:laptop", "laptop");
    identities.create(&person).unwrap();
    let devices = Arc::new(SqlitePairingStore::in_memory().unwrap());
    for id in ["mac", "laptop"] {
        devices
            .register_device(&ApprovedDevice {
                id: id.to_string(),
                device_name: id.to_string(),
                client_id: None,
                scopes: workforce_hub::jwt::device_scopes(),
                token_hash: blake3::hash(id.as_bytes()).to_hex().to_string(),
                created_at: chrono::Utc::now(),
                last_used: None,
                revoked: false,
                expires_at: None,
            })
            .unwrap();
    }
    let state = GatewayParts {
        device_pairing: Some(Arc::new(DevicePairingService::new(
            Arc::clone(&devices) as Arc<dyn PairingStore>,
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
            Arc::clone(&identities) as Arc<dyn IdentityStore>,
            data.path().join("skills"),
        )
    }
    .state();
    Hub {
        addr: serve(state).await,
        person,
        people: identities,
        devices,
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

/// What may become of a device while its sockets are open.
#[derive(Clone, Copy, Debug)]
enum Change {
    Gone,
    Old,
    Moved,
}

const CHANGES: [Change; 3] = [Change::Gone, Change::Old, Change::Moved];

impl Hub {
    fn change_mac(&self, change: Change) {
        match change {
            Change::Gone => self.devices.revoke_device("mac").unwrap(),
            Change::Old => {
                let past = chrono::Utc::now() - chrono::Duration::minutes(1);
                let hash = blake3::hash(b"mac").to_hex().to_string();
                self.devices
                    .rotate_device_token("mac", &hash, Some(past))
                    .unwrap();
            }
            Change::Moved => {
                let link = "desktop_device:mac";
                let unlink = |links: &mut HashMap<_, _>| {
                    links.remove(link);
                };
                assert!(self.people.change_links(self.person.id, &unlink).unwrap());
                let other = Identity::new("Alex", IdentityRole::Member).with_linked_id(link, "mac");
                self.people.create(&other).unwrap();
            }
        }
    }
}

async fn a_chat_that_is_used(change: Change) {
    let hub = hub().await;
    let mut mac = hub.chat("mac").await;
    let mut laptop = hub.chat("laptop").await;
    let mut signed_in = hub.chat(&token_for(&hub.person)).await;
    for each in [&mut mac, &mut laptop, &mut signed_in] {
        assert!(answers(each).await);
    }

    hub.change_mac(change);

    assert!(!answers(&mut mac).await);
    assert!(answers(&mut laptop).await);
    assert!(answers(&mut signed_in).await);
}

async fn a_chat_and_a_node_that_are_quiet(change: Change) {
    let hub = hub().await;
    let (mut chat, mut node) = (hub.chat("mac").await, hub.node("mac").await);
    let (mut other_chat, mut other_node) = (hub.chat("laptop").await, hub.node("laptop").await);

    hub.change_mac(change);

    let both = async { tokio::join!(over(&mut chat), over(&mut node)) };
    let others = async {
        tokio::select! {
            () = over(&mut other_chat) => "the chat",
            () = over(&mut other_node) => "the node",
        }
    };
    tokio::select! {
        ended = tokio::time::timeout(SOON, both) => assert!(ended.is_ok(), "in time"),
        which = others => panic!("{which} of the other device is still wanted"),
    }
}

/// `case` for every change, side by side.
async fn for_each_change<F: Future<Output = ()> + Send + 'static>(case: fn(Change) -> F) {
    let mut failed = Vec::new();
    for (change, ran) in CHANGES.map(|change| (change, tokio::spawn(case(change)))) {
        if ran.await.is_err() {
            failed.push(change);
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn chats_that_are_used() {
    for_each_change(a_chat_that_is_used).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chats_and_nodes_that_are_quiet() {
    for_each_change(a_chat_and_a_node_that_are_quiet).await;
}
