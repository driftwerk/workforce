//! `/api/desk/knows`: what each agent knows of the work in Desk ("What they
//! see"), as the person sets it. The rules are read and changed, and what an
//! agent holds is deleted or kept, by the person who holds this hub alone
//! (`authorize_holder`): never an agent or a session, nor the hub's own
//! token, so no agent can widen what it, or another, is told. Desk reads
//! them over its paired path as the person, whose device is no system
//! administrator's token: the plain `authorize` would refuse it.
//!
//! - `GET /api/desk/knows`: every rule that has been set.
//! - `GET /api/desk/knows/{hub}/{agent}`: one agent's rule (its own work
//!   alone until one is set), what it holds outside it, what was shared
//!   with it today, by kind, and why its share can't go now, if it can't.
//! - `PUT /api/desk/knows/{hub}/{agent}` `{places, transcripts, digest}`:
//!   keeps the rule, and answers what the agent holds that it no longer
//!   covers. Nothing more of that is shared meanwhile.
//! - `PUT /api/desk/knows/{hub}/{agent}/hand` `{on}`: whether the agent may
//!   hand the person's boss requests, logged; the rule as it is then.
//! - `GET /api/desk/knows/{hub}/{agent}/requests`: what it holds for their
//!   word on that, in their own words.
//! - `POST /api/desk/knows/{hub}/{agent}/held` `{choice: "delete"|"keep"}`:
//!   the person's choice for it, logged.
//! - `GET /api/desk/knows/{hub}/{agent}/log`: the rule's changes and the
//!   choices, newest first: counts and places, never content.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::Authorize;
use crate::knows::{agent_key_ok, Digest, Rule};
use crate::service::{Desk, DeskError};

struct KnowsApi {
    desk: Desk,
    auth: Arc<dyn Authorize>,
}

type S = State<Arc<KnowsApi>>;

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn failed(e: DeskError) -> Response {
    match e {
        DeskError::Invalid(why) => error(StatusCode::BAD_REQUEST, why),
        e => {
            tracing::error!(error = %e, "desk knows request failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Desk couldn't read what its agents see.",
            )
        }
    }
}

/// The agent a path names, as rules are kept by.
fn agent_of(hub: &str, agent: &str) -> Option<String> {
    let key = format!("{hub}/{agent}");
    agent_key_ok(&key).then_some(key)
}

fn not_an_agent() -> Response {
    error(StatusCode::BAD_REQUEST, "That isn't an agent.")
}

async fn rules(State(s): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
        return error(status, "Only you can see what an agent sees.");
    }
    match s.desk.knows_rules().await {
        Ok(rules) => Json(json!({ "rules": rules })).into_response(),
        Err(e) => failed(e),
    }
}

async fn rule(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((hub, agent)): Path<(String, String)>,
) -> Response {
    if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
        return error(status, "Only you can see what an agent sees.");
    }
    let Some(agent) = agent_of(&hub, &agent) else {
        return not_an_agent();
    };
    let view = match s.desk.knows_rule(&agent).await {
        Ok(v) => v,
        Err(e) => return failed(e),
    };
    let kept = match s.desk.store().knows_rule(&agent).await {
        Ok(k) => k.map(|k| k.rule).unwrap_or_default(),
        Err(e) => return failed(DeskError::Internal(e)),
    };
    let outside = match s.desk.knows_outside(&agent, &kept).await {
        Ok((_, count)) => count,
        Err(e) => return failed(e),
    };
    let today = match s
        .desk
        .store()
        .knows_shared_since(&agent, Utc::now() - Duration::hours(24))
        .await
    {
        Ok(rows) => rows
            .into_iter()
            .map(|(kind, items, bytes)| json!({ "kind": kind, "items": items, "bytes": bytes }))
            .collect::<Vec<_>>(),
        Err(e) => return failed(DeskError::Internal(e)),
    };
    let stuck = match s.desk.store().knows_stuck(&agent).await {
        Ok(stuck) => stuck,
        Err(e) => return failed(DeskError::Internal(e)),
    };
    Json(json!({ "rule": view, "heldOutside": outside, "sharedToday": today, "stuck": stuck }))
        .into_response()
}

#[derive(Deserialize)]
struct RuleBody {
    places: Vec<String>,
    /// Left out: as it was.
    #[serde(default)]
    transcripts: Option<bool>,
    /// Left out: as it was.
    #[serde(default)]
    digest: Option<String>,
}

async fn put_rule(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((hub, agent)): Path<(String, String)>,
    Json(body): Json<RuleBody>,
) -> Response {
    if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
        return error(status, "Only you can change what an agent sees.");
    }
    let Some(agent) = agent_of(&hub, &agent) else {
        return not_an_agent();
    };
    let before = match s.desk.store().knows_rule(&agent).await {
        Ok(k) => k.map(|k| k.rule).unwrap_or_default(),
        Err(e) => return failed(DeskError::Internal(e)),
    };
    let digest = match body.digest.as_deref().map(str::trim) {
        None | Some("") => before.digest,
        Some(d) => match Digest::parse(d) {
            Ok(d) => d,
            Err(_) => return error(StatusCode::BAD_REQUEST, "digest is off, live or daily."),
        },
    };
    let transcripts = body.transcripts.unwrap_or(before.transcripts);
    let rule = match Rule::new(&body.places, transcripts, digest) {
        Ok(r) => r,
        Err(why) => return error(StatusCode::BAD_REQUEST, why),
    };
    match s.desk.knows_rule_set(&agent, &rule).await {
        Ok(changed) => Json(changed).into_response(),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct Choice {
    choice: String,
}

async fn held(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((hub, agent)): Path<(String, String)>,
    Json(body): Json<Choice>,
) -> Response {
    if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
        return error(status, "Only you can choose what an agent keeps.");
    }
    let Some(agent) = agent_of(&hub, &agent) else {
        return not_an_agent();
    };
    let delete = match body.choice.as_str() {
        "delete" => true,
        "keep" => false,
        _ => return error(StatusCode::BAD_REQUEST, "choice is delete or keep."),
    };
    match s.desk.knows_choose(&agent, delete).await {
        Ok(count) => Json(json!({ "choice": body.choice, "covered": count })).into_response(),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct HandBody {
    on: bool,
}

async fn hand(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((hub, agent)): Path<(String, String)>,
    Json(body): Json<HandBody>,
) -> Response {
    if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
        return error(status, "Only you can let an agent hand your boss requests.");
    }
    let Some(agent) = agent_of(&hub, &agent) else {
        return not_an_agent();
    };
    match s.desk.knows_hand_set(&agent, body.on).await {
        Ok(rule) => Json(json!({ "rule": rule })).into_response(),
        Err(DeskError::NotFound) => error(StatusCode::NOT_FOUND, "That agent isn't linked."),
        Err(e) => failed(e),
    }
}

async fn requests(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((hub, agent)): Path<(String, String)>,
) -> Response {
    if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
        return error(status, "Only you can read what an agent asked to hand on.");
    }
    let Some(agent) = agent_of(&hub, &agent) else {
        return not_an_agent();
    };
    match s.desk.knows_requests(&agent).await {
        Ok(requests) => Json(json!({ "requests": requests })).into_response(),
        Err(e) => failed(e),
    }
}

async fn log(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((hub, agent)): Path<(String, String)>,
) -> Response {
    if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
        return error(status, "Only you can see what an agent sees.");
    }
    let Some(agent) = agent_of(&hub, &agent) else {
        return not_an_agent();
    };
    match s.desk.store().knows_log(&agent).await {
        Ok(entries) => Json(json!({ "log": entries })).into_response(),
        Err(e) => failed(DeskError::Internal(e)),
    }
}

/// `GET /api/desk/knows/{hub}/{agent}/machines`: what each machine's engine
/// is to share with the agent of its own sessions (Sees K7), for Desk's
/// native side to hand each machine: `{everything, transcripts, machines:
/// {<machine>: ["session:<id>"…]}}`. A machine not named shares only the
/// agent's own work there, or everything when `everything`.
async fn machines(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((hub, agent)): Path<(String, String)>,
) -> Response {
    if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
        return error(status, "Only you can see what an agent sees.");
    }
    let Some(agent) = agent_of(&hub, &agent) else {
        return not_an_agent();
    };
    let rule = match s.desk.store().knows_rule(&agent).await {
        Ok(k) => k.map(|k| k.rule).unwrap_or_default(),
        Err(e) => return failed(DeskError::Internal(e)),
    };
    let world = match s.desk.knows_world().await {
        Ok(w) => w,
        Err(e) => return failed(e),
    };
    let share = crate::knows::machine_share(&rule, &world);
    let machines: serde_json::Map<String, Value> = share
        .machines
        .keys()
        .map(|m| (m.clone(), json!(share.places_for(m))))
        .collect();
    Json(json!({
        "everything": share.everything,
        "transcripts": rule.transcripts,
        "machines": machines,
    }))
    .into_response()
}

/// The rule routes, every one the hub holder's alone.
pub fn knows_router(desk: Desk, auth: Arc<dyn Authorize>) -> Router {
    Router::new()
        .route("/api/desk/knows", get(rules))
        .route("/api/desk/knows/{hub}/{agent}", get(rule).put(put_rule))
        .route("/api/desk/knows/{hub}/{agent}/held", post(held))
        .route("/api/desk/knows/{hub}/{agent}/hand", put(hand))
        .route("/api/desk/knows/{hub}/{agent}/requests", get(requests))
        .route("/api/desk/knows/{hub}/{agent}/log", get(log))
        .route("/api/desk/knows/{hub}/{agent}/machines", get(machines))
        .with_state(Arc::new(KnowsApi { desk, auth }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use serde_json::Value;
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::knows::TRANSCRIPT;
    use crate::knows_store::Sent;
    use crate::store::{build_pool, DeskStore};
    use crate::testing::Bearer;

    async fn desk(pool: workforce_postgres::PostgresPool, dir: &std::path::Path) -> Desk {
        DeskStore::migrate(&pool).await.unwrap();
        Desk::start(
            DeskStore::from_pool(pool),
            crate::service::Options {
                programs: crate::testing::programs("/bin/false".into(), "/bin/false".into()),
                env: BTreeMap::new(),
                run_dir: dir.join("run"),
                scrollback_bytes: 1024,
                approval_timeout: std::time::Duration::from_secs(30),
                restore: crate::service::RestorePolicy::Off,
                adopt_every: None,
                read_usage_every: None,
                holder: None,
                hub_internal: Default::default(),
                account_keys: None,
                line_reach: crate::line::Reach::Group,
                memory: Default::default(),
                bosses: Default::default(),
                sight: Default::default(),
            },
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer hub-token");
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn each_machine_is_told_what_of_its_own_a_rule_covers() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let app = knows_router(d.clone(), Arc::new(Bearer));
            let uri = "/api/desk/knows/driftwerk/allan";
            let s = uuid::Uuid::from_u128(9);
            let (status, body) = send(&app, "GET", &format!("{uri}/machines"), None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body, json!({ "everything": false, "transcripts": false, "machines": {} }));
            send(
                &app,
                "PUT",
                uri,
                Some(json!({ "places": [format!("session:devbox/{s}")], "transcripts": true })),
            )
            .await;
            let (_, body) = send(&app, "GET", &format!("{uri}/machines"), None).await;
            assert_eq!(
                body,
                json!({ "everything": false, "transcripts": true, "machines": { "devbox": [format!("session:{s}")] } })
            );
            send(&app, "PUT", uri, Some(json!({ "places": ["all"] }))).await;
            let (_, body) = send(&app, "GET", &format!("{uri}/machines"), None).await;
            assert_eq!(body["everything"], true);
            assert_eq!(body["machines"], json!({}));
        })
        .await;
    }

    #[tokio::test]
    async fn handing_the_boss_requests_is_unset_until_switched_logged_and_its_words_the_persons() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let app = knows_router(d.clone(), Arc::new(Bearer));
            let uri = "/api/desk/knows/driftwerk/allan";
            let hand = "/api/desk/knows/driftwerk/allan/hand";
            let (_, body) = send(&app, "GET", uri, None).await;
            assert_eq!(body["rule"]["mayHand"], Value::Null);
            let (status, _) = send(&app, "PUT", hand, Some(json!({ "on": true }))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "never linked");
            let (_, body) = send(&app, "PUT", uri, Some(json!({ "places": [] }))).await;
            assert_eq!(body["rule"]["mayHand"], Value::Null, "a link made is unset");
            let (status, body) = send(&app, "PUT", hand, Some(json!({ "on": true }))).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["rule"]["mayHand"], true);
            assert_eq!(body["rule"]["revision"], 1, "the rule itself unchanged");
            let (_, body) = send(&app, "PUT", uri, Some(json!({ "places": ["all"] }))).await;
            assert_eq!(body["rule"]["mayHand"], true, "a rule changed keeps it");
            let (_, body) = send(&app, "PUT", hand, Some(json!({ "on": false }))).await;
            assert_eq!(body["rule"]["mayHand"], false);
            let (_, body) = send(&app, "GET", &format!("{uri}/log"), None).await;
            let whats: Vec<&str> = body["log"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["what"].as_str().unwrap())
                .collect();
            assert_eq!(
                whats,
                ["hand", "rule", "hand", "rule"],
                "each switch a hand entry of its own"
            );

            let (_, body) = send(&app, "GET", &format!("{uri}/requests"), None).await;
            assert_eq!(body["requests"], json!([]));
            let held = crate::handed::Handed {
                id: uuid::Uuid::new_v4(),
                agent: "driftwerk/allan".into(),
                agent_name: "Allan".into(),
                place: "Slack".into(),
                words: "keep the launch video on track".into(),
                session: None,
                asked_at: Utc::now(),
                boss: None,
                delivered_at: None,
            };
            d.store().handed_keep(&held).await.unwrap();
            d.store().handed_hold(&held, "desk").await.unwrap();
            let (_, body) = send(&app, "GET", &format!("{uri}/requests"), None).await;
            assert_eq!(
                body["requests"][0]["words"],
                "keep the launch video on track"
            );
            assert_eq!(body["requests"][0]["place"], "Slack");
        })
        .await;
    }

    #[tokio::test]
    async fn a_rule_is_set_read_narrowed_and_what_is_held_outside_is_deleted_or_kept() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let app = knows_router(d.clone(), Arc::new(Bearer));
            let uri = "/api/desk/knows/driftwerk/allan";
            // Nothing set: its own work alone.
            let (status, body) = send(&app, "GET", uri, None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["rule"]["places"], json!([]));
            assert_eq!(body["rule"]["transcripts"], false);
            assert_eq!(body["stuck"], Value::Null);
            // A share that can't go says why, until it goes again.
            d.knows_stick("driftwerk/allan", "token ended", true, Utc::now())
                .await
                .unwrap();
            let (_, body) = send(&app, "GET", uri, None).await;
            assert_eq!(body["stuck"]["why"], "token ended");
            assert_eq!(body["stuck"]["relink"], true);
            d.knows_unstick("driftwerk/allan").await.unwrap();
            let (_, body) = send(&app, "GET", uri, None).await;
            assert_eq!(body["stuck"], Value::Null);
            // Everything, with transcripts.
            let (status, body) = send(
                &app,
                "PUT",
                uri,
                Some(json!({ "places": ["all"], "transcripts": true, "digest": "live" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["rule"]["places"], json!(["all"]));
            assert_eq!(body["heldOutside"]["items"], 0);
            // It was sent a transcript and an account.
            let s = uuid::Uuid::from_u128(1);
            let held = |kind: &str, r: &str| Sent {
                held: crate::knows::Held {
                    kind: kind.into(),
                    reference: r.into(),
                    session: Some(s),
                    group: None,
                    board: None,
                    boss: None,
                },
                bytes: 10,
                hash: None,
            };
            d.store()
                .knows_sent_put(
                    "driftwerk/allan",
                    &[held(TRANSCRIPT, "x1"), held("account", "a1")],
                    Utc::now(),
                )
                .await
                .unwrap();
            // Transcripts off: the transcript is held outside.
            let (_, body) = send(
                &app,
                "PUT",
                uri,
                Some(json!({ "places": ["all"], "transcripts": false })),
            )
            .await;
            assert_eq!(body["heldOutside"]["items"], 1);
            assert_eq!(body["heldOutside"]["transcripts"], 1);
            assert_eq!(body["rule"]["revision"], 2);
            let (status, body) = send(
                &app,
                "POST",
                &format!("{uri}/held"),
                Some(json!({ "choice": "keep" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["covered"]["items"], 1);
            // Kept: settled, so nothing waits on the person, and a delete
            // after it covers nothing.
            let (_, body) = send(&app, "GET", uri, None).await;
            assert_eq!(body["heldOutside"]["items"], 0);
            let (_, body) = send(
                &app,
                "POST",
                &format!("{uri}/held"),
                Some(json!({ "choice": "delete" })),
            )
            .await;
            assert_eq!(body["covered"]["items"], 0);
            assert!(d.store().knows_pending_deletes().await.unwrap().is_empty());
            // Narrowed to a group the session isn't in: the account is
            // outside now, and deleting it waits on the agent's hub.
            let (_, body) = send(
                &app,
                "PUT",
                uri,
                Some(json!({ "places": ["group:patchwork"] })),
            )
            .await;
            assert_eq!(body["heldOutside"]["items"], 1);
            assert_eq!(body["rule"]["transcripts"], false, "left out: as it was");
            assert_eq!(body["rule"]["digest"], "live", "left out: as it was");
            let (_, body) = send(
                &app,
                "POST",
                &format!("{uri}/held"),
                Some(json!({ "choice": "delete" })),
            )
            .await;
            assert_eq!(body["covered"]["items"], 1);
            let pending = d.store().knows_pending_deletes().await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(
                d.store()
                    .knows_deleting("driftwerk/allan", pending[0].1.id)
                    .await
                    .unwrap(),
                [("account".to_string(), "a1".to_string())]
            );
            let (_, body) = send(&app, "GET", &format!("{uri}/log"), None).await;
            let whats: Vec<&str> = body["log"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["what"].as_str().unwrap())
                .collect();
            assert_eq!(whats, ["delete", "rule", "keep", "rule", "rule"]);
            let (_, body) = send(&app, "GET", "/api/desk/knows", None).await;
            assert_eq!(body["rules"].as_array().unwrap().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn the_world_reads_each_grid_by_its_key_and_skips_the_index() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = uuid::Uuid::from_u128(5);
            let pane =
                json!({ "id": "a", "content": { "kind": "session", "sessionId": s.to_string() } });
            d.put_state(
                "grid.g1",
                json!({ "id": "other", "name": "One", "panes": [pane] }),
            )
            .await
            .unwrap();
            d.put_state("grid.index", json!(["g1"])).await.unwrap();
            let w = d.knows_world().await.unwrap();
            assert_eq!(w.grids.len(), 1);
            assert_eq!(
                (w.grids[0].id.as_str(), w.grids[0].sessions.as_slice()),
                ("g1", &[s][..])
            );
            let rule = Rule::new(&["grid:other".into()], false, Digest::Off).unwrap();
            assert!(!crate::knows::resolve("local/mia", &rule, &w)
                .sessions
                .contains(&s));
        })
        .await;
    }

    /// Lets anyone use the desk, and no one hold it.
    struct NotTheHolder;

    #[async_trait::async_trait]
    impl Authorize for NotTheHolder {
        async fn authorize(
            &self,
            _: &HeaderMap,
            _: Option<&str>,
        ) -> Result<Option<String>, StatusCode> {
            Ok(None)
        }
        async fn authorize_holder(
            &self,
            _: &HeaderMap,
            _: Option<&str>,
        ) -> Result<Option<String>, StatusCode> {
            Err(StatusCode::FORBIDDEN)
        }
        fn is_hub_token(&self, _: &HeaderMap) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn only_the_holder_reads_or_changes_a_rule_or_chooses_what_is_kept() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let app = knows_router(desk(pool, dir.path()).await, Arc::new(NotTheHolder));
            let uri = "/api/desk/knows/driftwerk/allan";
            let (status, _) = send(&app, "PUT", uri, Some(json!({ "places": ["all"] }))).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            let (status, _) = send(
                &app,
                "POST",
                &format!("{uri}/held"),
                Some(json!({ "choice": "delete" })),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            for read in [
                "/api/desk/knows".to_string(),
                uri.to_string(),
                format!("{uri}/log"),
                format!("{uri}/machines"),
            ] {
                assert_eq!(
                    send(&app, "GET", &read, None).await.0,
                    StatusCode::FORBIDDEN,
                    "{read}"
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_bad_rule_or_agent_is_refused_plainly_and_a_stranger_reaches_nothing() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let app = knows_router(desk(pool, dir.path()).await, Arc::new(Bearer));
            let (status, body) = send(
                &app,
                "PUT",
                "/api/desk/knows/driftwerk/allan",
                Some(json!({ "places": ["repo:a/b"] })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["error"].as_str().unwrap().contains("kind of place"));
            let (status, _) = send(
                &app,
                "PUT",
                "/api/desk/knows/driftwerk/allan",
                Some(json!({ "places": [], "digest": "hourly" })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let (status, _) = send(&app, "GET", "/api/desk/knows/drift%20werk/allan", None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let (status, _) = send(
                &app,
                "POST",
                "/api/desk/knows/driftwerk/allan/held",
                Some(json!({ "choice": "maybe" })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/desk/knows")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        })
        .await;
    }
}
