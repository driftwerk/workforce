//! What Desk's banner over a boss's conversation says (DW-868 §8.1):
//! whether a turn of it runs, what it waits on, or what paused it and what
//! ends that. Read from where every replica keeps it, and only ever for
//! the person whose conversations they are.
//!
//! - `GET /api/desk/boss/{agent}/state`: the person's conversations with
//!   the boss `agent`, each with its standing. A classic boss has none.
//! - `GET /api/desk/boss/{agent}/work`: what the Floor shows of each of
//!   them: its work list as a tree, and its open watches.
//! - `POST /api/desk/boss/{agent}/resume`: lifts each pause of theirs and
//!   their channels' the person may lift, by what lifts it (DW-979), and
//!   wakes them: `{ resumed: [{scope, why}], stays: [{scope, said}] }`,
//!   what stays paused and why. While the person has stopped all their
//!   conversations, only what is beneath that.
//! - `GET /api/desk/boss/{agent}/updates`: the person's update settings for
//!   their conversation with it, where they are kept, and what waits for
//!   its roundup; `PUT` changes them (a preset, then any key) as their own
//!   words in the settings would, refused in the settings' words.
//! - `POST /api/desk/boss/{agent}/updates/roundup`: "Roundup now" in each
//!   of them: `{ "asked": true }` when one comes, else `{ "nothing" }`, what
//!   the person is told: nothing is new since the last.
//!
//! `?scope=` narrows each to the one conversation of that scope: `main`, or
//! a group's key. On a boss hub they serve its bosses of Desk groups
//! elsewhere too (DW-868 §9.4), a group at a time: each group's
//! conversation read by its key through the person's paired Desk, so the
//! person's plain DM with the agent stays what it was.
//!
//! On a hub that is a person's Desk:
//! - `GET /api/desk/boss/stop`: whether the person has stopped all their
//!   bosses' conversations (DW-868 §8), and since when.
//! - `PUT /api/desk/boss/stop` `{ "stopped": bool }`: stops them all, each
//!   turn running cut wherever it runs and each made while it lasts paused,
//!   or lets them go on, waking each nothing else holds.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::json;
use workforce_common::oversight::{Cadence, Oversight, Runtime};

use super::hands::HubHands;
use super::remote::hands::RemoteHands;
use super::resume::Resumed;
use super::roundup;
use super::runner::Hands;
use super::store::{Conversation, PauseWhy, Tally};
use super::watch::ShownWatch;
use super::work::{self, ShownItem};
use super::{conversation, Bosses};
use crate::desk_crew::CrewHub;
use crate::gateway::{resolve_caller_context, AuthFailure, CallerContext, GatewayState};
use crate::serve::AgentService;

/// What a turn of a conversation is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Doing {
    /// A turn has notices in hand.
    Running,
    /// No turn runs: what it waits on is in its counts.
    Waiting,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Paused {
    /// [`PauseWhy::as_str`].
    pub why: &'static str,
    pub at: DateTime<Utc>,
    /// When it lifts by itself: a plan's reset, a budget's midnight, the
    /// next try after failing.
    pub until: Option<DateTime<Utc>>,
}

/// One conversation as its banner shows it, known by its scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Standing {
    /// `main`, or the bossed group's key.
    pub scope: String,
    pub doing: Doing,
    pub paused: Option<Paused>,
    /// Turns failed in a row.
    pub failures: i32,
    pub pending: u64,
    pub open_work: u64,
    pub open_watches: u64,
    /// The banner's words.
    pub said: String,
    /// Whether the person's Resume lifts its pause, or reads it again now.
    pub resumable: bool,
}

/// `c` as its banner shows it at `now`, holding `t`, its times read in `tz`.
pub fn standing(c: &Conversation, t: Tally, now: DateTime<Utc>, tz: Tz) -> Standing {
    let paused = c.pause.as_ref().map(|p| Paused {
        why: p.why.as_str(),
        at: p.at,
        until: p.until,
    });
    let doing = match (&paused, t.given) {
        (Some(_), _) => Doing::Paused,
        (None, 0) => Doing::Waiting,
        (None, _) => Doing::Running,
    };
    Standing {
        scope: c.key.scope.clone(),
        doing,
        said: said(c, t, |at| {
            crate::desk_crew::plan_limit::at_time(at, now, tz)
        }),
        resumable: c.pause.as_ref().is_some_and(|p| p.why.resumable()),
        paused,
        failures: c.failures,
        pending: t.pending,
        open_work: t.open_work,
        open_watches: t.open_watches,
    }
}

/// The banner's words for `c`, holding `t`, its times said by `at`.
fn said(c: &Conversation, t: Tally, at: impl Fn(DateTime<Utc>) -> String) -> String {
    match &c.pause {
        Some(pause) => pause_words(pause, c.failures, at),
        None => match t.given {
            0 => waiting(t),
            _ => "Working.".into(),
        },
    }
}

/// Why a conversation is paused for `pause`, its turns failing `failures`
/// times in a row, and what ends it, in words: its times said by `at`.
pub(crate) fn pause_words(
    pause: &super::store::Pause,
    failures: i32,
    at: impl Fn(DateTime<Utc>) -> String,
) -> String {
    let back = |lead: &str| match pause.until {
        Some(until) => format!("{lead} at {}", at(until)),
        None => lead.to_string(),
    };
    match pause.why {
        PauseWhy::Stop => "Paused: you stopped me. Write to me, or resume, to go on.".into(),
        PauseWhy::GlobalStop => {
            "Paused: you stopped all of Desk's work. Let it go on again to bring me back.".into()
        }
        PauseWhy::Config => "Paused: this boss doesn't run as one conversation now.".into(),
        PauseWhy::Channels => {
            "Paused: work channels are off; main carries this work on until they are on again."
                .into()
        }
        PauseWhy::Plan => format!(
            "Paused: every login your plan could use is at its limit; nobody is steering your sessions. {}, or as soon as any login or provider can serve me.",
            back("Back")
        ),
        PauseWhy::Limit => format!(
            "Paused at your plan limit, as you asked. {} or when usage is under it, or say \"go on\".",
            back("Back")
        ),
        PauseWhy::Budget => format!("Paused: my budget is spent. {}, or raise it.", back("Back")),
        PauseWhy::Runaway => {
            "Paused: I ran far more turns than usual. Say \"go on\", or resume, to let me continue."
                .into()
        }
        PauseWhy::Failing => format!("{}. {}.", failing(failures), back("Trying again")),
    }
}

/// [`pause_words`] for the person on a phone that may not run work, whose
/// words don't lift it.
pub(crate) fn pause_words_on_phone(
    pause: &super::store::Pause,
    failures: i32,
    at: impl Fn(DateTime<Utc>) -> String,
) -> String {
    match pause.why {
        PauseWhy::Stop => "You stopped it. Resume it in Desk on your computer.".into(),
        PauseWhy::GlobalStop => {
            "You stopped all of Desk's work. Let it go on again in Desk on your computer.".into()
        }
        PauseWhy::Limit => format!(
            "It is paused at your plan limit{}. Let it go on in Desk on your computer.",
            pause
                .until
                .map_or_else(String::new, |until| format!(" until {}", at(until)))
        ),
        PauseWhy::Runaway => {
            "It ran far more turns than usual. Let it go on in Desk on your computer.".into()
        }
        PauseWhy::Config
        | PauseWhy::Channels
        | PauseWhy::Plan
        | PauseWhy::Budget
        | PauseWhy::Failing => pause_words(pause, failures, at),
    }
}

/// What the person is told of `failures` turns failed in a row: never the
/// failure itself, which may carry an engine's raw error, and is logged.
pub(crate) fn failing(failures: i32) -> String {
    format!("I'm failing to run ({failures} in a row)")
}

/// What a conversation no turn runs waits on, in words.
fn waiting(t: Tally) -> String {
    let some = |n: u64, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    let on: Vec<String> = [
        some(t.open_watches, "watch", "watches"),
        some(t.open_work, "open item", "open items"),
    ]
    .into_iter()
    .flatten()
    .collect();
    match (t.pending, on.is_empty()) {
        (1.., _) => "Starting on what came in.".into(),
        (0, true) => "Nothing to do right now.".into(),
        (0, false) => format!("Waiting on {}.", on.join(" and ")),
    }
}

/// One conversation as the Floor shows it, known by its scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OnTheFloor {
    /// `main`, or the bossed group's key.
    pub scope: String,
    /// Its first [`work::FLOOR_MAX`] items, and each a session holds.
    pub work: Vec<ShownItem>,
    /// The items past those.
    pub more_work: usize,
    /// Its open watches and its channels'.
    pub watches: Vec<ShownWatch>,
}

/// The person's main conversations with the boss `agent` its banner reads,
/// of `scope` alone when it names one: none set aside.
async fn theirs(
    bosses: &Bosses,
    person: &str,
    agent: &str,
    scope: Option<&str>,
) -> eyre::Result<Vec<Conversation>> {
    Ok(bosses
        .store
        .of_person(person)
        .await?
        .into_iter()
        .filter(|c| {
            c.key.agent == agent
                && c.child.is_none()
                && !conversation::set_aside(c)
                && scope.is_none_or(|s| c.key.scope == s)
        })
        .collect())
}

/// Where the routes read: the hub, and its Desk's crew on a person's Desk.
struct Routes {
    state: Arc<GatewayState>,
    crew: Option<Arc<CrewHub>>,
}

type S = State<Arc<Routes>>;

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
struct Asked {
    token: Option<String>,
    scope: Option<String>,
}

/// The banner's routes, and with `crew`, a person's Desk's, their stop of
/// all their bosses' conversations.
pub(crate) fn routes(state: Arc<GatewayState>, crew: Option<Arc<CrewHub>>) -> Router {
    let theirs = Router::new()
        .route("/api/desk/boss/{agent}/state", get(state_of))
        .route("/api/desk/boss/{agent}/work", get(work_shown))
        .route("/api/desk/boss/{agent}/resume", post(resume))
        .route(
            "/api/desk/boss/{agent}/updates",
            get(updates::read).put(updates::change),
        )
        .route("/api/desk/boss/{agent}/updates/roundup", post(roundup_now))
        .route(
            "/api/desk/conversations/{agent}/channels",
            get(channels::list).post(channels::open),
        )
        .route(
            "/api/desk/conversations/{agent}/channels/{conversation}/move",
            post(channels::changed),
        )
        .route(
            "/api/desk/conversations/{agent}/channels/{conversation}/state",
            post(channels::changed),
        )
        .route(
            "/api/desk/conversations/{agent}/channels/{conversation}/stop",
            post(channels::stop),
        )
        .route(
            "/api/desk/conversations/{agent}/channels/{conversation}/resume",
            post(channels::resume),
        )
        .route(
            "/api/desk/conversations/{agent}/helpers/{conversation}/stop",
            post(channels::stop_helper),
        )
        .route(
            "/api/desk/conversations/{agent}/helpers/{conversation}/resume",
            post(channels::resume_helper),
        );
    let routes = match crew {
        Some(_) => theirs.route("/api/desk/boss/stop", get(stop_of).put(stop)),
        None => theirs,
    };
    routes.with_state(Arc::new(Routes { state, crew }))
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

/// A change refused, `said` in plain words.
fn refused(said: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "refused", "said": said })),
    )
        .into_response()
}

fn failed(e: eyre::Report) -> Response {
    tracing::warn!(error = %format!("{e:#}"), "a boss's conversations couldn't be read or changed");
    refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
}

/// Whose conversations `caller` reads: their identity, else their paired
/// device, as their Desk DM is theirs. Never anyone else's, and never the
/// hub's own token's, which is no one's.
fn person_of(caller: CallerContext) -> Result<String, StatusCode> {
    match caller.auth_failure {
        Some(AuthFailure::InvalidCredentials) => Err(StatusCode::UNAUTHORIZED),
        Some(AuthFailure::StoreError) => Err(StatusCode::SERVICE_UNAVAILABLE),
        None => caller
            .identity_id
            .or(caller.device_id)
            .ok_or(StatusCode::UNAUTHORIZED),
    }
}

/// Who asks, and where their conversations are kept: refused unless the
/// caller is a person.
async fn person_asking(
    r: &Routes,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(String, Bosses), Response> {
    let person =
        person_of(resolve_caller_context(&r.state, headers, token).await).map_err(|status| {
            match status {
                StatusCode::UNAUTHORIZED => refusal(status, "unauthorized"),
                _ => refusal(status, "unavailable"),
            }
        })?;
    let bosses = r
        .crew
        .as_ref()
        .and_then(|crew| crew.bosses())
        .or(r.state.boss.as_ref())
        .cloned()
        .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "no_conversations"))?;
    Ok((person, bosses))
}

/// What the boss `agent` is to the person asking.
enum Boss {
    /// This hub's Desk's own, overseeing as its config says.
    Desks(Arc<AgentService>, Box<Oversight>),
    /// The boss here of a Desk group of theirs elsewhere.
    Groups(Arc<AgentService>),
}

impl Boss {
    fn service(&self) -> &Arc<AgentService> {
        match self {
            Self::Desks(service, _) | Self::Groups(service) => service,
        }
    }

    /// Its update settings, before any of the person's own.
    fn cadence(&self, state: &GatewayState) -> Cadence {
        match self {
            Self::Desks(_, o) => o.updates.cadence,
            Self::Groups(service) => state.uplinks.oversight.of(service).updates.cadence,
        }
    }

    fn runtime(&self, state: &GatewayState) -> Runtime {
        match self {
            Self::Desks(_, o) => o.runtime,
            Self::Groups(service) => match super::remote::converses(state, service) {
                true => Runtime::Conversation,
                false => Runtime::Classic,
            },
        }
    }
}

/// The boss `agent` for `person`: this hub's Desk's boss, or, asked of one
/// group's conversation (`scope`), the boss here of that Desk group of
/// theirs elsewhere, over a live link of theirs. None when it is neither.
fn boss_of(r: &Routes, person: &str, agent: &str, scope: Option<&str>) -> Option<Boss> {
    use crate::boss_links::links;
    let desks = r
        .crew
        .as_ref()
        .and_then(|crew| crew.overseer_named(agent))
        .map(|(service, o)| Boss::Desks(service, Box::new(o)));
    let of_groups = || {
        let person = person.parse::<uuid::Uuid>().ok()?;
        links::still_bossed(&r.state, person, agent, scope?).ok()?;
        let id = links::boss_agent(&r.state, person, agent).ok()?;
        r.state.registry.get(&id).map(Boss::Groups)
    };
    desks.or_else(of_groups)
}

/// How the boss `agent` runs for `person`, as [`boss_of`] finds it.
fn runtime_of(r: &Routes, person: &str, agent: &str, scope: Option<&str>) -> Option<Runtime> {
    boss_of(r, person, agent, scope).map(|b| b.runtime(&r.state))
}

/// Who asks about the boss `agent`, where their conversations are kept,
/// and how it runs: refused unless the caller is a person and `agent` a
/// boss of theirs here, as asked.
async fn asker(
    r: &Routes,
    headers: &HeaderMap,
    asked: &Asked,
    agent: &str,
) -> Result<(String, Bosses, Runtime), Response> {
    let (person, bosses) = person_asking(r, headers, asked.token.as_deref()).await?;
    let runtime = runtime_of(r, &person, agent, asked.scope.as_deref())
        .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "no_boss"))?;
    Ok((person, bosses, runtime))
}

async fn state_of(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Asked>,
) -> Response {
    let (person, bosses, runtime) = match asker(&r, &h, &q, &agent).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let tz = r
        .crew
        .as_ref()
        .map_or(chrono_tz::UTC, |crew| crew.desk().timezone());
    let read = async {
        let mut conversations = Vec::new();
        for c in theirs(&bosses, &person, &agent, q.scope.as_deref()).await? {
            let t = bosses.store.tally(c.id).await?;
            conversations.push(standing(&c, t, Utc::now(), tz));
        }
        eyre::Ok(conversations)
    };
    answer(&agent, runtime, read.await)
}

/// The conversations read of the boss `agent`, running as `runtime`.
fn answer<T: Serialize>(
    agent: &str,
    runtime: Runtime,
    conversations: eyre::Result<Vec<T>>,
) -> Response {
    match conversations {
        Ok(conversations) => Json(json!({
            "agent": agent,
            "runtime": runtime.as_str(),
            "conversations": conversations,
        }))
        .into_response(),
        Err(e) => failed(e),
    }
}

async fn work_shown(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Asked>,
) -> Response {
    let (person, bosses, runtime) = match asker(&r, &h, &q, &agent).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let read = async {
        let mut conversations = Vec::new();
        for main in theirs(&bosses, &person, &agent, q.scope.as_deref()).await? {
            let (work, more_work) =
                work::shown(&bosses.store.items(main.id, false).await?, work::FLOOR_MAX);
            let children = bosses.store.children(main.id, false).await?;
            let mut watches = Vec::new();
            for id in std::iter::once(main.id).chain(children.iter().map(|c| c.id)) {
                watches.extend(bosses.store.watches(id).await?.iter().map(ShownWatch::from));
            }
            conversations.push(OnTheFloor {
                scope: main.key.scope,
                work,
                more_work,
                watches,
            });
        }
        eyre::Ok(conversations)
    };
    answer(&agent, runtime, read.await)
}

async fn resume(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Asked>,
) -> Response {
    let (person, bosses, _) = match asker(&r, &h, &q, &agent).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let limits = limits_of(&r);
    let lifted = async {
        let (mut resumed, mut stays) = (Vec::new(), Vec::new());
        for main in theirs(&bosses, &person, &agent, q.scope.as_deref()).await? {
            let children = bosses.store.children(main.id, false).await?;
            for c in std::iter::once(main).chain(children) {
                // A channel paused by a setting stays out of it: main says
                // so for the family.
                let asked =
                    c.child.is_none() || c.pause.as_ref().is_some_and(|p| p.why.resumable());
                if !asked {
                    continue;
                }
                // Beneath the person's stop of everything, their Stop and a
                // failing pause go, so neither holds it once that ends.
                if c.pause.as_ref().map(|p| p.why) == Some(PauseWhy::GlobalStop) {
                    bosses
                        .store
                        .resume(c.id, &[PauseWhy::Stop, PauseWhy::Failing])
                        .await?;
                }
                match super::resume::resume(&bosses, limits.as_deref(), &c).await? {
                    Resumed::Lifted(why) => {
                        resumed.push(json!({ "scope": c.key.scope, "why": why.as_str() }))
                    }
                    Resumed::Stays(said) => {
                        stays.push(json!({ "scope": c.key.scope, "said": said }))
                    }
                    Resumed::Running => {}
                }
            }
        }
        eyre::Ok((resumed, stays))
    };
    match lifted.await {
        Ok((resumed, stays)) => Json(json!({ "resumed": resumed, "stays": stays })).into_response(),
        Err(e) => failed(e),
    }
}

/// The limits this hub weighs its bosses' conversations by, where it does.
fn limits_of(r: &Routes) -> Option<Arc<super::limit::Limits>> {
    r.crew
        .as_ref()
        .and_then(|crew| crew.conversation_limits().cloned())
}

/// The hands that run `c` as one conversation now: this hub's Desk's, or
/// those of a group's for a Desk elsewhere. None when neither does.
fn hands_of(r: &Routes, bosses: &Bosses, c: &Conversation) -> Option<Box<dyn Hands>> {
    let desks = r
        .crew
        .as_ref()
        .map(|crew| Box::new(HubHands::new(crew, bosses.clone())) as Box<dyn Hands>);
    desks
        .into_iter()
        .chain([Box::new(RemoteHands::new(&r.state, bosses.clone())) as Box<dyn Hands>])
        .find(|h| h.updates(c).is_some())
}

async fn roundup_now(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Asked>,
) -> Response {
    let (person, bosses, _) = match asker(&r, &h, &q, &agent).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let asked = async {
        let mut asked = Vec::new();
        for c in theirs(&bosses, &person, &agent, q.scope.as_deref()).await? {
            if let Some(hands) = hands_of(&r, &bosses, &c) {
                asked.push(roundup::asked(&bosses, hands.as_ref(), &c).await?);
            }
        }
        eyre::Ok(asked)
    };
    match asked.await {
        Ok(asked) if asked.contains(&roundup::Asked::Coming) => {
            Json(json!({ "asked": true })).into_response()
        }
        Ok(asked) => match asked.into_iter().next() {
            Some(roundup::Asked::Nothing(said)) => Json(json!({ "nothing": said })).into_response(),
            _ => refusal(StatusCode::NOT_FOUND, "no_conversations"),
        },
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct Stopping {
    stopped: bool,
}

/// The person's stop of all their conversations as Desk shows it.
async fn stopped(bosses: &Bosses, person: &str) -> Response {
    match bosses.store.person_stopped(person).await {
        Ok(since) => Json(json!({ "stopped": since.is_some(), "since": since })).into_response(),
        Err(e) => failed(e),
    }
}

async fn stop_of(State(r): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    match person_asking(&r, &h, q.token.as_deref()).await {
        Ok((person, bosses)) => stopped(&bosses, &person).await,
        Err(refused) => refused,
    }
}

async fn stop(
    State(r): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Stopping>,
) -> Response {
    let (person, bosses) = match person_asking(&r, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let Some(crew) = r.crew.as_ref() else {
        return refusal(StatusCode::NOT_FOUND, "no_conversations");
    };
    let nats = r.state.nats.as_ref();
    match conversation::stop_all(crew, &bosses, nats, &person, body.stopped).await {
        Ok(_) => stopped(&bosses, &person).await,
        Err(e) => failed(e),
    }
}

mod channels;
#[cfg(test)]
mod tests;
mod updates;
