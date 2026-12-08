//! Calls an agent makes that the person's Desk does: the hub carries each to
//! their Desk and hands the agent Desk's answer.
//!
//! 1. A call is queued for the person whose turn it is ([`Jobs::ask`]), and
//!    waits [`ANSWER_WITHIN`] at most.
//! 2. The person's Desk, signed in here as them, asks for their calls
//!    (`GET` an [`Errand`]'s path, held open until one comes) and answers
//!    each (`POST {path}/{id}`).
//! 3. What Desk answered is the tool's result. Not taken in time, or the
//!    turn stopped: the call is dropped, never done later, and the agent is
//!    told Desk didn't answer. Taken and not answered: it waits
//!    [`TAKEN_GRACE`] more, then the agent is told the errand's
//!    [`Errand::taken`].
//!
//! The calls wait in this hub's memory: a hub run as several instances
//! hands a call only to a Desk asking the instance the turn is on. A call
//! handed to a Desk whose ask has just broken off is lost, and the agent is
//! told as above.
//!
//! **Who may do what.** A call is the person's of the turn
//! (`CURRENT_USER_ID`). Only that person's Desk is handed it or may answer
//! it. The hub reads nothing of what is asked beyond its size: Desk checks
//! what it is given.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};
use uuid::Uuid;
use workforce_agent::tools::ToolResult;

use crate::gateway::{resolve_caller_context, AuthFailure, GatewayState};

/// How long a call waits for the person's Desk to take it and answer.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(20);
/// How much longer a call Desk has taken waits for its answer: Desk may be
/// saving it.
pub const TAKEN_GRACE: Duration = Duration::from_secs(10);
/// How long a tool may take for a call, its answer's wait included.
pub const SOFT_DEADLINE: Duration =
    Duration::from_secs(ANSWER_WITHIN.as_secs() + TAKEN_GRACE.as_secs() + 10);
/// The longest Desk's ask for calls is held open.
const HOLD_MOST: Duration = Duration::from_secs(25);
/// The most calls waiting for one person's Desk at once.
const MOST_QUEUED: usize = 8;
/// The largest call carried.
const MOST_INPUT: usize = 16 * 1024;
/// The largest answer taken from Desk.
pub const MOST_ANSWER: usize = 256 * 1024;
/// The most of an answer handed to the model; beyond it, it is cut and
/// said to be.
pub const MOST_FOR_MODEL: usize = 64 * 1024;

/// One kind of work a person's Desk does for agents, with its own queue
/// and its own path.
#[derive(Debug)]
pub struct Errand {
    /// Where the person's Desk asks for these calls; each is answered at
    /// `{path}/{id}`.
    pub path: &'static str,
    /// What a call is, as the person and the agent read it: "theme".
    pub what: &'static str,
    /// What the agent is told when its turn is no person's.
    pub no_person: &'static str,
    /// What the agent is told when Desk took a call and didn't answer it in
    /// time.
    pub taken: &'static str,
}

/// A call, as the person's Desk is handed it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: Uuid,
    /// Which of the errand's calls it is.
    pub kind: &'static str,
    /// The agent that called it.
    pub agent: String,
    /// The conversation it was called in.
    pub session: Option<String>,
    /// What the agent gave, as it gave it.
    pub input: Value,
    pub at: DateTime<Utc>,
}

/// Desk's answer: what the tool returns, or why it couldn't.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Answer {
    pub ok: bool,
    #[serde(default)]
    pub body: Value,
}

struct Waiting {
    person: String,
    tx: oneshot::Sender<Answer>,
    /// Handed to the person's Desk.
    taken: bool,
}

#[derive(Default)]
struct Inner {
    /// Calls not yet handed to the person's Desk, by person.
    queued: HashMap<String, VecDeque<Job>>,
    /// Calls waiting for an answer, handed or not, by id.
    waiting: HashMap<Uuid, Waiting>,
}

/// One errand's calls waiting on people's Desks.
pub struct Jobs {
    errand: &'static Errand,
    inner: Mutex<Inner>,
    /// Woken whenever a call is queued.
    queued: Notify,
}

impl Jobs {
    pub fn new(errand: &'static Errand) -> Self {
        Self {
            errand,
            inner: Mutex::default(),
            queued: Notify::new(),
        }
    }

    /// Hands `job` to `person`'s Desk and waits `within` for its answer.
    pub async fn ask(&self, person: &str, job: Job, within: Duration) -> Result<Answer, String> {
        let id = job.id;
        let (tx, rx) = oneshot::channel();
        {
            let mut inner = self.inner.lock();
            let queue = inner.queued.entry(person.to_string()).or_default();
            if queue.len() >= MOST_QUEUED {
                return Err(format!(
                    "Desk has too many {} requests waiting. Try again in a moment.",
                    self.errand.what
                ));
            }
            queue.push_back(job);
            inner.waiting.insert(
                id,
                Waiting {
                    person: person.to_string(),
                    tx,
                    taken: false,
                },
            );
        }
        // However this ends (answered, timed out, or the turn stopped and
        // this was dropped), the call goes: never done later.
        let _forget = Forget {
            jobs: self,
            person,
            id,
        };
        self.queued.notify_waiters();
        tokio::pin!(rx);
        // An answer that lands as a wait ends is still taken: `answer`
        // forgets the call as it sends, so it is looked for before
        // `taken`.
        let mut answer = tokio::time::timeout(within, &mut rx).await.ok();
        if answer.is_none() {
            answer = rx.try_recv().ok().map(Ok);
        }
        if answer.is_none() && self.taken(id) {
            // Desk took it and may be saving it: a little longer.
            answer = tokio::time::timeout(TAKEN_GRACE, &mut rx).await.ok();
            if answer.is_none() {
                answer = rx.try_recv().ok().map(Ok);
            }
        }
        match answer {
            Some(Ok(answer)) => Ok(answer),
            _ if self.taken(id) => Err(self.errand.taken.into()),
            _ => Err(
                "Desk didn't answer. The person's Desk has to be open and signed in to this hub: \
                 ask them to open it, then try again."
                    .into(),
            ),
        }
    }

    fn taken(&self, id: Uuid) -> bool {
        self.inner.lock().waiting.get(&id).is_some_and(|w| w.taken)
    }

    fn forget(&self, person: &str, id: Uuid) {
        let mut inner = self.inner.lock();
        inner.waiting.remove(&id);
        if let Some(queue) = inner.queued.get_mut(person) {
            queue.retain(|j| j.id != id);
            if queue.is_empty() {
                inner.queued.remove(person);
            }
        }
    }

    /// `person`'s calls not yet handed to their Desk, handed now.
    pub fn take(&self, person: &str) -> Vec<Job> {
        let mut inner = self.inner.lock();
        let jobs: Vec<Job> = inner
            .queued
            .remove(person)
            .map(Vec::from)
            .unwrap_or_default();
        for j in &jobs {
            if let Some(w) = inner.waiting.get_mut(&j.id) {
                w.taken = true;
            }
        }
        jobs
    }

    /// `person`'s calls, waiting `hold` at most for one to come.
    pub async fn next(&self, person: &str, hold: Duration) -> Vec<Job> {
        let until = tokio::time::Instant::now() + hold;
        loop {
            let queued = self.queued.notified();
            tokio::pin!(queued);
            // Seen before looking, so a call queued between the look and
            // the wait still wakes it.
            queued.as_mut().enable();
            let jobs = self.take(person);
            if !jobs.is_empty() {
                return jobs;
            }
            if tokio::time::timeout_at(until, queued).await.is_err() {
                return vec![];
            }
        }
    }

    /// Answers call `id`, when it is `person`'s and still waits.
    pub fn answer(&self, person: &str, id: Uuid, answer: Answer) -> bool {
        let mut inner = self.inner.lock();
        match inner.waiting.get(&id) {
            Some(w) if w.person == person => {}
            _ => return false,
        }
        let Some(w) = inner.waiting.remove(&id) else {
            return false;
        };
        w.tx.send(answer).is_ok()
    }

    /// Carries call `kind` of `agent`'s, with `input`, to the person's Desk
    /// whose turn this is, and returns Desk's answer as the tool's result.
    pub async fn call(&self, agent: &str, kind: &'static str, input: Value) -> ToolResult {
        use workforce_agent::runner::CURRENT_USER_ID;
        let started = Instant::now();
        let ms = || started.elapsed().as_millis() as u64;
        // The person's identity, whose own Desk signs in as them: a turn of
        // someone known only by a platform's id has no Desk to ask.
        let Some(person) = CURRENT_USER_ID
            .try_with(|u| u.clone())
            .ok()
            .and_then(|u| Uuid::parse_str(&u).ok())
            .map(|u| u.to_string())
        else {
            return ToolResult::failure(self.errand.no_person, ms());
        };
        if serde_json::to_vec(&input).map_or(usize::MAX, |b| b.len()) > MOST_INPUT {
            return ToolResult::failure(
                format!("That is too much for a {} request.", self.errand.what),
                ms(),
            );
        }
        let job = Job {
            id: Uuid::new_v4(),
            kind,
            agent: agent.to_string(),
            session: current_session(),
            input,
            at: Utc::now(),
        };
        match self.ask(&person, job, ANSWER_WITHIN).await {
            Ok(Answer { ok: true, body }) => ToolResult::success(for_model(body), ms()),
            Ok(Answer { body, .. }) => ToolResult::failure(
                body.get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| "Desk couldn't do that.".into()),
                ms(),
            ),
            Err(e) => ToolResult::failure(e, ms()),
        }
    }
}

/// The conversation the turn running now is in, if any.
pub fn current_session() -> Option<String> {
    workforce_agent::runner::CURRENT_SESSION_ID
        .try_with(|s| s.clone())
        .ok()
        .filter(|s| !s.is_empty())
}

/// Desk's answer as the model is handed it: whole, or cut at
/// [`MOST_FOR_MODEL`] and said to be.
fn for_model(body: Value) -> Value {
    let text = body.to_string();
    if text.len() <= MOST_FOR_MODEL {
        return body;
    }
    let mut end = MOST_FOR_MODEL;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    json!({
        "cut": format!("Desk's answer was {} bytes; this is the first {end}.", text.len()),
        "answer": &text[..end],
    })
}

/// Forgets a call when its ask ends, however it ends.
struct Forget<'a> {
    jobs: &'a Jobs,
    person: &'a str,
    id: Uuid,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.jobs.forget(self.person, self.id);
    }
}

type Shared = (Arc<GatewayState>, Arc<Jobs>);

/// The routes the person's Desk asks for `jobs`' calls and answers them on.
pub fn router(state: Arc<GatewayState>, jobs: Arc<Jobs>) -> Router {
    let path = jobs.errand.path;
    Router::new()
        .route(path, get(jobs_route))
        .route(
            &format!("{path}/{{id}}"),
            post(answer_route).layer(axum::extract::DefaultBodyLimit::max(MOST_ANSWER)),
        )
        .with_state((state, jobs))
}

#[derive(Deserialize)]
struct JobsQuery {
    /// How long to hold the ask open for a call, in seconds.
    wait: Option<u64>,
}

fn refused(status: StatusCode, e: &str) -> Response {
    (status, Json(json!({ "error": e }))).into_response()
}

/// The person asking, by their own Desk: their own sign-in, or a desktop
/// device paired with this hub and linked to them; never a phone's or any
/// other device's token, nor the hub's own. They are active here.
async fn person(state: &GatewayState, headers: &HeaderMap, what: &str) -> Result<String, Response> {
    // The header only: a token in the address would be in access logs.
    let caller = resolve_caller_context(state, headers, None).await;
    match caller.auth_failure {
        Some(AuthFailure::InvalidCredentials) => {
            return Err(refused(StatusCode::UNAUTHORIZED, "not allowed"))
        }
        Some(AuthFailure::StoreError) => {
            return Err(refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "the hub could not check that token",
            ))
        }
        None => {}
    }
    let Some(person) = caller.identity_id else {
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            &format!("A {what} call is a person's: ask as yourself, not as the hub"),
        ));
    };
    let store = state.identity_store.as_ref();
    if let Some(device) = caller.device_id.as_deref() {
        let at_desk = store.is_some_and(|store| {
            crate::device_link::is_desktop_device(store.as_ref(), device)
                && crate::device_link::identity_for_device(store.as_ref(), device).as_deref()
                    == Some(person.as_str())
        });
        if !at_desk {
            return Err(refused(
                StatusCode::FORBIDDEN,
                &format!(
                    "Only your Desk on a computer takes {what} calls: not a phone or other device"
                ),
            ));
        }
    }
    let active = Uuid::parse_str(&person).ok().is_some_and(|id| {
        store
            .and_then(|s| s.get_by_id(id).ok().flatten())
            .is_some_and(|i| i.status == workforce_identity::types::IdentityStatus::Active)
    });
    if !active {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "You aren't active on this hub",
        ));
    }
    Ok(person)
}

async fn jobs_route(
    State((state, jobs)): State<Shared>,
    h: HeaderMap,
    Query(q): Query<JobsQuery>,
) -> Response {
    let person = match person(&state, &h, jobs.errand.what).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let hold = Duration::from_secs(q.wait.unwrap_or(0)).min(HOLD_MOST);
    Json(json!({ "jobs": jobs.next(&person, hold).await })).into_response()
}

async fn answer_route(
    State((state, jobs)): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    // Who is asking first: nothing of the body is read for anyone else.
    let person = match person(&state, &h, jobs.errand.what).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Ok(id) = Uuid::parse_str(&id) else {
        return refused(StatusCode::NOT_FOUND, "There is no such request.");
    };
    let Ok(answer) = serde_json::from_slice::<Answer>(&body) else {
        return refused(StatusCode::BAD_REQUEST, "An answer is {ok, body}.");
    };
    if jobs.answer(&person, id, answer) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        refused(
            StatusCode::NOT_FOUND,
            "That request has ended: the agent stopped waiting for it.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERRAND: Errand = Errand {
        path: "/api/me/desk-test-jobs",
        what: "test",
        no_person: "A person asks for this.",
        taken: "Desk took this but didn't answer in time; it may have done it.",
    };

    fn queue() -> Arc<Jobs> {
        Arc::new(Jobs::new(&ERRAND))
    }

    fn job(kind: &'static str) -> Job {
        Job {
            id: Uuid::new_v4(),
            kind,
            agent: "atlas".into(),
            session: Some("s1".into()),
            input: json!({ "name": "Moss" }),
            at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn a_call_is_handed_to_its_persons_desk_and_takes_its_answer() {
        let q = queue();
        let j = job("propose");
        let id = j.id;
        let asking = tokio::spawn({
            let q = Arc::clone(&q);
            async move { q.ask("kim", j, Duration::from_secs(5)).await }
        });
        let handed = q.next("kim", Duration::from_secs(5)).await;
        assert_eq!(handed.iter().map(|j| j.id).collect::<Vec<_>>(), vec![id]);
        // Another person's Desk neither sees it nor answers it.
        assert!(q.take("lee").is_empty());
        assert!(!q.answer(
            "lee",
            id,
            Answer {
                ok: true,
                body: json!({})
            }
        ));
        assert!(q.answer(
            "kim",
            id,
            Answer {
                ok: true,
                body: json!({ "id": "moss" })
            }
        ));
        let answer = asking.await.unwrap().unwrap();
        assert_eq!(answer.body["id"], "moss");
        // Answered once only.
        assert!(!q.answer(
            "kim",
            id,
            Answer {
                ok: true,
                body: json!({})
            }
        ));
    }

    #[tokio::test]
    async fn a_call_not_answered_in_time_is_dropped_never_done_later() {
        let q = queue();
        let j = job("current");
        let id = j.id;
        let e = q
            .ask("kim", j, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(e.contains("Desk didn't answer"), "{e}");
        assert!(q.take("kim").is_empty());
        assert!(!q.answer(
            "kim",
            id,
            Answer {
                ok: true,
                body: json!({})
            }
        ));
    }

    #[tokio::test]
    async fn a_call_whose_turn_stopped_is_dropped_never_done_later() {
        let q = queue();
        let asking = tokio::spawn({
            let q = Arc::clone(&q);
            async move { q.ask("kim", job("propose"), Duration::from_secs(60)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        asking.abort();
        let _ = asking.await;
        assert!(q.take("kim").is_empty());
        assert!(q.inner.lock().waiting.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_desk_took_waits_a_little_longer_and_says_what_the_errand_says() {
        let q = queue();
        let asking = tokio::spawn({
            let q = Arc::clone(&q);
            async move { q.ask("kim", job("propose"), Duration::from_secs(20)).await }
        });
        tokio::task::yield_now().await;
        let handed = q.take("kim");
        assert_eq!(handed.len(), 1);
        // Past the first wait, inside the grace: still answered.
        tokio::time::sleep(Duration::from_secs(25)).await;
        assert!(q.answer(
            "kim",
            handed[0].id,
            Answer {
                ok: true,
                body: json!({ "id": "moss" })
            }
        ));
        assert_eq!(asking.await.unwrap().unwrap().body["id"], "moss");
        // Taken and never answered: what the errand says of that.
        let asking = tokio::spawn({
            let q = Arc::clone(&q);
            async move { q.ask("kim", job("propose"), Duration::from_secs(20)).await }
        });
        tokio::task::yield_now().await;
        assert_eq!(q.take("kim").len(), 1);
        assert_eq!(asking.await.unwrap().unwrap_err(), ERRAND.taken);
    }

    #[test]
    fn a_long_answer_is_cut_for_the_model_and_said_to_be() {
        let small = json!({ "id": "moss" });
        assert_eq!(for_model(small.clone()), small);
        let big = for_model(json!({ "themes": "é".repeat(MOST_FOR_MODEL) }));
        assert!(big["cut"].as_str().unwrap().contains("bytes"));
        assert!(big["answer"].as_str().unwrap().len() <= MOST_FOR_MODEL);
    }

    #[tokio::test]
    async fn a_desk_waiting_with_nothing_queued_is_answered_empty() {
        assert!(queue()
            .next("kim", Duration::from_millis(10))
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn the_queue_for_one_person_is_bounded() {
        let q = queue();
        for _ in 0..MOST_QUEUED {
            let q = Arc::clone(&q);
            tokio::spawn(async move { q.ask("kim", job("current"), Duration::from_secs(5)).await });
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let e = q
            .ask("kim", job("current"), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            e,
            "Desk has too many test requests waiting. Try again in a moment."
        );
        assert_eq!(q.take("kim").len(), MOST_QUEUED);
    }

    #[tokio::test]
    async fn a_call_outside_a_persons_turn_is_refused_at_once() {
        use workforce_agent::runner::{CURRENT_SESSION_ID, CURRENT_USER_ID};
        let q = queue();
        let r = q.call("atlas", "current", json!({})).await;
        assert_eq!(r.error.as_deref(), Some(ERRAND.no_person));
        let r = CURRENT_USER_ID
            .scope(
                "slack-U123".into(),
                CURRENT_SESSION_ID.scope("s1".into(), q.call("atlas", "current", json!({}))),
            )
            .await;
        assert!(!r.success);
        assert!(q.take("slack-U123").is_empty());
    }

    #[tokio::test]
    async fn a_call_too_large_is_refused_before_it_is_queued() {
        use workforce_agent::runner::CURRENT_USER_ID;
        const PERSON: &str = "6f1c2a3b-4d5e-4f60-8a1b-2c3d4e5f6a7b";
        let q = queue();
        let r = CURRENT_USER_ID
            .scope(
                PERSON.into(),
                q.call("atlas", "current", json!({ "x": "a".repeat(MOST_INPUT) })),
            )
            .await;
        assert_eq!(
            r.error.as_deref(),
            Some("That is too much for a test request.")
        );
        assert!(q.take(PERSON).is_empty());
    }

    #[tokio::test]
    async fn a_persons_call_carries_their_conversation_and_returns_desks_answer() {
        use workforce_agent::runner::{CURRENT_SESSION_ID, CURRENT_USER_ID};
        const PERSON: &str = "6f1c2a3b-4d5e-4f60-8a1b-2c3d4e5f6a7b";
        let q = queue();
        let calling = tokio::spawn({
            let q = Arc::clone(&q);
            CURRENT_USER_ID.scope(
                PERSON.into(),
                CURRENT_SESSION_ID.scope("s9".into(), async move {
                    q.call("atlas", "current", json!({ "n": 1 })).await
                }),
            )
        });
        let handed = q.next(PERSON, Duration::from_secs(5)).await;
        assert_eq!(handed.len(), 1);
        let j = &handed[0];
        assert_eq!(
            (j.kind, j.agent.as_str(), j.session.as_deref(), &j.input),
            ("current", "atlas", Some("s9"), &json!({ "n": 1 }))
        );
        assert!(q.answer(
            PERSON,
            j.id,
            Answer {
                ok: false,
                body: json!({ "error": "not that one" })
            }
        ));
        let r = calling.await.unwrap();
        assert_eq!(r.error.as_deref(), Some("not that one"));
    }

    mod routes {
        use super::*;
        use crate::remote_mcp::testing::{
            fixture_with_devices, issue, pair_device, pair_device_as, TokenShape,
        };
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt as _;
        use workforce_identity::store::IdentityStore;
        use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};

        struct Hub {
            app: Router,
            state: Arc<GatewayState>,
            jobs: Arc<Jobs>,
            jwt: crate::jwt::JwtConfig,
            ann: Identity,
            ann_desk: String,
            ann_phone: String,
            ann_mcp: String,
            bob_desk: String,
        }

        fn hub() -> Hub {
            let (fx, devices) = fixture_with_devices(false);
            let mut ann = Identity::new("Ann", IdentityRole::Member);
            let mut bob = Identity::new("Bob", IdentityRole::Member);
            fx.identities.create(&ann).unwrap();
            fx.identities.create(&bob).unwrap();
            let (_, ann_desk) = pair_device(&fx, &devices, &mut ann, "Ann's Mac");
            let (_, ann_phone) = pair_device_as(&fx, &devices, &mut ann, "Ann's phone", "ios");
            let (_, bob_desk) = pair_device(&fx, &devices, &mut bob, "Bob's Mac");
            let ann_mcp = issue(&fx, &ann, TokenShape::default());
            let jwt =
                crate::jwt::JwtConfig::new("a-test-secret-of-at-least-32-bytes!!".into(), 3600)
                    .unwrap();
            let state = Arc::new(GatewayState {
                jwt_config: Some(jwt.clone()),
                ..Arc::try_unwrap(fx.state)
                    .ok()
                    .expect("the fixture's only handle")
            });
            let jobs = queue();
            Hub {
                app: router(Arc::clone(&state), Arc::clone(&jobs)),
                state,
                jobs,
                jwt,
                ann,
                ann_desk,
                ann_phone,
                ann_mcp,
                bob_desk,
            }
        }

        impl Hub {
            async fn ask(
                &self,
                method: &str,
                uri: &str,
                bearer: Option<&str>,
                body: &str,
            ) -> StatusCode {
                let mut req = Request::builder().method(method).uri(uri);
                if let Some(b) = bearer {
                    req = req.header("authorization", format!("Bearer {b}"));
                }
                let req = req
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                self.app.clone().oneshot(req).await.unwrap().status()
            }

            fn sign_in(&self, who: &Identity) -> String {
                crate::jwt::generate_token_with_identity(
                    &self.jwt,
                    &who.display_name,
                    who.role,
                    Some(who.id.to_string()),
                )
                .unwrap()
            }
        }

        const ANSWER: &str = r#"{"ok":true,"body":{}}"#;

        #[tokio::test]
        async fn only_the_persons_own_desk_or_sign_in_takes_and_answers_calls() {
            let hub = hub();
            let take = format!("{}?wait=0", ERRAND.path);
            let answer = format!("{}/{}", ERRAND.path, Uuid::new_v4());
            let sign_in = hub.sign_in(&hub.ann);
            for (who, bearer) in [
                ("Ann's Desk", hub.ann_desk.as_str()),
                ("Ann's sign-in", sign_in.as_str()),
            ] {
                assert_eq!(
                    hub.ask("GET", &take, Some(bearer), "").await,
                    StatusCode::OK,
                    "{who}"
                );
                assert_eq!(
                    hub.ask("POST", &answer, Some(bearer), ANSWER).await,
                    StatusCode::NOT_FOUND,
                    "{who}"
                );
            }
            let refused = [
                ("no one", None),
                ("the hub's own token", Some(hub.state.auth_token.as_str())),
                ("Ann's phone", Some(hub.ann_phone.as_str())),
                ("Ann's remote MCP token", Some(hub.ann_mcp.as_str())),
                ("an unknown token", Some("wfp_not-a-device")),
            ];
            for (who, bearer) in refused {
                let s = hub.ask("GET", &take, bearer, "").await;
                assert!(
                    matches!(s, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                    "{who} takes: {s}"
                );
                // Refused before the body is read: junk is no 400.
                let s = hub.ask("POST", &answer, bearer, "junk").await;
                assert!(
                    matches!(s, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                    "{who} answers: {s}"
                );
            }
        }

        #[tokio::test]
        async fn another_persons_call_is_never_theirs_to_take_or_answer() {
            let hub = hub();
            let ann = hub.ann.id.to_string();
            let q = Arc::clone(&hub.jobs);
            let asking = tokio::spawn({
                let q = Arc::clone(&q);
                async move { q.ask(&ann, job("propose"), Duration::from_secs(5)).await }
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            let id = q.inner.lock().queued.get(&hub.ann.id.to_string()).unwrap()[0].id;
            let at = format!("{}/{id}", ERRAND.path);
            let bob = Some(hub.bob_desk.as_str());
            assert_eq!(
                hub.ask("POST", &at, bob, ANSWER).await,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                hub.ask("POST", &at, Some(hub.ann_desk.as_str()), ANSWER)
                    .await,
                StatusCode::NO_CONTENT
            );
            assert!(asking.await.unwrap().unwrap().ok);
        }

        #[tokio::test]
        async fn someone_suspended_takes_nothing() {
            let hub = hub();
            let mut ann = hub.ann.clone();
            ann.status = IdentityStatus::Suspended;
            hub.state
                .identity_store
                .as_ref()
                .unwrap()
                .update(&ann)
                .unwrap();
            let s = hub
                .ask(
                    "GET",
                    &format!("{}?wait=0", ERRAND.path),
                    Some(hub.ann_desk.as_str()),
                    "",
                )
                .await;
            assert!(
                matches!(s, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                "{s}"
            );
        }
    }
}
