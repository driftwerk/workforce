//! Desk's lines over HTTP. On the hook listener, where a session's own
//! per-launch token is the credential: the routes Desk's Claude Code
//! plugin uses (`/line/…`) and the MCP endpoint other engines use
//! (`/mcp/…`). On the API, for the person: a session's thread, the
//! composer, editing what hasn't gone out, answering, and setting a
//! question aside.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::api::Authorize;
use crate::line::When;
use crate::service::{Desk, DeskError, LineError, Meant, Named, Sender, Words};

/// What a hub declares that keeps a message sent again under its app's id as
/// the one it is.
pub const IDS_FEATURE: &str = "desk.line.ids";

/// How long one plugin request may wait: a mod's fetch is cut off around
/// 30 s, so a longer wait is asked again (`more`).
const STEP: Duration = Duration::from_secs(25);
/// How long the plugin's poll waits for the next message.
const NEXT_WAIT: Duration = Duration::from_secs(20);

impl IntoResponse for LineError {
    fn into_response(self) -> Response {
        match self {
            LineError::Refused(r) => (
                StatusCode::CONFLICT,
                Json(json!({ "error": r.to_string(), "code": r.code() })),
            )
                .into_response(),
            LineError::Desk(e) => e.into_response(),
        }
    }
}

/// The session a hook-listener path speaks for: `{id}/{token}`, or a
/// terminal's `terminal/{terminal}/{token}`.
fn caller(desk: &Desk, p: &HashMap<String, String>) -> Option<Uuid> {
    let token = p.get("token")?;
    match (p.get("terminal"), p.get("id")) {
        (Some(t), _) => desk.terminal_line_caller(t.parse().ok()?, token),
        (None, Some(id)) => desk.line_caller(id.parse().ok()?, token),
        (None, None) => None,
    }
}

macro_rules! caller {
    ($desk:expr, $p:expr) => {
        match caller(&$desk, &$p) {
            Some(id) => id,
            None => return StatusCode::NOT_FOUND.into_response(),
        }
    };
}

type P = Path<HashMap<String, String>>;

async fn tools(State(desk): State<Desk>, Path(p): P) -> Response {
    let caller = caller!(desk, p);
    let tools = desk.line_tools(caller).await;
    let stance = desk.line_stance_told(caller);
    Json(
        json!({ "tools": tools.iter().map(|t| t.definition(stance.as_ref())).collect::<Vec<_>>() }),
    )
    .into_response()
}

#[derive(Deserialize)]
struct CallBody {
    name: String,
    #[serde(default)]
    input: Value,
}

/// A tool call from Desk's plugin: `{ result }`, or `{ error }` for the
/// session to read.
async fn call(State(desk): State<Desk>, Path(p): P, Json(b): Json<CallBody>) -> Response {
    let id = caller!(desk, p);
    let name = b.name.strip_prefix("mcp__desk__").unwrap_or(&b.name);
    match desk.line_call(id, name, &b.input, Some(STEP)).await {
        Ok(result) => Json(json!({ "result": result })),
        Err(error) => Json(json!({ "error": error })),
    }
    .into_response()
}

#[derive(Deserialize)]
struct WaitQuery {
    wait: Option<u64>,
}

async fn await_answer(
    State(desk): State<Desk>,
    Path(p): P,
    Query(q): Query<WaitQuery>,
) -> Response {
    let id = caller!(desk, p);
    let Some(ask) = p.get("ask").and_then(|a| a.parse().ok()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let step = q.wait.map_or(STEP, Duration::from_secs).min(STEP);
    match desk.line_await(id, ask, step).await {
        Ok(result) => Json(json!({ "result": result })),
        Err(error) => Json(json!({ "error": error })),
    }
    .into_response()
}

/// The plugin's long poll: the next message to submit, handed to it, or
/// `204` when none came in time.
async fn next(State(desk): State<Desk>, Path(p): P, Query(q): Query<WaitQuery>) -> Response {
    let id = caller!(desk, p);
    let wait = q.wait.map_or(NEXT_WAIT, Duration::from_secs).min(NEXT_WAIT);
    match desk.line_next(id, wait).await {
        Some(next) => Json(next).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

#[derive(Deserialize)]
struct AckBody {
    id: Uuid,
    ok: bool,
}

async fn ack(State(desk): State<Desk>, Path(p): P, Json(b): Json<AckBody>) -> Response {
    let id = caller!(desk, p);
    desk.line_ack(id, b.id, b.ok)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

/// MCP on a session's line, one JSON-RPC request per POST; a notification
/// answers 202 with no body.
async fn mcp(State(desk): State<Desk>, Path(p): P, body: String) -> Response {
    let id = caller!(desk, p);
    answered(desk.line_mcp(id, &body).await)
}

/// MCP on a session's line from an engine that sends the session's token
/// as a bearer token (Codex's app-server), not in its address.
async fn mcp_bearer(
    State(desk): State<Desk>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(caller) = token.and_then(|t| desk.line_caller(id, t)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    answered(desk.line_mcp(caller, &body).await)
}

fn answered(answer: Option<Option<String>>) -> Response {
    match answer {
        None => StatusCode::NOT_FOUND.into_response(),
        Some(None) => StatusCode::ACCEPTED.into_response(),
        Some(Some(answer)) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            answer,
        )
            .into_response(),
    }
}

/// The line's routes on the hook listener.
pub(crate) fn hook_routes() -> Router<Desk> {
    let mut r = Router::new();
    for at in ["/line/{id}/{token}", "/line/terminal/{terminal}/{token}"] {
        r = r
            .route(&format!("{at}/tools"), get(tools))
            .route(&format!("{at}/call"), post(call))
            .route(&format!("{at}/await/{{ask}}"), get(await_answer))
            .route(&format!("{at}/next"), get(next))
            .route(&format!("{at}/ack"), post(ack));
    }
    r.route("/mcp/{id}", post(mcp_bearer))
        .route("/mcp/{id}/{token}", post(mcp))
        .route("/mcp/terminal/{terminal}/{token}", post(mcp))
}

struct Api {
    desk: Desk,
    auth: Arc<dyn Authorize>,
}

type S = State<Arc<Api>>;

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

async fn allowed(s: &Api, h: &HeaderMap, token: Option<&str>) -> Result<(), Response> {
    s.auth
        .authorize(h, token)
        .await
        .map(drop)
        .map_err(|status| (status, Json(json!({ "error": "not allowed" }))).into_response())
}

macro_rules! guarded {
    ($s:expr, $h:expr, $t:expr) => {
        if let Err(r) = allowed(&$s, &$h, $t).await {
            return r;
        }
    };
}

/// Refuses words a phone may not send ([`crate::phone::Phone::may_send`]):
/// what it sent as `$named` before is answered as it was then.
macro_rules! sent {
    ($s:expr, $saying:expr, $named:expr) => {
        if let Some(phone) = $s.auth.phone() {
            match $s.desk.line_sent_as($named).await {
                Ok(Some(sent)) => return (StatusCode::CREATED, Json(sent)).into_response(),
                Ok(None) => {}
                Err(e) => return e.into_response(),
            }
            let refused = match $s.desk.line_as_said($saying).await {
                Ok(Some(said)) => phone
                    .may_send(&said)
                    .await
                    .err()
                    .map(IntoResponse::into_response),
                Ok(None) => None,
                Err(e) => Some(e.into_response()),
            };
            if let Some(refused) = refused {
                return refused;
            }
        }
    };
}

#[derive(Deserialize)]
struct ThreadQuery {
    token: Option<String>,
    before: Option<DateTime<Utc>>,
    limit: Option<i64>,
}

async fn thread(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<ThreadQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    guarded!(s, h, q.token.as_deref());
    s.desk
        .line_thread(id, q.before, q.limit)
        .await
        .map(Json)
        .into_response()
}

#[derive(Deserialize)]
struct PostBody {
    /// The id its app gave it: sent again under that, it goes in once.
    #[serde(default)]
    id: Option<Uuid>,
    text: String,
    #[serde(default = "queue")]
    when: When,
    /// The need of the floor's it answers, and since when that waits: it goes
    /// in only while the session still asks that.
    #[serde(default)]
    need: Option<String>,
    #[serde(default)]
    since: Option<DateTime<Utc>>,
}

fn queue() -> When {
    When::Queue
}

async fn post_line(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
    Json(b): Json<PostBody>,
) -> Response {
    guarded!(s, h, q.token.as_deref());
    let meant = match b.need.map(|need| Meant::of(id, &need, b.since)) {
        Some(None) => {
            return DeskError::Invalid("that isn't a question of this session's".into())
                .into_response()
        }
        meant => meant.flatten(),
    };
    let named = b.id.map(|n| Named::message(n, id, meant, &b.text));
    sent!(s, Words::To(id, &b.text), named.as_ref());
    s.desk
        .line_post_as(named.as_ref(), id, b.text, b.when, meant)
        .await
        .map(|m| (StatusCode::CREATED, Json(m)))
        .into_response()
}

#[derive(Deserialize)]
struct TextBody {
    text: String,
}

async fn edit(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
    Json(b): Json<TextBody>,
) -> Response {
    guarded!(s, h, q.token.as_deref());
    sent!(s, Words::Changed(id, &b.text), None);
    s.desk
        .line_edit(id, Some(b.text))
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

async fn take_back(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    guarded!(s, h, q.token.as_deref());
    s.desk
        .line_take_back(id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

/// The person's Send now for a message waiting for its session's turn to
/// end: into that turn.
async fn send_now(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    guarded!(s, h, q.token.as_deref());
    sent!(s, Words::Kept(id), None);
    s.desk.line_send_now(id).await.map(Json).into_response()
}

#[derive(Deserialize)]
struct AnswerBody {
    /// As a message's ([`PostBody`]).
    #[serde(default)]
    id: Option<Uuid>,
    text: String,
}

async fn answer(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
    Json(b): Json<AnswerBody>,
) -> Response {
    guarded!(s, h, q.token.as_deref());
    let named = b.id.map(|n| Named::answer(n, id, &b.text));
    let answered = Words::Answered {
        ask: id,
        text: &b.text,
        offered: false,
    };
    sent!(s, answered, named.as_ref());
    s.desk
        .line_answer_as(named.as_ref(), id, Sender::Person, b.text)
        .await
        .map(|m| (StatusCode::CREATED, Json(m)))
        .into_response()
}

/// The person sets a question aside unanswered: it leaves what needs
/// them, and nothing is sent to the session.
async fn dismiss(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    guarded!(s, h, q.token.as_deref());
    s.desk.line_dismiss(id).await.map(Json).into_response()
}

/// The person's words put in a session's prompt without sending them.
async fn draft(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
    Json(b): Json<TextBody>,
) -> Response {
    guarded!(s, h, q.token.as_deref());
    s.desk.line_draft(id, &b.text).map(Json).into_response()
}

/// The person's line routes.
pub(crate) fn api_routes(desk: Desk, auth: Arc<dyn Authorize>) -> Router {
    Router::new()
        .route("/api/desk/sessions/{id}/line", get(thread).post(post_line))
        .route("/api/desk/sessions/{id}/draft", post(draft))
        .route("/api/desk/line/{id}", patch(edit).delete(take_back))
        .route("/api/desk/line/{id}/answer", post(answer))
        .route("/api/desk/line/{id}/dismiss", post(dismiss))
        .route("/api/desk/line/{id}/now", post(send_now))
        .with_state(Arc::new(Api { desk, auth }))
}
