//! What an admin changes of a person, while another hub changes them too.

use std::collections::HashMap;
use std::sync::Arc;

use reqwest::StatusCode;
use serde_json::{json, Value};
use workforce_hub::agent_registry::AgentRegistry;
use workforce_hub::meanwhile::Meanwhile;
use workforce_identity::sqlite::SqliteIdentityStore;
use workforce_identity::store::IdentityStore;
use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};

use crate::support::{serve, token_for, GatewayParts};

/// [`asked_of`] a SQLite store.
async fn asked(
    method: reqwest::Method,
    route: &str,
    body: Value,
    other: fn(&mut Identity),
) -> (StatusCode, Identity) {
    let store = Arc::new(SqliteIdentityStore::in_memory().unwrap());
    asked_of(store, method, route, body, other).await
}

/// What an admin was answered who asked `route` with `body`, another hub doing
/// `other` to Sam as it was asked, and Sam after.
async fn asked_of(
    store: Arc<dyn IdentityStore>,
    method: reqwest::Method,
    route: &str,
    body: Value,
    other: fn(&mut Identity),
) -> (StatusCode, Identity) {
    let admin = Identity::new("Admin", IdentityRole::SystemAdmin);
    let sam = Identity::new("Sam", IdentityRole::Member)
        .with_linked_id("slack", "U1")
        .with_linked_id("ios_device:old", "old");
    store.create(&admin).unwrap();
    store.create(&sam).unwrap();
    let id = sam.id;
    let meanwhile = Meanwhile::new(Arc::clone(&store), move |store| {
        let edit = &mut |who: &mut Identity| {
            other(who);
            Ok(true)
        };
        store.change(id, edit).unwrap().unwrap();
    });
    let skills = tempfile::tempdir().unwrap();
    let addr = serve(
        GatewayParts::new(
            AgentRegistry::from_parts(HashMap::new(), "default".into()),
            Arc::new(meanwhile),
            skills.path().to_path_buf(),
        )
        .state(),
    )
    .await;
    let answer = reqwest::Client::new()
        .request(method, format!("http://{addr}/api/identities/{id}{route}"))
        .bearer_auth(token_for(&admin))
        .json(&body)
        .send()
        .await
        .unwrap();
    (answer.status(), store.get_by_id(id).unwrap().unwrap())
}

/// Sam, once an admin has [`asked`] and it was done.
async fn after(
    method: reqwest::Method,
    route: &str,
    body: Value,
    other: fn(&mut Identity),
) -> Identity {
    let (status, sam) = asked(method, route, body, other).await;
    assert!(status.is_success(), "{status}");
    sam
}

fn relink(who: &mut Identity) {
    who.linked_ids.remove("ios_device:old");
    who.link_id("ios_device:new", "new");
}

fn assert_relinked(who: &Identity) {
    let mut held: Vec<_> = who.linked_ids.keys().map(String::as_str).collect();
    held.sort_unstable();
    assert_eq!(held, ["ios_device:new", "slack"]);
}

#[tokio::test]
async fn a_name_and_links_changed_together() {
    let body = json!({ "display_name": "Samira" });
    let sam = after(reqwest::Method::PUT, "", body, relink).await;
    assert_eq!(sam.display_name, "Samira");
    assert_relinked(&sam);
}

#[tokio::test]
async fn one_link_changed_beside_others() {
    let body = json!({ "link_changes": { "jira": "J1", "slack": null } });
    let sam = after(reqwest::Method::PUT, "", body, relink).await;
    let expected = [("ios_device:new", "new"), ("jira", "J1")];
    let expected = expected.map(|(key, id)| (key.to_string(), id.to_string()));
    assert_eq!(sam.linked_ids, HashMap::from(expected));
}

#[tokio::test]
async fn every_link_given_at_once() {
    let body = json!({ "linked_ids": { "jira": "J1" } });
    let sam = after(reqwest::Method::PUT, "", body, |_| {}).await;
    let expected = HashMap::from([("jira".to_string(), "J1".to_string())]);
    assert_eq!(sam.linked_ids, expected);
}

#[tokio::test]
async fn links_given_both_ways() {
    let body = json!({
        "display_name": "Samira",
        "linked_ids": { "jira": "J1" },
        "link_changes": { "slack": null },
    });
    let (status, sam) = asked(reqwest::Method::PUT, "", body, relink).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(sam.display_name, "Sam");
    assert_eq!(sam.linked_ids.len(), 2);
}

#[tokio::test]
async fn a_password_set_beside_a_suspension() {
    let body = json!({ "password": "a long password" });
    let sam = after(reqwest::Method::POST, "/set-password", body, |who| {
        relink(who);
        who.status = IdentityStatus::Suspended;
    })
    .await;
    assert!(sam.password_hash.is_some());
    assert_eq!(sam.status, IdentityStatus::Suspended);
    assert_relinked(&sam);
}

#[tokio::test]
async fn an_account_given_beside_other_changes() {
    let body = json!({ "email": "sam@example.com", "role": "manager" });
    let sam = after(reqwest::Method::POST, "/elevate", body, |who| {
        relink(who);
        who.display_name = "Samira".into();
    })
    .await;
    assert_eq!(sam.email.as_deref(), Some("sam@example.com"));
    assert_eq!(sam.role, IdentityRole::Manager);
    assert_eq!(sam.display_name, "Samira");
    assert_relinked(&sam);
}

#[cfg(feature = "postgres")]
async fn changed_in_postgres(method: reqwest::Method, route: &str, body: Value) {
    use workforce_identity::postgres::PostgresIdentityStore;

    workforce_postgres::test_support::with_test_database(|config| async move {
        let store = PostgresIdentityStore::new(&config).await.unwrap();
        let (status, sam) = asked_of(store, method, route, body, relink).await;
        assert!(status.is_success(), "{status}");
        assert_relinked(&sam);
    })
    .await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_name_changed_beside_links_in_postgres() {
    let body = json!({ "display_name": "Samira" });
    changed_in_postgres(reqwest::Method::PUT, "", body).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_password_set_beside_links_in_postgres() {
    let body = json!({ "password": "a long password" });
    changed_in_postgres(reqwest::Method::POST, "/set-password", body).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn an_account_given_beside_links_in_postgres() {
    let body = json!({ "email": "sam@example.com", "role": "manager" });
    changed_in_postgres(reqwest::Method::POST, "/elevate", body).await;
}

/// A hub of `people`, and an admin of theirs to ask it to change them.
struct AdminsHub {
    address: std::net::SocketAddr,
    token: String,
    _skills: tempfile::TempDir,
}

impl AdminsHub {
    async fn of(people: Arc<dyn IdentityStore>) -> Self {
        let admin = Identity::new("Admin", IdentityRole::SystemAdmin);
        people.create(&admin).unwrap();
        let skills = tempfile::tempdir().unwrap();
        let address = serve(
            GatewayParts::new(
                AgentRegistry::from_parts(HashMap::new(), "default".into()),
                people,
                skills.path().to_path_buf(),
            )
            .state(),
        )
        .await;
        Self {
            address,
            token: token_for(&admin),
            _skills: skills,
        }
    }

    async fn put(&self, who: &Identity, body: Value) -> (StatusCode, Value) {
        let answer = reqwest::Client::new()
            .put(format!("http://{}/api/identities/{}", self.address, who.id))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        (answer.status(), answer.json().await.unwrap())
    }
}

/// `name`, holding the device `d` under `key`.
fn holder(name: &str, key: &str) -> Identity {
    Identity::new(name, IdentityRole::Member).with_linked_id(key, "d")
}

fn kept(store: &dyn IdentityStore, who: &Identity) -> Identity {
    store.get_by_id(who.id).unwrap().unwrap()
}

#[tokio::test]
async fn a_device_someone_else_holds_is_not_added() {
    for (held, added) in [
        ("ios_device:d", "ios_device:d"),
        ("ios_device", "ios_device:d"),
        ("ios_device:d", "desktop_device"),
        ("desk:d", "ios_device:d"),
    ] {
        for field in ["link_changes", "linked_ids"] {
            let store = Arc::new(SqliteIdentityStore::in_memory().unwrap());
            let alex = holder("Alex", held);
            let sam = Identity::new("Sam", IdentityRole::Member).with_linked_id("slack", "U1");
            store.create(&alex).unwrap();
            store.create(&sam).unwrap();
            let hub = AdminsHub::of(store.clone()).await;

            let mut body = json!({ "display_name": "Samira" });
            body[field] = json!({ added: "d" });
            let (status, answer) = hub.put(&sam, body).await;

            assert_eq!(status, StatusCode::CONFLICT, "{held} {added} {field}");
            let why = answer["error"].as_str().unwrap();
            assert!(why.contains("linked to someone else"), "{why}");
            let now = kept(store.as_ref(), &sam);
            assert_eq!(now.display_name, "Sam");
            assert_eq!(now.linked_ids, sam.linked_ids);
            assert_eq!(kept(store.as_ref(), &alex).linked_ids, alex.linked_ids);
        }
    }
}

#[tokio::test]
async fn a_device_two_already_share_stays_editable() {
    let store = Arc::new(SqliteIdentityStore::in_memory().unwrap());
    let alex = holder("Alex", "ios_device:d");
    let sam = holder("Sam", "ios_device:d");
    store.create(&alex).unwrap();
    store.create(&sam).unwrap();
    let hub = AdminsHub::of(store.clone()).await;

    for body in [
        json!({ "display_name": "Samira" }),
        json!({ "link_changes": { "ios_device:d": "d" } }),
        json!({ "linked_ids": { "ios_device:d": "d" } }),
        json!({ "link_changes": { "ios_device:d": null, "ios_device": null } }),
    ] {
        let (status, answer) = hub.put(&sam, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}: {answer}");
    }
    assert!(kept(store.as_ref(), &sam).linked_ids.is_empty());
    assert_eq!(kept(store.as_ref(), &alex).linked_ids, alex.linked_ids);
}

#[tokio::test]
async fn a_device_removed_from_one_can_be_added_to_another() {
    let store = Arc::new(SqliteIdentityStore::in_memory().unwrap());
    let alex = holder("Alex", "ios_device:d");
    let sam = Identity::new("Sam", IdentityRole::Member);
    store.create(&alex).unwrap();
    store.create(&sam).unwrap();
    let hub = AdminsHub::of(store.clone()).await;

    let removed = json!({ "link_changes": { "ios_device:d": null } });
    assert_eq!(hub.put(&alex, removed).await.0, StatusCode::OK);
    let added = json!({ "link_changes": { "ios_device:d": "d" } });
    assert_eq!(hub.put(&sam, added).await.0, StatusCode::OK);

    assert_eq!(kept(store.as_ref(), &sam).linked_ids["ios_device:d"], "d");
}

/// Two admins' edits add one device, or one Slack account, to two people at
/// once, over and over.
async fn added_to_two_at_once(store: Arc<dyn IdentityStore>) {
    let hub = AdminsHub::of(store.clone()).await;
    for round in 0..8 {
        let device = format!("d{round}");
        let sam = Identity::new("Sam", IdentityRole::Member);
        let alex = Identity::new("Alex", IdentityRole::Member);
        store.create(&sam).unwrap();
        store.create(&alex).unwrap();
        let link = match round % 2 {
            0 => (format!("ios_device:{device}"), device),
            _ => ("slack".to_string(), format!("U{round}")),
        };
        let body = json!({ "link_changes": { link.0: link.1 } });

        let (first, second) = tokio::join!(hub.put(&sam, body.clone()), hub.put(&alex, body));

        let mut answered = [first.0, second.0];
        answered.sort_unstable();
        assert_eq!(answered, [StatusCode::OK, StatusCode::CONFLICT]);
        let held = [&sam, &alex].map(|who| kept(store.as_ref(), who).linked_ids.len());
        assert_eq!(held.iter().sum::<usize>(), 1, "{held:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_added_to_two_at_once() {
    added_to_two_at_once(Arc::new(SqliteIdentityStore::in_memory().unwrap())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_device_added_to_two_at_once_in_postgres() {
    use workforce_identity::postgres::PostgresIdentityStore;

    workforce_postgres::test_support::with_test_database(|config| async move {
        added_to_two_at_once(PostgresIdentityStore::new(&config).await.unwrap()).await;
    })
    .await;
}

#[tokio::test]
async fn a_device_is_not_added_while_its_holder_cannot_be_told() {
    const STORED: &str = r#"{"ios_device:d":"d","slack":5}"#;
    let data = tempfile::tempdir().unwrap();
    let path = data.path().join("people.db");
    let store = Arc::new(SqliteIdentityStore::new(path.clone()).unwrap());
    let alex = Identity::new("Alex", IdentityRole::Member);
    let sam = Identity::new("Sam", IdentityRole::Member);
    store.create(&alex).unwrap();
    store.create(&sam).unwrap();
    let hub = AdminsHub::of(store.clone()).await;
    rusqlite::Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE identities SET linked_ids = ?1 WHERE id = ?2",
            [STORED, &alex.id.to_string()],
        )
        .unwrap();

    let added = json!({ "link_changes": { "ios_device:d": "d" } });
    let (status, _) = hub.put(&sam, added).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(kept(store.as_ref(), &sam).linked_ids.is_empty());
}

#[tokio::test]
async fn a_link_given_away_meanwhile_is_not_added() {
    let store: Arc<dyn IdentityStore> = Arc::new(SqliteIdentityStore::in_memory().unwrap());
    let kim = Identity::new("Kim", IdentityRole::Member);
    let sam = Identity::new("Sam", IdentityRole::Member);
    store.create(&kim).unwrap();
    store.create(&sam).unwrap();
    let to = kim.id;
    let meanwhile = Meanwhile::new(Arc::clone(&store), move |store| {
        store
            .change_links(to, &|links| {
                links.insert("slack".into(), "U1".into());
            })
            .unwrap();
    });
    let hub = AdminsHub::of(Arc::new(meanwhile)).await;

    let added = json!({ "link_changes": { "slack": "U1" } });
    let (status, answer) = hub.put(&sam, added).await;

    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(kept(store.as_ref(), &sam).linked_ids.is_empty());
}
