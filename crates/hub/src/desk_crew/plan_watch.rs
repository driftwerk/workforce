//! Every plan its boss runs moves, or someone is told why not (the vellev
//! plan, 19 Nov: VEL-1 in Doing with no session; VEL-5, VEL-6 and VEL-8
//! ending their turns on "I'll report when CI finishes" with nothing to
//! wake them, their tickets left open so VEL-7 never started; the person
//! told nothing all afternoon).
//!
//! Each minute, with `[oversight.work] watch` on, every running plan a
//! boss above Watch runs is looked at, ticket by ticket. Only the tickets
//! it runs: one whose session the person runs by hand (not in this boss's
//! charge) is theirs and left alone, and one on a machine is left to what
//! the machine says (one Desk can't see is unknown, never gone).
//!
//! - **In Doing, its session gone** past `orphan_grace_minutes`: its boss
//!   puts it back in To do, and the plan starts it again, its new session
//!   told to check what is already done first. Its session not running
//!   (its process gone, or its turn failed): resumed with that note, as
//!   the boss's own `crew.resume` ([`CrewHub::gate`]: below where it
//!   acts, a suggestion). Stopped or closed by someone: they may want it
//!   so, so the person is asked, once.
//! - **Its session's turn ended waiting outside** (its CI, its pull
//!   request's merge, a scheduled run): what GitHub says of its pull
//!   requests is read again every few minutes. Its checks finished on its
//!   head, the session whose pull request it is is told the result, once a
//!   head and outcome, a restart between or not; one that only names it
//!   isn't, and with no session shown to own it none is ([`CrewHub::owns`]):
//!   its boss is, in its plan's turn, unless one is on record as told. Every one merged with its
//!   ticket still open, its boss is told so in a line of its plan's
//!   turn, once: whether that was the work (Done, and the close sweep
//!   closes the session and the next tickets start) or what is left is
//!   the boss's judgement, never this code's; a wait on a scheduled run is
//!   the boss's promise to check, not a session left open.
//! - **At Act fully, its pull request green** at a head no one reviewed:
//!   Desk starts its review itself, as its boss, in a worktree detached at
//!   that head ([`super::review::step`]); once the review's turn ends its
//!   verdict is recorded and the review closed. It is advice alone: the
//!   session whose work it is merges its pull request once its checks
//!   pass, whatever the review says, and changes it asked for are given to
//!   that session to make. A clean one it is told of too, once: the
//!   person's rules may have it wait on that.
//! - **A hold whose directive was withdrawn** is over, and its session told
//!   so once, with what it may do now ([`CrewHub::sweep_holds`]).
//! - **Nothing moved** for `stall_minutes` while a ticket is ready or in
//!   Doing and none works: the person is told once, in plain words, what
//!   is stuck and why. A plan whose goal the person agreed is its goal's
//!   check's instead ([`super::goal_check`]), which tells its boss alone,
//!   paused or not.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::oversight::{Level, Oversight, Scope};
use workforce_desk::board::TicketState;
use workforce_desk::charge::How;
use workforce_desk::crew::PartyKind;
use workforce_desk::hold_store::{Hold, Until};
use workforce_desk::merging::{self, Merging, HOLD_STANDS};
use workforce_desk::model::{Origin, SessionState};
use workforce_desk::open_item::{ClosedBy, NewItem, OpenItem, OpenKind};
use workforce_desk::open_item_store::Opened;
use workforce_desk::plan::PlanState;
use workforce_desk::{DeskError, PlanDetail, PlanTicketView};

use workforce_desk::plan::{PrRef, ReviewLink, ReviewOf};
use workforce_desk::update_cadence::Saying;
use workforce_desk::update_write::EventKind;

use super::actions::{Action, Gate, Target};
use super::github;
use super::github_seen::Pull;
use super::plan::Went;
use super::review::{self, short, Reviewing, Step, Unrecorded};
use super::workspace::{self, Workspace};
use super::{AgentService, CrewHub, FULL_SPEND_UNREAD};

/// What a session started again is told first.
pub(crate) const CHECK_FIRST: &str = "Your session ended while your ticket was still in Doing, and Desk started it again. Check what is already done first (your folder, branch, commits and pull requests) and carry on from there; don't redo it.";

/// What an item asking the person about a stopped ticket's session is
/// keyed by: `plan-stopped:{ticket}:{session}`.
const STOPPED_KEY: &str = "plan-stopped:";

/// What the person's to-do on a hold nothing asks them about is keyed by:
/// `unasked:{session}:{question}` ([`CrewHub::hold_unasked`]).
const UNASKED: &str = "unasked:";

fn unasked_key(h: &Hold) -> String {
    format!("{UNASKED}{}:{}", h.session, h.question)
}

/// Whether one of `items` asks the person about session `s`: one said to
/// them, never the watcher's mark of what it told a boss.
fn asked_of(items: &[OpenItem], s: Uuid) -> bool {
    items
        .iter()
        .any(|i| i.said() && super::items::asks_about(i, s))
}

/// What the watchdog did, once each, by what it was about.
#[derive(Default)]
pub(crate) struct Watch {
    done: HashSet<String>,
    /// What keeps each line to a plan's boss as said ([`Self::done`]), by
    /// its plan and words, till its turn went through or was dropped.
    saying: HashMap<(Uuid, String), Vec<String>>,
    /// How many times in a row each such line was dropped.
    dropped: HashMap<(Uuid, String), u32>,
    /// Each review Desk couldn't record yet, or whose clean verdict its
    /// work's session couldn't be told, by its session; and each hold that
    /// is over whose session couldn't be told, by its question: till what
    /// it is kept for is kept.
    unrecorded: HashMap<Uuid, Tried>,
    /// Why each try in [`Self::unrecorded`] was counted, when and where.
    #[cfg(test)]
    why_tried: HashMap<Uuid, Vec<String>>,
    /// How many looks at the plans finished.
    #[cfg(test)]
    pub(super) looks: u64,
}

/// How often Desk tried to do something in vain.
#[derive(Debug, Clone, Copy)]
struct Tried {
    times: u32,
    /// When it tries again.
    again: std::time::Instant,
    /// Given up on, and left to its boss or the person: only keeping that
    /// Desk is done with it is left.
    left: bool,
}

/// Why Desk hasn't told a session something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Untold {
    /// It waits on the person: something they are asked about it is open,
    /// or they drive it; or on Act fully, chosen, being in force again.
    /// However long that takes, no try is spent on it.
    Person(&'static str),
    /// It couldn't be: tried again a few times ([`RECORD_TRIES`]).
    Failed(String),
}

impl std::fmt::Display for Untold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Person(why) => why,
            Self::Failed(why) => why,
        })
    }
}

impl From<String> for Untold {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl Watch {
    /// Whether anything done opens with `with`.
    fn any(&self, with: &str) -> bool {
        self.done.iter().any(|k| k.starts_with(with))
    }

    /// How many times what is known by `id` ([`Self::unrecorded`]) failed.
    #[cfg(test)]
    pub(super) fn tries(&self, id: Uuid) -> u32 {
        self.unrecorded.get(&id).map_or(0, |t| t.times)
    }

    /// Why each try of `id` was counted, for a test that fails to print.
    #[cfg(test)]
    pub(super) fn why_tried(&self, id: Uuid) -> String {
        self.why_tried
            .get(&id)
            .map_or_else(String::new, |w| w.join("; "))
    }

    /// Whether `record` is kept, and how many lines are under way.
    #[cfg(test)]
    pub(super) fn keeps(&self, record: &str) -> (bool, usize) {
        (self.done.contains(record), self.saying.len())
    }

    /// How many times in a row plan `id`'s line that says `words` was
    /// dropped.
    #[cfg(test)]
    pub(super) fn times_dropped(&self, id: Uuid, words: &str) -> u32 {
        let of = self.dropped.iter();
        of.filter(|((plan, line), _)| *plan == id && line.contains(words))
            .map(|(_, times)| *times)
            .max()
            .unwrap_or(0)
    }
}

/// A line to a plan's boss, and what keeps it as said.
type Line = (String, Vec<String>);

/// The most a line that keeps being dropped waits to be said again, in
/// minutes.
const DROPPED_MOST: u32 = 15;

/// How many times Desk tries to record a review it can't, or to tell a
/// session what it waits on is over, before it tells the boss, once, and
/// leaves it to them.
const RECORD_TRIES: u32 = 5;

/// Where one of a plan's tickets stands, as the watchdog reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stands {
    /// Not the boss's to look after, or nothing to do.
    Fine,
    /// Its session is gone: put it back in To do.
    Gone(Uuid),
    /// Its session doesn't run: resume it.
    Down(Uuid),
    /// Its session was stopped or closed: ask the person.
    Stopped(Uuid, SessionState),
    /// Its session's turn ended with it in Doing or Review.
    Rests(Uuid),
    /// Its session works, or waits on a request.
    Busy,
}

/// The key that puts `ticket` back once each time its session went: its
/// time in Doing says which time, and it is let go of once the ticket is on
/// a session again.
fn back_key(ticket: &workforce_desk::board::Ticket) -> String {
    format!("back:{}:{}", ticket.id, ticket.state_at.timestamp_millis())
}

/// How the watchdog reads a ticket in Doing or Review whose session is
/// `session`: `view` is what Desk has of it (none, gone), `ours` whether
/// the boss runs it, `rested` whether it has been still for the grace.
pub(crate) fn stands(
    state: TicketState,
    session: Uuid,
    view: Option<&workforce_desk::model::SessionView>,
    ours: bool,
    rested: bool,
) -> Stands {
    if !ours || !matches!(state, TicketState::Doing | TicketState::Review) {
        return Stands::Fine;
    }
    let Some(v) = view else {
        return match (state, rested) {
            (TicketState::Doing, true) => Stands::Gone(session),
            _ => Stands::Fine,
        };
    };
    match v.state {
        SessionState::Working | SessionState::Starting | SessionState::Blocked => Stands::Busy,
        _ if v.pending.is_some() || v.asked.is_some() => Stands::Busy,
        SessionState::Stopped | SessionState::Closed if state == TicketState::Doing => match rested
        {
            true => Stands::Stopped(session, v.state),
            false => Stands::Fine,
        },
        SessionState::Stopped | SessionState::Closed => Stands::Fine,
        // Only one Desk runs, not one in another terminal: that is where
        // it goes on.
        _ if v.origin != Origin::Desk || v.terminal_id.is_some() => Stands::Fine,
        SessionState::Interrupted if state == TicketState::Doing && rested => Stands::Down(session),
        _ if !v.live && state == TicketState::Doing && rested => Stands::Down(session),
        SessionState::Done | SessionState::Idle if v.live => Stands::Rests(session),
        _ => Stands::Fine,
    }
}

/// What the watchdog says of a session resting on its pull requests: the
/// line to the session when its checks finished, or to its boss when
/// every one merged; none while any is pending or unread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Landed {
    /// Its checks on `head` finished: green, or `failed` failed.
    Checks { n: u64, head: String, failed: u64 },
    /// Every one merged, none open.
    Merged,
}

/// What landed of `pulls`, a resting session's pull requests as GitHub
/// last said: the first open one whose checks finished, else all merged.
pub(crate) fn landed(pulls: &[(u64, Option<Pull>)]) -> Option<Landed> {
    if pulls.is_empty() || pulls.iter().any(|(_, p)| p.is_none()) {
        return None;
    }
    let open: Vec<(u64, &Pull)> = pulls
        .iter()
        .filter_map(|(n, p)| p.as_ref().filter(|p| p.open).map(|p| (*n, p)))
        .collect();
    if !open.is_empty() {
        return open.into_iter().find_map(|(n, p)| {
            let head = p.head.clone()?;
            match p.checks.as_deref() {
                Some("success") => Some(Landed::Checks { n, head, failed: 0 }),
                Some("failure") => Some(Landed::Checks {
                    n,
                    head,
                    failed: p.failed.max(1),
                }),
                _ => None,
            }
        });
    }
    pulls
        .iter()
        .any(|(_, p)| p.as_ref().is_some_and(|p| p.merged))
        .then_some(Landed::Merged)
}

/// Pull request `n` of `repo` (`owner/name`), as Desk keeps one.
pub(super) fn pr_ref(repo: &str, n: u64) -> Option<PrRef> {
    let (owner, name) = repo.split_once('/')?;
    Some(PrRef::new(owner, name, i64::try_from(n).ok()?))
}

/// A pull request that landed (its checks finished, or it merged) and that
/// a resting session's account names, not shown to be that session's.
struct Unowned {
    boss: String,
    /// The plan of the session's ticket, and the ticket's key.
    plan: Uuid,
    key: String,
    session: Uuid,
    /// The session's prompts and its ticket's state, as they were read.
    at: String,
    state: TicketState,
    repo: String,
    n: u64,
    pull: Pull,
}

/// The record that the checks of `repo`'s pull request `n` at `head`,
/// failed (`red`) or not, were told to `boss`, or with none to a session.
fn checks_told(boss: &str, repo: &str, n: u64, head: &str, red: bool) -> String {
    format!("told:{boss}:{}#{n}:{head}:{red}", repo.to_ascii_lowercase())
}

/// How each record that `repo`'s pull request `n` was said to `boss` to
/// have merged, of a session known to be its own, opens: the session it was
/// said of follows.
fn merge_told(boss: &str, repo: &str, n: u64) -> String {
    format!("merge:{boss}:{}#{n}:", repo.to_ascii_lowercase())
}

/// The record that `repo`'s pull request `n` was said to have merged of
/// `session`'s ticket, as both stood `at` then.
fn merge_said(session: Uuid, at: &str, repo: &str, n: u64) -> String {
    format!("merged:{session}:{at}:{repo}#{n}")
}

/// What moving a merged ticket to Done does, as [`merged_line`] says it.
const DONE_STARTS: &str = "its session is closed and what waits on it starts";

/// [`DONE_STARTS`] on a plan the runner leaves to its boss.
const DONE_LEFT: &str = "its session is closed, and what waits on it is yours to hand out";

/// `line` as the boss of a plan the runner leaves to it is told it.
pub(super) fn as_left(line: &str) -> String {
    line.replace(DONE_STARTS, DONE_LEFT)
}

/// What the boss is told of ticket `key`, in `state`: `said` merged, and
/// `whose` when that isn't known.
fn merged_line(key: &str, said: &str, state: TicketState, whose: &str) -> String {
    format!(
        "{key}: {said} (checked on GitHub), and its session finished its turn; {key} is still in {}. \
         {whose}If that was its work, move {key} to Done (crew.move_ticket): {DONE_STARTS}. \
         If something is left, tell the session what (crew.nudge). If it waits on \
         a scheduled run (a nightly), move it on and keep the check as your own promise \
         (crew.promise) rather than leaving the session open.",
        state.title()
    )
}

/// How what a session is told of its pull request `n`'s checks at `head`
/// opens, `red` or green: said once each, as its line keeps it.
fn ci_said(n: u64, head: &str, red: bool) -> String {
    format!(
        "Desk checked GitHub: CI on #{n}'s head {} is {}",
        short(head),
        if red { "red" } else { "green" }
    )
}

/// What a session is told once CI is green on pull request `n` at `head`,
/// with what `merging` lets it do; none when its boss doesn't act fully,
/// and merging isn't spoken of.
fn green_message(n: u64, head: &str, merging: Option<Merging>) -> String {
    let said = ci_said(n, head, false);
    match merging {
        Some(Merging::Held) => format!(
            "{said}. That is CI's result only. {}",
            Merging::Held.once_green(n, head)
        ),
        Some(m) => format!(
            "{said}. That is CI's result only; carry on with your ticket as it stands. {}",
            m.once_green(n, head)
        ),
        None => {
            format!("{said}. That is CI's result only; carry on with your ticket as it stands. {HOLD_STANDS}")
        }
    }
}

/// When the plan last moved: its newest ticket change.
pub(crate) fn last_moved(tickets: &[PlanTicketView]) -> Option<DateTime<Utc>> {
    tickets.iter().map(|t| t.ticket.ticket.state_at).max()
}

impl CrewHub {
    /// One look at every plan a watching boss runs.
    pub(crate) async fn look_at_plans(&self) {
        if !self.desk.charges_loaded() {
            return;
        }
        let plans = match self.desk.plans(Some(PlanState::Running), None).await {
            Ok(p) => p,
            Err(e) => {
                tracing::info!(error = %e, "the running plans couldn't be read for the watchdog");
                return;
            }
        };
        for (service, o) in self.overseers() {
            self.sweep_reviews(&service, &o).await;
        }
        self.sweep_holds().await;
        let mut unowned = Vec::new();
        for summary in plans {
            let p = summary.plan;
            if p.paused.is_some() {
                continue;
            }
            // Met while it was paused: closed now it runs again.
            if let Some(m) = &p.met {
                self.close_met(p.id, &m.why);
                continue;
            }
            let Some((service, o)) = self.overseer_named(&p.boss) else {
                continue;
            };
            if !o.work.watch || self.level_now(&p.boss, &o).0 == Level::Watch {
                continue;
            }
            if !self.desk.seen_by(&o.scope).sees(p.group.as_deref()) {
                continue;
            }
            let Ok(detail) = self.desk.plan(p.id).await else {
                continue;
            };
            self.watch_plan(&service, &o, &detail, &mut unowned).await;
        }
        self.say_unowned(unowned).await;
        #[cfg(test)]
        {
            self.plan_watch.lock().looks += 1;
        }
        self.spawn_goal_checks();
    }

    /// Whether `session` is `boss`'s to look after: in its charge, started
    /// by it or handed to it. One gone has no charge: a ticket of a plan
    /// its boss runs is its own unless the person was given it.
    fn bosss_ticket(&self, boss: &str, session: Uuid, gone: bool) -> bool {
        match self.desk.charge_of(session) {
            // Gone, its charge ended with it: still the boss's, unless the
            // person took it back.
            Some(c) => {
                c.boss == boss
                    && matches!(c.how, How::Started | How::Handed)
                    && (c.live()
                        || gone
                            && c.released_by != Some(workforce_desk::charge::ReleasedBy::Person))
            }
            None => gone,
        }
    }

    async fn watch_plan(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        p: &PlanDetail,
        unowned: &mut Vec<Unowned>,
    ) {
        let boss = service.agent_id.as_str();
        let full = self.level_now(boss, o).0 == Level::Full;
        let now = Utc::now();
        let minute = chrono::Duration::from_std(self.timing.minute).unwrap_or_default();
        let grace = minute * o.work.orphan_grace_minutes as i32;
        let mut busy = false;
        let mut stuck: Vec<String> = Vec::new();
        for t in &p.tickets {
            let ticket = &t.ticket.ticket;
            let key = t.ticket.key.clone().unwrap_or_else(|| "a ticket".into());
            // One on a machine is the machine's to say: in Doing, it may be
            // at work there.
            if t.machine.is_some() || t.starting {
                let stalled = ticket
                    .assignee
                    .as_ref()
                    .filter(|a| ticket.state == TicketState::Doing && a.kind == PartyKind::Session)
                    .and_then(|a| self.stall_of(&a.id, o))
                    .is_some_and(|seen| self.stuck_on(p, ticket.id, &key, &seen, &mut stuck));
                busy |= !stalled && (t.starting || ticket.state == TicketState::Doing);
                continue;
            }
            if ticket.state == TicketState::Todo && t.ticket.ready {
                stuck.push(format!("{key} is ready but hasn't started"));
                continue;
            }
            // A machine's session (`machine/id`) is the machine's to say.
            let Some(session) = ticket.session() else {
                // In Doing with no one on it (its session ended and let it
                // go): back in To do, so the plan starts it again.
                if ticket.state == TicketState::Doing && ticket.assignee.is_none() {
                    stuck.push(format!("{key} is in Doing with no session"));
                    if now - ticket.state_at >= grace {
                        self.put_back(service, o, t, &key).await;
                    }
                }
                continue;
            };
            let view = match self.desk.view(session) {
                Ok(v) => Some(v),
                Err(DeskError::NotFound) => None,
                Err(_) => continue,
            };
            // On a session again (given another within Doing, whose time
            // in Doing doesn't change): when that one goes, it goes back
            // again.
            if view.is_some() {
                self.plan_watch.lock().done.remove(&back_key(ticket));
            }
            let since = view
                .as_ref()
                .map_or(ticket.state_at, |v| v.updated_at.max(ticket.state_at));
            let rested = now - since >= grace;
            // What Desk sees inside it says it is stuck, however busy it
            // looks.
            let stalled = view
                .as_ref()
                .filter(|_| ticket.state == TicketState::Doing)
                .and_then(|v| self.stall_of(&v.id.to_string(), o))
                .is_some_and(|seen| self.stuck_on(p, ticket.id, &key, &seen, &mut stuck));
            // At work, whoever runs it: the plan moves.
            if !stalled
                && view.as_ref().is_some_and(|v| {
                    matches!(
                        v.state,
                        SessionState::Working | SessionState::Starting | SessionState::Blocked
                    )
                })
            {
                busy = true;
            }
            let ours = self.bosss_ticket(boss, session, view.is_none());
            busy |= ours && self.reviews_work(boss, session).await;
            let runs = view
                .as_ref()
                .is_some_and(|v| v.live && v.state != SessionState::Closed);
            match stands(ticket.state, session, view.as_ref(), ours, rested) {
                Stands::Busy => busy |= !stalled,
                Stands::Fine if ticket.state == TicketState::Doing && !runs => {
                    stuck.push(format!("{key} is in Doing with no session"));
                }
                Stands::Fine => {}
                Stands::Gone(s) => {
                    stuck.push(format!("{key} is in Doing, its session gone"));
                    tracing::debug!(%key, session = %s, "a ticket's session is gone");
                    self.put_back(service, o, t, &key).await;
                }
                Stands::Down(_) => {
                    stuck.push(format!("{key} is in Doing, its session not running"));
                    if let Some(v) = &view {
                        self.start_again(service, o, &key, v).await;
                    }
                }
                Stands::Stopped(s, state) => {
                    stuck.push(format!("{key} is in Doing, its session {}", state.as_str()));
                    self.ask_stopped(boss, ticket.id, &key, s, state).await;
                }
                Stands::Rests(_) => {
                    if let Some(v) = &view {
                        let settle = *self.close_settle.lock();
                        if now - v.updated_at >= settle {
                            stuck.push(format!(
                                "{key}'s session finished its turn; the ticket is still in {}",
                                ticket.state.title()
                            ));
                            if full {
                                self.review_green(service, o, p, &key, v).await;
                            }
                            self.rests_on(service, o, p, t, &key, v, full, unowned)
                                .await;
                        }
                    }
                }
            }
        }
        // What is stuck in a session the person muted is said once that is
        // over, if it still is.
        let muted: Vec<&str> = p
            .tickets
            .iter()
            .filter(|t| self.about_muted(t.ticket.ticket.session()))
            .filter_map(|t| t.ticket.key.as_deref())
            .collect();
        stuck.retain(|line| {
            !muted.iter().any(|key| {
                line.strip_prefix(key)
                    .is_some_and(|rest| rest.starts_with([' ', '\'']))
            })
        });
        // An agreed goal's stall is its check's to say, to its boss alone.
        if p.summary.plan.agreed_at.is_none() {
            self.say_stall(boss, o, p, busy, &stuck, now).await;
        }
    }

    /// What Desk sees inside ticket `key`'s session (`seen`: its glance and
    /// stall), its boss's plan turn told once until the evidence changes:
    /// whether it is stuck, then said with the plan's stall. One only to
    /// look at isn't.
    fn stuck_on(
        &self,
        p: &PlanDetail,
        ticket: Uuid,
        key: &str,
        (glance, stall): &(workforce_desk::sight::Glance, workforce_desk::sight::Stall),
        stuck: &mut Vec<String>,
    ) -> bool {
        let who = format!("{key}'s session");
        let once = super::inside::evidence_key(&ticket.to_string(), glance, stall);
        if self.plan_watch.lock().done.insert(once) {
            self.wake_plan(
                p.summary.plan.id,
                super::inside::evidence_line(&who, glance, stall),
            );
        }
        let stuck_by = !super::inside::only_looks(glance, stall);
        if stuck_by {
            stuck.push(format!("{who} {}", stall.words));
        }
        stuck_by
    }

    /// Ticket `key` is in Doing with its session gone: its boss puts it
    /// back in To do, so the plan starts it again, as its own
    /// `crew.move_ticket` ([`CrewHub::gate`]: a planned ticket that ran goes
    /// back in the queue by the person, so below Act fully it is suggested
    /// to them). Once each time its session went, however a look sees it
    /// gone: a session removed is gone from Desk before the ticket's let go
    /// of it is written, so one look may see it still on the ticket and the
    /// next the ticket with no one on it.
    async fn put_back(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        t: &PlanTicketView,
        key: &str,
    ) {
        let boss = service.agent_id.as_str();
        let ticket = &t.ticket.ticket;
        let once = back_key(ticket);
        // Claimed before anything is awaited: two looks never both act.
        if !self.plan_watch.lock().done.insert(once.clone()) {
            return;
        }
        let input = serde_json::json!({
            "ticket": key,
            "ticket_id": t.ticket.ticket.id.to_string(),
            "state": "todo",
            "reason": format!("{key} is in Doing with no session: back in To do, its plan starts it again."),
        });
        let mut action = match Action::parse("crew.move_ticket", &input) {
            Ok(a) => a,
            Err(e) => {
                tracing::info!(%key, error = %e, "a ticket with no session couldn't be put back");
                self.plan_watch.lock().done.remove(&once);
                return;
            }
        };
        if let Err(e) = self.resolve_ticket(&mut action, None, Some(boss)).await {
            tracing::info!(%key, error = %e, "a ticket with no session couldn't be found to put back");
            self.plan_watch.lock().done.remove(&once);
            return;
        }
        let why = format!("{key}'s session is gone while it was in Doing: it starts again.");
        let by = self.by_boss(service, &why);
        let went = match self.gate(&action, o) {
            Gate::Run => {
                let by = self.by_at_level(by, o);
                self.perform(&action, by)
                    .await
                    .map(|done| tracing::info!(%key, %done, "a ticket whose session was gone went back to To do"))
            }
            Gate::Suggest(_) => self
                .suggest("crew.move_ticket", &input, &action, &by)
                .await
                .map(|_| tracing::info!(%key, "putting back a ticket whose session was gone was suggested")),
            Gate::No(why) => Err(why.into_owned()),
            Gate::Refuse => return,
        };
        if let Err(e) = went {
            tracing::info!(%key, error = %e, "a ticket whose session was gone couldn't be put back");
            self.plan_watch.lock().done.remove(&once);
        }
    }

    /// Resumes `v`, the session of ticket `key` that doesn't run, as its
    /// boss would: told to check what is already done first.
    async fn start_again(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        key: &str,
        v: &workforce_desk::model::SessionView,
    ) {
        // Once each time it went down: a session not running counts no
        // prompts, so when it last changed says which time.
        let once = format!("resume:{}:{}", v.id, v.updated_at.timestamp_millis());
        if !self.plan_watch.lock().done.insert(once) {
            return;
        }
        let action = Action::Resume {
            session: v.id,
            prompt: Some(CHECK_FIRST.to_string()),
        };
        let why = format!("{key} is in Doing and its session isn't running: it goes on.");
        let by = self.by_boss(service, &why);
        match self.gate(&action, o) {
            Gate::Run => {
                let by = self.by_at_level(by, o);
                match self.perform(&action, by).await {
                    Ok(done) => {
                        tracing::info!(session = %v.id, %done, "a plan's ticket's session was started again")
                    }
                    Err(e) => {
                        tracing::info!(session = %v.id, error = %e, "a plan's ticket's session couldn't be started again")
                    }
                }
            }
            Gate::Suggest(_) => {
                let input =
                    serde_json::json!({ "session_id": v.id.to_string(), "prompt": CHECK_FIRST });
                if let Err(e) = self.suggest("crew.resume", &input, &action, &by).await {
                    tracing::info!(session = %v.id, error = %e, "suggesting a plan's ticket's session go on failed");
                }
            }
            Gate::No(why) => {
                tracing::info!(session = %v.id, %why, "a plan's ticket's session isn't the boss's to start again")
            }
            Gate::Refuse => {}
        }
    }

    /// Asks the person, once, about ticket `key` in Doing whose session
    /// `session` someone stopped or closed.
    async fn ask_stopped(
        &self,
        boss: &str,
        ticket: Uuid,
        key: &str,
        session: Uuid,
        state: SessionState,
    ) {
        let store = self.desk.store();
        let dedupe = format!("{STOPPED_KEY}{ticket}:{session}");
        match store.item_ever_keyed(boss, &dedupe).await {
            Ok(false) => {}
            Ok(true) => return,
            Err(e) => {
                tracing::info!(error = %e, "whether a stopped ticket was raised couldn't be read");
                return;
            }
        }
        let text = format!(
            "{key} is in Doing but its session was {}, so its plan can't go on with it. Resume the session, or move {key} back to To do and its plan starts it again.",
            state.as_str()
        );
        let mut new = NewItem::ask(boss, OpenKind::Todo, Some(session), &text);
        new.dedupe_key = dedupe;
        new.holding_up = Some(format!("{key}, and what waits on it"));
        match store.item_open(&new).await {
            Ok(Opened::New(i)) => {
                self.post_item(boss, &i, super::items::needs_you(&i), Vec::new())
                    .await;
            }
            Ok(Opened::Again(_)) => {}
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "raising a stopped ticket to the person failed")
            }
        }
    }

    /// Whether `pull`, pull request `n` of `repo` that `v`'s account names,
    /// is shown to be `v`'s: kept as started for it or reviewed as its
    /// work, or `v` is the only open session on its branch, whoever runs
    /// the others. Named alone it isn't: `v` may only have read it.
    async fn owns(
        &self,
        v: &workforce_desk::model::SessionView,
        repo: &str,
        n: u64,
        pull: &Pull,
    ) -> bool {
        let Some(pr) = pr_ref(repo, n) else {
            return false;
        };
        if self
            .desk
            .store()
            .sessions_of_pull(&pr)
            .await
            .is_ok_and(|kept| kept.contains(&v.id))
        {
            return true;
        }
        // Its own folder first: every other is read only once it is there.
        match pull.branch.as_deref() {
            Some(b) if workspace::on_branch(&v.cwd, repo, b).await => {
                self.sessions_on(repo, b).await == [v.id]
            }
            _ => false,
        }
    }

    /// Tells the bosses what became of `unowned`, once every session was
    /// looked at, so that one that rests and owns one was told first. Held
    /// back only when it is on record as told: who will be told is never
    /// guessed, as a wrong guess leaves nobody told.
    async fn say_unowned(&self, unowned: Vec<Unowned>) {
        let mut lines: Vec<(Uuid, Vec<Line>)> = Vec::new();
        for u in &unowned {
            let line = match u.pull.open {
                true => self.unowned_checks(u).await,
                false => self.unowned_merge(u).await,
            };
            let Some(line) = line else {
                continue;
            };
            // Kept at once: another here may name the same one.
            self.plan_watch.lock().done.extend(line.1.iter().cloned());
            match lines.iter_mut().find(|(plan, _)| *plan == u.plan) {
                Some((_, of)) => of.push(line),
                None => lines.push((u.plan, vec![line])),
            }
        }
        for (plan, lines) in lines {
            self.say_to_boss(plan, lines);
        }
    }

    /// Wakes plan `id`'s boss with `lines` in one turn, each kept as said
    /// by its records while the turn is under way ([`Self::lines_went`]).
    pub(super) fn say_to_boss(&self, id: Uuid, lines: Vec<Line>) {
        let mut said = Vec::new();
        {
            let mut w = self.plan_watch.lock();
            for (line, records) in lines {
                w.done.extend(records.iter().cloned());
                // Its words may be under way already, kept by others.
                let kept = w.saying.entry((id, line.clone())).or_default();
                kept.extend(records);
                said.push(line);
            }
        }
        self.wake_plan_with(id, said);
    }

    /// Those of `lines`, plan `id`'s boss's, that say what became of its
    /// sessions' pull requests ([`Self::say_to_boss`]).
    pub(super) fn lines_landed(&self, id: Uuid, lines: &[String]) -> Vec<String> {
        let w = self.plan_watch.lock();
        let landed = |l: &&String| w.saying.contains_key(&(id, (*l).clone()));
        lines.iter().filter(landed).cloned().collect()
    }

    /// Forgets the lines of plan `id`, ended or removed. Those still under
    /// way aren't kept as said: another plan may have them to say.
    pub(super) fn lines_forget(&self, id: Uuid) {
        let mut w = self.plan_watch.lock();
        w.dropped.retain(|(plan, _), _| *plan != id);
        let Watch { done, saying, .. } = &mut *w;
        saying.retain(|(plan, _), records| {
            if *plan == id {
                records.iter().for_each(|r| {
                    done.remove(r);
                });
            }
            *plan != id
        });
    }

    /// What became of `lines`, plan `id`'s boss's. Dropped, what keeps one
    /// as said is let go, so that a later look says it again: after a wait,
    /// longer each time, so that a boss who takes no turn isn't woken on
    /// every look.
    pub(super) fn lines_went(&self, id: Uuid, lines: &[String], went: Went) {
        if went == Went::Again {
            return;
        }
        let mut dropped = Vec::new();
        {
            let mut w = self.plan_watch.lock();
            for line in lines {
                let key = (id, line.clone());
                let Some(records) = w.saying.remove(&key) else {
                    continue;
                };
                if went == Went::Told {
                    w.dropped.remove(&key);
                    continue;
                }
                let times = w.dropped.entry(key).or_default();
                *times += 1;
                dropped.push((*times, records));
            }
        }
        // With no runtime left the hub is going, and its records with it.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        for (times, records) in dropped {
            let minute = self.timing.minute;
            let wait = super::backoff::after(times, minute, minute * DROPPED_MOST);
            tracing::info!(plan = %id, times, wait_secs = wait.as_secs(), "a line to a plan's boss was dropped: it is said again after a wait");
            let me = self.me.clone();
            runtime.spawn(async move {
                tokio::time::sleep(wait).await;
                if let Some(crew) = me.upgrade() {
                    let mut w = crew.plan_watch.lock();
                    for record in &records {
                        w.done.remove(record);
                    }
                }
            });
        }
    }

    /// The sessions kept as working on `u`, and the open ones on its
    /// branch; none when the first couldn't be read.
    async fn around(&self, u: &Unowned) -> Option<(Vec<Uuid>, Vec<Uuid>)> {
        let kept = match pr_ref(&u.repo, u.n) {
            Some(pr) => self.desk.store().sessions_of_pull(&pr).await.ok()?,
            None => Vec::new(),
        };
        let on = match u.pull.branch.as_deref() {
            Some(b) => self.sessions_on(&u.repo, b).await,
            None => Vec::new(),
        };
        Some((kept, on))
    }

    /// What `u`'s boss is told of its finished checks, at any level: once a
    /// head and outcome, and not when a session was told of them already
    /// (its owner, closed or moved on since or not).
    async fn unowned_checks(&self, u: &Unowned) -> Option<Line> {
        let head = u.pull.head.as_deref()?;
        let (red, outcome) = match (u.pull.checks.as_deref()?, u.pull.failed.max(1)) {
            ("success", _) => (false, "green".to_string()),
            ("failure", 1) => (true, "red (1 failed check)".into()),
            ("failure", f) => (true, format!("red ({f} failed checks)")),
            _ => return None,
        };
        let told = checks_told(&u.boss, &u.repo, u.n, head, red);
        let to_a_session = checks_told("", &u.repo, u.n, head, red);
        {
            let w = self.plan_watch.lock();
            if w.done.contains(&told) || w.done.contains(&to_a_session) {
                return None;
            }
        }
        // By whichever boss. What can't be read is looked at again next look.
        let on_a_line = self
            .desk
            .store()
            .line_told(None, None, &ci_said(u.n, head, red))
            .await
            .ok()?;
        if on_a_line {
            self.plan_watch.lock().done.insert(to_a_session);
            return None;
        }
        let (kept, on) = self.around(u).await?;
        let whose = match (kept.is_empty(), &on[..]) {
            (false, _) => "Desk's record has it as another session's work".to_string(),
            (true, []) => {
                "Desk can't tell whose pull request it is: no open session here is on its branch"
                    .into()
            }
            (true, [one]) => format!(
                "Desk takes it for the work of {}, the only open session on its branch",
                self.session_name(*one)
            ),
            (true, on) => format!(
                "Desk can't tell whose pull request it is: {} open sessions are on its branch",
                on.len()
            ),
        };
        let line = format!(
            "{key}: CI on #{}'s head {} is {outcome} (checked on GitHub). {key}'s session names it. {whose}. Desk has no record of telling a session: tell the one whose work it is (crew.nudge), if one is.",
            u.n,
            short(head),
            key = u.key
        );
        Some((line, vec![told]))
    }

    /// What `u`'s boss is told of its merge. One known to be another
    /// session's, once, and not when it was said of that one's own ticket.
    /// One nobody is shown to own may be this ticket's: its session leaves
    /// the branch as it merges, and with nothing said the ticket stands
    /// still (VEL-6, 19 Nov). It is said of each ticket whose session names
    /// it, unless it was said of its owner's.
    async fn unowned_merge(&self, u: &Unowned) -> Option<Line> {
        let said = merge_said(u.session, &u.at, &u.repo, u.n);
        let told = merge_told(&u.boss, &u.repo, u.n);
        let mine = format!("{told}{}", u.session);
        let any = {
            let w = self.plan_watch.lock();
            let mut on_record = w.done.iter().filter(|k| k.starts_with(&told));
            if w.done.contains(&said) || on_record.any(|k| *k != mine) {
                return None;
            }
            w.done.contains(&mine)
        };
        let (kept, on) = self.around(u).await?;
        let n = u.n;
        let check = format!(
            "check it was this ticket's work before moving {} to Done. ",
            u.key
        );
        let known = match &on[..] {
            _ if kept.iter().any(|s| self.is_open(*s)) => {
                Some(format!("Desk's record has #{n} as another session's work: {check}"))
            }
            _ if !kept.is_empty() => Some(format!(
                "Desk's record has #{n} as another session's work, and that session has closed: {check}"
            )),
            [one] if *one != u.session => Some(format!(
                "Desk takes #{n} for the work of {}, the only open session on its branch: {check}",
                self.session_name(*one)
            )),
            _ => None,
        };
        if known.is_some() && any {
            return None;
        }
        let mut records = vec![said];
        records.extend(known.is_some().then_some(mine));
        let whose = known
            .unwrap_or_else(|| format!("Desk couldn't tell whose pull request #{n} is: {check}"));
        let line = merged_line(&u.key, &self.merged_at(n, &u.pull), u.state, &whose);
        Some((line, records))
    }

    /// "#n merged at 12:04", in the person's time when GitHub says when.
    fn merged_at(&self, n: u64, pull: &Pull) -> String {
        let tz = self.desk.timezone();
        let at = pull
            .merged_at
            .as_deref()
            .and_then(|a| a.parse::<DateTime<Utc>>().ok())
            .map(|a| format!(" at {}", a.with_timezone(&tz).format("%H:%M")))
            .unwrap_or_default();
        format!("#{n} merged{at}")
    }

    /// `v`, ticket `t`'s session, finished its turn with the ticket open:
    /// what its pull requests did since is said, once each; at Act fully
    /// (`full`), a green one with what it may do of its merge
    /// ([`workforce_desk::Desk::merging`]). One not shown to be its own is
    /// left in `unowned` ([`Self::say_unowned`]).
    #[allow(clippy::too_many_arguments)]
    async fn rests_on(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        p: &PlanDetail,
        t: &PlanTicketView,
        key: &str,
        v: &workforce_desk::model::SessionView,
        full: bool,
        unowned: &mut Vec<Unowned>,
    ) {
        let boss = service.agent_id.as_str();
        let at = format!("{}:{}", v.prompts, t.ticket.ticket.state.as_str());
        let not_its = |repo: &str, n: u64, pull: &Pull| Unowned {
            boss: boss.to_string(),
            plan: p.summary.plan.id,
            key: key.to_string(),
            session: v.id,
            at: at.clone(),
            state: t.ticket.ticket.state,
            repo: repo.to_string(),
            n,
            pull: pull.clone(),
        };
        let (mut pulls, mut repos, mut merged) = (Vec::new(), Vec::new(), Vec::new());
        for (repo, n, mut pull) in self.pulls_of(service, v).await.pulls {
            if let Some(p) = pull.as_mut().filter(|p| p.open) {
                // One not shown to be its own: its checks aren't told it,
                // and being open it still keeps "every one merged" back.
                if !self.owns(v, &repo, n, p).await {
                    unowned.push(not_its(&repo, n, p));
                    p.checks = None;
                }
            } else if let Some(p) = pull.as_ref().filter(|p| p.merged) {
                let once = merge_said(v.id, &at, &repo, n);
                if !self.plan_watch.lock().done.contains(&once) {
                    let its = self.owns(v, &repo, n, p).await;
                    merged.push((repo.clone(), n, p.clone(), its));
                }
            }
            pulls.push((n, pull));
            repos.push(repo);
        }
        let still = pulls.iter().any(|(_, p)| p.as_ref().is_none_or(|p| p.open));
        self.merges_to_say(boss, v.id, &at, still, &mut merged);
        // Another's is passed on whatever else this one names; its own wait
        // till every one it names merged.
        for (repo, n, pull, _) in merged.iter().filter(|(.., its)| !its) {
            unowned.push(not_its(repo, *n, pull));
        }
        match landed(&pulls) {
            None => {}
            Some(Landed::Checks { n, head, failed }) => {
                // In Review it waits on its review, not CI; with work of its
                // own running, or a wait given to the person, it isn't told.
                if t.ticket.ticket.state != TicketState::Doing || v.background.is_some() {
                    return;
                }
                let once = format!("ci:{}:{head}:{}", v.id, failed > 0);
                if self.plan_watch.lock().done.contains(&once) {
                    return;
                }
                // What it waits on the person for (a wait or a question
                // given to them) is theirs to settle, not CI's line.
                if self
                    .persons_to_settle(service.agent_id.as_str(), v.id, None)
                    .await
                {
                    return;
                }
                // What it was told before the hub last started is on its
                // line, by whichever boss ran it then: not said again.
                let said = ci_said(n, &head, failed > 0);
                let told = match self.desk.store().line_told(None, Some(v.id), &said).await {
                    Ok(told) => told,
                    Err(e) => {
                        tracing::info!(session = %v.id, error = %e, "whether a session was told of its CI couldn't be read; looked at again next look");
                        return;
                    }
                };
                if !self.plan_watch.lock().done.insert(once.clone()) || told {
                    return;
                }
                let message = match failed {
                    0 => {
                        let merging = match full {
                            true => Some(self.desk.merging(v.id, boss).await),
                            false => None,
                        };
                        green_message(n, &head, merging)
                    }
                    f => format!(
                        "{said} ({f} failed {}). Look at the failed jobs and fix them. {HOLD_STANDS}",
                        if f == 1 { "check" } else { "checks" }
                    ),
                };
                let action = Action::Nudge {
                    to: Target::Session(v.id),
                    message,
                    reply_to: None,
                };
                let repo = repos
                    .iter()
                    .zip(&pulls)
                    .find(|(_, (m, p))| {
                        *m == n && p.as_ref().and_then(|p| p.head.as_ref()) == Some(&head)
                    })
                    .map(|(repo, _)| repo.as_str());
                let on_record =
                    |to: &str| repo.map(|repo| checks_told(to, repo, n, &head, failed > 0));
                let why = format!("{key}'s session waits on CI, which finished.");
                if self.gate(&action, o) != Gate::Run {
                    // The boss is told instead, as for the merged.
                    let line = format!(
                        "{key}'s session finished its turn waiting on CI; CI on #{n}'s head {} is now {}. Tell it with crew.nudge.",
                        short(&head),
                        if failed == 0 { "green" } else { "red" }
                    );
                    let records = std::iter::once(once).chain(on_record(boss)).collect();
                    self.say_to_boss(p.summary.plan.id, vec![(line, records)]);
                    return;
                }
                let by = self.by_at_level(self.by_boss(service, &why), o);
                match self.sent(&action, by).await {
                    Ok(()) => {
                        self.plan_watch.lock().done.extend(on_record(""));
                        tracing::info!(session = %v.id, n, "a session waiting on CI was told it finished");
                    }
                    Err(e) => {
                        tracing::info!(session = %v.id, error = %e, "a session waiting on CI couldn't be told");
                        self.plan_watch.lock().done.remove(&once);
                    }
                }
            }
            Some(Landed::Merged) => {
                let (mut said, mut records) = (Vec::new(), Vec::new());
                for (repo, n, pull, _) in merged.iter().filter(|(.., its)| *its) {
                    records.push(merge_said(v.id, &at, repo, *n));
                    records.push(format!("{}{}", merge_told(boss, repo, *n), v.id));
                    said.push(self.merged_at(*n, pull));
                }
                if said.is_empty() {
                    return;
                }
                let line = merged_line(key, &said.join(", "), t.ticket.ticket.state, "");
                self.say_to_boss(p.summary.plan.id, vec![(line, records)]);
            }
        }
    }

    /// Leaves in `merged` (each with whether it is `session`'s own) those
    /// to say of `session`'s ticket now. New ones are said without the
    /// earlier ones. With none new, all are said again once its session
    /// finished another turn, as its ticket still stands; not while `still`
    /// one it names is open or unread, as it goes on with that.
    fn merges_to_say(
        &self,
        boss: &str,
        session: Uuid,
        at: &str,
        still: bool,
        merged: &mut Vec<(String, u64, Pull, bool)>,
    ) {
        let w = self.plan_watch.lock();
        let of = format!("merged:{session}:");
        let new = |(repo, n, _, its): &(String, u64, Pull, bool)| {
            let pull = format!(":{repo}#{n}");
            let said = w
                .done
                .iter()
                .any(|k| k.starts_with(&of) && k.ends_with(&pull));
            !said && (*its || !w.any(&merge_told(boss, repo, *n)))
        };
        if merged.iter().any(new) {
            merged.retain(new);
        } else if still || w.any(&format!("{of}{at}:")) {
            merged.clear();
        }
    }

    /// Ticket `key`'s session `v` rests with its own pull request (its
    /// folder's branch, in its origin) open and green: reviewed, or left
    /// as its review says ([`review::step`]).
    async fn review_green(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        p: &PlanDetail,
        key: &str,
        v: &workforce_desk::model::SessionView,
    ) {
        let boss = service.agent_id.as_str();
        let Workspace::Repo(r) = workspace::workspace_of(&v.cwd).await else {
            return;
        };
        let (Some(origin), Some(branch)) = (r.origin, r.branch) else {
            return;
        };
        let Some((owner, name)) = workforce_desk::goal::github_repo(&origin) else {
            return;
        };
        let Ok(seen) = self.branch_pull(service, &origin, &branch).await else {
            return;
        };
        let Some(pull) = seen
            .value
            .filter(|p| p.open && p.checks.as_deref() == Some("success"))
        else {
            return;
        };
        let Some(head) = pull
            .head
            .clone()
            .filter(|h| workforce_desk::plan::is_sha(h))
        else {
            return;
        };
        let Ok(number) = i64::try_from(pull.number) else {
            return;
        };
        let pr = PrRef::new(owner, name, number);
        let store = self.desk.store();
        let (Ok(newest), Ok(started)) = (
            store.pr_review_newest(boss, &pr).await,
            store.pr_reviews_at(boss, &pr, &head).await,
        ) else {
            return;
        };
        let at_head = Reviewing::of(
            started
                .iter()
                .map(|s| self.desk.view(*s).ok().map(|r| r.state)),
        );
        let id = p.summary.plan.id;
        match review::step(&head, newest.as_ref(), at_head) {
            Step::Settled | Step::Underway => {}
            Step::Lost => {
                self.unreviewed_once(id, key, &pr, &head, "its review ended with no verdict")
            }
            Step::Start => match self.worker_of(boss, &pr, &origin, &branch).await {
                Some(work) => {
                    self.start_review(service, o, id, key, v, work, pr, head)
                        .await
                }
                None => self.unreviewed_once(
                    id,
                    key,
                    &pr,
                    &head,
                    "Desk can't tell whose work it is: more than one open session is on its branch, or its folder couldn't be read",
                ),
            },
        }
    }

    /// Does `action` for `why` as `service`'s boss would at its level: only
    /// what runs there, never a suggestion.
    async fn as_boss(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        action: &Action,
        why: &str,
    ) -> Result<String, String> {
        match self.gate(action, o) {
            Gate::Run => {
                let by = self.by_at_level(self.by_boss(service, why), o);
                self.perform(action, by).await
            }
            _ => Err("its boss may not do that itself at its level".into()),
        }
    }

    /// Tells plan `id`'s turn, once a head, that ticket `key`'s `pr` is
    /// green at `head` with no review, and why.
    fn unreviewed_once(&self, id: Uuid, key: &str, pr: &PrRef, head: &str, why: &str) {
        if self
            .plan_watch
            .lock()
            .done
            .insert(format!("unreviewed:{}:{head}", review::named(pr)))
        {
            self.wake_plan(id, review::unreviewed_line(key, pr, head, why));
        }
    }

    /// Starts the review of ticket `key`'s `pr` at `head` as its boss, in
    /// `v`'s repository, kept as `work`'s work: once a head, again next
    /// look while no slot is free or it didn't start, its boss told once why
    /// it didn't.
    #[allow(clippy::too_many_arguments)]
    async fn start_review(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        id: Uuid,
        key: &str,
        v: &workforce_desk::model::SessionView,
        work: Uuid,
        pr: PrRef,
        head: String,
    ) {
        let boss = service.agent_id.as_str();
        if self.desk.charges_busy(boss) >= o.work.parallel as usize {
            return;
        }
        let once = format!("review:{}:{head}", review::named(&pr));
        if !self.plan_watch.lock().done.insert(once.clone()) {
            return;
        }
        let action = Action::StartSession {
            folder: v.cwd.clone(),
            goal: review::goal(&pr, &head, key),
            name: Some(format!("Review {key}")),
            engine: None,
            model: None,
            view: None,
            worktree: None,
            fresh: false,
            review_of: Some(ReviewOf {
                pr: pr.clone(),
                head_sha: head.clone(),
                for_session: Some(work),
            }),
            pull: None,
        };
        let why = format!("{key}'s pull request is green at a head no one has reviewed.");
        match self.as_boss(service, o, &action, &why).await {
            Ok(done) => {
                tracing::info!(%key, pr = %review::named(&pr), %done, "a pull request's review started")
            }
            Err(e) => {
                tracing::info!(%key, pr = %review::named(&pr), error = %e, "a pull request's review didn't start");
                self.plan_watch.lock().done.remove(&once);
                self.unreviewed_once(
                    id,
                    key,
                    &pr,
                    &head,
                    &format!("Desk couldn't start one: {e}"),
                );
            }
        }
    }

    /// Whether a review Desk started for `boss` of `session`'s work is at
    /// it: its ticket moves.
    async fn reviews_work(&self, boss: &str, session: Uuid) -> bool {
        self.desk
            .store()
            .pr_reviews_for(session)
            .await
            .unwrap_or_default()
            .iter()
            .filter(|l| l.boss == boss && !l.settled)
            .any(|l| self.desk.view(l.session).is_ok_and(|r| r.state.busy()))
    }

    /// One look at every review `boss` started that Desk isn't done with,
    /// at any level, whether or not the session whose work it reads is
    /// still there: each whose turn ended, or that was closed, has its
    /// verdict recorded, and is closed and settled once Desk is done with
    /// it (its verdict kept, the head it read moved on, or its session
    /// gone); one asking for changes is given to the ticket's session.
    pub(super) async fn sweep_reviews(&self, service: &Arc<AgentService>, o: &Oversight) {
        let boss = service.agent_id.as_str();
        let Ok(links) = self.desk.store().pr_reviews_unsettled(boss).await else {
            return;
        };
        let settle = *self.close_settle.lock();
        for l in links {
            let Some(head) = l.head_sha.as_deref() else {
                continue;
            };
            let r = match self.desk.view(l.session) {
                Ok(r) => r,
                Err(DeskError::NotFound) => {
                    self.settle_review(l.session).await;
                    continue;
                }
                Err(_) => continue,
            };
            let closed = r.state == SessionState::Closed;
            if !closed && !super::closing::at_rest(&r, Utc::now(), settle) {
                continue;
            }
            if !self.record_due(r.id) {
                continue;
            }
            // Its clean verdict was left to its boss or the person: only
            // keeping that is left.
            if self.was_left(r.id) {
                if self.review_kept(r.id).await {
                    self.close_settled(service, o, &r, &l.pr, head).await;
                }
                continue;
            }
            let plan = match l.for_session {
                Some(s) => self
                    .plan_ticket_of(s)
                    .await
                    .map(|(plan, _, key)| (plan, key)),
                None => None,
            };
            let tell = |line: String| {
                if let Some((id, _)) = &plan {
                    self.wake_plan(*id, line);
                }
            };
            let key = plan.as_ref().map_or("A review", |(_, k)| k.as_str());
            // Recorded, its close refused: only its close is left.
            if l.recorded {
                self.close_settled(service, o, &r, &l.pr, head).await;
                continue;
            }
            if self.clean_waits(service, o, &l, head, r.updated_at).await {
                continue;
            }
            #[cfg(test)]
            self.read_held(r.id, super::review::ReadAt::Start).await;
            match self.record_of(service, boss, r.id).await {
                Ok((done, said)) => {
                    if let (false, Some((id, key)), Some(work)) = (done.clean, &plan, l.for_session)
                    {
                        self.changes_asked(
                            service,
                            o,
                            r.id,
                            *id,
                            key,
                            work,
                            &done.pr,
                            &done.head_sha,
                            &said,
                        )
                        .await
                    }
                    if let (true, Some(work)) = (done.clean, l.for_session) {
                        let (pr, head) = (&done.pr, done.head_sha.as_str());
                        if let Err(why) = self.clean_told(service, o, work, pr, head).await {
                            tracing::info!(session = %work, %why, "a session wasn't told its review is clean");
                            // Unrecorded, it is looked at again.
                            if !self.given_up(r.id, &why) {
                                // Read, and telling it only waits on the
                                // person: the tries counted before are over.
                                if matches!(why, Untold::Person(_)) {
                                    self.plan_watch.lock().unrecorded.remove(&r.id);
                                }
                                continue;
                            }
                            let plan = plan.as_ref().map(|(id, _)| *id);
                            let said = review::clean_said(pr, head);
                            let why = why.to_string();
                            if !self.clean_untold(boss, plan, r.id, work, &said, &why).await {
                                continue;
                            }
                            self.mark_left(r.id);
                        }
                    }
                    // Kept once its plan is told: a restart between the
                    // two tells it again, never not at all.
                    if self.review_kept(r.id).await {
                        self.close_settled(service, o, &r, &l.pr, head).await;
                    }
                }
                Err(Unrecorded::Moving | Unrecorded::Busy) => {}
                Err(Unrecorded::NoVerdict) if closed => {
                    self.settle_review(r.id).await;
                    tell(format!(
                        "{key}: its review {} was closed with no verdict line, so nothing was recorded. {}",
                        r.label(),
                        review::NO_VERDICT
                    ));
                }
                Err(Unrecorded::NoVerdict) => {
                    let first = self
                        .plan_watch
                        .lock()
                        .done
                        .insert(format!("verdict:{}:{}", r.id, r.prompts));
                    match first {
                        true => {
                            let action = Action::Nudge {
                                to: Target::Session(r.id),
                                message: workforce_desk::plan::review_instruction(head),
                                reply_to: None,
                            };
                            let by = self.by_at_level(
                                self.by_boss(service, "Its review ended with no verdict line."),
                                o,
                            );
                            if let Err(e) = self.perform(&action, by).await {
                                tracing::info!(session = %r.id, error = %e, "a review with no verdict wasn't asked for one");
                            }
                        }
                        false => tell(format!(
                            "{key}: its review {} ended again with no verdict line. {}",
                            r.label(),
                            review::NO_VERDICT
                        )),
                    }
                }
                Err(Unrecorded::Moved(why)) => {
                    tracing::info!(session = %r.id, %why, "a review of a head that moved on is closed");
                    self.close_settled(service, o, &r, &l.pr, head).await;
                }
                // Given up on, its boss is told, and Desk is done with it:
                // nothing holds it open any more.
                Err(Unrecorded::No(why)) => {
                    #[cfg(test)]
                    self.note_try(r.id, &why);
                    let gave_up = self.record_failed(r.id);
                    // Kept as clean, and still to be told: failing to read it
                    // again, however often, doesn't lose that. Given up on,
                    // it is told from what was kept.
                    match self.clean_kept(&l, head).await {
                        Ok(None) => {}
                        Ok(Some(work)) => {
                            tracing::info!(session = %r.id, %why, "a clean review still to be told couldn't be read again");
                            let plan = plan.as_ref().map(|(id, _)| *id);
                            if gave_up
                                && self
                                    .clean_unread(service, o, plan, &l, work, head, &why)
                                    .await
                            {
                                self.mark_left(r.id);
                            }
                            continue;
                        }
                        Err(e) => {
                            tracing::info!(session = %r.id, %why, error = %format!("{e:#}"), "whether a review was clean couldn't be read");
                            continue;
                        }
                    }
                    if gave_up {
                        tell(format!(
                            "{key}: Desk couldn't record its review {} after {RECORD_TRIES} tries ({why}): record it with crew.record_review while it is open, or close it.",
                            r.label()
                        ));
                        self.settle_review(r.id).await;
                    }
                    tracing::info!(session = %r.id, %why, "a review wasn't recorded");
                }
            }
        }
    }

    /// Whether review `l` of `head` needn't be read again yet: kept as clean
    /// since its session last `moved`, and its work's session told only once
    /// Act fully is in force again. It is read afresh then.
    async fn clean_waits(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        l: &ReviewLink,
        head: &str,
        moved: DateTime<Utc>,
    ) -> bool {
        let Some(work) = l.for_session else {
            return false;
        };
        if self.told_of_clean(service, o, work).is_ok() {
            return false;
        }
        let kept = self.desk.store().pr_review_by(l.session, &l.pr, head).await;
        matches!(kept, Ok(Some(k)) if k.clean && moved <= k.at)
    }

    /// The session whose work review `l` of `head` read, when that review
    /// was kept as clean: it may still wait to be told so.
    async fn clean_kept(&self, l: &ReviewLink, head: &str) -> eyre::Result<Option<Uuid>> {
        let Some(work) = l.for_session else {
            return Ok(None);
        };
        let store = self.desk.store();
        let kept = store.pr_review_by(l.session, &l.pr, head).await?;
        Ok(kept.filter(|r| r.clean).map(|_| work))
    }

    /// Leaves it to its boss, or the person, to tell session `work` that its
    /// review `l` of `head`, kept as clean, is, as it couldn't be read again
    /// (`why`): once nothing about it waits on the person. Whether nothing
    /// is left to tell: so too when it was told, or isn't to be.
    #[allow(clippy::too_many_arguments)]
    async fn clean_unread(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        plan: Option<Uuid>,
        l: &ReviewLink,
        work: Uuid,
        head: &str,
        why: &str,
    ) -> bool {
        match self.told_of_clean(service, o, work) {
            Ok(true) => {}
            Ok(false) => return true,
            Err(_) => return false,
        }
        let boss = service.agent_id.as_str();
        let said = review::clean_said(&l.pr, head);
        match self.said_already(boss, work, None, &said).await {
            Ok(true) => true,
            Ok(false) => {
                self.clean_untold(boss, plan, l.session, work, &said, why)
                    .await
            }
            Err(_) => false,
        }
    }

    /// Whether session `work` is told its review is clean: at Act fully,
    /// while it is open and its boss runs it.
    fn told_of_clean(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        work: Uuid,
    ) -> Result<bool, Untold> {
        let boss = service.agent_id.as_str();
        Ok(self.is_open(work) && self.runs(work, boss) && self.full_now(boss, o)?)
    }

    /// Whether `boss` is at Act fully now. Chosen but not in force, as
    /// today's spend isn't read yet or its budget is spent, what depends on
    /// it waits: it would be said wrong, or not at all.
    fn full_now(&self, boss: &str, o: &Oversight) -> Result<bool, Untold> {
        match self.level_now(boss, o) {
            (Level::Full, _) => Ok(true),
            (_, Some(_)) => Err(Untold::Person("Act fully isn't in force now")),
            _ => Ok(false),
        }
    }

    /// Whether Desk tries to record review session `id` now, or to say that
    /// the hold question `id` is over: not while it waits to try again. One
    /// left to someone else ([`Self::mark_left`]) waits for nothing.
    fn record_due(&self, id: Uuid) -> bool {
        let w = self.plan_watch.lock();
        let tried = w.unrecorded.get(&id);
        tried.is_none_or(|t| t.left || t.again <= std::time::Instant::now())
    }

    /// What is known by `id` ([`Self::record_due`]) couldn't be done: it is
    /// tried again a look later each time, twice as long each time, up to
    /// its last try's wait. Whether Desk gives up on it now, its boss to be
    /// told: each time again while it can't be left to anyone.
    fn record_failed(&self, id: Uuid) -> bool {
        let now = std::time::Instant::now();
        let mut w = self.plan_watch.lock();
        let t = w.unrecorded.entry(id).or_insert(Tried {
            times: 0,
            again: now,
            left: false,
        });
        t.times = (t.times + 1).min(RECORD_TRIES);
        t.again = now + self.timing.minute * 2u32.pow(t.times - 1);
        t.times == RECORD_TRIES
    }

    /// Whether Desk gives up on telling a session what is known by `id`
    /// ([`Self::record_failed`]), untold for `why`: never while that is the
    /// person's to settle.
    #[cfg_attr(test, track_caller)]
    fn given_up(&self, id: Uuid, why: &Untold) -> bool {
        #[cfg(test)]
        if let Untold::Failed(why) = why {
            self.note_try(id, why);
        }
        matches!(why, Untold::Failed(_)) && self.record_failed(id)
    }

    /// Keeps why a try of `id` is counted ([`Watch::why_tried`]).
    #[cfg(test)]
    #[track_caller]
    fn note_try(&self, id: Uuid, why: &str) {
        let at = std::panic::Location::caller();
        let said = format!("{} at {at}: {why}", Utc::now().format("%H:%M:%S%.3f"));
        let mut w = self.plan_watch.lock();
        w.why_tried.entry(id).or_default().push(said);
    }

    /// Keeps that what is known by `id`, given up on, was left to its boss
    /// or the person: it is said by none again.
    fn mark_left(&self, id: Uuid) {
        if let Some(t) = self.plan_watch.lock().unrecorded.get_mut(&id) {
            t.left = true;
        }
    }

    /// Whether what is known by `id` was left to someone else
    /// ([`Self::mark_left`]).
    fn was_left(&self, id: Uuid) -> bool {
        let w = self.plan_watch.lock();
        w.unrecorded.get(&id).is_some_and(|t| t.left)
    }

    /// Keeps that review session `id`'s verdict was recorded and told.
    /// Whether it was kept: else a later look keeps it, with its tries.
    async fn review_kept(&self, id: Uuid) -> bool {
        if let Err(e) = self.desk.store().pr_review_recorded(id).await {
            tracing::info!(session = %id, error = %e, "a recorded review is looked at again next look");
            return false;
        }
        self.plan_watch.lock().unrecorded.remove(&id);
        true
    }

    /// Keeps that Desk is done with review session `id`.
    pub(super) async fn settle_review(&self, id: Uuid) {
        self.plan_watch.lock().unrecorded.remove(&id);
        if let Err(e) = self.desk.store().pr_review_settle(id).await {
            tracing::info!(session = %id, error = %e, "a review Desk is done with stays to settle");
        }
    }

    /// Gives ticket `key`'s session `work` the changes its review session
    /// `review` of `pr` at `head` asked for (`said`, its reviewer's final
    /// reply), as its boss, and tells plan `id`'s turn: once a review, as
    /// its link keeps once it is told
    /// ([`workforce_desk::store::DeskStore::pr_review_recorded`]), and once
    /// a hub run should that fail to keep.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn changes_asked(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        review: Uuid,
        id: Uuid,
        key: &str,
        work: Uuid,
        pr: &PrRef,
        head: &str,
        said: &str,
    ) {
        // Once a hub run too, should keeping it told fail.
        if !self
            .plan_watch
            .lock()
            .done
            .insert(format!("changes:{review}"))
        {
            return;
        }
        let boss = service.agent_id.as_str();
        let merging = match self.level_now(boss, o).0 == Level::Full {
            true => Some(self.desk.merging(work, boss).await),
            false => None,
        };
        let action = Action::Nudge {
            to: Target::Session(work),
            message: review::changes_message(pr, head, said, merging),
            reply_to: None,
        };
        let by = self.by_at_level(self.by_boss(service, "Its review asked for changes."), o);
        match self.sent(&action, by).await {
            Ok(()) => self.wake_plan(id, review::changes_line(key, pr, head, merging)),
            Err(e) => {
                tracing::info!(session = %work, error = %e, "a review's changes weren't given to its session");
                self.wake_plan(
                    id,
                    format!(
                        "{key}: the review of {} at {} asked for changes, and Desk couldn't tell its session ({e}): tell it with crew.nudge.",
                        review::named(pr),
                        short(head)
                    ),
                );
            }
        }
    }

    /// Whether something `boss` asked the person about `session` is still
    /// theirs to settle (a question, or a wait given to them), or can't be
    /// read. Of a session whose hold on question `hold` is over, only
    /// another question: its waits were the hold's.
    async fn persons_to_settle(&self, boss: &str, session: Uuid, hold: Option<Uuid>) -> bool {
        let Ok(items) = self.desk.store().items_not_closed(Some(boss)).await else {
            return true;
        };
        items
            .iter()
            .filter(|i| i.session == Some(session))
            .any(|i| {
                let waits = super::waiting::is_waiting(&i.dedupe_key);
                let asks = matches!(i.kind, OpenKind::Ask | OpenKind::Confirm);
                match hold {
                    None => waits || asks,
                    Some(question) => asks && !waits && i.id != question,
                }
            })
    }

    /// Tells `session`, as `service`'s boss, that what it waited on is over:
    /// `message`, which says `said`. Done once that is on its line, whoever
    /// put it there and whatever restarted since; else why it isn't yet:
    /// something of the person's is still open ([`Self::persons_to_settle`]
    /// with `hold`), they drive it, or it couldn't be sent.
    #[allow(clippy::too_many_arguments)]
    async fn wait_over(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        session: Uuid,
        hold: Option<Uuid>,
        said: &str,
        message: String,
        why: &str,
    ) -> Result<(), Untold> {
        let boss = service.agent_id.as_str();
        if self.said_already(boss, session, hold, said).await? {
            return Ok(());
        }
        let action = Action::Nudge {
            to: Target::Session(session),
            message,
            reply_to: None,
        };
        if self.gate(&action, o) != Gate::Run {
            return Err(Untold::Failed(
                "its boss may not message it at its level".into(),
            ));
        }
        let by = self.by_at_level(self.by_boss(service, why), o);
        self.sent(&action, by).await.map_err(Untold::Failed)
    }

    /// Tells session `work`, as its boss at Act fully, that its review of
    /// `pr` at `head` is clean ([`Self::wait_over`]): the person's rules may
    /// have it wait on that, and nothing else says so. Nothing is left to
    /// tell one that closed, that `service`'s boss doesn't run, or whose
    /// pull request is no longer open as GitHub says it now, given only so
    /// long ([`github::in_time`]): the other looks wait on this one.
    pub(super) async fn clean_told(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        work: Uuid,
        pr: &PrRef,
        head: &str,
    ) -> Result<(), Untold> {
        let boss = service.agent_id.as_str();
        if !self.told_of_clean(service, o, work)? {
            return Ok(());
        }
        let pull = github::in_time(self.pull_now(service, pr)).await?;
        if pull["state"] != "open" {
            return Ok(());
        }
        let message = review::clean_message(pr, head, self.desk.merging(work, boss).await);
        let said = review::clean_said(pr, head);
        let why = "Its review is clean.";
        self.wait_over(service, o, work, None, &said, message, why)
            .await
    }

    /// Whether `session`'s line says `said` already. Why it isn't to be said
    /// now, while that is the person's to settle: something `boss` asks them
    /// about it is open (the question of its `hold` apart), or they drive it.
    async fn said_already(
        &self,
        boss: &str,
        session: Uuid,
        hold: Option<Uuid>,
        said: &str,
    ) -> Result<bool, Untold> {
        let told = self.desk.store().line_told(None, Some(session), said).await;
        if told.map_err(|e| format!("its line couldn't be read: {e:#}"))? {
            return Ok(true);
        }
        if self.persons_to_settle(boss, session, hold).await {
            return Err(Untold::Person(
                "a question about it still waits on the person: only once that is settled",
            ));
        }
        if self.person_drives(boss, session) {
            return Err(Untold::Person("the person is driving it now"));
        }
        Ok(false)
    }

    /// Leaves it to `boss` to tell session `work` that its review `review`
    /// is clean, in `said`, as Desk couldn't (`why`). One that runs as one
    /// conversation is never woken: it is told as `plan` moves on, when that
    /// is one it runs; else it is the person's to tell. Whether it was left
    /// to any of them.
    pub(super) async fn clean_untold(
        &self,
        boss: &str,
        plan: Option<Uuid>,
        review: Uuid,
        work: Uuid,
        said: &str,
        why: &str,
    ) -> bool {
        let name = self.session_name(work);
        let key = format!("clean:{review}");
        let text = format!("{said}, and Desk couldn't tell {name}, whose work it is ({why})");
        let line = format!("{text}: tell it with crew.nudge.");
        if self.runs_classic(boss) {
            self.wake_about(boss, work, key, line);
            return true;
        }
        if let Some(id) = plan {
            if self.plan_heard(id).await {
                self.wake_plan(id, line);
                return true;
            }
        }
        let text =
            format!("{text}. Tell {name}: your rules may have it wait on that before it merges.");
        self.persons_to_tell(boss, work, key, &text).await
    }

    /// Whether what is said to plan `id`'s turn reaches its boss: it runs,
    /// and the runner runs it ([`Self::runs_plan`]).
    async fn plan_heard(&self, id: Uuid) -> bool {
        let Ok(detail) = self.desk.plan(id).await else {
            return false;
        };
        let p = detail.summary.plan;
        p.state == PlanState::Running && self.runs_plan(&p).await
    }

    /// Asks the person, as `by`, to do `text` about `session`, raised as
    /// `key`: in its DM, and among what needs them until it is done. Whether
    /// that is kept. One raised before, by whichever boss, isn't raised again,
    /// a hub started again or not, once they or its boss closed it: only one that went as
    /// its session closed, or as it was no longer so
    /// ([`Self::unasked_past`]), is.
    async fn persons_to_tell(&self, by: &str, session: Uuid, key: String, text: &str) -> bool {
        match self.desk.store().item_newest_said(&key).await {
            Ok(Some(i))
                if !matches!(i.closed_by, Some(ClosedBy::Session | ClosedBy::Superseded)) =>
            {
                return true;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::info!(%session, error = %format!("{e:#}"), "whether the person was asked before couldn't be read");
                return false;
            }
        }
        let mut new = NewItem::ask(by, OpenKind::Todo, Some(session), text);
        new.dedupe_key = key;
        match self.desk.store().item_open(&new).await {
            Ok(Opened::New(i)) => {
                self.post_item(by, &i, super::items::needs_you(&i), Vec::new())
                    .await;
                true
            }
            Ok(Opened::Again(_)) => true,
            Err(e) => {
                tracing::warn!(%session, error = %format!("{e:#}"), "what a session wasn't told wasn't raised to the person");
                false
            }
        }
    }

    /// One look at every hold kept. One whose directive still stands is kept,
    /// its session closed or gone too: it can be resumed, or brought back, and
    /// what nothing asks the person of any more is said
    /// ([`Self::hold_unasked`]). One whose directive was withdrawn is over:
    /// its session is told ([`Self::hold_over_said`]), or after a few tries
    /// its boss, or the person, is ([`Self::hold_untold`]); then its question
    /// is closed and it is dropped, in that order: what fails is tried again
    /// by a later look while the hold is kept. Nothing is said to a session
    /// that closed or is gone, nor when the person had answered it: what that
    /// means is its boss's to say.
    pub(super) async fn sweep_holds(&self) {
        let store = self.desk.store();
        let holds = match store.holds().await {
            Ok(holds) => holds,
            Err(e) => {
                tracing::info!(error = %format!("{e:#}"), "the holds kept couldn't be read");
                return;
            }
        };
        for h in holds {
            // First: closed below, a question the person's answer ends the
            // hold with reads as answered.
            match store.hold_withdrawn(&h).await {
                Ok(true) => {}
                Ok(false) => {
                    self.hold_unasked(&h).await;
                    continue;
                }
                Err(_) => continue,
            }
            let open = match self.desk.view(h.session) {
                Ok(v) => v.state != SessionState::Closed,
                Err(DeskError::NotFound) => false,
                Err(_) => continue,
            };
            if open {
                let Ok(answered) = store.hold_answered(&h).await else {
                    continue;
                };
                if !answered && !self.was_left(h.question) {
                    if !self.record_due(h.question) {
                        continue;
                    }
                    if let Err(why) = self.hold_over_said(&h).await {
                        tracing::info!(session = %h.session, %why, "a session wasn't told its hold is over");
                        if !self.given_up(h.question, &why)
                            || !self.hold_untold(&h, &why.to_string()).await
                        {
                            continue;
                        }
                        self.mark_left(h.question);
                    }
                }
            }
            match store.hold_of(h.session).await {
                Ok(Some(now)) if now == h => {}
                // Another took its place, maybe on the same question, which
                // is that one's now; or it went.
                Ok(_) => {
                    self.plan_watch.lock().unrecorded.remove(&h.question);
                    continue;
                }
                Err(_) => continue,
            }
            // Nothing left to ask: closed as a met condition's is.
            let why = "The directive it was asked for no longer stands.";
            if let Err(e) = store.item_close(h.question, ClosedBy::Boss, why).await {
                tracing::info!(session = %h.session, error = %format!("{e:#}"), "an ended hold's question is closed by a later look");
                continue;
            }
            match store.hold_over(&h).await {
                Ok(_) => {
                    self.plan_watch.lock().unrecorded.remove(&h.question);
                }
                Err(e) => {
                    tracing::info!(session = %h.session, error = %format!("{e:#}"), "a hold that is over is dropped by a later look");
                }
            }
        }
    }

    /// Says that `h`, which only the person's answer ends, stands with its
    /// question closed unanswered (its session was closed, and is open
    /// again), when nothing else asks them about that session. To its boss,
    /// once a hub run, when it can be woken and ask them again: at Act
    /// fully, the only level that holds on another question. Else to the
    /// person, once ([`Self::persons_to_tell`]). Its question isn't opened
    /// again.
    async fn hold_unasked(&self, h: &Hold) {
        if h.until != Until::PersonAnswers || !self.is_open(h.session) {
            return;
        }
        let store = self.desk.store();
        let Ok(items) = store.items_not_closed(None).await else {
            return;
        };
        if items.iter().any(|i| i.id == h.question) || asked_of(&items, h.session) {
            return;
        }
        // After it is known closed: answered, it is its boss's to say.
        if !matches!(store.hold_answered(h).await, Ok(false)) {
            return;
        }
        let key = unasked_key(h);
        let text = format!(
            "{} is still on hold until the person answers, but the question it waits on closed with no answer, so nothing asks them now",
            self.session_name(h.session)
        );
        let to_boss = format!(
            "{text}: ask them again with crew.ask_person about that session, then send its hold again with crew.nudge (directive_id {}, until person_answers).",
            h.directive_id
        );
        let boss = self.boss_of_hold(h);
        let full = match self.overseer_named(&boss) {
            Some((_, o)) => self.full_now(&boss, &o),
            None => Ok(false),
        };
        // Not in force now: a later look says it.
        let Ok(full) = full else {
            return;
        };
        if full && self.runs_classic(&boss) {
            if self.plan_watch.lock().done.insert(key.clone()) {
                self.wake_about(&boss, h.session, key, to_boss);
            }
            return;
        }
        let to_person = match full {
            true => format!("{text}. Have your boss ask you again and hold it on that question, or withdraw the directive it is held for."),
            false => format!("{text}. Withdraw the directive it is held for to let it go on, or put your boss at Act fully and have it ask you again."),
        };
        self.hold_to_person(h, boss, key, &to_person).await;
    }

    /// Why to-do `i`, which [`Self::hold_unasked`] raised to the person, is
    /// past: its hold ended or is on another question, or they are asked
    /// about its session again. `None` for any other item, and while that
    /// can't be read.
    pub(super) async fn unasked_past(&self, i: &OpenItem) -> Option<(ClosedBy, String)> {
        let session = i.session.filter(|_| i.dedupe_key.starts_with(UNASKED))?;
        let still = self.still_unasked(session, &i.dedupe_key).await?;
        (!still).then(|| {
            let why = "Its hold ended, or you are asked about it again.";
            (ClosedBy::Superseded, why.into())
        })
    }

    /// Whether `session` is still on the hold known by `key`
    /// ([`unasked_key`]), and nothing asks the person about it. `None` while
    /// that can't be read.
    async fn still_unasked(&self, session: Uuid, key: &str) -> Option<bool> {
        let held = self.hold_on(session).await.ok()?;
        let items = self.desk.store().items_not_closed(None).await.ok()?;
        let still = held.is_some_and(|h| {
            h.until == Until::PersonAnswers
                && unasked_key(&h) == key
                && !items.iter().any(|q| q.id == h.question)
        });
        Some(still && !asked_of(&items, session))
    }

    /// Whether what a boss is woken to see to, known by `about`, still waits
    /// for it: a hold nothing asks the person about, or an open session that
    /// wasn't told its hold is over, or its review clean. `None` for anything
    /// else, and while that can't be read.
    pub(super) async fn still_to_see_to(&self, about: &str) -> Option<bool> {
        let (of, rest) = about.split_once(':')?;
        let store = self.desk.store();
        let (session, said) = match of {
            "unasked" => {
                let session = rest.split_once(':')?.0.parse().ok()?;
                let still = self.is_open(session) && self.still_unasked(session, about).await?;
                if !still {
                    // So again later, a look says it again.
                    self.plan_watch.lock().done.remove(about);
                }
                return Some(still);
            }
            "unheld" => {
                let (session, directive) = rest.split_once(':')?;
                let session = session.parse().ok()?;
                // Held again since: that hold is what it goes by.
                if self.hold_on(session).await.ok()?.is_some() {
                    return Some(false);
                }
                (session, merging::hold_said(directive.parse().ok()?))
            }
            "clean" => {
                let l = store.pr_review_of(rest.parse().ok()?).await.ok()??;
                (l.for_session?, review::clean_said(&l.pr, &l.head_sha?))
            }
            _ => return None,
        };
        if !self.is_open(session) {
            return Some(false);
        }
        let told = store.line_told(None, Some(session), &said).await.ok()?;
        Some(!told)
    }

    /// Tells `h`'s session, as the boss that runs it now, that `h` is over,
    /// its directive withdrawn, with what it may do with its pull request
    /// now ([`Self::wait_over`]). One no boss runs is the person's, and is
    /// told nothing.
    pub(super) async fn hold_over_said(&self, h: &Hold) -> Result<(), Untold> {
        let Some(c) = self.desk.charge_of(h.session).filter(|c| c.live()) else {
            return Ok(());
        };
        let (service, o) = self
            .overseer_named(&c.boss)
            .ok_or_else(|| "its boss isn't running here".to_string())?;
        let merging = match self.level_now(&c.boss, &o) {
            (Level::Full, _) => Some(self.desk.merging(h.session, &c.boss).await),
            // Its budget spent, it is told at once all the same: it may go on.
            (_, Some(why)) if why == FULL_SPEND_UNREAD => {
                return Err(Untold::Person(FULL_SPEND_UNREAD));
            }
            _ => None,
        };
        // Held again since on something else, or `h` couldn't be read.
        if merging == Some(Merging::Held) {
            return Err(Untold::Failed("it still reads as held".into()));
        }
        let said = merging::hold_said(h.directive_id);
        let message = merging::hold_over(h.directive_id, merging);
        let why = "The directive it was held on no longer stands.";
        self.wait_over(
            &service,
            &o,
            h.session,
            Some(h.question),
            &said,
            message,
            why,
        )
        .await
    }

    /// Leaves it to the boss that runs `h`'s session, or to the person
    /// ([`Self::of_hold`]), to tell it that `h` is over, as Desk couldn't
    /// (`untold`). Whether it was left to either.
    pub(super) async fn hold_untold(&self, h: &Hold, untold: &str) -> bool {
        let name = self.session_name(h.session);
        let text = format!(
            "The hold on {name} is over, as the directive it was for was withdrawn, and Desk couldn't tell it ({untold})"
        );
        let key = format!("unheld:{}:{}", h.session, h.directive_id);
        let to_boss = format!("{text}: tell it with crew.nudge.");
        let to_person = format!("{text}. Tell {name} it may go on, within your rules on merging.");
        self.of_hold(h, &key, to_boss, &to_person).await
    }

    /// Says what `h` needs done, known by `key`, to the boss that runs its
    /// session; to the person when that boss runs as one conversation, which
    /// is never woken, or isn't on here: then by the one that is for its
    /// group, or the main boss when none is, so that it is posted. Whether it
    /// was said to either.
    async fn of_hold(&self, h: &Hold, key: &str, to_boss: String, to_person: &str) -> bool {
        let boss = self.boss_of_hold(h);
        let here = self.overseer_named(&boss).is_some();
        if here && self.runs_classic(&boss) {
            self.wake_about(&boss, h.session, key.to_string(), to_boss);
            return true;
        }
        self.hold_to_person(h, boss, key.to_string(), to_person)
            .await
    }

    /// The boss that runs `h`'s session now, or that held it.
    fn boss_of_hold(&self, h: &Hold) -> String {
        self.desk
            .charge_of(h.session)
            .filter(|c| c.live())
            .map_or_else(|| h.boss.clone(), |c| c.boss)
    }

    /// Asks the person to do `text` about `h`'s session, known by `key`
    /// ([`Self::persons_to_tell`]): as `boss`, or when that isn't on here as
    /// the one that is for its group, or the main boss when none is, so that
    /// it is posted.
    async fn hold_to_person(&self, h: &Hold, boss: String, key: String, text: &str) -> bool {
        let by = match self.overseer_named(&boss).is_some() {
            true => boss,
            false => self
                .overseer_of_session(h.session)
                .or_else(|| self.overseer_for(&Scope::Ungrouped))
                .map_or_else(|| h.boss.clone(), |(s, _)| s.agent_id.as_str().to_string()),
        };
        self.persons_to_tell(&by, h.session, key, text).await
    }

    /// Closes review session `r` of `pr` at `head`, its review done, as
    /// its boss, and removes the worktree Desk made it read in: kept while
    /// it holds work.
    async fn close_review(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        r: &workforce_desk::model::SessionView,
        pr: &PrRef,
        head: &str,
    ) -> bool {
        if r.state == SessionState::Closed {
            review::drop_worktree(r, pr, head).await;
            return true;
        }
        let by = self.by_at_level(self.by_boss(service, "Its review is done."), o);
        match self
            .perform(
                &Action::Close {
                    session: r.id,
                    asked: false,
                },
                by,
            )
            .await
        {
            Ok(_) => true,
            Err(why) => {
                self.kept_open(
                    service.agent_id.as_str(),
                    r,
                    &format!("its review is done, and its close was refused: {why}"),
                );
                false
            }
        }
    }

    /// Desk is done with review session `r`, and closes it
    /// ([`Self::close_review`]). A close refused while it moved on since it
    /// was read (a turn begun) is tried again once it rests: Desk isn't
    /// done with it until then.
    async fn close_settled(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        r: &workforce_desk::model::SessionView,
        pr: &PrRef,
        head: &str,
    ) {
        self.settle_review(r.id).await;
        if self.close_review(service, o, r, pr, head).await {
            return;
        }
        let settle = *self.close_settle.lock();
        // Closed meanwhile (by its boss's closer), Desk is done with it too.
        let done = self.desk.view(r.id).map_or(true, |now| {
            now.state == SessionState::Closed
                || (now.updated_at == r.updated_at
                    && super::closing::at_rest(&now, Utc::now(), settle))
        });
        if !done {
            if let Err(e) = self.desk.store().pr_review_unsettle(r.id).await {
                tracing::info!(session = %r.id, error = %e, "a review whose close was refused stays settled");
            }
        }
    }

    /// Wakes plan `id`'s boss with `line`, on its own task: its turn
    /// never holds up the minute's other looks.
    fn wake_plan(&self, id: Uuid, line: String) {
        self.wake_plan_with(id, vec![line]);
    }

    /// Wakes plan `id`'s boss with `lines` in one turn, on its own task.
    pub(crate) fn wake_plan_with(&self, id: Uuid, lines: Vec<String>) {
        let Some(crew) = self.me.upgrade() else {
            return;
        };
        tokio::spawn(async move { crew.plan_turn(id, lines).await });
    }

    /// Tells the person, once a stall, that plan `p` hasn't moved in
    /// `stall_minutes` while it has work ready or in Doing and none of it
    /// works: what is stuck, in plain words.
    async fn say_stall(
        &self,
        boss: &str,
        o: &Oversight,
        p: &PlanDetail,
        busy: bool,
        stuck: &[String],
        now: DateTime<Utc>,
    ) {
        if busy || stuck.is_empty() {
            return;
        }
        let Some(moved) = last_moved(&p.tickets) else {
            return;
        };
        let minute = chrono::Duration::from_std(self.timing.minute).unwrap_or_default();
        if now - moved < minute * o.work.stall_minutes as i32 {
            return;
        }
        let once = format!("stall:{}:{}", p.summary.plan.id, moved.timestamp());
        if !self.plan_watch.lock().done.insert(once) {
            return;
        }
        let mins = (now - moved).num_milliseconds() / minute.num_milliseconds().max(1);
        let text = format!(
            "The plan “{}” hasn't moved in {} min: {}.",
            workforce_desk::crew::one_line(&p.summary.plan.goal, 120),
            mins.max(o.work.stall_minutes as i64),
            stuck.join("; ")
        );
        tracing::info!(plan = %p.summary.plan.id, "a plan stalled: the person was told");
        self.tell_dm(boss, None, &text, Saying::Report(EventKind::Problem))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(checks: Option<&str>, failed: u64) -> Option<Pull> {
        Some(Pull {
            open: true,
            head: Some("d05e8a4c0ffee".into()),
            checks: checks.map(str::to_string),
            failed,
            ..Default::default()
        })
    }

    fn merged(at: Option<&str>) -> Option<Pull> {
        Some(Pull {
            merged: true,
            merged_at: at.map(str::to_string),
            ..Default::default()
        })
    }

    #[test]
    fn what_landed_is_finished_checks_on_an_open_head_else_everything_merged() {
        // VEL-5: pending says nothing; green and red each say so.
        assert_eq!(landed(&[(191, open(Some("pending"), 0))]), None);
        assert_eq!(landed(&[(191, open(None, 0))]), None, "unread checks");
        assert_eq!(
            landed(&[(191, open(Some("success"), 0))]),
            Some(Landed::Checks {
                n: 191,
                head: "d05e8a4c0ffee".into(),
                failed: 0
            })
        );
        assert_eq!(
            landed(&[(191, open(Some("failure"), 0))]),
            Some(Landed::Checks {
                n: 191,
                head: "d05e8a4c0ffee".into(),
                failed: 1
            }),
            "red is red however many GitHub counted"
        );
        // VEL-6 and VEL-8: every one merged.
        assert_eq!(
            landed(&[(175, merged(Some("2026-11-19T14:45:32Z")))]),
            Some(Landed::Merged)
        );
        assert_eq!(
            landed(&[(184, merged(None)), (189, merged(None))]),
            Some(Landed::Merged)
        );
        // One open still pending keeps the merged one's word back.
        assert_eq!(
            landed(&[(184, merged(None)), (191, open(Some("pending"), 0))]),
            None
        );
        // One GitHub couldn't say, or none at all: nothing.
        assert_eq!(landed(&[(184, merged(None)), (9, None)]), None);
        assert_eq!(landed(&[]), None);
        // Closed unmerged: nothing landed.
        assert_eq!(landed(&[(7, Some(Pull::default()))]), None);
    }
}
