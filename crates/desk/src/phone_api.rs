//! `/api/desk/phones`: the phones paired with this computer, for its Desk's
//! Settings. The hub holder's own, on their computer: no phone reads or
//! changes them, its own row neither.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;
use workforce_phone_link::phone_name;

use crate::api::{holder_guard, Authorize, TokenQuery};
use crate::phone_store::Phone;
use crate::service::{Desk, DeskError};

const ONLY_YOU: &str = "Only the person whose Desk this is, at their computer, changes its phones.";

struct PhoneApi {
    desk: Desk,
    auth: Arc<dyn Authorize>,
}

type S = State<Arc<PhoneApi>>;
type Q = Query<TokenQuery>;

/// Withdraws what the changed phones sent that waits and may no longer go.
/// It is kept from going in all the same, and withdrawn at the next sweep,
/// when it can't be now.
async fn settle(desk: &Desk) {
    if let Err(e) = desk.line_phones_changed().await {
        tracing::warn!(
            error = format!("{e:#}"),
            "couldn't withdraw what a changed phone may no longer send"
        );
    }
}

/// The person whose phones these are.
async fn holder(s: &PhoneApi, h: &HeaderMap, q: &TokenQuery) -> Result<String, Response> {
    holder_guard(&*s.auth, h, q, ONLY_YOU)
        .await?
        .ok_or_else(|| {
            let body = json!({ "error": ONLY_YOU });
            (StatusCode::FORBIDDEN, Json(body)).into_response()
        })
}

macro_rules! holder {
    ($s:expr, $h:expr, $q:expr) => {
        match holder(&$s, &$h, &$q).await {
            Ok(person) => person,
            Err(r) => return r,
        }
    };
}

/// A phone as Settings shows it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PhoneView {
    id: Uuid,
    name: String,
    /// Its own switch, whatever the one over all of them says.
    may_run: bool,
    /// Whether it has a key to sign approvals with.
    can_sign: bool,
    paired_at: DateTime<Utc>,
    last_seen_at: Option<DateTime<Utc>>,
}

impl From<Phone> for PhoneView {
    fn from(p: Phone) -> Self {
        Self {
            id: p.id,
            name: p.name,
            may_run: p.may_run,
            can_sign: p.approval_key.is_some(),
            paired_at: p.paired_at,
            last_seen_at: p.last_seen_at,
        }
    }
}

async fn list(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    let person = holder!(s, h, q);
    let store = s.desk.store();
    match tokio::try_join!(store.phones(&person), store.phones_may_run(&person)) {
        Ok((phones, may_run)) => {
            let phones: Vec<PhoneView> = phones.into_iter().map(Into::into).collect();
            Json(json!({ "mayRun": may_run, "phones": phones })).into_response()
        }
        Err(e) => DeskError::from(e).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Change {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    may_run: Option<bool>,
}

async fn change(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(change): Json<Change>,
) -> Response {
    let person = holder!(s, h, q);
    if let Some(Err(e)) = change.name.as_deref().map(phone_name) {
        return DeskError::Invalid(e.to_string()).into_response();
    }
    if change.name.is_none() && change.may_run.is_none() {
        return DeskError::Invalid("Nothing to change: give a name or mayRun.".into())
            .into_response();
    }
    match s
        .desk
        .store()
        .phone_change(&person, id, change.name.as_deref(), change.may_run)
        .await
    {
        Ok(Some(phone)) => {
            settle(&s.desk).await;
            Json(PhoneView::from(phone)).into_response()
        }
        Ok(None) => no_phone(),
        Err(e) => DeskError::from(e).into_response(),
    }
}

async fn remove(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    let person = holder!(s, h, q);
    match s.desk.store().phone_remove(&person, id).await {
        Ok(true) => {
            settle(&s.desk).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => no_phone(),
        Err(e) => DeskError::from(e).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MayRun {
    may_run: bool,
}

async fn may_run(State(s): S, h: HeaderMap, Query(q): Q, Json(on): Json<MayRun>) -> Response {
    let person = holder!(s, h, q);
    match s.desk.store().set_phones_may_run(&person, on.may_run).await {
        Ok(()) => {
            settle(&s.desk).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => DeskError::from(e).into_response(),
    }
}

fn no_phone() -> Response {
    let body = json!({ "error": "That phone isn't paired with this computer." });
    (StatusCode::NOT_FOUND, Json(body)).into_response()
}

pub(crate) fn phone_router(desk: Desk, auth: Arc<dyn Authorize>) -> Router {
    Router::new()
        .route("/api/desk/phones", get(list))
        .route("/api/desk/phones/may-run", put(may_run))
        .route("/api/desk/phones/{id}", patch(change).delete(remove))
        .with_state(Arc::new(PhoneApi { desk, auth }))
}

#[cfg(test)]
mod tests {
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::phone_store::Known;
    use crate::store::build_pool;
    use crate::testing::{allow_all, desk_on, identified, not_holder, paired_phone};

    async fn call(app: &Router, method: &str, path: &str, body: Value) -> (u16, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/desk/phones{path}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let answer = app.clone().oneshot(request).await.unwrap();
        let status = answer.status().as_u16();
        let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn the_holder_lists_renames_switches_and_removes_phones() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let desk = desk_on(pool, dir.path()).await;
            let id = paired_phone(desk.store(), "person-1", true).await.id;
            let theirs = paired_phone(desk.store(), "person-2", true).await;
            let app = phone_router(desk.clone(), identified("person-1"));
            let one = format!("/{id}");

            let (status, listed) = call(&app, "GET", "", Value::Null).await;
            assert_eq!(status, 200);
            assert_eq!(listed["phones"].as_array().map(Vec::len), Some(1));
            assert_eq!(listed["mayRun"], true);
            let phone = &listed["phones"][0];
            assert_eq!(phone["id"], json!(id));
            assert_eq!(
                (&phone["mayRun"], &phone["canSign"]),
                (&json!(true), &json!(false))
            );
            assert!(!phone.to_string().contains("Key"), "{phone}");

            let (status, changed) = call(
                &app,
                "PATCH",
                &one,
                json!({ "name": " Work phone ", "mayRun": false }),
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(
                (&changed["name"], &changed["mayRun"]),
                (&json!("Work phone"), &json!(false))
            );
            for body in [json!({}), json!({ "name": " " })] {
                assert_eq!(call(&app, "PATCH", &one, body).await.0, 400);
            }

            let off = json!({ "mayRun": false });
            assert_eq!(call(&app, "PUT", "/may-run", off).await.0, 204);
            assert!(!desk.store().phones_may_run("person-1").await.unwrap());

            assert_eq!(call(&app, "DELETE", &one, Value::Null).await.0, 204);
            assert_eq!(call(&app, "DELETE", &one, Value::Null).await.0, 404);
            assert_eq!(
                call(&app, "PATCH", &one, json!({ "mayRun": true })).await.0,
                404
            );
            assert_eq!(
                call(&app, "GET", "", Value::Null).await.1["phones"],
                json!([])
            );

            let another = format!("/{}", theirs.id);
            let change = json!({ "name": "Mine" });
            assert_eq!(call(&app, "PATCH", &another, change).await.0, 404);
            assert_eq!(call(&app, "DELETE", &another, Value::Null).await.0, 404);
            assert!(desk.store().phones_may_run("person-2").await.unwrap());
            assert_eq!(
                desk.store().phone(theirs.id).await.unwrap(),
                Some(Known::Paired(theirs))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn no_one_but_the_holder_reads_or_changes_phones() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let desk = desk_on(pool, dir.path()).await;
            let phone = paired_phone(desk.store(), "person-1", true).await;
            let app = phone_router(desk.clone(), not_holder());
            let one = format!("/{}", phone.id);
            for (method, path, body) in [
                ("GET", "", Value::Null),
                ("PATCH", one.as_str(), json!({ "mayRun": false })),
                ("DELETE", one.as_str(), Value::Null),
                ("PUT", "/may-run", json!({ "mayRun": false })),
            ] {
                assert_eq!(
                    call(&app, method, path, body).await.0,
                    403,
                    "{method} {path}"
                );
            }
            let nameless = phone_router(desk.clone(), allow_all());
            assert_eq!(call(&nameless, "GET", "", Value::Null).await.0, 403);
            let holder = phone_router(desk.clone(), identified("person-1"));
            assert_eq!(
                call(&holder, "GET", "?token=t", Value::Null).await.0,
                400,
                "never by a token in the address"
            );
            assert_eq!(
                desk.store().phone(phone.id).await.unwrap(),
                Some(Known::Paired(phone))
            );
        })
        .await;
    }
}
