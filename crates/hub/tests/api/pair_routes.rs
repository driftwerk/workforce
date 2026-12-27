//! Connecting a device to an account: the person signs in on `/pair` and
//! approves the code into their own account; an admin can assign a waiting
//! device to someone; the older admin route still links by the device's hint.

use std::net::SocketAddr;
use std::sync::Arc;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use workforce_common::settings::GatewayConfig;
use workforce_hub::agent_registry::AgentRegistry;
use workforce_hub::jwt::device_scopes;
use workforce_hub::rate_limit::{LimitStore, PairingLimits, PairingLimitsConfig, RateLimitConfig};
use workforce_hub::trusted_proxy::TrustedProxyConfig;
use workforce_identity::sqlite::SqliteIdentityStore;
use workforce_identity::store::IdentityStore;
use workforce_identity::types::{Identity, IdentityRole};
use workforce_pairing::types::WhoCanConnect;
use workforce_pairing::{DevicePairingService, PairingConfig, SqlitePairingStore};

use crate::support::{agent_service, serve, token_for, GatewayParts, GATEWAY_TOKEN};

struct Hub {
    addr: SocketAddr,
    identities: Arc<dyn IdentityStore>,
    pairing: Arc<DevicePairingService>,
    _data: tempfile::TempDir,
}

async fn hub_with(config: PairingConfig) -> Hub {
    hub_from(config, |parts| parts).await
}

/// A hub behind a proxy on loopback, so each request names its own client
/// address in `X-Forwarded-For`, with `limits` on pairing.
async fn hub_behind_proxy(config: PairingConfig, limits: PairingLimits) -> Hub {
    let trusted_proxies = TrustedProxyConfig::try_from(&GatewayConfig {
        trusted_proxies: vec!["127.0.0.1/32".parse().unwrap()],
        ..GatewayConfig::default()
    })
    .unwrap();
    hub_from(config, |parts| GatewayParts {
        pairing_limits: Some(Arc::new(limits)),
        trusted_proxies,
        ..parts
    })
    .await
}

async fn hub_from(config: PairingConfig, wire: impl FnOnce(GatewayParts) -> GatewayParts) -> Hub {
    let data = tempfile::tempdir().unwrap();
    let service = agent_service(data.path()).await;
    let identities: Arc<dyn IdentityStore> = Arc::new(SqliteIdentityStore::in_memory().unwrap());
    let pairing = Arc::new(DevicePairingService::new(
        Arc::new(SqlitePairingStore::in_memory().unwrap()),
        PairingConfig {
            device_pairing_enabled: true,
            ..config
        },
    ));
    let state = wire(GatewayParts {
        device_pairing: Some(Arc::clone(&pairing)),
        ..GatewayParts::new(
            AgentRegistry::from_parts(
                [("default".to_string(), service)].into_iter().collect(),
                "default".into(),
            ),
            Arc::clone(&identities),
            std::path::PathBuf::from("/tmp/pair-routes-test-skills"),
        )
    })
    .state();
    Hub {
        addr: serve(state).await,
        identities,
        pairing,
        _data: data,
    }
}

async fn hub() -> Hub {
    hub_with(PairingConfig::default()).await
}

impl Hub {
    fn person(&self, email: &str, role: IdentityRole) -> (Identity, String) {
        let identity = Identity::new(email, role).with_email(email);
        self.identities.create(&identity).unwrap();
        let token = token_for(&identity);
        (identity, token)
    }

    /// A device of `person`'s whose token carries `scopes`: its id and token.
    fn device_of(&self, person: &Identity, scopes: &[String]) -> (String, String) {
        let asked = self
            .pairing
            .initiate("Studio Mac", scopes.to_vec(), None, None, None, None)
            .unwrap();
        let (device, token) = self.pairing.approve(&asked.code, "admin").unwrap();
        let mut person = self.identities.get_by_id(person.id).unwrap().unwrap();
        person.link_id(format!("desktop_device:{}", device.id), device.id.as_str());
        self.identities.update(&person).unwrap();
        (device.id, token)
    }

    async fn call(
        &self,
        bearer: Option<&str>,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.call_from(None, bearer, method, path, body).await
    }

    /// As [`Self::call`], from `client` as the proxy forwards it.
    async fn call_from(
        &self,
        client: Option<&str>,
        bearer: Option<&str>,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request =
            reqwest::Client::new().request(method, format!("http://{}{path}", self.addr));
        if let Some(client) = client {
            request = request.header("x-forwarded-for", client);
        }
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    /// A device asks for a code, the way Desk and the iPhone do.
    async fn request_code(&self, hint: Option<&str>) -> Value {
        let (status, body) = self.ask_from(None, hint).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// A device at `client` asks for a code.
    async fn ask_from(&self, client: Option<&str>, hint: Option<&str>) -> (StatusCode, Value) {
        self.call_from(
            client,
            None,
            Method::POST,
            "/api/pair/device/request",
            Some(json!({
                "device_name": "Studio Mac",
                "device_kind": "desk",
                "identity_hint": hint,
            })),
        )
        .await
    }

    /// The code a device at `client` is given.
    async fn code_from(&self, client: &str) -> String {
        let (status, body) = self.ask_from(Some(client), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["code"].as_str().unwrap().to_string()
    }

    /// A device at `client` polls `code`.
    async fn poll_from(&self, client: &str, code: &str) -> (StatusCode, Value) {
        self.call_from(
            Some(client),
            None,
            Method::GET,
            &format!("/api/pair/device/status/{code}"),
            None,
        )
        .await
    }

    async fn approve_self(&self, bearer: &str, code: &str) -> (StatusCode, Value) {
        self.call(
            Some(bearer),
            Method::POST,
            "/api/pair/device/approve-self",
            Some(json!({ "code": code })),
        )
        .await
    }

    async fn status(&self, code: &str) -> (StatusCode, Value) {
        self.call(
            None,
            Method::GET,
            &format!("/api/pair/device/status/{code}"),
            None,
        )
        .await
    }

    fn device_owner(&self, person: &Identity) -> Vec<String> {
        self.identities
            .get_by_id(person.id)
            .unwrap()
            .unwrap()
            .linked_ids
            .into_keys()
            .collect()
    }
}

#[tokio::test]
async fn the_signed_in_person_gets_the_device_whoever_it_claims_to_be() {
    let hub = hub().await;
    let (kings, kings_token) = hub.person("kings@example.com", IdentityRole::Member);
    let (other, _) = hub.person("other@example.com", IdentityRole::Member);
    let asked = hub.request_code(Some("other@example.com")).await;
    let code = asked["code"].as_str().unwrap();
    assert!(
        asked["approve_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/pair?code={code}")),
        "{asked}"
    );

    // What the page shows: the device, never who asked.
    let (status, shown) = hub
        .call(
            Some(&kings_token),
            Method::GET,
            &format!("/api/pair/device/pending/{code}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown["device_name"], "Studio Mac");
    assert_eq!(
        shown["device_kind"], "desktop_device",
        "desk is a desktop device"
    );
    assert!(!shown.to_string().contains("other@example.com"), "{shown}");

    let (status, approved) = hub.approve_self(&kings_token, code).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["identity"]["email"], "kings@example.com");
    assert!(approved.get("token").is_none());

    let (_, polled) = hub.status(code).await;
    assert_eq!(polled["status"], "approved");
    assert!(polled["token"].as_str().unwrap().starts_with("wfp_"));
    assert_eq!(
        polled["identity"],
        json!({ "display_name": "kings@example.com", "email": "kings@example.com" })
    );
    let (_, again) = hub.status(code).await;
    assert!(
        again.get("token").is_none(),
        "the token is handed over once"
    );
    assert_eq!(again["identity"]["email"], "kings@example.com");

    // The device acts as Kings.
    let (status, me) = hub
        .call(polled["token"].as_str(), Method::GET, "/api/me", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["id"], kings.id.to_string());
    assert!(hub.device_owner(&other).is_empty());
}

/// A device's status polls racing just after approval (Desk and its page,
/// a retry): one alone is handed the token, the rest see it approved.
#[tokio::test]
async fn racing_status_polls_hand_the_token_out_once() {
    let hub = hub().await;
    let (_, person) = hub.person("racer@example.com", IdentityRole::Member);
    let code = hub.request_code(None).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(hub.approve_self(&person, &code).await.0, StatusCode::OK);
    let polls = (0..8).map(|_| hub.status(&code));
    let answers = futures::future::join_all(polls).await;
    let mut tokens = Vec::new();
    for (status, body) in &answers {
        assert_eq!(*status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "approved", "{body}");
        if let Some(token) = body["token"].as_str() {
            tokens.push(token.to_string());
        }
    }
    assert_eq!(tokens.len(), 1, "{answers:?}");
    assert!(tokens[0].starts_with("wfp_"));
    let (_, later) = hub.status(&code).await;
    assert!(later.get("token").is_none(), "{later}");
}

#[tokio::test]
async fn a_code_is_approved_once() {
    let hub = hub().await;
    let (_, first) = hub.person("first@example.com", IdentityRole::Member);
    let (second_person, second) = hub.person("second@example.com", IdentityRole::Member);
    let code = hub.request_code(None).await["code"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(hub.approve_self(&first, &code).await.0, StatusCode::OK);
    let (status, body) = hub.approve_self(&second, &code).await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("already been used"));
    assert!(hub.device_owner(&second_person).is_empty());
}

#[tokio::test]
async fn an_expired_code_is_not_found() {
    let hub = hub_with(PairingConfig {
        code_ttl_secs: 0,
        ..Default::default()
    })
    .await;
    let (_, token) = hub.person("kings@example.com", IdentityRole::Member);
    let code = hub.request_code(None).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;

    let (status, body) = hub.approve_self(&token, &code).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"].as_str().unwrap().contains("expired"));
    let (status, _) = hub
        .call(
            Some(&token),
            Method::GET,
            &format!("/api/pair/device/pending/{code}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(hub.status(&code).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn approving_needs_a_signed_in_person() {
    let hub = hub().await;
    let code = hub.request_code(None).await["code"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _) = hub
        .call(
            None,
            Method::POST,
            "/api/pair/device/approve-self",
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = hub.approve_self(GATEWAY_TOKEN, &code).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "the gateway token is no one");
    assert_eq!(hub.status(&code).await.1["status"], "pending");
}

#[tokio::test]
async fn admins_mode_lets_only_admins_connect() {
    let hub = hub_with(PairingConfig {
        who_can_connect: WhoCanConnect::Admins,
        ..Default::default()
    })
    .await;
    let (_, member) = hub.person("member@example.com", IdentityRole::Member);
    let (_, admin) = hub.person("admin@example.com", IdentityRole::SystemAdmin);
    let code = hub.request_code(None).await["code"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, body) = hub.approve_self(&member, &code).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body["error"].as_str().unwrap().contains("Only admins"));

    let (status, body) = hub.approve_self(&admin, &code).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn only_an_admin_assigns_a_device_to_someone() {
    let hub = hub().await;
    let (_, member) = hub.person("member@example.com", IdentityRole::Member);
    let (_, admin) = hub.person("admin@example.com", IdentityRole::SystemAdmin);
    let (kings, _) = hub.person("kings@example.com", IdentityRole::Member);
    let code = hub.request_code(None).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    let assign = json!({ "code": code, "identity_id": kings.id.to_string() });

    let (status, _) = hub
        .call(
            Some(&member),
            Method::POST,
            "/api/pair/device/approve",
            Some(assign.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(hub.status(&code).await.1["status"], "pending");

    let (status, body) = hub
        .call(
            Some(&admin),
            Method::POST,
            "/api/pair/device/approve",
            Some(assign),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["identity"]["id"], kings.id.to_string());
    assert_eq!(
        hub.status(&code).await.1["identity"]["email"],
        "kings@example.com"
    );

    let (_, devices) = hub
        .call(Some(&admin), Method::GET, "/api/pair/devices", None)
        .await;
    assert_eq!(devices["devices"][0]["owner"]["email"], "kings@example.com");
}

#[tokio::test]
async fn a_person_rejects_a_code_from_the_pair_page() {
    let hub = hub().await;
    let (_, token) = hub.person("kings@example.com", IdentityRole::Member);
    let code = hub.request_code(None).await["code"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _) = hub
        .call(
            Some(&token),
            Method::POST,
            "/api/pair/device/reject-self",
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hub.status(&code).await.1["status"], "rejected");
    assert_eq!(
        hub.approve_self(&token, &code).await.0,
        StatusCode::CONFLICT
    );
}

/// The older admin route behaves as it did: it links by the device's hint,
/// auto-provisions an unknown email, and hands the token back.
#[tokio::test]
async fn the_admin_route_still_links_by_hint() {
    let hub = hub().await;
    let hinted = hub.request_code(Some("fresh@example.com")).await;
    let (status, approved) = hub
        .call(
            Some(GATEWAY_TOKEN),
            Method::POST,
            &format!("/api/pair/approve/{}", hinted["code"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(approved["linked_via"], "auto_provisioned");
    assert!(approved["token"].as_str().unwrap().starts_with("wfp_"));
    let created = hub
        .identities
        .get_by_email("fresh@example.com")
        .unwrap()
        .unwrap();
    assert_eq!(approved["linked_identity_id"], created.id.to_string());

    let bare = hub.request_code(None).await;
    let (_, approved) = hub
        .call(
            Some(GATEWAY_TOKEN),
            Method::POST,
            &format!("/api/pair/approve/{}", bare["code"].as_str().unwrap()),
            None,
        )
        .await;
    assert!(approved.get("linked_identity_id").is_none(), "{approved}");
    assert!(approved["token"].as_str().is_some());
}

/// What the older admin route says of a code it doesn't approve.
#[tokio::test]
async fn an_admin_is_told_why_a_code_is_not_approved() {
    let hub = hub().await;
    let (sam, _) = hub.person("sam@example.com", IdentityRole::Member);
    let ask = || {
        let client = Some("client-1".to_string());
        let asked = hub
            .pairing
            .initiate("Phone", device_scopes(), None, client, None, None);
        asked.unwrap().code
    };
    let approve = async |code: &str| {
        let path = format!("/api/pair/approve/{code}");
        hub.call(Some(GATEWAY_TOKEN), Method::POST, &path, None)
            .await
    };
    let says = |body: &Value, what: &str| body["error"].as_str().unwrap().contains(what);

    let (status, body) = approve("NOSUCHCODE01").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(says(&body, "expired or doesn't exist"), "{body}");

    let first = ask();
    let (status, approved) = approve(&first).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let (status, body) = approve(&first).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(says(&body, "already been used"), "{body}");

    let device = approved["device_id"].as_str().unwrap();
    hub.identities
        .change_links(sam.id, &|links| {
            links.insert(format!("ios_device:{device}"), device.to_string());
        })
        .unwrap();
    let (status, body) = approve(&ask()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(says(&body, "Approve into"), "{body}");
}

/// A device polls while its approval is still being finished.
#[tokio::test]
async fn an_approval_is_pending_until_its_token_can_be_collected() {
    let hub = hub().await;
    for is_finished in [true, false] {
        let code = hub.request_code(None).await["code"]
            .as_str()
            .unwrap()
            .to_string();
        let asked = hub.pairing.check_status(&code).unwrap().unwrap();
        let slot = hub.pairing.slot_for(&asked).unwrap();
        let registered = hub.pairing.register(&asked, &slot, "admin", || true, true);
        let registered = registered.unwrap().unwrap();
        let (status, polled) = hub.status(&code).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(polled, json!({ "status": "pending" }));

        match is_finished {
            true => hub.pairing.hand_over(&registered).unwrap(),
            false => hub.pairing.withdraw(&registered).unwrap(),
        }
        let (_, polled) = hub.status(&code).await;
        assert_eq!(polled["status"], "approved");
        assert_eq!(polled["token"].is_string(), is_finished, "{polled}");
        let (_, again) = hub.status(&code).await;
        assert_eq!(again["status"], "approved");
        assert!(again.get("token").is_none(), "{again}");
    }
}

/// A device's token is renewed elsewhere between being checked and renewed.
#[tokio::test]
async fn a_token_that_changes_meanwhile_is_not_renewed() {
    let data = tempfile::tempdir().unwrap();
    let file = data.path().join("devices.db");
    let store = SqlitePairingStore::open(&file).unwrap();
    let config = PairingConfig {
        device_pairing_enabled: true,
        ..PairingConfig::default()
    };
    let pairing = Arc::new(DevicePairingService::new(Arc::new(store), config));
    let hub = hub_from(PairingConfig::default(), |parts| GatewayParts {
        device_pairing: Some(Arc::clone(&pairing)),
        ..parts
    })
    .await;
    let asked = pairing
        .initiate("Phone", device_scopes(), None, None, None, None)
        .unwrap();
    let (device, token) = pairing.approve(&asked.code, "admin").unwrap();
    let raw = rusqlite::Connection::open(&file).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER meanwhile AFTER UPDATE OF last_used ON approved_devices
         BEGIN UPDATE approved_devices SET token_hash = 'another' WHERE id = NEW.id; END",
    )
    .unwrap();
    let path = "/api/pair/device/rotate";
    let (status, _) = hub.call(Some(&token), Method::POST, path, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let now = pairing.device(&device.id).unwrap().unwrap();
    assert_eq!(now.token_hash, "another");
}

/// Desk's "Disconnect": a device unpairs itself, and only itself.
#[tokio::test]
async fn a_device_revokes_itself_and_nothing_else() {
    let hub = hub().await;
    let (person, person_token) = hub.person("person@example.com", IdentityRole::Member);
    let mut tokens = Vec::new();
    for _ in 0..2 {
        let code = hub.request_code(None).await["code"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, _) = hub.approve_self(&person_token, &code).await;
        assert_eq!(status, StatusCode::OK);
        let (_, polled) = hub.status(&code).await;
        tokens.push(polled["token"].as_str().unwrap().to_string());
    }

    let (status, revoked) = hub
        .call(
            Some(&tokens[0]),
            Method::POST,
            "/api/pair/device/revoke-self",
            None,
        )
        .await;
    assert_eq!(
        (status, revoked),
        (StatusCode::OK, json!({ "revoked": true }))
    );
    let (gone, _) = hub
        .call(Some(&tokens[0]), Method::GET, "/api/me", None)
        .await;
    assert_eq!(gone, StatusCode::UNAUTHORIZED);
    let (kept, me) = hub
        .call(Some(&tokens[1]), Method::GET, "/api/me", None)
        .await;
    assert_eq!(kept, StatusCode::OK);
    assert_eq!(me["id"], person.id.to_string());
    let (refused, _) = hub
        .call(
            Some(&person_token),
            Method::POST,
            "/api/pair/device/revoke-self",
            None,
        )
        .await;
    assert_eq!(
        refused,
        StatusCode::UNAUTHORIZED,
        "only a device token unpairs a device"
    );
}

/// Managing devices is an administrator's, signed in as themselves: a device
/// is refused it whoever it belongs to and whatever its token carries.
#[tokio::test]
async fn a_device_manages_no_device_through_the_admin_routes() {
    let hub = hub().await;
    let (admin, _) = hub.person("admin@example.com", IdentityRole::SystemAdmin);
    let everything = ["*".to_string()];
    let (own, token) = hub.device_of(&admin, &everything);
    let (other, other_token) = hub.device_of(&admin, &device_scopes());
    let code = hub.request_code(None).await["code"]
        .as_str()
        .unwrap()
        .to_string();

    for (method, path, body) in [
        (Method::GET, "/api/pair/pending".to_string(), None),
        (Method::GET, "/api/pair/allowlist".to_string(), None),
        (Method::GET, "/api/pair/devices".to_string(), None),
        (
            Method::POST,
            "/api/pair/device".to_string(),
            Some(json!({ "device_name": "Another Mac" })),
        ),
        (Method::POST, format!("/api/pair/approve/{code}"), None),
        (Method::POST, format!("/api/pair/reject/{code}"), None),
        (
            Method::POST,
            "/api/pair/device/approve".to_string(),
            Some(json!({ "code": code, "identity_id": admin.id.to_string() })),
        ),
        (
            Method::POST,
            format!("/api/pair/devices/{other}/rotate"),
            None,
        ),
        (
            Method::POST,
            format!("/api/pair/devices/{other}/revoke"),
            None,
        ),
        (
            Method::POST,
            format!("/api/pair/devices/{own}/rotate"),
            None,
        ),
        (Method::GET, "/api/tools".to_string(), None),
        (
            Method::PUT,
            "/api/agents/default/environments".to_string(),
            Some(json!({})),
        ),
    ] {
        let (status, answer) = hub.call(Some(&token), method.clone(), &path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {answer}");
    }

    assert_eq!(hub.status(&code).await.1["status"], "pending");
    assert_eq!(hub.pairing.list_devices().unwrap().len(), 2);
    let (status, _) = hub
        .call(Some(&other_token), Method::GET, "/api/me", None)
        .await;
    assert_eq!(status, StatusCode::OK, "the other device is as it was");
}

/// What Desk, the phone and the voice apps do with their own token.
#[tokio::test]
async fn a_device_works_as_its_person_and_manages_itself() {
    let hub = hub().await;
    for (email, role) in [
        ("member@example.com", IdentityRole::Member),
        ("admin@example.com", IdentityRole::SystemAdmin),
    ] {
        let (person, _) = hub.person(email, role);
        for scopes in [device_scopes(), vec!["*".to_string()]] {
            let (own, first) = hub.device_of(&person, &scopes);
            let (status, body) = hub
                .call(Some(&first), Method::GET, "/api/agents", None)
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");

            let (status, rotated) = hub
                .call(Some(&first), Method::POST, "/api/pair/device/rotate", None)
                .await;
            assert_eq!(status, StatusCode::OK, "{rotated}");
            let renewed = rotated["token"].as_str().unwrap();
            let (status, me) = hub.call(Some(renewed), Method::GET, "/api/me", None).await;
            assert_eq!(status, StatusCode::OK, "{me}");
            assert_eq!(me["id"], person.id.to_string());
            assert_eq!(me["device_id"], own);

            let (status, _) = hub
                .call(
                    Some(renewed),
                    Method::POST,
                    "/api/pair/device/revoke-self",
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let (status, _) = hub.call(Some(renewed), Method::GET, "/api/me", None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
    }
}

/// The gateway token, as Desk pairs itself with the hub it starts and as the
/// CLI is given it, and an administrator signed in to the web UI.
#[tokio::test]
async fn the_gateway_token_and_an_admin_manage_every_device() {
    let hub = hub().await;
    let (owner, admin_token) = hub.person("admin@example.com", IdentityRole::SystemAdmin);
    for bearer in [GATEWAY_TOKEN, admin_token.as_str()] {
        let (status, asked) = hub
            .call(
                Some(bearer),
                Method::POST,
                "/api/pair/device",
                Some(json!({
                    "device_name": "Desk on Studio",
                    "identity_hint": owner.id.to_string(),
                    "device_kind": "desktop_device",
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{asked}");
        let code = asked["code"].as_str().unwrap();
        let (status, approved) = hub
            .call(
                Some(bearer),
                Method::POST,
                &format!("/api/pair/approve/{code}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{approved}");
        assert_eq!(approved["linked_identity_id"], owner.id.to_string());
        let device = approved["device_id"].as_str().unwrap();

        let (status, listed) = hub
            .call(Some(bearer), Method::GET, "/api/pair/devices", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert!(
            listed["devices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["id"] == device),
            "{listed}"
        );

        let (status, rotated) = hub
            .call(
                Some(bearer),
                Method::POST,
                &format!("/api/pair/devices/{device}/rotate"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{rotated}");
        let token = rotated["token"].as_str().unwrap();
        let (_, me) = hub.call(Some(token), Method::GET, "/api/me", None).await;
        assert_eq!(me["id"], owner.id.to_string());

        let (status, _) = hub
            .call(
                Some(bearer),
                Method::POST,
                &format!("/api/pair/devices/{device}/revoke"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = hub.call(Some(token), Method::GET, "/api/me", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}

/// Pairing limits of `requests` codes asked for or guessed, `polls` status
/// polls and `approvals` approvals, each a minute.
fn limits(requests: u32, polls: u32, approvals: u32) -> PairingLimits {
    let per_minute = |max_attempts| RateLimitConfig {
        max_attempts,
        window: std::time::Duration::from_secs(60),
        lockout: Some(std::time::Duration::from_secs(300)),
        exempt_loopback: true,
    };
    PairingLimits::new(
        &Arc::new(LimitStore::in_memory()),
        PairingLimitsConfig {
            requests: per_minute(requests),
            polls: per_minute(polls),
            approvals: RateLimitConfig {
                lockout: None,
                ..per_minute(approvals)
            },
        },
    )
}

#[tokio::test]
async fn one_address_cannot_block_pairing_for_everyone() {
    let hub = hub_behind_proxy(
        PairingConfig {
            max_pending_per_address: 2,
            ..Default::default()
        },
        limits(30, 120, 10),
    )
    .await;

    for _ in 0..2 {
        assert_eq!(
            hub.ask_from(Some("203.0.113.1"), None).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        hub.ask_from(Some("203.0.113.1"), None).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        hub.ask_from(Some("2001:db8:1:2::7"), None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        hub.ask_from(Some("203.0.113.2"), None).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_full_hub_refuses_new_codes_but_every_waiting_code_still_pairs() {
    let hub = hub_behind_proxy(
        PairingConfig {
            max_pending: 2,
            ..Default::default()
        },
        limits(30, 120, 10),
    )
    .await;
    let (_, person) = hub.person("member@example.com", IdentityRole::Member);
    let first = hub.code_from("203.0.113.1").await;
    let second = hub.code_from("203.0.113.2").await;

    assert_eq!(
        hub.ask_from(Some("203.0.113.3"), None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        hub.poll_from("203.0.113.2", &second).await.1["status"],
        "pending"
    );
    assert_eq!(hub.approve_self(&person, &first).await.0, StatusCode::OK);
    let (status, polled) = hub.poll_from("203.0.113.1", &first).await;
    assert_eq!(status, StatusCode::OK);
    assert!(polled["token"].as_str().unwrap().starts_with("wfp_"));
    assert_eq!(
        hub.ask_from(Some("203.0.113.3"), None).await.0,
        StatusCode::OK,
        "an approval frees its place"
    );
}

#[tokio::test]
async fn every_code_request_counts_toward_the_limit() {
    let hub = hub_behind_proxy(PairingConfig::default(), limits(2, 120, 10)).await;

    for _ in 0..2 {
        assert_eq!(
            hub.ask_from(Some("203.0.113.1"), None).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        hub.ask_from(Some("203.0.113.1"), None).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        hub.ask_from(Some("203.0.113.2"), None).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn polling_a_code_is_never_spent_from_the_request_limit_but_guessing_is() {
    let hub = hub_behind_proxy(PairingConfig::default(), limits(3, 120, 10)).await;
    let code = hub.code_from("203.0.113.1").await;

    for _ in 0..10 {
        assert_eq!(
            hub.poll_from("203.0.113.1", &code).await.1["status"],
            "pending"
        );
    }
    for guess in ["AAAAAAAAAAAA", "BBBBBBBBBBBB"] {
        assert_eq!(
            hub.poll_from("203.0.113.1", guess).await.0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        hub.poll_from("203.0.113.1", &code).await.0,
        StatusCode::TOO_MANY_REQUESTS,
        "a client that guessed is locked out"
    );
    assert_eq!(
        hub.poll_from("203.0.113.2", &code).await.1["status"],
        "pending"
    );
}

#[tokio::test]
async fn approvals_are_limited_per_person() {
    let hub = hub_behind_proxy(PairingConfig::default(), limits(30, 120, 1)).await;
    let (_, person) = hub.person("member@example.com", IdentityRole::Member);
    let (_, other) = hub.person("other@example.com", IdentityRole::Member);
    let first = hub.code_from("203.0.113.1").await;
    let second = hub.code_from("203.0.113.1").await;
    let third = hub.code_from("203.0.113.1").await;

    assert_eq!(hub.approve_self(&person, &first).await.0, StatusCode::OK);
    assert_eq!(
        hub.approve_self(&person, &second).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(hub.approve_self(&other, &third).await.0, StatusCode::OK);
}

#[tokio::test]
async fn an_ipv6_client_is_capped_by_its_64() {
    let hub = hub_behind_proxy(
        PairingConfig {
            max_pending_per_address: 1,
            ..Default::default()
        },
        limits(30, 120, 10),
    )
    .await;

    assert_eq!(
        hub.ask_from(Some("2001:db8:1:2::7"), None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        hub.ask_from(Some("2001:db8:1:2:ffff::8"), None).await.0,
        StatusCode::TOO_MANY_REQUESTS,
        "another address in the same /64 shares its cap"
    );
    assert_eq!(
        hub.ask_from(Some("2001:db8:1:3::7"), None).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_rate_limited_device_is_told_when_to_try_again() {
    let hub = hub_behind_proxy(PairingConfig::default(), limits(1, 120, 10)).await;
    hub.code_from("203.0.113.1").await;

    let response = reqwest::Client::new()
        .post(format!("http://{}/api/pair/device/request", hub.addr))
        .header("x-forwarded-for", "203.0.113.1")
        .json(&json!({ "device_name": "Studio Mac" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key("retry-after"));
}

#[tokio::test]
async fn an_admin_pairs_a_device_while_the_hub_is_full() {
    let hub = hub_behind_proxy(
        PairingConfig {
            max_pending: 1,
            ..Default::default()
        },
        limits(30, 120, 10),
    )
    .await;
    let (_, admin) = hub.person("admin@example.com", IdentityRole::SystemAdmin);
    hub.code_from("203.0.113.1").await;

    assert_eq!(
        hub.ask_from(Some("203.0.113.2"), None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (status, body) = hub
        .call(
            Some(&admin),
            Method::POST,
            "/api/pair/device",
            Some(json!({ "device_name": "Lab iPad" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn guessing_codes_on_the_pair_page_spends_the_approval_budget() {
    let hub = hub_behind_proxy(PairingConfig::default(), limits(30, 120, 2)).await;
    let (_, person) = hub.person("member@example.com", IdentityRole::Member);
    let code = hub.code_from("203.0.113.1").await;
    let look_up = |code: String| {
        let person = person.clone();
        let hub = &hub;
        async move {
            hub.call(
                Some(&person),
                Method::GET,
                &format!("/api/pair/device/pending/{code}"),
                None,
            )
            .await
            .0
        }
    };

    for _ in 0..5 {
        assert_eq!(look_up(code.clone()).await, StatusCode::OK);
    }
    for guess in ["AAAAAAAAAAAA", "BBBBBBBBBBBB"] {
        assert_eq!(look_up(guess.to_string()).await, StatusCode::NOT_FOUND);
    }
    assert_eq!(look_up(code.clone()).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        hub.approve_self(&person, &code).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}
