//! Pairing a phone, from the code on the person's screen to its first
//! request.

use axum::http::{HeaderMap, StatusCode};
use axum::Router;
use workforce_common::vault_scope::DESK_PHONE_KEYS;
use workforce_desk::Authorize;
use workforce_phone_link::Introduction;

use super::*;
use crate::desk_phones::pairing::{served, Pairing};
use crate::desk_phones::tests::ask;
use crate::log_testing::{runtime, Lines};

/// Someone signed in, who holds the hub or doesn't.
struct Person {
    id: String,
    holds: bool,
}

#[async_trait::async_trait]
impl Authorize for Person {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Ok(Some(self.id.clone()))
    }

    async fn authorize_holder(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        match self.holds {
            true => Ok(Some(self.id.clone())),
            false => Err(StatusCode::FORBIDDEN),
        }
    }
}

impl World {
    /// The person's Settings, on a copy of the hub whose Desk is `desk`.
    fn settings(&self, desk: Desk) -> Router {
        served(self.pairing(desk))
    }

    fn pairing(&self, desk: Desk) -> Pairing {
        Pairing {
            phones: self.phones(desk),
            relay: Some(ADDRESS.parse().unwrap()),
            auth: Arc::new(Person {
                id: self.hub.person.clone(),
                holds: true,
            }),
            ready_within: Duration::from_secs(20),
        }
    }
}

const OFFERS: &str = "/api/desk/phones/offers";

async fn offered(settings: &Router) -> Value {
    let (status, said) = ask(settings, "POST", OFFERS, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{said}");
    said
}

/// How far the offer has come once it is no longer as `not` says.
async fn state(settings: &Router, offer: &Value, not: &[&str]) -> Value {
    let path = format!("{OFFERS}/{}", offer["id"].as_str().unwrap());
    soon("the offer to come further", async {
        loop {
            let (status, said) = ask(settings, "GET", &path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{said}");
            if !not.contains(&said["state"].as_str().unwrap()) {
                return said;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
}

async fn answer(settings: &Router, offer: &Value, yes: bool) -> (StatusCode, Value) {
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

fn read<T: serde::de::DeserializeOwned>(from: &Value) -> T {
    serde_json::from_value(from.clone()).unwrap()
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
    let (id, secret): (Uuid, Secret) = (read(&code["offer"]), read(&code["secret"]));
    let keys = LinkKeys::generate().unwrap();
    let tape = Tape::default();
    let opening = Opening::offer(room, id, &secret);
    let mut way = dial(relay.public, &opening, &tape).await;
    let access = Access::Offer {
        offer: id,
        secret,
        introduction: Introduction::new("Pocket", None),
    };
    let mut link = Connection::dial(&room, &keys, &computer, &access, &hello()).unwrap();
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
            json!({ "relay": ADDRESS, "connected": true, "problem": null })
        );

        let scanned = scan(&offer, &world.relays[1]).await.unwrap();
        assert_eq!(
            state(&settings, &offer, &["ready"]).await,
            json!({ "state": "waiting", "name": "Pocket", "words": scanned.words })
        );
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

        let secret = offer["code"]["secret"].as_str().unwrap();
        let kept: Secret = read(&offer["code"]["secret"]);
        let hex: String = kept
            .offer_key()
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let client = PostgresPool::from_config_with_session_init(&config, &[])
            .unwrap()
            .get()
            .await
            .unwrap();
        for table in ["desk.desk_phone_pairings", "phone_relay.relay_passes"] {
            for row in client
                .query(&format!("SELECT t::text FROM {table} t"), &[])
                .await
                .unwrap()
            {
                let row: &str = row.get(0);
                assert!(!row.contains(secret) && !row.contains(&hex), "{table}");
            }
        }
        assert!(!holds(&phone.tape.lock(), secret));
        let logged = lines.text();
        assert!(logged.contains("a phone was paired"));
        let pass = json!(phone.pass);
        for hidden in [secret, &hex, pass.as_str().unwrap()] {
            assert!(!logged.contains(hidden));
        }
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
async fn a_phone_that_left_before_it_was_allowed_cant_be() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let _run = world.run();
        let settings = world.settings(world.hub.other.clone());
        let offer = offered(&settings).await;
        drop(scan(&offer, &world.relays[0]).await.unwrap());
        let left = state(&settings, &offer, &["ready", "waiting"]).await;
        assert_eq!(left["state"], "ended");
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
        let _next = world.copy(world.hub.other.clone(), QUICK, SystemTime::now);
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

        let stranger = Pairing {
            auth: Arc::new(Person {
                id: world.hub.person.clone(),
                holds: false,
            }),
            ..world.pairing(desk())
        };
        assert_eq!(refused(stranger, json!({})).await.0, 403);
        let no_relay = Pairing {
            relay: None,
            ..world.pairing(desk())
        };
        assert_eq!(
            refused(no_relay, json!({})).await,
            (409, as_code("no_relay"))
        );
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

        let _run = world.run();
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
