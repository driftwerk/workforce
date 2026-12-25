//! `crew.watch`, `crew.watches`: the waits a boss starts itself, as an
//! orchestrator starts a background watcher (designs/boss-as-claude-code.md
//! §3.3). A pull request until its checks are done (or it merges or
//! closes), a CI run until it completes, or a time: Workforce polls each,
//! as the person who owns it, and its end is a notice in the boss's own
//! conversation (`super::orchestrator`), told once, across restarts.
//!
//! - **The person's GitHub, read only.** The reads are `crew.github_*`'s
//!   ([`super::github::read`]), with the person's own key: nothing is
//!   written. Not connected, the watch ends at once saying so.
//! - **Bounded.** At most [`MAX_OPEN`] open for one boss and person, each
//!   for at most [`MAX_HOURS`] (24 by default), polled every
//!   [`EVERY_MINUTES`] crew minutes ([`MERGE_MINUTES`] for one waiting on a
//!   merge), backing off after a failed read; GitHub refusing it for its
//!   rate limit isn't a failed read. A watch on a plan ends with its plan.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::oversight::Runtime;
use workforce_desk::boss_watch::{
    NewWatch, Opened, Watch, WatchKind, DEFAULT_HOURS, MAX_HOURS, MAX_OPEN,
};
use workforce_desk::model::SessionView;
use workforce_skills::adapters::github::allowance::reading;

use super::orchestrator::Notice;
use super::tools::Bound;
use super::watcher::{own, reported};
use super::CrewHub;
use crate::boss::watch::MAX_FAILED_READS;

pub(super) use crate::boss::watch::{WATCH, WATCHES, WATCHES_DESCRIPTION};

/// After a failed read, how many crew minutes until the next.
const BACKOFF_MINUTES: u32 = 5;
/// How many crew minutes between reads of a watch.
const EVERY_MINUTES: u32 = 2;
/// How many crew minutes between reads of a pull request watched until it
/// merges.
const MERGE_MINUTES: u32 = 5;

/// How many crew minutes after its last read `w` is read again.
fn every_minutes(w: &Watch) -> u32 {
    match (w.failures > 0, w.kind, w.until_merged) {
        (true, _, _) => BACKOFF_MINUTES,
        (false, WatchKind::Pr, true) => MERGE_MINUTES,
        _ => EVERY_MINUTES,
    }
}

/// How long a watch whose end was told is kept, in days.
const KEPT_TOLD_DAYS: i64 = 7;

pub(super) const WATCH_DESCRIPTION: &str = "Start a background wait that wakes you when it \
    ends, as you'd run `gh run watch` in the background: a pull request (repo, number) until \
    its checks are done, or with until_merged until it merges or closes; a CI run (repo, \
    run_id) until it completes; or a time (minutes from now). Desk polls it on GitHub as the \
    person and tells you, in this conversation, how it ended, with your note. Use it whenever \
    work waits on CI, a review or a time, instead of waiting to be told. hours is how long it \
    may wait (24 by default, at most 72).";

pub(super) fn schema(name: &str) -> Value {
    match name {
        WATCH => json!({ "type": "object", "properties": {
            "repo": { "type": "string", "description": "owner/name, for a pull request or a run" },
            "number": { "type": "integer", "description": "A pull request's number" },
            "until_merged": { "type": "boolean", "description": "Wait until the pull request merges or closes, not only until its checks are done" },
            "run_id": { "type": "integer", "description": "A workflow run's id" },
            "minutes": { "type": "integer", "description": "A time: this many minutes from now" },
            "note": { "type": "string", "description": "Why you wait and what you'll do when it ends: told back to you then" },
            "session_id": { "type": "string", "description": "The session the wait is for, if one" },
            "plan_id": { "type": "string", "description": "The plan the wait is for, if one: it ends with the plan" },
            "hours": { "type": "integer", "description": "How long it may wait: 24 by default, at most 72" }
        }, "required": ["note"] }),
        _ => crate::boss::watch::schema(name),
    }
}

/// What a watch asked for waits on.
#[derive(Debug, PartialEq)]
struct Asked {
    kind: WatchKind,
    repo: Option<String>,
    number: Option<i64>,
    run_id: Option<i64>,
    minutes: Option<i64>,
}

/// What a watch asked for waits on, read from the tool's input.
fn asked(input: &Value) -> Result<Asked, String> {
    let on = |kind, repo, number, run_id, minutes| Asked {
        kind,
        repo,
        number,
        run_id,
        minutes,
    };
    let int = |k: &str| input[k].as_i64().filter(|n| *n > 0);
    let repo = input["repo"]
        .as_str()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    let repo = match repo {
        Some(r) => {
            // As GitHub names it, or nothing is read.
            let ok = r.split_once('/').is_some_and(|(o, n)| {
                [o, n].iter().all(|p| {
                    !p.is_empty()
                        && *p != "."
                        && *p != ".."
                        && p.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                })
            });
            if !ok {
                return Err("Say the repository as owner/name (driftwerk/workforce).".into());
            }
            Some(r.to_string())
        }
        None => None,
    };
    match (int("number"), int("run_id"), int("minutes")) {
        (Some(n), None, None) => match repo {
            Some(r) => Ok(on(WatchKind::Pr, Some(r), Some(n), None, None)),
            None => Err("Say the pull request's repository (repo, owner/name).".into()),
        },
        (None, Some(run), None) => match repo {
            Some(r) => Ok(on(WatchKind::Run, Some(r), None, Some(run), None)),
            None => Err("Say the run's repository (repo, owner/name).".into()),
        },
        (None, None, Some(m)) => Ok(on(WatchKind::Time, None, None, None, Some(m))),
        _ => Err("Say one thing to wait on: a pull request (repo, number), a CI run (repo, run_id) or a time (minutes).".into()),
    }
}

/// A watch said for the boss.
fn said(w: &Watch, tz: chrono_tz::Tz) -> Value {
    json!({
        "watch_id": w.id,
        "waits_on": w.what(),
        "since": w.created_at.with_timezone(&tz).format("%H:%M").to_string(),
        "until": w.expires_at.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
        "note": w.note,
    })
}

impl CrewHub {
    /// `crew.watch` and `crew.watches`, for the boss `b`.
    pub(super) async fn watch_tool(
        &self,
        name: &str,
        b: &Bound,
        input: &Value,
    ) -> Result<Value, String> {
        let boss = b.service.agent_id.as_str();
        if b.oversight.runtime == Runtime::Conversation {
            let store = self
                .state
                .boss
                .as_ref()
                .map(|b| &*b.store)
                .ok_or("Your watches can't be kept on this hub just now.")?;
            let session = match name == WATCH {
                true => self.watched_session(b, input)?,
                false => None,
            };
            let tz = self.desk.timezone();
            return crate::boss::watch::tool(store, boss, name, session, input, tz).await;
        }
        // Its scope is checked first.
        let (session, plan) = match name == WATCH {
            true => self.watched_for(b, input).await?,
            false => (None, None),
        };
        let person = workforce_agent::runner::CURRENT_USER_ID
            .try_with(Clone::clone)
            .ok()
            .filter(|p| !p.is_empty() && p != workforce_agent::runner::SYSTEM_USER_ID)
            .or_else(|| self.person(Some(&b.service)))
            .ok_or("No one has a Desk conversation with you yet, so there's no one to wait for.")?;
        let tz = self.desk.timezone();
        let store = self.desk.store();
        let internal = |e: eyre::Report| {
            tracing::warn!(error = %format!("{e:#}"), "a boss's watches couldn't be read or kept");
            "Desk couldn't keep the watch just now; try again in a moment.".to_string()
        };
        if name == WATCHES {
            if let Some(end) = input["end"].as_str() {
                let id: Uuid = end
                    .trim()
                    .parse()
                    .map_err(|_| "Say which watch: its watch_id.")?;
                return match store
                    .watch_cancel(boss, &person, id)
                    .await
                    .map_err(internal)?
                {
                    true => Ok(json!({ "ended": id })),
                    false => {
                        Err("That isn't one of your open watches; crew.watches lists them.".into())
                    }
                };
            }
            let open = store.watches_open(boss, &person).await.map_err(internal)?;
            return Ok(json!({ "watches": open.iter().map(|w| said(w, tz)).collect::<Vec<_>>() }));
        }
        // Its end is a notice in the conversation only Act fully runs.
        if !self.orchestrates(boss) {
            return Err("Background waits are for Act fully, where what ends reaches your own running conversation. Check it yourself instead (crew.github_pr, crew.github_ci).".into());
        }
        let Asked {
            kind,
            repo,
            number,
            run_id,
            minutes,
        } = asked(input)?;
        let note = input["note"].as_str().map(str::trim).unwrap_or_default();
        if note.is_empty() {
            return Err("Say in note why you wait and what you'll do when it ends.".into());
        }
        let hours = input["hours"]
            .as_i64()
            .unwrap_or(DEFAULT_HOURS)
            .clamp(1, MAX_HOURS);
        let now = Utc::now();
        let due_at = minutes.map(|m| now + self.crew_minutes(m));
        let opened = store
            .watch_open(&NewWatch {
                boss: boss.to_string(),
                person: person.clone(),
                kind,
                repo,
                number,
                run_id,
                until_merged: input["until_merged"].as_bool().unwrap_or(false),
                note: workforce_desk::crew::clip(note, 600),
                session,
                plan,
                due_at,
                // A time is waited for however far off it was asked.
                expires_at: (now + chrono::Duration::hours(hours))
                    .max(due_at.map_or(now, |at| at + chrono::Duration::minutes(5))),
            })
            .await
            .map_err(internal)?;
        match opened {
            Opened::Started(w) => Ok(json!({ "started": said(&w, tz), "note": "You're told here when it ends." })),
            Opened::Already(w) => Ok(json!({ "already": said(&w, tz), "note": "That wait is open already: you're told when it ends." })),
            Opened::Full(open) => Err(format!(
                "You have {MAX_OPEN} waits open, the most at once; end one first (crew.watches with end). Open: {}",
                open.iter().map(|w| format!("{} ({})", w.what(), w.id)).collect::<Vec<_>>().join("; ")
            )),
        }
    }

    /// The session and the plan a wait is for, when it names them: a session
    /// in `b`'s scope, and a plan of its own there. Any other is refused in
    /// the words one that isn't there is.
    async fn watched_for(
        &self,
        b: &Bound,
        input: &Value,
    ) -> Result<(Option<Uuid>, Option<Uuid>), String> {
        let session = self.watched_session(b, input)?;
        let plan = match input["plan_id"].as_str() {
            Some(p) => {
                let id = p
                    .trim()
                    .parse::<Uuid>()
                    .map_err(|_| "plan_id is a plan's id.")?;
                self.own_plan(b, id).await?;
                Some(id)
            }
            None => None,
        };
        Ok((session, plan))
    }

    /// The session a wait is for, when it names one in `b`'s scope.
    fn watched_session(&self, b: &Bound, input: &Value) -> Result<Option<Uuid>, String> {
        input["session_id"]
            .as_str()
            .map(|s| {
                let id: Uuid = s
                    .trim()
                    .parse()
                    .map_err(|_| "session_id is a session's id from crew.overview.")?;
                self.session_seen(id, &b.seen).map(|()| id)
            })
            .transpose()
    }

    /// Moves the open classic watches of every boss that runs as one
    /// conversation into its conversation ([`crate::boss::watch::adopt`]):
    /// its person's main one, as classic watches have no scope.
    async fn adopt_watches(&self) {
        let Some(store) = self.state.boss.as_ref().map(|b| &*b.store) else {
            return;
        };
        let conversing: Vec<String> = self
            .overseers()
            .into_iter()
            .filter(|(_, o)| o.runtime == Runtime::Conversation)
            .map(|(s, _)| s.agent_id.as_str().to_string())
            .collect();
        if conversing.is_empty() {
            return;
        }
        let open = match self.desk.store().watches_open_all().await {
            Ok(open) => open,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the watches couldn't be read to move");
                return;
            }
        };
        let owners: std::collections::BTreeSet<(String, String)> = open
            .into_iter()
            .filter(|w| conversing.contains(&w.boss))
            .map(|w| (w.boss, w.person))
            .collect();
        for (boss, person) in owners {
            let moved = async {
                let conversation = store
                    .of_person(&person)
                    .await?
                    .into_iter()
                    .filter(|c| c.key.agent == boss && c.key.scope == crate::boss::BossKey::MAIN)
                    .max_by_key(|c| c.created_at);
                match conversation {
                    Some(c) => crate::boss::watch::adopt(store, self.desk.store(), &c).await,
                    None => Ok(0),
                }
            };
            if let Err(e) = moved.await {
                tracing::warn!(error = %format!("{e:#}"), boss, "a boss's watches weren't moved into its conversation");
            }
        }
    }

    /// `m` minutes as the crew counts them (shorter in tests).
    pub(super) fn crew_minutes(&self, m: i64) -> chrono::Duration {
        let one =
            chrono::Duration::from_std(self.timing.minute).unwrap_or(chrono::Duration::minutes(1));
        one * i32::try_from(m.clamp(1, MAX_HOURS * 60)).unwrap_or(1)
    }

    /// `boss`'s open watches for `person`, as its notices turn reads them.
    pub(super) async fn watches_said(&self, boss: &str, person: &str) -> Option<String> {
        let open = self.desk.store().watches_open(boss, person).await.ok()?;
        if open.is_empty() {
            return None;
        }
        let tz = self.desk.timezone();
        let lines: Vec<String> = open
            .iter()
            .map(|w| {
                format!(
                    "- {} (watch_id {}, since {}): {}",
                    w.what(),
                    w.id,
                    w.created_at.with_timezone(&tz).format("%H:%M"),
                    workforce_desk::crew::one_line(&w.note, 200)
                )
            })
            .collect();
        Some(format!(
            "Your open waits (you're told here when each ends):\n{}",
            own(&lines.join("\n"), "your own watch notes")
        ))
    }

    /// The watches whose end a turn has now told: no longer in flight.
    pub(super) fn watches_told(&self, ids: &[Uuid]) {
        let mut flying = self.watches_in_flight.lock();
        for id in ids {
            flying.remove(id);
        }
    }

    /// One look at every watch: those that ended told to their boss's
    /// conversation, once.
    pub(super) async fn poll_watches(self: &Arc<Self>) {
        let store = self.desk.store();
        let now = Utc::now();
        match store.watches_open_all().await {
            Ok(open) => {
                for w in open {
                    if let Some(outcome) = self.look_at_watch(&w, now).await {
                        match store.watch_end(w.id, &outcome.0).await {
                            // What it read, kept for the notice; told below. Its
                            // plan's goal is read again soon: what it waited on
                            // may have moved it.
                            Ok(Some(ended)) => {
                                self.watch_reads.lock().insert(w.id, outcome.1);
                                if let Some(plan) = ended.plan {
                                    self.pull_goal(plan, super::goal_check::Pulled::Measured);
                                }
                            }
                            // Ended meanwhile (the boss ended it).
                            Ok(None) => {}
                            Err(e) => {
                                tracing::warn!(error = %format!("{e:#}"), watch = %w.id, "an ended watch wasn't kept as ended")
                            }
                        }
                    }
                }
            }
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "the watches couldn't be read"),
        }
        let ended = match store.watches_undelivered().await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the ended watches couldn't be read");
                return;
            }
        };
        for w in ended {
            if !self.watches_in_flight.lock().insert(w.id) {
                continue;
            }
            let read = self.watch_reads.lock().remove(&w.id).flatten();
            let text = watch_notice(&w, read.as_ref());
            let mut notice = Notice::new(text);
            notice.watch = Some(w.id);
            self.notify(&w.boss, &w.person, notice);
        }
    }

    /// How watch `w` ended, if it did: in words, and what was read.
    async fn look_at_watch(
        &self,
        w: &Watch,
        now: DateTime<Utc>,
    ) -> Option<(String, Option<Value>)> {
        if now >= w.expires_at {
            return Some((
                format!(
                    "stopped waiting after {} hours: it hadn't ended",
                    (w.expires_at - w.created_at).num_hours()
                ),
                None,
            ));
        }
        if let Some(plan) = w.plan {
            use workforce_desk::plan::PlanState;
            if let Ok(Some(p)) = self.desk.store().plan(plan).await {
                if matches!(p.state, PlanState::Done | PlanState::Dropped) {
                    return Some(("its plan ended, so it stopped waiting".into(), None));
                }
            }
        }
        if w.kind == WatchKind::Time {
            return w
                .due_at
                .is_none_or(|at| now >= at)
                .then(|| ("the time came".into(), None));
        }
        let wait =
            chrono::Duration::from_std(self.timing.minute * every_minutes(w)).unwrap_or_default();
        if w.polled_at.is_some_and(|at| now - at < wait) {
            return None;
        }
        let Some((service, _)) = self.overseer_named(&w.boss) else {
            return Some((
                "its boss no longer oversees, so it stopped waiting".into(),
                None,
            ));
        };
        let (name, input) = match w.kind {
            WatchKind::Pr => (
                super::github::PR,
                json!({ "repo": w.repo, "number": w.number }),
            ),
            _ => (
                super::github::CI,
                json!({ "repo": w.repo, "run_id": w.run_id }),
            ),
        };
        let read = super::github::read(
            service.vault.clone(),
            service.global_vault.clone(),
            &service.config,
            &service.tools,
            name,
            &input,
        );
        let reader = super::github::since(super::github::WATCHES, w.created_at);
        let read = workforce_agent::runner::CURRENT_USER_ID
            .scope(w.person.clone(), reading(reader, read))
            .await;
        let got = match read {
            Ok(v) => v,
            Err(super::github::GithubError::NotConnected) => {
                return Some(("GitHub isn't connected for the person, so it can't be watched: tell them \"Connect GitHub to let me check.\"".into(), None));
            }
            Err(super::github::GithubError::RateLimited { retry_after, .. }) => {
                tracing::debug!(watch = %w.id, ?retry_after, "GitHub couldn't be read for a watch for its rate limit; it waits");
                if let Err(e) = self.desk.store().watch_waited(w.id).await {
                    tracing::warn!(error = %format!("{e:#}"), "a watch's read wasn't noted");
                }
                return None;
            }
            Err(e) => {
                if w.failures + 1 >= MAX_FAILED_READS {
                    return Some((
                        format!(
                            "GitHub couldn't be read for it {MAX_FAILED_READS} times in a row, so it stopped waiting (check the repository and number): {}",
                            workforce_desk::crew::one_line(&e.to_string(), 300)
                        ),
                        None,
                    ));
                }
                tracing::info!(watch = %w.id, error = %e, "a watch's read failed; it backs off");
                if let Err(e) = self.desk.store().watch_polled(w.id, true).await {
                    tracing::warn!(error = %format!("{e:#}"), "a watch's failed read wasn't noted");
                }
                return None;
            }
        };
        if let Err(e) = self.desk.store().watch_polled(w.id, false).await {
            tracing::warn!(error = %format!("{e:#}"), "a watch's read wasn't noted");
        }
        ended(w, &got).map(|o| (o, Some(got)))
    }
}

/// How `w` ended, given what GitHub says now (`got`), if it did.
pub(super) fn ended(w: &Watch, got: &Value) -> Option<String> {
    use crate::boss::store::WatchKind as Kind;
    let kind = match w.kind {
        WatchKind::Pr => Kind::Pr,
        WatchKind::Run => Kind::Run,
        WatchKind::Time => Kind::Time,
    };
    crate::boss::watch::ended(kind, w.until_merged, w.run_id, got).map(|e| e.said)
}

/// The notice of `w`'s end, with what was read.
fn watch_notice(w: &Watch, read: Option<&Value>) -> String {
    let mut text = format!(
        "Your watch on {} (watch_id {}) ended: {}. Your note when you started it: {}",
        w.what(),
        w.id,
        w.outcome.as_deref().unwrap_or("it ended"),
        own(&w.note, "your own watch note"),
    );
    if let Some(read) = read {
        text.push_str(&format!(
            " GitHub now: {}",
            reported(&read.to_string(), "GitHub")
        ));
    }
    if let Some(s) = w.session {
        text.push_str(&format!(" (for session_id {s})"));
    }
    text
}

impl CrewHub {
    /// What the boss is told of `view`'s turn ending: its reply's first
    /// page, and how to read on.
    pub(super) async fn turn_end_notice(&self, view: &SessionView) -> String {
        use workforce_desk::crew::{ReadOn, REPLY_PAGE};
        let said = self
            .desk
            .reply_for_boss(view, 0, REPLY_PAGE, ReadOn::Tools)
            .filter(|r| !r.trim().is_empty())
            .map(|r| reported(&r, &format!("{}'s last reply", view.label())))
            .unwrap_or_else(|| "(it said nothing)".into());
        let line = format!(
            "{} (session_id {}) finished its turn, for: {}. It said: {said}",
            view.label(),
            view.id,
            workforce_desk::crew::one_line(&view.goal, 200),
        );
        self.with_doing(view.id, line).await
    }
}

/// Looks at every watch each crew minute, and starts what waits on notices.
pub(super) async fn watch_loop(crew: Arc<CrewHub>, cancel: CancellationToken) {
    let mut tick = tokio::time::interval(crew.timing.minute);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pruned: Option<std::time::Instant> = None;
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
        crew.adopt_watches().await;
        crew.poll_watches().await;
        crew.kick_notices();
        // Once an hour, the watches told long ago are forgotten.
        if pruned.is_none_or(|at| at.elapsed() >= crew.timing.minute * 60) {
            pruned = Some(std::time::Instant::now());
            let before = Utc::now() - chrono::Duration::days(KEPT_TOLD_DAYS);
            if let Err(e) = crew.desk.store().watches_prune(before).await {
                tracing::info!(error = %format!("{e:#}"), "the told watches weren't pruned");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(kind: WatchKind, until_merged: bool) -> Watch {
        let now = Utc::now();
        Watch {
            id: Uuid::new_v4(),
            boss: "desk".into(),
            person: "p".into(),
            kind,
            repo: Some("acme/web".into()),
            number: Some(5),
            run_id: Some(77),
            until_merged,
            note: "merge it".into(),
            session: None,
            plan: None,
            created_at: now,
            due_at: None,
            expires_at: now + chrono::Duration::hours(24),
            polled_at: None,
            failures: 0,
            ended_at: None,
            outcome: None,
            delivered_at: None,
        }
    }

    #[test]
    fn a_pull_request_ends_when_its_checks_are_done_or_it_merges() {
        let pr = watch(WatchKind::Pr, false);
        let pending = json!({ "state": "open", "merged": false, "checks": { "overall": "pending", "total": 3, "pending": 1, "success": 2, "failure": 0 } });
        assert_eq!(ended(&pr, &pending), None);
        let none_yet =
            json!({ "state": "open", "merged": false, "checks": { "overall": "none yet" } });
        assert_eq!(ended(&pr, &none_yet), None, "no checks yet is no end");
        let green = json!({ "state": "open", "merged": false, "checks": { "overall": "success", "total": 3, "pending": 0, "success": 3, "failure": 0 } });
        assert_eq!(
            ended(&pr, &green).as_deref(),
            Some("its checks are done: success (3 passed, 0 failed)")
        );
        let until = watch(WatchKind::Pr, true);
        assert_eq!(ended(&until, &green), None, "until it merges");
        let merged = json!({ "state": "closed", "merged": true });
        assert_eq!(ended(&until, &merged).as_deref(), Some("it merged"));
        let closed = json!({ "state": "closed", "merged": false });
        assert!(ended(&until, &closed)
            .unwrap()
            .contains("closed without merging"));
    }

    #[test]
    fn a_watch_waiting_on_a_merge_is_read_less_often_and_a_failing_one_least() {
        assert_eq!(every_minutes(&watch(WatchKind::Pr, false)), EVERY_MINUTES);
        assert_eq!(every_minutes(&watch(WatchKind::Run, false)), EVERY_MINUTES);
        assert_eq!(every_minutes(&watch(WatchKind::Pr, true)), MERGE_MINUTES);
        let failing = Watch {
            failures: 1,
            ..watch(WatchKind::Pr, true)
        };
        assert_eq!(every_minutes(&failing), BACKOFF_MINUTES);
    }

    #[test]
    fn a_run_ends_when_it_completes_and_a_lost_runner_is_said() {
        let run = watch(WatchKind::Run, false);
        assert_eq!(
            ended(&run, &json!({ "run": { "status": "in_progress" } })),
            None
        );
        let green =
            json!({ "run": { "status": "completed", "conclusion": "success" }, "named": "" });
        assert_eq!(
            ended(&run, &green).as_deref(),
            Some("the run completed: success")
        );
        let lost = json!({ "run": { "status": "completed", "conclusion": "failure" },
            "named": reported(&json!({ "failed_jobs": [{ "name": "test", "failed_steps": [] }] }).to_string(), "GitHub") });
        let said = ended(&run, &lost).unwrap();
        assert!(said.contains("gh run rerun 77 --failed"), "{said}");
        let real = json!({ "run": { "status": "completed", "conclusion": "failure" },
            "named": reported(&json!({ "failed_jobs": [{ "name": "test", "failed_steps": ["cargo test"] }] }).to_string(), "GitHub") });
        assert!(!ended(&run, &real).unwrap().contains("rerun"));
        let mixed = json!({ "run": { "status": "completed", "conclusion": "failure" },
            "named": reported(&json!({ "failed_jobs": [{ "name": "lint", "failed_steps": [] },
                { "name": "test", "failed_steps": ["cargo test"] }] }).to_string(), "GitHub") });
        assert!(
            !ended(&run, &mixed).unwrap().contains("rerun"),
            "one real failure"
        );
    }

    #[test]
    fn one_thing_to_wait_on_is_asked_for() {
        assert!(asked(&json!({ "repo": "acme/web", "number": 5 })).is_ok());
        assert!(asked(&json!({ "number": 5 })).is_err(), "no repo");
        assert!(
            asked(&json!({ "repo": "acme/web", "number": 5, "minutes": 3 })).is_err(),
            "two"
        );
        assert!(
            asked(&json!({ "repo": "../x", "run_id": 5 })).is_err(),
            "not a repo"
        );
        assert!(matches!(
            asked(&json!({ "minutes": 10 })),
            Ok(Asked {
                kind: WatchKind::Time,
                ..
            })
        ));
    }
}
