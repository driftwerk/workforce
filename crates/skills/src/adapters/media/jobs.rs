//! Something made by a job at the provider, which takes minutes and is
//! charged for, so it outlives the turn, and the hub, that asked for it.
//!
//! Only [`start`] sends one, once, in a task of its own that first writes it
//! down. Whatever follows a job is given a [`Watcher`], which can only read.
//! The hub keeps the jobs ([`Jobs`]) and follows them; with nowhere to keep
//! one, none is sent.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{bail, eyre, Result};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use uuid::Uuid;
use workforce_agent::artifacts::ArtifactId;
use workforce_agent::runner::SessionContext;
use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::turn_journal::ToolCall;
use workforce_common::channels::desk::DeskTarget;

use super::account::{Access, Trouble};
use super::download::Unfetched;
use super::ledger::REMEMBERED;
use super::stage::{self, Media};
use super::Kind;

/// The longest a request that starts a job may take.
pub const PATIENCE: Duration = Duration::from_secs(150);
/// How long after it was written down a job with no answer counts as lost:
/// longer than its request may take and its answer be saved.
pub const LOST_AFTER: Duration = Duration::from_secs(300);

/// The conversation a job was asked for in, for what comes of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// The Slack channel, thread and workspace, when it was asked there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desk: Option<DeskTarget>,
    /// Whose Desk conversation it is, when not the person's own id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desk_owner: Option<String>,
    /// Nobody would read what is posted there, so whatever the person must
    /// hear goes to their own chat.
    #[serde(default)]
    pub unread: bool,
}

impl Place {
    fn of(turn: &SessionContext, person: &str) -> Self {
        let said = |v: &Option<String>| v.clone().filter(|v| !v.is_empty());
        let desk = turn.desk.as_ref();
        let mut place = Self {
            session: said(&turn.id),
            scope: said(&turn.artifact_scope),
            channel: said(&turn.channel_id),
            thread: said(&turn.thread_id),
            workspace: said(&turn.workspace_id),
            desk: desk.map(|d| d.target.clone()),
            desk_owner: desk.map(|d| d.owner.clone()).filter(|o| o != person),
            unread: false,
        };
        place.unread = place.is_unread(turn);
        place
    }

    /// Whether nobody would read what is posted there. A turn no person
    /// started (a scheduled job's, a workflow's, a sub-agent's) has a session
    /// of its own that nobody opens, so it needs a channel or a Desk
    /// conversation it answers to.
    fn is_unread(&self, turn: &SessionContext) -> bool {
        let a_persons = turn.chat && turn.automated_origin.is_none();
        let chat = self.session.is_some() && a_persons;
        !chat && self.channel.is_none() && self.desk.is_none()
    }
}

/// A job about to be sent. It holds no key and none of the words asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewJob {
    /// The person it is made for, and the agent that asked.
    pub person: String,
    pub agent: String,
    /// The connector, the account's name on it and where that is reached.
    pub service: String,
    pub account: String,
    pub region: String,
    /// A digest of the account's key.
    pub key_print: String,
    /// What tells this request from every other
    /// ([`ledger::print_of`](super::ledger::print_of)).
    pub print: String,
    pub tool: String,
    pub model: String,
    /// What to name the file by.
    pub stem: String,
    /// Whether what is made is shown in the conversation.
    pub deliver: bool,
    pub place: Place,
}

/// A job written down: its id, and the token that saves what came of
/// sending it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Begun {
    pub id: Uuid,
    pub token: Uuid,
}

/// What came of writing a job down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Down {
    /// It may be sent.
    Ours(Begun),
    /// The same one was down already, as job `id` since `sent`, and so must
    /// not be sent.
    Before { id: Uuid, sent: DateTime<Utc> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Written down; its request is about to be sent, or on its way.
    Submitting,
    /// The provider's id for it is saved.
    Submitted,
    /// What it made is kept as an artifact.
    Made,
    Failed,
    /// It may have been started, and charged for; there is no id to ask by.
    Unknown,
}

impl State {
    pub const ALL: [State; 5] = [
        State::Submitting,
        State::Submitted,
        State::Made,
        State::Failed,
        State::Unknown,
    ];

    pub fn word(self) -> &'static str {
        match self {
            State::Submitting => "submitting",
            State::Submitted => "submitted",
            State::Made => "made",
            State::Failed => "failed",
            State::Unknown => "unknown",
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, State::Submitting | State::Submitted)
    }
}

/// The artifact a job's file is kept as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Made {
    pub id: String,
    pub mime: String,
    pub filename: String,
    pub bytes: u64,
}

/// Where a job stands, for whoever asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub state: State,
    pub model: String,
    pub account: String,
    pub made: Option<Made>,
    /// Why it failed, or isn't known, or can't be checked now.
    pub why: Option<String>,
}

/// Where jobs are kept: once for every instance of the hub.
#[async_trait]
pub trait Jobs: Send + Sync {
    /// Writes `job` down before it is sent, unless the same one is down
    /// already. Nothing gets past that.
    async fn begin(&self, job: &NewJob) -> Result<Down>;

    /// Its request was taken: the provider calls it `provider_id`. It holds
    /// however late it comes.
    async fn accepted(&self, job: Begun, provider_id: &str) -> Result<()>;

    /// Its request came to nothing (`failed`), or nobody knows what it came
    /// to. `told` says the person hears it from the turn that asked.
    async fn unsent(&self, job: Begun, failed: bool, why: &str, told: bool) -> Result<()>;

    /// The job `id`, asked for by `person` through `agent`.
    async fn standing(&self, id: Uuid, person: &str, agent: &str) -> Result<Option<Standing>>;
}

static INSTALLED: OnceLock<Arc<dyn Jobs>> = OnceLock::new();

/// Sets where the process keeps its jobs, once.
pub fn install(jobs: Arc<dyn Jobs>) {
    let _ = INSTALLED.set(jobs);
}

tokio::task_local! {
    /// Where a test keeps its jobs.
    pub static JOBS: Arc<dyn Jobs>;
}

pub fn jobs() -> Result<Arc<dyn Jobs>> {
    JOBS.try_with(Arc::clone)
        .ok()
        .or_else(|| INSTALLED.get().cloned())
        .ok_or_else(|| eyre!("this hub has no database to follow a job in, so nothing was sent"))
}

/// Sends the request that starts a job, once, and gives the provider's id
/// for it.
pub type Submit = fn(Access, Value) -> BoxFuture<'static, Result<String, Trouble>>;

/// A job ready to send: everything that could be refused here has been.
pub struct Planned {
    pub access: Access,
    pub model: String,
    pub body: Value,
    /// What the provider publishes that leaving something out of `body`
    /// means. Only for telling requests apart: it isn't sent.
    pub usual: Value,
    /// What was asked, to name the file by when it has no title.
    pub asked: String,
    pub send: Submit,
}

/// Writes down and sends what was `planned` for `tool`, in a task of its
/// own, so a turn stopped meanwhile leaves no request unaccounted for.
pub async fn start(
    planned: Planned,
    tool: &str,
    print: String,
    stem: String,
    deliver: bool,
) -> Result<Value> {
    let turn = SessionContext::capture();
    let person = turn
        .user_id
        .clone()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| eyre!("nobody is asking for this, so nothing was sent"))?;
    let place = Place::of(&turn, &person);
    if deliver && place.unread {
        bail!(
            "there is no conversation here for a person to get the result in, so nothing was \
             sent. Ask for it from a chat, or pass `deliver`: false and fetch it by its job"
        );
    }
    let access = &planned.access;
    let job = NewJob {
        agent: stage::current_agent()?,
        service: access.service.id.to_string(),
        account: access.account.clone(),
        region: access.region().to_string(),
        key_print: access.key_print(),
        print,
        tool: tool.to_string(),
        model: planned.model.clone(),
        stem,
        deliver,
        place,
        person,
    };
    let kept = jobs()?;
    let (tell, told) = oneshot::channel();
    let call = ToolCall::current();
    tokio::spawn(run(kept, job, planned, call, tell));
    told.await
        .unwrap_or_else(|_| Err(Trouble::Unclear("The request was cut off".into()).into()))
}

async fn run(
    jobs: Arc<dyn Jobs>,
    job: NewJob,
    planned: Planned,
    call: Option<ToolCall>,
    tell: oneshot::Sender<Result<Value>>,
) {
    let begun = match jobs.begin(&job).await {
        Ok(Down::Ours(begun)) => begun,
        Ok(Down::Before { id, sent }) => {
            let _ = tell.send(Err(eyre!(
                "This same request was sent at {}, as job {id}, and is still being made or may \
                 have been made and charged for, so it wasn't sent again. {}.status says where \
                 it stands. Unless it is still being made then, it can be asked for again after \
                 {}. Tell the person, and that the usage page of the account '{}' shows whether \
                 it was charged for: they should look there first. Asking in other words, or \
                 with other settings, is a new request, charged for again: do that only if they \
                 say so.",
                sent.format("%Y-%m-%d %H:%M UTC"),
                job.service,
                // A minute on, as the seconds aren't said.
                (sent + REMEMBERED + Duration::from_secs(60)).format("%Y-%m-%d %H:%M UTC"),
                job.account,
            )));
            return;
        }
        Err(e) => {
            let _ = tell.send(Err(eyre!(
                "nothing was sent, as it couldn't be written down first: {e:#}"
            )));
            return;
        }
    };
    let id = begun.id;
    // In the turn's own record too, so that a turn taken up again after a
    // restart is told of the job, whatever words it would use next.
    if let Some(call) = call {
        let plan = json!({ "account": job.account, "job": id, "deliver": job.deliver });
        if let Err(e) = call.pending(&job.tool, plan).await {
            let why = "nothing was sent, as it couldn't be written down first";
            let save = || jobs.unsent(begun, true, why, true);
            if !saved_and_told(save, tell, Err(eyre!("{why}: {e:#}"))).await {
                tracing::error!(job = %id, "a job that wasn't sent still holds its request back");
            }
            return;
        }
    }
    match (planned.send)(planned.access, planned.body).await {
        Ok(provider_id) => {
            let answer = json!({
                "job": id,
                "state": State::Submitted.word(),
                "model": job.model,
                "workspace": job.account,
                "note": match job.deliver {
                    true => "It is being made, which takes minutes. It arrives in this \
                             conversation by itself: don't wait for it or ask for it again.",
                    false => "It is being made, which takes minutes. It isn't shown when it is \
                              done: ask for its state with the job's id to get its artifact id.",
                },
            });
            let save = || jobs.accepted(begun, &provider_id);
            if !saved_and_told(save, tell, Ok(answer)).await {
                tracing::error!(job = %id, provider_job = %provider_id, "a paid job's id could not be saved");
            }
        }
        Err(e) => {
            let failed = !matches!(e, Trouble::Unclear(_));
            let why = e.said();
            // A turn that was stopped hears nothing: the person is told
            // where they asked instead. So are they of money that may have
            // been spent by a turn whose own words nobody reads.
            let heard = !tell.is_closed() && (failed || !job.place.unread);
            let save = || jobs.unsent(begun, failed, &why, heard);
            if !saved_and_told(save, tell, Err(e.into())).await {
                tracing::error!(job = %id, "how a job's request ended could not be saved");
            }
        }
    }
}

const QUICK_TRIES: u32 = 3;
const PATIENT_TRIES: u32 = 180;

/// Whether `save` took, with the turn given its `answer` meanwhile: it isn't
/// kept waiting on a database that is away, and the save is tried on without
/// it.
async fn saved_and_told<F>(
    save: impl Fn() -> F,
    tell: oneshot::Sender<Result<Value>>,
    answer: Result<Value>,
) -> bool
where
    F: std::future::Future<Output = Result<()>>,
{
    let kept = saved(QUICK_TRIES, Duration::from_millis(500), &save).await;
    let _ = tell.send(answer);
    kept || saved(PATIENT_TRIES, Duration::from_secs(10), &save).await
}

/// Whether `save` took, tried up to `tries` times, `apart` from each other.
async fn saved<F>(tries: u32, apart: Duration, save: impl Fn() -> F) -> bool
where
    F: std::future::Future<Output = Result<()>>,
{
    for tried in 1..=tries {
        match save().await {
            Ok(()) => return true,
            Err(e) => {
                tracing::warn!(tried, error = %format!("{e:#}"), "saving a paid job");
            }
        }
        if tried < tries {
            tokio::time::sleep(apart).await;
        }
    }
    false
}

/// The longest a call may wait for a job to end.
const MAX_WAIT: Duration = Duration::from_secs(60);
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// Where the caller's own job `input.job` stands, waiting up to
/// `input.wait_secs` for it to end.
pub async fn status(input: Value) -> Result<Value> {
    let id = input["job"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .ok_or_else(|| eyre!("'job' is the id the job was started with"))?;
    let turn = SessionContext::capture();
    let person = turn.user_id.unwrap_or_default();
    let agent = stage::current_agent()?;
    let jobs = jobs()?;
    let wait = Duration::from_secs(input["wait_secs"].as_u64().unwrap_or(0)).min(MAX_WAIT);
    let until = tokio::time::Instant::now() + wait;
    loop {
        let standing = jobs
            .standing(id, &person, &agent)
            .await?
            .ok_or_else(|| eyre!("there is no job {id} of yours here"))?;
        if !standing.state.is_open() || tokio::time::Instant::now() + LOOK_EVERY > until {
            return Ok(described(id, &standing));
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

fn described(id: Uuid, standing: &Standing) -> Value {
    let made = standing.made.as_ref().and_then(|m| {
        let id = ArtifactId::parse(&m.id).ok()?;
        Some(workforce_agent::artifacts::download_marker(
            &id,
            &m.mime,
            &m.filename,
            m.bytes,
        ))
    });
    let mut out = json!({
        "job": id,
        "state": standing.state.word(),
        "model": standing.model,
        "workspace": standing.account,
    });
    if let Some(made) = made {
        out["files"] = json!([made]);
        out["note"] = json!(
            "Pass its artifact_id to compose_video, trim_video or messaging.send_file. It is \
             kept for a day."
        );
    }
    if let Some(why) = &standing.why {
        // The provider's words, often.
        out["why"] = json!(wrap_external_content(why, "media job").wrapped_content);
    }
    out
}

/// What a provider says of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Look {
    /// Still being made, or nothing that says it ended.
    Waiting,
    /// Made, and `at` when, if it says: the address to fetch it from, which
    /// it gives for a while. Never kept.
    Made {
        url: Option<String>,
        at: Option<DateTime<Utc>>,
    },
    /// It ended with nothing made, in the provider's words.
    Ended(String),
}

/// Reads a job at its provider and fetches what it made. It has no way to
/// start one.
pub struct Watcher {
    access: Access,
    look: for<'a> fn(&'a Access, &'a str) -> BoxFuture<'a, Result<Look, Trouble>>,
    kind: Kind,
}

impl Watcher {
    pub(crate) fn new(
        access: Access,
        kind: Kind,
        look: for<'a> fn(&'a Access, &'a str) -> BoxFuture<'a, Result<Look, Trouble>>,
    ) -> Self {
        Self { access, look, kind }
    }

    /// How the job the provider calls `id` stands. No trouble asking says
    /// that the job failed.
    pub async fn look(&self, id: &str) -> Result<Look, Trouble> {
        (self.look)(&self.access, id).await
    }

    pub async fn fetch(&self, url: &str) -> Result<Media, Unfetched> {
        self.access.net.files.try_fetch(url, self.kind).await
    }

    /// A digest of the key it reads with.
    pub fn key_print(&self) -> String {
        self.access.key_print()
    }
}
