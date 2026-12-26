//! `notify`: pop up a notification for the person the agent works for, now.
//! The sibling of `reminder`, which waits for a time: it reaches only the
//! person whose turn it is, never anyone else, and the person's own mute,
//! quiet hours and hourly limits hold it. With `when` it promises to tell
//! them once something happens, and the hub keeps that promise
//! ([`crate::notices::promises`]).

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use eyre::Result;
use serde::Deserialize;
use uuid::Uuid;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_core::alarm::Alarm;
use workforce_core::desk::{Importance, NoticeOpen};

use crate::hosts::SchedulerHost;
use crate::notices::promises::{
    self, Condition, Ending, Made, NewPromise, Promise, DEFAULT_HOURS, HOURS, MAX_PRS, MAX_WAITING,
};
use crate::notices::send::{send, Reach, Sending, Sent};
use crate::notices::{changed, Filter, Held, Kind, Notice, NoticeStore, BODY_MAX, TITLE_MAX};
use crate::scheduler::{JobPayload, Schedule, Scheduler};

/// How many of its notifications `list` shows the agent.
const LISTED: usize = 20;

/// How many of its promises `promises` shows the agent.
const PROMISED: usize = 50;

/// The most rounds one look of a `check` promise's job takes: it reads one
/// thing and answers. A look that runs out of them ends unanswered, and the
/// next looks again; a job switched off or gone fails its promise, told.
const CHECK_ROUNDS: u32 = 8;

const DESCRIPTION: &str = "Pop up a notification for the person you are working for, right now, \
     like a reminder but immediate. Use it when they asked you to tell them something, or for \
     something they would want to know the moment it happens. It reaches only them. It is not \
     for chat: your answers go in the conversation. To tell them later use `reminder`. Whenever \
     they say \"tell me when…\" or \"notify me when…\", use action \"when\" with what to wait \
     for, never a note to remember it: the hub keeps the promise, checks it as them, and pops \
     it up as soon as it is true (or tells them why it can't be). Say what to wait for as prs, \
     ci, ticket or job whenever one fits: the hub reads those itself, while a check asks a model \
     every time it looks. \"promises\" lists what you \
     wait on for them; \"cancel\" with promise_id calls one off. Not the monitor's `notify` \
     action, which posts what a monitor saw.";

/// The prompt of the job that checks a `check` promise, made at `p`.
fn check_prompt(p: &Promise, prompt: &str) -> String {
    format!(
        "{prompt}\n\nYou check this for a promise to the person: \"{title}\". Check it now with \
         your tools, in a few steps: read what says it, no more. If it isn't true yet, answer \
         only `waiting` and stop. When it is true, call notify with title \"{title}\", what you \
         found as body, and key \"{key}\": the hub tells them and stops this check.",
        title = p.title,
        key = promises::key(p.id),
    )
}

pub struct NotifyTool {
    scheduler: Arc<Scheduler>,
    store: Arc<dyn NoticeStore>,
}

impl NotifyTool {
    pub fn new(scheduler: Arc<Scheduler>, store: Arc<dyn NoticeStore>) -> Self {
        Self { scheduler, store }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Act {
    Send,
    List,
    When,
    Promises,
    Cancel,
}

#[derive(Debug, Deserialize)]
struct NotifyInput {
    #[serde(default = "send_act")]
    action: Act,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    open: Option<NoticeOpen>,
    #[serde(default)]
    importance: Importance,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    when: Option<Condition>,
    #[serde(default)]
    hours: Option<i64>,
    #[serde(default)]
    promise_id: Option<Uuid>,
}

const fn send_act() -> Act {
    Act::Send
}

/// Why `input` can't be sent, if it can't.
fn refused(input: &NotifyInput) -> Option<String> {
    let title = input.title.trim();
    if title.is_empty() {
        Some("Missing 'title': what should the notification say?".into())
    } else if title.chars().count() > TITLE_MAX {
        Some(format!("'title' is at most {TITLE_MAX} characters"))
    } else if input.body.trim().chars().count() > BODY_MAX {
        Some(format!("'body' is at most {BODY_MAX} characters"))
    } else {
        input
            .open
            .as_ref()
            .and_then(NoticeOpen::refused)
            .map(str::to_string)
    }
}

/// What the agent is told became of a notification: a status and a plain
/// sentence of what to do next.
fn told(sent: &Sent) -> serde_json::Value {
    let (status, id, said) = match sent {
        Sent::Delivered(id, reached) if reached.desk => {
            ("delivered", id, "Sent: it popped up for them now.")
        }
        Sent::Delivered(id, _) => (
            "delivered",
            id,
            "Sent: they have no Desk conversation with you here, so it reached them another way \
             (Slack or their voice device).",
        ),
        Sent::Held(id, Held::Quiet) => (
            "held",
            id,
            "It's their quiet hours: it waits silently in their notification history. You may \
             tell them you've left it for them.",
        ),
        Sent::Held(id, Held::Muted) => (
            "muted",
            id,
            "They have muted your notifications: nothing popped up. Say it in the conversation \
             instead.",
        ),
        Sent::Held(id, Held::Limited) => (
            "limited",
            id,
            "You are over your hourly limit of notifications: nothing popped up. Stop notifying, \
             and say it once in the conversation instead.",
        ),
        Sent::Duplicate(id) => (
            "duplicate",
            id,
            "You sent this already (same key): nothing more to do.",
        ),
    };
    serde_json::json!({ "status": status, "id": id, "message": said })
}

/// What the agent is told when it has as many promises waiting as it may.
fn full() -> String {
    format!(
        "You have {MAX_WAITING} promises waiting for them, the most at once: cancel one first \
         (action promises lists them)."
    )
}

/// What the agent is told when a promise would put it over its hourly limit.
const LIMITED: &str = "No promise was made: you are over your hourly limit of notifications, \
     and a promise counts as one. Tell them now that you can't promise it, and that they can ask \
     again later or raise your limit in their Notifications settings.";

/// What the agent is told of the promise it made: it waits.
fn waiting(p: &Promise, made: bool) -> serde_json::Value {
    let said = match made {
        true => format!(
            "Promised: I'll tell them when {} is true, until {}. Nothing more to do or remember.",
            p.condition.what(),
            p.expires_at.to_rfc3339()
        ),
        false => format!(
            "You promised this already, as \"{}\": it still waits for {}. Nothing more to do.",
            p.title,
            p.condition.what()
        ),
    };
    serde_json::json!({ "status": "waiting", "promise_id": p.id, "message": said })
}

/// A notification as `list` shows it to the agent that sent it.
fn listed(notice: &Notice) -> serde_json::Value {
    serde_json::json!({
        "id": notice.id,
        "title": notice.title,
        "importance": notice.importance,
        "state": notice.state,
        "held": notice.held,
        "sent_at": notice.created_at.to_rfc3339(),
    })
}

#[async_trait]
impl Tool for NotifyTool {
    fn name(&self) -> &str {
        "notify"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn input_schema(&self) -> serde_json::Value {
        let repo = serde_json::json!({ "type": "string", "description": "owner/name" });
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["send", "list", "when", "promises", "cancel"],
                    "description": "send (default) pops it up now; list shows what you sent them lately; when pops it up once what `when` says is true; promises lists what you wait on for them; cancel calls off promise_id"
                },
                "title": {
                    "type": "string",
                    "maxLength": TITLE_MAX,
                    "description": "What it says, plain text (for send and when)"
                },
                "body": {
                    "type": "string",
                    "maxLength": BODY_MAX,
                    "description": "More detail, plain text, optional"
                },
                "open": {
                    "type": "object",
                    "description": "Where Open goes; this conversation when unsaid. One of: {\"url\": \"https://…\"}, {\"session\": \"<Desk session id>\"}, {\"room\": \"<Desk room id>\"}",
                    "properties": {
                        "url": { "type": "string" },
                        "session": { "type": "string" },
                        "room": { "type": "string" }
                    }
                },
                "importance": {
                    "type": "string",
                    "enum": ["normal", "important"],
                    "description": "important looks it, has a tighter hourly limit, and may pass their quiet hours"
                },
                "key": {
                    "type": "string",
                    "description": "The same key within 24 hours notifies once: use it when you might send this twice"
                },
                "when": {
                    "type": "object",
                    "description": "For when: exactly one of these, what to wait for",
                    "properties": {
                        "prs": {
                            "type": "object",
                            "description": "Every one of these pull requests merged",
                            "properties": {
                                "repo": repo,
                                "numbers": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "minItems": 1, "maxItems": MAX_PRS }
                            },
                            "required": ["repo", "numbers"]
                        },
                        "ci": {
                            "type": "object",
                            "description": "A CI run (run_id), or the next CI on a branch, finished: green or red, said",
                            "properties": {
                                "repo": repo,
                                "run_id": { "type": "integer" },
                                "branch": { "type": "string" }
                            },
                            "required": ["repo"]
                        },
                        "ticket": {
                            "type": "object",
                            "description": "A ticket in a state (its name, as the tracker says it)",
                            "properties": {
                                "tracker": { "type": "string", "enum": ["linear", "jira"] },
                                "id": { "type": "string", "description": "DW-932" },
                                "state": { "type": "string", "description": "Done" }
                            },
                            "required": ["tracker", "id", "state"]
                        },
                        "job": {
                            "type": "object",
                            "description": "A scheduler job's next run finished",
                            "properties": { "job_id": { "type": "string" } },
                            "required": ["job_id"]
                        },
                        "check": {
                            "type": "object",
                            "description": "Only what none of prs, ci, ticket or job can say: a model is asked every every_minutes whether prompt is true, and calls notify with the key given when it is",
                            "properties": {
                                "prompt": { "type": "string" },
                                "every_minutes": { "type": "integer", "minimum": promises::EVERY_MINUTES.start(), "maximum": promises::EVERY_MINUTES.end() }
                            },
                            "required": ["prompt"]
                        }
                    }
                },
                "hours": {
                    "type": "integer",
                    "minimum": HOURS.start(),
                    "maximum": HOURS.end(),
                    "description": "For when: how long to wait, 72 by default"
                },
                "promise_id": {
                    "type": "string",
                    "description": "For cancel: the promise to call off"
                }
            }
        })
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolResult> {
        let start = Instant::now();
        let ms = || start.elapsed().as_millis() as u64;
        let input: NotifyInput = match serde_json::from_value(input) {
            Ok(input) => input,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("Invalid notify input: {e}"),
                    ms(),
                ))
            }
        };
        let Some(owner) = crate::user_config::current_identity_id() else {
            return Ok(ToolResult::failure(
                "Nobody to notify: notify only works in a conversation with the person, or a \
                 job they set up.",
                ms(),
            ));
        };
        let answered = match input.action {
            Act::List => self.list(&owner).await?,
            Act::Send => self.send(&owner, input).await?,
            Act::When => self.when(&owner, input).await?,
            Act::Promises => self.promises(&owner).await?,
            Act::Cancel => self.cancel(&owner, input.promise_id).await?,
        };
        Ok(match answered {
            Ok(output) => ToolResult::success(output, ms()),
            Err(refusal) => ToolResult::failure(refusal, ms()),
        })
    }
}

/// What an action answers the agent: its output, or why it was refused.
type Answer = Result<serde_json::Value, String>;

impl NotifyTool {
    fn agent_id(&self) -> String {
        self.scheduler.service().agent_id.as_str().to_string()
    }

    async fn list(&self, owner: &str) -> Result<Answer> {
        let sent = self
            .store
            .list(
                owner,
                &Filter {
                    agent: Some(self.agent_id()),
                    kind: Some(Kind::Notification),
                    removed: true,
                    limit: LISTED,
                    ..Filter::default()
                },
            )
            .await?;
        Ok(Ok(
            serde_json::json!({ "notifications": sent.iter().map(listed).collect::<Vec<_>>() }),
        ))
    }

    async fn send(&self, owner: &str, input: NotifyInput) -> Result<Answer> {
        if let Some(refusal) = refused(&input) {
            return Ok(Err(refusal));
        }
        if let Some(id) = input.key.as_deref().and_then(promises::keyed) {
            return self.keep(owner, id, input.body).await;
        }
        let service = self.scheduler.service();
        let sent = send(
            self.store.as_ref(),
            Reach {
                service: &service,
                voice: self.scheduler.voice_announcer().map(Arc::as_ref),
            },
            owner,
            Sending {
                title: input.title,
                body: input.body,
                open: input.open,
                importance: input.importance,
                key: input.key,
                exempt: false,
                item: None,
            },
            Utc::now(),
        )
        .await;
        Ok(sent
            .map(|sent| told(&sent))
            .map_err(|e| format!("{e:#}. Sending it again with the same key is safe.")))
    }

    /// Tells `owner` that their promise `id`, which a `check` job found
    /// true, came true, with what it found (`found`).
    async fn keep(&self, owner: &str, id: Uuid, found: String) -> Result<Answer> {
        let agent = self.agent_id();
        let Some(p) = self
            .store
            .promise(owner, id)
            .await?
            .filter(|p| p.agent_id == agent)
        else {
            return Ok(Err(
                "No promise of yours to them has that key: send it without it.".into(),
            ));
        };
        if !p.waiting() {
            return Ok(Err(format!(
                "That promise has ended already ({}): don't notify for it.",
                p.state.as_str()
            )));
        }
        let service = self.scheduler.service();
        let found = Some(found.trim().to_string()).filter(|f| !f.is_empty());
        let finished = promises::finish(
            self.store.as_ref(),
            Reach {
                service: &service,
                voice: self.scheduler.voice_announcer().map(Arc::as_ref),
            },
            Some(self.scheduler.as_ref() as &dyn SchedulerHost),
            &p,
            Ending::Told(found),
            Utc::now(),
        )
        .await;
        Ok(match finished {
            Ok(finished) => Ok({
                let mut out = finished.sent.as_ref().map(told).unwrap_or_default();
                out["promise_id"] = serde_json::json!(p.id);
                out
            }),
            Err(e) => Err(format!(
                "{e:#}. The promise still waits: calling notify with the same key again is safe."
            )),
        })
    }

    async fn when(&self, owner: &str, input: NotifyInput) -> Result<Answer> {
        if let Some(why) = workforce_agent::talk::lasting_refusal() {
            return Ok(Err(why.into()));
        }
        if let Some(refusal) = refused(&input) {
            return Ok(Err(refusal));
        }
        let hours = input.hours.unwrap_or(DEFAULT_HOURS);
        if !HOURS.contains(&hours) {
            return Ok(Err(format!(
                "'hours' is {} to {}.",
                HOURS.start(),
                HOURS.end()
            )));
        }
        let Some(when) = input.when else {
            return Ok(Err(
                "Say what to wait for in 'when': one of prs, ci, ticket, job or check.".into(),
            ));
        };
        let condition = match when.normalised() {
            Ok(Condition::Job { job_id, .. }) => match self
                .scheduler
                .current_jobs()
                .await
                .into_iter()
                .find(|j| j.id == job_id)
            {
                Some(job) if crate::scheduler::schedule_visible_to(&job, Some(owner), false) => {
                    Condition::Job {
                        job_id,
                        runs: job.run_count,
                    }
                }
                _ => return Ok(Err(format!("They have no job {job_id} here."))),
            },
            Ok(condition) => condition,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let at = Utc::now();
        let new = NewPromise {
            owner: owner.to_string(),
            agent_id: self.agent_id(),
            title: input.title.trim().to_string(),
            body: input.body.trim().to_string(),
            open: input.open,
            importance: input.importance,
            condition,
            target: workforce_agent::runner::current_desk()
                .filter(|scope| scope.owner == owner)
                .map(|scope| scope.target),
            at,
            expires_at: at + TimeDelta::hours(hours),
        };
        let limits = self.store.prefs(owner, &new.agent_id).await?.limits();
        let p = match self.store.make(&new, MAX_WAITING, limits).await? {
            Made::Exists(p) => return Ok(Ok(waiting(&p, false))),
            Made::Full => return Ok(Err(full())),
            Made::Limited => return Ok(Err(LIMITED.into())),
            Made::New(p) => p,
        };
        if let Condition::Check {
            prompt,
            every_minutes,
        } = &p.condition
        {
            if let Err(why) = self.check(&p, prompt, *every_minutes).await {
                self.store
                    .cancel_promise(owner, None, p.id, "its check couldn't be set up", at)
                    .await?;
                return Ok(Err(format!("The check couldn't be set up: {why}")));
            }
        }
        changed(owner).await;
        Ok(Ok(waiting(&p, true)))
    }

    /// Makes the job that checks `p` every `every` minutes until it
    /// expires, on the agent's light model within [`CHECK_ROUNDS`], and
    /// notes it on `p`.
    async fn check(&self, p: &Promise, prompt: &str, every: u32) -> Result<(), String> {
        let model = crate::turn_loop::light_model(&self.scheduler.service());
        let job_id = self
            .scheduler
            .add_alarmed_job(
                &format!("Promise: {}", workforce_desk::crew::one_line(&p.title, 80)),
                Some("Checks a promise made with notify; it stops when the promise ends."),
                Schedule::Every {
                    every_secs: u64::from(every) * 60,
                    anchor: None,
                },
                JobPayload::AgentTurn {
                    message: check_prompt(p, prompt),
                    channel: None,
                    channel_id: None,
                    thread_id: None,
                    model,
                    user_id: Some(p.owner.clone()),
                    max_rounds: Some(CHECK_ROUNDS),
                    agent_owns_delivery: true,
                    tools: None,
                },
                Alarm {
                    ring: Some(false),
                    ..Alarm::default()
                },
            )
            .await?;
        let runs = (p.expires_at - p.created_at).num_minutes() / i64::from(every) + 1;
        self.scheduler
            .tighten_job_caps(&job_id, u64::try_from(runs).ok(), None, Some(p.expires_at))
            .await;
        if let Err(e) = self.store.checked_by(p.id, &job_id).await {
            self.scheduler.remove_job(&job_id).await;
            return Err(format!("{e:#}"));
        }
        Ok(())
    }

    async fn promises(&self, owner: &str) -> Result<Answer> {
        let kept = self
            .store
            .promises(owner, Some(&self.agent_id()), PROMISED)
            .await?;
        Ok(Ok(serde_json::json!({
            "promises": kept.iter().map(Promise::listed).collect::<Vec<_>>()
        })))
    }

    async fn cancel(&self, owner: &str, id: Option<Uuid>) -> Result<Answer> {
        let Some(id) = id else {
            return Ok(Err("Say which promise: its promise_id.".into()));
        };
        let agent = self.agent_id();
        Ok(
            match self
                .store
                .cancel_promise(
                    owner,
                    Some(&agent),
                    id,
                    "called off by the agent",
                    Utc::now(),
                )
                .await?
            {
                Some(p) => {
                    promises::settled(&p, Some(self.scheduler.as_ref() as &dyn SchedulerHost))
                        .await;
                    Ok(serde_json::json!({
                        "status": "cancelled",
                        "promise_id": p.id,
                        "message": "Called off: they won't be told.",
                    }))
                }
                None => Err(
                    "That isn't one of your waiting promises to them; action promises lists them."
                        .into(),
                ),
            },
        )
    }
}

#[cfg(test)]
#[path = "notify_tool_tests.rs"]
mod tests;
