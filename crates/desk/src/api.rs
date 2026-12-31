//! `/api/desk/*` for the Desk app (REST + two websockets), and the loopback
//! endpoint Claude Code's hooks post to.

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use futures::stream::SplitSink;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use crate::crew::By;
use crate::model::Engine as CliEngine;
use crate::model::{Decision, DeskEvent, NewSession, SessionPatch};
use crate::phone::{gone, Needs, Phone, PhoneRefused};
use crate::providers::{self, AccountError, Accounts, Catalog, ConnectBody, Entry};
use crate::pty::Frame;
use crate::realtime::{Engine, Realtime, RealtimeError};
use crate::rooms::{Bound, NewMessage, NewRoom, Page, RoomPatch, SearchFilters};
use crate::service::MayCost;
use crate::service::{
    Clearing, Desk, DeskError, Import, Layout, NewTerminal, Removal, TerminalPatch,
};
use crate::shown_request::hide_in;
use crate::speech::{Speak, SpeakError, Speech};

/// Who [`Authorize::authorize_own`] let in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signed {
    /// An administrator, or the hub's own token.
    Admin,
    /// A person who isn't an administrator.
    Person(String),
    /// A phone `person` paired, over its own link: only the [`Phone`] the
    /// hub made for that link says so, never a header or a token.
    Phone {
        phone: Uuid,
        person: String,
        may_run: bool,
    },
}

/// Decides whether a request may use the desk, and says who it is from: the
/// person its token names, none for one that names no one. Implemented by
/// the hub.
#[async_trait]
pub trait Authorize: Send + Sync {
    async fn authorize(
        &self,
        headers: &HeaderMap,
        query_token: Option<&str>,
    ) -> Result<Option<String>, StatusCode>;

    /// As [`Self::authorize`], for what only the person who holds the hub
    /// may do (making a move, as deciding a need): the hub refuses anyone
    /// else. Its default is `authorize`'s answer.
    async fn authorize_holder(
        &self,
        headers: &HeaderMap,
        query_token: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        self.authorize(headers, query_token).await
    }

    /// As [`Self::authorize_holder`], for what only their own Desk may ask,
    /// by its device paired with them: who that is. Nobody, unless the hub
    /// can tell Desk from whatever else is theirs.
    async fn authorize_desk(&self, headers: &HeaderMap) -> Result<String, StatusCode> {
        let _ = headers;
        Err(StatusCode::FORBIDDEN)
    }

    /// Who asks to settle one of their own cards (an ask, a decision): an
    /// administrator, who may settle any, or a person signed in, who may
    /// settle only theirs. Its default lets in whom `authorize` does, as
    /// administrators.
    async fn authorize_own(
        &self,
        headers: &HeaderMap,
        query_token: Option<&str>,
    ) -> Result<Signed, StatusCode> {
        self.authorize(headers, query_token)
            .await
            .map(|_| Signed::Admin)
    }

    /// Whether the request's bearer is the hub's own gateway token itself,
    /// compared in constant time: what an account's sign-in is handed to,
    /// and nothing else (not a system administrator's sign-in).
    fn is_hub_token(&self, headers: &HeaderMap) -> bool {
        let _ = headers;
        false
    }

    /// The phone every request here is from, on the routes the hub built for
    /// it; none on any other.
    fn phone(&self) -> Option<&Phone> {
        None
    }
}

struct ApiState {
    desk: Desk,
    auth: Arc<dyn Authorize>,
    /// When each account's sign-in was last asked for by a hand-over.
    handed: parking_lot::Mutex<std::collections::HashMap<Uuid, std::time::Instant>>,
}

/// One hand-over of an account's sign-in per this long.
const HAND_OVER_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Deserialize)]
pub struct TokenQuery {
    pub(crate) token: Option<String>,
}

/// The `code` of a 409 that only a move may get past (`DeskError::CrossesBoss`).
pub const CROSSES_BOSS: &str = "crosses_boss";
/// The `code` of a 409 for a move or a handoff to a login at its limit
/// (`DeskError::AtLimit`): asked again with `mayCost`, it goes ahead.
pub const AT_LIMIT: &str = "at_limit";
/// The `code` of a 400 for a grant asking to last longer than the engine
/// gives (`DeskError::TooLong`), with the most it gives as `mostHours`.
pub const GRANT_TOO_LONG: &str = "grant_too_long";

impl IntoResponse for DeskError {
    fn into_response(self) -> Response {
        let status = match &self {
            DeskError::NotFound => StatusCode::NOT_FOUND,
            DeskError::Conflict(_) | DeskError::Running { .. } => StatusCode::CONFLICT,
            DeskError::AskedAnew => return PhoneRefused::AskedAnew.into_response(),
            DeskError::CrossesBoss => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": self.to_string(), "code": CROSSES_BOSS })),
                )
                    .into_response()
            }
            DeskError::AtLimit(_) => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": self.to_string(), "code": AT_LIMIT })),
                )
                    .into_response()
            }
            DeskError::NotHeld(_) => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": self.to_string(), "code": crate::grant::NOT_HELD })),
                )
                    .into_response()
            }
            DeskError::WorktreeTaken { why, holder } => {
                let body = json!({
                    "error": why,
                    "code": crate::worktree::TAKEN,
                    "holder": holder,
                });
                return (StatusCode::CONFLICT, Json(body)).into_response();
            }
            DeskError::Invalid(_) => StatusCode::BAD_REQUEST,
            DeskError::TooLong { most, .. } => {
                let most = *most;
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": self.to_string(),
                        "code": GRANT_TOO_LONG,
                        "mostHours": most,
                    })),
                )
                    .into_response();
            }
            DeskError::Internal(e) => {
                tracing::error!(error = format!("{e:#}"), "desk request failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        (status, Json(json!({ "error": self.to_string() }))).into_response()
    }
}

impl IntoResponse for crate::Unshown {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::NoSession => (StatusCode::NOT_FOUND, "no_session"),
            Self::AgentTurn => (StatusCode::CONFLICT, "agents_turn"),
            Self::NoTranscript(_) => (StatusCode::CONFLICT, "engine_not_readable"),
            Self::NoRedactor => (StatusCode::CONFLICT, "secrets_not_hidden"),
            Self::Replaced => (StatusCode::CONFLICT, "transcript_replaced"),
            Self::Gone => (StatusCode::GONE, "transcript_gone"),
            Self::Busy => (StatusCode::SERVICE_UNAVAILABLE, "conversations_busy"),
            Self::Unread => (StatusCode::INTERNAL_SERVER_ERROR, "transcript_unread"),
        };
        let body = json!({ "error": self.to_string(), "code": code });
        (status, Json(body)).into_response()
    }
}

async fn guard(auth: &dyn Authorize, headers: &HeaderMap, q: &TokenQuery) -> Result<(), Response> {
    auth.authorize(headers, q.token.as_deref())
        .await
        .map(drop)
        .map_err(|status| (status, Json(json!({ "error": "not allowed" }))).into_response())
}

macro_rules! guarded {
    ($s:expr, $h:expr, $q:expr) => {
        if let Err(r) = guard(&*$s.auth, &$h, &$q).await {
            return r;
        }
    };
}

/// Only the person who holds the hub ([`Authorize::authorize_holder`]): their
/// own sign-in or the Desk paired with it, never the hub's own token alone,
/// another person's, an agent's or a session's; from the `Authorization`
/// header alone, never a token in the address, which logs keep.
pub(crate) async fn holder_guard(
    auth: &dyn Authorize,
    headers: &HeaderMap,
    q: &TokenQuery,
    why: &str,
) -> Result<Option<String>, Response> {
    header_only(q)?;
    auth.authorize_holder(headers, None)
        .await
        .map_err(|status| not_theirs(status, why))
}

/// Whoever isn't let in as the person, told `why`, or that it couldn't be
/// read who they are.
fn not_theirs(status: StatusCode, why: &str) -> Response {
    let why = match status {
        StatusCode::SERVICE_UNAVAILABLE => CANT_TELL,
        _ => why,
    };
    (status, Json(json!({ "error": why }))).into_response()
}

/// Said when who asks couldn't be looked up.
pub(crate) const CANT_TELL: &str =
    "Desk couldn't check who is asking just now. Try again in a moment.";

/// Refuses a token in the address, which logs keep.
#[allow(clippy::result_large_err)]
pub(crate) fn header_only(q: &TokenQuery) -> Result<(), Response> {
    match q.token {
        Some(_) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "This takes the token in the Authorization header only." })),
        )
            .into_response()),
        None => Ok(()),
    }
}

/// An engine's own sign-in is the hub holder's alone: it signs that
/// engine's CLI in for every session after, and shows its one-time code.
const ONLY_YOU_SIGN_IN: &str = "Only the person whose Desk this is signs its engines in.";

/// What may use extra usage is the hub holder's alone to say yes to.
const ONLY_YOU_SPEND: &str = "Only the person whose Desk this is can agree to extra usage. If that is you, go ahead from Desk on your computer.";

/// What a move by hand may cost, once whoever asks may ask it. The person's
/// yes to extra usage (`said_yes`) is taken only from the hub's holder, by
/// their own sign-in or the Desk paired with it ([`yes_from`]). An app that says it can show
/// the warning (`warns`) has it to show first. One that says neither is an
/// older app, which moves sessions with the hub's own token: its move is
/// made as it was before the warning, and no one else's is.
async fn may_cost(
    s: &ApiState,
    h: &HeaderMap,
    q: &TokenQuery,
    said_yes: bool,
    warns: bool,
) -> Result<MayCost, Response> {
    if said_yes {
        persons_yes(&*s.auth, h, q).await?;
        return Ok(MayCost::PersonSaidYes);
    }
    guard(&*s.auth, h, q).await?;
    let theirs = !warns
        && (s.auth.is_hub_token(h) || holder_guard(&*s.auth, h, q, ONLY_YOU_SPEND).await.is_ok());
    Ok(match theirs {
        true => MayCost::OlderApp,
        false => MayCost::No,
    })
}

/// Who gives the person's yes to a charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum YesFrom {
    /// The Desk paired with them, which is no administrator.
    Desk,
    /// Their own sign-in, an administrator's.
    SignIn,
}

/// Who gives the person's yes with this request, by the `Authorization`
/// header alone: their own Desk, or their own sign-in. No other device paired
/// with them does, nor the hub's token, an agent's or anyone else's.
pub(crate) async fn yes_from(
    auth: &dyn Authorize,
    headers: &HeaderMap,
) -> Result<YesFrom, StatusCode> {
    match auth.authorize_desk(headers).await {
        Ok(_) => return Ok(YesFrom::Desk),
        Err(StatusCode::SERVICE_UNAVAILABLE) => return Err(StatusCode::SERVICE_UNAVAILABLE),
        Err(_) => {}
    }
    // A device is no administrator, and the hub's token is no person.
    auth.authorize(headers, None).await?;
    auth.authorize_holder(headers, None).await?;
    Ok(YesFrom::SignIn)
}

/// [`yes_from`], or the refusal: what the person can do from elsewhere.
async fn persons_yes(
    auth: &dyn Authorize,
    h: &HeaderMap,
    q: &TokenQuery,
) -> Result<YesFrom, Response> {
    header_only(q)?;
    yes_from(auth, h)
        .await
        .map_err(|status| not_theirs(status, ONLY_YOU_SPEND))
}

/// Lets in who may ask for what may be charged, and says whether it is for
/// their yes alone. With that yes (`said_yes`), only the person ([`yes_from`]):
/// their Desk is let in for it and for nothing else, so what it asks goes on
/// only where there is a charge to agree to ([`nothing_held`]). Else an
/// administrator, as for anything asked here.
pub(crate) async fn yes_guard(
    auth: &dyn Authorize,
    h: &HeaderMap,
    q: &TokenQuery,
    said_yes: bool,
) -> Result<bool, Response> {
    match said_yes {
        true => Ok(persons_yes(auth, h, q).await? == YesFrom::Desk),
        false => guard(auth, h, q).await.map(|()| false),
    }
}

/// Said to the person's Desk whose yes comes when no login is held: there is
/// no charge to agree to, so nothing was done.
pub(crate) fn nothing_held() -> DeskError {
    DeskError::Conflict("This login is no longer held; start it again".into())
}

/// Whether a start of `engine` on `model`, on the login `named`, is one the
/// person is warned of now.
pub(crate) fn warned_of(
    desk: &Desk,
    engine: crate::engine::Engine,
    named: Option<Option<Uuid>>,
    model: Option<&str>,
) -> bool {
    let model = model.map(str::trim).filter(|m| !m.is_empty());
    desk.start_may_charge(engine, named, model).is_some()
}

macro_rules! holder_only {
    ($s:expr, $h:expr, $q:expr, $why:expr) => {
        if let Err(r) = holder_guard(&*$s.auth, &$h, &$q, $why).await {
            return r;
        }
    };
}

/// On a machine whose groups come from its grants, the sidebar's routes
/// change nothing: its groups are the home's to say.
macro_rules! granted_layout {
    ($s:expr) => {
        if let Some(e) = $s.desk.layout_refused() {
            return e.into_response();
        }
    };
}

type S = State<Arc<ApiState>>;
type Q = Query<TokenQuery>;

async fn list(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    Json(s.desk.listed()).into_response()
}

/// Which spend a route asks for: a period (`day`, `week`, `month`,
/// `five_hours`, in the person's timezone) or `from`/`to`, grouped `by`.
#[derive(Debug, Deserialize)]
struct SpendParams {
    period: Option<String>,
    from: Option<chrono::DateTime<chrono::Utc>>,
    to: Option<chrono::DateTime<chrono::Utc>>,
    by: Option<String>,
    limit: Option<usize>,
    session: Option<Uuid>,
    engine: Option<String>,
    account: Option<String>,
    /// The ledger's page to go on from: a page's `next`.
    before: Option<String>,
}

/// Most rows a spend view returns.
const MAX_SPEND_ROWS: usize = 500;

impl SpendParams {
    fn window(
        &self,
        desk: &Desk,
    ) -> Result<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>), DeskError> {
        let now = chrono::Utc::now();
        let to = self.to.unwrap_or(now);
        let from = match (&self.period, self.from) {
            (Some(p), _) => {
                let period = crate::ledger::Period::parse(p).map_err(|_| {
                    DeskError::Invalid("period is day, week, month or five_hours".into())
                })?;
                desk.period_start(period, now)
            }
            (None, Some(from)) => from,
            (None, None) => desk.period_start(crate::ledger::Period::Day, now),
        };
        if from > to {
            return Err(DeskError::Invalid("from is after to".into()));
        }
        Ok((from, to))
    }

    fn filter(&self) -> Result<crate::ledger_store::Filter, DeskError> {
        Ok(crate::ledger_store::Filter {
            engine: self
                .engine
                .as_deref()
                .map(crate::engine::Engine::parse)
                .transpose()
                .map_err(|_| DeskError::Invalid("that isn't an engine".into()))?,
            account: self.account.clone(),
            session: self.session,
            seen: None,
        })
    }
}

fn spend_params(p: Result<Query<SpendParams>, QueryRejection>) -> Result<SpendParams, DeskError> {
    p.map(|Query(p)| p)
        .map_err(|e| DeskError::Invalid(e.body_text()))
}

/// The budgets, where each stands, the breakers and their rules.
async fn budgets(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    s.desk.budgets_view().await.map(Json).into_response()
}

async fn put_budget(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<crate::service::NewBudget>,
) -> Response {
    guarded!(s, h, q);
    s.desk
        .put_budget(b, By::you())
        .await
        .map(Json)
        .into_response()
}

async fn patch_budget(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(p): Json<crate::service::BudgetPatch>,
) -> Response {
    guarded!(s, h, q);
    s.desk
        .patch_budget(id, p, By::you())
        .await
        .map(Json)
        .into_response()
}

async fn delete_budget(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .delete_budget(id, By::you())
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

async fn breaker_rules(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(r): Json<crate::service::Rules>,
) -> Response {
    guarded!(s, h, q);
    s.desk.set_breaker_rules(r).await.map(Json).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlanPauseBody {
    percent: Option<f64>,
    coordinate_past: Option<bool>,
}

/// The person sets the plan limit (new background work pauses from this
/// share of a plan window, 1-100), whether their bosses keep coordinating
/// past it, or both.
async fn breaker_plan(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<PlanPauseBody>,
) -> Response {
    guarded!(s, h, q);
    set_plan(&s.desk, b)
        .await
        .map(|()| {
            Json(serde_json::json!({
                "planPauseAt": s.desk.plan_pause_at(),
                "coordinatePast": s.desk.plan_coordinate_past(),
            }))
        })
        .into_response()
}

async fn set_plan(desk: &Desk, b: PlanPauseBody) -> Result<(), DeskError> {
    if b.percent.is_none() && b.coordinate_past.is_none() {
        return Err(DeskError::Invalid(
            "say the plan limit, whether to keep coordinating past it, or both".into(),
        ));
    }
    if let Some(percent) = b.percent {
        desk.set_plan_pause_at(percent).await?;
    }
    if let Some(on) = b.coordinate_past {
        desk.set_plan_coordinate_past(on).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct BreakerBody {
    subject: String,
}

/// The person lets what a breaker holds go on.
async fn breaker_continue(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<BreakerBody>,
) -> Response {
    guarded!(s, h, q);
    s.desk
        .breaker_continue(&b.subject, By::you())
        .map(Json)
        .into_response()
}

/// The person leaves what a breaker holds paused.
async fn breaker_keep(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<BreakerBody>,
) -> Response {
    guarded!(s, h, q);
    s.desk.breaker_keep(&b.subject).map(Json).into_response()
}

/// What sessions spent, summed and grouped.
async fn spend(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    p: Result<Query<SpendParams>, QueryRejection>,
) -> Response {
    guarded!(s, h, q);
    let run = async {
        let p = spend_params(p)?;
        let (from, to) = p.window(&s.desk)?;
        let by =
            crate::ledger::SpendBy::parse(p.by.as_deref().unwrap_or("session")).map_err(|_| {
                DeskError::Invalid(
                    "by is session, project, day, engine, account, group or work".into(),
                )
            })?;
        s.desk
            .spend(&crate::service::SpendQuery {
                by,
                from,
                to,
                limit: p.limit.unwrap_or(50).clamp(1, MAX_SPEND_ROWS),
                filter: p.filter()?,
            })
            .await
    };
    run.await.map(Json).into_response()
}

/// The ledger's calls themselves, newest first, a page at a time.
async fn ledger(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    p: Result<Query<SpendParams>, QueryRejection>,
) -> Response {
    guarded!(s, h, q);
    let run = async {
        let p = spend_params(p)?;
        let (from, to) = match (p.period.is_some(), p.from) {
            (false, None) => (
                chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
                p.to.unwrap_or_else(chrono::Utc::now),
            ),
            _ => p.window(&s.desk)?,
        };
        s.desk
            .ledger_page(from, to, &p.filter()?, p.before.as_deref())
            .await
    };
    run.await.map(Json).into_response()
}

/// Every engine: its program, version and sign-in, and where Desk runs it.
async fn engines(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    Json(s.desk.engines()).into_response()
}

/// Every engine read again now, as after Desk installed one or signed one
/// in, rather than at the hourly read.
/// Reads every engine again; how often is counted for each caller.
async fn engines_read(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    let caller = match s.auth.authorize(&h, q.token.as_deref()).await {
        Ok(caller) => caller,
        Err(status) => return (status, Json(json!({ "error": "not allowed" }))).into_response(),
    };
    Json(s.desk.engines_read_now(caller.as_deref()).await).into_response()
}

#[derive(Deserialize)]
struct EngineBody {
    engine: crate::engine::Engine,
    /// Devin's flow for a computer with no browser: a code pasted back
    /// from the page. Codex has only the one.
    #[serde(default)]
    manual: bool,
}

/// Signs an engine's own CLI in on a terminal of the hub's own (Codex's
/// device sign-in, Devin's login), for the hub's holder alone (every
/// sign-in route is `holder_only!`): the page to open, and the code to type
/// there or whether to paste back the code it gives, once it shows them;
/// or, for Devin's login on this computer, that it waits in the browser it
/// opened itself (`browser`).
async fn start_engine_sign_in(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<EngineBody>,
) -> Response {
    holder_only!(s, h, q, ONLY_YOU_SIGN_IN);
    match s.desk.start_engine_sign_in(b.engine, b.manual) {
        Ok(view) => (StatusCode::ACCEPTED, Json(view)).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn engine_sign_in(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    holder_only!(s, h, q, ONLY_YOU_SIGN_IN);
    s.desk.engine_sign_in(id).map(Json).into_response()
}

/// The code a sign-in's page gave (`token`, or `code`), never kept or
/// logged.
#[derive(Deserialize)]
struct TokenBody {
    #[serde(alias = "code")]
    token: String,
}

/// The code Devin's page gave, typed into the sign-in waiting for it;
/// 409 when that sign-in isn't waiting for one.
async fn engine_sign_in_token(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(b): Json<TokenBody>,
) -> Response {
    holder_only!(s, h, q, ONLY_YOU_SIGN_IN);
    s.desk
        .engine_sign_in_token(id, &b.token)
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

async fn cancel_engine_sign_in(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
) -> Response {
    holder_only!(s, h, q, ONLY_YOU_SIGN_IN);
    s.desk
        .cancel_engine_sign_in(id)
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

/// The person's engine accounts, the store their sign-ins are kept in
/// (none: this Desk keeps none), and any sign-in under way.
async fn accounts(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    Json(json!({
        "accounts": s.desk.accounts(),
        "store": s.desk.accounts_store(),
        "signIns": s.desk.account_sign_ins(),
        "needs": s.desk.account_needs(),
        "autoSwitch": s.desk.auto_switch(),
        "problems": s.desk.sign_in_problems(),
        "ownPlanKey": s.desk.own_plan_key(),
    }))
    .into_response()
}

/// Signs an account in again: with a pasted token, kept for it once Claude
/// Code signs in by it (201); without one, its sign-in begins (202).
async fn sign_in_again(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(again): Json<crate::engine_accounts::SignInAgain>,
) -> Response {
    guarded!(s, h, q);
    match s.desk.sign_in_again(id, again).await {
        Ok(added @ crate::service::Added::Account { .. }) => {
            (StatusCode::CREATED, Json(added)).into_response()
        }
        Ok(added @ crate::service::Added::SignIn { .. }) => {
            (StatusCode::ACCEPTED, Json(added)).into_response()
        }
        Err(e) => e.into_response(),
    }
}

/// Adds an account: with a pasted token, kept once Claude Code signs in by
/// it; without, signing in through `claude setup-token` begins.
async fn add_account(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(new): Json<crate::engine_accounts::NewAccount>,
) -> Response {
    guarded!(s, h, q);
    match s.desk.add_account(new).await {
        Ok(added @ crate::service::Added::Account { .. }) => {
            (StatusCode::CREATED, Json(added)).into_response()
        }
        Ok(added @ crate::service::Added::SignIn { .. }) => {
            (StatusCode::ACCEPTED, Json(added)).into_response()
        }
        Err(e) => e.into_response(),
    }
}

async fn update_account(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(p): Json<crate::engine_accounts::AccountPatch>,
) -> Response {
    guarded!(s, h, q);
    s.desk.update_account(id, p).await.map(Json).into_response()
}

async fn remove_account(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .remove_account(id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

/// An account's sign-in, for Desk's native side to copy to one of the
/// person's machines over its SSH connection: the hub's own (gateway)
/// token only, never a signed-in person's, an administrator's included;
/// from the `Authorization` header alone (never a token in the address,
/// which logs keep); once a minute per account; and never kept by anything
/// between (`no-store`). Desk's page can't ask it: it isn't on the broker's
/// list.
async fn hand_over_account(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
) -> Response {
    if q.token.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "a sign-in is handed over only to a token in the Authorization header"})),
        )
            .into_response();
    }
    if !s.auth.is_hub_token(&h) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "a sign-in is handed over only to the hub's own token"})),
        )
            .into_response();
    }
    {
        let now = std::time::Instant::now();
        let mut handed = s.handed.lock();
        handed.retain(|_, at| now.duration_since(*at) < HAND_OVER_EVERY);
        if handed.contains_key(&id) {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error": "that sign-in was handed over a moment ago: try again in a minute"})),
            )
                .into_response();
        }
        handed.insert(id, now);
    }
    match s.desk.hand_over_account(id).await {
        Ok(handed) => (
            [
                (axum::http::header::CACHE_CONTROL, "no-store"),
                (axum::http::header::PRAGMA, "no-cache"),
            ],
            Json(handed),
        )
            .into_response(),
        Err(e) => e.into_response(),
    }
}

/// "OK" on a sign-in problem the person has dealt with.
async fn dismiss_problem(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk.dismiss_sign_in_problem(id);
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwitchAllBody {
    #[serde(default = "claude")]
    engine: crate::engine::Engine,
    /// The account they're on; `null`, the CLI's own sign-in.
    from: Option<Uuid>,
    to: Option<Uuid>,
    /// The person was warned that it may use extra usage, and said yes.
    #[serde(default)]
    may_cost: bool,
    /// The app can show that warning, and ask again with their yes.
    #[serde(default)]
    warns_of_cost: bool,
}

fn claude() -> crate::engine::Engine {
    crate::engine::Engine::Claude
}

/// Moves every session on one account to another: "Switch all".
async fn switch_all(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<SwitchAllBody>,
) -> Response {
    let may = match may_cost(&s, &h, &q, b.may_cost, b.warns_of_cost).await {
        Ok(may) => may,
        Err(refused) => return refused,
    };
    let done = s
        .desk
        .switch_all_as(b.engine, b.from, b.to, By::you(), may)
        .await;
    if let (Ok(done), MayCost::OlderApp) = (&done, may) {
        let moved = [&done.now[..], &done.after_turn[..], &done.next_start[..]].concat();
        s.desk.older_app_moved(b.engine, b.to, &moved);
    }
    done.map(Json).into_response()
}

/// "Not now" on an account need.
async fn put_off_need(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<String>) -> Response {
    guarded!(s, h, q);
    s.desk.put_off(&id);
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StandingBody {
    accounts: Vec<crate::engine_accounts::StandingElsewhere>,
    /// The sender's clock as it sent this: what its times are shifted by.
    #[serde(default)]
    sent_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// What the person's other computers know of their accounts' plans, passed
/// on by Desk.
async fn learn_standing(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<StandingBody>,
) -> Response {
    guarded!(s, h, q);
    s.desk.learn_standing(b.accounts, b.sent_at).await;
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
struct OwnSignInBody {
    /// The account this computer's Claude Code is signed in to; none: none
    /// of the person's accounts.
    account: Option<Uuid>,
}

/// "This computer's sign-in is …": which of the person's accounts it is.
async fn own_sign_in(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<OwnSignInBody>,
) -> Response {
    guarded!(s, h, q);
    s.desk
        .link_own_sign_in(b.account)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

#[derive(Deserialize)]
struct OnBody {
    on: bool,
}

/// "Switch automatically when an account hits its limit".
async fn auto_switch(State(s): S, h: HeaderMap, Query(q): Q, Json(b): Json<OnBody>) -> Response {
    guarded!(s, h, q);
    s.desk
        .set_auto_switch(b.on)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

#[derive(Deserialize)]
struct CodeBody {
    code: String,
}

/// The code the sign-in page showed, typed into the sign-in waiting for it.
async fn sign_in_code(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(b): Json<CodeBody>,
) -> Response {
    guarded!(s, h, q);
    s.desk.sign_in_code(id, &b.code).map(Json).into_response()
}

/// The page that comes back by itself for a sign-in made from another
/// computer, for the Desk that forwards its port.
async fn sign_in_direct(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk.sign_in_direct(id).map(Json).into_response()
}

async fn cancel_sign_in(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .cancel_sign_in(id)
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwitchBody {
    /// The account; `null`, the CLI's own sign-in.
    account: Option<Uuid>,
    /// The person was warned that it may use extra usage, and said yes.
    #[serde(default)]
    may_cost: bool,
    /// The app can show that warning, and ask again with their yes.
    #[serde(default)]
    warns_of_cost: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckAnywayBody {
    /// The account; `null`, the CLI's own sign-in. Left out, it is refused:
    /// the read may be charged, so it is never of a login not named.
    #[serde(default, deserialize_with = "crate::model::present")]
    account: Option<Option<Uuid>>,
    /// The person was warned that it may use extra usage, and said yes.
    #[serde(default)]
    may_cost: bool,
}

/// Reads one Claude login at its limit, once, when the person, warned that
/// the read may be charged as extra usage, says yes (`mayCost`): Check now's
/// `askAnyway`.
async fn check_anyway(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<CheckAnywayBody>,
) -> Response {
    if let Err(r) = persons_yes(&*s.auth, &h, &q).await {
        return r;
    }
    let Some(account) = b.account else {
        return DeskError::Invalid("Say which login to check: `account`.".into()).into_response();
    };
    if !b.may_cost {
        return DeskError::Invalid(
            "This check may be charged as extra usage: it needs your yes.".into(),
        )
        .into_response();
    }
    s.desk.check_anyway(account).await.map(Json).into_response()
}

/// Moves a session to another account: now when it is idle, once its turn
/// ends when it works.
async fn switch_account(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(b): Json<SwitchBody>,
) -> Response {
    let may = match may_cost(&s, &h, &q, b.may_cost, b.warns_of_cost).await {
        Ok(may) => may,
        Err(refused) => return refused,
    };
    let was = s.desk.view(id).map(|v| v.account.map(|a| a.id)).ok();
    let done = s
        .desk
        .switch_account_as(id, b.account, Some(By::you()), may)
        .await;
    if let (Ok(view), MayCost::OlderApp) = (&done, may) {
        if was != Some(b.account) {
            s.desk.older_app_moved(view.engine, b.account, &[id]);
        }
    }
    done.map(Json).into_response()
}

/// A start as New session asks it, or as a plan's ticket on this machine
/// for its plan's boss (`boss`, `local:<agent>`), run by it from launch,
/// under the session id its plan gave it (`id`), so a start sent again is
/// the same one ([`Desk::create_held`]). A plan's ticket has its folder's
/// dependencies installed as it starts (`deps`).
#[derive(Deserialize)]
struct Start {
    #[serde(flatten)]
    new: NewSession,
    #[serde(default)]
    boss: Option<String>,
    #[serde(default)]
    id: Option<Uuid>,
    #[serde(default)]
    deps: bool,
    /// A plan's start of its ticket again (only its hub's plan runner says
    /// so): its boss's own earlier session of it, resting in its worktree,
    /// gives way ([`crate::Desk::create_held`]).
    #[serde(default)]
    free_resting: bool,
    /// With `free_resting`, the session its ticket names now, which never
    /// gives way.
    #[serde(default)]
    assigned: Option<Uuid>,
    /// What a plan's start carries in from outside, as the hub that handed
    /// it judged it: null, nothing; absent (a hub, or a Desk carrying it,
    /// older than that), taken as carrying some when handed for a boss.
    #[serde(default, deserialize_with = "crate::model::present")]
    outside: Option<Option<String>>,
    /// A session Desk starts here for work handed on from the person's own
    /// computer, which keeps its brief for `id` ([`Desk::create_handed`]).
    #[serde(default)]
    handed: bool,
    /// The person was warned that it may be charged, and said yes: for their
    /// own start alone.
    #[serde(default, rename = "mayCost")]
    may_cost: bool,
}

/// What a start handed for a boss whose hub didn't say what it carries in
/// is taken to carry.
const HANDED_UNSAID: &str = "a start handed from another computer that didn't say what it carried";

/// Whether a phone that may run things may start `start`: the person's own
/// session, whose approvals are asked of them. Every field is named, so a
/// new one is settled here.
fn phone_may_start(start: &Start) -> Result<(), PhoneRefused> {
    let Start {
        new,
        boss,
        id,
        deps,
        free_resting,
        assigned,
        outside,
        handed,
        // The hub's holder is asked for it, which a phone never is.
        may_cost: _,
    } = start;
    let NewSession {
        engine: _,
        view: _,
        name: _,
        cwd: _,
        goal: _,
        worktree: _,
        fresh_worktree: _,
        worktree_beside: _,
        prompt: _,
        // Who is asked, Desk or its terminal: the person either way.
        approvals: _,
        approve_for_me,
        fast: _,
        model: _,
        // One of the person's own logins.
        account: _,
        env,
        group: _,
        review_of,
    } = new;
    let desks_own = boss.is_some()
        || id.is_some()
        || *deps
        || *free_resting
        || assigned.is_some()
        || outside.is_some()
        || *handed
        // It could have the engine load and run anything.
        || !env.is_empty()
        || review_of.is_some();
    match (desks_own, approve_for_me) {
        (true, _) => Err(PhoneRefused::NotAllowed),
        (false, true) => Err(PhoneRefused::NeedsFaceId),
        (false, false) => Ok(()),
    }
}

/// What the person can do about a start refused on a phone, where they are
/// never asked whether to go ahead all the same.
fn or_at_desk(refused: DeskError) -> DeskError {
    match refused {
        DeskError::AtLimit(why) => DeskError::AtLimit(format!(
            "{why}. To go ahead all the same, start it in Desk on your computer"
        )),
        refused => refused,
    }
}

async fn create(State(s): S, h: HeaderMap, Query(q): Q, Json(start): Json<Start>) -> Response {
    // The person's own start: any other names whose it is, or what it is of.
    let own = start.boss.is_none()
        && start.id.is_none()
        && !start.deps
        && start.outside.is_none()
        && !start.handed
        && start.new.review_of.is_none();
    // Counted below only where the person was asked for here.
    let said_yes = own && start.may_cost;
    let only_yes = match yes_guard(&*s.auth, &h, &q, said_yes).await {
        Ok(only_yes) => only_yes,
        Err(r) => return r,
    };
    // Before anything of it is kept, its environment among them.
    let new = &start.new;
    if only_yes && !warned_of(&s.desk, new.engine, new.account, new.model.as_deref()) {
        return nothing_held().into_response();
    }
    if s.auth.phone().is_some() {
        if let Err(refused) = phone_may_start(&start) {
            return refused.into_response();
        }
    }
    match (start.boss, start.id) {
        (Some(boss), id) => {
            let outside = start
                .outside
                .unwrap_or_else(|| Some(HANDED_UNSAID.to_string()));
            s.desk
                .create_held(
                    start.new,
                    &boss,
                    id,
                    start.deps,
                    start.free_resting.then_some(start.assigned),
                    outside,
                )
                .await
        }
        // Only a plan's start says what it carries in, or has dependencies
        // installed.
        (None, None) if start.deps || start.outside.is_some() => {
            s.desk
                .create_chosen_carrying(start.new, start.deps, start.outside.flatten())
                .await
        }
        (None, None) => s
            .desk
            .create_asked(start.new, false, said_yes)
            .await
            .map_err(match s.auth.phone().is_some() {
                true => or_at_desk,
                false => or_update,
            }),
        (None, Some(id)) if start.handed => s.desk.create_handed(start.new, id).await,
        (None, Some(_)) => Err(DeskError::Invalid(
            "Only a plan's ticket started for its boss, or work handed on, names its session."
                .into(),
        )),
    }
    .map(Json)
    .into_response()
}

async fn update(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(p): Json<SessionPatch>,
) -> Response {
    guarded!(s, h, q);
    s.desk.update(id, p).map(Json).into_response()
}

/// Removes a session from Desk, its engine's transcript kept.
async fn forget(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .remove(id, Removal::default())
        .await
        .map(|_| StatusCode::NO_CONTENT)
        .into_response()
}

/// Removes a session from Desk, and its engine's transcript when asked.
async fn remove(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    body: Result<Json<Removal>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let how = match body {
        Ok(Json(how)) => how,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    s.desk.remove(id, how).await.map(Json).into_response()
}

async fn end(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .end(id, Some(By::you()))
        .await
        .map(Json)
        .into_response()
}

async fn closing(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk.closing(id).await.map(Json).into_response()
}

async fn closed(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    s.desk.closed_sessions().await.map(Json).into_response()
}

async fn hidden(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    s.desk.hidden_sessions().await.map(Json).into_response()
}

/// Starts tracking a removed CLI session again.
async fn unhide(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path((engine, cli)): Path<(String, String)>,
) -> Response {
    guarded!(s, h, q);
    let engine = match CliEngine::parse(&engine) {
        Ok(e) => e,
        Err(e) => return DeskError::Invalid(e.to_string()).into_response(),
    };
    s.desk.unhide(engine, &cli);
    StatusCode::NO_CONTENT.into_response()
}

async fn clear(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    body: Result<Json<Clearing>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let c = match body {
        Ok(Json(c)) => c,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    s.desk.clear_finished(c).await.map(Json).into_response()
}

async fn stop(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk.stop(id, Some(By::you())).map(Json).into_response()
}

async fn interrupt(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .interrupt(id, Some(By::you()))
        .map(Json)
        .into_response()
}

async fn allow_asked(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    if s.auth.phone().is_some() {
        return PhoneRefused::NeedsFaceId.into_response();
    }
    s.desk
        .allow_asked(id, Some(By::you()))
        .await
        .map(Json)
        .into_response()
}

async fn dismiss_asked(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .dismiss_asked(id, Some(By::you()))
        .map(Json)
        .into_response()
}

#[derive(Deserialize, Default)]
struct ResumeBody {
    prompt: Option<String>,
}

async fn resume(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    body: Option<Json<ResumeBody>>,
) -> Response {
    guarded!(s, h, q);
    let prompt = body
        .and_then(|Json(b)| b.prompt)
        .filter(|p| !p.trim().is_empty());
    s.desk
        .resume(id, prompt, Some(By::you()))
        .await
        .map(Json)
        .into_response()
}

/// Stops it and resumes its conversation: what a CLI that read the
/// terminal's colours only at its start needs to take new ones.
async fn restart(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .restart(id, None, By::you())
        .await
        .map(Json)
        .into_response()
}

/// The colours Desk draws its terminals in ([`crate::vt::Colors`]).
async fn terminal_colors(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(colors): Json<crate::vt::Colors>,
) -> Response {
    guarded!(s, h, q);
    s.desk
        .set_terminal_colors(colors)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

#[derive(Deserialize)]
struct DecideBody {
    decision: Decision,
    /// A phone's: the revision of the request it showed.
    #[serde(default)]
    revision: Option<String>,
}

async fn decide(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path((id, approval)): Path<(Uuid, Uuid)>,
    Json(b): Json<DecideBody>,
) -> Response {
    guarded!(s, h, q);
    let judged = match s.auth.phone() {
        Some(_) => {
            let revision = b.revision.as_deref();
            match s
                .desk
                .phone_may_decide(id, approval, b.decision, revision)
                .await
            {
                Ok(Ok(judged)) => judged,
                Ok(Err(refused)) => return refused.into_response(),
                Err(e) => return e.into_response(),
            }
        }
        None => None,
    };
    s.desk
        .decide_judged(id, approval, b.decision, Some(By::you()), judged.as_ref())
        .map(Json)
        .into_response()
}

#[derive(Deserialize)]
struct RestoreBody {
    ids: Vec<Uuid>,
}

async fn restore(State(s): S, h: HeaderMap, Query(q): Q, Json(b): Json<RestoreBody>) -> Response {
    guarded!(s, h, q);
    Json(s.desk.restore(&b.ids, Some(By::you())).await).into_response()
}

async fn dismiss_restore(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    s.desk.dismiss_restore();
    StatusCode::NO_CONTENT.into_response()
}

/// The largest message one of Desk's sockets takes, in one frame: a paste
/// into a terminal or a voice event, with room to spare.
const SOCKET_MAX_MESSAGE: usize = 16 * 1024 * 1024;

/// The largest a phone's take, which may have many open: it sends a longer
/// paste in pieces.
const PHONE_SOCKET_MAX_MESSAGE: usize = 64 * 1024;

fn bounded(ws: WebSocketUpgrade, phone: Option<&Phone>) -> WebSocketUpgrade {
    let max = phone.map_or(SOCKET_MAX_MESSAGE, |_| PHONE_SOCKET_MAX_MESSAGE);
    ws.max_message_size(max).max_frame_size(max)
}

/// Serves a view over `ws`, if a phone has room for one more.
fn viewed<F: Future<Output = ()> + Send + 'static>(
    ws: WebSocketUpgrade,
    phone: Option<Phone>,
    serve: impl FnOnce(WebSocket, Option<Phone>) -> F + Send + 'static,
) -> Response {
    let view = phone.as_ref().map(Phone::view);
    if matches!(view, Some(None)) {
        let body = json!({ "error": "This phone has its most views open already." });
        return (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
    }
    bounded(ws, phone.as_ref()).on_upgrade(move |socket| async move {
        let _view = view;
        serve(socket, phone).await;
    })
}

async fn events(State(s): S, h: HeaderMap, Query(q): Q, ws: WebSocketUpgrade) -> Response {
    guarded!(s, h, q);
    let (desk, phone) = (s.desk.clone(), s.auth.phone().cloned());
    viewed(ws, phone, move |socket, phone| {
        stream_events(socket, desk, phone)
    })
}

/// `e` as it is sent: to a phone, only what it may read, with the secrets in
/// its sessions hidden.
async fn told(desk: &Desk, to_phone: bool, e: DeskEvent) -> Result<Option<Message>, DeskError> {
    let e = match to_phone {
        true => e.for_phone(),
        false => Some(e),
    };
    let Some(e) = e else {
        return Ok(None);
    };
    let of_sessions = matches!(e, DeskEvent::Snapshot { .. } | DeskEvent::Session { .. });
    let text = match to_phone && of_sessions {
        true => {
            desk.told_to_phone(move || serde_json::to_value(e), hide_in)
                .await?
        }
        false => serde_json::to_string(&e).unwrap_or_else(|_| "{}".into()),
    };
    Ok(Some(Message::text(text)))
}

/// Sends `e` over `tx`, if it may be read there; whether to go on. A phone
/// that can't be told of a session is let go, to start afresh.
async fn tell(
    tx: &mut SplitSink<WebSocket, Message>,
    desk: &Desk,
    to_phone: bool,
    e: DeskEvent,
) -> bool {
    match told(desk, to_phone, e).await {
        Ok(None) => true,
        Ok(Some(m)) => tx.send(m).await.is_ok(),
        Err(e) => {
            tracing::warn!(error = %e, "a phone couldn't be told of a session");
            let _ = tx.send(Message::Close(None)).await;
            false
        }
    }
}

/// Takes nothing but its close from the client.
async fn stream_events(socket: WebSocket, desk: Desk, phone: Option<Phone>) {
    let (mut tx, mut rx) = socket.split();
    let (snapshot, mut changes) = desk.subscribe();
    let to_phone = phone.is_some();
    if !tell(&mut tx, &desk, to_phone, snapshot).await {
        return;
    }
    loop {
        tokio::select! {
            () = gone(phone.as_ref()) => {
                let _ = tx.send(Message::Close(None)).await;
                return;
            }
            change = changes.recv() => match change {
                Ok(e) => if !tell(&mut tx, &desk, to_phone, e).await { return },
                // Fell behind: start again from a fresh snapshot.
                Err(RecvError::Lagged(_)) => {
                    let (snapshot, fresh) = desk.subscribe();
                    changes = fresh;
                    if !tell(&mut tx, &desk, to_phone, snapshot).await { return }
                }
                Err(RecvError::Closed) => return,
            },
            incoming = rx.next() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

async fn pty(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    ws: WebSocketUpgrade,
) -> Response {
    guarded!(s, h, q);
    let phone = s.auth.phone().cloned();
    match s.desk.attach(id) {
        Ok(pty) => viewed(ws, phone, move |socket, phone| {
            stream_pty(socket, pty, "session", id, phone)
        }),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Resize { cols: u16, rows: u16 },
    Claim,
}

impl Control {
    /// What a phone needs to send it.
    fn needs(&self) -> Needs {
        match self {
            Self::Resize { .. } | Self::Claim => Needs::MayRun,
        }
    }
}

/// Bytes typed at a terminal.
const TYPED: Needs = Needs::MayRun;

/// A frame as the viewer `me` is sent it: output and snapshots as binary,
/// the terminal's size and this viewer's role as text.
fn pty_message(me: u64, frame: Frame) -> Option<Message> {
    match frame {
        Frame::Bytes(bytes) => Some(Message::Binary(bytes)),
        Frame::Size { cols, rows } => Some(Message::text(
            json!({ "type": "size", "cols": cols, "rows": rows }).to_string(),
        )),
        Frame::Active(active) => Some(Message::text(
            json!({ "type": "role", "active": active == Some(me), "free": active.is_none() })
                .to_string(),
        )),
        Frame::Exit => None,
    }
}

/// Whether `phone`'s viewer only looks on, as it is told.
fn read_only(phone: &Phone) -> Message {
    Message::text(json!({ "type": "readOnly", "readOnly": !phone.may_run() }).to_string())
}

/// Waits until what `phone` may do changes, whether it is still let in;
/// forever for anyone else.
async fn moved(phone: &mut Option<Phone>) -> bool {
    match phone {
        Some(phone) => phone.changed().await,
        None => std::future::pending().await,
    }
}

/// Logs, when dropped, that a viewer left.
struct Detached {
    kind: &'static str,
    id: Uuid,
    me: u64,
}

impl Drop for Detached {
    fn drop(&mut self) {
        tracing::info!(kind = self.kind, id = %self.id, viewer = self.me, "terminal viewer detached");
    }
}

/// Binary frames carry terminal bytes both ways; text frames carry control
/// messages: `resize` and `claim` from the viewer, `size` and `role` to it.
/// Only the active viewer's keys and size reach the terminal; a viewer that
/// falls behind is sent the screen again rather than losing bytes. A
/// `phone`'s viewer only looks on while it may not run things, whatever it
/// sends, from the moment that changes; it is told so (`readOnly`), and its
/// socket closes once it is let in no longer.
async fn stream_pty(
    socket: WebSocket,
    pty: Arc<crate::pty::Pty>,
    kind: &'static str,
    id: Uuid,
    mut phone: Option<Phone>,
) {
    let (mut tx, mut rx) = socket.split();
    let (viewer, frames, mut output) = pty.attach_as(phone.as_ref().is_none_or(Phone::may_run));
    let me = viewer.id();
    tracing::info!(kind, id = %id, viewer = me, "terminal viewer attached");
    let _detached = Detached { kind, id, me };
    if let Some(p) = &phone {
        if tx.send(read_only(p)).await.is_err() {
            return;
        }
    }
    for frame in frames {
        if let Some(m) = pty_message(me, frame) {
            if tx.send(m).await.is_err() {
                return;
            }
        }
    }
    let lets = |phone: &Option<Phone>, needs: Needs| phone.as_ref().is_none_or(|p| p.has(needs));
    loop {
        tokio::select! {
            let_in = moved(&mut phone) => {
                let Some(p) = phone.as_ref().filter(|_| let_in) else {
                    let _ = tx.send(Message::Close(None)).await;
                    return;
                };
                match p.may_run() {
                    true => viewer.take_part(),
                    false => viewer.look_on(),
                }
                if tx.send(read_only(p)).await.is_err() { return }
            }
            out = output.recv() => match out {
                Ok(Frame::Exit) | Err(RecvError::Closed) => {
                    let _ = tx.send(Message::Close(None)).await;
                    return;
                }
                Ok(frame) => {
                    if let Some(m) = pty_message(me, frame) {
                        if tx.send(m).await.is_err() { return }
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    let (frames, fresh) = viewer.resync();
                    output = fresh;
                    for frame in frames {
                        if let Some(m) = pty_message(me, frame) {
                            if tx.send(m).await.is_err() { return }
                        }
                    }
                }
            },
            incoming = rx.next() => match incoming {
                Some(Ok(Message::Binary(_))) if !lets(&phone, TYPED) => {}
                Some(Ok(Message::Binary(bytes))) => {
                    if let Err(e) = viewer.input(&bytes) {
                        tracing::debug!(error = %e, "terminal input dropped");
                        return;
                    }
                }
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<Control>(&text) {
                    Ok(control) if !lets(&phone, control.needs()) => {}
                    Ok(Control::Resize { cols, rows }) => {
                        if let Err(e) = viewer.resize(cols, rows) {
                            tracing::debug!(error = %e, "terminal resize failed");
                        }
                    }
                    Ok(Control::Claim) => {
                        tracing::info!(kind, id = %id, viewer = me, "terminal viewer claimed");
                        viewer.claim();
                    }
                    Err(e) => tracing::debug!(error = %e, "unknown terminal control message"),
                },
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

/// What this hub can do that an older one can't, by name, so a newer Desk
/// asks for it only here: `fresh-worktree` (a separate copy that is always
/// a new branch), `folder-remotes` (a listing says its repository and where
/// it comes from), `keep-tickets` (a board with tickets of its own links
/// keeping them), `session-model` (a new session runs the model it is
/// given, and says it), `ticket-start-on` (a ticket's new session takes a
/// model, and a ticket is given to a session started on a machine),
/// `boss-session-model` (`[oversight.work] model`: the sessions a boss
/// starts run the person's default model as well as their default engine).
pub const FEATURES: &[&str] = &[
    "fresh-worktree",
    "folder-remotes",
    "keep-tickets",
    "session-model",
    "ticket-start-on",
    "boss-session-model",
];

async fn features(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    Json(json!({ "features": FEATURES })).into_response()
}

#[derive(Deserialize)]
struct FolderParams {
    token: Option<String>,
    path: Option<String>,
    #[serde(default)]
    hidden: bool,
}

impl IntoResponse for crate::folders::FolderError {
    fn into_response(self) -> Response {
        use crate::folders::FolderError as E;
        let status = match self {
            E::Outside => StatusCode::FORBIDDEN,
            E::NotFound => StatusCode::NOT_FOUND,
            E::NotAFolder => StatusCode::BAD_REQUEST,
            E::NoHome => StatusCode::CONFLICT,
            E::Unreadable | E::NotMade => StatusCode::INTERNAL_SERVER_ERROR,
            E::BadName | E::TooDeep => StatusCode::BAD_REQUEST,
            E::OutsideHome => StatusCode::FORBIDDEN,
        };
        (status, Json(json!({ "error": self.to_string() }))).into_response()
    }
}

/// The folders under the hub user's home or a live session's folder, for
/// choosing where a session runs.
/// A folder as New session reads it: its listing, and whether Claude Code
/// trusts it yet.
#[derive(Serialize)]
struct Listed {
    #[serde(flatten)]
    listing: crate::folders::Listing,
    /// A Claude Code session started there waits for the person to trust
    /// it, in its terminal.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    untrusted: bool,
}

async fn folders(State(s): S, h: HeaderMap, Query(q): Query<FolderParams>) -> Response {
    guarded!(s, h, q_token(&q));
    let (home, live) = (s.desk.home_folder(), s.desk.live_folders());
    let listing = tokio::task::spawn_blocking(move || {
        crate::folders::list(q.path.as_deref(), q.hidden, home.as_deref(), &live)
    })
    .await;
    match listing {
        Ok(Ok(listing)) => {
            let untrusted = s
                .desk
                .claude_untrusted(std::path::Path::new(&listing.path))
                .await;
            Json(Listed { listing, untrusted }).into_response()
        }
        Ok(Err(e)) => e.into_response(),
        Err(_) => crate::folders::FolderError::Unreadable.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MakeFolder {
    path: String,
}

/// Makes a folder inside the hub user's home for a session to run in (New
/// session on a machine): the person's, through Desk; `mkdir -p` there.
async fn make_folder(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(body): Json<MakeFolder>,
) -> Response {
    guarded!(s, h, q);
    let home = s.desk.home_folder();
    let made =
        tokio::task::spawn_blocking(move || crate::folders::make(&body.path, home.as_deref()))
            .await;
    match made {
        Ok(Ok(path)) => (StatusCode::CREATED, Json(json!({ "path": path }))).into_response(),
        Ok(Err(e)) => e.into_response(),
        Err(_) => crate::folders::FolderError::NotMade.into_response(),
    }
}

fn q_token(q: &FolderParams) -> TokenQuery {
    TokenQuery {
        token: q.token.clone(),
    }
}

async fn terminals(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    Json(s.desk.terminals()).into_response()
}

async fn create_terminal(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(new): Json<NewTerminal>,
) -> Response {
    guarded!(s, h, q);
    s.desk.create_terminal(new).await.map(Json).into_response()
}

async fn update_terminal(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(p): Json<TerminalPatch>,
) -> Response {
    guarded!(s, h, q);
    s.desk.update_terminal(id, p).map(Json).into_response()
}

async fn close_terminal(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .close_terminal(id)
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

async fn reopen_terminal(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk.reopen_terminal(id).await.map(Json).into_response()
}

async fn terminal_programs(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
) -> Response {
    guarded!(s, h, q);
    s.desk.terminal_programs(id).await.map(Json).into_response()
}

async fn terminal_pty(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    ws: WebSocketUpgrade,
) -> Response {
    guarded!(s, h, q);
    let phone = s.auth.phone().cloned();
    match s.desk.attach_terminal(id) {
        Ok(pty) => viewed(ws, phone, move |socket, phone| {
            stream_pty(socket, pty, "terminal", id, phone)
        }),
        Err(e) => e.into_response(),
    }
}

async fn layout(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    Json(s.desk.layout()).into_response()
}

/// `PUT /api/desk/layout`: the whole layout, and, optionally, the layout it
/// was made from. When that's given and the hub's has changed since (an
/// agent grouped something, a session was placed or forgotten), nothing is
/// written and it answers 409, so a write made meanwhile is never reverted:
/// the caller reads the layout again and makes its change to that.
#[derive(Deserialize)]
struct ReplaceLayout {
    #[serde(flatten)]
    layout: Layout,
    #[serde(default)]
    expected: Option<Layout>,
}

async fn replace_layout(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(r): Json<ReplaceLayout>,
) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    s.desk
        .change_layout_by_person(|before| match &r.expected {
            Some(expected) if expected != before => Err(DeskError::Conflict(
                "The layout changed since it was read: read it again.".into(),
            )),
            _ => Ok(r.layout.clone()),
        })
        .await
        .map(Json)
        .into_response()
}

async fn import_layout(State(s): S, h: HeaderMap, Query(q): Q, Json(i): Json<Import>) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    s.desk.import_layout(i).await.map(Json).into_response()
}

#[derive(Deserialize)]
struct NewGroup {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    items: Vec<String>,
    #[serde(default)]
    before: Option<String>,
}

async fn create_group(State(s): S, h: HeaderMap, Query(q): Q, Json(g): Json<NewGroup>) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    let id = g.id.unwrap_or_else(|| Uuid::new_v4().to_string());
    s.desk
        .change_layout_by_person(|l| l.create(&id, &g.name, &g.items, g.before.as_deref()))
        .await
        .map(Json)
        .into_response()
}

#[derive(Deserialize)]
struct GroupPatch {
    name: Option<String>,
    collapsed: Option<bool>,
}

async fn update_group(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<String>,
    Json(p): Json<GroupPatch>,
) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    s.desk
        .change_layout(|l| l.edit(&id, p.name.as_deref(), p.collapsed))
        .await
        .map(Json)
        .into_response()
}

async fn delete_group(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<String>) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    // Its boss is taken off first, so the group is no one's when it goes.
    if let Err(why) = s.desk.release_group(&id).await {
        return DeskError::Conflict(why).into_response();
    }
    s.desk
        .change_layout(|l| l.delete(&id))
        .await
        .map(Json)
        .into_response()
}

#[derive(Deserialize, Default)]
struct Before {
    #[serde(default)]
    before: Option<String>,
}

async fn move_group(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<String>,
    body: Option<Json<Before>>,
) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    let before = body.map(|Json(b)| b.before).unwrap_or_default();
    s.desk
        .change_layout(|l| l.move_group(&id, before.as_deref()))
        .await
        .map(Json)
        .into_response()
}

async fn put_member(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path((id, item)): Path<(String, String)>,
    body: Option<Json<Before>>,
) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    let before = body.map(|Json(b)| b.before).unwrap_or_default();
    s.desk
        .change_layout_by_person(|l| l.put(&item, &id, before.as_deref()))
        .await
        .map(Json)
        .into_response()
}

async fn remove_member(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path((id, item)): Path<(String, String)>,
) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    s.desk
        .change_layout_by_person(|l| match l.group_of(&item) {
            Some(g) if g.id == id => l.remove(&item),
            _ => Err(DeskError::NotFound),
        })
        .await
        .map(Json)
        .into_response()
}

#[derive(Deserialize)]
struct Order {
    items: Vec<String>,
}

/// Ungrouped's order as Desk shows it (`Layout::order_ungrouped`): the
/// route for putting an item in Ungrouped or taking it out of a group,
/// since only Desk knows what shows there unlisted.
async fn order_ungrouped(State(s): S, h: HeaderMap, Query(q): Q, Json(o): Json<Order>) -> Response {
    guarded!(s, h, q);
    granted_layout!(s);
    s.desk
        .change_layout_by_person(|l| l.order_ungrouped(&o.items))
        .await
        .map(Json)
        .into_response()
}

#[derive(Deserialize)]
struct NameBody {
    name: Option<String>,
}

async fn name_session(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(b): Json<NameBody>,
) -> Response {
    guarded!(s, h, q);
    s.desk.name_session(id, b.name).map(Json).into_response()
}

async fn rooms(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    Json(s.desk.rooms()).into_response()
}

async fn create_room(State(s): S, h: HeaderMap, Query(q): Q, Json(new): Json<NewRoom>) -> Response {
    guarded!(s, h, q);
    let asks = s.desk.room_asks(
        None,
        Some(new.group.as_deref()),
        &new.members,
        &new.share_with,
    );
    room_saved(s.desk.create_room(new).await, asks)
}

/// A room saved, or why not: a room of a group with a boss whose
/// conversation would go to a hub the person hasn't agreed to is a `409`
/// naming those hubs, for Desk to ask about once.
fn room_saved(saved: Result<crate::rooms::Room, DeskError>, asks: Vec<String>) -> Response {
    match saved {
        Err(DeskError::Conflict(why)) if !asks.is_empty() => (
            StatusCode::CONFLICT,
            Json(json!({ "error": why, "hubs": asks })),
        )
            .into_response(),
        other => other.map(Json).into_response(),
    }
}

async fn update_room(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(p): Json<RoomPatch>,
) -> Response {
    guarded!(s, h, q);
    let asks = match &p.members {
        Some(members) => s.desk.room_asks(
            Some(id),
            p.group.as_ref().map(|g| g.as_deref()),
            members,
            &p.share_with,
        ),
        None => Vec::new(),
    };
    room_saved(s.desk.update_room(id, p).await, asks)
}

async fn delete_room(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .delete_room(id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimelineQuery {
    token: Option<String>,
    thread: Option<Uuid>,
    before: Option<Bound>,
    after: Option<Bound>,
    around: Option<Uuid>,
    limit: Option<i64>,
}

async fn room_messages(
    State(s): S,
    h: HeaderMap,
    Query(t): Query<TimelineQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    let q = TokenQuery { token: t.token };
    guarded!(s, h, q);
    let page = match Page::of(t.thread, t.before, t.after, t.around, t.limit) {
        Ok(page) => page,
        Err(why) => return DeskError::Invalid(why).into_response(),
    };
    s.desk
        .room_messages(id, page)
        .await
        .map(Json)
        .into_response()
}

async fn room_message(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path((id, message)): Path<(Uuid, Uuid)>,
) -> Response {
    guarded!(s, h, q);
    s.desk
        .room_message(id, message)
        .await
        .map(Json)
        .into_response()
}

async fn copy_message(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path((id, message)): Path<(Uuid, Uuid)>,
) -> Response {
    guarded!(s, h, q);
    s.desk
        .copy_to_room(id, message)
        .await
        .map(|posted| {
            let status = match posted.created {
                true => StatusCode::CREATED,
                false => StatusCode::OK,
            };
            (status, Json(posted.message))
        })
        .into_response()
}

async fn post_message(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(m): Json<NewMessage>,
) -> Response {
    guarded!(s, h, q);
    s.desk
        .post(id, m)
        .await
        .map(|posted| {
            let status = match posted.created {
                true => StatusCode::CREATED,
                false => StatusCode::OK,
            };
            (status, Json(posted.message))
        })
        .into_response()
}

async fn search(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    filters: Result<Query<SearchFilters>, QueryRejection>,
) -> Response {
    guarded!(s, h, q);
    let Query(filters) = match filters {
        Ok(filters) => filters,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    s.desk.search(&filters).await.map(Json).into_response()
}

/// A search of what Desk remembers (`?q=&group=&session=&kind=`).
#[derive(Debug, serde::Deserialize)]
struct MemoryParams {
    q: String,
    /// A group's id, or `ungrouped`.
    group: Option<String>,
    session: Option<Uuid>,
    /// `decisions`, `todos`, `facts`, `exchanges` or `all`.
    kind: Option<String>,
    limit: Option<i64>,
}

/// The person's keyword search of what Desk remembers of its sessions.
async fn memory_search(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    p: Result<Query<MemoryParams>, QueryRejection>,
) -> Response {
    guarded!(s, h, q);
    let Query(p) = match p {
        Ok(p) => p,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    let run = async {
        use crate::memory::passage::PassageKind;
        let kinds = match p.kind.as_deref().unwrap_or("all") {
            "all" => None,
            "exchanges" => Some(PassageKind::EXCHANGES.to_vec()),
            "decisions" => Some(vec![PassageKind::Decision]),
            "todos" => Some(vec![PassageKind::Todo]),
            "facts" => Some(vec![PassageKind::Fact]),
            _ => {
                return Err(DeskError::Invalid(
                    "kind is decisions, todos, facts, exchanges or all".into(),
                ))
            }
        };
        let found = s
            .desk
            .memory_search(&crate::memory_store::MemoryQuery {
                q: p.q,
                group: p
                    .group
                    .map(|g| Some(g).filter(|g| g != crate::service::UNGROUPED)),
                session: p.session,
                kinds,
                limit: p.limit.unwrap_or(20),
            })
            .await?;
        Ok(found)
    };
    run.await.map(Json).into_response()
}

/// What Desk remembers of one session.
async fn session_memory(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk.session_memory(id).await.map(Json).into_response()
}

/// Forgets what Desk remembers of one session, whether or not Desk still
/// has it.
async fn forget_memory(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    match s.desk.forget_memory(id).await {
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Ok(Some(notice)) => Json(serde_json::json!({ "notice": notice })).into_response(),
        Err(e) => e.into_response(),
    }
}

/// The session's own Remember switch: `{"on": false}`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemorySwitch {
    on: bool,
}

/// Turns one session's remembering on or off.
async fn switch_memory(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    body: Result<Json<MemorySwitch>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let Json(switch) = match body {
        Ok(b) => b,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    match s.desk.set_session_memory(id, switch.on).await {
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Ok(Some(notice)) => Json(serde_json::json!({ "notice": notice })).into_response(),
        Err(e) => e.into_response(),
    }
}

/// The person's memory settings, the install's limits, and what is kept.
async fn memory_settings(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    s.desk.memory_settings().await.map(Json).into_response()
}

/// Pauses or resumes remembering: `{"paused": true}`.
async fn change_memory_settings(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    body: Result<Json<crate::service::MemorySettingsChange>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let Json(change) = match body {
        Ok(b) => b,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    // What the install set is the hub holder's alone to change.
    if change.chooses() {
        if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
            return (status, Json(json!({ "error": "Only the person whose Desk this is can change what it remembers." }))).into_response();
        }
    }
    s.desk
        .change_memory_settings(&change)
        .await
        .map(Json)
        .into_response()
}

#[derive(Deserialize)]
struct RetainQuery {
    days: u32,
    token: Option<String>,
}

/// What keeping conversations `days` would remove at the next sweep, for
/// Desk to confirm a shrink against.
async fn retain_preview(State(s): S, h: HeaderMap, Query(q): Query<RetainQuery>) -> Response {
    if let Err(r) = guard(
        &*s.auth,
        &h,
        &TokenQuery {
            token: q.token.clone(),
        },
    )
    .await
    {
        return r;
    }
    s.desk
        .retain_preview(q.days)
        .await
        .map(Json)
        .into_response()
}

/// Changes one group's memory switches: `{"derive": true}`, `{"harvest":
/// false}`, `{"handoffAsk": false}`.
async fn change_group_memory(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<String>,
    body: Result<Json<crate::service::GroupMemoryChange>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let Json(change) = match body {
        Ok(b) => b,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    s.desk
        .change_group_memory(&id, &change)
        .await
        .map(Json)
        .into_response()
}

/// Reads one session's new exchanges for decisions, facts and to-dos now,
/// as its memory panel opens.
async fn derive_memory(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    s.desk
        .derive_now(id)
        .await
        .map(|()| StatusCode::ACCEPTED)
        .into_response()
}

/// The person confirms, corrects or drops a note Desk keeps:
/// `{"action": "confirm"}`, `{"action": "correct", "text": "…"}` or
/// `{"action": "drop"}`. The note as it now stands; nothing once dropped.
async fn change_memory_item(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    body: Result<Json<crate::service::ItemChange>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let Json(change) = match body {
        Ok(b) => b,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    match s.desk.change_memory_item(id, &change).await {
        Ok(Some(item)) => Json(serde_json::json!({ "item": item })).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e.into_response(),
    }
}

/// Starts Desk Memory's search index again from what Desk keeps: the
/// person's alone.
async fn rebuild_memory_index(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    s.desk
        .rebuild_memory_index()
        .await
        .map(|queued| Json(serde_json::json!({ "queued": queued })))
        .into_response()
}

/// How Desk Memory's search index stands.
async fn memory_index_status(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    s.desk.memory_index_status().await.map(Json).into_response()
}

/// What a handoff's preview asks: the engine, the account (`own`: the
/// CLI's own sign-in; absent, the engine's default), the place
/// (`same_folder` or `new_worktree`), and whether it hands back or gives
/// only the goal.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct HandoffParams {
    engine: Option<String>,
    account: Option<String>,
    place: Option<String>,
    #[serde(default)]
    back: bool,
    #[serde(default)]
    goal_only: bool,
    /// The machine it continues on, as Desk names it.
    machine: Option<String>,
    /// Have Desk note what it hasn't of the session first (a model call):
    /// the dialog's preview asks it with `derive=1`, a prefetch doesn't.
    derive: Option<String>,
}

impl HandoffParams {
    fn ask(self) -> Result<crate::handoff::Ask, DeskError> {
        let engine = match self.engine.as_deref() {
            None | Some("") => None,
            Some(e) => Some(
                crate::engine::Engine::parse(e)
                    .map_err(|_| DeskError::Invalid(format!("there's no engine called {e:?}")))?,
            ),
        };
        let account = match self.account.as_deref() {
            None | Some("") => None,
            Some("own") => Some(None),
            Some(a) => Some(Some(a.parse::<Uuid>().map_err(|_| {
                DeskError::Invalid("account is an account's id, or own".into())
            })?)),
        };
        let place = match self.place.as_deref() {
            None | Some("same_folder") => crate::handoff::Place::SameFolder,
            Some("new_worktree") => crate::handoff::Place::NewWorktree,
            Some(_) => {
                return Err(DeskError::Invalid(
                    "place is same_folder or new_worktree".into(),
                ))
            }
        };
        Ok(crate::handoff::Ask {
            engine,
            account,
            place,
            back: self.back,
            goal_only: self.goal_only,
            machine: self.machine.filter(|m| !m.is_empty()),
            ..Default::default()
        })
    }
}

/// What continuing a session in another engine would give it: the brief,
/// what it holds and leaves out, its size, and who receives it.
async fn handoff_preview(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    p: Result<Query<HandoffParams>, QueryRejection>,
) -> Response {
    guarded!(s, h, q);
    let (ask, derive) =
        match p
            .map_err(|e| DeskError::Invalid(e.body_text()))
            .and_then(|Query(p)| {
                let derive = matches!(p.derive.as_deref(), Some("1" | "true" | "yes"));
                p.ask().map(|a| (a, derive))
            }) {
            Ok(asked) => asked,
            Err(e) => return e.into_response(),
        };
    s.desk
        .handoff_preview(id, &ask, derive)
        .await
        .map(Json)
        .into_response()
}

/// `refused`, with what the person can do where an app doesn't ask them
/// whether to go ahead all the same.
pub(crate) fn or_update(refused: DeskError) -> DeskError {
    match refused {
        DeskError::AtLimit(why) => DeskError::AtLimit(format!(
            "{why}. If you aren't asked here whether to go ahead, update Desk"
        )),
        refused => refused,
    }
}

/// Continues a session in another engine, or hands its work back.
async fn handoff(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    body: Result<Json<crate::handoff::Ask>, JsonRejection>,
) -> Response {
    // One on a machine is asked for its own sign-in there: no yes to it here.
    let said_yes = (body.as_ref()).is_ok_and(|b| b.may_cost && b.machine.is_none());
    let only_yes = match yes_guard(&*s.auth, &h, &q, said_yes).await {
        Ok(only_yes) => only_yes,
        Err(r) => return r,
    };
    let Json(ask) = match body {
        Ok(b) => b,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    if only_yes {
        match s.desk.handoff_warned(id, &ask).await {
            Ok(true) => {}
            Ok(false) => return nothing_held().into_response(),
            Err(e) => return e.into_response(),
        }
    }
    match ask.machine {
        // Desk starts it there, as the brief kept here says.
        Some(_) => s
            .desk
            .handoff_to_machine(id, &ask, By::you())
            .await
            .map(Json)
            .into_response(),
        None => s
            .desk
            .handoff(id, &ask, By::you())
            .await
            .map_err(or_update)
            .map(Json)
            .into_response(),
    }
}

/// Whether the session Desk started on a machine for a handoff started.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HandoffStarted {
    session: Uuid,
    started: bool,
}

/// Desk says whether the session it started on a machine for `id`'s
/// handoff started: the work is handed on to it, or what was kept goes.
async fn handoff_started(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    body: Result<Json<HandoffStarted>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let Json(b) = match body {
        Ok(b) => b,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    s.desk
        .handoff_started(id, b.session, b.started)
        .await
        .map(|notes| Json(serde_json::json!({ "notes": notes })))
        .into_response()
}

/// What continuing a machine's session on this computer would give.
async fn machine_handoff_preview(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path((machine, id)): Path<(String, Uuid)>,
    p: Result<Query<HandoffParams>, QueryRejection>,
) -> Response {
    guarded!(s, h, q);
    let ask = match p
        .map_err(|e| DeskError::Invalid(e.body_text()))
        .and_then(|Query(p)| p.ask())
    {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    s.desk
        .machine_handoff_preview(&machine, id, &ask)
        .await
        .map(Json)
        .into_response()
}

/// Continues a machine's session on this computer.
async fn machine_handoff(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path((machine, id)): Path<(String, Uuid)>,
    body: Result<Json<crate::handoff::Ask>, JsonRejection>,
) -> Response {
    let said_yes = body.as_ref().is_ok_and(|b| b.may_cost);
    let only_yes = match yes_guard(&*s.auth, &h, &q, said_yes).await {
        Ok(only_yes) => only_yes,
        Err(r) => return r,
    };
    let Json(ask) = match body {
        Ok(b) => b,
        Err(e) => return DeskError::Invalid(e.body_text()).into_response(),
    };
    if only_yes && !s.desk.machine_handoff_warned(&ask).await {
        return nothing_held().into_response();
    }
    s.desk
        .handoff_from_machine(&machine, id, &ask, By::you())
        .await
        .map_err(or_update)
        .map(Json)
        .into_response()
}

/// A session's place in its work: where it came from and went.
async fn session_lineage(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    guarded!(s, h, q);
    Json(s.desk.session_lineage(id).await).into_response()
}

/// How many messages of a session's conversation a page holds, unless
/// asked, and at most.
const MESSAGES_LISTED: usize = 50;
const MESSAGES_MOST: usize = 100;

#[derive(Debug, Deserialize)]
struct MessagesParams {
    before: Option<String>,
    limit: Option<usize>,
}

async fn session_conversation(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Query(p): Query<MessagesParams>,
    Path(id): Path<Uuid>,
) -> Response {
    guarded!(s, h, q);
    let limit = p.limit.unwrap_or(MESSAGES_LISTED).clamp(1, MESSAGES_MOST);
    s.desk
        .session_messages(id, p.before, limit)
        .await
        .map(Json)
        .into_response()
}

/// The sessions' and rooms' routes and the events socket alone.
pub fn sessions_router(desk: Desk, auth: Arc<dyn Authorize>) -> Router {
    Router::new()
        .route("/api/desk/sessions", get(list).post(create))
        .route("/api/desk/engines", get(engines))
        .route("/api/desk/features", get(features))
        .route("/api/desk/engines/read", post(engines_read))
        .route("/api/desk/engines/sign-ins", post(start_engine_sign_in))
        .route(
            "/api/desk/engines/sign-ins/{id}",
            get(engine_sign_in).delete(cancel_engine_sign_in),
        )
        .route(
            "/api/desk/engines/sign-ins/{id}/token",
            post(engine_sign_in_token),
        )
        .route("/api/desk/accounts", get(accounts).post(add_account))
        .route(
            "/api/desk/accounts/{id}",
            patch(update_account).delete(remove_account),
        )
        .route("/api/desk/accounts/{id}/hand-over", post(hand_over_account))
        .route("/api/desk/accounts/{id}/sign-in", post(sign_in_again))
        .route("/api/desk/accounts/sign-ins/{id}/code", post(sign_in_code))
        .route(
            "/api/desk/accounts/sign-ins/{id}/direct",
            get(sign_in_direct),
        )
        .route("/api/desk/accounts/switch-all", post(switch_all))
        .route("/api/desk/accounts/check", post(check_anyway))
        .route(
            "/api/desk/accounts/own-sign-in",
            axum::routing::put(own_sign_in),
        )
        .route(
            "/api/desk/accounts/standing",
            axum::routing::put(learn_standing),
        )
        .route("/api/desk/accounts/needs/{id}/put-off", post(put_off_need))
        .route(
            "/api/desk/accounts/auto-switch",
            axum::routing::put(auto_switch),
        )
        .route(
            "/api/desk/accounts/problems/{id}/dismiss",
            post(dismiss_problem),
        )
        .route(
            "/api/desk/accounts/sign-ins/{id}",
            axum::routing::delete(cancel_sign_in),
        )
        .route("/api/desk/sessions/{id}/account", post(switch_account))
        .route("/api/desk/spend", get(spend))
        .route("/api/desk/ledger", get(ledger))
        .route("/api/desk/memory/search", get(memory_search))
        .route("/api/desk/memory/index", get(memory_index_status))
        .route("/api/desk/memory/index/rebuild", post(rebuild_memory_index))
        .route(
            "/api/desk/sessions/{id}/memory",
            get(session_memory)
                .delete(forget_memory)
                .patch(switch_memory),
        )
        .route("/api/desk/sessions/{id}/memory/derive", post(derive_memory))
        .route(
            "/api/desk/sessions/{id}/handoff",
            get(handoff_preview).post(handoff),
        )
        .route(
            "/api/desk/sessions/{id}/handoff/started",
            post(handoff_started),
        )
        .route(
            "/api/desk/machines/{machine}/sessions/{id}/handoff",
            get(machine_handoff_preview).post(machine_handoff),
        )
        .route("/api/desk/sessions/{id}/lineage", get(session_lineage))
        .route(
            "/api/desk/sessions/{id}/conversation",
            get(session_conversation),
        )
        .route("/api/desk/memory/items/{id}", patch(change_memory_item))
        .route(
            "/api/desk/memory/settings",
            get(memory_settings).patch(change_memory_settings),
        )
        .route("/api/desk/memory/retain-preview", get(retain_preview))
        .route("/api/desk/memory/groups/{id}", patch(change_group_memory))
        .route("/api/desk/budgets", get(budgets).post(put_budget))
        .route(
            "/api/desk/budgets/{id}",
            patch(patch_budget).delete(delete_budget),
        )
        .route("/api/desk/breaker/rules", axum::routing::put(breaker_rules))
        .route("/api/desk/breaker/plan", axum::routing::put(breaker_plan))
        .route("/api/desk/breakers/continue", post(breaker_continue))
        .route("/api/desk/breakers/keep", post(breaker_keep))
        .route("/api/desk/sessions/{id}", patch(update).delete(forget))
        .route("/api/desk/sessions/closed", get(closed))
        .route("/api/desk/sessions/hidden", get(hidden))
        .route(
            "/api/desk/sessions/hidden/{engine}/{cli}",
            axum::routing::delete(unhide),
        )
        .route("/api/desk/sessions/clear", post(clear))
        .route("/api/desk/sessions/{id}/remove", post(remove))
        .route("/api/desk/sessions/{id}/end", post(end))
        .route("/api/desk/sessions/{id}/closing", get(closing))
        .route("/api/desk/sessions/{id}/stop", post(stop))
        .route("/api/desk/sessions/{id}/interrupt", post(interrupt))
        .route("/api/desk/sessions/{id}/asked/allow", post(allow_asked))
        .route("/api/desk/sessions/{id}/asked/dismiss", post(dismiss_asked))
        .route("/api/desk/sessions/{id}/resume", post(resume))
        .route("/api/desk/sessions/{id}/restart", post(restart))
        .route(
            "/api/desk/terminal/colors",
            // 20 colours: a few hundred bytes.
            axum::routing::put(terminal_colors).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route("/api/desk/sessions/{id}/approvals/{approval}", post(decide))
        .route("/api/desk/sessions/{id}/pty", get(pty))
        .route(
            "/api/desk/sessions/{id}/name",
            axum::routing::put(name_session),
        )
        .route("/api/desk/folders", get(folders).post(make_folder))
        .route("/api/desk/layout", get(layout).put(replace_layout))
        .route("/api/desk/layout/import", post(import_layout))
        .route("/api/desk/groups", get(layout).post(create_group))
        .route(
            "/api/desk/groups/{id}",
            patch(update_group).delete(delete_group),
        )
        .route("/api/desk/groups/{id}/move", post(move_group))
        .route(
            "/api/desk/groups/ungrouped/order",
            axum::routing::put(order_ungrouped),
        )
        .route(
            "/api/desk/groups/{id}/items/{*item}",
            axum::routing::put(put_member).delete(remove_member),
        )
        .route("/api/desk/terminals", get(terminals).post(create_terminal))
        .route(
            "/api/desk/terminals/{id}",
            patch(update_terminal).delete(close_terminal),
        )
        .route("/api/desk/terminals/{id}/reopen", post(reopen_terminal))
        .route("/api/desk/terminals/{id}/programs", get(terminal_programs))
        .route("/api/desk/terminals/{id}/pty", get(terminal_pty))
        .route("/api/desk/restore", post(restore))
        .route("/api/desk/restore/dismiss", post(dismiss_restore))
        .route("/api/desk/events", get(events))
        .route("/api/desk/rooms", get(rooms).post(create_room))
        .route("/api/desk/rooms/search", get(search))
        .route(
            "/api/desk/rooms/{id}",
            patch(update_room).delete(delete_room),
        )
        .route(
            "/api/desk/rooms/{id}/messages",
            get(room_messages).post(post_message),
        )
        .route("/api/desk/rooms/{id}/messages/{message}", get(room_message))
        .route(
            "/api/desk/rooms/{id}/messages/{message}/copy",
            post(copy_message),
        )
        .with_state(Arc::new(ApiState {
            desk: desk.clone(),
            auth: Arc::clone(&auth),
            handed: Default::default(),
        }))
        .merge(crate::line_api::api_routes(desk.clone(), Arc::clone(&auth)))
        .merge(crate::charge_api::api_routes(
            desk.clone(),
            Arc::clone(&auth),
        ))
        .merge(crate::plan_api::api_routes(desk.clone(), Arc::clone(&auth)))
        .merge(crate::assignment_api::api_routes(
            desk.clone(),
            Arc::clone(&auth),
        ))
        .merge(crate::move_api::api_routes(desk.clone(), Arc::clone(&auth)))
        .merge(crate::board_api::api_routes(
            desk.clone(),
            Arc::clone(&auth),
        ))
        .merge(crate::repos_api::api_routes(
            desk.clone(),
            Arc::clone(&auth),
        ))
        .merge(crate::run::api::api_routes(desk.clone(), Arc::clone(&auth)))
        .merge(crate::grant_api::api_routes(desk, auth))
}

pub fn router(
    desk: Desk,
    auth: Arc<dyn Authorize>,
    realtime: Arc<Realtime>,
    speech: Arc<dyn Speech>,
    accounts: Arc<dyn Accounts>,
    crew: Arc<dyn crate::crew::Crew>,
) -> Router {
    desk.read_replies_with(&crew);
    sessions_router(desk.clone(), Arc::clone(&auth))
        .merge(crate::state::router(desk.clone(), Arc::clone(&auth)))
        .merge(crate::computer::api::computer_router(
            desk.clone(),
            Arc::clone(&auth),
        ))
        .merge(crate::knows_api::knows_router(
            desk.clone(),
            Arc::clone(&auth),
        ))
        .merge(crate::phone_api::phone_router(
            desk.clone(),
            Arc::clone(&auth),
        ))
        .merge(crate::crew_api::crew_router(
            desk.clone(),
            Arc::clone(&auth),
            crew,
        ))
        .merge(crate::voices::router(
            desk.clone(),
            Arc::clone(&auth),
            Arc::clone(&speech),
        ))
        .merge(voice_router(Arc::clone(&auth), realtime, speech))
        .merge(providers_router(auth, accounts))
}

struct ProvidersApi {
    auth: Arc<dyn Authorize>,
    accounts: Arc<dyn Accounts>,
}

type P = State<Arc<ProvidersApi>>;

impl IntoResponse for AccountError {
    fn into_response(self) -> Response {
        if let AccountError::Refused(said) = &self {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": said, "code": providers::KEY_REFUSED })),
            )
                .into_response();
        }
        let status = match &self {
            AccountError::Invalid(_) | AccountError::Refused(_) => StatusCode::BAD_REQUEST,
            AccountError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            AccountError::Internal(e) => {
                tracing::error!(error = %e, "desk provider credentials failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        (status, Json(json!({ "error": self.to_string() }))).into_response()
    }
}

fn unknown_provider(id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": format!("no provider named {id:?}") })),
    )
        .into_response()
}

async fn list_providers(State(s): P, h: HeaderMap, Query(q): Q) -> Response {
    guarded!(s, h, q);
    Json(Catalog::of(&*s.accounts).await).into_response()
}

/// Saves the credentials a provider's fields hold where the hub reads them,
/// and answers the provider as it now stands. What was typed is never logged
/// or echoed.
async fn connect_provider(
    State(s): P,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<String>,
    body: Result<Json<ConnectBody>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let Some(spec) = providers::spec(&id) else {
        return unknown_provider(&id);
    };
    let fields = body
        .map_err(|_| AccountError::Invalid("the body is {\"fields\": {name: value}}".into()))
        .and_then(|Json(b)| providers::checked(spec, b.fields));
    let fields = match fields {
        Ok(fields) => fields,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = s.accounts.connect(spec, &fields).await {
        return e.into_response();
    }
    tracing::info!(provider = spec.id, "desk provider connected");
    Json(Entry::of(spec, &*s.accounts).await).into_response()
}

/// Removes a provider's credentials (a plan's login included).
async fn disconnect_provider(
    State(s): P,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<String>,
) -> Response {
    guarded!(s, h, q);
    let Some(spec) = providers::spec(&id) else {
        return unknown_provider(&id);
    };
    if let Err(e) = s.accounts.disconnect(spec).await {
        return e.into_response();
    }
    tracing::info!(provider = spec.id, "desk provider disconnected");
    Json(Entry::of(spec, &*s.accounts).await).into_response()
}

pub(crate) fn providers_router(auth: Arc<dyn Authorize>, accounts: Arc<dyn Accounts>) -> Router {
    Router::new()
        .route("/api/desk/providers", get(list_providers))
        .route(
            "/api/desk/providers/{id}",
            axum::routing::delete(disconnect_provider),
        )
        .route("/api/desk/providers/{id}/connect", post(connect_provider))
        .with_state(Arc::new(ProvidersApi { auth, accounts }))
}

struct VoiceApi {
    auth: Arc<dyn Authorize>,
    realtime: Arc<Realtime>,
    speech: Arc<dyn Speech>,
}

#[derive(Deserialize)]
struct SessionBody {
    engine: Engine,
}

/// A short-lived way into a cloud voice session for the Desk app; the
/// provider key never leaves the vault.
async fn voice_session(
    State(s): State<Arc<VoiceApi>>,
    h: HeaderMap,
    Query(q): Q,
    Json(b): Json<SessionBody>,
) -> Response {
    guarded!(s, h, q);
    // Gemini is spoken to with a token of its own, which a phone would still
    // hold once removed: its voice goes through the hub.
    if s.auth.phone().is_some() && b.engine != Engine::GptLive {
        return PhoneRefused::NotAllowed.into_response();
    }
    let host = h
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let phone = s.auth.phone().map(Phone::id);
    match s.realtime.grant(b.engine, host, phone).await {
        Ok(grant) => Json(grant).into_response(),
        Err(e) => {
            let status = match e {
                RealtimeError::NoKey(_) => StatusCode::SERVICE_UNAVAILABLE,
                RealtimeError::Upstream(_) => StatusCode::BAD_GATEWAY,
            };
            (status, Json(json!({ "error": e.to_string() }))).into_response()
        }
    }
}

#[derive(Deserialize)]
struct RelayQuery {
    ticket: String,
}

/// The GPT-Live relay; the single-use ticket from `voice_session` is the
/// credential. A phone's ends with it.
async fn voice_relay(
    State(s): State<Arc<VoiceApi>>,
    Query(r): Query<RelayQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let phone = s.auth.phone().cloned();
    let id = phone.as_ref().map(Phone::id);
    if !s.realtime.redeem(&r.ticket, id) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let call = id.map(|id| s.realtime.call(id));
    if matches!(call, Some(None)) {
        let body = json!({ "error": "This phone has its most calls open already." });
        return (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
    }
    let realtime = Arc::clone(&s.realtime);
    bounded(ws, phone.as_ref()).on_upgrade(move |socket| async move {
        let _call = call;
        tokio::select! {
            () = realtime.relay(socket) => {}
            () = gone(phone.as_ref()) => {}
        }
    })
}

impl IntoResponse for SpeakError {
    fn into_response(self) -> Response {
        if let SpeakError::Refused(said) = &self {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": said, "code": providers::KEY_REFUSED })),
            )
                .into_response();
        }
        let status = match &self {
            SpeakError::Invalid(_) | SpeakError::NothingToSay | SpeakError::Refused(_) => {
                StatusCode::BAD_REQUEST
            }
            SpeakError::NoKey(_) => StatusCode::SERVICE_UNAVAILABLE,
            SpeakError::Upstream { said, .. } => {
                tracing::warn!(error = %said, "desk speech synthesis failed");
                StatusCode::BAD_GATEWAY
            }
        };
        (status, Json(json!({ "error": self.to_string() }))).into_response()
    }
}

/// Speaks `text` with a vault key; answers the audio itself.
async fn voice_speak(
    State(s): State<Arc<VoiceApi>>,
    h: HeaderMap,
    Query(q): Q,
    body: Result<Json<Speak>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let speak = body
        .map_err(|e| SpeakError::Invalid(e.body_text()))
        .and_then(|Json(speak)| speak.validated());
    let speak = match speak {
        Ok(speak) => speak,
        Err(e) => return e.into_response(),
    };
    match s.speech.speak(&speak).await {
        Ok(audio) => ([(header::CONTENT_TYPE, audio.media_type)], audio.bytes).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
struct KeyBody {
    key: String,
}

/// Tries a voice key and keeps it, or says why not. The key is never logged
/// or echoed.
async fn save_voice_key(
    State(s): State<Arc<VoiceApi>>,
    h: HeaderMap,
    Query(q): Q,
    Path(name): Path<String>,
    body: Result<Json<KeyBody>, JsonRejection>,
) -> Response {
    guarded!(s, h, q);
    let Some(key) = crate::speech::VoiceKey::parse(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("Desk keeps no voice key named {name:?}") })),
        )
            .into_response();
    };
    let Ok(Json(body)) = body else {
        return SpeakError::Invalid("the body is {\"key\": \"…\"}".into()).into_response();
    };
    let value = body.key.trim();
    if value.is_empty() {
        return SpeakError::Invalid(format!("paste the {} key first", key.label())).into_response();
    }
    match s.speech.save_key(key, value).await {
        Ok(()) => {
            tracing::info!(provider = key.name(), "desk voice key saved");
            Json(json!({ "saved": true })).into_response()
        }
        Err(e) => e.into_response(),
    }
}

pub(crate) fn voice_router(
    auth: Arc<dyn Authorize>,
    realtime: Arc<Realtime>,
    speech: Arc<dyn Speech>,
) -> Router {
    Router::new()
        .route("/api/desk/voice/session", post(voice_session))
        .route("/api/desk/voice/relay", get(voice_relay))
        .route("/api/desk/voice/speak", post(voice_speak))
        .route("/api/desk/voice/keys/{provider}", post(save_voice_key))
        .with_state(Arc::new(VoiceApi {
            auth,
            realtime,
            speech,
        }))
}

/// The event a Devin hook says it posts for, should its payload not: an
/// event's name only (at most 64 letters and digits), else none.
fn devin_event(h: &HeaderMap) -> Option<&str> {
    h.get(crate::devin::EVENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|e| !e.is_empty() && e.len() <= 64 && e.chars().all(|c| c.is_ascii_alphanumeric()))
}

async fn hook(
    State(desk): State<Desk>,
    Path((id, token)): Path<(Uuid, String)>,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    match desk.hook_of(id, &token, &body, devin_event(&h)).await {
        Some(answer) => Json(answer).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn terminal_hook(
    State(desk): State<Desk>,
    Path((terminal, token)): Path<(Uuid, String)>,
    body: Bytes,
) -> Response {
    match desk.terminal_hook(terminal, &token, &body).await {
        Some(answer) => Json(answer).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A `gh` command a session's shell is about to run ([`crate::gh_shim`]),
/// as its body: answered with why Desk refuses it, or nothing.
async fn gh_asked(
    State(desk): State<Desk>,
    Path((id, token)): Path<(Uuid, String)>,
    body: String,
) -> Response {
    match desk.gh_asked(id, &token, &body).await {
        Some(why) => why.unwrap_or_default().into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Served on its own loopback listener; the per-session token in the URL is
/// the credential.
pub(crate) fn hook_router(desk: Desk) -> Router {
    Router::new()
        .route("/hook/{id}/{token}", post(hook))
        .route("/hook/terminal/{terminal}/{token}", post(terminal_hook))
        .route("/gh/{id}/{token}", post(gh_asked))
        .merge(crate::line_api::hook_routes())
        .with_state(desk)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use futures::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use tokio_tungstenite::tungstenite::Message as Ws;
    use workforce_postgres::test_support::with_test_pool;

    use crate::service::NewTerminal;
    use crate::store::{build_pool, DeskStore};
    use crate::testing::{allow_all, options};

    /// A phone isn't asked whether to go ahead, so it is told where that is
    /// done; an app on the computer, to update.
    #[test]
    fn a_start_refused_on_a_held_login_says_what_to_do_where_it_was_asked() {
        use crate::DeskError;
        let held = || DeskError::AtLimit("Next is held. Nothing was started".into());
        let on_phone = super::or_at_desk(held()).to_string();
        assert!(on_phone.contains("Nothing was started. "), "{on_phone}");
        assert!(on_phone.contains("in Desk on your computer"), "{on_phone}");
        assert!(super::or_update(held())
            .to_string()
            .ends_with("update Desk"));
        // Any other refusal is as it was.
        for said in [super::or_at_desk, super::or_update] {
            assert!(matches!(said(DeskError::NotFound), DeskError::NotFound));
        }
    }

    /// Going around a taken worktree is Desk's word, never a caller's.
    #[test]
    fn a_start_cant_ask_to_go_around_a_taken_worktree() {
        let start: super::Start = serde_json::from_value(json!({
            "engine": "claude", "name": "des-1", "cwd": "/x", "worktree": "des-1",
            "worktreeBeside": true, "worktree_beside": true, "boss": "local:desk",
        }))
        .unwrap();
        assert!(!start.new.worktree_beside);
    }

    #[test]
    fn a_devin_hooks_event_header_is_taken_only_as_an_events_name() {
        let name =
            || axum::http::HeaderName::from_bytes(crate::devin::EVENT_HEADER.as_bytes()).unwrap();
        let said = |v: &str| {
            let mut h = axum::http::HeaderMap::new();
            h.insert(name(), axum::http::HeaderValue::from_str(v).unwrap());
            super::devin_event(&h).map(str::to_string)
        };
        assert_eq!(said("PreToolUse").as_deref(), Some("PreToolUse"));
        assert_eq!(said(&"A".repeat(64)).as_deref(), Some(&*"A".repeat(64)));
        assert_eq!(said(&"A".repeat(65)), None, "too long");
        assert_eq!(said(""), None);
        assert_eq!(said("Pre ToolUse"), None);
        assert_eq!(said("Stop;rm"), None);
        assert_eq!(said("../Stop"), None);
        assert_eq!(said("Stop_1"), None);
        assert_eq!(super::devin_event(&axum::http::HeaderMap::new()), None);
        // Not text: none.
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            name(),
            axum::http::HeaderValue::from_bytes(b"St\xffop").unwrap(),
        );
        assert_eq!(super::devin_event(&h), None);
    }

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// The next text frame of `kind`, skipping output.
    async fn next_text(ws: &mut Client, kind: &str) -> Value {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("a frame in time")
                .unwrap()
                .unwrap();
            if let Ws::Text(t) = m {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == kind {
                    return v;
                }
            }
        }
    }

    /// Output until `needle` shows up.
    async fn output_until(ws: &mut Client, needle: &str) -> String {
        let mut seen = String::new();
        while !seen.contains(needle) {
            let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("output in time")
                .unwrap()
                .unwrap();
            if let Ws::Binary(b) = m {
                seen.push_str(&String::from_utf8_lossy(&b));
            }
        }
        seen
    }

    #[tokio::test]
    async fn a_grant_too_long_for_the_engine_says_so_by_its_code_with_the_most_it_gives() {
        use super::{DeskError, IntoResponse, StatusCode, GRANT_TOO_LONG};
        let res = DeskError::TooLong {
            most: 12,
            why: "this engine lets a grant last 1 to 12 hours, not 24".into(),
        }
        .into_response();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], GRANT_TOO_LONG);
        assert_eq!(body["mostHours"], 12);
        assert!(body["error"].as_str().unwrap().contains("1 to 12 hours"));
    }

    #[tokio::test]
    async fn a_start_whose_worktree_is_taken_says_so_by_its_code() {
        use super::{DeskError, IntoResponse, StatusCode};
        let holder = uuid::Uuid::new_v4();
        let res = DeskError::WorktreeTaken {
            why: "/dev/atlas/.worktrees/man-5 is in use".into(),
            holder: Some(holder),
        }
        .into_response();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], crate::worktree::TAKEN);
        assert_eq!(body["error"], "/dev/atlas/.worktrees/man-5 is in use");
        assert_eq!(body["holder"], holder.to_string());
        let held_by_nothing = DeskError::WorktreeTaken {
            why: "a folder is there".into(),
            holder: None,
        }
        .into_response();
        let bytes = axum::body::to_bytes(held_by_nothing.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["holder"].is_null());
    }

    #[tokio::test]
    async fn a_change_only_a_move_may_make_says_so_by_its_code() {
        use super::{DeskError, IntoResponse, StatusCode, CROSSES_BOSS};
        let res = DeskError::CrossesBoss.into_response();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], CROSSES_BOSS);
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("Move it with the Move dialog"));
        // Any other conflict has no code: read again and retry.
        let res =
            DeskError::Conflict("The layout changed since it was read: read it again.".into())
                .into_response();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body.get("code").is_none());
    }
    #[tokio::test]
    async fn two_viewers_one_types_the_other_mirrors_until_it_claims() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.env = BTreeMap::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("SHELL".into(), "/bin/sh".into()),
            ]);
            DeskStore::migrate(&pool).await.unwrap();
            let desk = crate::Desk::start(
                DeskStore::from_pool(pool),
                opts,
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let t = desk
                .create_terminal(NewTerminal {
                    id: None,
                    name: None,
                    cwd: dir.path().to_string_lossy().into_owned(),
                    env: BTreeMap::new(),
                })
                .await
                .unwrap();
            let app = super::sessions_router(desk.clone(), allow_all());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let url = format!("ws://{addr}/api/desk/terminals/{}/pty", t.id);

            let (mut first, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            let size = next_text(&mut first, "size").await;
            assert_eq!(
                (size["cols"].as_u64(), size["rows"].as_u64()),
                (Some(120), Some(40))
            );
            assert_eq!(next_text(&mut first, "role").await["active"], true);
            let (mut second, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            let role = next_text(&mut second, "role").await;
            assert_eq!(
                (role["active"].as_bool(), role["free"].as_bool()),
                (Some(false), Some(false))
            );

            // The mirror's keys and size go nowhere.
            second
                .send(Ws::Binary("echo from-mirror\n".into()))
                .await
                .unwrap();
            second
                .send(Ws::text(
                    json!({ "type": "resize", "cols": 50, "rows": 10 }).to_string(),
                ))
                .await
                .unwrap();
            first
                .send(Ws::text(
                    json!({ "type": "resize", "cols": 100, "rows": 30 }).to_string(),
                ))
                .await
                .unwrap();
            let size = next_text(&mut second, "size").await;
            assert_eq!(
                (size["cols"].as_u64(), size["rows"].as_u64()),
                (Some(100), Some(30))
            );
            first
                .send(Ws::Binary("echo from-first\n".into()))
                .await
                .unwrap();
            let seen = output_until(&mut second, "from-first\r\n").await;
            assert!(!seen.contains("from-mirror"));

            // Claiming makes it the one that types, at the size it asked for.
            second.send(Ws::text(r#"{"type":"claim"}"#)).await.unwrap();
            assert_eq!(next_text(&mut second, "role").await["active"], true);
            assert_eq!(next_text(&mut first, "role").await["active"], false);
            let size = next_text(&mut first, "size").await;
            assert_eq!(
                (size["cols"].as_u64(), size["rows"].as_u64()),
                (Some(50), Some(10))
            );
            second
                .send(Ws::Binary("echo now-second\n".into()))
                .await
                .unwrap();
            output_until(&mut first, "now-second\r\n").await;
            desk.close_terminal(t.id).unwrap();
        })
        .await;
    }

    async fn call(
        app: &axum::Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map_or_else(axum::body::Body::empty, |b| {
                axum::body::Body::from(b.to_string())
            }))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn an_accounts_sign_in_is_handed_over_to_the_admin_alone_and_never_kept() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            // A Claude Code that signs in by a "good" token.
            let cli = dir.path().join("claude");
            workforce_common::executable::write(
                &cli,
                "#!/bin/sh\ncase \"$1 $2\" in\n'--version ') echo '2.1.300 (Claude Code)' ;;\n\
                 'auth status') t=$(cat <&3 2>/dev/null); case \"$t\" in sk-ant-oat01-good*) echo '{\"loggedIn\":true,\"authMethod\":\"oauth_token\"}' ;; *) echo '{\"loggedIn\":false}' ;; esac ;;\nesac\n",
            )
            .unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let mut opts = options(dir.path());
            opts.programs.insert(crate::engine::Engine::Claude, cli);
            opts.account_keys = Some(std::sync::Arc::new(
                crate::engine_accounts::MemoryKeys::default(),
            ));
            let desk = crate::Desk::start(
                DeskStore::from_pool(pool),
                opts,
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let token = "sk-ant-oat01-good-0123456789abcdefghijklmnopqrstuvwxyz";
            let id = match desk
                .add_account(crate::engine_accounts::NewAccount {
                    engine: crate::engine::Engine::Claude,
                    name: "Work".into(),
                    token: Some(token.into()),
                    make_default: true,
                    remote: false,
                })
                .await
                .unwrap()
            {
                crate::service::Added::Account { account } => account.id,
                crate::service::Added::SignIn { .. } => unreachable!(),
            };
            let path = format!("/api/desk/accounts/{id}/hand-over");

            // Not the admin: refused.
            let denied = super::sessions_router(desk.clone(), crate::testing::deny_all());
            let (status, body) = call(&denied, "POST", &path, None).await;
            assert!(status == 401 || status == 403, "{status}");
            assert!(!body.to_string().contains("sk-ant"), "{body}");

            let app = super::sessions_router(desk.clone(), allow_all());
            // A token in the address (which logs keep) is never answered.
            let (status, body) = call(&app, "POST", &format!("{path}?token=x"), None).await;
            assert_eq!(status, 400, "{body}");
            assert!(!body.to_string().contains("sk-ant"), "{body}");
            // Only POST.
            let (status, _) = call(&app, "GET", &path, None).await;
            assert_eq!(status, 405);

            // The admin: the whole token, never kept on the way.
            use tower::ServiceExt;
            let res = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(&path)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status().as_u16(), 200);
            assert_eq!(res.headers()["cache-control"], "no-store");
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body, json!({"engine": "claude", "name": "Work", "isDefault": true, "token": token}));
            // The list still never says it.
            let (_, listed) = call(&app, "GET", "/api/desk/accounts", None).await;
            assert!(!listed.to_string().contains("sk-ant"), "{listed}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_check_runs_for_the_hubs_own_token_alone_judged_unless_said() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("home")).unwrap();
            let home = dir.path().join("home").canonicalize().unwrap();
            std::fs::create_dir_all(home.join("app")).unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let mut opts = options(dir.path());
            opts.env = BTreeMap::from([("HOME".into(), home.to_string_lossy().into_owned())]);
            let desk = crate::Desk::start(
                DeskStore::from_pool(pool),
                opts,
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            desk.boss_bounds_with(crate::charge::Bounds {
                home: home.clone(),
                // Not the /tmp the test's home is in: nothing of it is
                // scratch.
                scratch: vec![dir.path().join("scratch")],
                withheld: vec![home.join(".ssh")],
            });
            // Not the hub's own token: refused.
            let page = super::sessions_router(desk.clone(), crate::testing::identified("sarah"));
            let (status, _) = call(
                &page,
                "POST",
                "/api/desk/run",
                Some(json!({"command": "echo hi"})),
            )
            .await;
            assert_eq!(status, 403);
            let app = super::sessions_router(desk, allow_all());
            // A token in the address: refused, even the hub's.
            let (status, _) = call(
                &app,
                "POST",
                "/api/desk/run?token=x",
                Some(json!({"command": "echo hi"})),
            )
            .await;
            assert_eq!(status, 400);
            // Any other word in the address is no matter.
            let (status, ran) = call(
                &app,
                "POST",
                "/api/desk/run?x=1",
                Some(json!({"command": "true"})),
            )
            .await;
            assert_eq!(status, 200, "{ran}");
            let (status, ran) = call(
                &app,
                "POST",
                "/api/desk/run",
                Some(json!({"command": "pwd", "cwd": "~/app"})),
            )
            .await;
            assert_eq!(status, 200, "{ran}");
            assert_eq!(ran["outcome"], "ran", "{ran}");
            assert_eq!(ran["stdout"].as_str().unwrap().trim(), home.join("app").to_string_lossy());
            // What the judge won't allow is the person's; what no boss
            // does holds even unjudged; the person's word runs it.
            let (_, ran) = call(
                &app,
                "POST",
                "/api/desk/run",
                Some(json!({"command": "rm -rf ~/app", "cwd": "~"})),
            )
            .await;
            assert_eq!(ran["outcome"], "needs_person", "{ran}");
            let (_, ran) = call(
                &app,
                "POST",
                "/api/desk/run",
                Some(json!({"command": "rm -rf ~/app", "cwd": "~", "judged": false})),
            )
            .await;
            assert_eq!(ran["outcome"], "needs_person", "{ran}");
            assert!(home.join("app").is_dir());
            // A merge is read by its checks (gh isn't on the test's PATH, so
            // they can't be read, and it fails to run).
            let (_, ran) = call(
                &app,
                "POST",
                "/api/desk/run",
                Some(json!({"command": "gh pr merge 7 -R acme/web --squash", "judged": false})),
            )
            .await;
            assert_ne!(ran["outcome"], "refused", "{ran}");
            let (_, ran) = call(
                &app,
                "POST",
                "/api/desk/run",
                Some(json!({"command": "rmdir ~/app", "cwd": "~", "judged": false, "by_person": true})),
            )
            .await;
            assert_eq!(ran["outcome"], "ran", "{ran}");
            assert!(!home.join("app").exists());
            // Outside the home, too long, or an odd field: refused.
            for body in [
                json!({"command": "ls", "cwd": "/etc"}),
                json!({"command": "ls", "timeout_secs": 60}),
            ] {
                let (_, ran) = call(&app, "POST", "/api/desk/run", Some(body)).await;
                assert_eq!(ran["outcome"], "refused", "{ran}");
            }
            let (status, _) = call(
                &app,
                "POST",
                "/api/desk/run",
                Some(json!({"command": "ls", "env": {"X": "1"}})),
            )
            .await;
            assert_eq!(status, 400);
        })
        .await;
    }

    #[tokio::test]
    async fn folders_are_listed_from_home_and_a_path_out_of_it_is_refused() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir_all(home.join("app/.git")).unwrap();
            std::fs::write(home.join("a-file"), "x").unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let mut opts = options(dir.path());
            opts.env = BTreeMap::from([("HOME".into(), home.to_string_lossy().into_owned())]);
            let desk = crate::Desk::start(
                DeskStore::from_pool(pool),
                opts,
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let app = super::sessions_router(desk, allow_all());
            let (status, l) = call(&app, "GET", "/api/desk/folders", None).await;
            assert_eq!(status, 200, "{l}");
            assert_eq!(l["folders"].as_array().unwrap().len(), 1);
            assert_eq!(l["folders"][0]["git"], true);
            assert_eq!(l.get("untrusted"), None, "no Claude Code config to read");
            // Whether Claude Code trusts it yet, before a session starts there.
            let trusted = home.join("app").canonicalize().unwrap();
            let config = json!({ "projects": {
                trusted.to_string_lossy(): { "hasTrustDialogAccepted": true }
            }});
            std::fs::write(home.join(".claude.json"), config.to_string()).unwrap();
            let (_, l) = call(&app, "GET", "/api/desk/folders", None).await;
            assert_eq!(l["untrusted"], true, "{l}");
            let (_, l) = call(&app, "GET", "/api/desk/folders?path=~/app", None).await;
            assert_eq!(l.get("untrusted"), None, "{l}");
            assert_eq!(
                std::fs::read_to_string(home.join(".claude.json")).unwrap(),
                config.to_string(),
                "only read"
            );
            for path in ["..", "/etc"] {
                let (status, _) =
                    call(&app, "GET", &format!("/api/desk/folders?path={path}"), None).await;
                assert_eq!(status, 403, "{path}");
            }
            // Made inside the home, and refused outside it.
            let (status, made) = call(
                &app,
                "POST",
                "/api/desk/folders",
                Some(json!({"path": "~/dagr/app"})),
            )
            .await;
            assert_eq!(status, 201, "{made}");
            assert!(home.join("dagr/app").is_dir());
            for path in ["/etc/desk-made", "~/../x"] {
                let (status, _) = call(
                    &app,
                    "POST",
                    "/api/desk/folders",
                    Some(json!({ "path": path })),
                )
                .await;
                assert!(status == 403 || status == 400, "{path}: {status}");
            }
            assert!(!dir.path().join("x").exists());
            // Only the path: anything else said is refused.
            let (status, _) = call(
                &app,
                "POST",
                "/api/desk/folders",
                Some(json!({"path": "~/other", "mode": "777"})),
            )
            .await;
            assert!((400..500).contains(&status), "{status}");
            assert!(!home.join("other").exists());
        })
        .await;
    }

    #[tokio::test]
    async fn reading_engines_and_signing_accounts_in_again_are_the_admins_alone() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let desk = crate::testing::desk_on(pool, dir.path()).await;
            let denied = super::sessions_router(desk.clone(), crate::testing::deny_all());
            let (status, _) = call(&denied, "POST", "/api/desk/engines/read", None).await;
            assert!(status == 401 || status == 403, "{status}");
            let path = format!("/api/desk/accounts/{}/sign-in", uuid::Uuid::new_v4());
            let (status, body) = call(
                &denied,
                "POST",
                &path,
                Some(json!({ "token": "sk-ant-oat01-anything-0123456789012345678901234567" })),
            )
            .await;
            assert!(status == 401 || status == 403, "{status}");
            assert!(!body.to_string().contains("sk-ant"), "{body}");
            assert!(desk.accounts().is_empty(), "nothing added");

            // Signed in, but not an administrator: refused as well.
            let member = super::sessions_router(desk.clone(), crate::testing::not_an_admin());
            let (status, _) = call(&member, "POST", "/api/desk/engines/read", None).await;
            assert_eq!(status, 403);
            let (status, body) = call(
                &member,
                "POST",
                &path,
                Some(json!({ "token": "sk-ant-oat01-anything-0123456789012345678901234567" })),
            )
            .await;
            assert_eq!(status, 403);
            assert!(!body.to_string().contains("sk-ant"), "{body}");
            assert!(desk.accounts().is_empty(), "nothing added");
            assert_eq!(desk.engines_reads_this_minute(None), 0, "nothing read");

            // An id that isn't one is refused before anything else.
            let app = super::sessions_router(desk.clone(), allow_all());
            let (status, _) = call(
                &app,
                "POST",
                "/api/desk/accounts/not-an-id/sign-in",
                Some(json!({})),
            )
            .await;
            assert_eq!(status, 400);
        })
        .await;
    }

    #[tokio::test]
    async fn engines_asked_to_be_read_without_end_are_read_a_few_times_a_minute() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let desk = crate::testing::desk_on(pool, dir.path()).await;
            let app = super::sessions_router(desk.clone(), allow_all());
            for _ in 0..crate::service::ENGINES_READS_A_MINUTE + 8 {
                let (status, engines) = call(&app, "POST", "/api/desk/engines/read", None).await;
                assert_eq!(status, 200, "still answered: {engines}");
                assert!(engines.as_array().is_some_and(|e| !e.is_empty()));
            }
            assert_eq!(
                desk.engines_reads_this_minute(None),
                crate::service::ENGINES_READS_A_MINUTE,
                "only so many read"
            );
            // Counted for each caller: another person asking still reads.
            let ada = super::sessions_router(desk.clone(), crate::testing::identified("ada"));
            let (status, _) = call(&ada, "POST", "/api/desk/engines/read", None).await;
            assert_eq!(status, 200);
            assert_eq!(desk.engines_reads_this_minute(Some("ada")), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn every_engine_is_listed_and_one_desk_cant_start_is_refused_in_plain_words() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let desk = crate::testing::desk_on(pool, dir.path()).await;
            let app = super::sessions_router(desk, allow_all());
            let (status, engines) = call(&app, "GET", "/api/desk/engines", None).await;
            assert_eq!(status, 200);
            let names: Vec<&str> = engines
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["engine"].as_str().unwrap())
                .collect();
            assert_eq!(
                names,
                ["claude", "codex", "gemini", "copilot", "opencode", "cursor", "devin", "custom"]
            );
            assert_eq!(engines[0]["views"], json!(["terminal"]));
            assert_eq!(engines[0]["caps"]["terminal"]["state"], "hooks");
            assert_eq!(engines[2]["views"], json!([]));
            assert_eq!(engines[7]["program"], Value::Null);
            // Read again now, as after Desk installs or signs one in: the
            // same list, as each engine reads now.
            let (status, again) = call(&app, "POST", "/api/desk/engines/read", None).await;
            assert_eq!(status, 200);
            assert_eq!(
                again.as_array().map(Vec::len),
                engines.as_array().map(Vec::len)
            );
            let cwd = dir.path().to_string_lossy().into_owned();
            let (status, refused) = call(
                &app,
                "POST",
                "/api/desk/sessions",
                Some(json!({ "engine": "gemini", "name": "atlas", "cwd": cwd })),
            )
            .await;
            assert_eq!(status, 400);
            assert!(
                refused
                    .to_string()
                    .contains("Desk can't start Gemini CLI sessions yet"),
                "{refused}"
            );
            let (status, refused) = call(
                &app,
                "POST",
                "/api/desk/sessions",
                Some(json!({ "engine": "claude", "view": "desk", "name": "atlas", "cwd": cwd })),
            )
            .await;
            assert_eq!(status, 400);
            assert!(
                refused.to_string().contains("in its desk view"),
                "{refused}"
            );
            // A plan's ticket asks for its folder's dependencies.
            std::fs::write(dir.path().join("package.json"), "{}").unwrap();
            let (status, started) = call(
                &app,
                "POST",
                "/api/desk/sessions",
                Some(json!({ "engine": "claude", "name": "atlas", "cwd": cwd, "prompt": "Go.", "deps": true })),
            )
            .await;
            assert_eq!(status, 200, "{started}");
            assert_eq!(
                started["deps"],
                json!({ "state": "left", "why": "it has no lockfile" })
            );
        })
        .await;
    }

    /// Today's Desk sets the plan limit alone and reads a number back; the
    /// "keep coordinating" switch is set alone or with it; a body saying
    /// neither is refused.
    #[tokio::test]
    async fn the_plan_limit_and_keeping_coordinating_are_set_through_their_route() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let desk = crate::Desk::start(
                DeskStore::from_pool(pool),
                options(dir.path()),
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let app = super::sessions_router(desk.clone(), allow_all());
            let uri = "/api/desk/breaker/plan";
            let (status, body) = call(&app, "PUT", uri, Some(json!({ "percent": 95 }))).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["planPauseAt"], json!(95.0));
            let (status, body) =
                call(&app, "PUT", uri, Some(json!({ "coordinatePast": false }))).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(
                body,
                json!({ "planPauseAt": 95.0, "coordinatePast": false })
            );
            assert_eq!(desk.plan_coordinate_past(), Some(false));
            let (status, _) = call(&app, "PUT", uri, Some(json!({}))).await;
            assert_eq!(status, 400);
            let (status, _) = call(&app, "PUT", uri, Some(json!({ "percent": 0 }))).await;
            assert_eq!(status, 400);
        })
        .await;
    }

    #[tokio::test]
    async fn spend_and_the_ledger_are_read_through_their_routes() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let transcript = dir.path().join("t.jsonl");
            std::fs::write(&transcript, include_str!("../fixtures/ledger/claude.jsonl")).unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let mut r = crate::store::tests::record_fixture("acme-web");
            r.transcript = Some(transcript.to_string_lossy().into_owned());
            store.put(&r).await.unwrap();
            let desk = crate::Desk::start(
                store,
                options(dir.path()),
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let app = super::sessions_router(desk, allow_all());
            let uri =
                "/api/desk/spend?from=2026-10-31T00:00:00Z&to=2026-11-01T00:00:00Z&by=session";
            let mut view = Value::Null;
            for _ in 0..200 {
                view = call(&app, "GET", uri, None).await.1;
                if view["total"]["calls"] == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(view["total"]["calls"], 2, "{view}");
            assert_eq!(view["rows"][0]["label"], "acme-web");
            assert_eq!(view["rows"][0]["session"], r.id.to_string());
            assert_eq!(view["total"]["tokens"]["cacheRead"], 20000);
            assert_eq!(
                view["total"]["unpricedModels"],
                json!(["claude-opus-5-5"]),
                "no pricer here"
            );
            let (status, page) = call(
                &app,
                "GET",
                &format!("/api/desk/ledger?session={}", r.id),
                None,
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(page["rows"].as_array().unwrap().len(), 2);
            assert_eq!(page["rows"][0]["key"], "msg_02");
            assert_eq!(page["next"], Value::Null);
            let (status, _) = call(&app, "GET", "/api/desk/spend?period=fortnight", None).await;
            assert_eq!(status, 400);
            let (status, _) = call(&app, "GET", "/api/desk/spend?by=planet", None).await;
            assert_eq!(status, 400);
            let (status, _) = call(&app, "GET", "/api/desk/ledger?before=nonsense", None).await;
            assert_eq!(status, 400);
        })
        .await;
    }

    /// A crew that notes, as it takes each group's boss off, whether the
    /// group was still there; and refuses `g-stuck`'s.
    struct Releasing {
        desk: crate::Desk,
        seen: parking_lot::Mutex<Vec<(String, bool)>>,
    }

    #[async_trait::async_trait]
    impl crate::crew::Crew for Releasing {
        fn overseer(&self) -> Option<crate::crew::Overseer> {
            None
        }
        fn agents(&self) -> Vec<crate::crew::CrewAgent> {
            vec![]
        }
        fn midnight(&self) -> chrono::DateTime<chrono::Utc> {
            chrono::Utc::now()
        }
        async fn accept(&self, _: &crate::crew::Suggestion) -> Result<(), String> {
            Ok(())
        }
        async fn release_group(&self, group: &str) -> Result<(), String> {
            let there = self.desk.layout().groups.iter().any(|g| g.id == group);
            self.seen.lock().push((group.to_string(), there));
            if group == "g-stuck" {
                return Err("Sarah still oversees this group: busy".into());
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn deleting_a_group_takes_its_boss_off_first_and_keeps_it_when_that_fails() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let desk = crate::Desk::start(
                DeskStore::from_pool(pool),
                options(dir.path()),
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let crew = std::sync::Arc::new(Releasing {
                desk: desk.clone(),
                seen: Default::default(),
            });
            let as_crew: std::sync::Arc<dyn crate::crew::Crew> = crew.clone();
            desk.answer_lines_with(&as_crew);
            let app = super::sessions_router(desk.clone(), allow_all());
            call(
                &app,
                "POST",
                "/api/desk/groups",
                Some(json!({ "id": "g-acme", "name": "Acme" })),
            )
            .await;
            call(
                &app,
                "POST",
                "/api/desk/groups",
                Some(json!({ "id": "g-stuck", "name": "Globex" })),
            )
            .await;

            let (status, l) = call(&app, "DELETE", "/api/desk/groups/g-acme", None).await;
            assert_eq!(status, 200);
            assert_eq!(l["groups"].as_array().unwrap().len(), 1);
            let (status, body) = call(&app, "DELETE", "/api/desk/groups/g-stuck", None).await;
            assert_eq!(status, 409);
            assert_eq!(body["error"], "Sarah still oversees this group: busy");
            assert!(
                desk.layout().groups.iter().any(|g| g.id == "g-stuck"),
                "kept"
            );
            assert_eq!(
                *crew.seen.lock(),
                [("g-acme".to_string(), true), ("g-stuck".to_string(), true)],
                "each boss taken off while its group was still there"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn names_and_groups_through_the_routes() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let r = crate::store::tests::record_fixture("monorepo-fd");
            store.put(&r).await.unwrap();
            let desk = crate::Desk::start(store, options(dir.path()), Default::default(), tokio_util::sync::CancellationToken::new())
                .await
                .unwrap();
            let app = super::sessions_router(desk, allow_all());
            let s = format!("session:{}", r.id);

            let (status, v) = call(&app, "PUT", &format!("/api/desk/sessions/{}/name", r.id), Some(json!({ "name": "Ledger migration" }))).await;
            assert_eq!((status, &v["displayName"]), (200, &json!("Ledger migration")));
            let (_, v) = call(&app, "PATCH", &format!("/api/desk/sessions/{}", r.id), Some(json!({ "displayName": null }))).await;
            assert_eq!(v["displayName"], Value::Null);
            assert_eq!(v["name"], "monorepo-fd");

            let (status, l) = call(&app, "POST", "/api/desk/groups", Some(json!({ "id": "g1", "name": "Atlas" }))).await;
            assert_eq!((status, &l["groups"][0]["name"]), (200, &json!("Atlas")));
            call(&app, "POST", "/api/desk/groups", Some(json!({ "id": "g2", "name": "Infra", "items": ["agent:dw/allan"] }))).await;
            let (status, l) = call(&app, "PUT", &format!("/api/desk/groups/g1/items/{s}"), Some(json!({ "before": null }))).await;
            assert_eq!((status, &l["groups"][0]["items"]), (200, &json!([s])));
            let (_, v) = call(&app, "GET", "/api/desk/sessions", None).await;
            assert_eq!(v[0]["group"], json!({ "id": "g1", "name": "Atlas" }));
            let (_, l) = call(&app, "POST", "/api/desk/groups/g2/move", Some(json!({ "before": "g1" }))).await;
            assert_eq!(l["groups"][0]["id"], "g2");
            let (_, l) = call(&app, "PATCH", "/api/desk/groups/g1", Some(json!({ "name": "Atlas work", "collapsed": true }))).await;
            assert_eq!((&l["groups"][1]["name"], &l["groups"][1]["collapsed"]), (&json!("Atlas work"), &json!(true)));
            let (_, l) = call(&app, "PATCH", "/api/desk/groups/ungrouped", Some(json!({ "collapsed": true }))).await;
            assert_eq!(l["ungrouped"]["collapsed"], true);
            let (status, _) = call(&app, "PATCH", "/api/desk/groups/ungrouped", Some(json!({ "name": "x" }))).await;
            assert_eq!(status, 400);
            let (status, l) = call(&app, "DELETE", &format!("/api/desk/groups/g1/items/{s}"), None).await;
            assert_eq!((status, &l["ungrouped"]["items"]), (200, &json!([s])));
            let (status, _) = call(&app, "DELETE", "/api/desk/groups/g1/items/agent:dw/allan", None).await;
            assert_eq!(status, 404, "not in that group");
            let (status, l) = call(&app, "DELETE", "/api/desk/groups/g2", None).await;
            assert_eq!(status, 200);
            assert_eq!(l["ungrouped"]["items"], json!([s, "agent:dw/allan"]));
            let (status, _) = call(&app, "POST", "/api/desk/groups", Some(json!({ "name": "  " }))).await;
            assert_eq!(status, 400);
            let (_, got) = call(&app, "GET", "/api/desk/layout", None).await;
            assert_eq!(got["groups"].as_array().unwrap().len(), 1);
            // Made from a layout that has changed since: refused, nothing written.
            let stale = json!({ "groups": [], "ungrouped": { "collapsed": false, "items": [] } });
            let (status, _) = call(&app, "PUT", "/api/desk/layout", Some(json!({ "groups": [], "ungrouped": { "collapsed": false, "items": [] }, "expected": stale }))).await;
            assert_eq!(status, 409);
            let (_, still) = call(&app, "GET", "/api/desk/layout", None).await;
            assert_eq!(still, got);
            // Made from the one it has: written.
            let (status, l) = call(&app, "PUT", "/api/desk/layout", Some(json!({ "groups": [], "ungrouped": { "collapsed": false, "items": [] }, "expected": got }))).await;
            assert_eq!((status, l["groups"].as_array().unwrap().len()), (200, 0));
            // A machine's session has a place through the wildcard route, by Desk's key for it.
            call(&app, "POST", "/api/desk/groups", Some(json!({ "id": "dev", "name": "Devbox" }))).await;
            let devbox = format!("session:devbox/{}", uuid::Uuid::from_u128(77));
            let (status, l) = call(&app, "PUT", &format!("/api/desk/groups/dev/items/{devbox}"), Some(json!({ "before": null }))).await;
            assert_eq!((status, &l["groups"][0]["items"]), (200, &json!([devbox])));
            let (status, _) = call(&app, "PUT", "/api/desk/groups/dev/items/session:devbox/nonsense", Some(json!({ "before": null }))).await;
            assert_eq!(status, 400);
            let (status, l) = call(&app, "PUT", "/api/desk/layout", Some(json!({ "groups": [], "ungrouped": { "collapsed": false, "items": [] } }))).await;
            assert_eq!((status, l["groups"].as_array().unwrap().len()), (200, 0));
            let (status, i) = call(&app, "POST", "/api/desk/layout/import", Some(json!({
                "layout": { "groups": [{ "id": "m", "name": "Atlas", "collapsed": false, "items": [s] }], "ungrouped": { "collapsed": false, "items": [] } },
                "sessionNames": { r.id.to_string(): "Ledger migration" }
            }))).await;
            assert_eq!((status, &i["imported"]), (200, &json!(true)));
            assert_eq!(i["sessionNames"][r.id.to_string()], "Ledger migration");

            // Ungrouped's order as Desk settled it: taken out of its group.
            let (status, l) = call(&app, "PUT", "/api/desk/groups/ungrouped/order", Some(json!({ "items": ["agent:dw/allan", s, "agent:local/scout"] }))).await;
            assert_eq!((status, &l["ungrouped"]["items"]), (200, &json!(["agent:dw/allan", s, "agent:local/scout"])));
            assert_eq!(l["groups"][0]["items"], json!([]));
            let (status, _) = call(&app, "PUT", "/api/desk/groups/ungrouped/order", Some(json!({ "items": ["nonsense"] }))).await;
            assert_eq!(status, 400);
            // Still a group's own route: a group may not be called "ungrouped".
            let (status, l) = call(&app, "PUT", &format!("/api/desk/groups/m/items/{s}"), Some(json!({}))).await;
            assert_eq!((status, &l["groups"][0]["items"]), (200, &json!([s])));

            // Forgotten, the session leaves the layout.
            let (status, _) = call(&app, "DELETE", &format!("/api/desk/sessions/{}", r.id), None).await;
            assert_eq!(status, 204);
            let (_, l) = call(&app, "GET", "/api/desk/layout", None).await;
            assert_eq!((&l["groups"][0]["items"], &l["ungrouped"]["items"]), (&json!([]), &json!(["agent:dw/allan", "agent:local/scout"])));
        })
        .await;
    }

    #[tokio::test]
    async fn sessions_end_clear_and_are_removed_and_tracked_again_through_the_routes() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let old = chrono::Utc::now() - chrono::Duration::days(9);
            let stopped = crate::model::SessionRecord {
                state: crate::model::SessionState::Stopped,
                cli_session_id: Some("cc-old".into()),
                terminal_id: None,
                updated_at: old,
                ..crate::store::tests::record_fixture("old-run")
            };
            let closed = crate::model::SessionRecord {
                state: crate::model::SessionState::Closed,
                cli_session_id: Some("cc-closed".into()),
                terminal_id: None,
                ..crate::store::tests::record_fixture("closed-run")
            };
            store.put(&stopped).await.unwrap();
            store.put(&closed).await.unwrap();
            let desk = crate::Desk::start(
                store,
                options(dir.path()),
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let app = super::sessions_router(desk, allow_all());

            let (status, c) = call(&app, "GET", "/api/desk/sessions/closed", None).await;
            assert_eq!(
                (status, c[0]["id"].as_str()),
                (200, Some(closed.id.to_string().as_str()))
            );
            let (status, n) = call(
                &app,
                "POST",
                "/api/desk/sessions/clear",
                Some(json!({ "olderThanDays": 7, "dryRun": true })),
            )
            .await;
            assert_eq!((status, &n["removed"]), (200, &json!(1)));
            let (status, _) = call(
                &app,
                "POST",
                "/api/desk/sessions/clear",
                Some(json!({ "olderThan": 7 })),
            )
            .await;
            assert_eq!(status, 400);
            let (status, n) = call(
                &app,
                "POST",
                &format!("/api/desk/sessions/{}/remove", closed.id),
                Some(json!({ "transcript": false })),
            )
            .await;
            assert_eq!((status, &n["removed"]), (200, &json!(1)));
            let (status, _) = call(
                &app,
                "POST",
                &format!("/api/desk/sessions/{}/end", stopped.id),
                None,
            )
            .await;
            assert_eq!(status, 200);
            let mut hidden = json!([]);
            for _ in 0..200 {
                hidden = call(&app, "GET", "/api/desk/sessions/hidden", None).await.1;
                if hidden.as_array().is_some_and(|h| !h.is_empty()) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(hidden[0]["cliSessionId"], "cc-closed");
            assert_eq!(hidden[0]["name"], "closed-run");
            let (status, _) = call(
                &app,
                "DELETE",
                "/api/desk/sessions/hidden/claude/cc-closed",
                None,
            )
            .await;
            assert_eq!(status, 204);
            let (status, _) = call(
                &app,
                "DELETE",
                "/api/desk/sessions/hidden/nonsense/cc-closed",
                None,
            )
            .await;
            assert_eq!(status, 400);
        })
        .await;
    }

    #[tokio::test]
    async fn no_one_unauthorised_ends_removes_clears_or_lists_sessions() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let old = chrono::Utc::now() - chrono::Duration::days(9);
            let kept = crate::model::SessionRecord {
                state: crate::model::SessionState::Stopped,
                cli_session_id: Some("cc-kept".into()),
                terminal_id: None,
                updated_at: old,
                ..crate::store::tests::record_fixture("kept-run")
            };
            store.put(&kept).await.unwrap();
            let desk = crate::Desk::start(
                store,
                options(dir.path()),
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let app = super::sessions_router(desk.clone(), crate::testing::deny_all());
            let id = kept.id;
            for (method, uri, body) in [
                ("GET", "/api/desk/sessions/closed".to_string(), None),
                ("GET", "/api/desk/sessions/hidden".to_string(), None),
                (
                    "DELETE",
                    "/api/desk/sessions/hidden/claude/cc-kept".to_string(),
                    None,
                ),
                (
                    "POST",
                    "/api/desk/sessions/clear".to_string(),
                    Some(json!({ "olderThanDays": 0 })),
                ),
                (
                    "POST",
                    format!("/api/desk/sessions/{id}/remove"),
                    Some(json!({ "transcript": true })),
                ),
                ("POST", format!("/api/desk/sessions/{id}/end"), None),
                ("GET", format!("/api/desk/sessions/{id}/closing"), None),
                ("DELETE", format!("/api/desk/sessions/{id}"), None),
            ] {
                let (status, _) = call(&app, method, &uri, body).await;
                assert_eq!(status, 401, "{method} {uri}");
            }
            assert_eq!(
                desk.list().iter().map(|s| s.id).collect::<Vec<_>>(),
                [id],
                "nothing changed"
            );
            assert_eq!(desk.list()[0].state, crate::model::SessionState::Stopped);
        })
        .await;
    }

    #[tokio::test]
    async fn a_sourced_room_post_is_created_once_and_repeats_answer_with_it() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = DeskStore::with_pool(pool).await.unwrap();
            let desk = crate::Desk::start(store, options(dir.path()), Default::default(), tokio_util::sync::CancellationToken::new())
                .await
                .unwrap();
            let app = super::sessions_router(desk, allow_all());
            let (status, room) = call(&app, "POST", "/api/desk/rooms", Some(json!({ "name": "Release", "members": [{ "hub": "local", "agent": "scout" }] }))).await;
            assert_eq!(status, 200);
            let channel = format!("desk:{}", room["id"].as_str().unwrap());
            assert_eq!(room["channel"], json!(channel));
            let uri = format!("/api/desk/rooms/{}/messages", room["id"].as_str().unwrap());
            let reply = json!({ "author": "local/scout", "content": "may I?", "source": "local/scout/m-1", "delivery": "approval", "requestId": "req-1" });
            let (status, first) = call(&app, "POST", &uri, Some(reply.clone())).await;
            assert_eq!(
                (status, &first["source"], &first["delivery"], &first["requestId"]),
                (201, &json!("local/scout/m-1"), &json!("approval"), &json!("req-1"))
            );
            let (status, again) = call(&app, "POST", &uri, Some(reply)).await;
            assert_eq!((status, &again["id"]), (200, &first["id"]));
            let (status, said) = call(&app, "POST", &uri, Some(json!({ "author": "you", "content": "thanks" }))).await;
            assert_eq!((status, said.get("source"), said.get("delivery")), (201, None, None));
        })
        .await;
    }

    #[tokio::test]
    async fn room_pages_by_before_after_and_around_and_one_message_reads_alone() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = DeskStore::with_pool(pool).await.unwrap();
            let desk = crate::Desk::start(
                store,
                options(dir.path()),
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let app = super::sessions_router(desk, allow_all());
            let (_, room) = call(
                &app,
                "POST",
                "/api/desk/rooms",
                Some(json!({ "name": "Atlas launch" })),
            )
            .await;
            let uri = format!("/api/desk/rooms/{}/messages", room["id"].as_str().unwrap());
            let mut ids = Vec::new();
            for i in 0..5 {
                let (_, m) = call(
                    &app,
                    "POST",
                    &uri,
                    Some(json!({ "author": "you", "content": format!("line {i}") })),
                )
                .await;
                ids.push(m["id"].as_str().unwrap().to_string());
            }
            let ids_of = |v: &Value| {
                v.as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["id"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            };
            let (status, v) = call(
                &app,
                "GET",
                &format!("{uri}?before={}&limit=2", ids[3]),
                None,
            )
            .await;
            assert_eq!((status, ids_of(&v)), (200, ids[1..3].to_vec()));
            let (_, v) = call(&app, "GET", &format!("{uri}?after={}", ids[3]), None).await;
            assert_eq!(ids_of(&v), ids[4..].to_vec());
            let (_, v) = call(
                &app,
                "GET",
                &format!("{uri}?around={}&limit=3", ids[2]),
                None,
            )
            .await;
            assert_eq!(ids_of(&v), ids[1..4].to_vec());
            let (_, v) = call(
                &app,
                "GET",
                &format!("{uri}?before=2000-01-01T00:00:00Z"),
                None,
            )
            .await;
            assert_eq!(
                ids_of(&v),
                Vec::<String>::new(),
                "a plain time still reads as one"
            );
            let (status, _) = call(
                &app,
                "GET",
                &format!("{uri}?before={}", uuid::Uuid::new_v4()),
                None,
            )
            .await;
            assert_eq!(status, 404, "a message that isn't the room's");

            let (status, one) = call(&app, "GET", &format!("{uri}/{}", ids[2]), None).await;
            assert_eq!(
                (status, &one["content"], &one["forYou"]),
                (200, &json!("line 2"), &json!(false))
            );
            let (status, _) = call(
                &app,
                "GET",
                &format!("{uri}/{}", uuid::Uuid::new_v4()),
                None,
            )
            .await;
            assert_eq!(status, 404);
        })
        .await;
    }

    #[tokio::test]
    async fn two_spans_at_once_are_refused() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = DeskStore::with_pool(pool).await.unwrap();
            let desk = crate::Desk::start(
                store,
                options(dir.path()),
                Default::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let app = super::sessions_router(desk, allow_all());
            let (_, room) = call(
                &app,
                "POST",
                "/api/desk/rooms",
                Some(json!({ "name": "Atlas launch" })),
            )
            .await;
            let uri = format!("/api/desk/rooms/{}/messages", room["id"].as_str().unwrap());
            let (_, m) = call(
                &app,
                "POST",
                &uri,
                Some(json!({ "author": "you", "content": "hi" })),
            )
            .await;
            let id = m["id"].as_str().unwrap();
            let (status, v) =
                call(&app, "GET", &format!("{uri}?before={id}&around={id}"), None).await;
            assert_eq!(
                (status, &v["error"]),
                (400, &json!("ask for one of before, after or around"))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn search_takes_its_filters_from_the_query_and_a_thread_message_is_copied_once() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = DeskStore::with_pool(pool).await.unwrap();
            let desk = crate::Desk::start(store, options(dir.path()), Default::default(), tokio_util::sync::CancellationToken::new())
                .await
                .unwrap();
            let app = super::sessions_router(desk, allow_all());
            let (_, room) = call(&app, "POST", "/api/desk/rooms", Some(json!({ "name": "Atlas launch" }))).await;
            let id = room["id"].as_str().unwrap();
            let uri = format!("/api/desk/rooms/{id}/messages");
            let (_, ask) = call(&app, "POST", &uri, Some(json!({ "author": "you", "content": "is the launch page ready?" }))).await;
            let (_, reply) = call(&app, "POST", &uri, Some(json!({ "author": "you", "content": "the launch page is ready", "threadId": ask["id"] }))).await;
            let (status, hits) = call(&app, "GET", &format!("/api/desk/rooms/search?q=launch&room={id}&from=you&inThread=true"), None).await;
            assert_eq!((status, hits.as_array().unwrap().len()), (200, 1));
            assert_eq!(hits[0]["message"]["id"], reply["id"]);
            assert!(hits[0]["snippet"].as_str().unwrap().contains('\u{E000}'));
            let (_, none) = call(&app, "GET", "/api/desk/rooms/search?q=", None).await;
            assert_eq!(none, json!([]));
            let (status, _) = call(&app, "GET", "/api/desk/rooms/search?has=nothing", None).await;
            assert_eq!(status, 400);

            let copy = format!("{uri}/{}/copy", reply["id"].as_str().unwrap());
            let (status, first) = call(&app, "POST", &copy, None).await;
            assert_eq!((status, &first["copyOf"]), (201, &reply["id"]));
            let (status, again) = call(&app, "POST", &copy, None).await;
            assert_eq!((status, &again["id"]), (200, &first["id"]));
            let (status, _) = call(&app, "POST", &format!("{uri}/{}/copy", ask["id"].as_str().unwrap()), None).await;
            assert_eq!(status, 400, "it is in the room already");
        })
        .await;
    }
}
