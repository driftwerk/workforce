//! A person's computer connecting their phone: it invites by the hash of a
//! secret, and the phone joins with the secret, on any copy of the hub.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use reqwest::StatusCode;
use serde_json::{json, Value};
use workforce_hub::agent_registry::AgentRegistry;
use workforce_hub::rate_limit::{LimitStore, PairingLimits, PairingLimitsConfig};
use workforce_identity::sqlite::SqliteIdentityStore;
use workforce_identity::store::IdentityStore;
use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};
use workforce_pairing::types::WhoCanConnect;
use workforce_pairing::{
    ApprovedDevice, DevicePairingService, PairingConfig, PairingStore, SqlitePairingStore,
};

use crate::support::{agent_service, serve, token_for, GatewayParts};

/// Two copies of a hub over the same stores, and Sam, whose computer `mac`
/// has the token `mac-token`.
struct Hub {
    copies: [SocketAddr; 2],
    identities: Arc<dyn IdentityStore>,
    devices: Arc<SqlitePairingStore>,
    pairing: Arc<DevicePairingService>,
    sam: Identity,
    _data: tempfile::TempDir,
}

fn device(id: &str) -> ApprovedDevice {
    ApprovedDevice {
        id: id.to_string(),
        device_name: format!("Sam's {id}"),
        client_id: None,
        scopes: workforce_hub::jwt::device_scopes(),
        token_hash: hashed(&format!("{id}-token")),
        created_at: chrono::Utc::now(),
        last_used: None,
        revoked: false,
        expires_at: None,
        let_in: None,
    }
}

fn hashed(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// A secret as a phone makes one, or a key for a workspace.
fn secret(n: u8) -> String {
    format!("{n:02x}").repeat(32)
}

fn client(n: u8) -> String {
    uuid::Uuid::from_bytes([n; 16]).to_string()
}

async fn hub_with(config: PairingConfig) -> Hub {
    hub_over(SqlitePairingStore::in_memory().unwrap(), config).await
}

async fn hub_over(devices: SqlitePairingStore, config: PairingConfig) -> Hub {
    let data = tempfile::tempdir().unwrap();
    let identities: Arc<dyn IdentityStore> = Arc::new(SqliteIdentityStore::in_memory().unwrap());
    let sam = Identity::new("Sam", IdentityRole::Member)
        .with_email("sam@example.com")
        .with_linked_id("desktop_device:mac", "mac")
        .with_linked_id("desktop_device:laptop", "laptop")
        .with_linked_id("voice_device:speaker", "speaker");
    identities.create(&sam).unwrap();
    let devices = Arc::new(devices);
    for id in ["mac", "laptop", "speaker", "no-ones"] {
        devices.register_device(&device(id)).unwrap();
    }
    let pairing = Arc::new(DevicePairingService::new(
        Arc::clone(&devices) as Arc<dyn PairingStore>,
        PairingConfig {
            device_pairing_enabled: true,
            ..config
        },
    ));
    let limits = Arc::new(LimitStore::in_memory());
    let copy = async || {
        let service = agent_service(data.path()).await;
        let state = GatewayParts {
            device_pairing: Some(Arc::clone(&pairing)),
            pairing_limits: Some(Arc::new(PairingLimits::new(
                &limits,
                PairingLimitsConfig::default(),
            ))),
            ..GatewayParts::new(
                AgentRegistry::from_parts(
                    [("default".to_string(), service)].into_iter().collect(),
                    "default".into(),
                ),
                Arc::clone(&identities),
                data.path().join("skills"),
            )
        }
        .state();
        serve(state).await
    };
    Hub {
        copies: [copy().await, copy().await],
        identities,
        devices,
        pairing,
        sam,
        _data: data,
    }
}

fn on() -> PairingConfig {
    PairingConfig {
        desk_connects_phones: true,
        ..Default::default()
    }
}

async fn hub() -> Hub {
    hub_with(on()).await
}

impl Hub {
    async fn post(
        &self,
        copy: usize,
        path: &str,
        token: Option<&str>,
        native: bool,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = reqwest::Client::new()
            .post(format!(
                "http://{}/api/pair/device/{path}",
                self.copies[copy]
            ))
            .json(&body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if native {
            request = request.header("x-desk-native", "1");
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    /// `token`'s computer invites the holder of `secret(n)`, as `secret(key)`.
    async fn invite(&self, token: &str, n: u8, key: u8) -> (StatusCode, Value) {
        let body = json!({ "secret_hash": hashed(&secret(n)), "for": secret(key) });
        self.post(0, "vouch", Some(token), true, body).await
    }

    async fn join_at(&self, copy: usize, n: u8, who: u8) -> (StatusCode, Value) {
        let body = json!({
            "secret": secret(n),
            "client_id": client(who),
            "device_name": "Sam's iPhone",
        });
        self.post(copy, "join", None, false, body).await
    }

    async fn join(&self, n: u8, who: u8) -> (StatusCode, Value) {
        self.join_at(1, n, who).await
    }

    /// The token of a phone let in by the Mac.
    async fn phone(&self, n: u8) -> String {
        assert_eq!(self.invite("mac-token", n, n).await.0, StatusCode::CREATED);
        let (status, joined) = self.join(n, n).await;
        assert_eq!(status, StatusCode::OK, "{joined}");
        joined["token"].as_str().unwrap().to_string()
    }

    /// Who `token` is on `copy`.
    async fn me(&self, copy: usize, token: &str) -> (StatusCode, Value) {
        let response = reqwest::Client::new()
            .get(format!("http://{}/api/me", self.copies[copy]))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    fn sam_now(&self) -> Identity {
        self.identities.get_by_id(self.sam.id).unwrap().unwrap()
    }

    fn let_in(&self) -> Vec<ApprovedDevice> {
        let devices = self.devices.list_devices().unwrap();
        devices
            .into_iter()
            .filter(|d| d.let_in.is_some() && !d.revoked)
            .collect()
    }
}

fn refused(answer: &(StatusCode, Value)) -> (u16, &str) {
    let (status, body) = answer;
    assert!(body.get("token").is_none(), "{body}");
    (status.as_u16(), body["error"].as_str().unwrap_or_default())
}

#[tokio::test]
async fn a_phone_joins_as_its_computers_person() {
    let hub = hub().await;
    let (status, invited) = hub.invite("mac-token", 1, 9).await;
    assert_eq!(status, StatusCode::CREATED, "{invited}");
    assert!((100..=120).contains(&invited["expires_in"].as_i64().unwrap()));

    let (status, joined) = hub.join(1, 1).await;
    assert_eq!(status, StatusCode::OK, "{joined}");
    assert_eq!(joined["identity"]["email"], "sam@example.com");
    let token = joined["token"].as_str().unwrap();
    assert!(token.starts_with("wfp_"));
    for copy in [0, 1] {
        let (status, me) = hub.me(copy, token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(me["id"], hub.sam.id.to_string());
    }
    let phone = &hub.let_in()[0];
    let linked = hub.sam_now().linked_ids;
    assert_eq!(linked[&format!("ios_device:{}", phone.id)], phone.id);
    assert_eq!(linked["desktop_device:mac"], "mac");

    // The answer was lost: the same phone asks again and is the same device.
    let (status, again) = hub.join(1, 1).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    let live = hub.let_in();
    assert_eq!((live.len(), &live[0].id), (1, &phone.id));
    assert_eq!(hub.me(0, token).await.0, StatusCode::UNAUTHORIZED);
    let again = again["token"].as_str().unwrap();
    assert_eq!(hub.me(0, again).await.0, StatusCode::OK);
}

#[tokio::test]
async fn who_may_invite() {
    let hub = hub().await;
    let body = || json!({ "secret_hash": hashed(&secret(1)), "for": secret(9) });
    let ask = async |path: &str, token: Option<&str>, native: bool| {
        let body = match path {
            "vouch" => body(),
            _ => json!({ "for": secret(9) }),
        };
        hub.post(0, path, token, native, body).await
    };
    let phone = hub.phone(7).await;
    for path in ["vouch", "vouch/end"] {
        assert_eq!(refused(&ask(path, None, true).await), (401, "signed_out"));
        let unknown = ask(path, Some("wfp_unknown"), true).await;
        assert_eq!(refused(&unknown), (401, "signed_out"));
        let not_native = ask(path, Some("mac-token"), false).await;
        assert_eq!(refused(&not_native), (403, "not_desk"));
        for other in ["speaker-token", "no-ones-token", &phone] {
            let answer = ask(path, Some(other), true).await;
            assert_eq!(refused(&answer), (403, "not_desk"), "{path} {other}");
        }
    }

    let current = hub.pairing.rotate_token("mac").unwrap();
    let previous = ask("vouch", Some("mac-token"), true).await;
    assert_eq!(refused(&previous), (403, "not_desk"));
    let answer = ask("vouch", Some(&current), true).await;
    assert_eq!(answer.0, StatusCode::CREATED, "{}", answer.1);

    let past = Some(chrono::Utc::now() - chrono::Duration::minutes(1));
    hub.devices
        .rotate_device_token("laptop", &hashed("laptop-late"), past)
        .unwrap();
    let expired = ask("vouch", Some("laptop-late"), true).await;
    assert_eq!(refused(&expired), (401, "signed_out"));
    hub.devices.revoke_device("mac").unwrap();
    let revoked = ask("vouch", Some(&current), true).await;
    assert_eq!(refused(&revoked), (401, "signed_out"));
}

#[tokio::test]
async fn what_can_be_read() {
    let hub = hub().await;
    for body in [
        json!({ "secret_hash": "short", "for": secret(9) }),
        json!({ "secret_hash": hashed("x").to_uppercase(), "for": secret(9) }),
        json!({ "secret_hash": hashed("x"), "for": "acme" }),
        json!({ "secret_hash": hashed("x"), "for": secret(9), "client_id": "mac" }),
    ] {
        let answer = hub.post(0, "vouch", Some("mac-token"), true, body).await;
        assert_eq!(refused(&answer), (400, "unreadable"));
    }
    for name in ["", "  ", "a\nb", &"n".repeat(61)] {
        let body = json!({ "secret": secret(1), "client_id": client(1), "device_name": name });
        let answer = hub.post(0, "join", None, false, body).await;
        assert_eq!(refused(&answer), (400, "unreadable"), "{name:?}");
    }
}

#[tokio::test]
async fn it_is_off_unless_the_workspace_turns_it_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pairing.db");
    let store = || SqlitePairingStore::open(&path).unwrap();
    let hub = hub_over(store(), on()).await;
    let phone = hub.phone(1).await;
    assert_eq!(hub.invite("mac-token", 2, 2).await.0, StatusCode::CREATED);

    // The same stores, once it is off.
    let off = hub_over(store(), toml::from_str("").unwrap()).await;
    for token in ["mac-token", "no-ones"] {
        let asked = off.invite(token, 3, 3).await;
        assert_eq!(refused(&asked), (404, "not_here"));
    }
    for n in [2, 30] {
        assert_eq!(refused(&off.join(n, n).await), (404, "not_here"));
    }
    assert_eq!(off.let_in().len(), 1);
    let end = json!({ "for": secret(1) });
    let (status, ended) = off.post(0, "vouch/end", Some("mac-token"), true, end).await;
    assert_eq!((status, &ended["ended"]), (StatusCode::OK, &json!(1)));
    assert_eq!(hub.me(0, &phone).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_computer_whose_phones_werent_ended_is_nobody_elses() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pairing.db");
    let hub = hub_over(SqlitePairingStore::open(&path).unwrap(), on()).await;
    hub.phone(1).await;
    workforce_hub::meanwhile::fail_to_end_what_is_let_in(&path);
    let admin = Identity::new("Admin", IdentityRole::SystemAdmin);
    let kim = Identity::new("Kim", IdentityRole::Member);
    for person in [&admin, &kim] {
        hub.identities.create(person).unwrap();
    }
    let answer = reqwest::Client::new()
        .put(format!(
            "http://{}/api/identities/{}",
            hub.copies[0], hub.sam.id
        ))
        .bearer_auth(token_for(&admin))
        .json(&json!({ "link_changes": { "desktop_device:mac": null } }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let said: Value = answer.json().await.unwrap();
    assert!(said["error"].as_str().unwrap().contains("weren't ended"));
    assert!(!hub.sam_now().linked_ids.contains_key("desktop_device:mac"));

    let admin = token_for(&admin);
    let link = async || {
        let kims = json!({ "identity_id": kim.id, "device_kind": "desktop_device" });
        reqwest::Client::new()
            .post(format!(
                "http://{}/api/pair/devices/mac/link",
                hub.copies[0]
            ))
            .bearer_auth(&admin)
            .json(&kims)
            .send()
            .await
            .unwrap()
            .status()
    };
    let kims_links = || {
        let kim = hub.identities.get_by_id(kim.id).unwrap().unwrap();
        kim.linked_ids.len()
    };
    assert_eq!(link().await, StatusCode::CONFLICT);
    assert_eq!((kims_links(), hub.let_in().len()), (0, 1));
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TRIGGER let_in_stays")
        .unwrap();
    assert_eq!(link().await, StatusCode::OK);
    assert_eq!((kims_links(), hub.let_in().len()), (1, 0));
}

#[tokio::test]
async fn the_workspace_may_ask_each_phone_to_sign_in() {
    let admins = hub_with(PairingConfig {
        who_can_connect: WhoCanConnect::Admins,
        ..on()
    })
    .await;
    let asked = admins.invite("mac-token", 1, 1).await;
    assert_eq!(refused(&asked), (403, "admins_only"));
    let mut sam = admins.sam_now();
    sam.role = IdentityRole::SystemAdmin;
    admins.identities.update(&sam).unwrap();
    assert_eq!(
        admins.invite("mac-token", 1, 1).await.0,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn what_changed_since_the_invitation_counts() {
    let hub = hub().await;
    for (n, change) in [(1, "suspended"), (2, "revoked")] {
        assert_eq!(hub.invite("mac-token", n, n).await.0, StatusCode::CREATED);
        let mut sam = hub.sam_now();
        match change {
            "suspended" => sam.status = IdentityStatus::Suspended,
            _ => hub.devices.revoke_device("mac").unwrap(),
        }
        hub.identities.update(&sam).unwrap();
        let answer = hub.join(n, n).await;
        let said = refused(&answer);
        match change {
            "suspended" => assert_eq!(said, (403, "suspended")),
            _ => assert_eq!(said, (403, "not_invited")),
        }
        sam.status = IdentityStatus::Active;
        hub.identities.update(&sam).unwrap();
    }
    assert_eq!(refused(&hub.join(30, 1).await), (403, "not_invited"));
    assert!(hub.let_in().is_empty());
}

#[tokio::test]
async fn one_secret_at_two_copies_at_once() {
    let hub = hub().await;
    assert_eq!(hub.invite("mac-token", 1, 1).await.0, StatusCode::CREATED);
    let (first, second) = tokio::join!(hub.join_at(0, 1, 1), hub.join_at(1, 1, 2));
    let won = [&first, &second].map(|(status, _)| *status == StatusCode::OK);
    assert!(won[0] != won[1], "{first:?} {second:?}");
    let lost = if won[0] { &second } else { &first };
    assert_eq!(refused(lost), (403, "not_invited"));
    assert_eq!(hub.let_in().len(), 1);
    let inviting_again = hub.invite("mac-token", 1, 1).await;
    assert_eq!(refused(&inviting_again), (409, "used"));
}

#[tokio::test]
async fn two_phones_at_once_are_both_sams() {
    let hub = hub().await;
    for n in [1, 2] {
        assert_eq!(hub.invite("mac-token", n, n).await.0, StatusCode::CREATED);
    }
    let (first, second) = tokio::join!(hub.join_at(0, 1, 1), hub.join_at(1, 2, 2));
    for (status, joined) in [first, second] {
        assert_eq!(status, StatusCode::OK, "{joined}");
        let (status, me) = hub.me(0, joined["token"].as_str().unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(me["id"], hub.sam.id.to_string());
    }
    assert_eq!(hub.sam_now().linked_ids.len(), 5);
}

#[tokio::test]
async fn a_phones_access_is_its_computers() {
    let hub = hub().await;
    let phone = hub.phone(1).await;
    let past = Some(chrono::Utc::now() - chrono::Duration::minutes(1));
    hub.devices
        .rotate_device_token("mac", &hashed("mac-token"), past)
        .unwrap();
    assert_eq!(
        hub.me(0, &phone).await.0,
        StatusCode::OK,
        "Desk signs in again"
    );
    hub.devices.revoke_device("mac").unwrap();
    for copy in [0, 1] {
        assert_eq!(hub.me(copy, &phone).await.0, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn a_computer_ends_what_its_person_let_in() {
    let hub = hub().await;
    let (phone, other) = (hub.phone(1).await, hub.phone(2).await);
    let end = async || {
        let body = json!({ "for": secret(1) });
        hub.post(1, "vouch/end", Some("laptop-token"), true, body)
            .await
    };
    assert_eq!(end().await, (StatusCode::OK, json!({ "ended": 1 })));
    assert_eq!(end().await, (StatusCode::OK, json!({ "ended": 0 })));
    assert_eq!(hub.me(0, &phone).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(hub.me(0, &other).await.0, StatusCode::OK);
    assert_eq!(refused(&hub.join(1, 1).await), (403, "not_invited"));
    assert_eq!(hub.let_in().len(), 1);
}

#[tokio::test]
async fn an_admin_takes_a_computer_off_its_person() {
    let hub = hub().await;
    let admin = Identity::new("Admin", IdentityRole::SystemAdmin);
    hub.identities.create(&admin).unwrap();
    let phone = hub.phone(1).await;
    let change = async |body: Value| {
        let answer = reqwest::Client::new()
            .put(format!(
                "http://{}/api/identities/{}",
                hub.copies[0], hub.sam.id
            ))
            .bearer_auth(token_for(&admin))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
    };
    change(json!({ "link_changes": { "desktop_device:laptop": null } })).await;
    assert_eq!(hub.me(1, &phone).await.0, StatusCode::OK);
    change(json!({ "link_changes": { "desktop_device:mac": null } })).await;
    assert_eq!(hub.me(1, &phone).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_invitation_is_into_one_account() {
    let hub = hub().await;
    let alex = Identity::new("Alex", IdentityRole::Member);
    hub.identities.create(&alex).unwrap();
    assert_eq!(hub.invite("mac-token", 1, 1).await.0, StatusCode::CREATED);
    for (who, mac) in [(hub.sam.id, None), (alex.id, Some("mac"))] {
        hub.identities
            .change_links(who, &|links| {
                links.remove("desktop_device:mac");
                links.extend(mac.map(|id| ("desktop_device:mac".to_string(), id.to_string())));
            })
            .unwrap();
    }
    assert_eq!(refused(&hub.join(1, 1).await), (403, "not_invited"));
    assert!(hub.let_in().is_empty());
}

#[tokio::test]
async fn a_computer_approved_before_it_had_a_lasting_id_is_the_same_one_again() {
    let hub = hub().await;
    let lasting = "0b".repeat(16);
    let body = json!({
        "secret_hash": hashed(&secret(1)),
        "for": secret(1),
        "client_id": lasting,
    });
    let answer = hub.post(0, "vouch", Some("mac-token"), true, body).await;
    assert_eq!(answer.0, StatusCode::CREATED, "{}", answer.1);
    let (_, joined) = hub.join(1, 1).await;
    let phone = joined["token"].as_str().unwrap();

    let asked = hub.pairing.initiate(
        "Desk",
        workforce_hub::jwt::device_scopes(),
        None,
        Some(lasting),
        None,
        Some("desktop_device".into()),
    );
    let (mac, _) = hub.pairing.approve(&asked.unwrap().code, "sam").unwrap();
    assert_eq!(mac.id, "mac");
    assert_eq!(hub.me(0, phone).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_computer_gives_itself_up() {
    let hub = hub().await;
    let phone = hub.phone(1).await;
    let past = Some(chrono::Utc::now() - chrono::Duration::minutes(1));
    hub.devices
        .rotate_device_token("mac", &hashed("mac-late"), past)
        .unwrap();
    let give_up = async |token: &str| {
        hub.post(1, "revoke-self", Some(token), false, Value::Null)
            .await
            .0
    };
    assert_eq!(hub.me(0, "mac-late").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(hub.me(0, &phone).await.0, StatusCode::OK);
    assert_eq!(give_up("mac-late").await, StatusCode::OK);
    assert_eq!(hub.me(0, &phone).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(give_up("mac-late").await, StatusCode::UNAUTHORIZED);
    let revoked = |id: &str| hub.devices.get_device_by_id(id).unwrap().unwrap().revoked;
    assert!(revoked("mac") && !revoked("laptop"));
}

#[tokio::test]
async fn ten_invitations_in_ten_minutes_on_all_copies() {
    let hub = hub().await;
    for n in 0..10 {
        let body = json!({ "secret_hash": hashed(&secret(n)), "for": secret(n) });
        let copy = usize::from(n % 2);
        let answer = hub.post(copy, "vouch", Some("mac-token"), true, body).await;
        assert_eq!(answer.0, StatusCode::CREATED);
    }
    let (status, _) = hub.invite("laptop-token", 11, 11).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// One thread, so the spawned hubs log to the subscriber set below.
#[tokio::test(flavor = "current_thread")]
async fn what_is_logged() {
    let hub = hub().await;
    let captured = Captured::default();
    let writer = captured.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .finish(),
    );
    let token = hub.phone(171).await;
    assert_eq!(refused(&hub.join(171, 2).await), (403, "not_invited"));

    let log = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    let phone = &hub.let_in()[0].id;
    let audited = log
        .lines()
        .find(|line| line.contains("audit.device_pair"))
        .unwrap_or_else(|| panic!("{log}"));
    assert!(audited.contains("device:mac") && audited.contains(phone.as_str()));
    assert!(log.contains("not_invited"));
    for kept_out in [
        token.as_str(),
        &hashed(&token),
        &secret(171),
        &hashed(&secret(171)),
        "mac-token",
    ] {
        assert!(!log.contains(kept_out), "{kept_out}: {log}");
    }
}
