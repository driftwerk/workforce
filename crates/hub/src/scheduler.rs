use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use tokio::sync::RwLock;
use tracing::{error, info, warn};
use uuid::Uuid;

use workforce_common::channels::OutboundMessage;
use workforce_common::subscription::{is_automated_source, Payer};

pub(crate) use crate::hub_core::origins::{automated_origin, descending_from};
use crate::hub_core::reminders::{Reminder, ReminderPlan};
pub(crate) use crate::hub_core::schedules::continues_conversation;
pub(crate) use crate::hub_core::schedules::{cron_next_run, next_run_time};
pub use crate::hub_core::schedules::{
    runs_per_day, DeliveryTarget, EditRefused, JobEdit, JobPayload, JobRunRecord, Outcomes,
    RecurringCost, RunsOf, RunsOwned, Schedule, ScheduledJob, SessionMode, OWNER_TOKEN_EDITOR,
    VISIBILITY_GLOBAL, VISIBILITY_PRIVATE,
};
use crate::serve::AgentService;
use workforce_common::channels::desk::{DeliveryKind, DeskPlace, DeskTarget, DESK_CHANNEL};
use workforce_core::alarm::Alarm;

use crate::desk_surface::Delivery;

/// `text`, a firing of `job`, delivered as `kind` to ring on Desk as the
/// job sets.
fn fired(job: &ScheduledJob, kind: DeliveryKind, text: impl Into<String>) -> Delivery {
    Delivery::fired(kind, text, job.desk_alarm())
}

/// An agent turn's `text` for `job`'s Desk conversation: its answer rings as
/// the job sets, a stopped run's notice is only told.
fn turn_delivery(job: &ScheduledJob, text: &str, answered: bool) -> Delivery {
    if answered {
        fired(job, DeliveryKind::Job, text)
    } else {
        Delivery::text(DeliveryKind::Job, text)
    }
}

/// The Slack channel `job` names for its result, if it names one.
fn named_channel(job: &ScheduledJob) -> Option<&str> {
    match &job.payload {
        JobPayload::AgentTurn { channel_id, .. } | JobPayload::SystemEvent { channel_id, .. } => {
            channel_id.as_deref().filter(|c| !c.is_empty())
        }
        _ => None,
    }
}

/// `user_id`'s Slack id, when they have one linked.
fn slack_user(service: &AgentService, user_id: &str) -> Option<String> {
    Some(service.resolve_platform_user_id(user_id)).filter(|s| !s.is_empty())
}

/// Send `text` to `user_id`'s Slack DM with `service`'s agent.
pub(crate) async fn slack_dm(
    service: &AgentService,
    user_id: &str,
    text: String,
) -> eyre::Result<()> {
    let slack_uid = slack_user(service, user_id)
        .ok_or_else(|| eyre::eyre!("'{user_id}' has no linked Slack id"))?;
    let text = workforce_common::financial::masked_text(&text);
    let registry = service.surface_registry.read().await;
    let (surface, dm_channel) = registry
        .resolve_user_dm(
            "slack",
            &slack_uid,
            workforce_common::channels::ChannelHint::default(),
        )
        .await?;
    surface
        .send_message(&OutboundMessage {
            channel: dm_channel,
            text,
            thread_id: None,
            username: None,
            icon_url: None,
            blocks: None,
            outside: false,
        })
        .await?;
    Ok(())
}

/// The Desk conversation `job` was made in, which its output goes to unless
/// it names a Slack channel of its own.
pub(crate) fn desk_target(
    job: &ScheduledJob,
) -> Option<&workforce_common::channels::desk::DeskTarget> {
    job.deliver_to
        .as_ref()
        .and_then(DeliveryTarget::desk_target)
        .filter(|_| named_channel(job).is_none())
}

/// The id of the hub's own job `key` for `person`: its stable marker, so a
/// rename by the person never loses it, nor makes a second.
fn hub_job_id(key: &str, person: &str) -> String {
    format!("hub:{key}:{person}")
}

/// Refuses to make, change or run a job from a
/// [talk](workforce_agent::talk): its run would be no part of the talk.
fn held_to_a_talk() -> Result<(), String> {
    workforce_agent::talk::lasting_refusal().map_or(Ok(()), |why| Err(why.into()))
}

/// Why `job` may not stand as it is: one that reads the person's bank
/// answers only in their own Desk conversation and holds nothing beside it
/// but reads ([`crate::personal_access::job_refusal`]), however it was made
/// (the scheduler tool, the REST endpoints, a hub's own).
fn personal_refusal(job: &ScheduledJob) -> Option<&'static str> {
    let JobPayload::AgentTurn { tools, .. } = &job.payload else {
        return None;
    };
    crate::personal_access::job_refusal(tools.as_deref().unwrap_or_default(), desk_target(job))
}

/// The row in its owner's History of `job`'s firing at `now`: for a firing
/// that is due, the same until its run is counted, so one made again (after
/// a restart, or on another replica) keeps the one row; for one run before
/// it is due, a row of its own.
fn firing_id(job: &ScheduledJob, now: DateTime<Utc>) -> Uuid {
    job.next_run
        .filter(|due| *due <= now)
        .map_or_else(Uuid::new_v4, |due| {
            Uuid::new_v5(
                &Uuid::NAMESPACE_OID,
                format!(
                    "reminder:{}:{}:{}",
                    job.id,
                    job.run_count,
                    due.timestamp_micros()
                )
                .as_bytes(),
            )
        })
}

/// Whether `job`'s output goes to the Desk conversation it was made in.
fn desk_targeted(job: &ScheduledJob) -> bool {
    desk_target(job).is_some()
}

/// [`ScheduledJob::edited_by`] for a save through the scheduler tool in a
/// turn that names nobody.
pub const UNIDENTIFIED_EDITOR: &str = "tool:unidentified";

/// Normalise a caller identity for the owner-scope predicates below: an empty
/// string is treated as "no identity" so it can never match an empty/absent
/// owner. Mirrors `current_identity_id()`'s `filter(|u| !u.is_empty())`.
fn normalise_caller(caller_id: Option<&str>) -> Option<&str> {
    caller_id.filter(|c| !c.is_empty())
}

/// Whether `caller_id` may *see* `job` in a listing. Pure mirror of the
/// gateway's `schedule_visible` (`gateway.rs`): admin, owner, or a non-reminder
/// global job. Fail-closed: an absent/empty `caller_id` and non-admin sees only
/// non-reminder global jobs.
pub(crate) fn schedule_visible_to(
    job: &ScheduledJob,
    caller_id: Option<&str>,
    is_admin: bool,
) -> bool {
    let caller_id = normalise_caller(caller_id);
    is_admin
        || job.owner().is_some_and(|o| caller_id == Some(o))
        || (!job.is_reminder && job.effective_visibility() == VISIBILITY_GLOBAL)
}

/// Whether `caller_id` may *mutate* `job` (remove / run / read history). Pure
/// mirror of the gateway's `authorize_schedule_mutation`: admin or owner only —
/// a global job is visible to everyone but writable only by its owner.
/// Fail-closed: an absent/empty `caller_id` and non-admin can never mutate.
pub(crate) fn schedule_mutable_by(
    job: &ScheduledJob,
    caller_id: Option<&str>,
    is_admin: bool,
) -> bool {
    let caller_id = normalise_caller(caller_id);
    is_admin || job.owner().is_some_and(|o| caller_id == Some(o))
}

/// The note on a run of a pinned job the agent's `[scheduler]` config ran
/// fresh.
pub const RAN_FRESH_BY_POLICY: &str =
    "ran in a fresh session: this agent's config does not let recurring jobs pin one";

/// What the run record of a slot skipped at the workflow's concurrency cap
/// opens with.
pub const SKIPPED_PREFIX: &str = "skipped:";

/// The last `n` of `runs`, oldest first, classified.
pub fn outcomes<'a>(runs: impl IntoIterator<Item = &'a JobRunRecord>, n: usize) -> Outcomes {
    let runs: Vec<&JobRunRecord> = runs.into_iter().collect();
    runs[runs.len().saturating_sub(n)..]
        .iter()
        .fold(Outcomes::default(), |tally, run| {
            let considered = tally.considered + 1;
            match (run.success, run.output.starts_with(SKIPPED_PREFIX)) {
                (true, true) => Outcomes {
                    considered,
                    skipped: tally.skipped + 1,
                    ..tally
                },
                (true, false) => Outcomes {
                    considered,
                    started: tally.started + 1,
                    ..tally
                },
                (false, _) => Outcomes {
                    considered,
                    failed: tally.failed + 1,
                    ..tally
                },
            }
        })
}

/// Messaging context captured during an agent run: (channel_id, thread_id).
/// Per-session messaging context, keyed by session_key.
type MessagingContexts = HashMap<String, (String, Option<String>)>;

/// Consecutive delivery/run failures after which a recurring job disables.
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// Who a job created now belongs to: the person the turn runs as; the agent
/// itself (`agent:{agent_id}`) for a turn from an automated source
/// (`heartbeat`, `scheduler`, …), so the job runs as the agent rather than
/// as a sentinel; any other background principal (`system`, `system:*`,
/// `agent:*`), an unidentified or an outside caller as it is; nobody when no
/// identity is in scope. An outside caller (a game player) is never promoted
/// to the agent.
fn creator_of(payer: Payer, agent_id: &str) -> Option<String> {
    match payer {
        Payer::Person(person) => Some(person.to_string()),
        Payer::Background(id) if is_automated_source(&id) => Some(format!("agent:{agent_id}")),
        Payer::Background(id) | Payer::Unidentified(id) | Payer::External(id) => Some(id),
        Payer::Unset => None,
    }
}

/// Whether a job belongs to a person (or an agent acting for one) rather
/// than the system. System sentinels (`system:consolidation`, …) register
/// code-owned cadences and are exempt from the interval floor and job caps.
fn is_owned(creator: Option<&str>) -> bool {
    creator.is_some_and(|c| !c.starts_with("system:"))
}

/// The origin a run of a job that isn't its person's own ([`is_own`])
/// carries.
pub(crate) const ON_BEHALF_ORIGIN: &str = "scheduler-on-behalf";

/// Whether a job is its run-as person's own: they created it to run as
/// themselves and nobody else has changed it since
/// ([`ScheduledJob::edited_by`]). Who may read its history is theirs to
/// choose, as where they post from their own conversation is.
pub(crate) fn is_own(job: &ScheduledJob) -> bool {
    job.creator_identity_id
        .as_deref()
        .filter(|creator| !creator.is_empty())
        .is_some_and(|creator| {
            job.effective_run_as_identity() == Some(creator)
                && job
                    .edited_by
                    .as_deref()
                    .is_none_or(|editor| editor == creator)
        })
}

/// Who is in charge of a run of `job`, among `jobs`: the person it runs as
/// when the job is their own ([`is_own`]) and so is every job continuing the
/// same session, whose runs it replays. What the job posts, and where, is
/// that person's decision, as in their own conversation.
fn run_author(job: &ScheduledJob, jobs: &[ScheduledJob]) -> crate::serve::RunAuthor {
    let alone = job.pinned_session().is_none_or(|session| {
        jobs.iter()
            .filter(|other| other.pinned_session().as_ref() == Some(&session))
            .all(is_own)
    });
    if is_own(job) && alone {
        crate::serve::RunAuthor::Principal
    } else {
        crate::serve::RunAuthor::Other
    }
}

/// The session channel of one automated run of `id` from `source`, fresh per
/// fire so no run inherits another's transcript. Millisecond resolution keeps
/// a manual run apart from the scheduled tick it races. A scheduler run's
/// channel is also its cost records' `task_id`, which the job history joins on.
pub(crate) fn isolated_run_channel(source: &str, id: &str, at: DateTime<Utc>) -> String {
    format!("{source}:{id}:{}", at.timestamp_millis())
}

/// How often the leader releases the jobs a suspension holds whose person
/// was reactivated by a path that did not release them itself.
const HOLD_REVIEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// The fields of a stored job a run writes. `enabled`, the last, is among
/// them only when the run left the job switched off: a job its owner paused
/// on another instance while it ran stays paused.
/// What a reminder's edit in Desk writes.
const REMINDER_FIELDS: [&str; 9] = [
    "name",
    "payload",
    "schedule",
    "next_run",
    "enabled",
    "delivery_failures",
    "alarm",
    "reminder",
    "edited_by",
];

/// Why a reminder that goes off once can't be kept.
const PASSED: &str = "That time has passed: pick a time still to come";

/// Each job whose run ended in this hub, by id, for the reminders that
/// follow it on every agent's scheduler.
fn finished_runs() -> &'static tokio::sync::broadcast::Sender<String> {
    static FINISHED: OnceLock<tokio::sync::broadcast::Sender<String>> = OnceLock::new();
    FINISHED.get_or_init(|| tokio::sync::broadcast::channel(256).0)
}

/// Tell every scheduler that `job`'s run ended; a reminder's own going off
/// sets nothing off.
fn announce_finished(job: &ScheduledJob) {
    if !job.is_reminder {
        let _ = finished_runs().send(job.id.clone());
    }
}

const RUN_BOOKKEEPING: [&str; 5] = [
    "last_run",
    "next_run",
    "run_count",
    "delivery_failures",
    "enabled",
];

/// What every scheduler channel starts with, and the key minted for a pinned
/// job.
const JOB_SESSION_PREFIX: &str = "scheduler:";

/// Whether `channel` is a scheduler channel: the session a job keeps for
/// itself or for the person it runs as, or the one a single run was given.
pub(crate) fn is_job_session(channel: &str) -> bool {
    channel.starts_with(JOB_SESSION_PREFIX)
}

/// The scheduler runtime.
pub struct Scheduler {
    jobs: Arc<RwLock<Vec<ScheduledJob>>>,
    /// The bootstrap service this scheduler was built against. Jobs run
    /// against [`Self::service`], which prefers the owner once adopted.
    seed: Arc<AgentService>,
    owner: OnceLock<Weak<AgentService>>,
    /// Default timezone for cron evaluation when a job doesn't specify one.
    default_tz: Tz,
    /// The agent's workspace, where the file-backed job store keeps its
    /// jobs and logs its runs.
    data_dir: PathBuf,
    /// Per-session messaging context (channel_id, thread_id) keyed by session_key.
    /// Used as fallback when the LLM doesn't pass these to the scheduler tool.
    messaging_contexts: Arc<RwLock<MessagingContexts>>,
    /// When set, only execute jobs if this flag is true (leader election).
    /// Uses `OnceLock` for interior mutability — set after construction via
    /// `set_leader_flag()` without requiring `&mut self`.
    leader: OnceLock<Arc<AtomicBool>>,
    /// Voice announcement delivery, for jobs whose `deliver_to` names a
    /// voice bridge. Same late-set `OnceLock` shape as the leader flag.
    voice_announcer: OnceLock<Arc<crate::voice_announce::VoiceAnnouncer>>,
    /// The person's History, where each reminder that fires is kept. Same
    /// late-set `OnceLock` shape; unset where the hub keeps no History.
    notices: OnceLock<Arc<dyn crate::notices::NoticeStore>>,
    /// Ready gate — the scheduler skips `tick()` until this is true.
    /// Prevents jobs from firing before broadcast receivers (e.g. Slack)
    /// are fully initialised on startup; cleared again by [`Self::retire`].
    ready: Arc<AtomicBool>,
    /// The loop's shutdown token, stashed by [`Self::run`] so job arms can
    /// hand it to cancellable engines (the Claude Code consolidation run)
    /// and [`Self::retire`] can reap the loop.
    cancel: OnceLock<tokio_util::sync::CancellationToken>,
    /// Persistence backend, built lazily from `service.config` on first use
    /// (fail-closed: `load_jobs` propagates a backend that won't come up).
    store: tokio::sync::OnceCell<Arc<dyn crate::scheduler_store::JobStore>>,
    /// When the in-memory list was last refreshed from a shared store.
    last_store_refresh: std::sync::Mutex<Option<std::time::Instant>>,
    /// When the jobs a suspension holds were last checked for release.
    last_hold_review: std::sync::Mutex<Option<std::time::Instant>>,
    /// Held by a run in a pinned session, so a job fired by hand while its
    /// scheduled run is going waits for it instead of joining its session.
    /// Between instances the session's turn claim holds the same line.
    pinned_run: tokio::sync::Mutex<()>,
    /// The jobs whose runs ended in this hub, heard from every scheduler,
    /// for the reminders here that follow them.
    finished: std::sync::Mutex<tokio::sync::broadcast::Receiver<String>>,
}

impl Scheduler {
    pub fn new(service: Arc<AgentService>) -> Self {
        Self::new_with_timezone(service, chrono_tz::UTC)
    }

    /// Create a scheduler with a specific default timezone.
    pub fn new_with_timezone(seed: Arc<AgentService>, default_tz: Tz) -> Self {
        // Per-agent job store under the agent's workspace, so each agent's
        // scheduler owns its own `jobs.json` and they never collide on names.
        let data_dir = seed.workspace.clone();
        Self {
            jobs: Arc::new(RwLock::new(Vec::new())),
            seed,
            owner: OnceLock::new(),
            default_tz,
            data_dir,
            messaging_contexts: Arc::new(RwLock::new(HashMap::new())),
            leader: OnceLock::new(),
            voice_announcer: OnceLock::new(),
            notices: OnceLock::new(),
            ready: Arc::new(AtomicBool::new(false)),
            cancel: OnceLock::new(),
            store: tokio::sync::OnceCell::new(),
            last_store_refresh: std::sync::Mutex::new(None),
            last_hold_review: std::sync::Mutex::new(None),
            pinned_run: tokio::sync::Mutex::new(()),
            finished: std::sync::Mutex::new(finished_runs().subscribe()),
        }
    }

    /// Adopt the scheduler into the service that registers its tools. Weak,
    /// since the owner holds the scheduler.
    pub fn set_owner(&self, owner: Weak<AgentService>) {
        if self.owner.set(owner).is_err() {
            warn!("Scheduler owner already set");
        }
    }

    /// Set the voice announcer so jobs created from a voice bridge can be
    /// spoken back on it. Same `&self`/`OnceLock` shape as the leader flag;
    /// never set in deployments without a gateway (tests, CLI).
    pub fn set_voice_announcer(&self, announcer: Arc<crate::voice_announce::VoiceAnnouncer>) {
        if self.voice_announcer.set(announcer).is_err() {
            warn!("Voice announcer already set");
        }
    }

    /// What speaks on a voice bridge, once the gateway set it.
    pub(crate) fn voice_announcer(&self) -> Option<&Arc<crate::voice_announce::VoiceAnnouncer>> {
        self.voice_announcer.get()
    }

    /// Set the store each reminder that fires is kept in, in its person's
    /// History.
    pub fn set_notices(&self, notices: Arc<dyn crate::notices::NoticeStore>) {
        if self.notices.set(notices).is_err() {
            warn!("Notification store already set");
        }
    }

    /// Signal that all messaging surfaces are ready and the scheduler may
    /// begin firing jobs. Until this is called, `tick()` is a no-op.
    pub fn set_ready(&self) {
        self.ready.store(true, Ordering::SeqCst);
        info!("Scheduler ready — jobs will now fire");
    }

    /// Stop firing for good, ahead of the supervisor reaping the loop: a
    /// replacement scheduler shares this agent's job store, and two loops on
    /// one store double-fire and overwrite each other.
    pub fn retire(&self) {
        self.ready.store(false, Ordering::SeqCst);
        if let Some(cancel) = self.cancel.get() {
            cancel.cancel();
        }
        info!("Scheduler retired");
    }

    /// Set the leader flag. When set, the scheduler only executes jobs
    /// when this instance is the cluster leader.
    ///
    /// Takes `&self` (not `&mut self`) via `OnceLock`.
    pub fn set_leader_flag(&self, flag: Arc<AtomicBool>) {
        if self.leader.set(flag).is_err() {
            warn!("Leader flag already set");
        }
    }

    /// Set the default timezone used when evaluating cron expressions that
    /// don't carry their own `tz` field.
    pub fn set_default_timezone(&mut self, tz: Tz) {
        self.default_tz = tz;
    }

    /// Set the messaging context for a specific session (called before agent run).
    pub async fn set_messaging_context(
        &self,
        session_key: &str,
        channel_id: String,
        thread_id: Option<String>,
    ) {
        self.messaging_contexts
            .write()
            .await
            .insert(session_key.to_string(), (channel_id, thread_id));
    }

    /// Get the messaging context for a specific session.
    pub async fn get_messaging_context(
        &self,
        session_key: &str,
    ) -> Option<(String, Option<String>)> {
        self.messaging_contexts
            .read()
            .await
            .get(session_key)
            .cloned()
    }

    /// Clear the messaging context for a specific session (called after agent run completes).
    pub async fn clear_messaging_context(&self, session_key: &str) {
        self.messaging_contexts.write().await.remove(session_key);
    }

    /// Add a job (with optional description).
    pub async fn add_job(
        &self,
        name: &str,
        schedule: Schedule,
        payload: JobPayload,
    ) -> Result<String, String> {
        self.add_job_with_desc(name, None, schedule, payload).await
    }

    /// Add a job with a description. The creator is the principal of the
    /// turn in scope ([`creator_of`]), the job defaults to its owner-derived
    /// visibility, and it reports where that turn was asked
    /// ([`crate::desk_surface::origin`]).
    pub async fn add_job_with_desc(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
    ) -> Result<String, String> {
        self.add_alarmed_job(name, description, schedule, payload, Alarm::default())
            .await
    }

    /// [`Self::add_job_with_desc`], its firings ringing on Desk as `alarm`
    /// sets.
    pub async fn add_alarmed_job(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
        alarm: Alarm,
    ) -> Result<String, String> {
        self.add_job_reporting(
            name,
            description,
            schedule,
            payload,
            crate::desk_surface::origin(),
            alarm,
        )
        .await
    }

    /// [`Self::add_alarmed_job`], reporting to `deliver_to`.
    async fn add_job_reporting(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
        deliver_to: Option<DeliveryTarget>,
        alarm: Alarm,
    ) -> Result<String, String> {
        let creator = creator_of(
            Payer::classify(crate::user_config::current_identity_id().as_deref()),
            self.service().agent_id.as_str(),
        );
        self.insert_job(
            name,
            description,
            schedule,
            payload,
            creator,
            None,
            deliver_to,
            alarm,
            None,
        )
        .await
    }

    /// Add a job with an explicit owner and visibility, for callers (e.g. the
    /// REST gateway) that resolve the principal themselves rather than through
    /// the `CURRENT_USER_ID` task-local.
    pub async fn add_job_owned(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
        creator_identity_id: Option<String>,
        visibility: Option<String>,
    ) -> Result<String, String> {
        self.insert_job(
            name,
            description,
            schedule,
            payload,
            creator_identity_id,
            visibility,
            crate::desk_surface::origin(),
            Alarm::default(),
            None,
        )
        .await
    }

    /// Add `reminder` for `owner`, ringing in their Desk DM with this
    /// scheduler's agent, from the first time its terms make after now.
    pub async fn add_reminder(
        &self,
        owner: &str,
        reminder: Reminder,
    ) -> Result<ScheduledJob, String> {
        reminder.check()?;
        let now = Utc::now();
        let schedule = reminder.plan.schedule(now)?;
        let unfired = reminder.plan.after_job().is_none()
            && reminder.plan.first_run(now, self.default_tz).is_none();
        if unfired {
            return Err(PASSED.into());
        }
        let id = self
            .insert_job(
                reminder.title.trim(),
                None,
                schedule,
                JobPayload::Reminder {
                    text: reminder.text(),
                    user_id: owner.to_string(),
                },
                Some(owner.to_string()),
                Some(VISIBILITY_PRIVATE.to_string()),
                Some(DeliveryTarget::desk(DeskTarget::of_turn(
                    &DeskPlace::Dm { thread: None },
                    DESK_CHANNEL,
                    None,
                    false,
                ))),
                reminder.alarm.unwrap_or_default(),
                Some(reminder.plan),
            )
            .await?;
        self.get_job(&id)
            .await
            .ok_or_else(|| "The reminder was not kept".to_string())
    }

    /// Set the reminder `job_id` to `reminder` in place: what it says, its
    /// terms and how it rings, going off next as they make it from now.
    /// None when there is no such reminder.
    pub async fn edit_reminder(
        &self,
        job_id: &str,
        reminder: Reminder,
        editor: &str,
    ) -> Result<Option<ScheduledJob>, String> {
        held_to_a_talk()?;
        reminder.check()?;
        let now = Utc::now();
        let schedule = reminder.plan.schedule(now)?;
        let next_run = reminder.plan.first_run(now, self.default_tz);
        if reminder.plan.after_job().is_none() && next_run.is_none() {
            return Err(PASSED.into());
        }
        let mut jobs = self.jobs.write().await;
        self.reload_from_shared_store(&mut jobs).await;
        let Some(job) = jobs.iter_mut().find(|j| j.id == job_id && j.is_reminder) else {
            return Ok(None);
        };
        let JobPayload::Reminder { user_id, .. } = &job.payload else {
            return Ok(None);
        };
        job.payload = JobPayload::Reminder {
            text: reminder.text(),
            user_id: user_id.clone(),
        };
        job.name = reminder.title.trim().to_string();
        job.schedule = schedule;
        job.next_run = next_run;
        job.enabled = true;
        job.delivery_failures = 0;
        job.alarm = reminder.alarm.unwrap_or_default();
        job.reminder = Some(reminder.plan);
        job.edited_by = Some(automated_origin().unwrap_or_else(|| editor.to_string()));
        let updated = job.clone();
        self.persist_change(
            &jobs,
            crate::scheduler_store::JobChange::Fields(&updated, &REMINDER_FIELDS),
        )
        .await;
        drop(jobs);
        info!(job_id = %job_id, "Reminder updated");
        Ok(Some(updated))
    }

    /// Set off this scheduler's reminders that follow the job `finished`,
    /// whose run just ended: each goes off on the next tick.
    async fn set_off_followers(&self, finished: &str) {
        let now = Utc::now();
        for job in self
            .rewrite(true, "enabled", |job| {
                (job.enabled && job.follows() == Some(finished)).then(|| {
                    job.next_run = Some(now);
                    let fields: &'static [&'static str] = &["next_run"];
                    fields
                })
            })
            .await
        {
            info!(job_id = %job.id, follows = %finished, "Reminder set off: the job it follows finished");
        }
    }

    /// The jobs whose runs ended since the last tick, as every scheduler in
    /// this hub announced them, each setting off the reminders here that
    /// follow it.
    async fn take_finished(&self) {
        let mut ended = Vec::new();
        {
            let mut heard = self.finished.lock().expect("finished mutex poisoned");
            loop {
                match heard.try_recv() {
                    Ok(id) => ended.push(id),
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }
        for id in ended {
            self.set_off_followers(&id).await;
        }
    }

    /// The `[budget]` ceilings in force for this scheduler's agent.
    fn effective_budget(&self) -> workforce_common::settings::EffectiveBudget {
        let service = self.service();
        service.config.budget.for_agent(service.agent_id.as_str())
    }

    fn min_interval_secs(&self) -> u64 {
        let service = self.service();
        let budget = &service.config.budget;
        if budget.enabled {
            budget.min_recurring_interval_secs
        } else {
            0
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_job(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
        creator_identity_id: Option<String>,
        visibility: Option<String>,
        deliver_to: Option<DeliveryTarget>,
        alarm: Alarm,
        reminder: Option<ReminderPlan>,
    ) -> Result<String, String> {
        held_to_a_talk()?;
        let now = Utc::now();
        // Owned jobs (a human or agent principal created them) are floored;
        // creator-less registrations are code-owned cadences.
        if is_owned(creator_identity_id.as_deref()) {
            validate_schedule(&schedule, self.min_interval_secs(), &now, self.default_tz)?;
        }
        let next = match &reminder {
            Some(plan) => plan.first_run(now, self.default_tz),
            None => next_run_time(&schedule, &now, self.default_tz),
        };
        let is_reminder = matches!(payload, JobPayload::Reminder { .. });
        let caps = self.creation_caps(&schedule, &payload, creator_identity_id.as_deref(), now);
        let job = ScheduledJob {
            id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            description: description.map(|s| s.to_string()),
            schedule,
            payload,
            enabled: true,
            created_at: now,
            last_run: None,
            next_run: next,
            run_count: 0,
            is_reminder,
            delivery_failures: 0,
            creator_identity_id,
            run_as_identity_id: None,
            bill_to_identity_id: None,
            visibility,
            max_runs: caps.0,
            budget_usd: caps.1,
            expires_at: caps.2,
            deliver_to,
            edited_by: automated_origin(),
            paused_by_suspension: false,
            paused_by_plan: false,
            plan_resumed_at: None,
            plan_hourly_limit: None,
            alarm,
            reminder,
        };

        if let Some(why) = personal_refusal(&job) {
            return Err(why.to_string());
        }
        let id = job.id.clone();
        info!(job_id = %id, name = name, deliver_to = ?job.deliver_to, next_run = ?job.next_run, "Job added");
        let mut jobs = self.jobs.write().await;
        jobs.push(job.clone());
        self.persist_change(&jobs, crate::scheduler_store::JobChange::Upserted(&job))
            .await;
        Ok(id)
    }

    /// Default run/spend/expiry caps for a new job. Only owned recurring
    /// agent-turn jobs are capped: system registrations and one-shots run
    /// uncapped, and reminders carry no LLM cost.
    fn creation_caps(
        &self,
        schedule: &Schedule,
        payload: &JobPayload,
        creator: Option<&str>,
        now: DateTime<Utc>,
    ) -> (Option<u64>, Option<f64>, Option<DateTime<Utc>>) {
        let capped = is_owned(creator)
            && self.service().config.budget.enabled
            && !matches!(schedule, Schedule::At { .. })
            && matches!(payload, JobPayload::AgentTurn { .. });
        if !capped {
            return (None, None, None);
        }
        let b = self.effective_budget();
        (
            (b.job_max_runs > 0).then_some(b.job_max_runs),
            (b.job_total_usd > 0.0).then_some(b.job_total_usd),
            (b.job_expiry_days > 0)
                .then(|| now + chrono::Duration::days(i64::from(b.job_expiry_days))),
        )
    }

    /// Add a job only if one with the same name doesn't already exist.
    /// Returns the existing job's ID if it's already registered.
    pub async fn ensure_job(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
    ) -> Result<String, String> {
        let jobs = self.jobs.read().await;
        if let Some(existing) = jobs.iter().find(|j| j.name == name && j.enabled) {
            info!(job_id = %existing.id, name = name, "Job already registered — skipping");
            return Ok(existing.id.clone());
        }
        drop(jobs);
        self.add_job_reporting(name, description, schedule, payload, None, Alarm::default())
            .await
    }

    /// Upsert a job by name: insert if absent, otherwise refresh `payload`,
    /// `schedule`, and `description` while preserving runtime state
    /// (`id`, `created_at`, `last_run`, `run_count`, etc.).
    ///
    /// Use this instead of `ensure_job` for jobs whose definition lives in
    /// code (e.g. memory consolidation): it keeps the persisted payload in
    /// sync with the latest code on every deploy, without losing run history.
    pub async fn upsert_job(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
    ) -> Result<String, String> {
        held_to_a_talk()?;
        let now = Utc::now();
        let mut jobs = self.jobs.write().await;
        self.reload_from_shared_store(&mut jobs).await;
        if let Some(existing) = jobs.iter_mut().find(|j| j.name == name) {
            if is_owned(existing.creator_identity_id.as_deref()) {
                validate_schedule(&schedule, self.min_interval_secs(), &now, self.default_tz)?;
            }
            let refused = personal_refusal(&ScheduledJob {
                payload: payload.clone(),
                ..existing.clone()
            });
            if let Some(why) = refused {
                return Err(why.to_string());
            }
            existing.description = description.map(str::to_string);
            existing.payload = payload;
            // Re-arm only when the cadence actually changed. Recomputing on an
            // unchanged schedule skips the pending occurrence whenever a reload
            // lands between a job falling due and the tick firing it.
            let rearmed = existing.schedule != schedule;
            if rearmed {
                existing.next_run = next_run_time(&schedule, &now, self.default_tz);
                existing.schedule = schedule;
            }
            let id = existing.id.clone();
            let snapshot = existing.clone();
            info!(job_id = %id, name = name, "Job upserted — payload refreshed");
            // Only what the definition says is written. On a shared store the
            // rest of this copy may predate a peer's change: writing back its
            // `next_run` re-arms an occurrence the leader already fired — the
            // 12 Sep 2026 double pr-review — and its owner undoes a transfer.
            let fields: &[&'static str] = match rearmed {
                true => &["description", "payload", "schedule", "next_run"],
                false => &["description", "payload"],
            };
            self.persist_change(
                &jobs,
                crate::scheduler_store::JobChange::Fields(&snapshot, fields),
            )
            .await;
            return Ok(id);
        }
        drop(jobs);
        self.add_job_reporting(name, description, schedule, payload, None, Alarm::default())
            .await
    }

    /// Keep the hub's own job `key` for `person` while `job` is given: added
    /// once, theirs and uncapped, and left as it is while it stands; removed
    /// once `job` isn't given. Whether anything changed.
    pub async fn keep_for(
        &self,
        person: &str,
        key: &str,
        job: Option<crate::hub_core::schedules::HubJob>,
    ) -> bool {
        let id = hub_job_id(key, person);
        let mut jobs = self.jobs.write().await;
        let held: Vec<String> = jobs
            .iter()
            .filter(|j| j.id == id)
            .map(|j| j.id.clone())
            .collect();
        match (held.is_empty(), job) {
            (false, Some(_)) | (true, None) => false,
            (false, None) => {
                jobs.retain(|j| !held.contains(&j.id));
                self.persist_change(&jobs, crate::scheduler_store::JobChange::Removed(&held))
                    .await;
                info!(key, "Hub job removed");
                true
            }
            (true, Some(job)) => {
                let now = Utc::now();
                let kept = ScheduledJob {
                    id,
                    name: job.name,
                    description: Some(job.description),
                    next_run: next_run_time(&job.schedule, &now, self.default_tz),
                    schedule: job.schedule,
                    payload: job.payload,
                    enabled: true,
                    created_at: now,
                    last_run: None,
                    run_count: 0,
                    is_reminder: false,
                    delivery_failures: 0,
                    creator_identity_id: Some(person.to_string()),
                    run_as_identity_id: None,
                    bill_to_identity_id: None,
                    visibility: Some(crate::hub_core::schedules::VISIBILITY_PRIVATE.to_string()),
                    max_runs: None,
                    budget_usd: None,
                    expires_at: None,
                    deliver_to: Some(job.deliver_to),
                    edited_by: None,
                    paused_by_suspension: false,
                    paused_by_plan: false,
                    plan_resumed_at: None,
                    plan_hourly_limit: None,
                    alarm: Default::default(),
                    reminder: None,
                };
                info!(job_id = %kept.id, key, "Hub job added");
                jobs.push(kept.clone());
                self.persist_change(&jobs, crate::scheduler_store::JobChange::Upserted(&kept))
                    .await;
                true
            }
        }
    }

    /// Remove every persisted WorkflowStart job from this scheduler.
    ///
    /// The workflow runtime arms schedule triggers on exactly one scheduler —
    /// its own service's — and its stale-sweep only sees that store. A
    /// WorkflowStart job persisted on any *other* agent's store is a stale
    /// survivor of the per-agent-runtime era; left in place it fires
    /// duplicate instances of every scheduled workflow.
    pub async fn remove_workflow_start_jobs(&self) -> usize {
        let mut jobs = self.jobs.write().await;
        let ids: Vec<String> = jobs
            .iter()
            .filter(|j| matches!(j.payload, JobPayload::WorkflowStart { .. }))
            .map(|j| j.id.clone())
            .collect();
        if ids.is_empty() {
            return 0;
        }
        jobs.retain(|j| !matches!(j.payload, JobPayload::WorkflowStart { .. }));
        self.persist_change(&jobs, crate::scheduler_store::JobChange::Removed(&ids))
            .await;
        ids.len()
    }

    /// Remove a job.
    pub async fn remove_job(&self, job_id: &str) -> bool {
        let mut jobs = self.jobs.write().await;
        let before = jobs.len();
        jobs.retain(|j| j.id != job_id);
        let removed = jobs.len() < before;
        if removed {
            let ids = [job_id.to_string()];
            self.persist_change(&jobs, crate::scheduler_store::JobChange::Removed(&ids))
                .await;
        }
        removed
    }

    /// List all jobs.
    pub async fn list_jobs(&self) -> Vec<ScheduledJob> {
        self.jobs.read().await.clone()
    }

    /// Get a job by ID.
    pub async fn get_job(&self, job_id: &str) -> Option<ScheduledJob> {
        self.jobs
            .read()
            .await
            .iter()
            .find(|j| j.id == job_id)
            .cloned()
    }

    /// Trigger a job to run immediately (regardless of schedule).
    pub async fn run_job_now(&self, job_id: &str) -> Option<JobRunRecord> {
        held_to_a_talk().ok()?;
        let job = self.get_job(job_id).await?;
        let record = Box::pin(self.execute_job(&job)).await;
        announce_finished(&job);
        Some(record)
    }

    /// The latest runs of every job the store holds, oldest first: on a
    /// shared store, whichever instance ran them.
    pub async fn run_history(&self) -> eyre::Result<Vec<JobRunRecord>> {
        self.job_store().await?.runs().await
    }

    /// Whether a job on `schedule` may keep one session across its runs: a
    /// one-shot always, a recurring job while the agent's `[scheduler]`
    /// config allows it.
    pub fn may_pin(&self, schedule: &Schedule) -> bool {
        matches!(schedule, Schedule::At { .. }) || self.service().scheduler_policy().pinned_sessions
    }

    /// What a job on `schedule` running `model` (the agent's own when unset)
    /// is forecast to cost, keeping one session when `pins`. `None` for a
    /// one-shot and where budgets are off: neither is confirmed.
    pub async fn recurring_cost(
        &self,
        schedule: &Schedule,
        model: Option<&str>,
        pins: bool,
    ) -> Option<RecurringCost> {
        let service = self.service();
        let budget = &service.config.budget;
        if !budget.enabled || matches!(schedule, Schedule::At { .. }) {
            return None;
        }
        let model = model
            .map(str::to_string)
            .or_else(|| service.active_model.read().clone())
            .unwrap_or_else(|| service.config.llm.default_model.clone());
        let per_run = crate::cost_forecast::CostForecaster::new(
            Arc::clone(&service.telemetry_store),
            budget.warn_turn_usd,
        )
        .forecast(service.agent_id.as_str(), None, &model)
        .await
        .unwrap_or_else(|_| crate::cost_forecast::CostForecast::default_estimate());
        let projected = per_run.recurring(runs_per_day(schedule, &Utc::now(), self.default_tz));
        // On the person's plan a run costs no money: only keeping a session
        // asks; what it would use of the plan is said instead.
        let on_plan = crate::turn_loop::route_login(&service, Some(&model))
            .await
            .is_some();
        Some(RecurringCost {
            pins,
            per_run,
            projected,
            threshold_usd: match on_plan {
                true => f64::INFINITY,
                false => budget.confirm_recurring_daily_usd,
            },
        })
    }

    /// What a recurring job on `schedule` would use of the person's plan,
    /// from its own past runs (`job_id`), else the agent's other jobs'.
    /// `None` when it would not run on a plan, or runs once.
    pub async fn plan_estimate(
        &self,
        schedule: &Schedule,
        model: Option<&str>,
        job_id: Option<&str>,
    ) -> Option<crate::plan_guard::PlanEstimate> {
        if matches!(schedule, Schedule::At { .. }) {
            return None;
        }
        let service = self.service();
        let login = crate::turn_loop::route_login(&service, model).await?;
        let plan = crate::plan_guard::plan_of(login.kind);
        // A week of this agent's jobs on this person's plans, summed in the
        // store.
        let store = Arc::clone(&service.telemetry_store);
        let now = Utc::now();
        let agent = service.agent_id.to_string();
        let payer = crate::user_config::current_billing_identity_id();
        let rows: Vec<_> = tokio::task::spawn_blocking(move || {
            store.work_use_sums(
                now - chrono::Duration::days(7),
                now,
                None,
                Some(&agent),
                payer.as_deref(),
            )
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
        .into_iter()
        .map(|sum| sum.row)
        .collect();
        Some(crate::plan_guard::PlanEstimate::of(
            &rows,
            plan,
            service.agent_id.as_str(),
            job_id,
            runs_per_day(schedule, &now, self.default_tz),
            service.config.budget.plan.notable_daily_percent,
        ))
    }

    /// The approval `edit` needs before it is applied to `job`: it pins a
    /// recurring job, or makes one run more often at a projected cost over
    /// the confirmation threshold. What create asks, asked of a change.
    async fn confirmation_for(&self, job: &ScheduledJob, edit: &JobEdit) -> Option<RecurringCost> {
        let after = edit.schedule.as_ref().unwrap_or(&job.schedule);
        let per_day = |schedule| runs_per_day(schedule, &Utc::now(), self.default_tz);
        let pins = edit.pins(job);
        if !pins && per_day(after) <= per_day(&job.schedule) {
            return None;
        }
        let model = match &job.payload {
            JobPayload::AgentTurn { model, .. } => model.as_deref(),
            _ => None,
        };
        self.recurring_cost(after, model, pins)
            .await
            .filter(RecurringCost::needs_confirmation)
    }

    /// Whether `job` can take `edit`.
    fn check_edit(
        &self,
        job: &ScheduledJob,
        edit: &JobEdit,
        now: &DateTime<Utc>,
    ) -> Result<(), String> {
        if let Some(ref s) = edit.schedule {
            if is_owned(job.creator_identity_id.as_deref()) {
                validate_schedule(s, self.min_interval_secs(), now, self.default_tz)?;
            }
        }
        match edit.visibility.as_deref() {
            None | Some(VISIBILITY_PRIVATE) => {}
            Some(VISIBILITY_GLOBAL) if !job.is_reminder => {}
            Some(VISIBILITY_GLOBAL) => return Err("a reminder is always private".to_string()),
            Some(other) => {
                return Err(format!(
                "unknown visibility '{other}': use '{VISIBILITY_PRIVATE}' or '{VISIBILITY_GLOBAL}'"
            ))
            }
        }
        if let Some(alarm) = &edit.alarm {
            alarm.check()?;
        }
        if (edit.session.is_some() || edit.tools.is_some())
            && !matches!(job.payload, JobPayload::AgentTurn { .. })
        {
            return Err("only a job that runs an agent turn has a session or a tool list".into());
        }
        if edit.pins(job) && !self.may_pin(edit.schedule.as_ref().unwrap_or(&job.schedule)) {
            return Err(
                "this agent's config does not let recurring jobs pin a session".to_string(),
            );
        }
        Ok(())
    }

    /// Apply `edit` to a job in a single pass. Returns the updated job, or
    /// `None` if the job was not found; nothing is applied when any part of
    /// the edit is refused, or while it makes the job cost more and is not
    /// `confirmed`. Pinning gives the job a session of its own (a caller
    /// never names one), and a job already pinned keeps the one it has. The
    /// edit is applied to the job as the store holds it and writes only the
    /// fields it changes, so it never takes back what a peer wrote.
    ///
    /// It is saved as `editor`, or as the automated turn in scope
    /// ([`automated_origin`]) whoever that runs as. An edit that changes what
    /// the job does or who may read it records the editor as the job's last
    /// ([`ScheduledJob::edited_by`]); any save by its creator records them,
    /// so the job is theirs alone again.
    pub async fn update_job(
        &self,
        job_id: &str,
        edit: JobEdit,
        editor: &str,
    ) -> Result<Option<ScheduledJob>, EditRefused> {
        held_to_a_talk().map_err(EditRefused::Invalid)?;
        let now = Utc::now();
        let Some(asked_of) = self.get_job(job_id).await else {
            return Ok(None);
        };
        self.check_edit(&asked_of, &edit, &now)
            .map_err(EditRefused::Invalid)?;
        let mut edited = asked_of.clone();
        edit.clone().apply(&mut edited, &now, self.default_tz);
        if let Some(why) = personal_refusal(&edited) {
            return Err(EditRefused::Invalid(why.to_string()));
        }
        if !edit.confirmed {
            if let Some(cost) = self.confirmation_for(&asked_of, &edit).await {
                return Err(EditRefused::NeedsConfirmation(cost));
            }
        }
        let mut jobs = self.jobs.write().await;
        self.reload_from_shared_store(&mut jobs).await;
        let Some(job) = jobs.iter_mut().find(|j| j.id == job_id) else {
            return Ok(None);
        };
        self.check_edit(job, &edit, &now)
            .map_err(EditRefused::Invalid)?;
        let editor = automated_origin().unwrap_or_else(|| editor.to_string());
        let mut fields = edit.fields();
        if edit.changes_control() || job.creator_identity_id.as_deref() == Some(editor.as_str()) {
            job.edited_by = Some(editor);
            fields.push("edited_by");
        }
        edit.apply(job, &now, self.default_tz);
        let updated = job.clone();
        self.persist_change(
            &jobs,
            crate::scheduler_store::JobChange::Fields(&updated, &fields),
        )
        .await;
        drop(jobs);
        info!(job_id = %job_id, "Job updated");
        Ok(Some(updated))
    }

    /// What `job_id`'s runs have cost so far, in USD. `None` when the cost
    /// store cannot say.
    pub fn job_spend(&self, job_id: &str) -> Option<f64> {
        self.service()
            .telemetry_store
            .metered_cost_by_task_prefix(&format!("scheduler:{job_id}:"))
            .inspect_err(|e| warn!(job_id = %job_id, error = %e, "Job spend lookup failed"))
            .ok()
    }

    /// The agent service this scheduler runs jobs against: the owner once
    /// adopted, the seed before.
    pub fn service(&self) -> Arc<AgentService> {
        self.owner
            .get()
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::clone(&self.seed))
    }

    /// Tighten a job's caps: each `Some(v)` lowers the field to `min(existing,
    /// v)` (an unset field takes `v`). Caps can never be loosened this way.
    pub async fn tighten_job_caps(
        &self,
        job_id: &str,
        max_runs: Option<u64>,
        budget_usd: Option<f64>,
        expires_at: Option<DateTime<Utc>>,
    ) -> bool {
        let mut jobs = self.jobs.write().await;
        let Some(job) = jobs.iter_mut().find(|j| j.id == job_id) else {
            return false;
        };
        if let Some(v) = max_runs {
            job.max_runs = Some(job.max_runs.map_or(v, |cur| cur.min(v)));
        }
        if let Some(v) = budget_usd {
            job.budget_usd = Some(job.budget_usd.map_or(v, |cur| cur.min(v)));
        }
        if let Some(v) = expires_at {
            job.expires_at = Some(job.expires_at.map_or(v, |cur| cur.min(v)));
        }
        let snapshot = job.clone();
        self.persist_change(
            &jobs,
            crate::scheduler_store::JobChange::Fields(
                &snapshot,
                &["max_runs", "budget_usd", "expires_at"],
            ),
        )
        .await;
        true
    }

    /// Every job, read fresh from the shared store.
    pub async fn current_jobs(&self) -> Vec<ScheduledJob> {
        let mut jobs = self.jobs.write().await;
        self.reload_from_shared_store(&mut jobs).await;
        jobs.clone()
    }

    /// Every job that acts for, bills or was last saved by anyone in
    /// `names`, read fresh from the shared store.
    pub async fn jobs_naming(&self, names: &[String]) -> eyre::Result<Vec<ScheduledJob>> {
        let held = self.jobs.read().await;
        let mut jobs = self.stored_jobs(&held).await?;
        jobs.retain(|job| job.names_any(names));
        Ok(jobs)
    }

    /// Make every identity field of the jobs `ids` (all of them when `None`)
    /// that names anyone in `names` name `to`. With `editor`, an
    /// administrator moved the job to someone else and it counts as saved by
    /// them ([`ScheduledJob::edited_by`]), and the runs made so far stay the
    /// earlier owner's; without, the same person now goes by `to`, so their
    /// edits and their runs stay theirs. Reloads from the shared store and
    /// writes only the fields it changes, so a peer's bookkeeping is never
    /// overwritten. Returns the ids changed, or an error when that couldn't
    /// be stored, to be asked again: this instance's list changes only once
    /// it is.
    pub async fn reassign_jobs(
        &self,
        ids: Option<&[String]>,
        names: &[String],
        to: &str,
        editor: Option<&str>,
    ) -> eyre::Result<Vec<String>> {
        let mut held = self.jobs.write().await;
        let mut jobs = self.stored_jobs(&held).await?;
        let mut changed = Vec::new();
        for job in jobs
            .iter_mut()
            .filter(|job| ids.is_none_or(|ids| ids.contains(&job.id)))
        {
            let mut fields = job.reassign(names, to);
            if let (Some(editor), false) = (editor, fields.is_empty()) {
                job.edited_by = Some(editor.to_string());
                fields.push("edited_by");
            }
            if !fields.is_empty() {
                changed.push((job.clone(), fields));
            }
        }
        if editor.is_none() {
            let merged = crate::scheduler_store::JobChange::Merged {
                jobs: &changed,
                names,
                to,
            };
            self.store_change(&jobs, merged).await?;
        } else {
            for (job, fields) in &changed {
                self.store_change(
                    &jobs,
                    crate::scheduler_store::JobChange::Fields(job, fields),
                )
                .await?;
            }
        }
        *held = jobs;
        drop(held);
        Ok(changed.into_iter().map(|(job, _)| job.id).collect())
    }

    /// Point the Desk delivery of every job `owner` owns that `retarget`
    /// moves somewhere else. Reloads from the shared store and writes
    /// `deliver_to` alone, which no peer's bookkeeping refresh touches.
    /// Returns the ids changed.
    pub async fn retarget_desk(
        &self,
        owner: &str,
        retarget: &(dyn Fn(&DeliveryTarget) -> Option<DeliveryTarget> + Send + Sync),
    ) -> Vec<String> {
        let mut jobs = self.jobs.write().await;
        self.reload_from_shared_store(&mut jobs).await;
        let changed: Vec<ScheduledJob> = jobs
            .iter_mut()
            .filter(|job| job.owner() == Some(owner))
            .filter_map(|job| {
                let moved = job.deliver_to.as_ref().and_then(retarget)?;
                job.deliver_to = Some(moved);
                Some(job.clone())
            })
            .collect();
        for job in &changed {
            self.persist_change(
                &jobs,
                crate::scheduler_store::JobChange::Fields(job, &["deliver_to"]),
            )
            .await;
        }
        drop(jobs);
        changed.into_iter().map(|job| job.id).collect()
    }

    /// Stop every job someone else owns from running as or billing anyone in
    /// `names` (who are being deleted): such a job runs as and bills its
    /// owner again. Who last edited it stays, as a record. Returns the ids
    /// changed.
    pub async fn release_jobs(&self, names: &[String]) -> eyre::Result<Vec<String>> {
        let mut held = self.jobs.write().await;
        let mut jobs = self.stored_jobs(&held).await?;
        let named = |id: &Option<String>| id.as_ref().is_some_and(|id| names.contains(id));
        let mut changed = Vec::new();
        for job in jobs.iter_mut().filter(|job| !job.owned_by(names)) {
            let mut fields = Vec::new();
            if named(&job.run_as_identity_id) {
                job.run_as_identity_id = None;
                fields.push("run_as_identity_id");
            }
            if named(&job.bill_to_identity_id) {
                job.bill_to_identity_id = None;
                fields.push("bill_to_identity_id");
            }
            if !fields.is_empty() {
                changed.push((job.clone(), fields));
            }
        }
        for (job, fields) in &changed {
            self.store_change(
                &jobs,
                crate::scheduler_store::JobChange::Fields(job, fields),
            )
            .await?;
        }
        *held = jobs;
        drop(held);
        Ok(changed.into_iter().map(|(job, _)| job.id).collect())
    }

    /// Hold every enabled job run for anyone in `names`, who is suspended
    /// ([`ScheduledJob::held_for`]). With `apply` off, only say which.
    pub async fn hold_for_suspension(&self, names: &[String], apply: bool) -> Vec<ScheduledJob> {
        self.rewrite(apply, "enabled", |job| {
            (job.enabled && job.held_for().is_some_and(|p| names.iter().any(|n| n == p)))
                .then(|| job.hold())
        })
        .await
    }

    /// Release every job a suspension holds whose person `suspended` no
    /// longer says is, and only those: one someone switched on or off
    /// since is theirs to decide and is no longer held. With `apply` off,
    /// only say which.
    pub async fn release_suspension_holds(
        &self,
        suspended: &(dyn Fn(&str) -> bool + Send + Sync),
        apply: bool,
    ) -> Vec<ScheduledJob> {
        let now = Utc::now();
        self.rewrite(apply, "paused_by_suspension", |job| {
            (job.paused_by_suspension && !job.held_for().is_some_and(suspended))
                .then(|| job.release(&now, self.default_tz))
        })
        .await
    }

    /// Apply `change` to every job, read fresh from the shared store, and
    /// write only the fields it names for each job it changed, and only
    /// while the stored job's `while_set` is still true, so a peer's change
    /// since the read is not overwritten. With `apply` off nothing is kept.
    /// Returns the changed jobs.
    async fn rewrite(
        &self,
        apply: bool,
        while_set: &'static str,
        mut change: impl FnMut(&mut ScheduledJob) -> Option<&'static [&'static str]>,
    ) -> Vec<ScheduledJob> {
        let mut jobs = self.jobs.write().await;
        self.reload_from_shared_store(&mut jobs).await;
        let changed: Vec<(ScheduledJob, &'static [&'static str])> = match apply {
            true => jobs
                .iter_mut()
                .filter_map(|job| change(job).map(|fields| (job.clone(), fields)))
                .collect(),
            false => jobs
                .iter()
                .filter_map(|job| {
                    let mut job = job.clone();
                    change(&mut job).map(|fields| (job, fields))
                })
                .collect(),
        };
        if apply {
            for (job, fields) in &changed {
                self.persist_change(
                    &jobs,
                    crate::scheduler_store::JobChange::FieldsWhile(job, fields, while_set),
                )
                .await;
            }
        }
        changed.into_iter().map(|(job, _)| job).collect()
    }

    /// Remove the jobs `ids` and every run of theirs the store holds: a
    /// run's output is the person's. Returns how many jobs went.
    pub async fn forget_jobs(&self, ids: &[String]) -> usize {
        let removed = {
            let mut jobs = self.jobs.write().await;
            self.reload_from_shared_store(&mut jobs).await;
            let before = jobs.len();
            jobs.retain(|job| !ids.contains(&job.id));
            let removed = before - jobs.len();
            if removed > 0 {
                self.persist_change(&jobs, crate::scheduler_store::JobChange::Removed(ids))
                    .await;
            }
            removed
        };
        match self.job_store().await {
            Ok(store) => store.forget_runs(ids).await,
            Err(e) => warn!(error = %e, "Scheduler job store unavailable — runs not forgotten"),
        }
        removed
    }

    /// Remove the jobs anyone in `names` owns, and every run they owned of
    /// any job: a run's output is the person's, whoever has the job now. An
    /// error leaves the jobs in this instance's list, so asking again erases
    /// what is left.
    pub async fn erase_person(&self, names: &[String]) -> eyre::Result<()> {
        let mut held = self.jobs.write().await;
        let (gone, kept): (Vec<_>, Vec<_>) = self
            .stored_jobs(&held)
            .await?
            .into_iter()
            .partition(|job| job.owned_by(names));
        let ids: Vec<String> = gone.into_iter().map(|job| job.id).collect();
        let erased = crate::scheduler_store::JobChange::Erased { jobs: &ids, names };
        self.store_change(&kept, erased).await?;
        *held = kept;
        Ok(())
    }

    /// Set the creator identity on a job (for per-user scheduled tasks).
    /// Returns `true` if the job was found and updated.
    pub async fn update_job_identity(&self, job_id: &str, identity_id: Option<String>) -> bool {
        if held_to_a_talk().is_err() {
            return false;
        }
        let mut jobs = self.jobs.write().await;
        let snapshot = if let Some(job) = jobs.iter_mut().find(|j| j.id == job_id) {
            job.creator_identity_id = identity_id;
            Some(job.clone())
        } else {
            warn!(job_id = %job_id, "Cannot set identity: job not found");
            None
        };
        match snapshot {
            Some(job) => {
                self.persist_change(
                    &jobs,
                    crate::scheduler_store::JobChange::Fields(&job, &["creator_identity_id"]),
                )
                .await;
                true
            }
            None => false,
        }
    }

    /// Set the `run_as_identity_id` override on a job. Takes precedence over
    /// `creator_identity_id` when scoping `CURRENT_USER_ID` at job execution.
    pub async fn update_job_run_as(&self, job_id: &str, identity_id: Option<String>) -> bool {
        if held_to_a_talk().is_err() {
            return false;
        }
        let mut jobs = self.jobs.write().await;
        let snapshot = if let Some(job) = jobs.iter_mut().find(|j| j.id == job_id) {
            job.run_as_identity_id = identity_id;
            Some(job.clone())
        } else {
            warn!(job_id = %job_id, "Cannot set run_as: job not found");
            None
        };
        match snapshot {
            Some(job) => {
                self.persist_change(
                    &jobs,
                    crate::scheduler_store::JobChange::Fields(&job, &["run_as_identity_id"]),
                )
                .await;
                true
            }
            None => false,
        }
    }

    /// Set (or clear) the identity this job's spend is billed to. Access is
    /// unchanged — the job still runs as `effective_run_as_identity`; only
    /// budget admission and cost attribution move. Returns `true` if found.
    pub async fn update_job_bill_to(&self, job_id: &str, identity_id: Option<String>) -> bool {
        if held_to_a_talk().is_err() {
            return false;
        }
        let mut jobs = self.jobs.write().await;
        let snapshot = if let Some(job) = jobs.iter_mut().find(|j| j.id == job_id) {
            job.bill_to_identity_id = identity_id;
            Some(job.clone())
        } else {
            warn!(job_id = %job_id, "Cannot set bill_to: job not found");
            None
        };
        match snapshot {
            Some(job) => {
                self.persist_change(
                    &jobs,
                    crate::scheduler_store::JobChange::Fields(&job, &["bill_to_identity_id"]),
                )
                .await;
                true
            }
            None => false,
        }
    }

    /// How the latest `n` runs of each job in `asked` went, by job.
    pub async fn recent_outcomes(
        &self,
        asked: &[RunsOf],
        n: usize,
    ) -> eyre::Result<HashMap<String, Outcomes>> {
        let mut runs: HashMap<String, Vec<JobRunRecord>> = HashMap::new();
        for run in self.latest_runs(asked, n).await? {
            runs.entry(run.job_id.clone()).or_default().push(run);
        }
        Ok(runs
            .into_iter()
            .map(|(id, runs)| (id, outcomes(&runs, n)))
            .collect())
    }

    /// The latest `n` of the runs each of `asked` names, oldest first.
    pub async fn latest_runs(&self, asked: &[RunsOf], n: usize) -> eyre::Result<Vec<JobRunRecord>> {
        self.job_store().await?.latest_runs(asked, n).await
    }

    /// The runs `asked` names that the store holds, oldest first.
    pub async fn job_run_history(&self, asked: &RunsOf) -> eyre::Result<Vec<JobRunRecord>> {
        self.latest_runs(
            std::slice::from_ref(asked),
            crate::scheduler_store::RUNS_KEPT,
        )
        .await
    }

    /// Load persisted jobs from the configured store. Fail-closed: a backend
    /// that won't come up (or a corrupt file) is an error, not a silent
    /// empty job list — persisting over one would lose every job.
    pub async fn load_jobs(&self) -> eyre::Result<()> {
        let store = self.job_store().await?;
        let mut jobs = store.load_all().await?;

        // One-time backfill: owned recurring agent jobs persisted before the
        // caps existed would otherwise run bounded only by the daily scopes.
        let mut backfilled = 0usize;
        for job in jobs
            .iter_mut()
            .filter(|j| j.max_runs.is_none() && j.budget_usd.is_none() && j.expires_at.is_none())
        {
            let (max_runs, budget_usd, expires_at) = self.creation_caps(
                &job.schedule,
                &job.payload,
                job.creator_identity_id.as_deref(),
                Utc::now(),
            );
            if max_runs.is_some() || budget_usd.is_some() || expires_at.is_some() {
                job.max_runs = max_runs;
                job.budget_usd = budget_usd;
                job.expires_at = expires_at;
                backfilled += 1;
            }
        }
        let count = jobs.len();
        let mut guard = self.jobs.write().await;
        *guard = jobs;
        if backfilled > 0 {
            info!(backfilled, "Applied budget caps to pre-existing owned jobs");
            self.persist_change(&guard, crate::scheduler_store::JobChange::Replaced)
                .await;
        }
        drop(guard);
        if count > 0 {
            info!(count = count, "Loaded persisted scheduler jobs");
        }
        Ok(())
    }

    /// Run the scheduler tick loop.
    ///
    /// Stops gracefully when `cancel` is triggered.
    pub async fn run(self: Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        info!("Scheduler started");
        let _ = self.cancel.set(cancel.clone());
        // Jobs are loaded before built-in registration in serve.rs — no load here.

        loop {
            tokio::select! {
                _ = tokio::time::sleep(tokio::time::Duration::from_secs(1)) => {
                    self.tick().await;
                }
                _ = cancel.cancelled() => {
                    info!("Scheduler stopped (leadership lost or shutdown)");
                    return;
                }
            }
        }
    }

    /// Check and execute due jobs.
    async fn tick(&self) {
        // Don't fire jobs before messaging surfaces are ready or after retirement.
        if !self.ready.load(Ordering::SeqCst) {
            return;
        }

        // Before the leader gate, so follower API reads stay fresh too.
        self.refresh_from_shared_store().await;

        // Before the leader gate too: a job run by hand on this instance
        // sets off its followers through the shared store, for the leader.
        self.take_finished().await;

        // In multi-instance mode, only the leader executes jobs.
        if let Some(flag) = self.leader.get() {
            if !flag.load(Ordering::Relaxed) {
                return;
            }
        }

        let holding = self
            .jobs
            .read()
            .await
            .iter()
            .any(|job| job.paused_by_suspension);
        if holding
            && refresh_due(
                &mut self
                    .last_hold_review
                    .lock()
                    .expect("hold review mutex poisoned"),
                HOLD_REVIEW_INTERVAL,
            )
        {
            let service = self.service();
            for job in self
                .release_suspension_holds(&|person| service.suspended(person).is_some(), true)
                .await
            {
                info!(job_id = %job.id, name = %job.name, "Scheduled job released: the person it runs for is no longer suspended");
            }
        }

        let now = Utc::now();
        let mut to_run = Vec::new();
        let mut breached = Vec::new();
        let mut held = Vec::new();

        {
            let service = self.service();
            let jobs = self.jobs.read().await;
            for job in jobs.iter() {
                if !job.enabled {
                    continue;
                }
                let Some(next) = job.next_run else { continue };
                if next > now {
                    continue;
                }
                if job
                    .held_for()
                    .is_some_and(|person| service.suspended(person).is_some())
                {
                    held.push(job.id.clone());
                    continue;
                }
                match self.cap_breach(job, &now) {
                    Some(reason) => breached.push((job.id.clone(), reason)),
                    None => to_run.push(job.clone()),
                }
            }
        }

        if !held.is_empty() {
            for job in self
                .rewrite(true, "enabled", |job| {
                    (job.enabled && held.contains(&job.id)).then(|| job.hold())
                })
                .await
            {
                info!(job_id = %job.id, name = %job.name, "Scheduled job held: the person it runs for is suspended");
            }
        }

        for (job_id, reason) in breached {
            self.disable_with_notice(&job_id, &reason).await;
        }

        for job in to_run {
            let record = Box::pin(self.execute_job(&job)).await;
            let delivered = record.delivered;
            let succeeded = record.success;

            // Add to run history
            self.push_history(record).await;
            announce_finished(&job);

            // Update job state
            let mut disabled: Option<(ScheduledJob, String)> = None;
            let mut bookkept: Option<ScheduledJob> = None;
            let mut jobs = self.jobs.write().await;
            if let Some(j) = jobs.iter_mut().find(|j| j.id == job.id) {
                j.last_run = Some(now);
                j.run_count += 1;

                if !delivered && j.is_reminder {
                    // Delivery failed — schedule retry with exponential backoff
                    j.delivery_failures += 1;
                    if j.delivery_failures <= MAX_CONSECUTIVE_FAILURES {
                        let backoff_secs = 30i64 * 2i64.pow(j.delivery_failures.saturating_sub(1));
                        j.next_run = Some(now + chrono::Duration::seconds(backoff_secs));
                        warn!(
                            job_id = %j.id,
                            attempt = j.delivery_failures,
                            next_retry_secs = backoff_secs,
                            "Reminder delivery failed — scheduling retry"
                        );
                    } else {
                        j.enabled = false;
                        error!(
                            job_id = %j.id,
                            name = %j.name,
                            "Reminder delivery failed after {} attempts — giving up",
                            MAX_CONSECUTIVE_FAILURES
                        );
                    }
                } else {
                    // A failing agent job previously retried forever (reminders
                    // were the only self-disabling kind); it now shares the
                    // consecutive-failure counter. Agent turns are the only
                    // non-reminder payload with an expected delivery, so an
                    // undeliverable one (deleted channel) counts as a failure
                    // instead of burning full turn cost until its caps.
                    let delivery_expected = matches!(j.payload, JobPayload::AgentTurn { .. });
                    let run_ok = succeeded && (delivered || !delivery_expected);
                    if j.is_reminder || run_ok {
                        j.delivery_failures = 0;
                    } else {
                        j.delivery_failures += 1;
                        if j.delivery_failures > MAX_CONSECUTIVE_FAILURES {
                            j.enabled = false;
                            disabled = Some((
                                j.clone(),
                                format!("it failed {} runs in a row", j.delivery_failures),
                            ));
                        }
                    }
                    j.next_run = next_run_time(&j.schedule, &now, self.default_tz);

                    // Disable one-shot jobs after successful delivery
                    if j.one_shot() {
                        j.enabled = false;
                    }

                    if j.enabled {
                        if let Some(max) = j.max_runs.filter(|m| j.run_count >= *m) {
                            j.enabled = false;
                            disabled =
                                Some((j.clone(), format!("it reached its run limit of {max}")));
                        }
                    }
                }
                bookkept = Some(j.clone());
            }
            if let Some(job) = bookkept {
                let written = RUN_BOOKKEEPING.len() - usize::from(job.enabled);
                self.persist_change(
                    &jobs,
                    crate::scheduler_store::JobChange::Fields(&job, &RUN_BOOKKEEPING[..written]),
                )
                .await;
            }
            drop(jobs);
            if let Some((j, reason)) = disabled {
                self.notify_owner_disabled(&j, &reason).await;
            }
        }

        // Clean up disabled one-shot jobs older than 24 hours
        let cutoff = now - chrono::Duration::hours(24);
        let keep = |j: &ScheduledJob| {
            j.enabled
                || j.paused_by_suspension
                || !j.one_shot()
                || j.last_run.is_none_or(|lr| lr > cutoff)
        };
        let mut jobs = self.jobs.write().await;
        let removed_ids: Vec<String> = jobs
            .iter()
            .filter(|j| !keep(j))
            .map(|j| j.id.clone())
            .collect();
        jobs.retain(|j| keep(j));
        if !removed_ids.is_empty() {
            info!(removed = removed_ids.len(), "Cleaned up old one-shot jobs");
            self.persist_change(
                &jobs,
                crate::scheduler_store::JobChange::Removed(&removed_ids),
            )
            .await;
        }
    }

    /// The reason a due job may not fire, if any of its caps are breached.
    /// Budget lookups fail open (a broken telemetry store must not wedge the
    /// scheduler) and only run for jobs that carry a `budget_usd`.
    fn cap_breach(&self, job: &ScheduledJob, now: &DateTime<Utc>) -> Option<String> {
        if let Some(expires) = job.expires_at.filter(|e| e <= now) {
            return Some(format!(
                "it expired on {}",
                expires.format("%Y-%m-%d %H:%M UTC")
            ));
        }
        if let Some(max) = job.max_runs.filter(|m| job.run_count >= *m) {
            return Some(format!("it reached its run limit of {max}"));
        }
        let budget = job.budget_usd.filter(|b| *b > 0.0)?;
        self.job_spend(&job.id)
            .filter(|spent| *spent >= budget)
            .map(|spent| format!("it reached its ${budget:.2} budget (${spent:.2} spent)"))
    }

    /// Switch `job` off as the plan guard's runaway, and tell its owner once:
    /// only as it is switched off, never while it already is.
    async fn stop_as_runaway(&self, job: &ScheduledJob, why: &str) {
        let mut jobs = self.jobs.write().await;
        let Some(j) = jobs.iter_mut().find(|j| j.id == job.id && j.enabled) else {
            return;
        };
        let fields = j.stop_as_runaway();
        let stopped = j.clone();
        self.persist_change(
            &jobs,
            crate::scheduler_store::JobChange::Fields(&stopped, fields),
        )
        .await;
        drop(jobs);
        warn!(job_id = %job.id, name = %job.name, %why, "Scheduled job stopped as a runaway");
        let work = stopped.work(self.service().agent_id.as_str());
        let text = format!("{why} {}", crate::plan_guard::stopped_choices(&work));
        self.tell_owner(&stopped, &text).await;
    }

    /// Tell `job`'s owner `text`: in Desk when the job is Desk's, else in
    /// their Slack DM.
    async fn tell_owner(&self, job: &ScheduledJob, text: &str) {
        if desk_targeted(job) {
            if self
                .deliver_via_desk(job, Delivery::text(DeliveryKind::Job, text))
                .await
                .is_none()
            {
                warn!(job_id = %job.id, "Telling the job's owner in Desk failed");
            }
            return;
        }
        let Some(owner) = job.creator_identity_id.as_deref() else {
            return;
        };
        let Some(slack_uid) = self.slack_user_for_dm(owner) else {
            return;
        };
        let service = self.service();
        let registry = service.surface_registry.read().await;
        let Ok((_, dm_channel)) = registry
            .resolve_user_dm(
                "slack",
                &slack_uid,
                workforce_common::channels::ChannelHint::default(),
            )
            .await
        else {
            return;
        };
        for surface in registry.all() {
            let _ = surface
                .send_message(&OutboundMessage::text(dm_channel.clone(), text.to_string()))
                .await;
        }
    }

    async fn disable_with_notice(&self, job_id: &str, reason: &str) {
        let mut jobs = self.jobs.write().await;
        let Some(j) = jobs.iter_mut().find(|j| j.id == job_id) else {
            return;
        };
        j.enabled = false;
        let job = j.clone();
        self.persist_change(
            &jobs,
            crate::scheduler_store::JobChange::Fields(&job, &["enabled"]),
        )
        .await;
        drop(jobs);
        self.notify_owner_disabled(&job, reason).await;
    }

    /// Best-effort DM to the job's creator explaining an auto-disable.
    async fn notify_owner_disabled(&self, job: &ScheduledJob, reason: &str) {
        warn!(job_id = %job.id, name = %job.name, reason = reason, "Scheduled job auto-disabled");
        let Some(owner) = job.creator_identity_id.as_deref() else {
            return;
        };
        let Some(slack_uid) = self.slack_user_for_dm(owner) else {
            return;
        };
        let service = self.service();
        let registry = service.surface_registry.read().await;
        let Ok((_, dm_channel)) = registry
            .resolve_user_dm(
                "slack",
                &slack_uid,
                workforce_common::channels::ChannelHint::default(),
            )
            .await
        else {
            return;
        };
        let text = format!(
            "⏸️ Your scheduled job *{}* was disabled because {}. \
             Recreate it with a narrower scope (longer interval, explicit \
             `max_runs`, or an expiry) if it is still needed.",
            job.name, reason
        );
        for surface in registry.all() {
            let _ = surface
                .send_message(&OutboundMessage::text(dm_channel.clone(), text.clone()))
                .await;
        }
    }

    /// Map a job's stored user id — the internal identity UUID — to the Slack
    /// id `conversations.open` needs. Non-UUID ids pass through unchanged
    /// (they are already platform ids); `None` means the identity has no
    /// Slack link, so a DM cannot be opened and callers must fall back to the
    /// stored channel without a doomed Slack call.
    fn slack_user_for_dm(&self, user_id: &str) -> Option<String> {
        slack_user(&self.service(), user_id)
    }

    /// Try to speak `text` on the job's voice target. `false` means nothing
    /// is listening (or no announcer is wired) and the caller should fall
    /// back to Slack. Announcements are scoped to the job's owner:
    /// `CURRENT_USER_ID` is the run-as identity for the whole of
    /// `execute_job`, and the gateway refuses to forward one user's content
    /// to another user's device.
    async fn deliver_via_voice(&self, job: &ScheduledJob, text: &str) -> bool {
        let Some(target) = job.deliver_to.as_ref().filter(|t| t.is_voice()) else {
            return false;
        };
        let Some(announcer) = self.voice_announcer.get() else {
            return false;
        };
        // An announcement is always somebody's. A job whose owner cannot be
        // resolved has nobody to speak it to, and delivering it to whichever
        // device happens to hold the channel would be a cross-user leak — so
        // it takes the Slack path like any other ownerless job.
        let Some(owner) = workforce_agent::runner::CURRENT_USER_ID
            .try_with(|u| u.clone())
            .ok()
            .filter(|u| !u.is_empty())
        else {
            warn!(
                job_id = %job.id,
                "voice-targeted job has no owner identity — falling back to Slack"
            );
            return false;
        };
        match announcer
            .announce(
                &target.channel,
                &owner,
                &crate::formatting::normalize_for_tts(text),
            )
            .await
        {
            Ok(()) => {
                info!(
                    job_id = %job.id,
                    channel = %target.channel,
                    "Delivered via voice announcement"
                );
                true
            }
            Err(e) => {
                warn!(
                    job_id = %job.id,
                    channel = %target.channel,
                    error = %e,
                    "Voice delivery unavailable — falling back to Slack"
                );
                false
            }
        }
    }

    /// Deliver `delivery` to the Desk conversation the job was made in, as
    /// its owner's; where it was saved, once it is: Desk drains it whenever
    /// it connects, so Desk being closed is no failure. None for a job made
    /// elsewhere, or when the conversation could not be written.
    async fn deliver_via_desk(
        &self,
        job: &ScheduledJob,
        delivery: Delivery,
    ) -> Option<crate::desk_surface::Delivered> {
        let (target, owner) = desk_target(job).zip(job.owner())?;
        crate::desk_surface::deliver(&self.service(), owner, target, delivery)
            .await
            .inspect(|delivered| {
                info!(
                    job_id = %job.id,
                    session_id = %delivered.session_id,
                    "Delivered to Desk"
                );
            })
            .inspect_err(|e| error!(job_id = %job.id, error = %e, "Failed to deliver to Desk"))
            .ok()
    }

    /// Delivers reminder `job`'s firing saying `text`: on the voice device
    /// it was asked from, else in its Desk conversation, else in its owner's
    /// Slack DM (`user_id`). It is kept in its owner's History, and taken
    /// back out when it reached them nowhere. Whether it reached them.
    async fn deliver_reminder(&self, job: &ScheduledJob, text: &str, user_id: &str) -> bool {
        let kept = self.keep_reminder(job, text).await;
        let voiced = self.deliver_via_voice(job, text).await;
        let placed = match voiced {
            true => None,
            false => {
                let alarm = workforce_core::alarm::DeskAlarm {
                    notice: kept.as_ref().map(|notice| notice.id),
                    ..job.desk_alarm()
                };
                let text = format!("\u{1f514} Reminder: {text}");
                self.deliver_via_desk(job, Delivery::fired(DeliveryKind::Reminder, text, alarm))
                    .await
            }
        };
        let delivered =
            voiced || placed.is_some() || self.deliver_via_slack_dm(job, user_id, text).await;
        if let Some(notice) = kept {
            self.settle_reminder(job, &notice, placed.as_ref(), delivered)
                .await;
        }
        delivered
    }

    /// Keeps reminder `job`'s firing saying `text` in its owner's History,
    /// once however often the firing is made ([`firing_id`]): none where the
    /// hub keeps no History, the reminder is no one's, or it couldn't be
    /// kept (said in the log).
    async fn keep_reminder(
        &self,
        job: &ScheduledJob,
        text: &str,
    ) -> Option<crate::notices::Notice> {
        let store = self.notices.get()?;
        let now = Utc::now();
        let notice = crate::notices::Notice {
            id: firing_id(job, now),
            ..crate::notices::Notice::reminder(
                job.owner()?,
                self.service().agent_id.as_str(),
                text,
                now,
            )
        };
        store
            .record(&notice)
            .await
            .inspect_err(|e| warn!(job_id = %job.id, error = %format!("{e:#}"), "Keeping a reminder in its person's History"))
            .ok()?;
        Some(notice)
    }

    /// Notes where reminder `notice` was saved in its Desk conversation
    /// (`placed`); marks it seen when it reached its person elsewhere (by
    /// voice or Slack), where no Desk answers it; or takes it back out of
    /// History when it was `delivered` nowhere. Then tells its person's
    /// Desks.
    async fn settle_reminder(
        &self,
        job: &ScheduledJob,
        notice: &crate::notices::Notice,
        placed: Option<&crate::desk_surface::Delivered>,
        delivered: bool,
    ) {
        let Some(store) = self.notices.get() else {
            return;
        };
        let settled = match (placed, delivered) {
            (Some(at), _) => {
                store
                    .placed(notice.id, &at.session_id, &at.message_id)
                    .await
            }
            (None, true) => store
                .act(
                    &notice.owner,
                    notice.id,
                    crate::notices::Action::Seen,
                    None,
                    Utc::now(),
                )
                .await
                .map(drop),
            (None, false) => store.withdraw(&notice.owner, notice.id).await,
        };
        if let Err(e) = settled {
            warn!(job_id = %job.id, error = %format!("{e:#}"), "Settling a reminder in its person's History");
        }
        if delivered {
            crate::notices::changed(&notice.owner).await;
        }
    }

    /// Send a system event's `text` to its owner's Slack DM, else to the
    /// channel it names. Whether it went, or had nowhere to go.
    async fn deliver_system_event_to_slack(
        &self,
        job: &ScheduledJob,
        text: &str,
        channel_id: Option<&str>,
        user_id: Option<&str>,
    ) -> bool {
        // Always deliver to DM via open_conversation for reliability.
        // Stored channel_id/thread_id can become stale after token
        // rotation or thread deletion.
        let service = self.service();
        let registry = service.surface_registry.read().await;
        let mut delivered = false;

        let slack_uid = user_id.and_then(|uid| {
            let mapped = self.slack_user_for_dm(uid);
            if mapped.is_none() {
                warn!(
                    job_id = %job.id,
                    user_id = %uid,
                    "System-event owner has no linked Slack id — using stored channel"
                );
            }
            mapped
        });
        if let Some(uid) = slack_uid {
            match registry
                .resolve_user_dm(
                    "slack",
                    &uid,
                    workforce_common::channels::ChannelHint::default(),
                )
                .await
            {
                Ok((surface, dm_channel)) => {
                    info!(
                        job_id = %job.id,
                        dm_channel = %dm_channel,
                        "Delivering system event to DM"
                    );
                    match surface
                        .send_message(&OutboundMessage {
                            channel: dm_channel,
                            text: text.to_string(),
                            thread_id: None,
                            username: None,
                            icon_url: None,
                            blocks: None,
                            outside: false,
                        })
                        .await
                    {
                        Ok(_) => delivered = true,
                        Err(e) => {
                            error!(
                                job_id = %job.id,
                                error = %e,
                                "Failed to deliver system event"
                            );
                        }
                    }
                }
                Err(e) => {
                    error!(
                        job_id = %job.id,
                        user_id = %uid,
                        error = %e,
                        "Failed to open DM for system event"
                    );
                }
            }
        } else if let Some(cid) = channel_id {
            // Fallback: no user_id or no linked Slack id — stored channel
            for surface in registry.all() {
                match surface
                    .send_message(&OutboundMessage {
                        channel: cid.to_string(),
                        text: text.to_string(),
                        thread_id: None,
                        username: None,
                        icon_url: None,

                        blocks: None,
                        outside: false,
                    })
                    .await
                {
                    Ok(_) => delivered = true,
                    Err(e) => {
                        error!(
                            job_id = %job.id,
                            error = %e,
                            "Failed to deliver system event to channel"
                        );
                    }
                }
            }
        } else {
            // Nowhere to deliver is not a failed delivery: retrying
            // would only find nowhere again.
            warn!(job_id = %job.id, name = %job.name, "No user_id or channel_id — skipping surface delivery");
            delivered = true;
        }
        delivered
    }

    /// Send a reminder's `text` to `user_id`'s Slack DM. Whether it went.
    async fn deliver_via_slack_dm(&self, job: &ScheduledJob, user_id: &str, text: &str) -> bool {
        let reminder_text = format!("\u{1f514} *Reminder:* {}", text);
        match slack_dm(&self.service(), user_id, reminder_text).await {
            Ok(()) => {
                info!(
                    job_id = %job.id,
                    user_id = %user_id,
                    "Reminder delivered via DM"
                );
                true
            }
            Err(e) => {
                error!(
                    job_id = %job.id,
                    user_id = %user_id,
                    error = %format!("{e:#}"),
                    "Failed to deliver reminder"
                );
                false
            }
        }
    }

    /// Whom a job's spend is billed to: its explicit bill-to, else, when no
    /// person runs it, the person its background work falls to.
    fn billing_of(&self, job: &ScheduledJob) -> Option<String> {
        job.bill_to_identity_id
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.service()
                    .background_principal(job.effective_run_as_identity())
                    .bill_to
            })
    }

    /// Execute a job and return a run record, answering to the Desk
    /// conversation it was made in, unattended, when it was made in one.
    async fn execute_job(&self, job: &ScheduledJob) -> JobRunRecord {
        // Only where it answers in Desk: a job naming a channel answers
        // there, and isn't the Desk conversation's work.
        let desk = desk_target(job).zip(job.owner()).map(|(target, owner)| {
            workforce_common::channels::desk::DeskScope {
                target: target.clone(),
                owner: owner.to_string(),
                attended: false,
                relayed: false,
                relayed_by: None,
            }
        });
        let run = workforce_agent::runner::with_desk(desk, self.execute_job_as(job));
        // An agent's turn on a schedule is background work: the plan guard
        // holds it while the person's plan is nearly full, and counts what
        // it uses toward the job.
        match &job.payload {
            JobPayload::AgentTurn { .. } => {
                let work = job.work(self.service().agent_id.as_str());
                workforce_common::work_use::within(work, run).await
            }
            _ => run.await,
        }
    }

    /// [`Self::execute_job`] as the job's `run_as_identity_id` or
    /// `creator_identity_id`, scoped as `CURRENT_USER_ID` for the duration so
    /// credential resolution and memory scoping use the correct identity.
    /// Jobs without an identity (legacy or system-created) run without user
    /// context. The job is billed as [`Self::billing_of`] says.
    async fn execute_job_as(&self, job: &ScheduledJob) -> JobRunRecord {
        let billing = self.billing_of(job).unwrap_or_default();
        // What it asks is said to come from the job.
        let run = workforce_agent::runner::with_run_source(
            Some(workforce_agent::runner::RunSource::new(
                workforce_agent::runner::RunKind::Job,
                &job.id,
                &job.name,
            )),
            self.execute_job_inner(job),
        );
        // Billing scoped even when empty: an empty value is treated as unset
        // by `current_billing_identity_id`, so nesting stays uniform.
        match job.effective_run_as_identity() {
            Some(id) => {
                workforce_agent::runner::CURRENT_USER_ID
                    .scope(
                        id.to_string(),
                        workforce_agent::runner::CURRENT_BILLING_IDENTITY.scope(billing, run),
                    )
                    .await
            }
            None => {
                workforce_agent::runner::CURRENT_BILLING_IDENTITY
                    .scope(billing, run)
                    .await
            }
        }
    }

    async fn execute_job_inner(&self, job: &ScheduledJob) -> JobRunRecord {
        info!(job_id = %job.id, name = %job.name, "Executing scheduled job");
        let started_at = Utc::now();
        let start = std::time::Instant::now();
        let service = self.service();
        let kept = job.pinned_session();
        let note = (kept.is_some() && !self.may_pin(&job.schedule)).then_some(RAN_FRESH_BY_POLICY);
        let session = kept.filter(|_| note.is_none());

        let (success, output, delivered) = match &job.payload {
            JobPayload::SystemEvent {
                text,
                channel_id,
                thread_id: _,
                user_id,
            } => {
                info!(job_id = %job.id, name = %job.name, "Delivering system event");
                // One made in Desk is delivered there, or retried: never to
                // a Slack DM it was not asked from.
                let delivered = match desk_targeted(job) {
                    true => self
                        .deliver_via_desk(job, fired(job, DeliveryKind::Job, text))
                        .await
                        .is_some(),
                    false => {
                        self.deliver_system_event_to_slack(
                            job,
                            text,
                            channel_id.as_deref(),
                            user_id.as_deref(),
                        )
                        .await
                    }
                };

                (true, text.clone(), delivered)
            }
            JobPayload::AgentTurn {
                message,
                channel: _,
                channel_id,
                thread_id: _,
                user_id,
                model,
                max_rounds,
                agent_owns_delivery,
                tools,
            } => {
                // Pre-flight budget check so a denied job records a run
                // FAILURE (feeding the consecutive-failure auto-disable)
                // instead of delivering the same refusal to its channel on
                // every fire. `process_message` still backstops this.
                let on_plan = crate::turn_loop::plan_login(&service, model.as_deref()).await;
                match service.cost_governor.preflight_on(
                    service.agent_id.as_str(),
                    job.effective_billing_identity(),
                    crate::cost_governor::OnPlan {
                        login: on_plan.as_ref(),
                    },
                ) {
                    // Using far more of the person's plan than it usually
                    // does: switched off, and its owner told once, as it is
                    // switched off.
                    crate::cost_governor::Admission::Stopped { why: reason, .. } => {
                        self.stop_as_runaway(job, &reason).await;
                        return self.finish_record(
                            job,
                            started_at,
                            start,
                            true,
                            format!("{SKIPPED_PREFIX} stopped by the plan guard: {reason}"),
                            true,
                        );
                    }
                    // The person's plan is nearly full: the job waits, as
                    // under a hold, and goes on once the plan has room.
                    crate::cost_governor::Admission::Waits(reason) => {
                        info!(job_id = %job.id, name = %job.name, %reason, "Job run waits on the person's plan");
                        return self.finish_record(
                            job,
                            started_at,
                            start,
                            true,
                            format!("{SKIPPED_PREFIX} waiting on the plan: {reason}"),
                            true,
                        );
                    }
                    crate::cost_governor::Admission::Deny(reason) => {
                        warn!(job_id = %job.id, name = %job.name, %reason, "Job run denied by budget");
                        return self.finish_record(job, started_at, start, false, reason, false);
                    }
                    // The person's budget on Desk holds the agent: the job
                    // waits, it isn't failing. A skip, never counted toward
                    // the auto-disable, and told nowhere (the Floor asks).
                    crate::cost_governor::Admission::Held(reason) => {
                        info!(job_id = %job.id, name = %job.name, %reason, "Job run held by the person's budget");
                        return self.finish_record(
                            job,
                            started_at,
                            start,
                            true,
                            format!("{SKIPPED_PREFIX} held by Desk's breaker: {reason}"),
                            true,
                        );
                    }
                    crate::cost_governor::Admission::Proceed
                    | crate::cost_governor::Admission::Warn(_) => {}
                }

                // On the person's plan, a run takes at most `[budget.plan]
                // run_max_rounds` rounds (never more than it would anyway)
                // and `run_max_minutes` in all. Paid runs keep their own.
                let caps = service.config.budget.plan.clone();
                let capped = caps.enabled && on_plan.is_some();
                let max_rounds = match capped && caps.run_max_rounds > 0 {
                    true => Some(
                        crate::turn_loop::records::RoundCap::of(
                            *max_rounds,
                            *service.active_max_rounds.read(),
                            crate::turn_loop::records::Asker::Automated,
                            &service.effective_llm,
                        )
                        .rounds
                        .min(caps.run_max_rounds),
                    ),
                    false => *max_rounds,
                };
                let max_rounds = &max_rounds;
                // A job keeping its own session is never cut off mid-turn,
                // which would leave its conversation half written: its
                // rounds bound it.
                let run_minutes = match capped && session.is_none() {
                    true => caps.run_max_minutes,
                    false => 0,
                };

                // Always deliver to DM via open_conversation for reliability.
                // Resolve DM channel up front so we can pass it to process_message.
                // A job made in Desk answers there: its run has no Slack DM.
                let effective_cid = match user_id
                    .as_ref()
                    .filter(|_| !desk_targeted(job))
                    .map(|uid| (uid, self.slack_user_for_dm(uid)))
                {
                    Some((_, Some(slack_uid))) => {
                        let registry = service.surface_registry.read().await;
                        match registry
                            .resolve_user_dm(
                                "slack",
                                &slack_uid,
                                workforce_common::channels::ChannelHint::default(),
                            )
                            .await
                        {
                            Ok((_, dm_channel)) => Some(dm_channel),
                            Err(e) => {
                                warn!(
                                    job_id = %job.id,
                                    user_id = %slack_uid,
                                    error = %e,
                                    "Failed to open DM for agent job, falling back to stored channel"
                                );
                                channel_id.clone()
                            }
                        }
                    }
                    Some((uid, None)) => {
                        warn!(
                            job_id = %job.id,
                            user_id = %uid,
                            "Job owner has no linked Slack id — using stored channel"
                        );
                        channel_id.clone()
                    }
                    None => channel_id.clone().filter(|_| !desk_targeted(job)),
                };
                let author = run_author(job, &self.jobs.read().await);

                // The task_id mirrors the per-run channel so every
                // cost_record emitted by `process_message` carries it,
                // which the scheduler-history LEFT JOIN then aggregates.
                let started_at = Utc::now();
                let isolated_channel = isolated_run_channel("scheduler", &job.id, started_at);
                let ch = session.as_deref().unwrap_or(&isolated_channel);
                let _alone_in_its_session = match session {
                    Some(_) => Some(self.pinned_run.lock().await),
                    None => None,
                };
                let task_id = isolated_channel.clone();

                // Scope the delivery channel for the run's messaging tools. The
                // prompt's per-user privacy is decided from the `channel_id` and
                // `author` arguments below (see `prompt_privacy`), not this
                // task-local, so a job delivering to a shared channel, or one
                // anybody but its run_as identity is in charge of, never loads
                // that identity's private context.
                let turn = workforce_agent::runner::CURRENT_CHANNEL_ID.scope(
                    effective_cid.clone().unwrap_or_default(),
                    workforce_agent::runner::with_tool_whitelist(
                        tools.as_deref().map(|tools| match session {
                            Some(_) => workforce_agent::runner::ToolWhitelist::for_turn(tools),
                            None => workforce_agent::runner::ToolWhitelist::for_own_session(tools),
                        }),
                        service.process_turn(
                            ch,
                            "scheduler",
                            message,
                            None,
                            None,
                            effective_cid.as_deref(),
                            None, // Always top-level DM, not thread
                            None,
                            *max_rounds,
                            model.as_deref(),
                            Some(&task_id),
                            None,
                            job.effective_run_as_identity(),
                            author,
                        ),
                    ),
                );
                // Whether the run read outside content: what it answers is
                // then posted marked so.
                let armed = workforce_agent::security::monitor::Armed::new();
                let turn = workforce_agent::runner::with_guard_keeper(Some(armed.keeper()), turn);
                let turn =
                    descending_from((!is_own(job)).then(|| ON_BEHALF_ORIGIN.to_string()), turn);
                let process_result = match run_capped(turn, run_minutes).await {
                    Some(result) => result,
                    // Cut off, as a skip: a long run is not a failing job.
                    None => {
                        let reason = format!(
                            "{SKIPPED_PREFIX} stopped after {run_minutes} minutes, the most one scheduled run on your plan may take ([budget.plan] run_max_minutes)"
                        );
                        warn!(job_id = %job.id, name = %job.name, %reason, "Job run cut off");
                        return self.finish_record(job, started_at, start, true, reason, false);
                    }
                };
                let process_result = match process_result {
                    Ok(crate::serve::TurnOutcome::Answered(response)) => Ok((response, true)),
                    Ok(crate::serve::TurnOutcome::Stopped(stop)) => {
                        warn!(job_id = %job.id, name = %job.name, reason = %stop.reason(), "Job run stopped");
                        // A suspension is told nowhere: the job is held.
                        match stop.notice() {
                            Some(notice) => Ok((notice, false)),
                            None => {
                                return self.finish_record(
                                    job,
                                    started_at,
                                    start,
                                    false,
                                    stop.reason(),
                                    false,
                                )
                            }
                        }
                    }
                    // Held by the plan guard at the turn itself (its plan
                    // filled, or it ran away, after the check above): a
                    // skip, never a failure; a runaway is stopped and told.
                    Ok(crate::serve::TurnOutcome::Skipped(crate::serve::Skip::Denied(reason)))
                        if reason.starts_with(crate::plan_guard::WAITS_PREFIX)
                            || crate::plan_guard::PlanGuard::global()
                                .is_stopped(&format!("job:{}", job.id)) =>
                    {
                        if !reason.starts_with(crate::plan_guard::WAITS_PREFIX) {
                            self.stop_as_runaway(job, &reason).await;
                        }
                        return self.finish_record(
                            job,
                            started_at,
                            start,
                            true,
                            format!("{SKIPPED_PREFIX} held by the plan guard: {reason}"),
                            true,
                        );
                    }
                    Ok(crate::serve::TurnOutcome::Skipped(skip)) => {
                        warn!(
                            job_id = %job.id,
                            name = %job.name,
                            reason = %skip,
                            "Job run skipped"
                        );
                        return self.finish_record(
                            job,
                            started_at,
                            start,
                            false,
                            skip.to_string(),
                            false,
                        );
                    }
                    Err(e) => Err(e),
                };

                let finished_at = Utc::now();
                let duration_ms = (finished_at - started_at).num_milliseconds().max(0) as u64;
                let (success, error_str) = match &process_result {
                    Ok((_, true)) => (true, None),
                    Ok((reason, false)) => (false, Some(reason.clone())),
                    Err(e) => (false, Some(e.to_string())),
                };
                if let Err(e) = service.telemetry_store.record_task_telemetry(
                    &workforce_common::persistence::TaskTelemetryRecord {
                        agent_id: service.agent_id.as_str().to_string(),
                        model: String::new(),
                        provider: "scheduler".to_string(),
                        input_tokens: 0,
                        output_tokens: 0,
                        cache_creation_input_tokens: 0,
                        cache_read_input_tokens: 0,
                        cost_usd: 0.0,
                        rounds: 0,
                        duration_ms,
                        tool_invocation_count: 0,
                        success,
                        error_type: error_str
                            .as_deref()
                            .map(|s| workforce_common::text::truncate_with_ellipsis(s, 80)),
                        retry_count: 0,
                        task_type: Some(format!("scheduler:{}", job.id)),
                        task_id: Some(task_id.clone()),
                        started_at: started_at.to_rfc3339(),
                        completed_at: finished_at.to_rfc3339(),
                        forecast_cost_usd: None,
                        forecast_rounds: None,
                        forecast_confidence: None,
                        team_id: None,
                        session_id: None,
                        model_switches: None,
                        ticket_id: None,
                        identity_id: job.effective_billing_identity().map(str::to_string),
                        description: Some(workforce_common::text::truncate_with_ellipsis(
                            &job.name, 200,
                        )),
                    },
                    &[],
                    &[],
                ) {
                    warn!(job_id = %job.id, error = %e, "Failed to record scheduler telemetry");
                }

                match process_result {
                    Ok((response, answered)) => {
                        info!(job_id = %job.id, name = %job.name, "Agent job executed");
                        // A stopped run's reason is the scheduler's to deliver
                        // whoever owns delivery: the agent posted no result.
                        // An answer of nothing to say is no one's to deliver.
                        let agent_owns_delivery = answered
                            && (*agent_owns_delivery
                                || crate::hub_core::schedules::says_nothing(&response));
                        // A job asked from a voice bridge answers on it, and one
                        // made in Desk in its conversation; the Slack DM below
                        // stays the voice fallback. Self-delivering jobs already
                        // posted during the turn, so delivering again would
                        // double-deliver.
                        let mut delivered = !agent_owns_delivery
                            && (self.deliver_via_voice(job, &response).await
                                || self
                                    .deliver_via_desk(job, turn_delivery(job, &response, answered))
                                    .await
                                    .is_some());

                        // Send the agent's final text to the job's destination —
                        // UNLESS the job owns its own delivery (it self-posts the
                        // result during the turn), in which case the scheduler
                        // staying silent is what prevents the duplicate
                        // "report + chatty `Done`" double-post. A Desk job whose
                        // delivery failed is retried, never counted delivered.
                        if !delivered {
                            if agent_owns_delivery
                                || (effective_cid.is_none() && !desk_targeted(job))
                            {
                                // Self-posting jobs and jobs with no destination
                                // have nothing for the scheduler to deliver; an
                                // undelivered run must mean a real send failure so
                                // the tick's failure counter stays meaningful.
                                delivered = true;
                            } else if let Some(ref cid) = effective_cid {
                                let registry = service.surface_registry.read().await;
                                for surface in registry.all() {
                                    match surface
                                        .send_message(&OutboundMessage {
                                            channel: cid.clone(),
                                            text: response.clone(),
                                            thread_id: None,
                                            username: None,
                                            icon_url: None,

                                            blocks: None,
                                            outside: armed.is_armed(),
                                        })
                                        .await
                                    {
                                        Ok(_) => delivered = true,
                                        Err(e) => {
                                            error!(
                                                job_id = %job.id,
                                                platform = %surface.platform(),
                                                error = %e,
                                                "Failed to deliver agent response to surface"
                                            );
                                        }
                                    }
                                }
                            }
                        }

                        (answered, response, delivered)
                    }
                    Err(e) => {
                        error!(job_id = %job.id, error = %e, "Agent job execution failed");
                        (false, e.to_string(), false)
                    }
                }
            }
            JobPayload::Reminder { text, user_id } => {
                info!(job_id = %job.id, name = %job.name, user_id = %user_id, "Delivering reminder");
                // The device or Desk conversation the reminder was asked from
                // comes first; a voice failure (bridge offline) falls back to
                // the Slack DM, and a failure of every one rides the existing
                // retry-with-backoff, so the reminder still arrives.
                let delivered = self.deliver_reminder(job, text, user_id).await;

                (true, text.clone(), delivered)
            }
            JobPayload::WorkflowStart {
                workflow_id,
                payload,
                channel_id,
                thread_id,
            } => match service.workflow_runtime() {
                None => {
                    error!(
                        job_id = %job.id,
                        workflow_id = %workflow_id,
                        "WorkflowStart dispatched but WorkflowRuntime is not registered on AgentService"
                    );
                    (false, "WorkflowRuntime not available".to_string(), false)
                }
                Some(runtime) => match runtime
                    .automated_run_block(workflow_id, job.effective_run_as_identity())
                    .await
                {
                    // A suspended person's schedule is held, not failing: it
                    // must not count towards the auto-disable that would
                    // leave it off once they are back. The next schedule
                    // sync drops it until then.
                    Some(crate::workflow_runtime::AutomatedRunBlock::Inactive)
                        if job
                            .effective_run_as_identity()
                            .is_some_and(|person| service.suspended(person).is_some()) =>
                    {
                        info!(
                            job_id = %job.id,
                            workflow_id = %workflow_id,
                            "Scheduled workflow held: the person it runs as is suspended"
                        );
                        (
                            true,
                            format!("{SKIPPED_PREFIX} the person it runs as is suspended"),
                            false,
                        )
                    }
                    Some(block) => {
                        warn!(
                            job_id = %job.id,
                            workflow_id = %workflow_id,
                            %block,
                            "Scheduled workflow suspended"
                        );
                        (false, format!("suspended: {block}"), false)
                    }
                    // A slot firing while the workflow already has `max_concurrent`
                    // instances active (running, or parked at an approval gate)
                    // would stack another and its duplicate channel posts. Skip
                    // counts as a successful occurrence — the job advances to its
                    // next slot — and names a blocking instance so a starved
                    // schedule is diagnosable from the run history. A store error
                    // falls through to start: the guard must not wedge a schedule.
                    None => {
                        let active =
                            runtime
                                .blocking_instance(workflow_id)
                                .await
                                .unwrap_or_else(|e| {
                                    warn!(
                                        job_id = %job.id,
                                        workflow_id = %workflow_id,
                                        error = %e,
                                        "Concurrency check failed — starting anyway"
                                    );
                                    None
                                });
                        if let Some(active) = active {
                            warn!(
                                job_id = %job.id,
                                workflow_id = %workflow_id,
                                blocking_instance = %active,
                                "Skipping scheduled workflow start: the workflow is at its max_concurrent"
                            );
                            (
                                true,
                                format!("{SKIPPED_PREFIX} instance {active} still active and the workflow is at max_concurrent"),
                                false,
                            )
                        } else {
                            match Arc::clone(runtime)
                                .start_workflow(
                                    workflow_id,
                                    payload.clone(),
                                    channel_id.clone(),
                                    thread_id.clone(),
                                    None,
                                    None,
                                )
                                .await
                            {
                                Ok(instance_id) => {
                                    info!(
                                        job_id = %job.id,
                                        workflow_id = %workflow_id,
                                        instance_id = %instance_id,
                                        "Scheduled workflow started"
                                    );
                                    (true, format!("started instance {instance_id}"), false)
                                }
                                Err(e) => {
                                    error!(
                                        job_id = %job.id,
                                        workflow_id = %workflow_id,
                                        error = %e,
                                        "Failed to start scheduled workflow"
                                    );
                                    (false, e.to_string(), false)
                                }
                            }
                        }
                    }
                },
            },
            JobPayload::MonitorSweep => match service.monitor_engine() {
                None => (false, "MonitorEngine not available".to_string(), false),
                Some(engine) => {
                    engine.sweep_all().await;
                    (true, "monitor sweep complete".to_string(), false)
                }
            },
            JobPayload::CrewSummary { evening } => {
                #[cfg(feature = "postgres")]
                {
                    match crate::desk_crew::run_summary(&service, *evening).await {
                        Ok(reply) => (true, reply, true),
                        Err(e) => (false, e, false),
                    }
                }
                #[cfg(not(feature = "postgres"))]
                {
                    let _ = evening;
                    (false, "Desk is not on in this hub".to_string(), false)
                }
            }
            JobPayload::Consolidation { identity_id } => {
                match crate::memory_consolidation::execute(
                    &service,
                    identity_id.as_deref(),
                    &job.id,
                    self.cancel.get(),
                )
                .await
                {
                    Ok(summary) => (true, summary, true),
                    Err(e) => (false, e.to_string(), false),
                }
            }
        };

        JobRunRecord {
            note: note.map(str::to_string),
            ..self.finish_record(job, started_at, start, success, output, delivered)
        }
    }

    fn finish_record(
        &self,
        job: &ScheduledJob,
        started_at: DateTime<Utc>,
        start: std::time::Instant,
        success: bool,
        output: String,
        delivered: bool,
    ) -> JobRunRecord {
        JobRunRecord {
            job_id: job.id.clone(),
            job_name: job.name.clone(),
            started_at,
            finished_at: Utc::now(),
            duration_ms: start.elapsed().as_millis() as u64,
            success,
            output: workforce_common::text::truncate_str(&output, 500).to_string(),
            delivered,
            note: None,
            // As the job was handed to this run: `job` is that copy.
            owner: job.owner().map(str::to_string),
        }
    }

    /// Keep a run in the job store. One that can't be kept is said in the
    /// log and missing from the history, never retried.
    pub(crate) async fn push_history(&self, record: JobRunRecord) {
        let kept = match self.job_store().await {
            Ok(store) => store.record_run(&record).await,
            Err(e) => Err(e),
        };
        if let Err(e) = kept {
            warn!(job_id = %record.job_id, error = %format!("{e:#}"), "Keeping a scheduled job's run failed");
        }
    }

    /// The persistence backend, built from `[scheduler_store]` on first use.
    async fn job_store(&self) -> eyre::Result<Arc<dyn crate::scheduler_store::JobStore>> {
        self.store
            .get_or_try_init(|| async {
                let service = self.service();
                crate::scheduler_store::build_job_store(
                    &service.config,
                    &self.data_dir,
                    service.agent_id.as_str(),
                )
                .await
            })
            .await
            .cloned()
    }

    /// Persist a mutation. The file backend rewrites the whole list; the
    /// Postgres backend applies exactly `change`, so peer instances can't
    /// clobber each other's jobs. Failures warn (as the file write always
    /// has). MUST be called while still holding the `jobs` write guard that
    /// made the mutation (pass its contents as `all`): the memory write and
    /// the store write form one atomic step against
    /// [`Self::refresh_from_shared_store`], which takes the same lock —
    /// otherwise a refresh could resurrect a just-deleted job.
    async fn persist_change(
        &self,
        all: &[ScheduledJob],
        change: crate::scheduler_store::JobChange<'_>,
    ) {
        if let Err(e) = self.store_change(all, change).await {
            warn!(error = %format!("{e:#}"), "Failed to persist scheduler jobs");
        }
    }

    /// [`Self::persist_change`], for a caller that must know it was stored.
    async fn store_change(
        &self,
        all: &[ScheduledJob],
        change: crate::scheduler_store::JobChange<'_>,
    ) -> eyre::Result<()> {
        self.job_store().await?.persist(all, change).await
    }

    /// On a shared (Postgres) backend, refresh the in-memory list so edits
    /// made by peer instances become visible — at most every 5s. The write
    /// lock is held across the load AND the swap so no local mutation (which
    /// persists under the same lock) can interleave and be reverted.
    async fn refresh_from_shared_store(&self) {
        let due = refresh_due(
            &mut self
                .last_store_refresh
                .lock()
                .expect("refresh mutex poisoned"),
            std::time::Duration::from_secs(5),
        );
        if due {
            let mut jobs = self.jobs.write().await;
            self.reload_from_shared_store(&mut jobs).await;
        }
    }

    /// The jobs as the store holds them, for a change that must not be made
    /// from an older copy: what a shared store answers, or `held`, the list
    /// under its guard, which is what a store only this instance writes has.
    async fn stored_jobs(&self, held: &[ScheduledJob]) -> eyre::Result<Vec<ScheduledJob>> {
        let store = self.job_store().await?;
        match store.is_shared() {
            true => store.load_all().await,
            false => Ok(held.to_vec()),
        }
    }

    /// Replace `jobs` (the list under its write guard) with what a shared
    /// store holds now. A store only this instance writes is already what
    /// `jobs` holds.
    async fn reload_from_shared_store(&self, jobs: &mut Vec<ScheduledJob>) {
        let Ok(store) = self.job_store().await else {
            return;
        };
        if !store.is_shared() {
            return;
        }
        match store.load_all().await {
            Ok(fresh) => *jobs = fresh,
            Err(e) => warn!(error = %e, "Refreshing scheduler jobs from shared store failed"),
        }
    }
}

/// Whether a shared-store refresh is due, stamping `last` when it is.
fn refresh_due(last: &mut Option<std::time::Instant>, interval: std::time::Duration) -> bool {
    match *last {
        Some(at) if at.elapsed() < interval => false,
        _ => {
            *last = Some(std::time::Instant::now());
            true
        }
    }
}

/// Calculate the next run time for a schedule.
///
/// `default_tz` is used for cron expressions that don't specify their own timezone.
/// Reject schedules an owned (human/agent-created) job may not use: anything
/// recurring faster than `min_secs`, a zero interval, or an unparseable cron.
/// `min_secs == 0` disables the floor. One-shots (`At`) always pass.
pub fn validate_schedule(
    schedule: &Schedule,
    min_secs: u64,
    now: &DateTime<Utc>,
    default_tz: Tz,
) -> Result<(), String> {
    match schedule {
        Schedule::At { .. } => Ok(()),
        Schedule::Every { every_secs, .. } => {
            if *every_secs == 0 {
                return Err("`every_secs` must be greater than zero".to_string());
            }
            if min_secs > 0 && *every_secs < min_secs {
                return Err(format!(
                    "Recurring interval {every_secs}s is below the minimum of {min_secs}s \
                     (`[budget] min_recurring_interval_secs`). Use a coarser schedule, or an \
                     event-driven monitor for reply/urgent-change watching."
                ));
            }
            Ok(())
        }
        Schedule::Cron { expr, tz } => {
            let first = cron_next_run(expr, tz.as_deref(), now, default_tz)
                .ok_or_else(|| format!("Invalid cron expression '{expr}'"))?;
            if min_secs > 0 {
                let probe = first + chrono::Duration::seconds(1);
                if let Some(second) = cron_next_run(expr, tz.as_deref(), &probe, default_tz) {
                    let gap = (second - first).num_seconds().max(0) as u64;
                    if gap < min_secs {
                        return Err(format!(
                            "Cron '{expr}' fires every {gap}s, below the minimum of {min_secs}s \
                             (`[budget] min_recurring_interval_secs`)."
                        ));
                    }
                }
            }
            Ok(())
        }
    }
}

#[async_trait::async_trait]
impl crate::hosts::SchedulerHost for Scheduler {
    async fn add_reminder(&self, owner: &str, reminder: Reminder) -> Result<ScheduledJob, String> {
        Scheduler::add_reminder(self, owner, reminder).await
    }

    async fn edit_reminder(
        &self,
        job_id: &str,
        reminder: Reminder,
        editor: &str,
    ) -> Result<Option<ScheduledJob>, String> {
        Scheduler::edit_reminder(self, job_id, reminder, editor).await
    }

    async fn set_messaging_context(
        &self,
        session_key: &str,
        channel_id: String,
        thread_id: Option<String>,
    ) {
        Scheduler::set_messaging_context(self, session_key, channel_id, thread_id).await
    }

    async fn get_messaging_context(&self, session_key: &str) -> Option<(String, Option<String>)> {
        Scheduler::get_messaging_context(self, session_key).await
    }

    async fn clear_messaging_context(&self, session_key: &str) {
        Scheduler::clear_messaging_context(self, session_key).await
    }

    async fn list_jobs(&self) -> Vec<ScheduledJob> {
        Scheduler::list_jobs(self).await
    }

    async fn get_job(&self, job_id: &str) -> Option<ScheduledJob> {
        Scheduler::get_job(self, job_id).await
    }

    fn job_spend(&self, job_id: &str) -> Option<f64> {
        Scheduler::job_spend(self, job_id)
    }

    async fn add_job_with_desc(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
    ) -> Result<String, String> {
        Scheduler::add_job_with_desc(self, name, description, schedule, payload).await
    }

    async fn add_job_owned(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
        creator_identity_id: Option<String>,
        visibility: Option<String>,
    ) -> Result<String, String> {
        Scheduler::add_job_owned(
            self,
            name,
            description,
            schedule,
            payload,
            creator_identity_id,
            visibility,
        )
        .await
    }

    async fn update_job(
        &self,
        job_id: &str,
        edit: JobEdit,
        editor: &str,
    ) -> Result<Option<ScheduledJob>, EditRefused> {
        Scheduler::update_job(self, job_id, edit, editor).await
    }

    async fn remove_job(&self, job_id: &str) -> bool {
        Scheduler::remove_job(self, job_id).await
    }

    async fn remove_workflow_start_jobs(&self) -> usize {
        Scheduler::remove_workflow_start_jobs(self).await
    }

    async fn run_job_now(&self, job_id: &str) -> Option<JobRunRecord> {
        Scheduler::run_job_now(self, job_id).await
    }

    async fn recent_outcomes(
        &self,
        asked: &[RunsOf],
        n: usize,
    ) -> eyre::Result<HashMap<String, Outcomes>> {
        Scheduler::recent_outcomes(self, asked, n).await
    }

    async fn current_jobs(&self) -> Vec<ScheduledJob> {
        Scheduler::current_jobs(self).await
    }

    async fn forget_jobs(&self, ids: &[String]) -> usize {
        Scheduler::forget_jobs(self, ids).await
    }

    async fn runs_owned(&self) -> eyre::Result<Vec<RunsOwned>> {
        self.job_store().await?.runs_owned().await
    }

    async fn erase_person(&self, names: &[String]) -> eyre::Result<()> {
        Scheduler::erase_person(self, names).await
    }

    async fn release_jobs(&self, names: &[String]) -> eyre::Result<Vec<String>> {
        Scheduler::release_jobs(self, names).await
    }

    async fn hold_for_suspension(&self, names: &[String], apply: bool) -> Vec<ScheduledJob> {
        Scheduler::hold_for_suspension(self, names, apply).await
    }

    async fn retarget_desk(
        &self,
        owner: &str,
        retarget: &(dyn for<'t> Fn(&'t DeliveryTarget) -> Option<DeliveryTarget> + Send + Sync),
    ) -> Vec<String> {
        Scheduler::retarget_desk(self, owner, retarget).await
    }

    async fn reassign_jobs(
        &self,
        ids: Option<&[String]>,
        names: &[String],
        to: &str,
        editor: Option<&str>,
    ) -> eyre::Result<Vec<String>> {
        Scheduler::reassign_jobs(self, ids, names, to, editor).await
    }

    async fn release_suspension_holds(
        &self,
        suspended: &(dyn for<'p> Fn(&'p str) -> bool + Send + Sync),
        apply: bool,
    ) -> Vec<ScheduledJob> {
        Scheduler::release_suspension_holds(self, suspended, apply).await
    }

    async fn jobs_naming(&self, names: &[String]) -> eyre::Result<Vec<ScheduledJob>> {
        Scheduler::jobs_naming(self, names).await
    }

    async fn upsert_job(
        &self,
        name: &str,
        description: Option<&str>,
        schedule: Schedule,
        payload: JobPayload,
    ) -> Result<String, String> {
        Scheduler::upsert_job(self, name, description, schedule, payload).await
    }

    async fn keep_for(
        &self,
        person: &str,
        key: &str,
        job: Option<crate::hub_core::schedules::HubJob>,
    ) -> bool {
        Scheduler::keep_for(self, person, key, job).await
    }

    async fn update_job_run_as(&self, job_id: &str, identity_id: Option<String>) -> bool {
        Scheduler::update_job_run_as(self, job_id, identity_id).await
    }

    async fn update_job_identity(&self, job_id: &str, identity_id: Option<String>) -> bool {
        Scheduler::update_job_identity(self, job_id, identity_id).await
    }

    async fn update_job_bill_to(&self, job_id: &str, identity_id: Option<String>) -> bool {
        Scheduler::update_job_bill_to(self, job_id, identity_id).await
    }

    async fn latest_runs(&self, asked: &[RunsOf], n: usize) -> eyre::Result<Vec<JobRunRecord>> {
        Scheduler::latest_runs(self, asked, n).await
    }

    async fn job_run_history(&self, asked: &RunsOf) -> eyre::Result<Vec<JobRunRecord>> {
        Scheduler::job_run_history(self, asked).await
    }

    fn retire(&self) {
        Scheduler::retire(self)
    }

    async fn run(self: Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        Scheduler::run(self, cancel).await
    }
}

/// `turn`, cut off after `minutes` (0: never). `None` when it was.
async fn run_capped<F: std::future::Future>(turn: F, minutes: u32) -> Option<F::Output> {
    if minutes == 0 {
        return Some(turn.await);
    }
    let limit = std::time::Duration::from_secs(u64::from(minutes) * 60);
    let turn = workforce_agent::turn_journal::ends_within(limit, turn);
    tokio::time::timeout(limit, turn).await.ok()
}

#[cfg(all(test, feature = "postgres"))]
mod run_history_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::hub_core::schedules::{
        continued_session_channel, pinned_session_channel, PINNED_SESSION_PREFIX,
    };
    use crate::serve::Compose as _;
    use chrono::TimeZone;

    const DEFAULT_TZ: Tz = chrono_tz::UTC;

    fn job_run(output: &str, success: bool) -> JobRunRecord {
        JobRunRecord {
            job_id: "job".into(),
            job_name: "job".into(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            duration_ms: 0,
            success,
            output: output.into(),
            delivered: false,
            note: None,
            owner: None,
        }
    }

    #[test]
    fn outcomes_classify_the_latest_runs_as_skipped_at_the_cap_failed_or_started() {
        let runs = [
            job_run("done", true),
            job_run("boom", false),
            job_run(
                &format!("{SKIPPED_PREFIX} instance a still active and the workflow is at max_concurrent"),
                true,
            ),
            job_run("started", true),
            job_run("suspended: the owner is inactive", false),
        ];
        assert_eq!(
            outcomes(&runs, 12),
            Outcomes {
                considered: 5,
                started: 2,
                skipped: 1,
                failed: 2
            }
        );
        assert_eq!(
            outcomes(&runs, 3),
            Outcomes {
                considered: 3,
                started: 1,
                skipped: 1,
                failed: 1
            }
        );
        assert_eq!(outcomes(&runs[..0], 12), Outcomes::default());
    }

    #[test]
    fn refresh_due_first_call_then_gated_then_due_again() {
        let mut last = None;
        let gate = std::time::Duration::from_millis(50);
        assert!(refresh_due(&mut last, gate), "first call always refreshes");
        assert!(!refresh_due(&mut last, gate), "inside the window: gated");
        std::thread::sleep(gate);
        assert!(refresh_due(&mut last, gate), "past the window: due again");
    }

    #[test]
    fn next_run_at() {
        let now = Utc::now();
        let future = now + chrono::Duration::hours(1);
        let past = now - chrono::Duration::hours(1);

        assert!(next_run_time(&Schedule::At { at: future }, &now, DEFAULT_TZ).is_some());
        assert!(next_run_time(&Schedule::At { at: past }, &now, DEFAULT_TZ).is_none());
    }

    #[test]
    fn validate_schedule_floors_every() {
        let now = Utc::now();
        let every = |secs| Schedule::Every {
            every_secs: secs,
            anchor: None,
        };
        assert!(validate_schedule(&every(0), 300, &now, DEFAULT_TZ).is_err());
        assert!(validate_schedule(&every(13), 300, &now, DEFAULT_TZ).is_err());
        assert!(validate_schedule(&every(299), 300, &now, DEFAULT_TZ).is_err());
        assert!(validate_schedule(&every(300), 300, &now, DEFAULT_TZ).is_ok());
        assert!(validate_schedule(&every(3600), 300, &now, DEFAULT_TZ).is_ok());
        // Floor disabled: only the zero interval is rejected.
        assert!(validate_schedule(&every(13), 0, &now, DEFAULT_TZ).is_ok());
        assert!(validate_schedule(&every(0), 0, &now, DEFAULT_TZ).is_err());
    }

    #[test]
    fn validate_schedule_floors_cron_and_rejects_garbage() {
        let now = Utc::now();
        let cron = |expr: &str| Schedule::Cron {
            expr: expr.to_string(),
            tz: None,
        };
        // Every-minute cron is below a 300s floor; hourly and daily pass.
        assert!(validate_schedule(&cron("* * * * *"), 300, &now, DEFAULT_TZ).is_err());
        assert!(validate_schedule(&cron("0 * * * *"), 300, &now, DEFAULT_TZ).is_ok());
        assert!(validate_schedule(&cron("0 9 * * 1"), 300, &now, DEFAULT_TZ).is_ok());
        // Unparseable cron is rejected even with the floor off (previously it
        // was silently accepted and never fired).
        assert!(validate_schedule(&cron("not a cron"), 0, &now, DEFAULT_TZ).is_err());
    }

    #[test]
    fn validate_schedule_never_rejects_one_shots() {
        let now = Utc::now();
        let at = Schedule::At {
            at: now + chrono::Duration::seconds(5),
        };
        assert!(validate_schedule(&at, 300, &now, DEFAULT_TZ).is_ok());
    }

    #[test]
    fn runs_per_day_projects_cadence() {
        let now = Utc::now();
        let every = |secs| Schedule::Every {
            every_secs: secs,
            anchor: None,
        };
        assert_eq!(runs_per_day(&every(300), &now, DEFAULT_TZ), 288.0);
        assert_eq!(runs_per_day(&every(86_400), &now, DEFAULT_TZ), 1.0);
        assert_eq!(runs_per_day(&every(0), &now, DEFAULT_TZ), 0.0);
        let hourly = Schedule::Cron {
            expr: "0 * * * *".to_string(),
            tz: None,
        };
        assert_eq!(runs_per_day(&hourly, &now, DEFAULT_TZ), 24.0);
        let at = Schedule::At { at: now };
        assert_eq!(runs_per_day(&at, &now, DEFAULT_TZ), 0.0);
    }

    /// A pre-upgrade jobs.json row (no caps fields) must parse — `load_jobs`
    /// drops the WHOLE persisted file on any parse failure.
    #[test]
    fn legacy_job_row_without_cap_fields_parses() {
        let legacy = serde_json::json!({
            "id": "legacy-1",
            "name": "legacy",
            "schedule": { "kind": "every", "every_secs": 300 },
            "payload": { "kind": "agent_turn", "message": "hi" },
            "enabled": true,
            "created_at": "2026-08-13T15:00:18Z",
            "last_run": null,
            "next_run": null,
            "run_count": 42
        });
        let job: ScheduledJob = serde_json::from_value(legacy).unwrap();
        assert_eq!(job.run_count, 42);
        assert!(job.max_runs.is_none());
        assert!(job.budget_usd.is_none());
        assert!(job.expires_at.is_none());
    }

    fn test_config() -> workforce_common::settings::WorkforceConfig {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = workforce_common::settings::WorkforceConfig::default();
        cfg.hub.data_dir = tmp.path().to_string_lossy().to_string();
        cfg.memory.db_path = std::path::Path::new(&cfg.hub.data_dir)
            .join("memory.db")
            .to_string_lossy()
            .into_owned();
        cfg.llm.api_key = Some("test-key".into());
        std::mem::forget(tmp);
        cfg
    }

    pub(super) async fn test_service() -> Arc<AgentService> {
        crate::serve::AgentService::from_config(test_config(), None)
            .await
            .expect("test service")
    }

    async fn test_scheduler() -> Arc<Scheduler> {
        Arc::new(Scheduler::new(test_service().await))
    }

    /// Whatever tool asks, a talk makes, changes and runs no job: its run
    /// would be held to nothing.
    #[tokio::test]
    async fn a_talk_makes_changes_and_runs_no_job() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job("digest", hourly(), turn_payload())
            .await
            .unwrap();
        let before = sched.get_job(&id).await.unwrap();
        workforce_agent::runner::CURRENT_SESSION_KEY
            .scope(workforce_agent::talk::testing::new_channel("sam"), async {
                assert!(sched
                    .add_job("new", hourly(), turn_payload())
                    .await
                    .is_err());
                for name in ["digest", "new"] {
                    assert!(sched
                        .upsert_job(name, None, hourly(), reminder_payload())
                        .await
                        .is_err());
                }
                let renamed = JobEdit {
                    name: Some("theirs".into()),
                    ..JobEdit::default()
                };
                assert!(sched.update_job(&id, renamed, "sam").await.is_err());
                assert!(!sched.update_job_run_as(&id, Some("sam".into())).await);
                assert!(!sched.update_job_identity(&id, Some("sam".into())).await);
                assert!(!sched.update_job_bill_to(&id, Some("sam".into())).await);
                assert!(sched.run_job_now(&id).await.is_none());
            })
            .await;
        assert_eq!(sched.list_jobs().await.len(), 1);
        let after = sched.get_job(&id).await.unwrap();
        assert_eq!(
            (after.name, after.run_as_identity_id, after.run_count),
            (before.name, before.run_as_identity_id, before.run_count)
        );
    }

    /// The hub's own job for a person is added once, theirs, uncapped and
    /// answering in their Desk, and removed once it isn't wanted; another
    /// person's is a job of its own.
    #[tokio::test]
    async fn a_hub_job_is_kept_once_for_its_person_uncapped_and_removed_when_unwanted() {
        let sched = test_scheduler().await;
        let job = crate::desk_connections::approvals::job;
        assert!(sched.keep_for("ann", "watch", Some(job())).await);
        assert!(
            !sched.keep_for("ann", "watch", Some(job())).await,
            "kept once"
        );
        assert!(sched.keep_for("bob", "watch", Some(job())).await);
        let jobs = sched.list_jobs().await;
        let ann = jobs.iter().find(|j| j.owner() == Some("ann")).unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(
            (ann.max_runs, ann.budget_usd, ann.expires_at),
            (None, None, None)
        );
        assert!(desk_target(ann).is_some() && ann.next_run.is_some());
        let renamed = JobEdit {
            name: Some("My bank reminder".into()),
            ..JobEdit::default()
        };
        sched.update_job(&ann.id, renamed, "ann").await.unwrap();
        assert!(
            !sched.keep_for("ann", "watch", Some(job())).await,
            "a rename is still the same job"
        );
        assert!(sched.keep_for("ann", "watch", None).await);
        assert!(!sched.keep_for("ann", "watch", None).await);
        let left = sched.list_jobs().await;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].owner(), Some("bob"));
    }

    #[test]
    fn an_answer_of_nothing_to_say_is_delivered_nowhere() {
        use crate::hub_core::schedules::says_nothing;
        for quiet in [
            "NOTHING_TO_SAY",
            " `NOTHING_TO_SAY`\n",
            "**NOTHING_TO_SAY.**",
        ] {
            assert!(says_nothing(quiet), "{quiet}");
        }
        assert!(!says_nothing(
            "NatWest's approval lapses about 3 Feb. NOTHING_TO_SAY"
        ));
        assert!(!says_nothing(""));
    }

    /// The creator a reminder added inside a turn run as `principal`, and
    /// billed to `billed`, records.
    async fn creator_in_turn(sched: &Scheduler, principal: &str, billed: &str) -> Option<String> {
        let id = workforce_agent::runner::CURRENT_USER_ID
            .scope(
                principal.to_string(),
                workforce_agent::runner::CURRENT_BILLING_IDENTITY.scope(
                    billed.to_string(),
                    sched.add_job(
                        "check in",
                        Schedule::Every {
                            every_secs: 86_400,
                            anchor: None,
                        },
                        JobPayload::Reminder {
                            text: "check in".into(),
                            user_id: "U1".into(),
                        },
                    ),
                ),
            )
            .await
            .unwrap();
        sched.get_job(&id).await.unwrap().creator_identity_id
    }

    #[tokio::test]
    async fn job_created_in_sentinel_turn_is_agent_owned() {
        const ALICE: &str = "6f1c1c3e-2a51-4a8e-9a57-0d6b1c9f2b11";
        let sched = test_scheduler().await;
        let agent = format!("agent:{}", sched.service().agent_id);
        assert_eq!(
            creator_in_turn(&sched, "heartbeat", "").await,
            Some(agent.clone()),
            "a heartbeat's job runs as the agent, not as the sentinel"
        );
        assert_eq!(
            creator_in_turn(&sched, "system:consolidation", "")
                .await
                .as_deref(),
            Some("system:consolidation")
        );
        assert_eq!(
            creator_in_turn(&sched, ALICE, "").await.as_deref(),
            Some(ALICE)
        );
        assert_eq!(
            creator_in_turn(&sched, "system", "").await.as_deref(),
            Some("system"),
            "the install's own work is not promoted to the agent"
        );
        assert_eq!(creator_in_turn(&sched, "", "").await, None);
        assert_eq!(
            creator_in_turn(&sched, "heartbeat", ALICE).await,
            Some(agent),
            "a heartbeat billed to its owner never creates jobs as the owner"
        );
    }

    #[tokio::test]
    async fn background_jobs_bill_the_owner_install_work_the_operator() {
        const ALICE: &str = "6f1c1c3e-2a51-4a8e-9a57-0d6b1c9f2b11";
        const BOB: &str = "0b7f3d52-8f0a-4c2f-9d44-3c1e6a1f4e22";
        let mut config = test_config();
        config.subscription.operator = Some(uuid::Uuid::parse_str(BOB).unwrap());
        config.agents.push(workforce_common::settings::AgentConfig {
            id: "allan".into(),
            default: true,
            owner_id: Some(ALICE.into()),
            ..Default::default()
        });
        let service = crate::serve::AgentService::from_config(config, None)
            .await
            .expect("test service");
        let sched = Scheduler::new(service);
        let job = |creator: Option<&str>, bill_to: Option<&str>| ScheduledJob {
            bill_to_identity_id: bill_to.map(str::to_string),
            ..job_fixture(creator, None, agent_turn())
        };

        assert_eq!(sched.billing_of(&job(None, None)).as_deref(), Some(ALICE));
        assert_eq!(
            sched.billing_of(&job(Some("agent:allan"), None)).as_deref(),
            Some(ALICE),
            "the agent's own jobs bill its owner"
        );
        assert_eq!(
            sched.billing_of(&job(Some("system"), None)).as_deref(),
            Some(BOB),
            "the install's work bills its operator"
        );
        assert_eq!(
            sched
                .billing_of(&job(Some("system:consolidation"), None))
                .as_deref(),
            Some(BOB),
            "budget-exempt install work is paid for like any other"
        );
        assert_eq!(
            sched
                .billing_of(&job(Some("heartbeat"), Some("system:indexing")))
                .as_deref(),
            Some("system:indexing"),
            "an explicit bill-to wins"
        );
        assert_eq!(
            sched.billing_of(&job(Some(BOB), None)),
            None,
            "a person's job is theirs to pay for"
        );
    }

    #[tokio::test]
    async fn job_created_in_games_turn_is_never_promoted_to_the_agent() {
        let sched = test_scheduler().await;
        assert_eq!(
            creator_in_turn(&sched, "games", "").await.as_deref(),
            Some("games"),
            "an untrusted game turn is never promoted to the agent's own plan"
        );
    }

    #[tokio::test]
    async fn jobs_run_against_the_seed_until_an_owner_adopts_the_scheduler() {
        let seed = test_service().await;
        let sched = Scheduler::new(Arc::clone(&seed));
        assert!(Arc::ptr_eq(&sched.service(), &seed));

        let owner = test_service().await;
        let strong = Arc::strong_count(&owner);
        sched.set_owner(Arc::downgrade(&owner));
        assert!(Arc::ptr_eq(&sched.service(), &owner));
        assert_eq!(
            Arc::strong_count(&owner),
            strong,
            "adoption must not hold the owner strongly"
        );

        sched.set_owner(Arc::downgrade(&seed));
        assert!(
            Arc::ptr_eq(&sched.service(), &owner),
            "adoption is once-only"
        );
    }

    #[tokio::test]
    async fn the_default_scheduler_runs_jobs_against_the_service_that_owns_it() {
        let config = test_config();
        let subscriptions = crate::subscription::Subscriptions::boot(&config, None);
        let (service, scheduler) = crate::serve::AgentService::from_config_for_hub(
            config,
            None,
            None,
            false,
            subscriptions.clone(),
        )
        .await
        .expect("test service");
        assert!(service
            .scheduler
            .as_ref()
            .is_some_and(|s| std::ptr::addr_eq(Arc::as_ptr(s), Arc::as_ptr(&scheduler))));
        assert!(Arc::ptr_eq(&scheduler.service(), &service));
        let runtime = scheduler
            .service()
            .workflow_runtime()
            .cloned()
            .expect("owner exposes a runtime");
        assert!(Arc::ptr_eq(
            &runtime,
            service.workflow_runtime().expect("owner exposes a runtime")
        ));
        assert!(runtime.can_schedule());
    }

    #[tokio::test]
    async fn an_additional_agent_scheduler_runs_jobs_against_the_service_that_owns_it() {
        let shared = test_service().await;
        let agent = workforce_common::settings::AgentConfig {
            id: "second".into(),
            ..Default::default()
        };
        let config = test_config();
        let subscriptions = crate::subscription::Subscriptions::boot(&config, None);
        let (service, scheduler) = crate::serve::AgentService::build_for_agent_with_scheduler(
            config,
            None,
            &agent,
            Arc::new(workforce_common::locking::LockManager::new()),
            None,
            None,
            shared.workflow_runtime().cloned(),
            None,
            subscriptions,
        )
        .await
        .expect("agent service");
        assert!(service
            .scheduler
            .as_ref()
            .is_some_and(|s| std::ptr::addr_eq(Arc::as_ptr(s), Arc::as_ptr(&scheduler))));
        assert!(Arc::ptr_eq(&scheduler.service(), &service));
    }

    async fn fire_due_sweep(sched: &Scheduler) -> usize {
        sched
            .add_job(
                "sweep",
                Schedule::Cron {
                    expr: "* * * * *".to_string(),
                    tz: None,
                },
                JobPayload::MonitorSweep,
            )
            .await
            .unwrap();
        for job in sched.jobs.write().await.iter_mut() {
            job.next_run = Some(Utc::now() - chrono::Duration::seconds(1));
        }
        sched.tick().await;
        sched.run_history().await.unwrap().len()
    }

    #[tokio::test]
    async fn a_retired_scheduler_stops_firing() {
        let live = test_scheduler().await;
        live.set_ready();
        assert_eq!(fire_due_sweep(&live).await, 1);

        let retired = test_scheduler().await;
        retired.set_ready();
        retired.retire();
        assert_eq!(fire_due_sweep(&retired).await, 0);
    }

    /// A scheduler whose agent knows an active and a suspended member, with
    /// an hourly reminder owned by each.
    async fn members_with_reminders(
        dir: &std::path::Path,
    ) -> (Arc<Scheduler>, Arc<AgentService>, String, String) {
        let (service, active, suspended) = crate::serve::testing::service_with_members(dir).await;
        let sched = Arc::new(Scheduler::new(Arc::clone(&service)));
        let mut ids = Vec::new();
        for person in [&active, &suspended] {
            ids.push(
                sched
                    .add_job_owned(
                        &format!("stretch-{}", person.display_name),
                        None,
                        hourly(),
                        JobPayload::Reminder {
                            text: "stretch".into(),
                            user_id: person.id.to_string(),
                        },
                        Some(person.id.to_string()),
                        None,
                    )
                    .await
                    .unwrap(),
            );
        }
        let suspended_job = ids.pop().unwrap();
        (sched, service, ids.pop().unwrap(), suspended_job)
    }

    fn suspended_names(service: &AgentService) -> impl Fn(&str) -> bool + '_ {
        |person| service.suspended(person).is_some()
    }

    /// The person's budget on Desk holding every agent, while `on`.
    struct HeldByBudget(std::sync::atomic::AtomicBool);

    impl crate::cost_governor::Ceilings for HeldByBudget {
        fn budgets(&self, _: &str) -> Vec<workforce_core::budget::Budget> {
            Vec::new()
        }
        fn held(&self, _: &str) -> Option<String> {
            self.0
                .load(std::sync::atomic::Ordering::SeqCst)
                .then(|| "Atlas is at 104% of its day budget.".to_string())
        }
        fn stand(
            &self,
            agent: &str,
            _: Vec<workforce_core::budget::Standing>,
            _: bool,
        ) -> crate::cost_governor::Verdict {
            match self.held(agent) {
                Some(why) => crate::cost_governor::Verdict::Held(why),
                None => crate::cost_governor::Verdict::Proceed,
            }
        }
    }

    #[tokio::test]
    async fn an_hourly_job_through_a_six_hour_budget_hold_is_skipped_and_stays_on() {
        let service = test_service().await;
        let held = Arc::new(HeldByBudget(std::sync::atomic::AtomicBool::new(true)));
        service.cost_governor.use_ceilings(held.clone());
        let sched = Arc::new(Scheduler::new(Arc::clone(&service)));
        let id = sched
            .add_job("hourly digest", hourly(), turn_payload())
            .await
            .unwrap();
        sched.set_ready();
        for _ in 0..6 {
            for job in sched.jobs.write().await.iter_mut() {
                job.next_run = Some(Utc::now() - chrono::Duration::seconds(1));
            }
            sched.tick().await;
        }
        let runs = sched.run_history().await.unwrap();
        assert_eq!(runs.len(), 6);
        assert!(
            runs.iter()
                .all(|r| r.success && r.output.starts_with(SKIPPED_PREFIX)),
            "{runs:?}"
        );
        assert_eq!(outcomes(&runs, 6).skipped, 6);
        let job = sched.get_job(&id).await.unwrap();
        assert!(job.enabled, "a held job waits; it isn't failing");
        assert_eq!(job.delivery_failures, 0);
    }

    #[tokio::test]
    async fn a_suspended_persons_due_job_is_held_instead_of_run_and_no_failure_is_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, _, active_job, held_job) = members_with_reminders(tmp.path()).await;
        sched.set_ready();
        for job in sched.jobs.write().await.iter_mut() {
            job.next_run = Some(Utc::now() - chrono::Duration::seconds(1));
        }
        sched.tick().await;

        let ran: Vec<String> = sched
            .run_history()
            .await
            .unwrap()
            .into_iter()
            .map(|run| run.job_id)
            .collect();
        assert_eq!(ran, [active_job], "only the active person's job ran");
        let held = sched.get_job(&held_job).await.unwrap();
        assert!(!held.enabled && held.paused_by_suspension);
        assert_eq!(held.delivery_failures, 0);
        assert_eq!(held.run_count, 0);
    }

    #[tokio::test]
    async fn reactivation_releases_exactly_what_the_suspension_held_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, service, _, held_job) = members_with_reminders(tmp.path()).await;
        let suspended = sched.get_job(&held_job).await.unwrap().creator_identity_id;
        let names = vec![suspended.clone().unwrap()];
        let paused_by_them = sched
            .add_job_owned(
                "paused-by-them",
                None,
                hourly(),
                turn_payload(),
                suspended,
                None,
            )
            .await
            .unwrap();
        sched
            .update_job(
                &paused_by_them,
                JobEdit {
                    enabled: Some(false),
                    ..JobEdit::default()
                },
                "them",
            )
            .await
            .unwrap();

        let held: Vec<String> = sched
            .hold_for_suspension(&names, true)
            .await
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert_eq!(
            held,
            std::slice::from_ref(&held_job),
            "a job they paused is not held"
        );
        assert!(sched.hold_for_suspension(&names, true).await.is_empty());
        assert!(
            sched
                .release_suspension_holds(&suspended_names(&service), true)
                .await
                .is_empty(),
            "nothing is released while they are suspended"
        );

        let released: Vec<String> = sched
            .release_suspension_holds(&|_| false, true)
            .await
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert_eq!(released, std::slice::from_ref(&held_job));
        let job = sched.get_job(&held_job).await.unwrap();
        assert!(job.enabled && !job.paused_by_suspension);
        assert!(job.next_run.is_some_and(|next| next > Utc::now()));
        assert!(!sched.get_job(&paused_by_them).await.unwrap().enabled);
        assert!(sched
            .release_suspension_holds(&|_| false, true)
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_hold_or_release_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, _, _, held_job) = members_with_reminders(tmp.path()).await;
        let names = vec![sched
            .get_job(&held_job)
            .await
            .unwrap()
            .creator_identity_id
            .unwrap()];
        assert_eq!(sched.hold_for_suspension(&names, false).await.len(), 1);
        assert!(sched.get_job(&held_job).await.unwrap().enabled);
        sched.hold_for_suspension(&names, true).await;
        assert_eq!(
            sched
                .release_suspension_holds(&|_| false, false)
                .await
                .len(),
            1
        );
        assert!(sched.get_job(&held_job).await.unwrap().paused_by_suspension);
    }

    #[tokio::test]
    async fn switching_a_held_job_on_or_off_by_hand_supersedes_the_hold() {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, _, _, held_job) = members_with_reminders(tmp.path()).await;
        let names = vec![sched
            .get_job(&held_job)
            .await
            .unwrap()
            .creator_identity_id
            .unwrap()];
        sched.hold_for_suspension(&names, true).await;
        sched
            .update_job(
                &held_job,
                JobEdit {
                    enabled: Some(false),
                    ..JobEdit::default()
                },
                "admin",
            )
            .await
            .unwrap();
        assert!(!sched.get_job(&held_job).await.unwrap().paused_by_suspension);
        assert!(sched
            .release_suspension_holds(&|_| false, true)
            .await
            .is_empty());
        assert!(!sched.get_job(&held_job).await.unwrap().enabled);
    }

    #[test]
    fn a_job_stored_before_the_hold_mark_reads_as_unheld() {
        let job = job_fixture(Some("alice"), None, agent_turn());
        let mut stored = serde_json::to_value(&job).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("paused_by_suspension");
        assert!(
            !serde_json::from_value::<ScheduledJob>(stored)
                .unwrap()
                .paused_by_suspension
        );
    }

    #[test]
    fn only_the_jobs_a_person_runs_are_held_for_them() {
        let job = |creator: Option<&str>, payload| job_fixture(creator, None, payload);
        assert_eq!(job(Some("alice"), agent_turn()).held_for(), Some("alice"));
        assert_eq!(
            job(
                None,
                JobPayload::Reminder {
                    text: "t".into(),
                    user_id: "bob".into()
                }
            )
            .held_for(),
            Some("bob"),
            "a legacy reminder is its recipient's"
        );
        for registered in [
            JobPayload::MonitorSweep,
            JobPayload::Consolidation {
                identity_id: Some("alice".into()),
            },
            JobPayload::WorkflowStart {
                workflow_id: "w".into(),
                payload: serde_json::Value::Null,
                channel_id: None,
                thread_id: None,
            },
        ] {
            assert_eq!(job(Some("alice"), registered).held_for(), None);
        }
    }

    #[tokio::test]
    async fn retire_stops_the_running_loop() {
        let sched = test_scheduler().await;
        let token = tokio_util::sync::CancellationToken::new();
        let running = tokio::spawn(Arc::clone(&sched).run(token.clone()));
        tokio::task::yield_now().await;

        sched.retire();

        assert!(token.is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(1), running)
            .await
            .expect("loop exits once retired")
            .expect("loop task completes");
    }

    #[tokio::test]
    async fn removing_an_agent_from_the_registry_retires_its_scheduler() {
        let config = test_config();
        let subscriptions = crate::subscription::Subscriptions::boot(&config, None);
        let (default_service, _) = crate::serve::AgentService::from_config_for_hub(
            config,
            None,
            None,
            false,
            subscriptions.clone(),
        )
        .await
        .expect("default service");
        let agent = workforce_common::settings::AgentConfig {
            id: "second".into(),
            ..Default::default()
        };
        let (service, scheduler) = crate::serve::AgentService::build_for_agent_with_scheduler(
            test_config(),
            None,
            &agent,
            Arc::new(workforce_common::locking::LockManager::new()),
            None,
            None,
            default_service.workflow_runtime().cloned(),
            None,
            subscriptions,
        )
        .await
        .expect("agent service");
        let default_id = default_service.agent_id.as_str().to_string();
        let registry = crate::agent_registry::AgentRegistry::from_parts(
            HashMap::from([
                (default_id.clone(), Arc::clone(&default_service)),
                ("second".to_string(), Arc::clone(&service)),
            ]),
            default_id,
        );
        scheduler.set_ready();

        assert!(registry.remove("second").is_some());
        assert_eq!(fire_due_sweep(&scheduler).await, 0);
    }

    /// A job `owner` made to run as themselves, and a reminder for them.
    async fn owned_jobs(sched: &Scheduler, owner: &str) -> (String, String) {
        let job = sched
            .add_job_with_desc("digest", None, hourly(), turn_payload())
            .await
            .unwrap();
        sched.update_job_identity(&job, Some(owner.into())).await;
        sched.update_job_bill_to(&job, Some(owner.into())).await;
        let reminder = sched
            .add_job_with_desc(
                "stretch",
                None,
                hourly(),
                JobPayload::Reminder {
                    text: "stretch".into(),
                    user_id: "U-ALICE".into(),
                },
            )
            .await
            .unwrap();
        (job, reminder)
    }

    fn alice() -> Vec<String> {
        vec![
            "alice".to_string(),
            "slack:U-ALICE".to_string(),
            "U-ALICE".to_string(),
        ]
    }

    #[tokio::test]
    async fn a_merge_moves_every_field_naming_the_person_and_their_edit_stays_theirs() {
        let sched = test_scheduler().await;
        let (job, reminder) = owned_jobs(&sched, "alice").await;
        sched
            .update_job(
                &job,
                JobEdit {
                    schedule: Some(hourly()),
                    confirmed: true,
                    ..Default::default()
                },
                "alice",
            )
            .await
            .unwrap();
        let other = sched
            .add_job_with_desc("unrelated", None, hourly(), turn_payload())
            .await
            .unwrap();
        assert_eq!(sched.jobs_naming(&alice()).await.unwrap().len(), 2);

        let mut changed = sched
            .reassign_jobs(None, &alice(), "bob", None)
            .await
            .unwrap();
        changed.sort();
        let mut expected = vec![job.clone(), reminder.clone()];
        expected.sort();
        assert_eq!(changed, expected);
        let moved = sched.get_job(&job).await.unwrap();
        assert_eq!(moved.creator_identity_id.as_deref(), Some("bob"));
        assert_eq!(moved.bill_to_identity_id.as_deref(), Some("bob"));
        assert_eq!(moved.edited_by.as_deref(), Some("bob"));
        assert!(
            is_own(&moved),
            "the same person, under the identity they go by now"
        );
        let JobPayload::Reminder { user_id, .. } = sched.get_job(&reminder).await.unwrap().payload
        else {
            panic!("a reminder");
        };
        assert_eq!(user_id, "bob");
        assert!(sched
            .get_job(&other)
            .await
            .unwrap()
            .creator_identity_id
            .is_none());
        assert!(sched.jobs_naming(&alice()).await.unwrap().is_empty());
        assert!(sched
            .reassign_jobs(None, &alice(), "bob", None)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_transferred_job_counts_as_saved_by_the_admin_who_moved_it() {
        let sched = test_scheduler().await;
        let (job, reminder) = owned_jobs(&sched, "alice").await;
        let ids = [job.clone()];
        assert_eq!(
            sched
                .reassign_jobs(Some(&ids), &alice(), "carol", Some("admin-1"))
                .await
                .unwrap(),
            ids
        );
        let moved = sched.get_job(&job).await.unwrap();
        assert_eq!(moved.creator_identity_id.as_deref(), Some("carol"));
        assert_eq!(moved.edited_by.as_deref(), Some("admin-1"));
        assert!(
            !is_own(&moved),
            "it runs without carol's private context until she saves it"
        );
        assert!(
            sched.get_job(&reminder).await.unwrap().names_any(&alice()),
            "only the job named moves"
        );
    }

    #[tokio::test]
    async fn forgetting_jobs_removes_them_with_their_run_history() {
        let sched = test_scheduler().await;
        let (job, reminder) = owned_jobs(&sched, "alice").await;
        let run = |job_id: &str| run_under(Some("alice"), job_id, "private output");
        sched.push_history(run(&job)).await;
        sched.push_history(run(&reminder)).await;

        assert_eq!(sched.forget_jobs(std::slice::from_ref(&job)).await, 1);
        assert!(sched.get_job(&job).await.is_none());
        assert!(sched
            .job_run_history(&RunsOf::every(&job))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            sched
                .job_run_history(&RunsOf::every(&reminder))
                .await
                .unwrap()
                .len(),
            1
        );
        let persisted =
            std::fs::read_to_string(sched.data_dir.join("scheduler").join("run-history.jsonl"))
                .unwrap();
        assert!(!persisted.contains(&job), "{persisted}");
        assert!(persisted.contains(&reminder));
        assert_eq!(sched.forget_jobs(&[job]).await, 0);
    }

    /// A run of `job_id` that went well, made while `owner` had the job.
    pub(crate) fn run_under(owner: Option<&str>, job_id: &str, output: &str) -> JobRunRecord {
        JobRunRecord {
            job_id: job_id.into(),
            job_name: "nightly".into(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            duration_ms: 7,
            success: true,
            output: output.into(),
            delivered: true,
            note: None,
            owner: owner.map(str::to_string),
        }
    }

    pub(super) fn turn_payload() -> JobPayload {
        JobPayload::AgentTurn {
            message: "go".into(),
            channel: None,
            channel_id: None,
            thread_id: None,
            model: None,
            user_id: None,
            max_rounds: None,
            agent_owns_delivery: false,
            tools: None,
        }
    }

    /// [`turn_payload`] delivering to the Slack channel `channel`.
    fn turn_payload_to(channel: &str) -> JobPayload {
        JobPayload::AgentTurn {
            message: "go".into(),
            channel: None,
            channel_id: Some(channel.into()),
            thread_id: None,
            model: None,
            user_id: None,
            max_rounds: None,
            agent_owns_delivery: false,
            tools: None,
        }
    }

    pub(crate) fn hourly() -> Schedule {
        Schedule::Every {
            every_secs: 3600,
            anchor: None,
        }
    }

    #[tokio::test]
    async fn a_looping_job_is_stopped_as_a_runaway_once_and_resumes_when_turned_back_on() {
        let sched = test_scheduler().await;
        let service = sched.service();
        // The hub's one store: in a test process, the first composed.
        let guard = crate::plan_guard::PlanGuard::global();
        guard.keep_in(Arc::clone(&service.telemetry_store));
        let store = guard.store().unwrap();
        let id = sched
            .add_job("email check", hourly(), turn_payload())
            .await
            .unwrap();
        let job = sched.get_job(&id).await.unwrap();
        // It began 370 turns in the last hour, from nothing before.
        let work = job.work(service.agent_id.as_str());
        for _ in 0..370 {
            store
                .record_work_use(&workforce_common::work_use::WorkUseRow::turn(
                    &work,
                    None,
                    None,
                    Utc::now(),
                ))
                .unwrap();
        }
        let first = Box::pin(sched.execute_job(&job)).await;
        // A skip, never a failure: it doesn't feed the failure count.
        assert!(first.success, "{first:?}");
        assert!(
            first.output.contains(
                "skipped: stopped by the plan guard: Your 'email check' job began 370 turns \
                 in the last hour. I've paused it."
            ),
            "{}",
            first.output
        );
        let stopped = sched.get_job(&id).await.unwrap();
        assert!(!stopped.enabled && stopped.paused_by_plan, "{stopped:?}");
        // A fire already under way when it stopped: skipped, the job left
        // as it is (no second notice).
        let again = Box::pin(sched.execute_job(&job)).await;
        assert!(
            again.output.contains("stopped by the plan guard"),
            "{}",
            again.output
        );
        assert!(!sched.get_job(&id).await.unwrap().enabled);
        // Turned back on: what it did before is not held against it.
        let edit = JobEdit {
            enabled: Some(true),
            ..Default::default()
        };
        let resumed = sched.update_job(&id, edit, "admin").await.unwrap().unwrap();
        assert!(resumed.enabled && !resumed.paused_by_plan);
        assert!(resumed.plan_resumed_at.is_some());
        let verdict = crate::plan_guard::PlanGuard::global().check(
            &service.config.budget.plan,
            service.config.budget.plan.pause_at(),
            &resumed.work(service.agent_id.as_str()),
            None,
            Utc::now(),
        );
        assert_eq!(verdict, crate::plan_guard::Verdict::Proceed);
    }

    /// A stored job as the tool once created it: pinned to a session named
    /// by the key that is also its delivery channel.
    fn pinned_to_its_delivery_channel() -> JobPayload {
        JobPayload::AgentTurn {
            message: "check the queue".into(),
            channel: Some("D123".into()),
            channel_id: Some("D123".into()),
            thread_id: Some("17.5".into()),
            model: None,
            user_id: None,
            max_rounds: None,
            agent_owns_delivery: false,
            tools: Some(vec!["queue".into()]),
        }
    }

    /// An edit to `session` its owner has approved the cost of.
    fn edit_session(session: SessionMode) -> JobEdit {
        JobEdit {
            session: Some(session),
            confirmed: true,
            ..Default::default()
        }
    }

    /// `job_id` as a store holds it once pinned, whatever the config allows.
    async fn store_pinned(sched: &Scheduler, job_id: &str) -> String {
        let mut jobs = sched.jobs.write().await;
        let job = jobs.iter_mut().find(|j| j.id == job_id).unwrap();
        edit_session(SessionMode::Pinned).apply(job, &Utc::now(), chrono_tz::UTC);
        job.pinned_session().expect("pinned")
    }

    fn session_channel(job: &ScheduledJob) -> Option<&str> {
        match &job.payload {
            JobPayload::AgentTurn { channel, .. } => channel.as_deref(),
            _ => None,
        }
    }

    /// A scheduler on a mock model whose deliveries land on the returned
    /// Slack surface.
    async fn delivering_scheduler(
        data_dir: &std::path::Path,
        configure: impl FnOnce(&mut workforce_common::settings::WorkforceConfig),
    ) -> (
        Arc<Scheduler>,
        Arc<crate::serve::testing::SentToSlack>,
        wiremock::MockServer,
    ) {
        let (service, server) =
            crate::serve::testing::service_on_mock_llm_with(data_dir, configure).await;
        let slack = crate::serve::testing::SentToSlack::on(&service).await;
        let sched = Scheduler::new(service);
        (Arc::new(sched), slack, server)
    }

    /// The scheduler sessions holding at least one run, as (channel, messages).
    fn run_sessions(sched: &Scheduler) -> Vec<(String, usize)> {
        let sessions = &sched.service().sessions;
        let mut runs: Vec<(String, usize)> = sessions
            .list_for_owner("scheduler", 100)
            .unwrap()
            .into_iter()
            .filter_map(|shell| sessions.get(&shell.id).unwrap())
            .map(|session| (session.channel.clone(), session.messages.len()))
            .collect();
        runs.sort();
        runs
    }

    async fn run_twice(sched: &Scheduler, id: &str) -> Vec<JobRunRecord> {
        let first = sched.run_job_now(id).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        vec![first, sched.run_job_now(id).await.unwrap()]
    }

    #[tokio::test]
    async fn a_pinned_job_switched_to_fresh_runs_in_a_new_session_each_time_and_keeps_its_delivery()
    {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, delivered, _server) = delivering_scheduler(tmp.path(), |_| {}).await;
        let id = sched
            .add_job_owned(
                "queue",
                None,
                hourly(),
                pinned_to_its_delivery_channel(),
                Some("owner".into()),
                None,
            )
            .await
            .unwrap();
        sched.update_job_run_as(&id, Some("runner".into())).await;
        sched.update_job_bill_to(&id, Some("payer".into())).await;
        let before = sched
            .update_job(&id, edit_session(SessionMode::Pinned), "admin")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.session_mode(), Some(SessionMode::Pinned));
        let pin = before.pinned_session().unwrap();

        run_twice(&sched, &id).await;
        let pinned = run_sessions(&sched);
        assert_eq!(pinned.len(), 1, "both runs share the pinned session");
        assert_eq!(pinned[0].0, pin);

        let after = sched
            .update_job(&id, edit_session(SessionMode::Fresh), "admin")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.session_mode(), Some(SessionMode::Fresh));
        let JobPayload::AgentTurn {
            channel_id,
            thread_id,
            agent_owns_delivery,
            tools,
            ..
        } = &after.payload
        else {
            panic!("an agent turn");
        };
        assert_eq!(
            (
                channel_id.as_deref(),
                thread_id.as_deref(),
                *agent_owns_delivery
            ),
            (Some("D123"), Some("17.5"), false)
        );
        assert_eq!(tools.as_deref(), Some(&["queue".to_string()][..]));
        assert_eq!(
            (
                after.creator_identity_id,
                after.run_as_identity_id,
                after.bill_to_identity_id
            ),
            (
                before.creator_identity_id,
                before.run_as_identity_id,
                before.bill_to_identity_id
            )
        );

        let records = run_twice(&sched, &id).await;
        assert!(records
            .iter()
            .all(|r| r.success && r.delivered && r.note.is_none()));
        assert_eq!(delivered.sent().len(), 4, "every run delivered");
        let fresh: Vec<(String, usize)> = run_sessions(&sched)
            .into_iter()
            .filter(|(channel, _)| *channel != pin)
            .collect();
        assert_eq!(fresh.len(), 2, "one session per fresh run: {fresh:?}");
        assert!(fresh
            .iter()
            .all(|(channel, _)| channel.starts_with(&format!("scheduler:{id}:"))));
        let one_run = fresh[0].1;
        assert!(
            fresh.iter().all(|(_, messages)| *messages == one_run),
            "no fresh run carries another's transcript: {fresh:?}"
        );
        assert_eq!(
            run_sessions(&sched)
                .into_iter()
                .find(|(channel, _)| *channel == pin)
                .map(|(_, messages)| messages),
            Some(pinned[0].1),
            "the old pinned session is left as it was"
        );
    }

    #[tokio::test]
    async fn a_job_stored_with_a_conversations_key_keeps_its_persons_session_until_it_is_pinned_again(
    ) {
        let sched = test_scheduler().await;
        let mut jobs = Vec::new();
        for owner in ["alice", "bob"] {
            let stored = pinned_to_its_delivery_channel();
            let id = sched
                .add_job_owned("queue", None, hourly(), stored, Some(owner.into()), None)
                .await
                .unwrap();
            jobs.push(sched.get_job(&id).await.unwrap());
        }
        let kept: Vec<String> = jobs
            .iter()
            .filter_map(ScheduledJob::pinned_session)
            .collect();
        assert_eq!(kept, ["scheduler:alice:D123", "scheduler:bob:D123"]);
        assert!(jobs
            .iter()
            .all(|job| job.session_mode() == Some(SessionMode::Pinned)));
        assert!(
            kept.iter().all(|session| is_job_session(session)),
            "bounded like a session minted for the job"
        );

        let id = &jobs[0].id;
        let still = sched
            .update_job(id, edit_session(SessionMode::Pinned), "admin")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            still.pinned_session().as_deref(),
            Some("scheduler:alice:D123")
        );
        sched
            .update_job(id, edit_session(SessionMode::Fresh), "admin")
            .await
            .unwrap();
        let again = sched
            .update_job(id, edit_session(SessionMode::Pinned), "admin")
            .await
            .unwrap()
            .unwrap();
        let minted = session_channel(&again).expect("a key of its own");
        assert!(minted.starts_with(&format!("scheduler:pinned:{id}:")));
        assert_eq!(
            again.pinned_session(),
            Some(format!("scheduler:alice:{minted}"))
        );
    }

    #[tokio::test]
    async fn switching_a_job_between_pinned_and_fresh_keeps_it_its_persons_unless_another_shares_the_session(
    ) {
        use crate::serve::RunAuthor::{Other, Principal};
        let sched = test_scheduler().await;
        let alices = sched
            .add_job_owned(
                "own",
                None,
                hourly(),
                turn_payload(),
                Some("alice".into()),
                None,
            )
            .await
            .unwrap();
        // An admin's job run as her, stored by an earlier version continuing
        // her web conversation.
        let mut ios = turn_payload();
        if let JobPayload::AgentTurn { channel, .. } = &mut ios {
            *channel = Some("ios".into());
        }
        let on_behalf = sched
            .add_job_owned("theirs", None, hourly(), ios, Some("admin".into()), None)
            .await
            .unwrap();
        sched
            .update_job_run_as(&on_behalf, Some("alice".into()))
            .await;
        let author = |id: &str| {
            let (sched, id) = (&sched, id.to_string());
            async move {
                let jobs = sched.list_jobs().await;
                let job = jobs.iter().find(|j| j.id == id).unwrap();
                run_author(job, &jobs)
            }
        };
        assert_eq!(author(&alices).await, Principal);
        assert_eq!(author(&on_behalf).await, Other);

        sched
            .update_job(&alices, edit_session(SessionMode::Pinned), "alice")
            .await
            .unwrap();
        assert_eq!(
            author(&alices).await,
            Principal,
            "her pin is a session minted for her job, which nobody else's continues"
        );

        let mut joined = sched.get_job(&alices).await.unwrap();
        if let JobPayload::AgentTurn { channel, .. } = &mut joined.payload {
            *channel = Some("ios".into());
        }
        sched.jobs.write().await[0] = joined;
        assert_eq!(
            author(&alices).await,
            Other,
            "a session another person's job writes to is not hers alone"
        );

        sched
            .update_job(&alices, edit_session(SessionMode::Fresh), "alice")
            .await
            .unwrap();
        assert_eq!(author(&alices).await, Principal);

        sched
            .update_job(&alices, edit_session(SessionMode::Pinned), "admin")
            .await
            .unwrap();
        assert_eq!(author(&alices).await, Other, "an admin pinned it");
        sched
            .update_job(&alices, JobEdit::default(), "alice")
            .await
            .unwrap();
        assert_eq!(
            author(&alices).await,
            Principal,
            "until she saves it herself"
        );
    }

    #[tokio::test]
    async fn a_pinned_job_past_the_message_ceiling_carries_on_in_a_successor_and_still_delivers() {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, delivered, _server) = delivering_scheduler(tmp.path(), |config| {
            config.compaction.chat_rollover_max_messages = 4;
        })
        .await;
        let id = sched
            .add_job_owned(
                "queue",
                None,
                hourly(),
                turn_payload_to("C-queue"),
                Some("owner".into()),
                None,
            )
            .await
            .unwrap();
        sched.update_job_run_as(&id, Some("runner".into())).await;
        let pin = store_pinned(&sched, &id).await;

        let mut records = run_twice(&sched, &id).await;
        records.extend(run_twice(&sched, &id).await);

        assert!(records
            .iter()
            .all(|r| r.success && r.delivered && r.note.is_none()));
        assert_eq!(delivered.sent().len(), 4, "every run delivered");
        let sessions = &sched.service().sessions;
        let thread: Vec<_> = sessions
            .list_for_owner("scheduler", 100)
            .unwrap()
            .into_iter()
            .filter_map(|shell| sessions.get(&shell.id).unwrap())
            .collect();
        assert!(thread.len() > 1, "the session rolled over");
        assert!(
            thread.iter().all(|session| session.channel == pin),
            "every successor is the job's own session"
        );
        assert_eq!(
            thread.iter().filter(|session| !session.is_sealed()).count(),
            1,
            "one session is live, the rest are kept sealed"
        );
        assert!(thread.iter().all(|session| session.messages.len() <= 6));
        let job = sched.get_job(&id).await.unwrap();
        assert_eq!(job.effective_run_as_identity(), Some("runner"));
        assert_eq!(job.pinned_session(), Some(pin));
    }

    #[tokio::test]
    async fn a_pinned_job_fired_while_a_pinned_run_is_going_waits_for_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, _delivered, _server) = delivering_scheduler(tmp.path(), |_| {}).await;
        let mut ids = Vec::new();
        for name in ["pinned", "fresh"] {
            ids.push(
                sched
                    .add_job_owned(name, None, hourly(), turn_payload(), Some("u".into()), None)
                    .await
                    .unwrap(),
            );
        }
        store_pinned(&sched, &ids[0]).await;
        let going = sched.pinned_run.lock().await;

        let fired = tokio::spawn({
            let (sched, id) = (Arc::clone(&sched), ids[0].clone());
            async move { sched.run_job_now(&id).await }
        });
        assert!(sched.run_job_now(&ids[1]).await.unwrap().success);
        assert!(run_sessions(&sched)
            .iter()
            .all(|(channel, _)| !channel.contains(PINNED_SESSION_PREFIX)));
        assert!(!fired.is_finished());

        drop(going);
        assert!(fired.await.unwrap().unwrap().success);
        assert!(run_sessions(&sched)
            .iter()
            .any(|(channel, _)| channel.contains(PINNED_SESSION_PREFIX)));
    }

    #[test]
    fn a_kept_session_is_its_persons_whatever_key_the_job_was_stored_with() {
        let minted = pinned_session_channel("fixture");
        let stored_with = |owner: &str, channel: &str| {
            let mut job = job_fixture(Some(owner), None, turn_payload());
            if let JobPayload::AgentTurn {
                channel: stored, ..
            } = &mut job.payload
            {
                *stored = Some(channel.to_string());
            }
            job.pinned_session().unwrap()
        };
        for key in [minted.as_str(), "web", "D123"] {
            assert_eq!(stored_with("alice", key), format!("scheduler:alice:{key}"));
            assert_ne!(stored_with("alice", key), stored_with("bob", key), "{key}");
        }
        assert_ne!(minted, pinned_session_channel("fixture"), "minted per pin");
        assert!(
            !continues_conversation(&stored_with("alice", &minted)),
            "a minted pin starts empty and continues no conversation"
        );
        assert!(continues_conversation(&stored_with("alice", "ios")));
    }

    #[tokio::test]
    async fn pinning_gives_a_job_a_session_of_its_own_and_pinning_again_a_new_one() {
        let sched = test_scheduler().await;
        let mut ids = Vec::new();
        for owner in ["alice", "bob"] {
            ids.push(
                sched
                    .add_job_owned(
                        "watch",
                        None,
                        hourly(),
                        turn_payload(),
                        Some(owner.into()),
                        None,
                    )
                    .await
                    .unwrap(),
            );
        }
        let mut pins = Vec::new();
        for id in &ids {
            let job = sched
                .update_job(id, edit_session(SessionMode::Pinned), "admin")
                .await
                .unwrap()
                .unwrap();
            pins.push(session_channel(&job).expect("pinned").to_string());
        }
        assert_ne!(pins[0], pins[1], "two jobs never share a session");
        assert!(pins.iter().all(|pin| pin.starts_with("scheduler:pinned:")));

        let kept = sched
            .update_job(&ids[0], edit_session(SessionMode::Pinned), "admin")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session_channel(&kept), Some(pins[0].as_str()));

        sched
            .update_job(&ids[0], edit_session(SessionMode::Fresh), "admin")
            .await
            .unwrap();
        let again = sched
            .update_job(&ids[0], edit_session(SessionMode::Pinned), "admin")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            session_channel(&again),
            Some(pins[0].as_str()),
            "a job pinned again does not return to the transcript it left"
        );
    }

    #[test]
    fn a_stored_job_reads_as_pinned_exactly_when_its_payload_names_a_session() {
        let stored = |channel: &str| {
            format!(
                r#"{{"id":"j","name":"n","schedule":{{"kind":"every","every_secs":3600}},
                    "payload":{{"kind":"agent_turn","message":"m"{channel}}},
                    "enabled":true,"created_at":"2026-01-01T00:00:00Z",
                    "last_run":null,"next_run":null,"run_count":7}}"#
            )
        };
        let job = |channel: &str| serde_json::from_str::<ScheduledJob>(&stored(channel)).unwrap();
        assert_eq!(
            job(r#","channel":"scheduler:pinned:j:6f1d""#).session_mode(),
            Some(SessionMode::Pinned)
        );
        assert_eq!(
            job(r#","channel":"D123""#).session_mode(),
            Some(SessionMode::Pinned)
        );
        assert_eq!(job("").session_mode(), Some(SessionMode::Fresh));
        assert!(
            !serde_json::to_string(&job("")).unwrap().contains("session"),
            "the mode is derived, never stored beside the payload"
        );
        let reminder = job_fixture(
            None,
            None,
            JobPayload::Reminder {
                text: "r".into(),
                user_id: "u".into(),
            },
        );
        assert_eq!(reminder.session_mode(), None);
    }

    #[test]
    fn a_rest_edit_names_a_mode_never_a_session_and_a_job_is_served_with_its_mode() {
        let session = |body: &str| serde_json::from_str::<JobEdit>(body).map(|edit| edit.session);
        assert_eq!(
            session(r#"{"session":"fresh"}"#).unwrap(),
            Some(SessionMode::Fresh)
        );
        assert_eq!(
            session(r#"{"session":"pinned"}"#).unwrap(),
            Some(SessionMode::Pinned)
        );
        assert_eq!(session(r#"{"enabled":false}"#).unwrap(), None);
        assert!(session(r#"{"session":"D123"}"#).is_err());

        let served = |payload| crate::api::serialize_job(&job_fixture(Some("u"), None, payload));
        let mut pinned = job_fixture(Some("u"), None, turn_payload());
        edit_session(SessionMode::Pinned).apply(&mut pinned, &Utc::now(), chrono_tz::UTC);
        assert_eq!(crate::api::serialize_job(&pinned)["session"], "pinned");
        assert_eq!(
            served(pinned_to_its_delivery_channel())["session"],
            "pinned"
        );
        assert_eq!(served(turn_payload())["session"], "fresh");
        assert!(served(reminder_payload())["session"].is_null());
    }

    #[tokio::test]
    async fn a_listed_job_carries_what_its_runs_have_spent() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job_owned("t", None, hourly(), turn_payload(), Some("u".into()), None)
            .await
            .unwrap();
        let job = sched.get_job(&id).await.unwrap();
        let spent =
            |sched: &Scheduler| crate::api::serialize_listed_job(sched, &job)["spent_usd"].clone();
        assert_eq!(spent(&sched), 0.0);
        for (cost, task) in [
            (1.5, format!("scheduler:{id}:1")),
            (9.0, "scheduler:other:1".into()),
        ] {
            sched
                .service()
                .telemetry_store
                .record_cost(&workforce_common::persistence::CostRecord {
                    agent_id: "a".to_string(),
                    model: "m".to_string(),
                    cost_usd: cost,
                    task_id: Some(task),
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(spent(&sched), 1.5);
        assert_eq!(job.run_count, 0);
    }

    #[tokio::test]
    async fn an_edit_is_refused_whole_when_any_part_of_it_is() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job_owned(
                "r",
                None,
                hourly(),
                reminder_payload(),
                Some("u".into()),
                None,
            )
            .await
            .unwrap();
        let refused = sched
            .update_job(
                &id,
                JobEdit {
                    name: Some("renamed".into()),
                    session: Some(SessionMode::Pinned),
                    ..Default::default()
                },
                "admin",
            )
            .await;
        assert!(refused.is_err(), "a reminder runs in no session");
        for visibility in [VISIBILITY_GLOBAL, "everyone"] {
            let refused = sched
                .update_job(
                    &id,
                    JobEdit {
                        name: Some("renamed".into()),
                        visibility: Some(visibility.into()),
                        ..Default::default()
                    },
                    "admin",
                )
                .await;
            assert!(refused.is_err(), "{visibility}");
        }
        assert_eq!(sched.get_job(&id).await.unwrap().name, "r");
    }

    #[tokio::test]
    async fn an_edit_replaces_a_jobs_tools_and_an_empty_list_restores_them_all() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job_owned("t", None, hourly(), turn_payload(), Some("u".into()), None)
            .await
            .unwrap();
        let tools_after = |tools: Vec<&str>| {
            let sched = Arc::clone(&sched);
            let id = id.clone();
            let tools = tools.into_iter().map(str::to_string).collect();
            async move {
                let job = sched
                    .update_job(
                        &id,
                        JobEdit {
                            tools: Some(tools),
                            ..Default::default()
                        },
                        "admin",
                    )
                    .await
                    .unwrap()
                    .unwrap();
                match job.payload {
                    JobPayload::AgentTurn { tools, .. } => tools,
                    _ => panic!("an agent turn"),
                }
            }
        };
        assert_eq!(
            tools_after(vec!["github"]).await,
            Some(vec!["github".to_string()])
        );
        assert_eq!(tools_after(vec![]).await, None);
    }

    #[tokio::test]
    async fn where_pinning_is_switched_off_a_pinned_recurring_job_runs_fresh_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, delivered, _server) = delivering_scheduler(tmp.path(), |config| {
            config.scheduler.pinned_sessions = false;
        })
        .await;
        let id = sched
            .add_job_owned(
                "queue",
                None,
                hourly(),
                turn_payload_to("C-queue"),
                Some("owner".into()),
                None,
            )
            .await
            .unwrap();
        let pin = store_pinned(&sched, &id).await;

        let records = run_twice(&sched, &id).await;

        assert!(records
            .iter()
            .all(|r| r.success && r.note.as_deref() == Some(RAN_FRESH_BY_POLICY)));
        assert_eq!(delivered.sent().len(), 2);
        let sessions = run_sessions(&sched);
        assert_eq!(sessions.len(), 2, "{sessions:?}");
        assert!(sessions.iter().all(|(channel, _)| *channel != pin));
        assert_eq!(
            sched.get_job(&id).await.unwrap().session_mode(),
            Some(SessionMode::Pinned),
            "the stored job is untouched: allowing pinning again restores it"
        );

        let fresh = sched
            .add_job_owned(
                "w",
                None,
                hourly(),
                turn_payload(),
                Some("owner".into()),
                None,
            )
            .await
            .unwrap();
        assert!(sched
            .update_job(&fresh, edit_session(SessionMode::Pinned), "admin")
            .await
            .is_err());
        let once = sched
            .add_job_owned(
                "once",
                None,
                Schedule::At {
                    at: Utc::now() + chrono::Duration::hours(1),
                },
                turn_payload(),
                Some("owner".into()),
                None,
            )
            .await
            .unwrap();
        assert!(
            sched
                .update_job(&once, edit_session(SessionMode::Pinned), "admin")
                .await
                .is_ok(),
            "a one-shot cannot grow a session"
        );
    }

    /// A store other instances write too, holding encoded rows and applying
    /// each change as the Postgres store does.
    #[derive(Default)]
    pub(crate) struct SharedStore(
        std::sync::Mutex<Vec<serde_json::Value>>,
        std::sync::Mutex<Vec<JobRunRecord>>,
        /// The fields of each [`crate::scheduler_store::JobChange::Fields`].
        std::sync::Mutex<Vec<Vec<String>>>,
    );

    impl SharedStore {
        /// Write `job` whole, as a peer instance would.
        fn peer_writes(&self, job: &ScheduledJob) {
            let mut rows = self.0.lock().unwrap();
            rows.retain(|row| row["id"] != job.id.as_str());
            rows.push(serde_json::to_value(job).unwrap());
        }

        pub(crate) fn merge(&self, job: &ScheduledJob, fields: &[&str]) {
            let definition = serde_json::to_value(job).unwrap();
            let mut rows = self.0.lock().unwrap();
            match rows.iter_mut().find(|row| row["id"] == job.id.as_str()) {
                Some(row) => {
                    let written = crate::scheduler_store::part_of(&definition, fields);
                    let row = row.as_object_mut().unwrap();
                    row.extend(written.as_object().unwrap().clone());
                }
                None => rows.push(definition),
            }
        }

        fn merge_while(&self, job: &ScheduledJob, fields: &[&str], flag: &str) {
            let set = self
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|row| row["id"] == job.id.as_str() && row[flag] == true);
            if set {
                self.merge(job, fields);
            }
        }
    }

    use crate::scheduler_store::JobStore;

    #[async_trait::async_trait]
    impl JobStore for SharedStore {
        async fn load_all(&self) -> eyre::Result<Vec<ScheduledJob>> {
            let rows = self.0.lock().unwrap().clone();
            Ok(rows
                .into_iter()
                .map(|row| serde_json::from_value(row).unwrap())
                .collect())
        }

        async fn persist(
            &self,
            all: &[ScheduledJob],
            change: crate::scheduler_store::JobChange<'_>,
        ) -> eyre::Result<()> {
            use crate::scheduler_store::JobChange;
            match change {
                JobChange::Upserted(job) => self.peer_writes(job),
                JobChange::Fields(job, fields) => {
                    let named = fields.iter().map(|field| field.to_string()).collect();
                    self.2.lock().unwrap().push(named);
                    self.merge(job, fields);
                }
                JobChange::FieldsWhile(job, fields, flag) => self.merge_while(job, fields, flag),
                JobChange::Merged { jobs, .. } => {
                    for (job, fields) in jobs {
                        self.merge(job, fields);
                    }
                    self.1.lock().unwrap().retain_mut(|run| change.keeps(run));
                }
                JobChange::Erased { .. } => eyre::bail!("no test here erases a person"),
                JobChange::Removed(ids) => {
                    let gone = |id: &serde_json::Value| ids.iter().any(|gone| *id == gone.as_str());
                    self.0.lock().unwrap().retain(|row| !gone(&row["id"]));
                    let mut runs = self.1.lock().unwrap();
                    runs.retain(|run| !ids.contains(&run.job_id));
                }
                JobChange::Replaced => all.iter().for_each(|job| self.peer_writes(job)),
            }
            Ok(())
        }

        fn is_shared(&self) -> bool {
            true
        }

        async fn record_run(&self, run: &JobRunRecord) -> eyre::Result<()> {
            let rows = self.0.lock().unwrap();
            if rows.iter().any(|row| row["id"] == run.job_id.as_str()) {
                self.1.lock().unwrap().push(run.clone());
            }
            Ok(())
        }

        async fn runs(&self) -> eyre::Result<Vec<JobRunRecord>> {
            Ok(self.1.lock().unwrap().clone())
        }

        async fn latest_runs(&self, asked: &[RunsOf], n: usize) -> eyre::Result<Vec<JobRunRecord>> {
            let runs = self.1.lock().unwrap();
            Ok(crate::scheduler_store::latest_of_each(
                runs.iter(),
                asked,
                n,
            ))
        }

        async fn runs_owned(&self) -> eyre::Result<Vec<RunsOwned>> {
            eyre::bail!("no test here counts runs by owner")
        }

        async fn forget_runs(&self, _: &[String]) {}
    }

    /// A scheduler on a store shared with a peer, and that store.
    pub(crate) async fn follower() -> (Arc<Scheduler>, Arc<SharedStore>) {
        let sched = test_scheduler().await;
        let store = Arc::new(SharedStore::default());
        assert!(sched
            .store
            .set(Arc::clone(&store) as Arc<dyn JobStore>)
            .is_ok());
        (sched, store)
    }

    /// A synced definition writes over nothing a peer may have changed: not
    /// the job's owner, nor a slot it has already fired.
    #[tokio::test]
    async fn a_synced_definition_writes_only_what_it_says() {
        let (sched, store) = follower().await;
        for every_secs in [3600, 3600, 7200] {
            let every = Schedule::Every {
                every_secs,
                anchor: None,
            };
            sched
                .upsert_job("synced", None, every, reminder_payload())
                .await
                .unwrap();
        }
        assert_eq!(
            *store.2.lock().unwrap(),
            [
                vec!["description", "payload"],
                vec!["description", "payload", "schedule", "next_run"],
            ]
        );
    }

    /// A suspended person's reminder on a store shared with a peer.
    async fn held_on_a_shared_store() -> (Arc<Scheduler>, Arc<SharedStore>, String, Vec<String>) {
        let (sched, store) = follower().await;
        let id = sched
            .add_job_owned(
                "t",
                None,
                hourly(),
                reminder_payload(),
                Some("u".into()),
                None,
            )
            .await
            .unwrap();
        let names = vec!["u".to_string()];
        assert_eq!(sched.hold_for_suspension(&names, true).await.len(), 1);
        (sched, store, id, names)
    }

    /// A room that is gone points its owner's jobs at their DM, writing
    /// `deliver_to` alone, so a peer's bookkeeping save made from its older
    /// copy does not put the room back; another person's job is untouched.
    #[tokio::test]
    async fn retargeting_moves_only_the_owners_desk_deliveries_and_survives_a_peer_refresh() {
        use workforce_common::channels::desk::{DeskPlace, DeskTarget};
        let (sched, store) = follower().await;
        let room = DeskTarget {
            place: DeskPlace::Room {
                room: uuid::Uuid::from_u128(1),
                name: "Planning".into(),
                thread: None,
            },
            channel: "desk:planning".into(),
            device: Some("device-1".into()),
            spoken: false,
        };
        let mut jobs = Vec::new();
        for owner in ["u", "v"] {
            let id = sched
                .add_job_owned(
                    "t",
                    None,
                    hourly(),
                    reminder_payload(),
                    Some(owner.into()),
                    None,
                )
                .await
                .unwrap();
            let mut job = sched.get_job(&id).await.unwrap();
            job.deliver_to = Some(DeliveryTarget::desk(room.clone()));
            store.peer_writes(&job);
            jobs.push(job);
        }
        let moved = sched
            .retarget_desk("u", &|target| {
                target
                    .desk_target()
                    .filter(|desk| desk.channel == "desk:planning")
                    .map(|desk| DeliveryTarget::desk(desk.dm()))
            })
            .await;
        assert_eq!(moved, vec![jobs[0].id.clone()]);

        let mut peer = jobs[0].clone();
        peer.run_count = 7;
        store.merge(
            &peer,
            &[
                "next_run",
                "last_run",
                "run_count",
                "delivery_failures",
                "enabled",
            ],
        );
        let stored = store.load_all().await.unwrap();
        let of = |id: &str| stored.iter().find(|job| job.id == id).unwrap().clone();
        assert_eq!(
            of(&jobs[0].id).deliver_to,
            Some(DeliveryTarget::desk(room.dm()))
        );
        assert_eq!(of(&jobs[0].id).run_count, 7);
        assert_eq!(
            of(&jobs[1].id).deliver_to,
            Some(DeliveryTarget::desk(room.clone()))
        );
    }

    #[tokio::test]
    async fn a_release_on_a_shared_store_clears_the_hold_it_stored() {
        let (sched, store, _, _) = held_on_a_shared_store().await;
        assert!(store.load_all().await.unwrap()[0].paused_by_suspension);

        assert_eq!(
            sched.release_suspension_holds(&|_| false, true).await.len(),
            1
        );
        let stored = store.load_all().await.unwrap().remove(0);
        assert!(stored.enabled && !stored.paused_by_suspension);
        assert!(sched
            .release_suspension_holds(&|_| false, true)
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn a_held_job_switched_off_by_hand_on_a_shared_store_stays_off() {
        let (sched, store, id, _) = held_on_a_shared_store().await;
        sched
            .update_job(
                &id,
                JobEdit {
                    enabled: Some(false),
                    ..JobEdit::default()
                },
                "admin",
            )
            .await
            .unwrap();
        assert!(!store.load_all().await.unwrap()[0].paused_by_suspension);
        assert!(sched
            .release_suspension_holds(&|_| false, true)
            .await
            .is_empty());
        assert!(!store.load_all().await.unwrap()[0].enabled);
    }

    #[tokio::test]
    async fn an_edit_on_a_follower_keeps_what_the_leader_wrote_since_its_snapshot() {
        let (sched, store) = follower().await;
        let id = sched
            .add_job_owned("t", None, hourly(), turn_payload(), Some("u".into()), None)
            .await
            .unwrap();
        // The leader ran the job, narrowed its tools and paused it since this
        // follower last read the store.
        let mut led = sched.get_job(&id).await.unwrap();
        led.run_count = 7;
        led.last_run = Some(Utc::now());
        led.next_run = Some(Utc::now() + chrono::Duration::hours(1));
        led.budget_usd = Some(1.0);
        led.enabled = false;
        led.edited_by = Some("monitor".into());
        if let JobPayload::AgentTurn { tools, .. } = &mut led.payload {
            *tools = Some(vec!["queue".into()]);
        }
        store.peer_writes(&led);
        assert_eq!(sched.get_job(&id).await.unwrap().run_count, 0, "stale");

        let edited = sched
            .update_job(
                &id,
                JobEdit {
                    name: Some("renamed".into()),
                    ..edit_session(SessionMode::Pinned)
                },
                "admin",
            )
            .await
            .unwrap()
            .unwrap();

        let stored = store.load_all().await.unwrap().remove(0);
        for job in [&edited, &stored] {
            assert_eq!(job.name, "renamed");
            assert_eq!(job.session_mode(), Some(SessionMode::Pinned));
            assert_eq!(
                (job.run_count, job.last_run, job.next_run),
                (7, led.last_run, led.next_run)
            );
            assert_eq!((job.budget_usd, job.enabled), (Some(1.0), false));
            assert_eq!(
                job.edited_by.as_deref(),
                Some("admin"),
                "the edit's editor is written"
            );
            assert!(
                matches!(&job.payload, JobPayload::AgentTurn { tools: Some(tools), .. } if tools == &["queue"]),
                "the edit is applied to the payload the store holds"
            );
        }
    }

    #[tokio::test]
    async fn a_runs_bookkeeping_keeps_an_edit_a_peer_made_since_the_leaders_snapshot() {
        let (sched, store) = follower().await;
        sched.set_ready();
        let id = sched
            .add_job_owned(
                "t",
                None,
                hourly(),
                reminder_payload(),
                Some("u".into()),
                None,
            )
            .await
            .unwrap();
        // Its owner renamed and paused it on a peer; this instance read the
        // store just before, and the job is due as it last saw it.
        let mut edited = sched.get_job(&id).await.unwrap();
        edited.name = "renamed".into();
        edited.enabled = false;
        edited.edited_by = Some("admin".into());
        store.peer_writes(&edited);
        *sched.last_store_refresh.lock().unwrap() = Some(std::time::Instant::now());
        sched.jobs.write().await[0].next_run = Some(Utc::now() - chrono::Duration::seconds(1));

        sched.tick().await;

        let stored = store.load_all().await.unwrap().remove(0);
        assert_eq!(stored.run_count, 1, "the run is counted");
        assert_eq!((stored.name.as_str(), stored.enabled), ("renamed", false));
        assert_eq!(
            stored.edited_by.as_deref(),
            Some("admin"),
            "a run never clears it"
        );
    }

    #[tokio::test]
    async fn upsert_then_sweep_by_id_collapses_same_named_duplicates() {
        let sched = test_scheduler().await;
        let schedule = || Schedule::Cron {
            expr: "0 8 * * 1-5".to_string(),
            tz: Some("Europe/London".to_string()),
        };
        let payload = || JobPayload::WorkflowStart {
            workflow_id: "wf".to_string(),
            payload: serde_json::json!({}),
            channel_id: Some("C1".to_string()),
            thread_id: None,
        };

        // Every pre-fix reload added a fresh row under the same name.
        for _ in 0..3 {
            sched
                .add_job_with_desc("workflow-schedule:wf:0", None, schedule(), payload())
                .await
                .unwrap();
        }
        assert_eq!(sched.list_jobs().await.len(), 3);

        let kept = sched
            .upsert_job("workflow-schedule:wf:0", None, schedule(), payload())
            .await
            .unwrap();

        // The sweep itself is `workflow_runtime::stale_schedule_job_ids`, covered
        // there; this asserts the scheduler primitives it composes.
        let live = std::collections::HashSet::from([kept.clone()]);
        let jobs = sched.list_jobs().await;
        let stale = crate::workflow_runtime::stale_schedule_job_ids(
            jobs.iter().map(|j| (j.id.as_str(), j.name.as_str())),
            &live,
        );
        for id in &stale {
            sched.remove_job(id).await;
        }

        let remaining = sched.list_jobs().await;
        assert_eq!(remaining.len(), 1, "one row per trigger must survive");
        assert_eq!(remaining[0].id, kept);
    }

    #[tokio::test]
    async fn remove_workflow_start_jobs_sweeps_only_workflow_jobs() {
        let sched = test_scheduler().await;
        let schedule = || Schedule::Cron {
            expr: "0 8 * * 1-5".to_string(),
            tz: None,
        };
        let wf_payload = |id: &str| JobPayload::WorkflowStart {
            workflow_id: id.to_string(),
            payload: serde_json::json!({}),
            channel_id: Some("C1".to_string()),
            thread_id: None,
        };
        for id in ["wf", "wf2"] {
            sched
                .add_job_with_desc(
                    &format!("workflow-schedule:{id}:0"),
                    None,
                    schedule(),
                    wf_payload(id),
                )
                .await
                .unwrap();
        }
        sched
            .add_job_with_desc("reminder", None, schedule(), turn_payload())
            .await
            .unwrap();

        assert_eq!(sched.remove_workflow_start_jobs().await, 2);
        let remaining = sched.list_jobs().await;
        assert_eq!(
            remaining.len(),
            1,
            "non-workflow jobs must survive the sweep"
        );
        assert!(matches!(remaining[0].payload, JobPayload::AgentTurn { .. }));
        assert_eq!(sched.remove_workflow_start_jobs().await, 0);
    }

    #[tokio::test]
    async fn upsert_job_keeps_a_pending_occurrence_when_the_cadence_is_unchanged() {
        let sched = test_scheduler().await;
        let schedule = || Schedule::Cron {
            expr: "0 8 * * 1-5".to_string(),
            tz: None,
        };
        let id = sched
            .upsert_job(
                "workflow-schedule:wf:0",
                None,
                schedule(),
                JobPayload::MonitorSweep,
            )
            .await
            .unwrap();
        let armed = sched.get_job(&id).await.unwrap().next_run;

        sched
            .upsert_job(
                "workflow-schedule:wf:0",
                None,
                schedule(),
                JobPayload::MonitorSweep,
            )
            .await
            .unwrap();
        assert_eq!(
            sched.get_job(&id).await.unwrap().next_run,
            armed,
            "a reload must not push a due job past its own occurrence"
        );

        sched
            .upsert_job(
                "workflow-schedule:wf:0",
                None,
                Schedule::Cron {
                    expr: "0 14 * * 1-5".to_string(),
                    tz: None,
                },
                JobPayload::MonitorSweep,
            )
            .await
            .unwrap();
        assert_ne!(
            sched.get_job(&id).await.unwrap().next_run,
            armed,
            "an edited cron must re-arm"
        );
    }

    #[tokio::test]
    async fn upsert_job_preserves_identity_and_run_count() {
        let sched = test_scheduler().await;
        let schedule = || Schedule::Cron {
            expr: "0 8 * * 1-5".to_string(),
            tz: None,
        };
        let first = sched
            .upsert_job(
                "workflow-schedule:wf:0",
                None,
                schedule(),
                JobPayload::MonitorSweep,
            )
            .await
            .unwrap();
        let second = sched
            .upsert_job(
                "workflow-schedule:wf:0",
                None,
                schedule(),
                JobPayload::MonitorSweep,
            )
            .await
            .unwrap();
        assert_eq!(first, second, "a reload must not mint a new job id");
        assert_eq!(sched.list_jobs().await.len(), 1);
    }

    #[tokio::test]
    async fn owned_recurring_agent_jobs_get_default_caps_system_jobs_do_not() {
        let sched = test_scheduler().await;
        let hourly = Schedule::Every {
            every_secs: 3600,
            anchor: None,
        };
        let owned = sched
            .add_job_owned(
                "owned",
                None,
                hourly.clone(),
                turn_payload(),
                Some("user-1".into()),
                None,
            )
            .await
            .unwrap();
        let owned = sched.get_job(&owned).await.unwrap();
        assert_eq!(owned.max_runs, Some(100));
        assert_eq!(owned.budget_usd, Some(25.0));
        assert!(owned.expires_at.is_some());

        // Creator-less registration (system boot path): no caps, no floor.
        let system = sched
            .add_job(
                "system",
                Schedule::Every {
                    every_secs: 120,
                    anchor: None,
                },
                JobPayload::MonitorSweep,
            )
            .await
            .unwrap();
        let system = sched.get_job(&system).await.unwrap();
        assert!(system.max_runs.is_none());
        assert!(system.expires_at.is_none());
    }

    #[tokio::test]
    async fn owned_schedule_below_floor_is_rejected_at_insert_update_and_upsert() {
        let sched = test_scheduler().await;
        let fast = Schedule::Every {
            every_secs: 30,
            anchor: None,
        };
        assert!(sched
            .add_job_owned(
                "fast",
                None,
                fast.clone(),
                turn_payload(),
                Some("u".into()),
                None
            )
            .await
            .is_err());

        let ok = sched
            .add_job_owned(
                "slow",
                None,
                Schedule::Every {
                    every_secs: 3600,
                    anchor: None,
                },
                turn_payload(),
                Some("u".into()),
                None,
            )
            .await
            .unwrap();
        assert!(sched
            .update_job(
                &ok,
                JobEdit {
                    schedule: Some(fast.clone()),
                    ..Default::default()
                },
                "admin",
            )
            .await
            .is_err());
        // The upsert-by-name in-place branch must validate too — it bypasses
        // insert_job entirely.
        assert!(sched
            .upsert_job("slow", None, fast, turn_payload())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn cap_breach_catches_expiry_run_limit_and_leaves_fresh_jobs_alone() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job_owned(
                "capped",
                None,
                Schedule::Every {
                    every_secs: 3600,
                    anchor: None,
                },
                turn_payload(),
                Some("u".into()),
                None,
            )
            .await
            .unwrap();
        let now = Utc::now();
        let mut job = sched.get_job(&id).await.unwrap();
        assert!(sched.cap_breach(&job, &now).is_none());

        job.run_count = 100;
        assert!(sched
            .cap_breach(&job, &now)
            .is_some_and(|r| r.contains("run limit")));

        job.run_count = 0;
        job.expires_at = Some(now - chrono::Duration::hours(1));
        assert!(sched
            .cap_breach(&job, &now)
            .is_some_and(|r| r.contains("expired")));
    }

    #[tokio::test]
    async fn cap_breach_catches_cumulative_job_spend() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job_owned(
                "spender",
                None,
                Schedule::Every {
                    every_secs: 3600,
                    anchor: None,
                },
                turn_payload(),
                Some("u".into()),
                None,
            )
            .await
            .unwrap();
        let job = sched.get_job(&id).await.unwrap();
        assert_eq!(job.budget_usd, Some(25.0));

        let record = |cost: f64, task_id: String| workforce_common::persistence::CostRecord {
            agent_id: "a".to_string(),
            model: "m".to_string(),
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            cost_usd: cost,
            team_id: None,
            task_id: Some(task_id),
            task_type: None,
            ticket_id: None,
            identity_id: None,
            description: None,
            ..Default::default()
        };
        let service = sched.service();
        let store = &service.telemetry_store;
        store
            .record_cost(&record(20.0, format!("scheduler:{id}:1")))
            .unwrap();
        // Another job's spend must not count against this one.
        store
            .record_cost(&record(90.0, "scheduler:other-job:1".to_string()))
            .unwrap();
        // A subscription's estimated value is not money the job spent.
        store
            .record_cost(&workforce_common::persistence::CostRecord {
                billing: workforce_common::subscription::Billing::Subscription,
                ..record(90.0, format!("scheduler:{id}:sub"))
            })
            .unwrap();
        assert!(sched.cap_breach(&job, &Utc::now()).is_none());

        store
            .record_cost(&record(6.0, format!("scheduler:{id}:2")))
            .unwrap();
        assert!(sched
            .cap_breach(&job, &Utc::now())
            .is_some_and(|r| r.contains("budget")));
    }

    #[tokio::test]
    async fn legacy_agent_turn_consolidation_job_migrates_to_typed_payload() {
        let sched = test_scheduler().await;
        // Simulate a pre-upgrade persisted row: the old AgentTurn payload
        // under the exact registration name.
        sched
            .upsert_job(
                "memory-consolidation",
                None,
                Schedule::Every {
                    every_secs: 7200,
                    anchor: None,
                },
                turn_payload(),
            )
            .await
            .unwrap();

        let id =
            crate::memory_consolidation::register_consolidation_job(sched.as_ref(), Some(7200))
                .await
                .unwrap();
        let job = sched.get_job(&id).await.unwrap();
        assert!(matches!(
            job.payload,
            JobPayload::Consolidation { identity_id: None }
        ));
        assert_eq!(
            job.creator_identity_id.as_deref(),
            Some(crate::memory_consolidation::CONSOLIDATION_SYSTEM_IDENTITY)
        );
        // Registration is idempotent by name — one job, not two.
        let all = sched.list_jobs().await;
        assert_eq!(
            all.iter()
                .filter(|j| j.name == "memory-consolidation")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn tighten_job_caps_never_loosens() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job_owned(
                "t",
                None,
                Schedule::Every {
                    every_secs: 3600,
                    anchor: None,
                },
                turn_payload(),
                Some("u".into()),
                None,
            )
            .await
            .unwrap();
        assert!(sched.tighten_job_caps(&id, Some(10), None, None).await);
        assert_eq!(sched.get_job(&id).await.unwrap().max_runs, Some(10));
        assert!(sched.tighten_job_caps(&id, Some(50), None, None).await);
        assert_eq!(sched.get_job(&id).await.unwrap().max_runs, Some(10));
    }

    #[test]
    fn consolidation_payload_round_trips() {
        let payload = JobPayload::Consolidation {
            identity_id: Some("user-1".to_string()),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["kind"], "consolidation");
        let back: JobPayload = serde_json::from_value(json).unwrap();
        assert!(matches!(
            back,
            JobPayload::Consolidation { identity_id: Some(id) } if id == "user-1"
        ));
    }

    #[test]
    fn next_run_every() {
        let now = Utc::now();
        let schedule = Schedule::Every {
            every_secs: 3600,
            anchor: None,
        };

        let next = next_run_time(&schedule, &now, DEFAULT_TZ).expect("should have next run");
        assert!(next > now);
    }

    #[test]
    fn next_run_cron_utc() {
        // "every minute" cron in UTC
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 30, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "* * * * *".to_string(),
            tz: None,
        };

        let next = next_run_time(&schedule, &now, DEFAULT_TZ).expect("should parse cron");
        assert!(next > now);
        // Should be at 12:31
        assert_eq!(next.minute(), 31);
    }

    #[test]
    fn next_run_cron_with_timezone() {
        // Cron "at 09:00 every day" in New York time
        let _ny: Tz = "America/New_York".parse().expect("valid tz");

        // At 12:00 UTC on a summer day (= 08:00 EDT), next 09:00 EDT = 13:00 UTC
        let now = Utc.with_ymd_and_hms(2026, 7, 15, 12, 0, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 9 * * *".to_string(),
            tz: Some("America/New_York".to_string()),
        };

        let next = next_run_time(&schedule, &now, DEFAULT_TZ).expect("should parse cron");
        assert!(next > now);
        // 09:00 EDT = 13:00 UTC
        assert_eq!(next.hour(), 13);
        assert_eq!(next.minute(), 0);
    }

    #[test]
    fn next_run_cron_uses_default_tz() {
        // Cron with no explicit tz should use the default_tz
        let london: Tz = "Europe/London".parse().expect("valid tz");

        // 2026-01-15 (winter, GMT = UTC+0) at 08:30 UTC
        let now = Utc.with_ymd_and_hms(2026, 1, 15, 8, 30, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 9 * * *".to_string(),
            tz: None,
        };

        // With London as default, 09:00 GMT = 09:00 UTC in January
        let next = next_run_time(&schedule, &now, london).expect("should parse cron");
        assert_eq!(next.hour(), 9);
        assert_eq!(next.minute(), 0);
    }

    #[test]
    fn cron_invalid_expression_returns_none() {
        let now = Utc::now();
        let schedule = Schedule::Cron {
            expr: "not a cron".to_string(),
            tz: None,
        };
        assert!(next_run_time(&schedule, &now, DEFAULT_TZ).is_none());
    }

    #[test]
    fn job_serialization_round_trip() {
        let job = ScheduledJob {
            id: "test-123".to_string(),
            name: "daily report".to_string(),
            description: Some("Send daily summary".to_string()),
            schedule: Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: Some("Europe/London".to_string()),
            },
            payload: JobPayload::AgentTurn {
                message: "Generate report".to_string(),
                channel: Some("slack".to_string()),
                channel_id: None,
                thread_id: None,
                model: Some("claude-sonnet-4".to_string()),
                user_id: None,
                max_rounds: None,
                agent_owns_delivery: false,
                tools: None,
            },
            enabled: true,
            created_at: Utc::now(),
            last_run: None,
            next_run: Some(Utc::now()),
            run_count: 0,
            is_reminder: false,
            delivery_failures: 0,
            creator_identity_id: Some("user-abc".to_string()),
            run_as_identity_id: None,
            bill_to_identity_id: None,
            visibility: Some(VISIBILITY_PRIVATE.to_string()),
            max_runs: None,
            budget_usd: None,
            expires_at: None,
            deliver_to: None,
            edited_by: None,
            paused_by_suspension: false,
            paused_by_plan: false,
            plan_resumed_at: None,
            plan_hourly_limit: None,
            alarm: Default::default(),
            reminder: None,
        };

        let json = serde_json::to_string(&job).unwrap();
        let deserialized: ScheduledJob = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.name, "daily report");
        assert_eq!(
            deserialized.creator_identity_id.as_deref(),
            Some("user-abc")
        );
        assert_eq!(
            deserialized.description.as_deref(),
            Some("Send daily summary")
        );
    }

    fn job_fixture(
        creator: Option<&str>,
        visibility: Option<&str>,
        payload: JobPayload,
    ) -> ScheduledJob {
        let is_reminder = matches!(payload, JobPayload::Reminder { .. });
        ScheduledJob {
            id: "fixture".to_string(),
            name: "fixture".to_string(),
            description: None,
            schedule: Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: None,
            },
            payload,
            enabled: true,
            created_at: Utc::now(),
            last_run: None,
            next_run: None,
            run_count: 0,
            is_reminder,
            delivery_failures: 0,
            creator_identity_id: creator.map(str::to_string),
            run_as_identity_id: None,
            bill_to_identity_id: None,
            visibility: visibility.map(str::to_string),
            max_runs: None,
            budget_usd: None,
            expires_at: None,
            deliver_to: None,
            edited_by: None,
            paused_by_suspension: false,
            paused_by_plan: false,
            plan_resumed_at: None,
            plan_hourly_limit: None,
            alarm: Default::default(),
            reminder: None,
        }
    }

    fn agent_turn() -> JobPayload {
        JobPayload::AgentTurn {
            message: "go".to_string(),
            channel: None,
            channel_id: None,
            thread_id: None,
            model: None,
            user_id: None,
            max_rounds: None,
            agent_owns_delivery: false,
            tools: None,
        }
    }

    fn turn_with(edit: fn(&mut JobPayload)) -> JobPayload {
        let mut payload = agent_turn();
        edit(&mut payload);
        payload
    }

    #[test]
    fn a_persons_own_private_job_is_theirs_whatever_it_posts_or_uses() {
        use crate::serve::RunAuthor::Principal;
        let own = |payload| job_fixture(Some("alice"), None, payload);
        let mut run_as_self = own(agent_turn());
        run_as_self.run_as_identity_id = Some("alice".to_string());
        let mut billed_elsewhere = own(agent_turn());
        billed_elsewhere.bill_to_identity_id = Some("system:indexing".to_string());
        let mut saved_by_herself = own(agent_turn());
        saved_by_herself.edited_by = Some("alice".to_string());
        let cases = [
            ("the default toolset", own(agent_turn())),
            (
                "posting for itself",
                own(turn_with(|payload| {
                    if let JobPayload::AgentTurn {
                        agent_owns_delivery,
                        ..
                    } = payload
                    {
                        *agent_owns_delivery = true;
                    }
                })),
            ),
            (
                "a stored team channel",
                own(turn_with(|payload| {
                    if let JobPayload::AgentTurn { channel_id, .. } = payload {
                        *channel_id = Some("C1".to_string());
                    }
                })),
            ),
            (
                "tools that post",
                own(turn_with(|payload| {
                    if let JobPayload::AgentTurn { tools, .. } = payload {
                        *tools = Some(vec!["messaging.send".to_string()]);
                    }
                })),
            ),
            ("an explicit run-as of herself", run_as_self),
            (
                "shared with everyone",
                job_fixture(Some("alice"), Some(VISIBILITY_GLOBAL), agent_turn()),
            ),
            ("billed to a system lane", billed_elsewhere),
            ("saved again by herself", saved_by_herself),
        ];
        for (why, job) in &cases {
            assert_eq!(
                run_author(job, std::slice::from_ref(job)),
                Principal,
                "{why}"
            );
        }
    }

    #[test]
    fn a_job_anyone_else_is_in_charge_of_is_not_the_persons_own() {
        use crate::serve::RunAuthor::Other;
        let mut on_behalf = job_fixture(Some("admin"), None, agent_turn());
        on_behalf.run_as_identity_id = Some("alice".to_string());
        let mut edited = job_fixture(Some("alice"), None, agent_turn());
        edited.edited_by = Some("admin".to_string());
        let mut automated = job_fixture(Some("alice"), None, agent_turn());
        automated.edited_by = Some("monitor".to_string());
        let mut system = job_fixture(Some("system:consolidation"), None, agent_turn());
        system.run_as_identity_id = Some("alice".to_string());
        let cases = [
            ("nobody created it", job_fixture(None, None, agent_turn())),
            ("an admin made it to run as her", on_behalf),
            ("an admin last edited it", edited),
            ("a monitor's turn created it", automated),
            ("the system's job", system),
        ];
        for (why, job) in &cases {
            assert_eq!(run_author(job, std::slice::from_ref(job)), Other, "{why}");
        }
    }

    #[test]
    fn an_old_stored_job_with_no_editor_record_is_judged_by_its_creator() {
        let mut stored =
            serde_json::to_value(job_fixture(Some("alice"), None, agent_turn())).unwrap();
        stored.as_object_mut().unwrap().remove("edited_by");
        let job: ScheduledJob = serde_json::from_value(stored).unwrap();
        assert_eq!(job.edited_by, None);
        assert_eq!(
            run_author(&job, std::slice::from_ref(&job)),
            crate::serve::RunAuthor::Principal
        );
    }

    #[test]
    fn a_pinned_job_is_its_persons_own_while_only_their_own_jobs_continue_its_session() {
        use crate::serve::RunAuthor::{Other, Principal};
        let pinned = |creator: &str, channel: &str| {
            let mut payload = agent_turn();
            if let JobPayload::AgentTurn {
                channel: pinned, ..
            } = &mut payload
            {
                *pinned = Some(channel.to_string());
            }
            let mut job = job_fixture(Some(creator), None, payload);
            job.run_as_identity_id = Some("alice".to_string());
            job
        };
        let own = pinned("alice", "ios");
        let also_own = pinned("alice", "ios");
        let on_behalf = pinned("admin", "ios");
        let elsewhere = pinned("admin", "slack:w1:D1:17.1");
        assert_eq!(
            run_author(&own, &[own.clone(), also_own, elsewhere.clone()]),
            Principal
        );
        assert_eq!(
            run_author(&own, &[own.clone(), on_behalf.clone(), elsewhere]),
            Other,
            "an admin's job run as her writes to the session her job replays"
        );
        assert_eq!(run_author(&on_behalf, &[own, on_behalf.clone()]), Other);
    }

    #[tokio::test]
    async fn a_schedule_edit_records_its_editor_and_the_creators_save_makes_it_theirs_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, _server) = crate::serve::testing::service_on_mock_llm(tmp.path()).await;
        let sched = Scheduler::new(service);
        let id = sched
            .add_job_owned(
                "own",
                None,
                Schedule::Every {
                    every_secs: 86_400,
                    anchor: None,
                },
                agent_turn(),
                Some("alice".to_string()),
                None,
            )
            .await
            .unwrap();
        let editor = |job: Option<ScheduledJob>| job.unwrap().edited_by;

        let paused = sched
            .update_job(
                &id,
                JobEdit {
                    name: Some("renamed".into()),
                    enabled: Some(false),
                    ..Default::default()
                },
                "admin",
            )
            .await
            .unwrap();
        assert_eq!(
            editor(paused),
            None,
            "renaming or pausing changes nothing it does"
        );
        assert!(
            sched
                .update_job_bill_to(&id, Some("system:indexing".into()))
                .await
        );
        assert_eq!(
            editor(sched.get_job(&id).await),
            None,
            "billing is not control"
        );

        let hourly = || Schedule::Every {
            every_secs: 3_600,
            anchor: None,
        };
        let retime = || JobEdit {
            schedule: Some(hourly()),
            ..Default::default()
        };
        let retimed = sched.update_job(&id, retime(), "admin").await.unwrap();
        assert_eq!(editor(retimed), Some("admin".to_string()));

        let resave = |by: &'static str| {
            let sched = &sched;
            let id = id.clone();
            async move {
                sched
                    .update_job(&id, JobEdit::default(), by)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        assert!(is_own(&resave("alice").await));

        for (what, edit) in [
            ("its session", edit_session(SessionMode::Pinned)),
            (
                "its tools",
                JobEdit {
                    tools: Some(vec!["notes".into()]),
                    ..Default::default()
                },
            ),
            (
                "who may read it",
                JobEdit {
                    visibility: Some(VISIBILITY_GLOBAL.into()),
                    ..Default::default()
                },
            ),
        ] {
            let changed = sched.update_job(&id, edit, "admin").await.unwrap();
            assert_eq!(editor(changed), Some("admin".to_string()), "{what}");
            assert!(is_own(&resave("alice").await), "{what}");
        }

        let shared = sched
            .update_job(
                &id,
                JobEdit {
                    visibility: Some(VISIBILITY_GLOBAL.into()),
                    ..Default::default()
                },
                "admin",
            )
            .await
            .unwrap();
        assert_eq!(
            editor(shared),
            Some("admin".to_string()),
            "who may read its history is hers to choose"
        );

        let resaved_by_a_run = workforce_agent::runner::CURRENT_SESSION_KEY
            .scope(
                "scheduler:job:1700000000000".to_string(),
                sched.update_job(&id, retime(), "alice"),
            )
            .await
            .unwrap();
        assert_eq!(
            editor(resaved_by_a_run),
            Some("scheduler".to_string()),
            "a run as her is not her saving it"
        );
    }

    #[tokio::test]
    async fn a_job_an_automated_turn_creates_records_that_source() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, _server) = crate::serve::testing::service_on_mock_llm(tmp.path()).await;
        let sched = Scheduler::new(service);
        let daily = || Schedule::Every {
            every_secs: 86_400,
            anchor: None,
        };
        for (session, origin) in [
            ("monitor:m1:1.1", Some("monitor")),
            ("heartbeat:inbox:1700000000000", Some("heartbeat")),
            ("scheduler:job:1700000000000", Some("scheduler")),
            ("workflow:run:step", Some("workflow")),
            ("slack:w1:C1:17.1", None),
            ("ios", None),
            ("agent-job:j1", None),
        ] {
            let id = workforce_agent::runner::CURRENT_SESSION_KEY
                .scope(
                    session.to_string(),
                    workforce_agent::runner::CURRENT_USER_ID.scope(
                        "alice".to_string(),
                        sched.add_job(session, daily(), agent_turn()),
                    ),
                )
                .await
                .unwrap();
            let job = sched.get_job(&id).await.unwrap();
            assert_eq!(
                job.creator_identity_id.as_deref(),
                Some("alice"),
                "{session}"
            );
            assert_eq!(job.edited_by.as_deref(), origin, "{session}");
        }
    }

    /// A sub-agent runs in a session of its own, so the automation that
    /// spawned it travels with the job that runs it, into the tool task a
    /// job is created in; one a person's own turn spawned carries none.
    #[tokio::test]
    async fn a_job_a_sub_agent_creates_records_the_automation_that_spawned_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, _server) = crate::serve::testing::service_on_mock_llm(tmp.path()).await;
        let sched = Arc::new(Scheduler::new(service));
        for (spawned_in, origin) in [
            ("heartbeat:inbox:1700000000000", Some("heartbeat")),
            ("monitor:m1:1.1", Some("monitor")),
            ("slack:w1:D1:17.1", None),
        ] {
            let submitted = workforce_agent::runner::CURRENT_SESSION_KEY.sync_scope(
                spawned_in.to_string(),
                || {
                    crate::job_runner::AgentJobConfig::new(
                        "follow up".to_string(),
                        crate::job_runner::AgentProfile::Full,
                        workforce_common::session::TurnPrincipal::run_as(Some("alice".into())),
                    )
                },
            );
            assert_eq!(
                submitted.automated_origin.as_deref(),
                origin,
                "{spawned_in}"
            );

            let sched = Arc::clone(&sched);
            let created = descending_from(
                submitted.automated_origin,
                workforce_agent::runner::CURRENT_SESSION_KEY.scope(
                    "agent-job:j1".to_string(),
                    workforce_agent::runner::CURRENT_USER_ID.scope(
                        "alice".to_string(),
                        // Spawned as the runner spawns a tool call.
                        async {
                            workforce_agent::runner::spawn_in_session_context(async move {
                                let id = sched
                                    .add_job(
                                        "follow-up",
                                        Schedule::Every {
                                            every_secs: 86_400,
                                            anchor: None,
                                        },
                                        agent_turn(),
                                    )
                                    .await
                                    .unwrap();
                                sched.get_job(&id).await.unwrap()
                            })
                            .await
                        },
                    ),
                ),
            )
            .await
            .unwrap();
            assert_eq!(created.edited_by.as_deref(), origin, "{spawned_in}");
            assert_eq!(is_own(&created), origin.is_none(), "{spawned_in}");
        }
    }

    #[test]
    fn only_a_persons_job_session_continuing_a_web_conversation_reads_as_one() {
        assert!(continues_conversation(&continued_session_channel(
            "ios",
            Some("alice")
        )));
        for session in [
            continued_session_channel("slack:w1:D1:17.1", Some("alice")),
            continued_session_channel("ios", None),
            isolated_run_channel("scheduler", "job", Utc::now()),
        ] {
            assert!(!continues_conversation(&session), "{session}");
        }
    }

    /// Two people's jobs continuing a session of the same name — every web
    /// conversation's is `ios` — each replay their own runs and never the
    /// other's.
    #[tokio::test]
    async fn a_job_continuing_a_session_never_replays_another_persons_runs() {
        const ALICE: &str = "6f1c1c3e-2a51-4a8e-9a57-0d6b1c9f2b11";
        const BOB: &str = "0b7f3d52-8f0a-4c2f-9d44-3c1e6a1f4e22";
        let tmp = tempfile::tempdir().unwrap();
        let (service, server) = crate::serve::testing::service_on_mock_llm(tmp.path()).await;
        let sched = Scheduler::new(service);
        let mut jobs = Vec::new();
        for (person, message) in [(ALICE, "ALICE-JOB-MARKER"), (BOB, "BOB-JOB-MARKER")] {
            let payload = JobPayload::AgentTurn {
                message: message.to_string(),
                channel: Some("ios".to_string()),
                channel_id: None,
                thread_id: None,
                model: None,
                user_id: None,
                max_rounds: None,
                agent_owns_delivery: false,
                tools: None,
            };
            let every = Schedule::Every {
                every_secs: 86_400,
                anchor: None,
            };
            let id = workforce_agent::runner::CURRENT_USER_ID
                .scope(person.to_string(), sched.add_job(message, every, payload))
                .await
                .unwrap();
            jobs.push(id);
        }
        for id in jobs.iter().chain(&jobs) {
            assert!(sched.run_job_now(id).await.unwrap().success);
        }

        let sent: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .collect();
        let of = |marker: &str| -> Vec<&String> {
            sent.iter().filter(|body| body.contains(marker)).collect()
        };
        assert!(
            of("ALICE-JOB-MARKER").len() >= 2 && of("BOB-JOB-MARKER").len() >= 2,
            "each job ran twice"
        );
        assert!(
            of("ALICE-JOB-MARKER")
                .last()
                .is_some_and(|body| body.matches("ALICE-JOB-MARKER").count() >= 2),
            "a job's second run continues its first"
        );
        assert!(
            !sent
                .iter()
                .any(|body| body.contains("ALICE-JOB-MARKER") && body.contains("BOB-JOB-MARKER")),
            "one person's run replayed the other's"
        );
    }

    #[test]
    fn a_continued_session_is_one_per_person_a_job_runs_as() {
        assert_eq!(continued_session_channel("ios", None), "ios");
        assert_eq!(
            continued_session_channel("slack:w1:C1:17.1", Some("alice")),
            "scheduler:alice:slack:w1:C1:17.1"
        );
        assert!(crate::turn_extraction::is_internal_channel(
            &continued_session_channel("ios", Some("alice"))
        ));
        assert_ne!(
            continued_session_channel("ios", Some("alice")),
            continued_session_channel("ios", Some("bob"))
        );
    }

    #[test]
    fn effective_run_as_identity_prefers_run_as_then_creator() {
        let creator_only = job_fixture(Some("creator"), None, agent_turn());
        assert_eq!(creator_only.effective_run_as_identity(), Some("creator"));

        let mut overridden = job_fixture(Some("creator"), None, agent_turn());
        overridden.run_as_identity_id = Some("runner".to_string());
        assert_eq!(overridden.effective_run_as_identity(), Some("runner"));

        assert_eq!(
            job_fixture(None, None, agent_turn()).effective_run_as_identity(),
            None
        );
        assert_eq!(
            job_fixture(Some(""), None, agent_turn()).effective_run_as_identity(),
            None
        );
    }

    #[test]
    fn effective_billing_identity_prefers_bill_to_then_run_as() {
        let mut job = job_fixture(Some("creator"), None, agent_turn());
        assert_eq!(job.effective_billing_identity(), Some("creator"));

        job.run_as_identity_id = Some("runner".to_string());
        assert_eq!(job.effective_billing_identity(), Some("runner"));

        job.bill_to_identity_id = Some("system:indexing".to_string());
        assert_eq!(job.effective_billing_identity(), Some("system:indexing"));
        assert_eq!(
            job.effective_run_as_identity(),
            Some("runner"),
            "billing never changes who the job runs as"
        );

        job.bill_to_identity_id = Some(String::new());
        assert_eq!(job.effective_billing_identity(), Some("runner"));
    }

    #[test]
    fn jobs_persisted_before_bill_to_deserialize_cleanly() {
        let mut legacy = serde_json::to_value(job_fixture(Some("c"), None, agent_turn())).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("bill_to_identity_id");
        let job: ScheduledJob = serde_json::from_value(legacy).unwrap();
        assert_eq!(job.bill_to_identity_id, None);
    }

    #[test]
    fn ownerless_job_is_global_by_default() {
        let job = job_fixture(None, None, agent_turn());
        assert_eq!(job.owner(), None);
        assert_eq!(job.effective_visibility(), VISIBILITY_GLOBAL);
    }

    #[test]
    fn owned_job_is_private_by_default() {
        let job = job_fixture(Some("user-1"), None, agent_turn());
        assert_eq!(job.owner(), Some("user-1"));
        assert_eq!(job.effective_visibility(), VISIBILITY_PRIVATE);
    }

    #[test]
    fn explicit_visibility_overrides_default() {
        let job = job_fixture(Some("user-1"), Some(VISIBILITY_GLOBAL), agent_turn());
        assert_eq!(job.effective_visibility(), VISIBILITY_GLOBAL);
        let job = job_fixture(None, Some(VISIBILITY_PRIVATE), agent_turn());
        assert_eq!(job.effective_visibility(), VISIBILITY_PRIVATE);
    }

    #[test]
    fn reminder_owner_falls_back_to_recipient() {
        let payload = JobPayload::Reminder {
            text: "ping".to_string(),
            user_id: "user-2".to_string(),
        };
        let job = job_fixture(None, None, payload);
        assert_eq!(job.owner(), Some("user-2"));
        assert_eq!(job.effective_visibility(), VISIBILITY_PRIVATE);
    }

    #[test]
    fn reminder_is_always_private_even_if_marked_global() {
        let payload = JobPayload::Reminder {
            text: "ping".to_string(),
            user_id: "user-2".to_string(),
        };
        let job = job_fixture(Some("user-2"), Some(VISIBILITY_GLOBAL), payload);
        assert_eq!(job.effective_visibility(), VISIBILITY_PRIVATE);
    }

    // ── owner-scope predicates (mirror the gateway exactly) ──────────────────

    #[test]
    fn owned_job_visible_and_mutable_only_by_owner_or_admin() {
        let job = job_fixture(Some("user-A"), None, agent_turn());
        // Owner: sees and mutates.
        assert!(schedule_visible_to(&job, Some("user-A"), false));
        assert!(schedule_mutable_by(&job, Some("user-A"), false));
        // Other user: neither.
        assert!(!schedule_visible_to(&job, Some("user-B"), false));
        assert!(!schedule_mutable_by(&job, Some("user-B"), false));
        // Admin: both, regardless of identity.
        assert!(schedule_visible_to(&job, Some("user-B"), true));
        assert!(schedule_mutable_by(&job, Some("user-B"), true));
        assert!(schedule_visible_to(&job, None, true));
        assert!(schedule_mutable_by(&job, None, true));
    }

    #[test]
    fn global_non_reminder_job_visible_to_all_but_mutable_only_by_owner() {
        let job = job_fixture(Some("user-A"), Some(VISIBILITY_GLOBAL), agent_turn());
        // Non-owner: can SEE a global job but cannot MUTATE it.
        assert!(schedule_visible_to(&job, Some("user-B"), false));
        assert!(!schedule_mutable_by(&job, Some("user-B"), false));
        // Owner: both.
        assert!(schedule_visible_to(&job, Some("user-A"), false));
        assert!(schedule_mutable_by(&job, Some("user-A"), false));
    }

    #[test]
    fn reminders_never_visible_to_non_owner_even_if_global_marked() {
        let payload = JobPayload::Reminder {
            text: "ping".to_string(),
            user_id: "user-A".to_string(),
        };
        // Marked global, but reminders are forced private.
        let job = job_fixture(Some("user-A"), Some(VISIBILITY_GLOBAL), payload);
        assert!(!schedule_visible_to(&job, Some("user-B"), false));
        assert!(!schedule_mutable_by(&job, Some("user-B"), false));
        assert!(schedule_visible_to(&job, Some("user-A"), false));
        assert!(schedule_mutable_by(&job, Some("user-A"), false));
    }

    #[test]
    fn empty_caller_id_never_matches_empty_owner() {
        // Fail-closed: an empty caller must not match an empty/absent owner.
        let ownerless_private = job_fixture(None, Some(VISIBILITY_PRIVATE), agent_turn());
        assert!(!schedule_visible_to(&ownerless_private, Some(""), false));
        assert!(!schedule_mutable_by(&ownerless_private, Some(""), false));
        assert!(!schedule_visible_to(&ownerless_private, None, false));
        assert!(!schedule_mutable_by(&ownerless_private, None, false));

        // An empty-string owner is also normalised to "no owner" by `owner()`.
        let empty_owner = job_fixture(Some(""), None, agent_turn());
        assert_eq!(empty_owner.owner(), None);
        assert!(!schedule_mutable_by(&empty_owner, Some(""), false));
    }

    #[test]
    fn ownerless_global_job_visible_to_anyone_but_mutable_only_by_admin() {
        // System/legacy jobs (no owner) default to global visibility.
        let job = job_fixture(None, None, agent_turn());
        assert_eq!(job.effective_visibility(), VISIBILITY_GLOBAL);
        assert!(schedule_visible_to(&job, Some("user-A"), false));
        // No owner ⇒ no non-admin can mutate.
        assert!(!schedule_mutable_by(&job, Some("user-A"), false));
        assert!(schedule_mutable_by(&job, None, true));
    }

    #[test]
    fn legacy_json_without_visibility_deserializes() {
        let json = serde_json::json!({
            "id": "j1",
            "name": "legacy",
            "schedule": { "kind": "cron", "expr": "0 9 * * *" },
            "payload": { "kind": "monitor_sweep" },
            "enabled": true,
            "created_at": "2026-01-01T00:00:00Z",
            "run_count": 0,
        });
        let job: ScheduledJob = serde_json::from_value(json).unwrap();
        assert_eq!(job.visibility, None);
        assert_eq!(job.effective_visibility(), VISIBILITY_GLOBAL);
    }

    // `load_jobs` parses the whole `Vec<ScheduledJob>` at once and loads nothing
    // if any entry fails, so a populated pre-upgrade `jobs.json` (no `visibility`
    // field, every payload variant) must still deserialize wholesale.
    #[test]
    fn legacy_jobs_array_loads_every_variant() {
        let json = serde_json::json!([
            {
                "id": "a", "name": "daily-report", "description": "Send report",
                "schedule": { "kind": "cron", "expr": "0 9 * * *", "tz": "Europe/London" },
                "payload": { "kind": "agent_turn", "message": "go", "channel_id": "C1" },
                "enabled": true, "created_at": "2026-01-01T00:00:00Z",
                "last_run": "2026-06-01T09:00:00Z", "next_run": "2026-06-02T09:00:00Z",
                "run_count": 42, "creator_identity_id": "user-1"
            },
            {
                "id": "b", "name": "ping",
                "schedule": { "kind": "at", "at": "2026-12-01T10:00:00Z" },
                "payload": { "kind": "reminder", "text": "stand-up", "user_id": "user-2" },
                "enabled": true, "created_at": "2026-05-01T00:00:00Z", "run_count": 0,
                "is_reminder": true, "delivery_failures": 1, "creator_identity_id": "user-2"
            },
            {
                "id": "c", "name": "monitor-sweep",
                "schedule": { "kind": "every", "every_secs": 300 },
                "payload": { "kind": "monitor_sweep" },
                "enabled": true, "created_at": "2026-03-01T00:00:00Z", "run_count": 1000
            },
            {
                "id": "d", "name": "kickoff",
                "schedule": { "kind": "cron", "expr": "*/15 * * * *" },
                "payload": { "kind": "workflow_start", "workflow_id": "wf-1" },
                "enabled": false, "created_at": "2026-04-01T00:00:00Z", "run_count": 7,
                "run_as_identity_id": "user-9"
            },
            {
                "id": "e", "name": "nudge",
                "schedule": { "kind": "at", "at": "2026-07-01T10:00:00Z" },
                "payload": { "kind": "system_event", "text": "wake", "channel_id": "C2" },
                "enabled": true, "created_at": "2026-02-01T00:00:00Z", "run_count": 3
            }
        ]);
        let jobs: Vec<ScheduledJob> = serde_json::from_value(json).unwrap();
        assert_eq!(jobs.len(), 5);
        assert!(jobs.iter().all(|j| j.visibility.is_none()));
        // Owned jobs become private; ownerless system jobs stay globally visible.
        assert_eq!(jobs[0].effective_visibility(), VISIBILITY_PRIVATE);
        assert_eq!(jobs[1].owner(), Some("user-2"));
        assert_eq!(jobs[1].effective_visibility(), VISIBILITY_PRIVATE);
        assert_eq!(jobs[2].effective_visibility(), VISIBILITY_GLOBAL);
        assert_eq!(jobs[3].effective_visibility(), VISIBILITY_GLOBAL);
        assert_eq!(jobs[4].effective_visibility(), VISIBILITY_GLOBAL);
        assert_eq!(jobs[0].run_count, 42);
        assert!(!jobs[3].enabled);
    }

    #[test]
    fn a_run_record_written_before_notes_existed_still_loads() {
        let stored = r#"{"job_id":"j","job_name":"n","started_at":"2026-01-01T00:00:00Z",
            "finished_at":"2026-01-01T00:00:01Z","duration_ms":1000,"success":true,
            "output":"ok","delivered":true}"#;
        let record: JobRunRecord = serde_json::from_str(stored).unwrap();
        assert_eq!(record.note, None);
        assert!(!serde_json::to_string(&record).unwrap().contains("note"));
    }

    #[test]
    fn run_record_serialization() {
        let record = JobRunRecord {
            job_id: "abc".to_string(),
            job_name: "test".to_string(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            duration_ms: 1500,
            success: true,
            output: "All clear".to_string(),
            delivered: true,
            note: None,
            owner: Some("ann".to_string()),
        };

        let json = serde_json::to_string(&record).unwrap();
        let deserialized: JobRunRecord = serde_json::from_str(&json).unwrap();
        assert!(deserialized.success);
        assert_eq!(deserialized.duration_ms, 1500);
        assert_eq!(deserialized.owner.as_deref(), Some("ann"));
    }

    #[test]
    fn workflow_start_payload_round_trip() {
        let payload = JobPayload::WorkflowStart {
            workflow_id: "daily-digest".to_string(),
            payload: serde_json::json!({"scope": "all"}),
            channel_id: Some("C123".to_string()),
            thread_id: None,
        };
        let json = serde_json::to_string(&payload).unwrap();
        assert!(json.contains("\"kind\":\"workflow_start\""));
        let back: JobPayload = serde_json::from_str(&json).unwrap();
        match back {
            JobPayload::WorkflowStart {
                workflow_id,
                payload,
                channel_id,
                thread_id,
            } => {
                assert_eq!(workflow_id, "daily-digest");
                assert_eq!(payload, serde_json::json!({"scope": "all"}));
                assert_eq!(channel_id.as_deref(), Some("C123"));
                assert!(thread_id.is_none());
            }
            _ => panic!("expected WorkflowStart variant"),
        }
    }

    #[test]
    fn workflow_start_payload_defaults() {
        // Missing optional fields should deserialize to defaults.
        let json = r#"{"kind":"workflow_start","workflow_id":"x"}"#;
        let payload: JobPayload = serde_json::from_str(json).unwrap();
        match payload {
            JobPayload::WorkflowStart {
                workflow_id,
                payload,
                channel_id,
                thread_id,
            } => {
                assert_eq!(workflow_id, "x");
                assert!(payload.is_null());
                assert!(channel_id.is_none());
                assert!(thread_id.is_none());
            }
            _ => panic!("expected WorkflowStart variant"),
        }
    }

    use chrono::Timelike;

    // ── voice delivery ───────────────────────────────────────────────────

    /// Create a job with the task-locals a live turn carries, the way the
    /// scheduler/reminder tools do from inside the runner. `voice_channel` is
    /// what the gateway resolved for THIS turn — empty for every surface but
    /// a voice bridge.
    async fn add_job_in_turn(
        sched: &Arc<Scheduler>,
        voice_channel: &str,
        payload: JobPayload,
    ) -> String {
        workforce_agent::runner::CURRENT_VOICE_CHANNEL
            .scope(
                voice_channel.to_string(),
                workforce_agent::runner::CURRENT_USER_ID.scope(
                    "user-A".to_string(),
                    sched.add_job_with_desc(
                        "spoken",
                        None,
                        Schedule::At {
                            at: Utc::now() + chrono::Duration::seconds(30),
                        },
                        payload,
                    ),
                ),
            )
            .await
            .unwrap()
    }

    pub(crate) fn reminder_payload() -> JobPayload {
        JobPayload::Reminder {
            text: "stretch".into(),
            user_id: "user-A".into(),
        }
    }

    #[tokio::test]
    async fn a_job_created_from_a_spoken_bridge_turn_remembers_the_voice_target() {
        let sched = test_scheduler().await;
        let id = add_job_in_turn(&sched, "voice-pe", reminder_payload()).await;
        let job = sched.get_job(&id).await.unwrap();
        assert_eq!(
            job.deliver_to,
            Some(DeliveryTarget::voice("voice-pe".to_string()))
        );
    }

    /// Everything that is not a spoken bridge turn — typed gateway, Slack,
    /// workflow steps, iOS (a screen the reply already reaches) — keeps
    /// today's Slack delivery. The gateway resolves this per turn, so a web
    /// turn running alongside a spoken one cannot inherit its target.
    #[tokio::test]
    async fn every_other_surface_keeps_slack_delivery() {
        let sched = test_scheduler().await;
        let id = add_job_in_turn(&sched, "", reminder_payload()).await;
        assert!(sched.get_job(&id).await.unwrap().deliver_to.is_none());
    }

    /// What a Slack turn sets up reaches Slack exactly as it did before Desk
    /// was a surface: nothing is stamped for Desk, a reminder goes to the
    /// person's Slack DM, and a job's answer to the channel it names.
    #[tokio::test]
    async fn what_a_slack_turn_sets_up_reaches_slack_as_it_always_did() {
        use workforce_agent::runner::{CURRENT_CHANNEL_ID, CURRENT_THREAD_ID, CURRENT_USER_ID};
        let tmp = tempfile::tempdir().unwrap();
        let (sched, slack, _server) = delivering_scheduler(tmp.path(), |_| {}).await;
        let soon = || Schedule::At {
            at: Utc::now() + chrono::Duration::seconds(30),
        };
        let in_slack = |payload: JobPayload| {
            CURRENT_CHANNEL_ID.scope(
                "C-ops".to_string(),
                CURRENT_THREAD_ID.scope(
                    "1700.1".to_string(),
                    CURRENT_USER_ID.scope(
                        "U1".to_string(),
                        sched.add_job_with_desc("from slack", None, soon(), payload),
                    ),
                ),
            )
        };
        let reminder = in_slack(JobPayload::Reminder {
            text: "stretch".into(),
            user_id: "U1".into(),
        })
        .await
        .unwrap();
        let job = in_slack(JobPayload::AgentTurn {
            message: "status".into(),
            channel: None,
            channel_id: Some("C-ops".into()),
            thread_id: Some("1700.1".into()),
            model: None,
            user_id: None,
            max_rounds: Some(1),
            agent_owns_delivery: false,
            tools: None,
        })
        .await
        .unwrap();
        for id in [&reminder, &job] {
            assert_eq!(sched.get_job(id).await.unwrap().deliver_to, None);
            assert!(sched.run_job_now(id).await.unwrap().delivered);
        }
        assert_eq!(
            slack.sent(),
            [
                (
                    "D-U1".to_string(),
                    None,
                    "\u{1f514} *Reminder:* stretch".to_string()
                ),
                ("C-ops".to_string(), None, "done".to_string()),
            ]
        );
    }

    /// A job created outside any turn (REST, system registration) carries no
    /// task-locals at all and must not fall over reading them.
    #[tokio::test]
    async fn a_job_created_outside_a_turn_has_no_target() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job_with_desc(
                "system",
                None,
                Schedule::At {
                    at: Utc::now() + chrono::Duration::seconds(30),
                },
                reminder_payload(),
            )
            .await
            .unwrap();
        assert!(sched.get_job(&id).await.unwrap().deliver_to.is_none());
    }

    #[tokio::test]
    async fn a_voice_targeted_reminder_is_announced_and_counts_as_delivered() {
        let sched = test_scheduler().await;
        let listeners = Arc::new(crate::voice_announce::VoiceListeners::default());
        let _bridge = listeners.register("voice-pe", Some("user-A".into()));
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        sched.set_voice_announcer(Arc::new(crate::voice_announce::VoiceAnnouncer::new(
            Arc::clone(&listeners),
            tx,
            None,
        )));

        let id = add_job_in_turn(&sched, "voice-pe", reminder_payload()).await;
        let record = sched.run_job_now(&id).await.unwrap();

        assert!(record.delivered, "an announced reminder is delivered");
        let msg = rx.try_recv().expect("the announcement should be queued");
        assert_eq!(msg.msg_type, "reminder");
        assert_eq!(msg.content, "stretch");
        assert_eq!(msg.target_channel.as_deref(), Some("voice-pe"));
        assert_eq!(
            msg.target_identity.as_deref(),
            Some("user-A"),
            "announcements are scoped to the job's owner"
        );
    }

    /// The silent-no-op this feature can fail into: a bridge IS connected on
    /// the right channel, but its device never linked to an identity, so the
    /// announcement is refused and delivery falls back to Slack. Symptomless
    /// from the user's side (the reminder still arrives, just in the wrong
    /// place), so it is pinned here rather than left to a live smoke test.
    #[tokio::test]
    async fn an_unlinked_bridge_does_not_receive_and_falls_back() {
        let sched = test_scheduler().await;
        let listeners = Arc::new(crate::voice_announce::VoiceListeners::default());
        // Registered, right channel, but no identity — a paired device that
        // was never linked to its owner.
        let _bridge = listeners.register("voice-pe", None);
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        sched.set_voice_announcer(Arc::new(crate::voice_announce::VoiceAnnouncer::new(
            Arc::clone(&listeners),
            tx,
            None,
        )));

        let id = add_job_in_turn(&sched, "voice-pe", reminder_payload()).await;
        let record = sched.run_job_now(&id).await.unwrap();

        assert!(
            rx.try_recv().is_err(),
            "an unlinked device must not be told another identity's reminder"
        );
        assert!(
            !record.delivered,
            "refused voice delivery must fall through to Slack, not count as delivered"
        );
    }

    /// No bridge connected and (in tests) no Slack either: the run counts as
    /// undelivered so the existing retry-with-backoff machinery takes over
    /// and announces once the bridge returns.
    #[tokio::test]
    async fn a_voice_reminder_with_no_bridge_falls_back_and_is_undelivered() {
        let sched = test_scheduler().await;
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        sched.set_voice_announcer(Arc::new(crate::voice_announce::VoiceAnnouncer::new(
            Arc::new(crate::voice_announce::VoiceListeners::default()),
            tx,
            None,
        )));

        let id = add_job_in_turn(&sched, "voice-pe", reminder_payload()).await;
        let record = sched.run_job_now(&id).await.unwrap();

        assert!(!record.delivered, "nothing was listening anywhere");
        assert!(rx.try_recv().is_err(), "no announcement should be queued");
    }

    /// A Desk room thread, as a turn there answers to it.
    fn desk_thread() -> workforce_common::channels::desk::DeskScope {
        use workforce_common::channels::desk::{DeskPlace, DeskTarget};
        let room = uuid::Uuid::from_u128(21);
        workforce_common::channels::desk::DeskScope {
            target: DeskTarget::of_turn(
                &DeskPlace::Room {
                    room,
                    name: "Planning".into(),
                    thread: Some(uuid::Uuid::from_u128(22)),
                },
                &format!("desk:{room}"),
                Some("device-1"),
                false,
            ),
            owner: "person-1".into(),
            attended: true,
            relayed: false,
            relayed_by: None,
        }
    }

    /// Make a job in a turn of `person`'s answering to `scope`.
    async fn add_job_on_desk(
        sched: &Arc<Scheduler>,
        person: Option<&str>,
        scope: workforce_common::channels::desk::DeskScope,
        payload: JobPayload,
    ) -> String {
        workforce_agent::runner::with_desk(
            Some(scope),
            sched.add_job_owned(
                "from desk",
                None,
                Schedule::At {
                    at: Utc::now() + chrono::Duration::seconds(30),
                },
                payload,
                person.map(str::to_string),
                None,
            ),
        )
        .await
        .unwrap()
    }

    /// A bank job is refused up front however it is made or changed (the
    /// REST POST and PUT included): it answers only in the person's own
    /// Desk DM, and holds nothing but the bank's own tools.
    #[tokio::test]
    async fn a_bank_job_is_refused_up_front_by_every_path_that_makes_or_changes_it() {
        use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
        let sched = test_scheduler().await;
        let with_tools = |tools: &[&str]| JobPayload::AgentTurn {
            message: "check my spending".into(),
            channel: None,
            channel_id: None,
            thread_id: None,
            model: None,
            user_id: None,
            max_rounds: None,
            agent_owns_delivery: false,
            tools: Some(tools.iter().map(|t| t.to_string()).collect()),
        };
        let dm = || DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
            owner: "ann".into(),
            attended: true,
            relayed: false,
            relayed_by: None,
        };
        let post = |scope: Option<DeskScope>, tools: &'static [&'static str]| {
            let sched = Arc::clone(&sched);
            let payload = with_tools(tools);
            async move {
                workforce_agent::runner::with_desk(
                    scope,
                    sched.add_job_owned("spend", None, hourly(), payload, Some("ann".into()), None),
                )
                .await
            }
        };
        assert_eq!(
            post(Some(dm()), &["bank", "messaging.send"]).await,
            Err(crate::personal_access::ONLY_BANK.to_string())
        );
        assert_eq!(
            post(None, &["bank"]).await,
            Err(crate::personal_access::JOB_OFF_DESK.to_string())
        );
        assert_eq!(
            post(Some(desk_thread()), &["bank"]).await,
            Err(crate::personal_access::JOB_OFF_DESK.to_string()),
            "never a room"
        );
        assert_eq!(
            post(Some(dm()), &["bank", "linear.issue_get"]).await,
            Err(crate::personal_access::ONLY_BANK.to_string()),
            "not even a read of another service"
        );
        let id = post(Some(dm()), &["bank", "bank.balances"]).await.unwrap();

        let put = |tools: &[&str]| JobEdit {
            tools: Some(tools.iter().map(|t| t.to_string()).collect()),
            confirmed: true,
            ..JobEdit::default()
        };
        let refused = sched
            .update_job(&id, put(&["bank", "messaging.send"]), "ann")
            .await;
        assert!(matches!(
            refused,
            Err(EditRefused::Invalid(ref why)) if why == crate::personal_access::ONLY_BANK
        ));
        let kept = sched.get_job(&id).await.unwrap();
        assert!(matches!(
            &kept.payload,
            JobPayload::AgentTurn { tools: Some(t), .. } if t == &["bank", "bank.balances"]
        ));
        let off_bank = sched.update_job(&id, put(&["messaging.send"]), "ann").await;
        assert!(matches!(off_bank, Ok(Some(_))), "without the bank, as ever");

        let plain = post(None, &["linear"]).await;
        assert!(plain.is_ok());
        let banked = sched
            .update_job(&plain.unwrap(), put(&["bank"]), "ann")
            .await;
        assert!(matches!(
            banked,
            Err(EditRefused::Invalid(ref why)) if why == crate::personal_access::JOB_OFF_DESK
        ));
    }

    /// A job the hub registers from code, such as a workflow's schedule
    /// synced during someone's Desk turn, reports to no Desk conversation.
    #[tokio::test]
    async fn a_registered_job_reports_to_no_desk_turn_it_was_synced_in() {
        let sched = test_scheduler().await;
        let at = || Schedule::At {
            at: Utc::now() + chrono::Duration::hours(1),
        };
        let (upserted, ensured) = workforce_agent::runner::with_desk(Some(desk_thread()), async {
            (
                sched
                    .upsert_job("workflow-schedule:wf:0", None, at(), reminder_payload())
                    .await
                    .unwrap(),
                sched
                    .ensure_job("consolidation", None, at(), reminder_payload())
                    .await
                    .unwrap(),
            )
        })
        .await;
        for id in [upserted, ensured] {
            assert_eq!(sched.get_job(&id).await.unwrap().deliver_to, None);
        }
    }

    /// A job made in Desk that names a Slack channel for its result posts
    /// it there, as the person asked; one that names none answers in Desk.
    #[tokio::test]
    async fn a_desk_job_naming_a_slack_channel_posts_its_result_there() {
        let sched = test_scheduler().await;
        let slack = crate::serve::testing::SentToSlack::on(&sched.service()).await;
        let scope = desk_thread();
        let event = |channel_id: Option<&str>| JobPayload::SystemEvent {
            text: "the build is green".into(),
            channel_id: channel_id.map(str::to_string),
            thread_id: None,
            user_id: None,
        };
        let to_ops =
            add_job_on_desk(&sched, Some("user-A"), scope.clone(), event(Some("C_OPS"))).await;
        assert!(sched.run_job_now(&to_ops).await.unwrap().delivered);
        assert_eq!(
            slack
                .sent()
                .iter()
                .map(|(channel, _, text)| (channel.as_str(), text.as_str()))
                .collect::<Vec<_>>(),
            [("C_OPS", "the build is green")]
        );
        assert!(sched
            .service()
            .sessions
            .find(&scope.target.channel, "user-A")
            .unwrap()
            .is_none());

        let here = add_job_on_desk(&sched, Some("user-A"), scope.clone(), event(None)).await;
        assert!(sched.run_job_now(&here).await.unwrap().delivered);
        assert_eq!(slack.sent().len(), 1, "nothing more went to Slack");
        assert!(sched
            .service()
            .sessions
            .find(&scope.target.channel, "user-A")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn a_reminder_made_in_a_desk_thread_lands_there_with_desk_closed_and_no_slack() {
        let sched = test_scheduler().await;
        let slack = crate::serve::testing::SentToSlack::on(&sched.service()).await;
        let scope = desk_thread();
        let id = add_job_on_desk(&sched, Some("user-A"), scope.clone(), reminder_payload()).await;
        assert_eq!(
            sched.get_job(&id).await.unwrap().deliver_to,
            Some(DeliveryTarget::desk(scope.target.clone()))
        );

        let record = sched.run_job_now(&id).await.unwrap();

        assert!(record.delivered);
        let room = sched
            .service()
            .sessions
            .find(&scope.target.channel, "user-A")
            .unwrap()
            .expect("the room's conversation");
        let said = room.messages.last().unwrap();
        assert_eq!(said.content, "\u{1f514} Reminder: stretch");
        let mark = said.desk.clone().unwrap();
        assert_eq!(
            (mark.delivery, mark.thread),
            (
                Some(DeliveryKind::Reminder),
                Some(uuid::Uuid::from_u128(22))
            )
        );
        assert!(slack.sent().is_empty(), "nothing went to Slack");
    }

    /// A reminder set in a room that is deleted before it fires lands in the
    /// person's DM, naming the room; the room's conversation gains nothing.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_reminder_for_a_room_deleted_before_it_fires_lands_in_the_dm_naming_it() {
        let sched = test_scheduler().await;
        let service = sched.service();
        let scope = desk_thread();
        let mut head = service
            .sessions
            .get_or_create(&scope.target.channel, "user-A", service.agent_id.as_str())
            .unwrap();
        head.set_desk_origin(&scope.target);
        service.sessions.save(&head).unwrap();
        let id = add_job_on_desk(&sched, Some("user-A"), scope.clone(), reminder_payload()).await;
        crate::desk_surface::close(&service, "user-A", &scope.target.channel, &[])
            .await
            .unwrap();

        assert!(sched.run_job_now(&id).await.unwrap().delivered);
        let dm = service
            .sessions
            .find("desk", "user-A")
            .unwrap()
            .expect("the DM");
        let said = dm.messages.last().unwrap();
        assert_eq!(
            said.content,
            "(for #Planning, which was deleted) \u{1f514} Reminder: stretch"
        );
        assert_eq!(
            said.desk.as_ref().and_then(|mark| mark.delivery),
            Some(DeliveryKind::Reminder)
        );
        let room = service
            .sessions
            .find(&scope.target.channel, "user-A")
            .unwrap()
            .unwrap();
        assert_eq!(room.messages.len(), head.messages.len());
    }

    #[tokio::test]
    async fn a_desk_job_answers_in_its_conversation_and_one_with_nowhere_to_go_is_not_delivered() {
        let tmp = tempfile::tempdir().unwrap();
        let (sched, slack, _server) = delivering_scheduler(tmp.path(), |_| {}).await;
        let dm = || workforce_common::channels::desk::DeskScope {
            target: desk_thread().target.dm(),
            attended: true,
            relayed: false,
            relayed_by: None,
            owner: "person-1".into(),
        };
        let owned = add_job_on_desk(&sched, Some("owner"), dm(), turn_payload()).await;
        let record = sched.run_job_now(&owned).await.unwrap();
        assert!(record.success && record.delivered, "{record:?}");
        let conversation = sched
            .service()
            .sessions
            .find("desk", "owner")
            .unwrap()
            .expect("the DM");
        let said = conversation.messages.last().unwrap();
        assert_eq!(said.content, "done");
        assert_eq!(
            said.desk.as_ref().and_then(|mark| mark.delivery),
            Some(DeliveryKind::Job)
        );

        let ownerless = add_job_on_desk(&sched, None, dm(), turn_payload()).await;
        let record = sched.run_job_now(&ownerless).await.unwrap();
        assert!(
            !record.delivered,
            "a Desk job that could not be delivered is retried, not counted delivered"
        );
        assert!(slack.sent().is_empty());
    }

    /// A reminder that fires is kept in its person's History, named on its
    /// Desk message so Desk can mark it answered; one that reached them
    /// nowhere is taken back out.
    #[tokio::test]
    async fn a_reminder_that_fires_is_kept_in_its_persons_history() {
        use crate::notices::{Filter, Kind, MemoryNotices, NoticeStore};
        let sched = test_scheduler().await;
        let notices = Arc::new(MemoryNotices::default());
        sched.set_notices(notices.clone());
        let scope = desk_thread();
        let page = Filter {
            limit: 10,
            ..Filter::default()
        };

        let id = add_job_on_desk(&sched, Some("user-A"), scope.clone(), reminder_payload()).await;
        assert!(sched.run_job_now(&id).await.unwrap().delivered);
        let kept = notices.list("user-A", &page).await.unwrap();
        let [fired] = kept.as_slice() else {
            panic!("one kept: {kept:?}");
        };
        let said = sched
            .service()
            .sessions
            .find(&scope.target.channel, "user-A")
            .unwrap()
            .unwrap()
            .messages
            .last()
            .cloned()
            .unwrap();
        assert_eq!(
            (
                fired.kind,
                fired.title.as_str(),
                fired.agent_id.as_str(),
                fired.message_id.as_deref()
            ),
            (
                Kind::Reminder,
                "stretch",
                sched.service().agent_id.as_str(),
                Some(said.id.as_str())
            )
        );
        assert_eq!(
            said.desk.and_then(|mark| mark.alarm).and_then(|a| a.notice),
            Some(fired.id)
        );

        let nowhere = sched
            .add_job_owned(
                "nowhere",
                None,
                Schedule::At {
                    at: Utc::now() + chrono::Duration::seconds(30),
                },
                reminder_payload(),
                Some("user-A".into()),
                None,
            )
            .await
            .unwrap();
        assert!(!sched.run_job_now(&nowhere).await.unwrap().delivered);
        assert_eq!(
            notices.list("user-A", &page).await.unwrap().len(),
            1,
            "a reminder that reached no one is taken back out"
        );
    }

    /// A due reminder's firing keeps one row in History however often it is
    /// made before its run is counted; the next run, or one run early, has
    /// a row of its own.
    #[tokio::test]
    async fn a_firing_made_again_keeps_its_row_in_history() {
        let sched = test_scheduler().await;
        let id = sched
            .add_job_owned(
                "stretch",
                None,
                Schedule::At {
                    at: Utc::now() + chrono::Duration::seconds(30),
                },
                reminder_payload(),
                Some("user-A".into()),
                None,
            )
            .await
            .unwrap();
        let mut job = sched.get_job(&id).await.unwrap();
        let due = job.next_run.unwrap();
        let early = due - chrono::Duration::seconds(1);
        assert_ne!(firing_id(&job, early), firing_id(&job, early), "run early");
        assert_eq!(
            firing_id(&job, due),
            firing_id(&job, due + chrono::Duration::hours(1))
        );
        let first = firing_id(&job, due);
        job.run_count += 1;
        assert_ne!(firing_id(&job, due), first, "the next run");
    }

    /// A reminder that reached its person in Slack is kept in their
    /// History already seen: no Desk answers it, so it never waits there.
    #[tokio::test]
    async fn a_reminder_told_in_slack_is_kept_seen() {
        use crate::notices::{Filter, MemoryNotices, NoticeStore, State};
        let tmp = tempfile::tempdir().unwrap();
        let (sched, slack, _server) = delivering_scheduler(tmp.path(), |_| {}).await;
        let notices = Arc::new(MemoryNotices::default());
        sched.set_notices(notices.clone());
        let id = sched
            .add_job_owned(
                "in slack",
                None,
                Schedule::At {
                    at: Utc::now() + chrono::Duration::seconds(30),
                },
                JobPayload::Reminder {
                    text: "stretch".into(),
                    user_id: "U1".into(),
                },
                Some("user-A".into()),
                None,
            )
            .await
            .unwrap();
        assert!(sched.run_job_now(&id).await.unwrap().delivered);
        assert_eq!(slack.sent().len(), 1);
        let page = Filter {
            limit: 10,
            ..Filter::default()
        };
        let kept = notices.list("user-A", &page).await.unwrap();
        assert_eq!(
            kept.iter().map(|n| n.state).collect::<Vec<_>>(),
            [State::Seen]
        );
        assert_eq!(notices.unseen("user-A", None).await.unwrap(), 0);
    }

    /// A reminder's and a job's firing ring on Desk as each sets; what the
    /// scheduler tells the owner about a job never rings.
    #[tokio::test]
    async fn a_firing_rings_on_desk_as_its_job_sets_and_a_note_to_the_owner_does_not() {
        use workforce_core::alarm::{AlarmPosition, AlarmSound, DeskAlarm};
        let sched = test_scheduler().await;
        let scope = desk_thread();
        let id = add_job_on_desk(&sched, Some("user-A"), scope.clone(), reminder_payload()).await;
        let alarm = Alarm {
            position: Some(AlarmPosition::Center),
            sound: Some(AlarmSound::ToneThenVoice),
            repeat_minutes: Some(5),
            snoozes: Some(3),
            ..Alarm::default()
        };
        let edit = JobEdit {
            alarm: Some(alarm.clone()),
            ..JobEdit::default()
        };
        sched
            .update_job(&id, edit, "user-A")
            .await
            .unwrap()
            .unwrap();

        assert!(sched.run_job_now(&id).await.unwrap().delivered);
        let last_mark = || {
            sched
                .service()
                .sessions
                .find(&scope.target.channel, "user-A")
                .unwrap()
                .unwrap()
                .messages
                .last()
                .and_then(|m| m.desk.clone())
                .unwrap()
        };
        assert_eq!(
            last_mark().alarm,
            Some(DeskAlarm {
                name: "from desk".into(),
                alarm,
                notice: None,
            })
        );

        sched
            .tell_owner(&sched.get_job(&id).await.unwrap(), "stopped as a runaway")
            .await;
        let told = last_mark();
        assert_eq!((told.delivery, told.alarm), (Some(DeliveryKind::Job), None));

        let job = sched.get_job(&id).await.unwrap();
        assert!(turn_delivery(&job, "done", true).alarm.is_some());
        assert_eq!(
            turn_delivery(&job, "stopped: over budget", false).alarm,
            None
        );
    }

    #[tokio::test]
    async fn an_alarm_a_desk_could_not_ring_is_refused_and_the_job_kept_as_it_was() {
        let sched = test_scheduler().await;
        let id = add_job_on_desk(&sched, Some("user-A"), desk_thread(), reminder_payload()).await;
        let edit = JobEdit {
            alarm: Some(Alarm {
                repeat_minutes: Some(600),
                ..Alarm::default()
            }),
            ..JobEdit::default()
        };

        assert_eq!(edit.fields(), ["alarm"], "a shared store merges it alone");
        let refused = sched.update_job(&id, edit, "user-A").await.unwrap_err();

        assert!(refused.to_string().contains("repeat_minutes"), "{refused}");
        assert_eq!(sched.get_job(&id).await.unwrap().alarm, Alarm::default());
    }

    #[test]
    fn an_alarm_defaults_on_legacy_rows_and_round_trips() {
        let legacy = serde_json::json!({
            "id": "legacy-3",
            "name": "legacy",
            "schedule": { "kind": "every", "every_secs": 300 },
            "payload": { "kind": "reminder", "text": "stretch", "user_id": "user-A" },
            "enabled": true,
            "created_at": "2026-08-13T15:00:18Z",
            "last_run": null,
            "next_run": null,
            "run_count": 1
        });
        let mut job: ScheduledJob = serde_json::from_value(legacy).unwrap();
        assert_eq!(job.alarm, Alarm::default());

        job.alarm.snooze_minutes = Some(10);
        let stored = serde_json::to_value(&job).unwrap();
        assert_eq!(stored["alarm"], serde_json::json!({"snooze_minutes": 10}));
        let back: ScheduledJob = serde_json::from_value(stored).unwrap();
        assert_eq!(back.alarm, job.alarm);
    }

    /// The new field must not break pre-upgrade rows — `load_jobs` drops the
    /// whole persisted file on any parse failure — and must round-trip.
    #[test]
    fn deliver_to_defaults_on_legacy_rows_and_round_trips() {
        let legacy = serde_json::json!({
            "id": "legacy-2",
            "name": "legacy",
            "schedule": { "kind": "every", "every_secs": 300 },
            "payload": { "kind": "agent_turn", "message": "hi" },
            "enabled": true,
            "created_at": "2026-08-13T15:00:18Z",
            "last_run": null,
            "next_run": null,
            "run_count": 1
        });
        let job: ScheduledJob = serde_json::from_value(legacy).unwrap();
        assert!(job.deliver_to.is_none());

        let mut job = job;
        job.deliver_to = Some(DeliveryTarget::voice("voice-pe".to_string()));
        let back: ScheduledJob =
            serde_json::from_value(serde_json::to_value(&job).unwrap()).unwrap();
        assert_eq!(back.deliver_to, job.deliver_to);
    }

    #[tokio::test]
    async fn isolated_run_channel_matches_scheduler_task_id_shape() {
        let sched = test_scheduler().await;
        let job = job_fixture(None, None, agent_turn());
        let at = Utc::now();
        let channel = isolated_run_channel("scheduler", &job.id, at);
        assert_eq!(
            channel,
            format!("scheduler:{}:{}", job.id, at.timestamp_millis())
        );
        assert_ne!(
            channel,
            isolated_run_channel("scheduler", &job.id, at + chrono::Duration::milliseconds(1)),
            "a racing manual run gets its own session"
        );

        let budgeted = ScheduledJob {
            budget_usd: Some(1.0),
            ..job
        };
        sched
            .service()
            .telemetry_store
            .record_cost(&workforce_common::persistence::CostRecord {
                agent_id: "a".to_string(),
                model: "m".to_string(),
                cost_usd: 2.0,
                task_id: Some(channel),
                ..Default::default()
            })
            .unwrap();
        assert!(
            sched
                .cap_breach(&budgeted, &Utc::now())
                .is_some_and(|r| r.contains("budget")),
            "the run's spend is found by the job's task prefix"
        );
    }

    #[test]
    fn agent_turn_payload_without_tools_deserialises_legacy_row() {
        let legacy = serde_json::json!({
            "kind": "agent_turn",
            "message": "go",
            "agent_owns_delivery": false
        });
        let payload: JobPayload = serde_json::from_value(legacy).unwrap();
        assert!(matches!(payload, JobPayload::AgentTurn { tools: None, .. }));
        assert!(
            serde_json::to_value(&payload)
                .unwrap()
                .get("tools")
                .is_none(),
            "an unscoped job writes its row as before"
        );
    }

    #[test]
    fn agent_turn_tools_round_trip() {
        let scoped = JobPayload::AgentTurn {
            message: "triage".to_string(),
            channel: None,
            channel_id: None,
            thread_id: None,
            model: None,
            user_id: None,
            max_rounds: None,
            agent_owns_delivery: false,
            tools: Some(vec!["github".to_string(), "messaging.send".to_string()]),
        };
        let back: JobPayload =
            serde_json::from_value(serde_json::to_value(&scoped).unwrap()).unwrap();
        assert!(matches!(
            back,
            JobPayload::AgentTurn { tools: Some(ref t), .. } if t == &["github", "messaging.send"]
        ));
    }

    // ── reminders made and edited in Desk (DW-878) ──────────────────────

    fn desk_reminder(title: &str, starts: &str, repeat: serde_json::Value) -> Reminder {
        serde_json::from_value(serde_json::json!({
            "title": title,
            "note": "A note.",
            "starts": starts,
            "timezone": "Europe/London",
            "early_minutes": 5,
            "repeat": repeat,
            "alarm": {"position": "center", "snoozes": 1},
        }))
        .unwrap()
    }

    /// A time a year from now, on the person's clock.
    fn next_year(time: &str) -> String {
        use chrono::Datelike as _;
        format!("{}-06-01T{time}:00", Utc::now().year() + 1)
    }

    /// A reminder made in Desk is the person's, rings in their Desk DM with
    /// the agent as its alarm says, and first goes off its lead before it
    /// is due; one that would go off in the past is refused.
    #[tokio::test]
    async fn a_desk_reminder_is_the_persons_rings_in_their_dm_and_goes_off_early() {
        let sched = test_scheduler().await;
        let starts = next_year("09:00");
        let job = sched
            .add_reminder(
                "ann",
                desk_reminder("Render", &starts, serde_json::json!({"kind": "once"})),
            )
            .await
            .unwrap();
        assert!(job.is_reminder && job.enabled);
        assert_eq!(job.owner(), Some("ann"));
        assert_eq!(job.effective_visibility(), VISIBILITY_PRIVATE);
        let dm = desk_target(&job).expect("rings in Desk");
        assert_eq!(dm.place, DeskPlace::Dm { thread: None });
        assert!(
            matches!(&job.payload, JobPayload::Reminder { text, user_id } if text == "Render\nA note." && user_id == "ann")
        );
        assert_eq!(job.alarm.snoozes, Some(1));
        // June in London is UTC+1: due 09:00 local, off five minutes early.
        let due: chrono::NaiveDateTime = starts.parse().unwrap();
        let expected = (due - chrono::Duration::minutes(5) - chrono::Duration::hours(1)).and_utc();
        assert_eq!(job.next_run, Some(expected));
        assert!(job.reminder.is_some());

        let past = desk_reminder(
            "Gone",
            "2020-01-01T09:00:00",
            serde_json::json!({"kind": "once"}),
        );
        assert_eq!(sched.add_reminder("ann", past).await.unwrap_err(), PASSED);
    }

    /// An edit sets the reminder whole: what it says, when and how it
    /// repeats, and how it rings, from now; it is never another's.
    #[tokio::test]
    async fn a_desk_reminder_is_edited_whole() {
        let sched = test_scheduler().await;
        let job = sched
            .add_reminder(
                "ann",
                desk_reminder(
                    "Render",
                    &next_year("09:00"),
                    serde_json::json!({"kind": "once"}),
                ),
            )
            .await
            .unwrap();
        let mut daily = desk_reminder(
            "Stand-up",
            &next_year("10:00"),
            serde_json::json!({"kind": "weekdays"}),
        );
        daily.note = String::new();
        daily.alarm = None;
        let edited = sched
            .edit_reminder(&job.id, daily, "ann")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edited.name, "Stand-up");
        assert!(
            matches!(&edited.payload, JobPayload::Reminder { text, user_id } if text == "Stand-up" && user_id == "ann")
        );
        assert!(
            matches!(&edited.schedule, Schedule::Cron { expr, .. } if expr == "55 9 * * 1,2,3,4,5")
        );
        assert_eq!(edited.alarm, Alarm::default());
        assert!(edited.next_run.is_some());
        assert_eq!(sched.get_job(&job.id).await.unwrap().name, "Stand-up");
        // A job that is not a reminder is not edited as one.
        let other = sched
            .add_job_owned(
                "nightly",
                None,
                Schedule::Cron {
                    expr: "0 2 * * *".into(),
                    tz: None,
                },
                agent_turn(),
                Some("ann".into()),
                None,
            )
            .await
            .unwrap();
        let again = desk_reminder(
            "x",
            &next_year("10:00"),
            serde_json::json!({"kind": "daily"}),
        );
        assert!(sched
            .edit_reminder(&other, again, "ann")
            .await
            .unwrap()
            .is_none());
    }

    /// A reminder that follows a job waits with no time of its own, goes
    /// off once the job's run ends, whichever scheduler ran it, and keeps
    /// following it after.
    #[tokio::test]
    async fn a_reminder_that_follows_a_job_goes_off_when_its_run_ends() {
        let sched = test_scheduler().await;
        let elsewhere = test_scheduler().await;
        let watched = elsewhere
            .add_job_owned(
                "nightly",
                None,
                Schedule::Cron {
                    expr: "0 2 * * *".into(),
                    tz: None,
                },
                agent_turn(),
                Some("ann".into()),
                None,
            )
            .await
            .unwrap();
        let follower = sched
            .add_reminder(
                "ann",
                desk_reminder(
                    "Check it",
                    &next_year("09:00"),
                    serde_json::json!({"kind": "after_job", "job": watched}),
                ),
            )
            .await
            .unwrap();
        assert_eq!(follower.follows(), Some(watched.as_str()));
        assert!(!follower.one_shot());
        assert_eq!(follower.next_run, None);

        // Another job ending sets nothing off.
        announce_finished(&ScheduledJob {
            id: "someone-else".into(),
            ..elsewhere.get_job(&watched).await.unwrap()
        });
        sched.take_finished().await;
        assert_eq!(sched.get_job(&follower.id).await.unwrap().next_run, None);

        let before = Utc::now();
        announce_finished(&elsewhere.get_job(&watched).await.unwrap());
        sched.take_finished().await;
        let armed = sched.get_job(&follower.id).await.unwrap();
        assert!(
            armed.enabled
                && armed
                    .next_run
                    .is_some_and(|t| t >= before && t <= Utc::now())
        );

        // A reminder going off sets off nothing that follows it.
        announce_finished(&armed);
        let heard = sched.finished.lock().unwrap().try_recv();
        assert!(!matches!(heard, Ok(id) if id == armed.id));
    }

    /// A reminder made in Desk goes off into the person's Desk DM with the
    /// agent, not Slack, and is then done.
    #[tokio::test]
    async fn a_desk_reminder_goes_off_into_the_persons_dm() {
        let sched = test_scheduler().await;
        sched.set_ready();
        let slack = crate::serve::testing::SentToSlack::on(&sched.service()).await;
        let job = sched
            .add_reminder(
                "user-A",
                desk_reminder(
                    "Render",
                    &next_year("09:00"),
                    serde_json::json!({"kind": "once"}),
                ),
            )
            .await
            .unwrap();
        sched.jobs.write().await[0].next_run = Some(Utc::now() - chrono::Duration::seconds(1));

        sched.tick().await;

        let dm = sched
            .service()
            .sessions
            .find(DESK_CHANNEL, "user-A")
            .unwrap()
            .expect("the person's DM with the agent");
        let said = dm.messages.last().unwrap();
        assert_eq!(said.content, "\u{1f514} Reminder: Render\nA note.");
        assert_eq!(
            said.desk.clone().unwrap().delivery,
            Some(DeliveryKind::Reminder)
        );
        assert!(slack.sent().is_empty(), "nothing went to Slack");
        let done = sched.get_job(&job.id).await.unwrap();
        assert!(!done.enabled && done.run_count == 1);
    }

    /// A reminder that follows a job goes off into the person's DM each time
    /// the job's run ends on another agent's scheduler, and keeps waiting
    /// between them.
    #[tokio::test]
    async fn a_follower_goes_off_each_time_the_job_it_follows_ends() {
        let sched = test_scheduler().await;
        let elsewhere = test_scheduler().await;
        sched.set_ready();
        elsewhere.set_ready();
        let watched = elsewhere
            .add_job(
                "sweep",
                Schedule::Cron {
                    expr: "0 3 * * *".to_string(),
                    tz: None,
                },
                JobPayload::MonitorSweep,
            )
            .await
            .unwrap();
        let follower = sched
            .add_reminder(
                "user-A",
                desk_reminder(
                    "Check it",
                    &next_year("09:00"),
                    serde_json::json!({"kind": "after_job", "job": watched}),
                ),
            )
            .await
            .unwrap();

        for runs in 1..=2u64 {
            sched.tick().await;
            assert_eq!(
                sched.get_job(&follower.id).await.unwrap().run_count,
                runs - 1,
                "waits for the job"
            );
            elsewhere.jobs.write().await[0].next_run =
                Some(Utc::now() - chrono::Duration::seconds(1));
            elsewhere.tick().await;
            sched.tick().await;
            let after = sched.get_job(&follower.id).await.unwrap();
            assert_eq!(after.run_count, runs, "went off as the job ended");
            assert!(
                after.enabled && after.next_run.is_none(),
                "still following, with no time of its own"
            );
        }
        let dm = sched
            .service()
            .sessions
            .find(DESK_CHANNEL, "user-A")
            .unwrap()
            .unwrap();
        assert_eq!(
            dm.messages
                .iter()
                .filter(|m| m.content.starts_with("\u{1f514} Reminder: Check it"))
                .count(),
            2
        );
    }
}
