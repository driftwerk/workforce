//! `/api/desk/phones`: the phones paired with this computer, for its Desk's
//! Settings. The hub holder's own: no phone reads or changes them, its own
//! row neither. They list, rename, hold back and remove a phone from wherever
//! they are signed in, as someone who lost one must; only their Desk lets a
//! phone do more.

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
use workforce_phone_link::shown_name;

use crate::api::{header_only, holder_guard, Authorize, TokenQuery, CANT_TELL};
use crate::phone_store::Phone;
use crate::service::{Desk, DeskError};

const ONLY_YOU: &str = "Only the person whose Desk this is, at their computer, changes its phones.";
const ONLY_DESK: &str =
    "Only Desk itself, on your computer, adds a phone, lets one run things or changes the relay.";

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
pub async fn holder(
    auth: &dyn Authorize,
    h: &HeaderMap,
    q: &TokenQuery,
) -> Result<String, Response> {
    holder_guard(auth, h, q, ONLY_YOU).await?.ok_or_else(|| {
        let body = json!({ "error": ONLY_YOU });
        (StatusCode::FORBIDDEN, Json(body)).into_response()
    })
}

/// The person whose phones these are, asking from their own Desk: what lets a
/// phone in, or do more, is never done by anything else of theirs.
pub async fn at_desk(
    auth: &dyn Authorize,
    h: &HeaderMap,
    q: &TokenQuery,
) -> Result<String, Response> {
    header_only(q)?;
    auth.authorize_desk(h).await.map_err(|status| {
        let (error, code) = match status {
            StatusCode::SERVICE_UNAVAILABLE => (CANT_TELL, "unavailable"),
            _ => (ONLY_DESK, "desk_only"),
        };
        let body = json!({ "error": error, "code": code });
        (status, Json(body)).into_response()
    })
}

impl PhoneApi {
    async fn holder(&self, h: &HeaderMap, q: &TokenQuery) -> Result<String, Response> {
        holder(&*self.auth, h, q).await
    }

    /// Who asks to switch whether phones may run things: on, only at Desk.
    async fn switcher(&self, on: bool, h: &HeaderMap, q: &TokenQuery) -> Result<String, Response> {
        match on {
            true => at_desk(&*self.auth, h, q).await,
            false => self.holder(h, q).await,
        }
    }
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

fn failed(why: eyre::Report) -> Response {
    DeskError::from(why).into_response()
}

async fn list(State(s): S, h: HeaderMap, Query(q): Q) -> Result<Response, Response> {
    let person = s.holder(&h, &q).await?;
    let store = s.desk.store();
    let (phones, may_run) =
        tokio::try_join!(store.phones(&person), store.phones_may_run(&person)).map_err(failed)?;
    let phones: Vec<PhoneView> = phones.into_iter().map(Into::into).collect();
    Ok(Json(json!({ "mayRun": may_run, "phones": phones })).into_response())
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
) -> Result<Response, Response> {
    let on = change.may_run == Some(true);
    let person = s.switcher(on, &h, &q).await?;
    let invalid = |why: String| DeskError::Invalid(why).into_response();
    if let Some(Err(e)) = change.name.as_deref().map(shown_name) {
        return Err(invalid(e.to_string()));
    }
    if change.name.is_none() && change.may_run.is_none() {
        return Err(invalid("Nothing to change: give a name or mayRun.".into()));
    }
    let phone = s
        .desk
        .store()
        .phone_change(&person, id, change.name.as_deref(), change.may_run)
        .await
        .map_err(failed)?
        .ok_or_else(no_phone)?;
    settle(&s.desk).await;
    Ok(Json(PhoneView::from(phone)).into_response())
}

async fn remove(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Response> {
    let person = s.holder(&h, &q).await?;
    let store = s.desk.store();
    if !store.phone_remove(&person, id).await.map_err(failed)? {
        return Err(no_phone());
    }
    settle(&s.desk).await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MayRun {
    may_run: bool,
}

async fn may_run(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(on): Json<MayRun>,
) -> Result<StatusCode, Response> {
    let person = s.switcher(on.may_run, &h, &q).await?;
    let store = s.desk.store();
    let kept = store.set_phones_may_run(&person, on.may_run).await;
    kept.map_err(failed)?;
    settle(&s.desk).await;
    Ok(StatusCode::NO_CONTENT)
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
    use crate::phone_store::{Known, Standing};
    use crate::store::build_pool;
    use crate::testing::{
        allow_all, at_desk, desk_on, identified, not_holder, not_looked_up, paired_phone,
    };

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
            let app = phone_router(desk.clone(), at_desk("person-1"));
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
    async fn only_desk_lets_a_phone_run_things_and_the_holder_stops_it_from_anywhere() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let desk = desk_on(pool, dir.path()).await;
            let store = desk.store();
            let id = paired_phone(store, "person-1", true).await.id;
            let one = format!("/{id}");
            let elsewhere = phone_router(desk.clone(), identified("person-1"));
            let at_desk = phone_router(desk.clone(), at_desk("person-1"));
            for (path, method) in [(one.as_str(), "PATCH"), ("/may-run", "PUT")] {
                let run = async |app, on| {
                    let (status, said) = call(app, method, path, json!({ "mayRun": on })).await;
                    let may = store.phone_standing(id).await.unwrap();
                    let may = matches!(may, Some(Standing::Paired { may_run: true, .. }));
                    (status, said["code"].as_str() == Some("desk_only"), may)
                };
                let off = run(&elsewhere, false).await;
                assert!(off.0 < 300 && !off.2, "{method}: {off:?}");
                assert_eq!(run(&elsewhere, true).await, (403, true, false), "{method}");
                let on = run(&at_desk, true).await;
                assert!(on.0 < 300 && on.2, "{method}: {on:?}");
            }
            let both = json!({ "name": "Mine", "mayRun": true });
            assert_eq!(call(&elsewhere, "PATCH", &one, both).await.0, 403);
            assert_eq!(store.phones("person-1").await.unwrap()[0].name, "Pocket");
            assert_eq!(
                call(
                    &at_desk,
                    "PUT",
                    "/may-run?token=t",
                    json!({ "mayRun": true })
                )
                .await
                .0,
                400
            );
            let renamed = call(&elsewhere, "PATCH", &one, json!({ "name": "Mine" })).await;
            assert_eq!(renamed.0, 200);
            assert_eq!(call(&elsewhere, "DELETE", &one, Value::Null).await.0, 204);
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
            let unknown = phone_router(desk.clone(), not_looked_up());
            for (on, code) in [(true, json!("unavailable")), (false, Value::Null)] {
                let (status, said) = call(&unknown, "PATCH", &one, json!({ "mayRun": on })).await;
                assert_eq!((status, &said["code"]), (503, &code));
                assert_eq!(said["error"], CANT_TELL);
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
