//! Pairing a phone, from the code on the person's screen to its first
//! request.

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use tower::ServiceExt as _;
use workforce_common::vault_scope::DESK_PHONE_KEYS;
use workforce_desk::phone_store::testing::paired;
use workforce_identity::store::IdentityStore as _;
use workforce_identity::types::{Identity, IdentityRole};
use workforce_phone_link::Introduction;

use super::*;
use crate::desk_phones::pairing::{served, Pairing};
use crate::desk_phones::tests::{ask, Person};
use crate::log_testing::{runtime, Lines};
use crate::remote_mcp::testing::{pair_device, pair_device_as};

impl World {
    /// The person's Settings, on a copy of the hub whose Desk is `desk`.
    pub(super) fn settings(&self, desk: Desk) -> Router {
        served(self.pairing(desk))
    }

    pub(super) fn pairing(&self, desk: Desk) -> Pairing {
        Pairing {
            phones: self.phones(desk),
            configured: configured(),
            auth: Arc::new(Person(self.hub.person.clone())),
            ready_within: Duration::from_secs(20),
        }
    }
}

pub(super) const OFFERS: &str = "/api/desk/phones/offers";

pub(super) async fn offered(settings: &Router) -> Value {
    let (status, said) = ask(settings, "POST", OFFERS, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{said}");
    said
}

/// How far the offer has come once it is no longer as `not` says, but for how
/// long it lasts.
pub(super) async fn state(settings: &Router, offer: &Value, not: &[&str]) -> Value {
    let path = format!("{OFFERS}/{}", offer["id"].as_str().unwrap());
    soon("the offer to come further", async {
        loop {
            let (status, mut said) = ask(settings, "GET", &path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{said}");
            let all = said.as_object_mut().unwrap();
            assert_eq!(all.remove("id").as_ref(), Some(&offer["id"]));
            assert!(all.remove("secondsLeft").unwrap().is_u64());
            if !not.contains(&said["state"].as_str().unwrap()) {
                return said;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
}

pub(super) async fn answer(settings: &Router, offer: &Value, yes: bool) -> (StatusCode, Value) {
    let id = offer["id"].as_str().unwrap();
    match yes {
        true => {
            let allow = json!({ "mayRun": false });
            ask(settings, "POST", &format!("{OFFERS}/{id}/allow"), allow).await
        }
        false => {
            let path = format!("{OFFERS}/{id}/decline");
            ask(settings, "POST", &path, Value::Null).await
        }
    }
}

pub(super) fn read<T: serde::de::DeserializeOwned>(from: &Value) -> T {
    serde_json::from_value(from.clone()).unwrap()
}

/// How the relay is told of a phone that scanned `offer`'s code.
fn opening(offer: &Value) -> Opening {
    let code = &offer["code"];
    let secret: Secret = read(&code["secret"]);
    Opening::offer(read(&code["room"]), read(&code["offer"]), &secret)
}

/// The link of a phone that scanned `offer`'s code, and its keys.
pub(super) fn introduced(offer: &Value) -> (LinkKeys, Connection) {
    let code = &offer["code"];
    let (room, computer): (RoomId, PublicKey) = (read(&code["room"]), read(&code["key"]));
    let keys = LinkKeys::generate().unwrap();
    let access = Access::Offer {
        offer: read(&code["offer"]),
        secret: read(&code["secret"]),
        introduction: Introduction::new("Pocket", None),
    };
    let link = Connection::dial(&room, &keys, &computer, &access, &hello()).unwrap();
    (keys, link)
}

/// The ways 32 bytes said as `said` could be written where they mustn't be.
fn written(said: &Value) -> [String; 2] {
    let said = said.as_str().unwrap().to_string();
    let bytes = URL_SAFE_NO_PAD.decode(&said).unwrap();
    assert_eq!(bytes.len(), 32);
    [said, hex(&bytes)]
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A phone that scanned a code, with the words it shows.
struct Scanned {
    words: String,
    keys: LinkKeys,
    room: RoomId,
    computer: PublicKey,
    link: Connection,
    way: Way,
    tape: Tape,
}

async fn scan(offer: &Value, relay: &Running) -> Result<Scanned, Reason> {
    let code = &offer["code"];
    assert_eq!(code["relay"], ADDRESS);
    assert_eq!(code["computer"], COMPUTER);
    let (room, computer): (RoomId, PublicKey) = (read(&code["room"]), read(&code["key"]));
    let tape = Tape::default();
    let mut way = dial(relay.public, &opening(offer), &tape).await;
    let (keys, mut link) = introduced(offer);
    let words = match soon("the words", next_event(&mut link, &mut way)).await? {
        Event::Words(words) => words.to_string(),
        other => panic!("{other:?}"),
    };
    Ok(Scanned {
        words,
        keys,
        room,
        computer,
        link,
        way,
        tape,
    })
}

impl Scanned {
    async fn answered(&mut self) -> Result<Welcome, Reason> {
        soon(
            "the person's answer",
            greeted(&mut self.link, &mut self.way),
        )
        .await
    }

    /// The phone it is once it was allowed, connected.
    async fn paired(mut self) -> (Handset, OnLink) {
        let Ok(Welcome::Ready {
            paired: Some(paired),
            ..
        }) = self.answered().await
        else {
            panic!("it was allowed");
        };
        let phone = Handset {
            id: paired.phone,
            keys: self.keys,
            pass: paired.pass,
            room: self.room,
            computer: self.computer,
            tape: self.tape,
        };
        (phone, OnLink::new(self.link, self.way))
    }
}

#[test]
fn a_phone_is_paired_from_a_code_and_comes_back() {
    let (lines, _logging, _others) = Lines::capture();
    runtime().block_on(with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        // The person's screen is on the copy that isn't connected.
        let settings = world.settings(world.hub.other.clone());
        let offer = offered(&settings).await;
        assert_eq!(state(&settings, &offer, &[]).await["state"], "ready");
        let link = ask(&settings, "GET", "/api/desk/phones/relay", Value::Null).await;
        assert_eq!(
            link.1,
            json!({
                "choice": "default",
                "default": ADDRESS,
                "relay": ADDRESS,
                "phonesAffected": 0,
                "connected": true,
                "problem": null,
                "retryInSeconds": null
            })
        );

        assert!((1..=120).contains(&offer["secondsLeft"].as_u64().unwrap()));
        let scanned = scan(&offer, &world.relays[1]).await.unwrap();
        let waits = json!({ "state": "waiting", "name": "Pocket", "words": scanned.words });
        assert_eq!(state(&settings, &offer, &["ready"]).await, waits);
        // As a window that was loaded anew finds it.
        let (_, open) = ask(&settings, "GET", OFFERS, Value::Null).await;
        let [found] = open["offers"].as_array().unwrap().as_slice() else {
            panic!("{open}");
        };
        assert_eq!(
            (&found["id"], &found["state"], &found["words"]),
            (&offer["id"], &waits["state"], &waits["words"])
        );
        assert!((1..=600).contains(&found["secondsLeft"].as_u64().unwrap()));
        let secret = offer["code"]["secret"].as_str().unwrap();
        assert!(!open.to_string().contains(secret));
        assert!(
            scan(&offer, &world.relays[0]).await.is_err(),
            "a code is one phone's"
        );
        assert_eq!(
            answer(&settings, &offer, true).await.0,
            StatusCode::NO_CONTENT
        );
        let (phone, on_link) = scanned.paired().await;
        assert_eq!(
            state(&settings, &offer, &["allowed"]).await,
            json!({ "state": "paired", "phone": phone.id })
        );
        answers(&on_link).await;
        drop(on_link);
        answers(&phone.let_in(&world.relays[0]).await).await;

        let secret: Secret = read(&offer["code"]["secret"]);
        let hidden: Vec<String> = written(&offer["code"]["secret"])
            .into_iter()
            .chain(written(&json!(phone.pass)))
            .chain([hex(secret.offer_key().as_bytes())])
            .collect();
        let client = PostgresPool::from_config_with_session_init(&config, &[])
            .unwrap()
            .get()
            .await
            .unwrap();
        for table in [
            "desk.desk_phone_pairings",
            "desk.desk_phones",
            "phone_relay.relay_passes",
        ] {
            let rows = client
                .query(&format!("SELECT t::text FROM {table} t"), &[])
                .await
                .unwrap();
            assert!(!rows.is_empty(), "{table}");
            for row in rows {
                let row: &str = row.get(0);
                assert!(!hidden.iter().any(|secret| row.contains(secret)), "{table}");
            }
        }
        let tape = phone.tape.lock();
        assert!(!hidden.iter().any(|secret| holds(&tape, secret)));
        let logged = lines.text();
        assert!(logged.contains("a phone was paired"));
        assert!(!hidden.iter().any(|secret| logged.contains(secret)));
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_turned_down_and_a_code_withdrawn() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let settings = world.settings(world.hub.other.clone());
        let offer = offered(&settings).await;
        let mut scanned = scan(&offer, &world.relays[0]).await.unwrap();
        assert_eq!(
            answer(&settings, &offer, false).await.0,
            StatusCode::NO_CONTENT
        );
        assert!(matches!(scanned.answered().await, Ok(Welcome::Declined)));
        assert_eq!(state(&settings, &offer, &[]).await["state"], "declined");
        assert_eq!(
            answer(&settings, &offer, true).await.1["code"],
            "not_waiting"
        );

        let withdrawn = offered(&settings).await;
        assert_eq!(
            answer(&settings, &withdrawn, false).await.0,
            StatusCode::NO_CONTENT
        );
        assert!(scan(&withdrawn, &world.relays[0]).await.is_err());
        let store = world.hub.other.store();
        assert!(store.phones(&world.hub.person).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_whose_phone_left_before_it_introduced_itself_is_over() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let settings = world.settings(world.hub.other.clone());
        let offer = offered(&settings).await;
        let at = world.relays[0].public;
        let mut way = dial(at, &opening(&offer), &Tape::default()).await;
        let (_, mut link) = introduced(&offer);
        way.send_all(&mut link).await.unwrap();
        soon("the computer's part", way.next()).await.unwrap();
        drop(way);
        let left = state(&settings, &offer, &["ready"]).await;
        assert_eq!(
            (&left["state"], &left["reason"]),
            (&json!("ended"), &json!("phoneLeft"))
        );

        let next = offered(&settings).await;
        assert!(scan(&next, &world.relays[0]).await.is_ok());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ninth_phone_waits_until_there_is_room_for_it() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let mut phones = Vec::new();
        for _ in 0..7 {
            phones.push(world.pair(false).await);
        }
        let settings = world.settings(world.hub.other.clone());
        let offer = offered(&settings).await;
        let ninth = scan(&offer, &world.relays[0]).await.unwrap();
        phones.push(world.pair(false).await);
        let (status, said) = answer(&settings, &offer, true).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::CONFLICT, &json!("too_many_phones"))
        );
        let waits = state(&settings, &offer, &["ready"]).await;
        assert_eq!(waits["state"], "waiting");
        // It has yet to be told, and leaves its place all the same.
        world.remove(&phones[0]).await;
        assert_eq!(
            answer(&settings, &offer, true).await.0,
            StatusCode::NO_CONTENT
        );
        answers(&ninth.paired().await.1).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_copies_that_start_again_at_once_do_it_once() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        world.pair(false).await;
        let vault = world.hub.phones.state.vault.as_ref().unwrap();
        vault.set(DESK_PHONE_KEYS, "not keys").unwrap();
        let one = world.pairing(world.hub.phones.desk.clone());
        let other = world.pairing(world.hub.other.clone());
        let (a, b) = tokio::join!(one.keys(true), other.keys(true));
        let kept = keys_of(vault).await.link.public();
        for keys in [a, b] {
            assert_eq!(keys.ok().unwrap().link.public(), kept);
        }
        let store = world.hub.other.store();
        assert!(store.phones(&world.hub.person).await.unwrap().is_empty());
    })
    .await;
}

async fn call(app: &Router, token: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status().as_u16();
    let said = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&said).unwrap_or_default())
}

/// Who may do what, as the hub itself tells them apart.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_holders_own_desk_lets_a_phone_in() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let apart = dir.path().join("signed-in");
        std::fs::create_dir_all(&apart).unwrap();
        let desk = world.hub.other.clone();
        let hub = crate::desk_board_sync::tests::local_hub(desk.clone(), &apart);
        let mut holder = hub.person.clone();
        let mut member = Identity::new("Mo", IdentityRole::Member);
        hub.fx.identities.create(&member).unwrap();
        let (_, at_desk) = pair_device(&hub.fx, &hub.devices, &mut holder, "Desk");
        let (_, ios) = pair_device_as(&hub.fx, &hub.devices, &mut holder, "Phone", "ios_device");
        let (_, members) = pair_device(&hub.fx, &hub.devices, &mut member, "Desk");

        let auth = crate::desk_driver::admins(&hub.fx.state);
        let pairs = served(Pairing {
            auth: Arc::clone(&auth),
            ..world.pairing(desk.clone())
        });
        let app = world.hub.phones.desk_routes(auth).merge(pairs);
        let person = holder.id.to_string();

        let (status, offer) = call(&app, &at_desk, "POST", OFFERS, json!({})).await;
        assert_eq!(status, 200, "{offer}");
        let at = format!("{OFFERS}/{}", offer["id"].as_str().unwrap());
        let (allow, decline) = (format!("{at}/allow"), format!("{at}/decline"));
        let all = "/api/desk/phones/may-run";
        let relay_off = json!({ "choice": "off" });
        let (on, off) = (json!({ "mayRun": true }), json!({ "mayRun": false }));
        let look = json!({ "background": "#111210", "signal": "#C6F24E" });
        let theme = json!({ "chosen": null, "night": look, "day": look });
        let appearance = "/api/desk/appearance";
        for (token, theirs) in [
            (ios.as_str(), true),
            (hub.jwt.as_str(), true),
            (members.as_str(), false),
            ("gateway-token", false),
            ("wfp_none", false),
        ] {
            let phone = paired(desk.store(), &person, true).await.id;
            let phone = format!("/api/desk/phones/{phone}");
            for (method, path, body) in [
                ("GET", OFFERS, &Value::Null),
                ("POST", OFFERS, &json!({})),
                ("POST", OFFERS, &json!({ "startAgain": true })),
                ("GET", at.as_str(), &Value::Null),
                ("POST", allow.as_str(), &on),
                ("POST", decline.as_str(), &Value::Null),
                ("PATCH", phone.as_str(), &on),
                ("PUT", all, &on),
                ("PUT", "/api/desk/phones/relay", &relay_off),
            ] {
                let (status, said) = call(&app, token, method, path, body.clone()).await;
                assert!(matches!(status, 401 | 403), "{method} {path}: {status}");
                assert_eq!(said["code"], "desk_only", "{method} {path}");
            }
            let (status, _) = call(&app, token, "PUT", appearance, theme.clone()).await;
            assert!(matches!(status, 401 | 403), "its theme: {status}");
            for (method, path, body) in [
                ("GET", "/api/desk/phones", &Value::Null),
                ("GET", "/api/desk/phones/relay", &Value::Null),
                ("PATCH", phone.as_str(), &json!({ "name": "Lost" })),
                ("PATCH", phone.as_str(), &off),
                ("PUT", all, &off),
                ("DELETE", phone.as_str(), &Value::Null),
            ] {
                let (status, said) = call(&app, token, method, path, body.clone()).await;
                assert_eq!(status < 300, theirs, "{method} {path}: {status} {said}");
            }
        }
        let (_, said) = call(&app, &at_desk, "GET", &at, Value::Null).await;
        assert_eq!(said["state"], "ready");
        assert_eq!(call(&app, &at_desk, "PUT", all, on).await.0, 204);
        let handed = call(&app, &at_desk, "PUT", appearance, theme).await;
        assert_eq!(handed.0, 204, "{}", handed.1);
        let declined = call(&app, &at_desk, "POST", &decline, Value::Null).await;
        assert_eq!(declined.0, 204);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_left_before_it_was_allowed_cant_be() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let settings = world.settings(world.hub.other.clone());
        let offer = offered(&settings).await;
        drop(scan(&offer, &world.relays[0]).await.unwrap());
        let left = state(&settings, &offer, &["ready", "waiting"]).await;
        assert_eq!(
            (&left["state"], &left["reason"]),
            (&json!("ended"), &json!("phoneLeft"))
        );
        assert!(left["error"].as_str().unwrap().contains("new code"));
        let (status, said) = answer(&settings, &offer, true).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::CONFLICT, &json!("not_waiting"))
        );
    })
    .await;
}

/// A relay that takes no phone's pass keeps each pairing where the phone is
/// paired here and was never sent its pass.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_never_got_its_pass_is_no_phone_and_the_person_sees_it() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let limits = Limits {
            phone_passes: 0,
            ..Limits::default()
        };
        let world = world_with(&config, dir.path(), limits).await;
        let store = world.hub.other.store();
        let settings = world.settings(world.hub.other.clone());
        let half_paired = async || {
            let offer = offered(&settings).await;
            let scanned = scan(&offer, &world.relays[0]).await.unwrap();
            answer(&settings, &offer, true).await;
            soon("the phone to be paired here", async {
                while store.phones(&world.hub.person).await.unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert_eq!(state(&settings, &offer, &[]).await["state"], "allowed");
            (offer, scanned)
        };
        let gone = async |offer: &Value| {
            assert_eq!(state(&settings, offer, &["allowed"]).await["state"], "lost");
            assert!(store.phones(&world.hub.person).await.unwrap().is_empty());
        };

        let desk = world.hub.phones.desk.clone();
        let link = world.link(desk, QUICK, SystemTime::now);
        let killed = tokio::spawn(link.run(CancellationToken::new()));
        let (offer, scanned) = half_paired().await;
        drop(scanned);
        gone(&offer).await;

        let (offer, mut scanned) = half_paired().await;
        killed.abort();
        let _next = world.copy(world.hub.other.clone(), PATIENT, SystemTime::now);
        assert!(scanned.answered().await.is_err());
        gone(&offer).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_is_refused_for_a_reason_the_person_can_act_on() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let desk = || world.hub.other.clone();
        let refused = async |pairing: Pairing, body: Value| {
            let (status, said) = ask(&served(pairing), "POST", OFFERS, body).await;
            (status.as_u16(), said["code"].as_str().map(str::to_string))
        };
        let as_code = |code: &str| Some(code.to_string());

        for (why, code, problem) in [
            (NoRelay::Unset, "no_relay", Value::Null),
            (NoRelay::Malformed, "bad_relay", json!("badAddress")),
        ] {
            let without = || Pairing {
                configured: Err(why),
                ..world.pairing(desk())
            };
            assert_eq!(refused(without(), json!({})).await, (409, as_code(code)));
            let path = "/api/desk/phones/relay";
            let (_, said) = ask(&served(without()), "GET", path, Value::Null).await;
            assert_eq!((&said["relay"], &said["problem"]), (&Value::Null, &problem));
        }
        let nobody_dials = Pairing {
            ready_within: Duration::from_millis(300),
            ..world.pairing(desk())
        };
        assert_eq!(
            refused(nobody_dials, json!({})).await,
            (503, as_code("relay_unreachable"))
        );
        let store = world.hub.other.store();
        assert!(store.phone_passes().await.unwrap().offers.is_empty());

        // Starting again takes the connection from it.
        let notices = Timing {
            renew_every: QUICK.renew_every,
            ..PATIENT
        };
        let _run = world.copy(world.hub.phones.desk.clone(), notices, SystemTime::now);
        let mut phones = Vec::new();
        for _ in 0..8 {
            phones.push(world.pair(false).await);
        }
        assert_eq!(
            refused(world.pairing(desk()), json!({})).await,
            (409, as_code("too_many_phones"))
        );

        // Its keys are gone, so the phones are of no use to anyone.
        let vault = world.hub.phones.state.vault.as_deref().unwrap();
        for lost in [None, Some("not keys")] {
            match lost {
                None => assert!(vault.delete(DESK_PHONE_KEYS).unwrap()),
                Some(unreadable) => vault.set(DESK_PHONE_KEYS, unreadable).unwrap(),
            }
            assert_eq!(
                refused(world.pairing(desk()), json!({})).await,
                (409, as_code("keys_lost"))
            );
            assert_eq!(vault.get(DESK_PHONE_KEYS).as_deref(), lost, "left as it is");
            let settings = world.settings(desk());
            let again = json!({ "startAgain": true });
            let (status, offer) = ask(&settings, "POST", OFFERS, again).await;
            assert_eq!(status, StatusCode::OK, "{offer}");
            assert!(store.phones(&world.hub.person).await.unwrap().is_empty());
            assert_ne!(read::<RoomId>(&offer["code"]["room"]), world.room);
            let scanned = scan(&offer, &world.relays[0]).await.unwrap();
            answer(&settings, &offer, true).await;
            answers(&scanned.paired().await.1).await;
        }
    })
    .await;
}
