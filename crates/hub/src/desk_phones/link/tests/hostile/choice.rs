//! The person chooses another relay, or none: their own is one that does as
//! it likes.

use workforce_phone_link::envelope::RelayAddress;

use super::*;

const RELAY: &str = "/api/desk/phones/relay";
const OWN: &str = "https://192.168.1.20:8443";

async fn choose(settings: &Router, choice: Value) -> (StatusCode, Value) {
    ask(settings, "PUT", RELAY, choice).await
}

fn own(relay: &str) -> Value {
    json!({ "choice": "own", "relay": relay })
}

impl World {
    /// Runs a copy of the hub that follows the person's choice, whose own
    /// settings name `configured`, and to which any other relay is `relay`.
    fn following(&self, desk: Desk, configured: Configured, relay: &Relay) -> CancellationToken {
        let (front, other) = (self.front.at, relay.0.local_addr().unwrap());
        let phones = self.phones(desk);
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        tokio::spawn(async move {
            let link = |relay: RelayAddress| {
                let at = match relay.as_str() {
                    ADDRESS => front,
                    _ => other,
                };
                Link {
                    phones: Arc::clone(&phones),
                    url: format!("ws://{at}{COMPUTER_PATH}"),
                    relay,
                    configured: configured.clone(),
                    timing: PATIENT,
                    wall: SystemTime::now,
                }
            };
            let store = phones.desk.store();
            follow(store, &configured, PATIENT.look_every, link, cancel).await;
        });
        stop
    }

    fn dialed(&self) -> usize {
        self.front.came.load(Ordering::SeqCst)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_copy_follows_the_relay_chosen_on_any_and_a_phone_comes_back_with_it() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let phone = world.pair(true).await;
        let desks = [world.hub.phones.desk.clone(), world.hub.other.clone()];
        let _copies = desks.map(|desk| world.following(desk, configured(), &relay));
        let settings = world.settings(world.hub.other.clone());
        let mut on_link = phone.let_in(&world.relays[0]).await;
        let offer = offered(&settings).await;

        let (status, said) = choose(&settings, own(ADDRESS)).await;
        assert_eq!((status, &said["choice"]), (StatusCode::OK, &json!("own")));
        answers(&on_link).await;
        assert_eq!(state(&settings, &offer, &[]).await["state"], "ready");

        let (status, said) = choose(&settings, own(OWN)).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        assert_eq!(
            (&said["choice"], &said["default"], &said["relay"]),
            (&json!("own"), &json!(ADDRESS), &json!(OWN))
        );
        assert_eq!(said["phonesAffected"], 1);
        let over = state(&settings, &offer, &[]).await;
        assert_eq!(
            (&over["state"], &over["reason"]),
            (&json!("ended"), &json!("relayChanged"))
        );
        let hold = relay.entered(Vec::new()).await;
        on_link.over().await;

        // What one relay asked for is nothing to another.
        hold.close(Reason::TooManyNew).await;
        choose(&settings, json!({ "choice": "default" })).await;
        let mut on_link = phone.let_in(&world.relays[0]).await;
        answers(&on_link).await;

        let (_, said) = choose(&settings, json!({ "choice": "off" })).await;
        assert_eq!(
            (&said["choice"], &said["relay"], &said["phonesAffected"]),
            (&json!("off"), &Value::Null, &json!(0))
        );
        on_link.over().await;
        let dialed = world.dialed();
        world.pair(true).await;
        assert!(relay.is_left_alone_for(Duration::from_secs(2)).await);
        assert_eq!(world.dialed(), dialed);
        let (status, said) = ask(&settings, "POST", OFFERS, json!({})).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::CONFLICT, &json!("no_relay"))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_names_the_relay_that_took_it_and_is_over_when_another_is_chosen() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let desk = world.hub.other.clone();
        let _copy = world.following(desk.clone(), Err(NoRelay::Unset), &relay);
        let settings = served(Pairing {
            configured: Err(NoRelay::Unset),
            ..world.pairing(desk)
        });
        let (_, said) = choose(&settings, own(OWN)).await;
        assert_eq!(
            (&said["default"], &said["relay"]),
            (&Value::Null, &json!(OWN))
        );
        let (mut hold, offer) = relay.coded(&settings).await;
        assert_eq!(offer["code"]["relay"], OWN);

        let changes = async {
            while !matches!(hold.told().await, FromComputer::Offer { .. }) {}
            choose(&settings, json!({ "choice": "off" })).await;
        };
        let refused = ask(&settings, "POST", OFFERS, json!({}));
        let ((status, said), ()) = tokio::join!(refused, changes);
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::NOT_FOUND, &json!("no_offer"))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_that_isnt_chosen_is_never_dialed_nor_one_when_the_choice_cant_be_read() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let relay = Relay::new().await;
        let phone = world.pair(true).await;
        let settings = world.settings(world.hub.other.clone());
        choose(&settings, own(OWN)).await;
        // A copy that hasn't heard of it.
        let late = world.run();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(world.dialed(), 0);

        let unreadable = own("http://relay.example.com");
        let store = world.hub.other.store();
        store
            .put_setting("phones.relay", &unreadable)
            .await
            .unwrap();
        let _copy = world.following(world.hub.other.clone(), configured(), &relay);
        assert!(relay.is_left_alone_for(Duration::from_secs(2)).await);
        assert_eq!(world.dialed(), 0);
        let unread = async |code: &str| {
            for (method, path) in [("GET", RELAY), ("POST", OFFERS)] {
                let (status, said) = ask(&settings, method, path, json!({})).await;
                assert_eq!(
                    (status, &said["code"]),
                    (StatusCode::SERVICE_UNAVAILABLE, &json!(code)),
                    "{method} {path}"
                );
            }
        };
        unread("relay_unread").await;
        let pool = build_pool(&config).unwrap();
        let client = pool.get().await.unwrap();
        let renamed = async |from: &str, to: &str| {
            let rename = format!("ALTER TABLE {from} RENAME TO {to}");
            client.execute(&rename, &[]).await.unwrap();
        };
        renamed("settings", "settings_away").await;
        unread("unavailable").await;
        renamed("settings_away", "settings").await;

        late.cancel();
        let (status, _) = choose(&settings, json!({ "choice": "default" })).await;
        assert_eq!(status, StatusCode::OK);
        answers(&phone.let_in(&world.relays[0]).await).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_own_relay_is_an_https_host_wherever_it_is() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let world = world(&config, dir.path()).await;
        let settings = world.settings(world.hub.other.clone());
        for bad in [
            Value::Null,
            json!(""),
            json!("relay.example.com"),
            json!("http://relay.example.com"),
            json!("wss://relay.example.com"),
            json!("https://sam@relay.example.com"),
            json!("https://relay.example.com/here"),
            json!("https://relay.example.com?room=1"),
            json!("https://relay.example.com#here"),
        ] {
            let choice = json!({ "choice": "own", "relay": bad });
            let (status, said) = choose(&settings, choice).await;
            assert_eq!(
                (status, &said["code"]),
                (StatusCode::BAD_REQUEST, &json!("bad_relay")),
                "{bad}"
            );
        }
        let (_, said) = ask(&settings, "GET", RELAY, Value::Null).await;
        assert_eq!(said["choice"], "default");
        for (typed, kept) in [
            (OWN, OWN),
            ("https://Relay.Home/", "https://relay.home"),
            ("https://localhost", "https://localhost"),
            ("https://[::1]:8443", "https://[::1]:8443"),
        ] {
            let (status, said) = choose(&settings, own(typed)).await;
            assert_eq!((status, &said["relay"]), (StatusCode::OK, &json!(kept)));
        }
    })
    .await;
}
