//! The boss closes the finished sessions in its scope once their work is done
//! (`[oversight.work] close_finished`, on unless the person turns it off),
//! so they leave the grid and the sidebar instead of hanging around: each
//! is closed in Desk (`Desk::end`) and removed from it as the person's
//! Remove does (`Desk::remove_closed`), off the closed list too, its
//! conversation and folder kept: never deleted.
//!
//! - **Done** is the work finished: its pull request merged on GitHub (as
//!   the person reads it, [`super::github`]) with none still open, or every
//!   ticket it was given done, or its boss judged its last turn done at Act
//!   fully ([`super::idle`]; kept past a restart while nothing happened in
//!   it since), or it sat a day with nothing open, whoever started it.
//! - **Started for a pull request** ([`StartedFor`]): one started to review
//!   it is done once its verdict is recorded (by the plan watch, or by its
//!   boss with `crew.record_review`), or the pull request merged, closed or
//!   moved past the head it read; one started to fix or merge it, once it
//!   merged or closed. What a review wrote in the worktree Desk made it read
//!   in and never committed is its report: never work left, it is filed in
//!   the repository's git folder as the worktree goes.
//! - **Whoever started it.** Each finished session has one closer
//!   ([`closer_of`]): the boss that runs it, else its scope's overseer,
//!   whether the person started it, another boss let it go, or no boss
//!   ever ran it. Only these stay open: one the person typed into in the
//!   last [`HANDS_OFF_HOURS`] hours or holds the wheel of, one asking or
//!   waiting on anything, and one still running in a Desk terminal or
//!   another terminal. At Act fully, what one it started still asks the
//!   person once its pull request's work is done no longer applies: it is
//!   cleared, and the session closed the look after.
//! - **On the person's machines** no boss looks at their finished
//!   sessions, so the main overseer at Act fully has each machine Desk
//!   reaches close those at rest a day there, every hour, under the same
//!   rules but for its pull requests, which no boss there reads
//!   ([`CrewHub::finished_here`]).
//! - **Nothing lost.** Its folder is checked first: uncommitted files or
//!   commits on no remote (one whose merged pull request's head is its
//!   HEAD is pushed) keep it open, and the boss says so once.
//! - **Said why.** Why a session at rest that it may close stays open is
//!   said in the hub's log, once a session and reason ([`CrewHub::kept_open`]).
//! - **Levels.** At Act fully it closes; at Act it closes the ones it
//!   started and suggests the rest; below, it suggests; at Watch it only
//!   looks. Each close is a decision whose Undo brings it back and resumes
//!   it, and the boss's next update says them in one line
//!   ([`workforce_desk::update::closed_line`]).
//! - **Asked.** The person asking it to close what is finished, the boss
//!   closes and removes with `crew.close_session` ([`TOOL`]): at Act fully
//!   one it may end runs, anything else is a suggestion. Every close of a
//!   boss's own is held by [`CrewHub::close_held`]; one the person asked
//!   for (`person_asked`) goes ahead, and a cleanup they asked for closes
//!   and removes every session at rest, whoever started it, here and on
//!   their machines ([`super::close_asked`]).
//! - **At start.** The first look is as soon as Desk knows whose sessions
//!   are whose, so what was left finished is closed as the hub starts.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::oversight::{Level, Oversight, Scope};
use workforce_desk::account::RefKind;
use workforce_desk::board::TicketState;
use workforce_desk::charge::{Charge, How};
use workforce_desk::crew::{By, MentionedSuggestion};
use workforce_desk::decision::{BossDecision, How as Decided, Need};
use workforce_desk::model::{SessionState, SessionView};
use workforce_desk::open_item::{ClosedBy, OpenKind};
use workforce_desk::plan::{PrRef, ReviewLink};
use workforce_desk::update::{ClosedKind, ClosedSession};

use super::actions::Action;
use super::github_seen::Pull;
use super::review::full_name;
use super::workspace::{self, folder, held, origin_of, pull_ref};
use super::{name_of, AgentService, CrewHub};

/// The action's tool name: a suggestion to close a session holds it.
pub(crate) const TOOL: &str = "crew.close_session";

/// How often, in the crew's minutes, the sessions are looked at.
const EVERY_MINUTES: u32 = 5;
/// How long a session rests before it is closed: what it did is seen first.
pub(crate) const SETTLE: chrono::Duration = chrono::Duration::minutes(10);
/// How long a session sits with nothing open before it is closed as done.
const IDLE_HOURS: i64 = 24;
/// How long the person's last input keeps a session theirs here.
const HANDS_OFF_HOURS: i64 = 2;
/// The most pull requests one session's account names that are read.
const PULLS_MAX: usize = 5;
/// How often the person's machines are asked to close their finished
/// sessions.
const MACHINES_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// What a note of a machine's session is kept by, so it is said once
/// though no session here is it.
const ON_A_MACHINE: &str = "machine:";
/// Why the closer at the person's home has a machine close its finished
/// sessions, as Activity there says it.
const MACHINE_FINISHED: &str =
    "Its work is finished: it sat a day at rest, asking nothing and with nothing left in its folder.";

/// Why a session's work is done, as the person reads it after a dash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Finished {
    Merged(u64),
    Closed(u64),
    Moved(u64),
    Reviewed,
    Ticket,
    Said(String),
    Idle,
    /// A newer session carries its ticket, and the work with it.
    Superseded,
}

impl Finished {
    fn why(&self) -> String {
        match self {
            Self::Merged(n) => format!("Its PR #{n} merged."),
            Self::Closed(n) => format!("Its PR #{n} was closed."),
            Self::Moved(n) => format!("Its PR #{n} moved past the head it reviewed."),
            Self::Reviewed => "Its review is done.".into(),
            Self::Ticket => "Its ticket is done.".into(),
            Self::Said(why) => {
                let why = workforce_desk::crew::one_line(why, 160);
                match why.trim() {
                    "" => "It finished its work.".into(),
                    w => format!("It finished its work: {}", w.trim_end_matches('.')) + ".",
                }
            }
            Self::Idle => "It sat a day with nothing left to do.".into(),
            Self::Superseded => "A newer session has its ticket.".into(),
        }
    }

    /// Whether what the session still asks no longer applies: its work is
    /// done whatever the answer.
    fn moots(&self) -> bool {
        !matches!(self, Self::Said(_) | Self::Idle)
    }
}

/// The pull request a session a boss started is for, as Desk linked it as
/// it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartedFor {
    /// To review it at a head ([`super::review`]).
    Review(ReviewLink),
    /// To fix or merge it.
    Work(PrRef),
}

impl StartedFor {
    fn pr(&self) -> &PrRef {
        match self {
            Self::Review(l) => &l.pr,
            Self::Work(pr) => pr,
        }
    }

    fn number(&self) -> u64 {
        self.pr().number.unsigned_abs()
    }

    pub(super) fn review(&self) -> Option<&ReviewLink> {
        match self {
            Self::Review(l) => Some(l),
            Self::Work(_) => None,
        }
    }
}

/// Why the work of a session started for a pull request (`of`) is done:
/// its review's verdict recorded, or its pull request (`pull`, as GitHub
/// says it; none when it couldn't) merged, closed, or moved past the head
/// it reviewed.
pub(crate) fn pull_finished(of: &StartedFor, pull: Option<&Pull>) -> Option<Finished> {
    let n = of.number();
    match (of, pull) {
        (StartedFor::Review(l), _) if l.recorded => Some(Finished::Reviewed),
        (_, Some(p)) if p.merged => Some(Finished::Merged(n)),
        (_, Some(p)) if !p.open => Some(Finished::Closed(n)),
        (
            StartedFor::Review(ReviewLink {
                head_sha: Some(read),
                ..
            }),
            Some(Pull {
                head: Some(now), ..
            }),
        ) if now != read => Some(Finished::Moved(n)),
        _ => None,
    }
}

/// Why the work of a session isn't done yet, as its boss's log says it:
/// from its tickets, what it was started for (`of`, its pull request as
/// GitHub says it, `pull`), and the pull requests its account names.
pub(crate) fn not_finished_why(
    tickets: &[TicketState],
    of: Option<&StartedFor>,
    pull: Option<&Pull>,
    pulls: &[(u64, Option<Pull>)],
) -> String {
    if tickets.iter().any(still_open) {
        return "its ticket is still open".into();
    }
    match of {
        Some(of) => match (of, pull) {
            (_, None) => format!("GitHub couldn't say how its PR #{} stands", of.number()),
            (StartedFor::Review(_), Some(_)) => format!(
                "no verdict of its review is recorded, and its PR #{} is still open at the head it read",
                of.number()
            ),
            (StartedFor::Work(_), Some(_)) => {
                format!("its PR #{} is still open", of.number())
            }
        },
        None => {
            if let Some((n, _)) = pulls
                .iter()
                .find(|(_, p)| p.as_ref().is_some_and(|p| p.open))
            {
                return format!("its PR #{n} is still open");
            }
            if let Some((n, _)) = pulls.iter().find(|(_, p)| p.is_none()) {
                return format!("GitHub couldn't say how its PR #{n} stands");
            }
            "nothing says its work is done: no PR of its merged, no ticket of its done, no word from its boss that its last turn finished it, and it hasn't sat a day".into()
        }
    }
}

/// Whether ticket state `t` is work still open.
fn still_open(t: &TicketState) -> bool {
    !matches!(t, TicketState::Done | TicketState::Dropped)
}

/// The heads of `pulls` that merged: commits there count as pushed.
fn merged_heads<'a>(pulls: impl IntoIterator<Item = &'a Pull>) -> Vec<String> {
    pulls
        .into_iter()
        .filter(|p| p.merged)
        .filter_map(|p| p.head.clone())
        .collect()
}

/// What the closer keeps between looks.
#[derive(Default)]
pub(crate) struct Closing {
    /// The sessions their Act fully boss judged done, at which prompt, and
    /// why.
    said_done: HashMap<Uuid, (u64, String)>,
    /// What was said of each session already, never said again: its
    /// suggestion, or why it was left open.
    told: HashSet<(Uuid, String)>,
    /// What each boss's next update says of the finished sessions it would
    /// close or left open, and when each was noted.
    notes: HashMap<String, Vec<(DateTime<Utc>, ClosedKind, ClosedSession)>>,
    /// How long a session rests before a word kept from before the hub
    /// started again closes it: a test's own; [`HANDS_OFF_HOURS`] else.
    restart_rest: Option<chrono::Duration>,
    /// The sessions a close the person asked for waits on the turn of, as
    /// this hub last read them ([`super::close_asked`]).
    pub(super) asked: HashSet<Uuid>,
    /// How long a session sits quiet before it is closed as done: a test's
    /// own; [`IDLE_HOURS`] else.
    idle_rest: Option<chrono::Duration>,
    /// When the person's machines are next asked to close their finished
    /// sessions; none before this hub's first look.
    machines_next: Option<std::time::Instant>,
    /// What the closes of finished sessions on this machine came to, closed
    /// or not, not yet told to the home ([`CrewHub::said_here`]).
    said_here: Vec<(bool, Value)>,
    /// How long closing many sessions here waits before it answers: a
    /// test's own; [`super::served::CLEANUP_ANSWERS_WITHIN`] else.
    answers_within: Option<std::time::Duration>,
}

/// What the boss does with a finished session, by how it came to run it
/// and its level now; none, nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Do {
    Close,
    Suggest,
}

/// The table: one it started is closed at Act and Act fully; any other,
/// whoever started it, only at Act fully, and suggested where it isn't
/// closed; at Watch it only looks.
pub(crate) fn what_to_do(level: Level, how: How) -> Option<Do> {
    match (how, level) {
        (_, Level::Watch) => None,
        (How::Started, Level::Act | Level::Full) | (How::Handed | How::Taken, Level::Full) => {
            Some(Do::Close)
        }
        (How::Started | How::Handed | How::Taken, _) => Some(Do::Suggest),
    }
}

/// How `boss` came to have a finished session whose charge is `charge`,
/// as its closer weighs it, when it is `boss`'s to close: one it runs is
/// its own, as it came to run it; one another boss runs, here or served
/// from another hub, is that boss's alone, as Desk ends it
/// ([`workforce_desk::Desk::end_finished`]); one no boss runs (never
/// charged, or let go, as a boss that no longer oversees lets its own go)
/// is its scope's overseer's (`sees`), as one handed to it, whoever
/// started it. Each finished session has at most one closer.
pub(crate) fn closer_of(boss: &str, charge: Option<&Charge>, sees: bool) -> Option<How> {
    match charge.filter(|c| c.live()) {
        Some(c) => (c.boss == boss).then_some(c.how),
        None => sees.then_some(How::Handed),
    }
}

/// Whether a session in `v`'s state may be closed now: at rest, running
/// in no terminal, nothing asked or waiting, rested `settle` ([`SETTLE`]).
pub(crate) fn at_rest(v: &SessionView, now: DateTime<Utc>, settle: chrono::Duration) -> bool {
    rested(v, now, settle) && !asking(v)
}

/// [`at_rest`], or asking the person something of its own; never while
/// its reply is still being read for whether it asks.
fn rested(v: &SessionView, now: DateTime<Utc>, settle: chrono::Duration) -> bool {
    matches!(
        v.state,
        SessionState::Done
            | SessionState::Idle
            | SessionState::Stopped
            | SessionState::Interrupted
            | SessionState::Asking
    ) && super::close_asked::kept_open(v).is_none()
        && v.pending.is_none()
        && !v.reading
        && now - v.updated_at >= settle
}

/// Whether `v`'s turn ended asking the person something of its own.
fn asking(v: &SessionView) -> bool {
    v.asked.is_some() || v.state == SessionState::Asking
}

/// Why a session's work is done, from what is known of it: any ticket
/// still open, or pull request still open, is work left; then a merged
/// pull request, its tickets all done, or (when every pull request was
/// read) its boss's word or a day idle.
pub(crate) fn finished(
    tickets: &[TicketState],
    pulls: &[(u64, Option<Pull>)],
    said: Option<&str>,
    idle: bool,
) -> Option<Finished> {
    if tickets.iter().any(still_open)
        || pulls
            .iter()
            .any(|(_, p)| p.as_ref().is_some_and(|p| p.open))
    {
        return None;
    }
    if let Some((n, _)) = pulls
        .iter()
        .find(|(_, p)| p.as_ref().is_some_and(|p| p.merged))
    {
        return Some(Finished::Merged(*n));
    }
    if tickets.contains(&TicketState::Done) {
        return Some(Finished::Ticket);
    }
    // A pull request GitHub couldn't say may be open still: neither its
    // boss's word nor a quiet day closes it.
    if pulls.iter().any(|(_, p)| p.is_none()) {
        return None;
    }
    if let Some(why) = said {
        return Some(Finished::Said(why.to_string()));
    }
    idle.then_some(Finished::Idle)
}

/// Whether closing `v` and removing it loses nothing now: at rest, asking
/// nothing, and nothing uncommitted or unpushed in its folder. Read for a
/// close the person said yes to, which no boss's gate holds.
pub(crate) async fn nothing_to_lose(v: &SessionView) -> bool {
    v.pending.is_none()
        && v.asked.is_none()
        && !matches!(
            v.state,
            SessionState::Starting
                | SessionState::Working
                | SessionState::Blocked
                | SessionState::Asking
        )
        && held(&folder(&v.cwd).await, &[]).is_none()
}

/// Looks at the bosses' finished sessions every few minutes, the first
/// time as soon as Desk knows whose sessions are whose.
pub(super) async fn closing_loop(crew: Arc<CrewHub>, cancel: CancellationToken) {
    while !crew.desk.charges_loaded() {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
        }
    }
    let mut every = tokio::time::interval(crew.timing.minute * EVERY_MINUTES);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = every.tick() => crew.look_at_finished_sessions().await,
        }
    }
}

impl CrewHub {
    /// Notes that `boss` judged `view`'s last turn done (at Act fully): the
    /// session said it is finished. Kept in Postgres too, so a restart
    /// before it has rested doesn't lose it.
    pub(super) async fn said_done(&self, view: &SessionView, why: &str) {
        self.closing
            .lock()
            .said_done
            .insert(view.id, (view.prompts, why.to_string()));
        let boss = self
            .desk
            .charge_of(view.id)
            .map(|c| c.boss)
            .unwrap_or_default();
        if let Err(e) = self
            .desk
            .store()
            .said_done_put(view.id, &boss, why, view.updated_at)
            .await
        {
            tracing::info!(session = %view.id, error = %format!("{e:#}"), "that a session finished its work wasn't kept past a restart");
        }
    }

    /// Forgets what this run held in memory of sessions said done, as a
    /// restart does.
    #[cfg(test)]
    pub(super) fn forget_said_done(&self, rest: chrono::Duration) {
        let mut c = self.closing.lock();
        c.said_done.clear();
        c.restart_rest = Some(rest);
    }

    /// As if a session sat quiet a day once it has sat `rest`.
    #[cfg(test)]
    pub(super) fn idle_after(&self, rest: chrono::Duration) {
        self.closing.lock().idle_rest = Some(rest);
    }

    /// As if closing many sessions here answered after `wait`.
    #[cfg(test)]
    pub(super) fn answer_within(&self, wait: std::time::Duration) {
        self.closing.lock().answers_within = Some(wait);
    }

    /// How long closing many sessions here waits before it answers.
    pub(super) fn answers_within(&self) -> std::time::Duration {
        self.closing
            .lock()
            .answers_within
            .unwrap_or(super::served::CLEANUP_ANSWERS_WITHIN)
    }

    /// How long a session sits quiet before it is closed as done.
    fn a_day(&self) -> chrono::Duration {
        self.closing
            .lock()
            .idle_rest
            .unwrap_or_else(|| chrono::Duration::hours(IDLE_HOURS))
    }

    /// What `v`'s boss said of its work being done: this run's word, at the
    /// turn it is at, or the word kept before the hub started again, while
    /// nothing has happened in it since.
    /// Whether it is the word kept from before the restart: what the person
    /// typed in it before then isn't known.
    async fn said_of(&self, v: &SessionView) -> Option<(String, bool)> {
        let now = {
            let c = self.closing.lock();
            c.said_done
                .get(&v.id)
                .filter(|(p, _)| *p == v.prompts)
                .map(|(_, w)| w.clone())
        };
        if let Some(why) = now {
            return Some((why, false));
        }
        match self.desk.store().said_done_of(v.id).await {
            Ok(Some(said)) if said.holds_at(v.updated_at) => Some((said.why, true)),
            Ok(_) => None,
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "what was said of a session's work couldn't be read");
                None
            }
        }
    }

    /// The notes on finished sessions `boss`'s next update says, noted by
    /// `cutoff`, by kind.
    pub(super) fn closing_notes(
        &self,
        boss: &str,
        cutoff: DateTime<Utc>,
    ) -> Vec<(ClosedKind, ClosedSession)> {
        self.closing
            .lock()
            .notes
            .get(boss)
            .map(|n| {
                n.iter()
                    .filter(|(at, _, _)| *at <= cutoff)
                    .map(|(_, k, s)| (*k, s.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `boss`'s update said what was noted by `cutoff`: let go.
    pub(super) fn closing_told(&self, boss: &str, cutoff: DateTime<Utc>) {
        if let Some(n) = self.closing.lock().notes.get_mut(boss) {
            n.retain(|(at, _, _)| *at > cutoff);
        }
    }

    /// Whether `boss` has notes on finished sessions for its next update.
    pub(super) fn has_closing_notes(&self, boss: &str) -> bool {
        self.closing
            .lock()
            .notes
            .get(boss)
            .is_some_and(|n| !n.is_empty())
    }

    /// Looks once at every boss's finished sessions: closes, suggests or
    /// says what keeps each open, as its level and settings say.
    pub(crate) async fn look_at_finished_sessions(&self) {
        if !self.desk.charges_loaded() {
            return;
        }
        // One look at a time: two would close a session twice.
        let Ok(_one) = self.closing_now.try_lock() else {
            return;
        };
        let views = self.desk.list();
        let now = Utc::now();
        let settle = *self.close_settle.lock();
        {
            // Only what is still there and still at that turn is kept.
            let open: HashMap<Uuid, u64> = views
                .iter()
                .filter(|v| v.state != SessionState::Closed)
                .map(|v| (v.id, v.prompts))
                .collect();
            let mut c = self.closing.lock();
            c.said_done
                .retain(|id, (prompts, _)| open.get(id) == Some(prompts));
            c.told
                .retain(|(id, what)| open.contains_key(id) || what.starts_with(ON_A_MACHINE));
        }
        let overseers = self.overseers();
        // What waits on the person, read once, when a boss first has a
        // session to weigh.
        let mut waiting: Option<Vec<workforce_desk::open_item::OpenItem>> = None;
        for (service, o) in &overseers {
            let boss = service.agent_id.as_str().to_string();
            let level = self.level_now(&boss, o).0;
            let sees = self.desk.seen_by(&o.scope);
            let mut mine: Vec<(&SessionView, Do, How)> = Vec::new();
            for v in &views {
                if !rested(v, now, settle) {
                    continue;
                }
                let Some(how) = closer_of(
                    &boss,
                    self.desk.charge_of(v.id).as_ref(),
                    sees.sees(v.group.as_ref().map(|g| g.id.as_str())),
                ) else {
                    continue;
                };
                if !o.work.close_finished {
                    self.kept_open(&boss, v, "its boss's close_finished setting is off");
                    continue;
                }
                match what_to_do(level, how) {
                    Some(d) => mine.push((v, d, how)),
                    None => {
                        self.kept_open(
                            &boss,
                            v,
                            &format!("its boss is at {level:?}, where it only looks"),
                        );
                    }
                }
            }
            if mine.is_empty() {
                continue;
            }
            if waiting.is_none() {
                match self.desk.store().items_not_closed(None).await {
                    Ok(read) => waiting = Some(read),
                    // What waits on the person isn't known: nothing is
                    // closed this time.
                    Err(e) => {
                        tracing::info!(error = %format!("{e:#}"), "the open items couldn't be read; no session is closed this time");
                        return;
                    }
                }
            }
            let items = waiting.as_deref().unwrap_or_default();
            // What waits on the person about a session: its boss's own, or
            // another boss's, which keeps it open.
            let waits_on = |own: bool| -> HashSet<Uuid> {
                items
                    .iter()
                    .filter(|i| (i.boss == boss) == own)
                    .filter_map(|i| i.session)
                    .collect()
            };
            let (asked, others) = (waits_on(true), waits_on(false));
            // What its own session asks is its to clear only at Act fully.
            let clears = level == Level::Full;
            for (v, what, how) in mine {
                let asks = asking(v) || asked.contains(&v.id);
                if others.contains(&v.id) || (asks && !(clears && how == How::Started)) {
                    self.kept_open(
                        &boss,
                        v,
                        "it asks the person something, or something of it waits on the person",
                    );
                    continue;
                }
                self.look_at_done(service, o, v, what, asks).await;
            }
        }
        if self.machines_due() {
            for (service, o) in &overseers {
                self.close_finished_on_machines(service, o).await;
            }
        }
    }

    /// Whether the person's machines are asked to close their finished
    /// sessions this look: [`MACHINES_EVERY`] after they last were, the
    /// first time that long after this hub's first look. What they close
    /// has sat a day, so no look sooner finds more.
    fn machines_due(&self) -> bool {
        let mut c = self.closing.lock();
        let now = std::time::Instant::now();
        let next = *c.machines_next.get_or_insert(now + MACHINES_EVERY);
        let due = now >= next;
        if due {
            c.machines_next = Some(now + MACHINES_EVERY);
        }
        due
    }

    /// As if the person's machines were due to be asked at the next look.
    #[cfg(test)]
    pub(super) fn machines_due_now(&self) {
        self.closing.lock().machines_next = Some(std::time::Instant::now());
    }

    /// Has each of the person's machines Desk reaches close its finished
    /// sessions, for the main overseer at Act fully with `close_finished`
    /// on ([`super::relay::FINISHED_CLOSE`]): no boss there looks at them.
    /// Each one closed is said in its next update; one a machine left open
    /// is in the hub's log.
    async fn close_finished_on_machines(&self, service: &Arc<AgentService>, o: &Oversight) {
        let boss = service.agent_id.as_str();
        let fully = self.level_now(boss, o).0 == Level::Full;
        if o.scope != Scope::Ungrouped || !o.work.close_finished || !fully || !self.relaying() {
            return;
        }
        let machines = match self.persons_machines(boss).await {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, "the person's machines weren't read for their finished sessions");
                return;
            }
        };
        let ceiling = self.ceiling_now(boss, o);
        let input = json!({ "reason": MACHINE_FINISHED });
        let asks = machines
            .into_iter()
            .filter(|(_, reached)| *reached)
            .map(|(machine, _)| {
                let (ceiling, input) = (&ceiling, input.clone());
                async move {
                    let answer = self
                        .relay(
                            &machine,
                            super::relay::FINISHED_CLOSE,
                            TOOL,
                            input,
                            boss,
                            ceiling,
                        )
                        .await;
                    (machine, answer)
                }
            });
        for (machine, answer) in futures::future::join_all(asks).await {
            let body = match answer {
                Ok(a) if a.status == super::served::ServedStatus::Ok => a.body,
                Ok(a) => {
                    tracing::debug!(%machine, body = %a.body, "a machine didn't close its finished sessions");
                    continue;
                }
                Err(e) => {
                    tracing::debug!(%machine, error = %e, "a machine wasn't asked to close its finished sessions");
                    continue;
                }
            };
            let listed = |key: &str, kind: ClosedKind| {
                body[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| {
                        let id = s["session_id"].as_str()?.parse::<Uuid>().ok()?;
                        let name = s["name"].as_str().unwrap_or_default().to_string();
                        let why = match kind {
                            ClosedKind::Closed => format!("it sat a day at rest on {machine}"),
                            _ => s["why"].as_str().unwrap_or_default().to_string(),
                        };
                        Some((id, name, why, kind))
                    })
                    .collect::<Vec<_>>()
            };
            let said = listed("closed", ClosedKind::Closed)
                .into_iter()
                .chain(listed("kept_open", ClosedKind::KeptOpen));
            for (id, name, why, kind) in said {
                tracing::info!(%machine, session = %id, %boss, %name, %why, ?kind, "a boss looked at a finished session on a machine");
                let what = match kind {
                    ClosedKind::Closed => format!("{ON_A_MACHINE}closed"),
                    _ => format!("{ON_A_MACHINE}open"),
                };
                self.note_once(
                    boss,
                    id,
                    &what,
                    kind,
                    ClosedSession {
                        session_id: format!("{machine}/{id}"),
                        name,
                        why: Some(why),
                        decision_id: None,
                        undo: None,
                        suggestion_id: None,
                    },
                );
            }
        }
    }

    /// The sessions here whose work is finished, for `by`, the home's main
    /// overseer at Act fully ([`super::relay::FINISHED_CLOSE`]): each at rest
    /// a day with nothing asked, the person in none of them lately nor at
    /// its wheel, and no other boss running it.
    pub(super) fn finished_here(&self, by: &By) -> Vec<SessionView> {
        let now = Utc::now();
        let settle = *self.close_settle.lock();
        let a_day = self.a_day();
        let hands_off = chrono::Duration::hours(HANDS_OFF_HOURS);
        self.desk
            .list()
            .into_iter()
            .filter(|v| {
                v.state != SessionState::Closed
                    && at_rest(v, now, settle)
                    && now - v.updated_at >= a_day
                    && self
                        .desk
                        .person_input_at(v.id)
                        .is_none_or(|at| now - at >= a_day)
                    && !self.person_in_for(v.id, now - hands_off, chrono::Duration::zero())
                    && self.desk.may_end_finished(v.id, Some(by))
            })
            .collect()
    }

    /// Closes `v`, one [`Self::finished_here`] found, as its closer's own
    /// close is, never one whose close the person undid, so one with work
    /// in its folder, or anything else that would hold it, stays open; what
    /// came of it is kept for the home ([`Self::said_here`]).
    pub(super) async fn close_finished_one(&self, v: &SessionView, by: By) {
        let order = super::assignments::Order {
            finished: true,
            unrecorded: true,
            ..Default::default()
        };
        let closed = match self.desk.store().close_undone(v.id).await {
            Ok(false) => {
                let close = Action::Close {
                    session: v.id,
                    asked: false,
                };
                Box::pin(self.perform_with(&close, by, &order)).await
            }
            Ok(true) => Err("the person undid its close".to_string()),
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "whether a close of a session was undone couldn't be read; it isn't closed");
                Err("whether the person undid its close couldn't be read".to_string())
            }
        };
        let mut one = json!({ "session_id": v.id.to_string(), "name": v.label() });
        if let Err(why) = &closed {
            one["why"] = json!(why);
        }
        self.closing.lock().said_here.push((closed.is_ok(), one));
    }

    /// What the closes of finished sessions here came to since the home was
    /// last told, taken: those closed, and those that stayed open and why.
    pub(super) fn said_here(&self) -> Value {
        let said = std::mem::take(&mut self.closing.lock().said_here);
        let (closed, kept_open): (Vec<_>, Vec<_>) = said.into_iter().partition(|(c, _)| *c);
        let only = |l: Vec<(bool, Value)>| l.into_iter().map(|(_, v)| v).collect::<Vec<_>>();
        json!({ "closed": only(closed), "kept_open": only(kept_open) })
    }

    /// Looks at `v`, one `service` runs, and does `what` when its work is
    /// done and nothing would be lost; one that `asks` the person something
    /// has that cleared instead, once its work makes it moot.
    async fn look_at_done(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        v: &SessionView,
        what: Do,
        asks: bool,
    ) {
        let now = Utc::now();
        let boss = service.agent_id.as_str();
        // The person in it lately, or at its wheel: theirs.
        let hands_off = chrono::Duration::hours(HANDS_OFF_HOURS);
        if self.person_in_for(v.id, now - hands_off, self.answer_gap(o)) {
            self.kept_open(
                boss,
                v,
                "the person typed into it or held it in the last 2 hours",
            );
            return;
        }
        // Stopped, or Desk started again since: what the person typed in it
        // is no longer known, so it rests the whole while first.
        if !v.live && now - v.updated_at < hands_off {
            self.kept_open(boss, v, "it isn't running and changed under 2 hours ago, so whether the person typed into it isn't known yet");
            return;
        }
        // The person reopened it after a close: theirs to close.
        match self.desk.store().close_undone(v.id).await {
            Ok(false) => {}
            Ok(true) => {
                self.kept_open(boss, v, "the person undid its close");
                return;
            }
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "whether a close of a session was undone couldn't be read; it isn't closed");
                return;
            }
        }
        let tickets: Vec<TicketState> = match self.desk.store().session_tickets(v.id).await {
            Ok(t) => t.into_iter().map(|t| t.state).collect(),
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "a session's tickets couldn't be read; it isn't closed");
                return;
            }
        };
        let of = match self.started_for(v.id).await {
            Ok(of) => of,
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "what a session was started for couldn't be read; it isn't closed");
                return;
            }
        };
        let (why, pull, pulls) = match &of {
            Some(_) if tickets.iter().any(still_open) => (None, None, Vec::new()),
            Some(of) => {
                let pull = self.pull_for(service, of).await;
                (pull_finished(of, pull.as_ref()), pull, Vec::new())
            }
            None => {
                // A word kept from before the hub started again counts only
                // once the session rested the hands-off while: what the
                // person typed in it before then isn't known.
                let rest = self.closing.lock().restart_rest.unwrap_or(hands_off);
                let said = match self.said_of(v).await {
                    Some((_, true)) if now - v.updated_at < rest => {
                        self.kept_open(boss, v, "its boss said its work is done before the hub started again; it rests 2 hours first, as what the person typed in it before then isn't known");
                        None
                    }
                    Some((why, _)) => Some(why),
                    None => None,
                };
                let a_day = self.a_day();
                let idle = now - v.updated_at >= a_day
                    && self
                        .desk
                        .person_input_at(v.id)
                        .is_none_or(|at| now - at >= a_day);
                let pulls = self.pulls_of(service, v).await;
                (
                    finished(&tickets, &pulls, said.as_deref(), idle),
                    None,
                    pulls,
                )
            }
        };
        // A fix, or a session's own work, a newer session carries now.
        let why = match why {
            None if !matches!(of, Some(StartedFor::Review(_)))
                && !tickets.iter().any(still_open)
                && self.superseded(v.id).await =>
            {
                Some(Finished::Superseded)
            }
            why => why,
        };
        let Some(why) = why else {
            let not = not_finished_why(&tickets, of.as_ref(), pull.as_ref(), &pulls);
            self.kept_open(boss, v, &not);
            return;
        };
        let (open, kept) = self.left_behind(service, v, of.as_ref()).await;
        // The newer session carries its pull requests with its ticket.
        let open = match why {
            Finished::Superseded => Vec::new(),
            _ => open,
        };
        if let Some(n) = open.first() {
            self.kept_open(boss, v, &format!("its PR #{n} is still open"));
            return;
        }
        // Looked at again just now: still where it was.
        let still = self.desk.view(v.id).is_ok_and(|now_v| {
            now_v.prompts == v.prompts
                && now_v.state == v.state
                && super::close_asked::kept_open(&now_v).is_none()
        }) && !self.person_in_for(v.id, Utc::now() - hands_off, self.answer_gap(o));
        if !still {
            return;
        }
        // What it asks is moot only once nothing it holds would be lost.
        if asks {
            match &kept {
                None if why.moots() => self.clear_moot(service, v, &why).await,
                None => {
                    self.kept_open(
                        boss,
                        v,
                        "it asks the person something, and only its own word says its work is done",
                    );
                }
                Some(k) => {
                    self.kept_open(
                        boss,
                        v,
                        &format!("it asks the person something, and its folder holds work ({k})"),
                    );
                }
            }
            return;
        }
        let name = v.label().to_string();
        let session = ClosedSession {
            session_id: v.id.to_string(),
            name: name.clone(),
            why: workforce_desk::decision::clause(&why.why()),
            decision_id: None,
            undo: None,
            suggestion_id: None,
        };
        if let Some(kept) = kept {
            self.kept_open(boss, v, &format!("its folder holds work ({kept})"));
            self.note_once(
                boss,
                v.id,
                "open",
                ClosedKind::KeptOpen,
                ClosedSession {
                    why: Some(kept),
                    ..session
                },
            );
            return;
        }
        let action = Action::Close {
            session: v.id,
            asked: false,
        };
        let by = By::manager(boss, &name_of(service), &why.why());
        match what {
            Do::Close => {
                // Desk is done with a review whose work is: nothing is left
                // to record that would hold it open.
                if of
                    .as_ref()
                    .and_then(StartedFor::review)
                    .is_some_and(|l| !l.settled)
                {
                    self.settle_review(v.id).await;
                }
                let finished = super::assignments::Order {
                    finished: true,
                    ..Default::default()
                };
                match Box::pin(self.perform_with(&action, by, &finished)).await {
                    Ok(done) => {
                        tracing::info!(session = %v.id, %boss, %done, "a boss closed a finished session");
                        self.closing.lock().said_done.remove(&v.id);
                    }
                    Err(refused) => {
                        tracing::info!(session = %v.id, %boss, %refused, "a finished session couldn't be closed");
                        // Still stopping, it closes once it has: not left open.
                        if self
                            .desk
                            .view(v.id)
                            .map_or(true, |now_v| now_v.state != v.state)
                        {
                            return;
                        }
                        self.note_once(
                            boss,
                            v.id,
                            "refused",
                            ClosedKind::KeptOpen,
                            ClosedSession {
                                why: Some(workforce_desk::crew::words(
                                    &refused,
                                    workforce_desk::decision::WHY_WORDS,
                                )),
                                ..session
                            },
                        );
                    }
                }
            }
            Do::Suggest => {
                if self.closing.lock().told.contains(&(v.id, "suggest".into()))
                    || self.close_suggested(v.id).await
                {
                    return;
                }
                let input = json!({ "session_id": v.id.to_string() });
                match self.suggest(TOOL, &input, &action, &by).await {
                    Ok(s) => {
                        // A classic boss's update carries it; one that runs
                        // as one conversation had it posted as it was made.
                        if self.runs_classic(boss) {
                            self.quiet_made
                                .lock()
                                .entry(boss.to_string())
                                .or_default()
                                .push((
                                    Utc::now(),
                                    MentionedSuggestion {
                                        id: s.id.clone(),
                                        text: s.text.clone(),
                                        state: s.state,
                                    },
                                ));
                        }
                        self.note_once(
                            boss,
                            v.id,
                            "suggest",
                            ClosedKind::Suggested,
                            ClosedSession {
                                suggestion_id: Some(s.id),
                                ..session
                            },
                        );
                    }
                    Err(e) => {
                        tracing::info!(session = %v.id, %boss, error = %e, "suggesting a finished session be closed failed")
                    }
                }
            }
        }
    }

    /// Why `boss` may not close `v` now, whichever way its close came (its
    /// sweep, or its own call when the person asked it to close what is
    /// finished): still at work, asking, waiting on the person, the
    /// person's now, or with work in its folder a close would leave behind.
    /// None: it may. Whether it is the boss's to close at all (it started
    /// it or was handed it) is Desk's to say, as it ends it.
    pub(super) async fn close_held(&self, v: &SessionView, boss: &str) -> Option<String> {
        if super::close_asked::in_other_terminal(v) {
            return Some("It runs in another terminal, so it's the person's to close.".into());
        }
        // A boss served here from the person's home has no service of its
        // own here: what this engine reads alone holds its close.
        let overseer = self.overseer_named(boss);
        if overseer.is_none() && !workforce_desk::grant::is_served(boss) {
            return Some("No boss runs it now.".into());
        }
        let o = overseer
            .as_ref()
            .map(|(_, o)| o.clone())
            .unwrap_or_default();
        // A review stays open until Desk is done with it: its verdict
        // recorded, or the head it read moved on.
        let of = match self.started_for(v.id).await {
            Ok(of) => of,
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "what a session was started for couldn't be read; it isn't closed");
                return Some(
                    "What it was started for couldn't be read, so it stays open for now.".into(),
                );
            }
        };
        // Its verdict recorded, or its pull request merged, closed or moved
        // past the head it read: Desk is done with it.
        if let Some(of) = of.as_ref().filter(|of| {
            of.review()
                .is_some_and(|l| l.head_sha.is_some() && !l.settled)
        }) {
            let pull = match &overseer {
                Some((service, _)) => self.pull_for(service, of).await,
                None => None,
            };
            match pull_finished(of, pull.as_ref()) {
                Some(_) => self.settle_review(v.id).await,
                None => return Some(
                    "Its review isn't recorded yet: it stays open until Desk records it, or its pull request moves past the head it read."
                        .into(),
                ),
            }
        }
        // At Act fully a request the boss decides itself is cancelled as it
        // closes ([`Self::cancel_to_close`]); Desk refuses any other.
        let cancels =
            v.pending.is_some() && overseer.is_some() && self.level_now(boss, &o).0 == Level::Full;
        if v.asked.is_some() || v.state == SessionState::Asking {
            return Some(
                "It's asking something of its own: that's the person's to answer before it is closed."
                    .into(),
            );
        }
        if v.pending.is_some() && !cancels {
            return Some(
                "It's asking something: answer it, or ask the person, before it is closed.".into(),
            );
        }
        if matches!(v.state, SessionState::Starting | SessionState::Working)
            || (v.state == SessionState::Blocked && !cancels)
        {
            return Some("It's still working: it is closed only once its turn has ended.".into());
        }
        match self.hold_on(v.id).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Some(
                    "It's held on the person's directive: it stays open until its hold ends."
                        .into(),
                )
            }
            Err(why) => return Some(why),
        }
        // Rested first, as the closer's own: what it did is seen.
        if !cancels && !at_rest(v, Utc::now(), *self.close_settle.lock()) {
            return Some(format!(
                "Its turn ended under {} minutes ago: it is closed once it has rested.",
                self.close_settle.lock().num_minutes().max(1)
            ));
        }
        let now = chrono::Duration::minutes(workforce_desk::charge::PERSON_NOW_MINUTES);
        if self.person_in_for(v.id, Utc::now() - now, self.answer_gap(&o)) {
            return Some("The person is in it now, so it's theirs to close.".into());
        }
        match self.desk.store().items_not_closed(None).await {
            Ok(items) if items.iter().any(|i| i.session == Some(v.id)) => {
                return Some(
                    "It waits on the person for something: it stays open until that's answered."
                        .into(),
                )
            }
            Ok(_) => {}
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "the open items couldn't be read; the session isn't closed");
                return Some(
                    "What waits on the person couldn't be read, so it stays open for now.".into(),
                );
            }
        }
        // Work it was given still open is work left.
        match self.desk.store().session_tickets(v.id).await {
            Ok(t) if t.iter().any(|t| still_open(&t.state)) => {
                return Some("Its ticket is still open: it stays open until that's done.".into())
            }
            Ok(_) => {}
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "a session's tickets couldn't be read; it isn't closed");
                return Some("Its tickets couldn't be read, so it stays open for now.".into());
            }
        }
        let (open, kept) = match &overseer {
            Some((service, _)) => self.left_behind(service, v, of.as_ref()).await,
            None => (Vec::new(), held(&folder(&v.cwd).await, &[])),
        };
        // A newer session carries its ticket, and its pull requests with it.
        let open = match self.superseded(v.id).await {
            true => Vec::new(),
            false => open,
        };
        if let Some(n) = open.first() {
            return Some(format!(
                "Its PR #{n} is still open: it stays open until that's merged or closed."
            ));
        }
        kept.map(|kept| format!("It stays open ({kept}): nothing is closed that would lose work."))
    }

    /// Whether a newer session now holds a ticket `session` was on: never
    /// one started to review its pull request, which carries no work.
    pub(crate) async fn superseded(&self, session: Uuid) -> bool {
        let tickets = self
            .desk
            .store()
            .linked_tickets(&[session])
            .await
            .unwrap_or_default();
        let newer = tickets.iter().filter_map(|t| {
            let a = t.assignee.as_ref()?;
            (!matches!(t.state, TicketState::Done | TicketState::Dropped)
                && a.kind == workforce_desk::crew::PartyKind::Session
                && a.id != session.to_string())
            .then_some(a.id.as_str())
        });
        for other in newer {
            let reviews = match other.parse::<Uuid>() {
                Ok(id) => !matches!(self.desk.store().pr_review_of(id).await, Ok(None)),
                Err(_) => false,
            };
            if !reviews {
                return true;
            }
        }
        false
    }

    /// The plan watch's bookkeeping for `boss`'s plan `tickets`, before it
    /// fills its slots: each session it runs whose ticket is done or
    /// dropped and that rests with nothing open (no request, no line
    /// message on its way) is closed, and so is each a newer session took
    /// its ticket from. One of those with work in its folder is named in
    /// Activity, once, and never closed.
    pub(super) async fn close_plan_finished(
        &self,
        tickets: &[workforce_desk::plan::PlanTicket],
        service: &Arc<AgentService>,
    ) {
        let boss = service.agent_id.as_str();
        let current: HashSet<String> = tickets.iter().filter_map(|t| t.session.clone()).collect();
        let finished = tickets
            .iter()
            .filter(|t| matches!(t.state, TicketState::Done | TicketState::Dropped))
            .filter_map(|t| t.session.as_deref()?.parse::<Uuid>().ok());
        let plan_ids: HashSet<Uuid> = tickets.iter().map(|t| t.id).collect();
        let mut superseded = Vec::new();
        for c in self.desk.charges().into_iter().filter(|c| c.boss == boss) {
            if current.contains(&c.session.to_string()) {
                continue;
            }
            let on_plan = self
                .desk
                .store()
                .linked_tickets(&[c.session])
                .await
                .is_ok_and(|ts| ts.iter().any(|t| plan_ids.contains(&t.id)));
            if on_plan && self.superseded(c.session).await {
                superseded.push(c.session);
            }
        }
        for id in finished.chain(superseded.iter().copied()) {
            let Ok(v) = self.desk.view(id) else {
                continue;
            };
            if !self
                .desk
                .charge_of(id)
                .is_some_and(|c| c.live() && c.boss == boss)
                || !matches!(v.state, SessionState::Idle | SessionState::Done)
                || v.pending.is_some()
                || v.asked.is_some()
                || self.line_on_its_way(id).await
            {
                continue;
            }
            let name = v.label().to_string();
            if superseded.contains(&id) {
                if let workspace::Workspace::Repo(r) = workspace::workspace_of(&v.cwd).await {
                    if !r.uncommitted.is_empty() {
                        if self.closing.lock().told.insert((id, "superseded".into())) {
                            let e = workforce_desk::crew::Event::new(
                                workforce_desk::crew::Kind::Told,
                                workforce_desk::crew::Party::manager(boss, &name_of(service)),
                                Some(workforce_desk::crew::Party::session(&v)),
                                format!(
                                    "kept {name} open: a newer session has its ticket, and its folder has {} uncommitted file(s) for that session to check",
                                    r.uncommitted.len()
                                ),
                            );
                            self.desk.note(e);
                        }
                        continue;
                    }
                }
            }
            let why = match superseded.contains(&id) {
                true => "A newer session has its ticket.",
                false => "Its ticket is done.",
            };
            let by = By::manager(boss, &name_of(service), why);
            match self
                .perform(
                    &Action::Close {
                        session: id,
                        asked: false,
                    },
                    by,
                )
                .await
            {
                Ok(done) => {
                    tracing::info!(session = %id, %boss, %done, "the plan watch closed a session")
                }
                Err(why) => {
                    self.kept_open(
                        boss,
                        &v,
                        &format!("the plan watch's close was refused: {why}"),
                    );
                }
            }
        }
    }

    /// Whether a message to `session` on its line is still on its way.
    async fn line_on_its_way(&self, session: Uuid) -> bool {
        use workforce_desk::line::Delivery;
        self.desk
            .line_thread(session, None, None)
            .await
            .map_or(true, |ms| {
                ms.iter().any(|m| {
                    m.to_session() == Some(session)
                        && matches!(
                            m.delivery,
                            Delivery::Queued | Delivery::Handed | Delivery::Held
                        )
                })
            })
    }

    /// Cancels what `v` asks that `by`, its boss acting fully, decides
    /// itself, so it closes: each cancel kept as its decision. Desk's
    /// refusal, in its words, for anything else.
    pub(super) async fn cancel_to_close(&self, v: &SessionView, by: &By) -> Result<(), String> {
        if v.pending.is_none() {
            return Ok(());
        }
        let cancelled = self
            .desk
            .cancel_boss_pending(v.id, by)
            .await
            .map_err(|e| e.to_string())?;
        let name = v.label().to_string();
        for approval in cancelled {
            let what = format!("cancelled {name}'s request to close it");
            let why = by.reason.as_deref().unwrap_or("Its work is done.");
            let mut d = BossDecision::new(&by.party.id, Need::Approval, &what, why, Decided::Own)
                .briefly(&what, None);
            d.session = Some(v.id);
            d.need_ref = Some(approval.to_string());
            self.record(&mut d).await;
        }
        Ok(())
    }

    /// What closing `v`, started for `of`, leaves behind, read as
    /// `service`: its pull requests still open (its account's, and the one
    /// it was started to fix or merge; never one it reviews), and why its
    /// folder keeps it open ([`held`]), its merged ones' heads counting as
    /// pushed.
    pub(super) async fn left_behind(
        &self,
        service: &Arc<AgentService>,
        v: &SessionView,
        of: Option<&StartedFor>,
    ) -> (Vec<u64>, Option<String>) {
        let named = self.pulls_of(service, v).await;
        let linked = match of {
            Some(of) => self.pull_for(service, of).await,
            None => None,
        };
        let open = match of {
            Some(StartedFor::Review(_)) => Vec::new(),
            _ => {
                let mut open: Vec<u64> = named
                    .iter()
                    .filter_map(|(n, p)| p.as_ref().filter(|p| p.open).map(|_| *n))
                    .chain(linked.iter().filter(|p| p.open).map(|p| p.number))
                    .collect();
                open.sort_unstable();
                open.dedup();
                open
            }
        };
        let merged = merged_heads(
            named
                .iter()
                .filter_map(|(_, p)| p.as_ref())
                .chain(linked.as_ref()),
        );
        // What a review wrote in the worktree Desk made it read in, and
        // never committed, is its report: filed away as the worktree goes
        // ([`super::review::drop_worktree`]), never work left behind.
        let own_worktree = match of {
            Some(StartedFor::Review(l)) => l
                .head_sha
                .as_deref()
                .is_some_and(|h| super::review::made_for(&v.cwd, &l.pr, h)),
            _ => false,
        };
        let f = match own_worktree {
            true => workspace::tracked_folder(&v.cwd).await,
            false => folder(&v.cwd).await,
        };
        (open, held(&f, &merged))
    }

    /// The pull request `session` was started for, as Desk linked it.
    pub(crate) async fn started_for(&self, session: Uuid) -> eyre::Result<Option<StartedFor>> {
        let store = self.desk.store();
        Ok(match store.pr_review_of(session).await? {
            Some(mut l) => {
                // A verdict its boss recorded itself (`crew.record_review`)
                // of a review no plan waits on is its review done; a plan's
                // is the plan watch's to record, which tells the plan.
                if !l.recorded && l.for_session.is_none() {
                    if let Some(head) = l.head_sha.as_deref() {
                        l.recorded = store.pr_review_by(session, &l.pr, head).await?.is_some();
                    }
                }
                Some(StartedFor::Review(l))
            }
            None => store.session_pull_of(session).await?.map(StartedFor::Work),
        })
    }

    /// The pull request `of` names, as GitHub says it now; none when it
    /// couldn't be read.
    async fn pull_for(&self, service: &Arc<AgentService>, of: &StartedFor) -> Option<Pull> {
        self.pull(service, &full_name(of.pr()), of.number()).await
    }

    /// Clears what `v`, a session `service`'s boss started, still asks the
    /// person now its work is done (`why`): each of its boss's open
    /// questions about it closed as the boss's and set aside on the line,
    /// and its own question dismissed, so it closes the look after. Nothing
    /// is cleared while one of them is an order, a promise, a to-do or the
    /// person's own to settle.
    async fn clear_moot(&self, service: &Arc<AgentService>, v: &SessionView, why: &Finished) {
        let boss = service.agent_id.as_str();
        let store = self.desk.store();
        let items: Vec<_> = match store.items_not_closed(Some(boss)).await {
            Ok(items) => items
                .into_iter()
                .filter(|i| i.session == Some(v.id))
                .collect(),
            Err(e) => {
                tracing::info!(session = %v.id, error = %format!("{e:#}"), "the open items couldn't be read; a finished session's question stays");
                return;
            }
        };
        if !items.iter().all(|i| {
            matches!(i.kind, OpenKind::Ask | OpenKind::Confirm)
                && !super::items::persons_own(&i.dedupe_key)
        }) {
            self.kept_open(
                boss,
                v,
                "what waits on the person about it is an order, a promise, a to-do or theirs to settle",
            );
            return;
        }
        let moot = format!("It no longer applies: {}", why.why());
        for i in &items {
            if let Err(e) = store.item_close(i.id, ClosedBy::Boss, &moot).await {
                tracing::info!(session = %v.id, item = %i.id, error = %format!("{e:#}"), "a finished session's question wasn't cleared");
                return;
            }
            if let Some(ask) = i.line_message {
                if let Err(e) = self.desk.line_dismiss(ask).await {
                    tracing::info!(session = %v.id, item = %i.id, error = ?e, "a finished session's question wasn't set aside");
                }
            }
        }
        if v.state == SessionState::Asking {
            let by = By::manager(boss, &name_of(service), &why.why());
            if let Err(e) = self.desk.dismiss_asked(v.id, Some(by)) {
                tracing::info!(session = %v.id, error = %e, "what a finished session asked wasn't dismissed");
                return;
            }
        }
        tracing::info!(session = %v.id, %boss, items = items.len(), "a boss cleared a finished session's moot question");
    }

    /// What closing `v` would leave, as the person reads it before they
    /// close it: `known`, with its open pull requests (read as the overseer
    /// of its scope, when it has one) and its folder's work.
    pub(super) async fn what_closing_leaves(
        &self,
        v: &SessionView,
        known: workforce_desk::Closing,
    ) -> workforce_desk::Closing {
        let (pulls, changes) = match self.overseer_of_session(v.id) {
            Some((service, _)) => {
                let of = self.started_for(v.id).await.ok().flatten();
                self.left_behind(&service, v, of.as_ref()).await
            }
            None => (Vec::new(), held(&folder(&v.cwd).await, &[])),
        };
        workforce_desk::Closing {
            pulls,
            changes,
            ..known
        }
    }

    /// Says in the hub's log why `boss` keeps `v`, a session at rest that it
    /// started or was handed, open: once a session and reason, never every
    /// look, so why one stays is there to read next time. Whether it was
    /// said now.
    pub(super) fn kept_open(&self, boss: &str, v: &SessionView, why: &str) -> bool {
        let first = self
            .closing
            .lock()
            .told
            .insert((v.id, format!("log:{why}")));
        if first {
            tracing::info!(session = %v.id, name = %v.label(), %boss, %why, "a boss keeps a session open");
        }
        first
    }

    /// Whether why `session` is kept open was said in the log as `why`.
    #[cfg(test)]
    pub(super) fn kept_said(&self, session: Uuid, why: &str) -> bool {
        self.closing
            .lock()
            .told
            .contains(&(session, format!("log:{why}")))
    }

    /// Notes `s` for `boss`'s next update, once for `session` and `what`.
    fn note_once(&self, boss: &str, session: Uuid, what: &str, kind: ClosedKind, s: ClosedSession) {
        let classic = self.runs_classic(boss);
        let mut c = self.closing.lock();
        // Only a classic boss's updates say its closing notes.
        if !c.told.insert((session, what.to_string())) || !classic {
            return;
        }
        c.notes
            .entry(boss.to_string())
            .or_default()
            .push((Utc::now(), kind, s));
    }

    /// Whether closing `session` was suggested already: open still, or
    /// answered (a dismissed one is the person's word to leave it).
    async fn close_suggested(&self, session: Uuid) -> bool {
        let id = session.to_string();
        self.desk
            .store()
            .suggestions(200)
            .await
            .unwrap_or_default()
            .iter()
            .any(|s| {
                s.action["tool"] == TOOL
                    && s.action["input"]["session_id"] == Value::String(id.clone())
            })
    }

    /// The pull requests `v`'s account names, each as GitHub says now
    /// (none where it couldn't be read).
    pub(super) async fn pulls_of(
        &self,
        service: &Arc<AgentService>,
        v: &SessionView,
    ) -> Vec<(u64, Option<Pull>)> {
        let account = match self.desk.session_account(v.id).await {
            Ok(Some(a)) => a,
            _ => return Vec::new(),
        };
        let refs: Vec<(String, Option<String>)> = account
            .done
            .iter()
            .flat_map(|d| &d.refs)
            .filter(|r| r.kind == RefKind::Pr)
            .map(|r| (r.id.clone(), r.url.clone()))
            .collect();
        if refs.is_empty() {
            return Vec::new();
        }
        let origin = origin_of(&v.cwd).await;
        let mut seen: Vec<(String, u64)> = Vec::new();
        for (id, url) in refs {
            if let Some(p) = pull_ref(&id, url.as_deref(), origin.as_deref()) {
                if !seen.contains(&p) {
                    seen.push(p);
                }
            }
        }
        let mut out = Vec::new();
        for (repo, n) in seen.into_iter().take(PULLS_MAX) {
            out.push((n, self.pull(service, &repo, n).await));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_closes_what_it_started_at_act_and_anything_else_only_at_act_fully() {
        use How::*;
        assert_eq!(what_to_do(Level::Act, Started), Some(Do::Close));
        for how in [Started, Handed, Taken] {
            assert_eq!(what_to_do(Level::Full, how), Some(Do::Close), "{how:?}");
            assert_eq!(
                what_to_do(Level::Suggest, how),
                Some(Do::Suggest),
                "{how:?}"
            );
            assert_eq!(
                what_to_do(Level::Watch, how),
                None,
                "{how:?}: it only looks"
            );
        }
        assert_eq!(what_to_do(Level::Act, Handed), Some(Do::Suggest));
        assert_eq!(what_to_do(Level::Act, Taken), Some(Do::Suggest));
    }

    #[test]
    fn each_finished_session_has_one_closer_whoever_started_it() {
        let id = Uuid::new_v4();
        let sarahs = Charge::new(id, "sarah", How::Taken, None);
        assert_eq!(closer_of("sarah", Some(&sarahs), false), Some(How::Taken));
        // Another boss runs it, here or served from another hub: its own.
        let served = Charge::new(id, "lattice/desk", How::Started, None);
        for charge in [&sarahs, &served] {
            assert_eq!(closer_of("mia", Some(charge), true), None, "{charge:?}");
        }
        // Never charged, or let go: its scope's overseer's alone.
        let mut let_go = sarahs.clone();
        let_go.released_at = Some(Utc::now());
        for charge in [None, Some(&let_go)] {
            assert_eq!(
                closer_of("mia", charge, true),
                Some(How::Handed),
                "{charge:?}"
            );
            assert_eq!(closer_of("sarah", charge, false), None, "{charge:?}");
        }
    }

    #[test]
    fn a_session_whose_cli_ended_in_a_terminal_rests_and_one_running_there_doesnt() {
        use super::super::close_asked::tests::view;
        use workforce_desk::model::Origin;
        let now = Utc::now();
        let mut terminal = view(SessionState::Stopped, false);
        terminal.terminal_id = Some(Uuid::new_v4());
        assert!(rested(&terminal, now, SETTLE), "its CLI ended there");
        terminal.state = SessionState::Done;
        assert!(
            !rested(&terminal, now, SETTLE),
            "not yet taken back since the hub started"
        );
        terminal.live = true;
        assert!(
            !rested(&terminal, now, SETTLE),
            "its CLI runs in their terminal"
        );
        let mut other = view(SessionState::Stopped, false);
        other.origin = Origin::External;
        assert!(rested(&other, now, SETTLE), "gone from the other terminal");
        other.state = SessionState::Done;
        assert!(!rested(&other, now, SETTLE), "it may still run there");
    }

    fn pull(open: bool, merged: bool) -> Option<Pull> {
        Some(Pull {
            open,
            merged,
            head: Some("abc".into()),
            ..Default::default()
        })
    }

    #[test]
    fn done_is_its_pr_merged_its_tickets_done_its_word_or_a_day_with_nothing_open() {
        use TicketState::*;
        assert_eq!(
            finished(&[], &[(12, pull(false, true))], None, false),
            Some(Finished::Merged(12))
        );
        assert_eq!(
            finished(&[Done, Dropped], &[], None, false),
            Some(Finished::Ticket)
        );
        assert_eq!(
            finished(&[], &[], Some("the fix shipped"), false),
            Some(Finished::Said("the fix shipped".into()))
        );
        assert_eq!(finished(&[], &[], None, true), Some(Finished::Idle));
        assert_eq!(
            finished(&[], &[], None, false),
            None,
            "nothing says it's done"
        );
        // Anything open is work left, whatever else is done.
        assert_eq!(finished(&[Done, Review], &[], Some("done"), true), None);
        assert_eq!(
            finished(
                &[Done],
                &[(3, pull(false, true)), (4, pull(true, false))],
                None,
                true
            ),
            None
        );
        // A pull request closed unmerged isn't its work merged; one GitHub
        // couldn't say leaves the rest to decide.
        assert_eq!(finished(&[], &[(5, pull(false, false))], None, false), None);
        assert_eq!(
            finished(&[Done], &[(6, None)], None, false),
            Some(Finished::Ticket)
        );
        assert_eq!(finished(&[], &[(6, None)], None, false), None);
        assert_eq!(finished(&[], &[(6, None)], Some("done"), true), None);
        assert_eq!(
            finished(&[], &[(6, None), (7, pull(false, true))], None, true),
            Some(Finished::Merged(7))
        );
    }

    fn review(head: &str, recorded: bool) -> StartedFor {
        StartedFor::Review(ReviewLink {
            session: Uuid::nil(),
            boss: "desk".into(),
            pr: PrRef::new("acme", "web", 7),
            head_sha: Some(head.into()),
            for_session: None,
            settled: recorded,
            recorded,
        })
    }

    #[test]
    fn work_started_for_a_pull_request_is_done_once_its_review_is_recorded_or_it_merged_closed_or_moved(
    ) {
        let at = |head: &str, open: bool, merged: bool| Pull {
            open,
            merged,
            head: Some(head.into()),
            ..Default::default()
        };
        let fix = StartedFor::Work(PrRef::new("acme", "web", 7));
        assert_eq!(
            pull_finished(&review("abc", true), None),
            Some(Finished::Reviewed),
            "recorded, GitHub needn't say"
        );
        for of in [review("abc", false), fix.clone()] {
            assert_eq!(
                pull_finished(&of, Some(&at("abc", false, true))),
                Some(Finished::Merged(7))
            );
            assert_eq!(
                pull_finished(&of, Some(&at("abc", false, false))),
                Some(Finished::Closed(7))
            );
            assert_eq!(pull_finished(&of, Some(&at("abc", true, false))), None);
            assert_eq!(pull_finished(&of, None), None, "GitHub couldn't say");
        }
        assert_eq!(
            pull_finished(&review("abc", false), Some(&at("def", true, false))),
            Some(Finished::Moved(7)),
            "a review of a head it moved past"
        );
        assert_eq!(
            pull_finished(&fix, Some(&at("def", true, false))),
            None,
            "a fix moves its own head"
        );
        assert!(Finished::Merged(7).moots() && Finished::Reviewed.moots());
        assert!(!Finished::Idle.moots() && !Finished::Said("done".into()).moots());
    }

    #[test]
    fn why_a_session_is_kept_open_names_what_is_left() {
        use TicketState::*;
        let fix = StartedFor::Work(PrRef::new("acme", "web", 7));
        let open = Pull {
            open: true,
            head: Some("abc".into()),
            ..Default::default()
        };
        assert_eq!(
            not_finished_why(&[Doing], Some(&fix), Some(&open), &[]),
            "its ticket is still open"
        );
        assert_eq!(
            not_finished_why(&[], Some(&fix), Some(&open), &[]),
            "its PR #7 is still open"
        );
        assert_eq!(
            not_finished_why(&[], Some(&review("abc", false)), Some(&open), &[]),
            "no verdict of its review is recorded, and its PR #7 is still open at the head it read"
        );
        assert_eq!(
            not_finished_why(&[], Some(&fix), None, &[]),
            "GitHub couldn't say how its PR #7 stands"
        );
        assert_eq!(
            not_finished_why(&[], None, None, &[(3, pull(true, false))]),
            "its PR #3 is still open"
        );
        assert_eq!(
            not_finished_why(&[], None, None, &[(4, None)]),
            "GitHub couldn't say how its PR #4 stands"
        );
        assert!(
            not_finished_why(&[Done], None, None, &[]).starts_with("nothing says its work is done")
        );
    }

    #[test]
    fn its_why_reads_after_a_dash() {
        assert_eq!(Finished::Merged(12).why(), "Its PR #12 merged.");
        assert_eq!(
            workforce_desk::decision::clause(&Finished::Moved(12).why()).as_deref(),
            Some("its PR #12 moved past the head it reviewed")
        );
        assert_eq!(
            Finished::Said("The fix shipped.".into()).why(),
            "It finished its work: The fix shipped."
        );
        assert_eq!(Finished::Said(" ".into()).why(), "It finished its work.");
        assert_eq!(
            workforce_desk::decision::clause(&Finished::Idle.why()).as_deref(),
            Some("it sat a day with nothing left to do")
        );
    }
}
