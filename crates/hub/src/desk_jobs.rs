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
//! **Several instances.** A call waits in the memory of the instance its
//! turn runs on, while the person's Desk may be asking any instance. With a
//! [`Bus`] ([`Jobs::serve`] over NATS), each call queued is offered to every
//! instance; one whose Desk is asking claims it from the instance it waits
//! on before handing it over, so it is handed once, and an answer posted to
//! any instance is carried to it. Without one, a call is handed only to a
//! Desk asking the instance the turn is on. A call handed to a Desk whose
//! ask has just broken off is lost, and the agent is told as above.
//!
//! **Who may do what.** A call is the person's of the turn
//! (`CURRENT_USER_ID`). Only that person's Desk is handed it or may answer
//! it, and who is asking is checked again just before a call is handed over.
//! The hub reads nothing of what is asked beyond its size: Desk checks
//! what it is given.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify, OnceCell};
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

/// How long another instance's call is offered here, and how long an
/// answer to it is carried there: as long as it can be waited on.
const OFFERED_FOR: Duration = Duration::from_secs(ANSWER_WITHIN.as_secs() + TAKEN_GRACE.as_secs());
/// How long an instance is given to say whether a call is still its.
const REPLY_WITHIN: Duration = Duration::from_secs(3);

/// A call, as the person's Desk is handed it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: Uuid,
    /// Which of the errand's calls it is.
    pub kind: String,
    /// The agent that called it.
    pub agent: String,
    /// The conversation it was called in.
    pub session: Option<String>,
    /// What the agent gave, as it gave it.
    pub input: Value,
    pub at: DateTime<Utc>,
}

/// Desk's answer: what the tool returns, or why it couldn't.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// A call queued on instance `owner`, offered to every instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub owner: Uuid,
    pub person: String,
    pub job: Job,
}

/// Another instance's call, offered here until `until`.
struct Offered {
    owner: Uuid,
    job: Job,
    until: Instant,
}

/// How one errand's instances reach each other.
#[async_trait]
pub trait Bus: Send + Sync {
    /// Tells every instance of a call queued.
    async fn offer(&self, offer: &Offer);
    /// Asks instance `owner` to hand over `person`'s call `id`: whether it
    /// was still waiting to be handed, now handed here.
    async fn claim(&self, owner: Uuid, person: &str, id: Uuid) -> bool;
    /// Carries `person`'s answer to call `id` to instance `owner`: whether
    /// the call took it.
    async fn answer(&self, owner: Uuid, person: &str, id: Uuid, answer: &Answer) -> bool;
}

#[derive(Default)]
struct Inner {
    /// Calls not yet handed to the person's Desk, by person.
    queued: HashMap<String, VecDeque<Job>>,
    /// Calls waiting for an answer, handed or not, by id.
    waiting: HashMap<Uuid, Waiting>,
    /// Other instances' calls not yet handed, by person.
    offered: HashMap<String, Vec<Offered>>,
    /// Which instance each call offered here waits on, and until when.
    owners: HashMap<Uuid, (Uuid, Instant)>,
}

/// One errand's calls waiting on people's Desks.
pub struct Jobs {
    errand: &'static Errand,
    /// This instance, as the others name it.
    instance: Uuid,
    inner: Mutex<Inner>,
    /// Woken whenever a call is queued or offered.
    queued: Notify,
    bus: OnceCell<Arc<dyn Bus>>,
}

impl Jobs {
    pub fn new(errand: &'static Errand) -> Self {
        Self {
            errand,
            instance: Uuid::new_v4(),
            inner: Mutex::default(),
            queued: Notify::new(),
            bus: OnceCell::new(),
        }
    }

    /// Reaches the other instances over `bus` from now on; the first bus
    /// set is kept.
    pub fn connect(&self, bus: Arc<dyn Bus>) {
        let _ = self.bus.set(bus);
    }

    /// Offers this instance's calls to the others over NATS, and takes
    /// theirs, their claims and the answers carried to it.
    pub fn serve(self: &Arc<Self>, nats: async_nats::Client) {
        let bus = NatsBus {
            nats: nats.clone(),
            subjects: Subjects::of(self.errand),
        };
        let subjects = bus.subjects.clone();
        self.connect(Arc::new(bus));
        let jobs = Arc::clone(self);
        tokio::spawn(async move {
            let offers = nats.subscribe(subjects.offered.clone()).await;
            let mine = nats
                .subscribe(subjects.of_instance(jobs.instance, "*"))
                .await;
            let (Ok(mut offers), Ok(mut mine)) = (offers, mine) else {
                tracing::warn!(
                    errand = jobs.errand.what,
                    "Desk's calls can't reach the hub's other instances: NATS refused a subscription"
                );
                return;
            };
            loop {
                tokio::select! {
                    Some(msg) = offers.next() => {
                        if let Some(offer) = read::<Offer>(&msg.payload) {
                            jobs.offered(offer);
                        }
                    }
                    Some(msg) = mine.next() => {
                        let Some(reply) = msg.reply.clone() else { continue };
                        let said = if msg.subject.ends_with(".claim") {
                            read::<Claim>(&msg.payload).is_some_and(|c| jobs.claimed(&c.person, c.id))
                        } else {
                            read::<Carried>(&msg.payload)
                                .is_some_and(|c| jobs.answer(&c.person, c.id, c.answer))
                        };
                        let _ = nats.publish(reply, json!(said).to_string().into()).await;
                    }
                    else => return,
                }
            }
        });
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
            queue.push_back(job.clone());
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
        if let Some(bus) = self.bus.get() {
            bus.offer(&Offer {
                owner: self.instance,
                person: person.to_string(),
                job,
            })
            .await;
        }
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

    /// Another instance's call, offered here.
    fn offered(&self, offer: Offer) {
        if offer.owner == self.instance {
            return;
        }
        let now = Instant::now();
        let until = now + OFFERED_FOR;
        {
            let mut inner = self.inner.lock();
            inner.owners.retain(|_, (_, u)| *u > now);
            inner.owners.insert(offer.job.id, (offer.owner, until));
            let offered = inner.offered.entry(offer.person).or_default();
            offered.retain(|o| o.until > now);
            if offered.len() >= MOST_QUEUED {
                return;
            }
            offered.push(Offered {
                owner: offer.owner,
                job: offer.job,
                until,
            });
        }
        self.queued.notify_waiters();
    }

    /// Hands over `person`'s call `id` to the instance claiming it, when it
    /// is still waiting to be handed.
    fn claimed(&self, person: &str, id: Uuid) -> bool {
        let mut inner = self.inner.lock();
        let Some(queue) = inner.queued.get_mut(person) else {
            return false;
        };
        let Some(at) = queue.iter().position(|j| j.id == id) else {
            return false;
        };
        queue.remove(at);
        if queue.is_empty() {
            inner.queued.remove(person);
        }
        match inner.waiting.get_mut(&id) {
            Some(w) if w.person == person => {
                w.taken = true;
                true
            }
            _ => false,
        }
    }

    /// `person`'s calls offered by other instances, each handed only once
    /// the instance it waits on has given it up.
    async fn take_offered(&self, person: &str) -> Vec<Job> {
        let Some(bus) = self.bus.get() else {
            return vec![];
        };
        let now = Instant::now();
        let offered = self.inner.lock().offered.remove(person).unwrap_or_default();
        let mut jobs = Vec::new();
        for o in offered.into_iter().filter(|o| o.until > now) {
            if bus.claim(o.owner, person, o.job.id).await {
                jobs.push(o.job);
            }
        }
        jobs
    }

    /// Whether a call of `person`'s is here to be handed or claimed.
    fn has_calls(&self, person: &str) -> bool {
        let now = Instant::now();
        let inner = self.inner.lock();
        inner.queued.contains_key(person)
            || inner
                .offered
                .get(person)
                .is_some_and(|offered| offered.iter().any(|o| o.until > now))
    }

    /// [`Self::next_if`] with nothing to check.
    #[cfg(test)]
    pub async fn next(&self, person: &str, hold: Duration) -> Vec<Job> {
        let may = || async { Ok::<(), std::convert::Infallible>(()) };
        match self.next_if(person, hold, may).await {
            Ok(jobs) => jobs,
            Err(never) => match never {},
        }
    }

    /// `person`'s calls, waiting `hold` at most for one to come. `may_take`
    /// is asked once one is here, before any is handed or claimed: when it
    /// refuses, they all stay where they wait.
    pub async fn next_if<E, F>(
        &self,
        person: &str,
        hold: Duration,
        may_take: impl Fn() -> F,
    ) -> Result<Vec<Job>, E>
    where
        F: Future<Output = Result<(), E>>,
    {
        let until = tokio::time::Instant::now() + hold;
        loop {
            let queued = self.queued.notified();
            tokio::pin!(queued);
            // Seen before looking, so a call queued between the look and
            // the wait still wakes it.
            queued.as_mut().enable();
            if self.has_calls(person) {
                may_take().await?;
                let mut jobs = self.take(person);
                jobs.extend(self.take_offered(person).await);
                if !jobs.is_empty() {
                    return Ok(jobs);
                }
            }
            if tokio::time::timeout_at(until, queued).await.is_err() {
                return Ok(vec![]);
            }
        }
    }

    /// Answers call `id`, when it is `person`'s and still waits.
    pub fn answer(&self, person: &str, id: Uuid, answer: Answer) -> bool {
        match self.inner.lock().waiting.entry(id) {
            Entry::Occupied(w) if w.get().person == person => w.remove().tx.send(answer).is_ok(),
            _ => false,
        }
    }

    /// Answers call `id` wherever it waits: here, or on the instance that
    /// offered it.
    pub async fn answer_anywhere(&self, person: &str, id: Uuid, answer: Answer) -> bool {
        let owner = {
            let inner = self.inner.lock();
            if inner.waiting.contains_key(&id) {
                None
            } else {
                inner
                    .owners
                    .get(&id)
                    .filter(|(_, until)| *until > Instant::now())
                    .map(|(owner, _)| *owner)
            }
        };
        match (owner, self.bus.get()) {
            (Some(owner), Some(bus)) => bus.answer(owner, person, id, &answer).await,
            _ => self.answer(person, id, answer),
        }
    }

    /// Carries call `kind` of `agent`'s, with `input`, to the person's Desk
    /// whose turn this is, and returns Desk's answer as the tool's result.
    pub async fn call(&self, agent: &str, kind: &'static str, input: Value) -> ToolResult {
        let started = Instant::now();
        let ms = || started.elapsed().as_millis() as u64;
        let Some(person) = current_person() else {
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
            kind: kind.into(),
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

/// The person whose turn is running now, by their identity, whose own Desk
/// signs in as them: a turn of someone known only by a platform's id has
/// no Desk to ask.
pub fn current_person() -> Option<String> {
    workforce_agent::runner::CURRENT_USER_ID
        .try_with(|u| Uuid::parse_str(u).ok())
        .ok()
        .flatten()
        .map(|u| u.to_string())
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

/// The subjects one errand's instances talk on.
#[derive(Clone)]
struct Subjects {
    offered: String,
    prefix: String,
}

impl Subjects {
    fn of(errand: &Errand) -> Self {
        let name = errand.path.rsplit('/').next().unwrap_or(errand.what);
        let prefix = format!("workforce.desk_jobs.{name}");
        Self {
            offered: format!("{prefix}.offered"),
            prefix,
        }
    }

    fn of_instance(&self, instance: Uuid, what: &str) -> String {
        format!("{}.{instance}.{what}", self.prefix)
    }
}

#[derive(Serialize, Deserialize)]
struct Claim {
    person: String,
    id: Uuid,
}

#[derive(Serialize, Deserialize)]
struct Carried {
    person: String,
    id: Uuid,
    answer: Answer,
}

fn read<T: DeserializeOwned>(payload: &[u8]) -> Option<T> {
    serde_json::from_slice(payload).ok()
}

/// The instances of one errand, over NATS.
struct NatsBus {
    nats: async_nats::Client,
    subjects: Subjects,
}

impl NatsBus {
    /// What instance `owner` says to `body` on `what`: no instance, or no
    /// word in time, is a no.
    async fn ask(&self, owner: Uuid, what: &str, body: Value) -> bool {
        let asked = self.nats.request(
            self.subjects.of_instance(owner, what),
            body.to_string().into(),
        );
        match tokio::time::timeout(REPLY_WITHIN, asked).await {
            Ok(Ok(reply)) => read::<bool>(&reply.payload).unwrap_or(false),
            _ => false,
        }
    }
}

#[async_trait]
impl Bus for NatsBus {
    async fn offer(&self, offer: &Offer) {
        let Ok(body) = serde_json::to_vec(offer) else {
            return;
        };
        if let Err(e) = self
            .nats
            .publish(self.subjects.offered.clone(), body.into())
            .await
        {
            tracing::warn!(error = %e, "a Desk call couldn't be offered to the hub's other instances");
        }
    }

    async fn claim(&self, owner: Uuid, person: &str, id: Uuid) -> bool {
        self.ask(
            owner,
            "claim",
            json!(Claim {
                person: person.into(),
                id
            }),
        )
        .await
    }

    async fn answer(&self, owner: Uuid, person: &str, id: Uuid, answer: &Answer) -> bool {
        let carried = Carried {
            person: person.into(),
            id,
            answer: answer.clone(),
        };
        self.ask(owner, "answer", json!(carried)).await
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

/// The answer when who is asking couldn't be read.
fn unread(e: impl std::fmt::Display) -> Response {
    tracing::warn!(error = %e, "Who is asking for Desk's calls couldn't be read");
    refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "the hub could not check who is asking",
    )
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
    let store = state.identity_store.as_ref();
    let Some(person) = caller.identity_id else {
        // A device whose person couldn't be read names nobody above, as one
        // linked to nobody does: told apart here.
        if let (Some(store), Some(device)) = (store, caller.device_id.as_deref()) {
            crate::device_link::try_identity_for_device(store.as_ref(), device).map_err(unread)?;
        }
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            &format!("A {what} call is a person's: ask as yourself, not as the hub"),
        ));
    };
    if let Some(device) = caller.device_id.as_deref() {
        let holder = match store {
            Some(store) => {
                crate::device_link::desktop_holder(store.as_ref(), device).map_err(unread)?
            }
            None => None,
        };
        if holder.is_none_or(|holder| holder.id.to_string() != person) {
            return Err(refused(
                StatusCode::FORBIDDEN,
                &format!(
                    "Only your Desk on a computer takes {what} calls: not a phone or other device"
                ),
            ));
        }
    }
    let identity = match (Uuid::parse_str(&person), store) {
        (Ok(id), Some(store)) => store.get_by_id(id).map_err(unread)?,
        _ => None,
    };
    let active =
        identity.is_some_and(|i| i.status == workforce_identity::types::IdentityStatus::Active);
    if !active {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "You aren't active on this hub",
        ));
    }
    Ok(person)
}

/// [`person`] once more: refused unless it still answers `asked`.
async fn still_person(
    state: &GatewayState,
    headers: &HeaderMap,
    what: &str,
    asked: &str,
) -> Result<(), Response> {
    if person(state, headers, what).await? != asked {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "This sign-in is no longer the one that asked",
        ));
    }
    Ok(())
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
    let still = || still_person(&state, &h, jobs.errand.what, &person);
    match jobs.next_if(&person, hold, still).await {
        Ok(handed) => Json(json!({ "jobs": handed })).into_response(),
        Err(r) => r,
    }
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
    if jobs.answer_anywhere(&person, id, answer).await {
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
            kind: kind.into(),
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

    /// Instances that reach each other directly, as NATS carries them.
    #[derive(Default)]
    struct Fleet(Mutex<Vec<std::sync::Weak<Jobs>>>);

    impl Fleet {
        fn instances(self: &Arc<Self>, n: usize) -> Vec<Arc<Jobs>> {
            let all: Vec<Arc<Jobs>> = (0..n).map(|_| queue()).collect();
            for jobs in &all {
                jobs.connect(Arc::clone(self) as Arc<dyn Bus>);
            }
            *self.0.lock() = all.iter().map(Arc::downgrade).collect();
            all
        }

        fn each(&self) -> Vec<Arc<Jobs>> {
            self.0
                .lock()
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect()
        }

        fn at(&self, instance: Uuid) -> Option<Arc<Jobs>> {
            self.each().into_iter().find(|j| j.instance == instance)
        }
    }

    #[async_trait]
    impl Bus for Fleet {
        async fn offer(&self, offer: &Offer) {
            for jobs in self.each() {
                jobs.offered(offer.clone());
            }
        }

        async fn claim(&self, owner: Uuid, person: &str, id: Uuid) -> bool {
            self.at(owner).is_some_and(|j| j.claimed(person, id))
        }

        async fn answer(&self, owner: Uuid, person: &str, id: Uuid, answer: &Answer) -> bool {
            self.at(owner)
                .is_some_and(|j| j.answer(person, id, answer.clone()))
        }
    }

    fn said(body: Value) -> Answer {
        Answer { ok: true, body }
    }

    /// Sarah's turn runs on one instance while Kim's Desk asks the other:
    /// the call is handed there, once, and its answer comes back.
    #[tokio::test]
    async fn a_call_queued_on_one_instance_is_handed_by_another_and_answered_through_it() {
        let fleet = Arc::new(Fleet::default());
        let [turn, desk, third] = <[Arc<Jobs>; 3]>::try_from(fleet.instances(3)).ok().unwrap();
        let j = job("speed");
        let id = j.id;
        let asking = tokio::spawn({
            let turn = Arc::clone(&turn);
            async move { turn.ask("kim", j, Duration::from_secs(5)).await }
        });
        let handed = desk.next("kim", Duration::from_secs(5)).await;
        assert_eq!(handed.iter().map(|j| j.id).collect::<Vec<_>>(), vec![id]);
        // Handed once: neither the instance it waits on nor a third hands it again.
        assert!(turn.next("kim", Duration::ZERO).await.is_empty());
        assert!(third.next("kim", Duration::ZERO).await.is_empty());
        // Another person can't answer it from anywhere.
        assert!(!desk.answer_anywhere("lee", id, said(json!({}))).await);
        assert!(
            desk.answer_anywhere("kim", id, said(json!({ "now": 0.85 })))
                .await
        );
        assert_eq!(asking.await.unwrap().unwrap().body["now"], 0.85);
        assert!(!desk.answer_anywhere("kim", id, said(json!({}))).await);
    }

    /// A Desk already waiting on another instance is woken by the offer.
    #[tokio::test]
    async fn a_desk_waiting_on_another_instance_is_woken_by_a_call() {
        let fleet = Arc::new(Fleet::default());
        let [turn, desk] = <[Arc<Jobs>; 2]>::try_from(fleet.instances(2)).ok().unwrap();
        let waiting = tokio::spawn({
            let desk = Arc::clone(&desk);
            async move { desk.next("kim", Duration::from_secs(5)).await }
        });
        tokio::task::yield_now().await;
        let j = job("speed");
        let id = j.id;
        let asking = tokio::spawn(async move { turn.ask("kim", j, Duration::from_secs(5)).await });
        let handed = waiting.await.unwrap();
        assert_eq!(handed.iter().map(|j| j.id).collect::<Vec<_>>(), vec![id]);
        assert!(desk.answer_anywhere("kim", id, said(json!({}))).await);
        assert!(asking.await.unwrap().is_ok());
    }

    /// A call that ended on its instance is not handed by another.
    #[tokio::test]
    async fn a_call_that_ended_is_not_handed_by_another_instance() {
        let fleet = Arc::new(Fleet::default());
        let [turn, desk] = <[Arc<Jobs>; 2]>::try_from(fleet.instances(2)).ok().unwrap();
        let ended = turn
            .ask("kim", job("speed"), Duration::from_millis(10))
            .await;
        assert!(ended.is_err());
        assert!(desk.next("kim", Duration::ZERO).await.is_empty());
    }

    /// Over a real NATS (`WORKFORCE_TEST_NATS_URL`), as two hub replicas.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_over_nats_hand_and_answer_a_call() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let (turn, desk) = (queue(), queue());
        turn.serve(async_nats::connect(&url).await.expect("connect"));
        desk.serve(async_nats::connect(&url).await.expect("connect"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let j = job("speed");
        let id = j.id;
        let asking = tokio::spawn({
            let turn = Arc::clone(&turn);
            async move { turn.ask("kim", j, Duration::from_secs(5)).await }
        });
        let handed = desk.next("kim", Duration::from_secs(5)).await;
        assert_eq!(handed.iter().map(|j| j.id).collect::<Vec<_>>(), vec![id]);
        assert!(turn.next("kim", Duration::ZERO).await.is_empty());
        assert!(
            desk.answer_anywhere("kim", id, said(json!({ "now": 0.85 })))
                .await
        );
        assert_eq!(asking.await.unwrap().unwrap().body["now"], 0.85);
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
            (
                j.kind.as_str(),
                j.agent.as_str(),
                j.session.as_deref(),
                &j.input
            ),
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
        use workforce_identity::sqlite::SqliteIdentityStore;
        use workforce_identity::store::{IdentityAndTeamStore as _, IdentityStore};
        use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};

        struct Hub {
            app: Router,
            state: Arc<GatewayState>,
            jobs: Arc<Jobs>,
            jwt: crate::jwt::JwtConfig,
            ann: Identity,
            ann_desk: String,
            ann_desk_id: String,
            /// A second computer of Ann's.
            ann_laptop: String,
            ann_phone: String,
            ann_mcp: String,
            bob_desk: String,
        }

        fn hub() -> Hub {
            hub_with(None)
        }

        /// [`hub`], its people kept in a file at `people_at` when given.
        fn hub_with(people_at: Option<&std::path::Path>) -> Hub {
            let (mut fx, devices) = fixture_with_devices(false);
            if let Some(path) = people_at {
                let people = Arc::new(SqliteIdentityStore::new(path).unwrap());
                fx.tokens = Arc::clone(&people).as_remote_mcp_token_store();
                fx.identities = people;
            }
            let people = Arc::clone(&fx.identities) as Arc<dyn IdentityStore>;
            let mut ann = Identity::new("Ann", IdentityRole::Member);
            let mut bob = Identity::new("Bob", IdentityRole::Member);
            fx.identities.create(&ann).unwrap();
            fx.identities.create(&bob).unwrap();
            let (desk, ann_desk) = pair_device(&fx, &devices, &mut ann, "Ann's Mac");
            let (_, ann_laptop) = pair_device(&fx, &devices, &mut ann, "Ann's laptop");
            let (_, ann_phone) = pair_device_as(&fx, &devices, &mut ann, "Ann's phone", "ios");
            let (_, bob_desk) = pair_device(&fx, &devices, &mut bob, "Bob's Mac");
            let ann_mcp = issue(&fx, &ann, TokenShape::default());
            let jwt =
                crate::jwt::JwtConfig::new("a-test-secret-of-at-least-32-bytes!!".into(), 3600)
                    .unwrap();
            let state = Arc::new(GatewayState {
                jwt_config: Some(jwt.clone()),
                identity_store: Some(people),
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
                ann_desk_id: desk.id,
                ann_laptop,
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

        /// An ask for calls held open at `app`, as `bearer`.
        fn ask_held(
            app: &Router,
            bearer: &str,
        ) -> tokio::task::JoinHandle<(StatusCode, Vec<Uuid>)> {
            tokio::spawn(asked(app.clone(), bearer.to_string(), 20))
        }

        /// What `app` answers `bearer` asking for calls: the status, and the
        /// ids of the calls handed.
        async fn asked(app: Router, bearer: String, wait: u64) -> (StatusCode, Vec<Uuid>) {
            let req = Request::builder()
                .uri(format!("{}?wait={wait}", ERRAND.path))
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(req).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), MOST_ANSWER)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            let handed: Vec<Job> = serde_json::from_value(body["jobs"].clone()).unwrap_or_default();
            (status, handed.iter().map(|j| j.id).collect())
        }

        /// Queues a call for Ann on `on`, and returns its id once it waits.
        async fn call_for_ann(hub: &Hub, on: &Arc<Jobs>) -> Uuid {
            let (on, ann, j) = (Arc::clone(on), hub.ann.id.to_string(), job("propose"));
            let id = j.id;
            tokio::spawn(async move { on.ask(&ann, j, Duration::from_secs(10)).await });
            tokio::time::sleep(Duration::from_millis(20)).await;
            id
        }

        /// Whether call `id` still waits on `on` to be handed.
        fn still_queued(on: &Jobs, id: Uuid) -> bool {
            let inner = on.inner.lock();
            inner.queued.values().flatten().any(|j| j.id == id)
                && inner.waiting.get(&id).is_some_and(|w| !w.taken)
        }

        /// Lets a held ask get to its wait, or answer if it is going to.
        async fn settle() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        #[derive(Debug, Clone, Copy)]
        enum Change {
            Revoked,
            Unlinked,
            Suspended,
        }

        impl Hub {
            fn change(&self, change: Change) {
                let people = self.state.identity_store.as_ref().unwrap();
                match change {
                    Change::Revoked => {
                        let pairing = self.state.device_pairing.as_ref().unwrap();
                        pairing.revoke(&self.ann_desk_id).unwrap();
                    }
                    Change::Unlinked => {
                        let changed = people.change_links(self.ann.id, &|links| {
                            links.retain(|_, id| *id != self.ann_desk_id);
                        });
                        assert!(changed.unwrap());
                    }
                    Change::Suspended => self.set_status(IdentityStatus::Suspended),
                }
            }

            fn set_status(&self, status: IdentityStatus) {
                let mut ann = self.ann.clone();
                ann.status = status;
                let people = self.state.identity_store.as_ref().unwrap();
                people.update(&ann).unwrap();
            }
        }

        const CHANGES: [(Change, StatusCode); 3] = [
            (Change::Revoked, StatusCode::UNAUTHORIZED),
            (Change::Unlinked, StatusCode::UNAUTHORIZED),
            (Change::Suspended, StatusCode::FORBIDDEN),
        ];

        /// A Desk waits on one instance, is no longer Ann's by the time a
        /// call comes, queued there or offered by another instance, and is
        /// refused; her other computer is handed the call.
        #[tokio::test]
        async fn a_waiting_desk_is_checked_again_before_it_is_handed_a_call() {
            for (change, refusal) in CHANGES {
                for offered in [false, true] {
                    let hub = hub();
                    let fleet = Arc::new(Fleet::default());
                    let [turn, desk] = <[Arc<Jobs>; 2]>::try_from(fleet.instances(2)).ok().unwrap();
                    let on = if offered { &turn } else { &desk };
                    let app = router(Arc::clone(&hub.state), Arc::clone(&desk));
                    let waiting = ask_held(&app, &hub.ann_desk);
                    settle().await;
                    hub.change(change);
                    settle().await;
                    assert!(!waiting.is_finished(), "{change:?}");

                    let id = call_for_ann(&hub, on).await;
                    let (status, handed) = waiting.await.unwrap();
                    assert_eq!((status, handed), (refusal, vec![]), "{change:?} {offered}");
                    assert!(still_queued(on, id), "{change:?} {offered}");

                    if matches!(change, Change::Suspended) {
                        hub.set_status(IdentityStatus::Active);
                    }
                    let other = asked(app, hub.ann_laptop.clone(), 0).await;
                    assert_eq!(other, (StatusCode::OK, vec![id]), "{change:?} {offered}");
                }
            }
        }

        #[tokio::test]
        async fn a_desk_still_linked_is_handed_a_call_as_it_comes() {
            let hub = hub();
            let waiting = ask_held(&hub.app, &hub.ann_desk);
            settle().await;
            let id = call_for_ann(&hub, &hub.jobs).await;
            let answered = tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .expect("handed without waiting out the hold");
            assert_eq!(answered.unwrap(), (StatusCode::OK, vec![id]));
        }

        #[tokio::test]
        async fn a_call_stays_queued_while_who_is_asking_cannot_be_read() {
            let data = tempfile::tempdir().unwrap();
            let file = data.path().join("people.db");
            let hub = hub_with(Some(&file));
            let sign_in = hub.sign_in(&hub.ann);
            for bearer in [&hub.ann_desk, &sign_in] {
                let waiting = ask_held(&hub.app, bearer);
                settle().await;
                let db = rusqlite::Connection::open(&file).unwrap();
                let rename = |from: &str, to: &str| {
                    let sql = format!("ALTER TABLE {from} RENAME TO {to}");
                    db.execute_batch(&sql).unwrap();
                };
                rename("identities", "identities_away");
                settle().await;
                assert!(!waiting.is_finished());

                let id = call_for_ann(&hub, &hub.jobs).await;
                let (status, handed) = waiting.await.unwrap();
                assert_eq!((status, handed), (StatusCode::SERVICE_UNAVAILABLE, vec![]));
                assert!(still_queued(&hub.jobs, id));

                rename("identities_away", "identities");
                let after = asked(hub.app.clone(), bearer.clone(), 0).await;
                assert_eq!(after, (StatusCode::OK, vec![id]));
            }
        }
    }
}
