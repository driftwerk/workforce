//! Who may change a team: its creator, a manager or an admin.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use uuid::Uuid;

use workforce_hub::agent_registry::AgentRegistry;
use workforce_hub::gateway::{router, GatewayState};
use workforce_identity::sqlite::SqliteIdentityStore;
use workforce_identity::store::IdentityStore;
use workforce_identity::team::{Team, TeamStore};
use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};

use crate::support::{send, token_for, GatewayParts, GATEWAY_TOKEN};

/// A team with one ordinary member and two people asking to join.
struct Fixture {
    state: Arc<GatewayState>,
    store: Arc<SqliteIdentityStore>,
    creator: Identity,
    member: Identity,
    applicant: Identity,
    rejected: Identity,
    team: Team,
}

impl Fixture {
    fn new() -> Self {
        let store = Arc::new(SqliteIdentityStore::in_memory().unwrap());
        let [creator, member, applicant, rejected] = ["Creator", "Member", "Applicant", "Rejected"]
            .map(|name| {
                let person = Identity::new(name, IdentityRole::Member);
                store.create(&person).unwrap();
                person
            });
        let mut team = Team::new("Ops", creator.id);
        team.add_member(member.id);
        team.request_join(applicant.id);
        team.request_join(rejected.id);
        store.create_team(&team).unwrap();
        let state = GatewayParts {
            teams: Some(store.clone()),
            ..GatewayParts::new(
                AgentRegistry::from_parts(HashMap::new(), "default".into()),
                store.clone(),
                std::path::PathBuf::from("/tmp/team-routes-test-skills"),
            )
        }
        .state();
        Self {
            state,
            store,
            creator,
            member,
            applicant,
            rejected,
            team,
        }
    }

    fn person(&self, name: &str, role: IdentityRole) -> Identity {
        let person = Identity::new(name, role);
        self.store.create(&person).unwrap();
        person
    }

    /// Every change to the team, each allowed after the ones before it.
    fn changes(&self, newcomer: Uuid) -> Vec<(&'static str, String, Option<Value>)> {
        let team = format!("/api/identity/teams/{}", self.team.id);
        let request = |person: &Identity| format!("{team}/join-requests/{}", person.id);
        vec![
            ("PUT", team.clone(), Some(json!({ "name": "Renamed" }))),
            (
                "POST",
                format!("{team}/members"),
                Some(json!({ "identity_id": newcomer.to_string() })),
            ),
            ("DELETE", format!("{team}/members/{}", self.member.id), None),
            ("POST", format!("{}/reject", request(&self.rejected)), None),
            (
                "POST",
                format!("{}/approve", request(&self.applicant)),
                None,
            ),
            ("DELETE", team.clone(), None),
        ]
    }

    async fn call(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> StatusCode {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        send(router(Arc::clone(&self.state)), request).await.0
    }

    async fn assert_refused(&self, caller: &Identity) {
        for (method, path, body) in self.changes(caller.id) {
            assert_eq!(
                self.call(&token_for(caller), method, &path, body.as_ref())
                    .await,
                StatusCode::FORBIDDEN,
                "{} {method} {path}",
                caller.display_name
            );
        }
        let kept = self.store.get_team(self.team.id).unwrap().unwrap();
        assert_eq!(kept.name, "Ops");
        assert_eq!(kept.members, self.team.members);
        assert_eq!(kept.join_requests.len(), 2);
    }

    async fn assert_managed_with(&self, token: &str) {
        let newcomer = self.person("Newcomer", IdentityRole::Member);
        for (method, path, body) in self.changes(newcomer.id) {
            assert_eq!(
                self.call(token, method, &path, body.as_ref()).await,
                StatusCode::OK,
                "{method} {path}"
            );
        }
        assert!(self.store.get_team(self.team.id).unwrap().is_none());
    }
}

#[tokio::test]
async fn someone_outside_the_team_changes_nothing_of_it() {
    let fx = Fixture::new();
    fx.assert_refused(&fx.person("Outsider", IdentityRole::Member))
        .await;
}

#[tokio::test]
async fn an_ordinary_member_changes_nothing_of_the_team() {
    let fx = Fixture::new();
    fx.assert_refused(&fx.member).await;
}

#[tokio::test]
async fn an_applicant_decides_nothing_about_their_own_request() {
    let fx = Fixture::new();
    fx.assert_refused(&fx.applicant).await;
}

#[tokio::test]
async fn a_suspended_creator_manager_or_admin_changes_nothing_of_the_team() {
    let fx = Fixture::new();
    let creator = fx.creator.clone().with_status(IdentityStatus::Suspended);
    fx.store.update(&creator).unwrap();
    fx.assert_refused(&creator).await;
    for role in [IdentityRole::Manager, IdentityRole::SystemAdmin] {
        let suspended = Identity::new("Suspended", role).with_status(IdentityStatus::Suspended);
        fx.store.create(&suspended).unwrap();
        fx.assert_refused(&suspended).await;
    }
}

#[tokio::test]
async fn an_unsigned_caller_changes_nothing_of_the_team() {
    let fx = Fixture::new();
    for (method, path, body) in fx.changes(fx.applicant.id) {
        assert_eq!(
            fx.call("not-a-token", method, &path, body.as_ref()).await,
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn the_creator_a_manager_an_admin_and_the_hub_s_own_token_manage_the_team() {
    let fx = Fixture::new();
    fx.assert_managed_with(&token_for(&fx.creator)).await;
    for role in [IdentityRole::Manager, IdentityRole::SystemAdmin] {
        let fx = Fixture::new();
        let caller = fx.person("Caller", role);
        fx.assert_managed_with(&token_for(&caller)).await;
    }
    Fixture::new().assert_managed_with(GATEWAY_TOKEN).await;
}

#[tokio::test]
async fn a_manager_who_asked_to_join_may_approve_themselves() {
    let fx = Fixture::new();
    let manager = fx.person("Manager", IdentityRole::Manager);
    let mut team = fx.team.clone();
    team.request_join(manager.id);
    fx.store.update_team(&team).unwrap();
    let path = format!(
        "/api/identity/teams/{}/join-requests/{}/approve",
        team.id, manager.id
    );
    assert_eq!(
        fx.call(&token_for(&manager), "POST", &path, None).await,
        StatusCode::OK
    );
    let team = fx.store.get_team(team.id).unwrap().unwrap();
    assert!(team.has_member(manager.id));
}

#[tokio::test]
async fn only_a_pending_request_is_approved() {
    let fx = Fixture::new();
    let stranger = fx.person("Stranger", IdentityRole::Member);
    let path = format!(
        "/api/identity/teams/{}/join-requests/{}/approve",
        fx.team.id, stranger.id
    );
    assert_eq!(
        fx.call(&token_for(&fx.creator), "POST", &path, None).await,
        StatusCode::NOT_FOUND
    );
    let team = fx.store.get_team(fx.team.id).unwrap().unwrap();
    assert!(!team.has_member(stranger.id));
}

#[tokio::test]
async fn a_member_creates_a_team_only_as_themselves() {
    let fx = Fixture::new();
    let manager = fx.person("Manager", IdentityRole::Manager);
    let create = |caller: &Identity, creator: &Identity| {
        let token = token_for(caller);
        let body = json!({ "name": "New", "creator_id": creator.id.to_string() });
        let fx = &fx;
        async move {
            fx.call(&token, "POST", "/api/identity/teams", Some(&body))
                .await
        }
    };
    assert_eq!(create(&fx.member, &fx.creator).await, StatusCode::FORBIDDEN);
    assert_eq!(fx.store.list_teams().unwrap().len(), 1);
    assert_eq!(create(&fx.member, &fx.member).await, StatusCode::OK);
    assert_eq!(create(&manager, &fx.member).await, StatusCode::OK);
}
