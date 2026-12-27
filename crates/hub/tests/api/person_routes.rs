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
