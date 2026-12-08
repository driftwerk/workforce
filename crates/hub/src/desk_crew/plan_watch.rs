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
//!   head, the session is told the result, once. Every one merged with its
//!   ticket still open, its boss is told so in a line of its plan's
//!   turn, once: whether that was the work (Done, and the close sweep
//!   closes the session and the next tickets start) or what is left is
//!   the boss's judgement, never this code's; a wait on a scheduled run is
//!   the boss's promise to check, not a session left open.
//! - **At Act fully, its pull request green** at a head no one reviewed:
//!   Desk starts its review itself, as its boss, in a worktree detached at
//!   that head ([`super::review::step`]); once the review's turn ends its
//!   verdict is recorded and the review closed. Clean, once every check
//!   passed at that head Desk approves its merge there, and the session
//!   whose work it is merges it, pinned to that head
//!   ([`CrewHub::clear_reviewed`]); Desk never merges. Changes asked for,
//!   the ticket's session is given them.
//! - **Nothing moved** for `stall_minutes` while a ticket is ready or in
//!   Doing and none works: the person is told once, in plain words, what
//!   is stuck and why. A plan whose goal the person agreed is its goal's
//!   check's instead ([`super::goal_check`]), which tells its boss alone,
//!   paused or not.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::oversight::{Level, Oversight};
use workforce_desk::board::TicketState;
use workforce_desk::charge::How;
use workforce_desk::crew::PartyKind;
use workforce_desk::model::{Origin, SessionState};
use workforce_desk::open_item::{NewItem, OpenKind};
use workforce_desk::open_item_store::Opened;
use workforce_desk::plan::PlanState;
use workforce_desk::{DeskError, PlanDetail, PlanTicketView};

use workforce_desk::plan::{PrRef, PrReview, ReviewOf};

use super::actions::{Action, Gate, Target};
use super::github_seen::Pull;
use super::review::{self, short, Merger, Reviewing, Step, Unrecorded};
use super::workspace::{self, Workspace};
use super::{AgentService, CrewHub};

/// What a session started again is told first.
pub(crate) const CHECK_FIRST: &str = "Your session ended while your ticket was still in Doing, and Desk started it again. Check what is already done first (your folder, branch, commits and pull requests) and carry on from there; don't redo it.";

/// What an item asking the person about a stopped ticket's session is
/// keyed by: `plan-stopped:{ticket}:{session}`.
const STOPPED_KEY: &str = "plan-stopped:";

/// How long after a clean review Desk still looks for its head green on
/// GitHub ([`CrewHub::clear_reviewed`]).
const CLEAR_WITHIN: chrono::Duration = chrono::Duration::days(7);

/// What came of handing an approved merge ([`CrewHub::hand_merge`]).
enum Handed {
    /// To its session, or one started for it: who merges it, for its plan's
    /// turn; none when its own running session was told.
    To(Option<String>),
    /// The person's to merge: why.
    Person(String),
    /// No one could be given it yet: why. Tried again next look.
    NotYet(String),
    /// Nothing to hand, its pull request moved on: why.
    Moot(String),
}

/// What the watchdog did, once each, by what it was about.
#[derive(Default)]
pub(crate) struct Watch {
    done: HashSet<String>,
    /// Each review Desk couldn't record yet, by its session: how many
    /// times it tried, and when it tries again.
    unrecorded: HashMap<Uuid, (u32, std::time::Instant)>,
}

/// How many times Desk tries to record a review it can't before it tells
/// the boss, once, and leaves it to them.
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
    Merged(Vec<(u64, Option<String>)>),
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
    let merged: Vec<(u64, Option<String>)> = pulls
        .iter()
        .filter_map(|(n, p)| {
            p.as_ref()
                .filter(|p| p.merged)
                .map(|p| (*n, p.merged_at.clone()))
        })
        .collect();
    (!merged.is_empty()).then_some(Landed::Merged(merged))
}

/// Whether `pull` is open with every check passed at `head`.
fn green_at(pull: &Pull, head: &str) -> bool {
    pull.open && pull.head.as_deref() == Some(head) && pull.checks.as_deref() == Some("success")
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
            self.clear_reviewed(&service, &o).await;
        }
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
            self.watch_plan(&service, &o, &detail).await;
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

    async fn watch_plan(&self, service: &Arc<AgentService>, o: &Oversight, p: &PlanDetail) {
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
                            self.rests_on(service, o, p, t, &key, v, full).await;
                        }
                    }
                }
            }
        }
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

    /// `v`, ticket `t`'s session, finished its turn with the ticket open:
    /// what its pull requests did since is said, once each; at Act fully
    /// (`full`), a green one with what follows.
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
    ) {
        let pulls = self.pulls_of(service, v).await;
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
                match self
                    .desk
                    .store()
                    .items_not_closed(Some(service.agent_id.as_str()))
                    .await
                {
                    Ok(items)
                        if items.iter().any(|i| {
                            i.session == Some(v.id)
                                && (super::waiting::is_waiting(&i.dedupe_key)
                                    || matches!(i.kind, OpenKind::Ask | OpenKind::Confirm))
                        }) =>
                    {
                        return
                    }
                    Ok(_) => {}
                    Err(_) => return,
                }
                if !self.plan_watch.lock().done.insert(once.clone()) {
                    return;
                }
                let message = match failed {
                    0 => format!(
                        "Desk checked GitHub: CI on #{n}'s head {} is green. That is CI's result only; carry on with your ticket as it stands.{}",
                        short(&head),
                        match full {
                            true => " Desk has it reviewed at that head and approves its merge once the review is clean; then you merge it. Don't merge it before then.",
                            false => "",
                        }
                    ),
                    f => format!(
                        "Desk checked GitHub: CI on #{n}'s head {} is red ({f} failed {}). Look at the failed jobs and fix them.",
                        short(&head),
                        if f == 1 { "check" } else { "checks" }
                    ),
                };
                let action = Action::Nudge {
                    to: Target::Session(v.id),
                    message,
                    reply_to: None,
                };
                let why = format!("{key}'s session waits on CI, which finished.");
                if self.gate(&action, o) != Gate::Run {
                    // The boss is told instead, as for the merged.
                    {
                        self.wake_plan(
                            p.summary.plan.id,
                            format!(
                                "{key}'s session finished its turn waiting on CI; CI on #{n}'s head {} is now {}. Tell it with crew.nudge.",
                                short(&head),
                                if failed == 0 { "green" } else { "red" }
                            ),
                        );
                    }
                    return;
                }
                let by = self.by_at_level(self.by_boss(service, &why), o);
                match self.perform(&action, by).await {
                    Ok(_) => {
                        tracing::info!(session = %v.id, n, "a session waiting on CI was told it finished");
                    }
                    Err(e) => {
                        tracing::info!(session = %v.id, error = %e, "a session waiting on CI couldn't be told");
                        self.plan_watch.lock().done.remove(&once);
                    }
                }
            }
            Some(Landed::Merged(merged)) => {
                let once = format!(
                    "merged:{}:{}:{}",
                    v.id,
                    v.prompts,
                    t.ticket.ticket.state.as_str()
                );
                if !self.plan_watch.lock().done.insert(once) {
                    return;
                }
                let tz = self.desk.timezone();
                let said: Vec<String> = merged
                    .iter()
                    .map(|(n, at)| {
                        let at = at
                            .as_deref()
                            .and_then(|a| a.parse::<DateTime<Utc>>().ok())
                            .map(|a| format!(" at {}", a.with_timezone(&tz).format("%H:%M")))
                            .unwrap_or_default();
                        format!("#{n} merged{at}")
                    })
                    .collect();
                let line = format!(
                    "{key}: {} (checked on GitHub), and its session finished its turn; {key} is still in {}. \
                     If that was its work, move {key} to Done (crew.move_ticket): its session is closed and what \
                     waits on it starts. If something is left, tell the session what (crew.nudge). If it waits on \
                     a scheduled run (a nightly), move it on and keep the check as your own promise \
                     (crew.promise) rather than leaving the session open.",
                    said.join(", "),
                    t.ticket.ticket.state.title()
                );
                self.wake_plan(p.summary.plan.id, line);
            }
        }
    }

    /// Ticket `key`'s session `v` rests with its own pull request (its
    /// folder's branch, in its origin) open and green: reviewed, or left
    /// as its review says ([`review::step`]); a clean one is cleared to
    /// merge by [`Self::clear_reviewed`].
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
            Step::Merge | Step::Settled | Step::Underway => {}
            Step::Lost => {
                self.unreviewed_once(id, key, &pr, &head, "its review ended with no verdict")
            }
            Step::Start => self.start_review(service, o, id, key, v, pr, head).await,
        }
    }

    /// One look at each pull request whose newest review `boss` recorded
    /// within [`CLEAR_WITHIN`] is clean and its merge not yet handed, at Act
    /// fully, open with every check passed at that head: one not yet
    /// cleared is cleared to merge ([`Self::clear_to_merge`]), and one
    /// cleared has its merge handed again ([`Self::have_merged`]) until it
    /// is. Whatever session's folder is on it now, or whether a plan has
    /// it, no boss turn waits on it.
    pub(super) async fn clear_reviewed(&self, service: &Arc<AgentService>, o: &Oversight) {
        let boss = service.agent_id.as_str();
        if self.level_now(boss, o).0 != Level::Full {
            return;
        }
        let since = Utc::now() - CLEAR_WITHIN;
        let Ok(reviews) = self.desk.store().pr_reviews_unhanded(boss, since).await else {
            return;
        };
        for r in reviews {
            let repo = review::full_name(&r.pr);
            let Some(pull) = self.pull(service, &repo, r.pr.number.unsigned_abs()).await else {
                continue;
            };
            if !green_at(&pull, &r.head_sha) {
                continue;
            }
            let work = match self.desk.store().pr_review_of(r.by_session).await {
                Ok(link) => link.and_then(|l| l.for_session),
                Err(e) => {
                    tracing::info!(pr = %r.pr, error = %e, "a review's work couldn't be read; looked at again next look");
                    continue;
                }
            };
            match r.cleared {
                true => self.have_merged(service, o, &r, work, pull.draft).await,
                false => self.clear_to_merge(service, o, &r, work, pull.draft).await,
            }
        }
    }

    /// Keeps that `review`, clean, has every check passed at its head: Desk
    /// approves its merge there, and hands it to whoever [`review::merger`]
    /// says ([`Self::have_merged`]). When the person has directives and
    /// they hold it ([`CrewHub::directives_hold`]), it stays uncleared,
    /// said once as they read; when they can't be read, it is looked at
    /// next look.
    async fn clear_to_merge(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        review: &PrReview,
        work: Option<Uuid>,
        draft: bool,
    ) {
        let (pr, head) = (&review.pr, review.head_sha.as_str());
        let boss = service.agent_id.as_str();
        let directed = match self.has_directives(boss, o).await {
            Ok(d) => d,
            Err(e) => {
                tracing::info!(pr = %pr, error = %e, "a merge's directives couldn't be read; looked at again next look");
                return;
            }
        };
        if directed {
            let words = self.directive_words(boss, work, o).await;
            let held_key = format!(
                "held:{}:{head}:{}",
                review::named(pr),
                super::standing::version_of(&words)
            );
            // Taken while it is decided, and kept once it holds.
            if !self.plan_watch.lock().done.insert(held_key.clone()) {
                return;
            }
            let held = self.directives_hold(service, o, review, work, &words).await;
            if !matches!(held, Ok(Some(_))) {
                self.plan_watch.lock().done.remove(&held_key);
            }
            match held {
                Ok(None) => {}
                Ok(Some(why)) => {
                    self.merge_held(service, o, review, work, &why).await;
                    return;
                }
                Err(e) => {
                    tracing::info!(pr = %pr, error = %e, "whether the person's directives hold a merge couldn't be told; looked at again next look");
                    return;
                }
            }
        }
        match self.desk.store().pr_review_clear(boss, pr, head).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                tracing::info!(pr = %pr, error = %e, "a clean review's passing checks couldn't be kept; looked at again next look");
                return;
            }
        }
        self.have_merged(service, o, review, work, draft).await;
    }

    /// Hands the merge of `review`'s pull request, approved at its head, to
    /// whoever [`review::merger`] says ([`Self::hand_merge`]), and keeps
    /// that it did; `work`'s plan's turn is told who merges it. When it is
    /// the person's, they are told in one line. When no one could be given
    /// it yet, the person is told once that it's ready for them, and each
    /// look tries again.
    async fn have_merged(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        review: &PrReview,
        work: Option<Uuid>,
        draft: bool,
    ) {
        let (pr, head) = (&review.pr, review.head_sha.as_str());
        let boss = service.agent_id.as_str();
        let key = format!("{}:{head}", review::named(pr));
        // Taken while it is handed, so a look that overlaps leaves it be.
        let handing = format!("handing:{key}");
        if !self.plan_watch.lock().done.insert(handing.clone()) {
            return;
        }
        let handed = self.hand_merge(service, o, review, work, draft).await;
        self.plan_watch.lock().done.remove(&handing);
        let by = match handed {
            Handed::To(by) => by,
            Handed::Person(why) => {
                tracing::info!(pr = %pr, %why, "an approved pull request is the person's to merge");
                self.tell_dm(boss, &review::approved_line(pr, head)).await;
                Some("the person".to_string())
            }
            Handed::NotYet(why) => {
                tracing::info!(pr = %pr, error = %why, "an approved pull request's merge wasn't handed; tried again next look");
                if self
                    .plan_watch
                    .lock()
                    .done
                    .insert(format!("unhanded:{key}"))
                {
                    self.tell_dm(boss, &review::unhanded_line(pr, head, &why))
                        .await;
                }
                return;
            }
            Handed::Moot(why) => {
                tracing::info!(pr = %pr, %why, "an approved pull request's merge has nothing to hand");
                return;
            }
        };
        if let Err(e) = self.desk.store().pr_review_handed(boss, pr, head).await {
            tracing::info!(pr = %pr, error = %e, "a merge's handing couldn't be kept; handed again next look");
        }
        if let (Some(by), Some(w)) = (by, work) {
            if let Some((id, _, key)) = self.plan_ticket_of(w).await {
                self.wake_plan(id, review::merging_line(&key, pr, head, &by));
            }
        }
    }

    /// Hands the merge of `review`'s pull request to whoever
    /// [`review::merger`] says: `work`, the session whose work it is, told
    /// while it runs, else resumed; a session started for the merge when it
    /// is gone, or can't be resumed; the person when it is theirs. A told
    /// session that couldn't be is tried again next look, never doubled.
    async fn hand_merge(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        review: &PrReview,
        work: Option<Uuid>,
        draft: bool,
    ) -> Handed {
        let (pr, head) = (&review.pr, review.head_sha.as_str());
        let view = work.and_then(|w| self.desk.view(w).ok());
        let route = review::merger(
            service.agent_id.as_str(),
            work,
            work.and_then(|w| self.desk.charge_of(w)).as_ref(),
            view.as_ref()
                .map(|v| v.live && v.state != SessionState::Closed),
        );
        let why =
            "Desk approved its merge: a clean review and passing checks are recorded at its head.";
        match route {
            Merger::Tell(w) => {
                let message = review::merge_message(pr, head, draft);
                match self.tell_as_boss(service, o, w, message, why).await {
                    Ok(()) => Handed::To(None),
                    Err(e) => Handed::NotYet(e),
                }
            }
            Merger::Resume(w) => {
                let resume = Action::Resume {
                    session: w,
                    prompt: Some(review::merge_message(pr, head, draft)),
                };
                match self.as_boss(service, o, &resume, why).await {
                    Ok(_) => Handed::To(Some("its session, resumed,".into())),
                    Err(e) => {
                        tracing::info!(pr = %pr, error = %e, "a session wasn't resumed to merge its pull request");
                        self.start_merge(service, o, review, draft, view.as_ref())
                            .await
                    }
                }
            }
            Merger::Start => {
                self.start_merge(service, o, review, draft, view.as_ref())
                    .await
            }
            Merger::Person => Handed::Person("its session is the person's, or none's".into()),
        }
    }

    /// Starts a session, as `service`'s boss, only to merge `review`'s pull
    /// request at its head, approved there ([`Self::merge_folder`]); one
    /// started already is it. A fork's is the person's.
    async fn start_merge(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        review: &PrReview,
        draft: bool,
        was: Option<&workforce_desk::model::SessionView>,
    ) -> Handed {
        let (pr, head) = (&review.pr, review.head_sha.as_str());
        let started =
            |name: &str| Handed::To(Some(format!("“{name}”, a session Desk started for it,")));
        let command = workforce_desk::plan::merge_command(pr, head);
        if let Some(s) = self
            .desk
            .list()
            .into_iter()
            .find(|v| v.state != SessionState::Closed && v.goal.contains(&command))
        {
            return started(&s.name);
        }
        let pull = match self.pull_now(service, pr).await {
            Ok(p) => p,
            Err(e) => return Handed::NotYet(e),
        };
        if !pull["head_repo"]
            .as_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(&review::full_name(pr)))
        {
            return Handed::Person("its head is in another repository".into());
        }
        if pull["state"].as_str() != Some("open") || pull["head_sha"].as_str() != Some(head) {
            return Handed::Moot("it is no longer open at that head".into());
        }
        let folder = match self.merge_folder(pr, head, was).await {
            Ok(f) => f,
            Err(e) => return Handed::NotYet(e),
        };
        let name = format!("Merge {}", review::named(pr));
        let action = Action::StartSession {
            folder,
            goal: review::merge_goal(pr, head, draft),
            name: Some(name.clone()),
            engine: None,
            model: None,
            view: None,
            worktree: None,
            fresh: true,
            review_of: None,
            pull: Some(pr.clone()),
        };
        let why = "Desk approved its merge, and the session whose work it is is gone.";
        match self.as_boss(service, o, &action, why).await {
            Ok(_) => started(&name),
            Err(e) => Handed::NotYet(e),
        }
    }

    /// Where a session merging `pr`, approved at `head`, starts: `was`'s
    /// folder, the session whose work it was, when it is at that head; else
    /// a worktree of this computer's checkout of its repository, detached
    /// at that head ([`workforce_desk::plan::merge_worktree`]).
    async fn merge_folder(
        &self,
        pr: &PrRef,
        head: &str,
        was: Option<&workforce_desk::model::SessionView>,
    ) -> Result<String, String> {
        if let Some(v) = was {
            if matches!(workspace::workspace_of(&v.cwd).await, Workspace::Repo(r) if r.head.as_deref() == Some(head))
            {
                return Ok(v.cwd.clone());
            }
        }
        let named = review::full_name(pr);
        let repo = workforce_desk::repos::repo_of(&named)
            .ok_or_else(|| format!("{named} isn't a repository Desk can find"))?;
        let desk = self.desk.clone();
        let checkout = tokio::task::spawn_blocking(move || desk.repo_checkouts(&repo))
            .await
            .map_err(|e| format!("Desk couldn't look for {named}'s checkout: {e}"))?
            .into_iter()
            .next()
            .ok_or_else(|| format!("this computer has no checkout of {named}"))?;
        let (path, _) = workforce_desk::worktree::detached(
            std::path::Path::new(&checkout.path),
            &workforce_desk::plan::merge_worktree(pr, head),
            head,
            &format!("refs/pull/{}/head", pr.number),
        )
        .await
        .map_err(|e| format!("Desk couldn't make a worktree of {named} at its head: {e}"))?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// Records that the person's directives hold `review`'s merge (`why`),
    /// as the boss's decision the person's brief shows, and tells `work`,
    /// the session whose work it is.
    async fn merge_held(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        review: &PrReview,
        work: Option<Uuid>,
        why: &str,
    ) {
        let (pr, head) = (&review.pr, review.head_sha.as_str());
        let named = review::named(pr);
        let what = format!("held the merge of {named} at {}", short(head));
        let mut d = workforce_desk::decision::BossDecision::new(
            service.agent_id.as_str(),
            workforce_desk::decision::Need::Approval,
            &what,
            why,
            workforce_desk::decision::How::Preference,
        )
        .briefly(&format!("Held {named}: {why}"), None);
        d.session = work;
        self.record(&mut d).await;
        if let Some(work) = work {
            let told = self
                .tell_as_boss(
                    service,
                    o,
                    work,
                    review::held_message(pr, head, why),
                    "The person's directives hold its merge.",
                )
                .await;
            if let Err(e) = told {
                tracing::info!(pr = %pr, error = %e, "a session wasn't told its merge is held");
            }
        }
    }

    /// Tells session `to`, as `service`'s boss would at its level, `message`
    /// for `why`.
    async fn tell_as_boss(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        to: Uuid,
        message: String,
        why: &str,
    ) -> Result<(), String> {
        let action = Action::Nudge {
            to: Target::Session(to),
            message,
            reply_to: None,
        };
        self.as_boss(service, o, &action, why).await.map(drop)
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
    /// `v`'s repository: once a head, again next look while no slot is
    /// free or it didn't start, its boss told once why it didn't.
    #[allow(clippy::too_many_arguments)]
    async fn start_review(
        &self,
        service: &Arc<AgentService>,
        o: &Oversight,
        id: Uuid,
        key: &str,
        v: &workforce_desk::model::SessionView,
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
                for_session: Some(v.id),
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
    /// gone). A clean one is cleared to merge by [`Self::clear_reviewed`];
    /// one asking for changes is given to the ticket's session.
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
                    // Kept once its plan is told: a restart between the
                    // two tells it again, never not at all.
                    if let Err(e) = self.desk.store().pr_review_recorded(r.id).await {
                        tracing::info!(session = %r.id, error = %e, "a recorded review is looked at again next look");
                        continue;
                    }
                    self.close_settled(service, o, &r, &l.pr, head).await;
                }
                Err(Unrecorded::Moving) => {}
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
                    if self.record_failed(r.id) {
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

    /// Whether Desk tries to record review session `id` now: not while it
    /// waits to try again, nor once it gave up on it.
    fn record_due(&self, id: Uuid) -> bool {
        self.plan_watch
            .lock()
            .unrecorded
            .get(&id)
            .is_none_or(|(tries, at)| *tries < RECORD_TRIES && *at <= std::time::Instant::now())
    }

    /// Review session `id` couldn't be recorded: it is tried again a look
    /// later each time, twice as long each time. Whether Desk gives up on
    /// it now, its boss to be told.
    fn record_failed(&self, id: Uuid) -> bool {
        let mut w = self.plan_watch.lock();
        let (tries, at) = w
            .unrecorded
            .entry(id)
            .or_insert((0, std::time::Instant::now()));
        *tries += 1;
        *at = std::time::Instant::now() + self.timing.minute * 2u32.pow(*tries - 1);
        *tries == RECORD_TRIES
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
        let action = Action::Nudge {
            to: Target::Session(work),
            message: review::changes_message(pr, head, said),
            reply_to: None,
        };
        let by = self.by_at_level(self.by_boss(service, "Its review asked for changes."), o);
        match self.perform(&action, by).await {
            Ok(_) => self.wake_plan(id, review::changes_line(key, pr, head)),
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
        let closed = match r.state {
            SessionState::Closed => Ok(()),
            _ => {
                let by = self.by_at_level(self.by_boss(service, "Its review is done."), o);
                self.perform(&Action::Close { session: r.id }, by)
                    .await
                    .map(drop)
            }
        };
        match closed {
            Ok(()) => {
                drop_review_worktree(r, pr, head).await;
                true
            }
            Err(why) => {
                tracing::info!(session = %r.id, %why, "a review session stays open");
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
        self.tell_dm(boss, &text).await;
    }
}

/// Removes the worktree Desk made closed review session `r` read `pr` in
/// at `head`: none other, and kept while it holds work.
pub(super) async fn drop_review_worktree(
    r: &workforce_desk::model::SessionView,
    pr: &PrRef,
    head: &str,
) {
    if !review::made_for(&r.cwd, pr, head) {
        return;
    }
    if let Err(e) = workforce_desk::worktree::remove(std::path::Path::new(&r.cwd), head).await {
        tracing::info!(session = %r.id, error = %e, "a closed review's worktree stays");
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
            Some(Landed::Merged(vec![(
                175,
                Some("2026-11-19T14:45:32Z".into())
            )]))
        );
        assert_eq!(
            landed(&[(184, merged(None)), (189, merged(None))]),
            Some(Landed::Merged(vec![(184, None), (189, None)]))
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
