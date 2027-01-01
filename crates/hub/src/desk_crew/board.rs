//! The overseer and the board: `crew.board`, which reads the tickets that
//! are ready, being done or blocked, and the two things on the board that
//! wake the overseer: a ticket that became ready with no one on it, and a
//! session whose turn ended with its ticket still in Doing. Handing tickets
//! out and moving them are `crew.assign_ticket` and `crew.move_ticket`
//! ([`super::actions`]), behind the same gate as the rest.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::board::TicketState;
use workforce_desk::crew::{self, PartyKind};
use workforce_desk::scope::Seen;
use workforce_desk::{TicketQuery, TicketView};

use super::review::UNPASSED;
use super::tools::{cell, Bound};
use super::watcher::{as_carried, reported, Trigger};
use super::CrewHub;

pub const NAME: &str = "crew.board";

pub const DESCRIPTION: &str = "The board's tickets that matter now, by board: the ready ones (to do, \
with everything they need done), the ones being done, and the blocked ones (to do, waiting on \
tickets that aren't done), each with its key (like ACM-12), who has it (with their session or agent \
id) and what it waits on. Hand a ready ticket out with crew.assign_ticket and move one with \
crew.move_ticket, both by its key; read one in full with crew.ticket. With plan_id, one plan's tickets instead, in its order: each \
with its key, column, needs and where it runs (machine, folder, engine, model), and with briefs \
(true, or a list of keys) what each says, so you can read a ticket back before you change it. \
Its plans are the ones running or waiting; finished_plans the done and ended ones still on the board.";

pub fn schema() -> Value {
    json!({ "type": "object", "properties": {
        "plan_id": { "type": "string", "description": "One plan's tickets instead of the board (its plan_id, from plans here)" },
        "briefs": { "type": ["boolean", "array"], "items": { "type": "string" },
            "description": "With plan_id: true for every ticket's brief, or the keys of the ones to read" }
    } })
}

/// Which of the board's lists a ticket is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Column {
    Ready,
    Doing,
    Blocked,
}

impl Column {
    fn word(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Doing => "doing",
            Self::Blocked => "blocked",
        }
    }
}

/// The list `v` is on, when it is on one: a snoozed ticket is off the
/// board, and Backlog, Review, Done and Dropped are none of the three.
fn column(v: &TicketView) -> Option<Column> {
    if v.snoozed {
        return None;
    }
    match v.ticket.state {
        TicketState::Doing => Some(Column::Doing),
        TicketState::Todo if v.ready => Some(Column::Ready),
        TicketState::Todo => Some(Column::Blocked),
        _ => None,
    }
}

/// What a ticket in Doing whose session no longer runs says it has: never
/// "in progress" (VEL-1, 19 Nov).
pub(crate) const NO_SESSION: &str = "in Doing, no session";

/// Who has a ticket, with the id the overseer addresses them by. A session
/// that `live` says no longer runs doesn't have it: a ticket in Doing says
/// it has no session. A session is named only when `named` says so of
/// its id: its name may be its own words.
fn holder(
    v: &TicketView,
    live: &dyn Fn(&str) -> bool,
    login: &dyn Fn(&str) -> Option<String>,
    named: &dyn Fn(&str) -> bool,
) -> String {
    let name = |a: &crew::Party| match named(&a.id) {
        true => format!("{} ", a.name),
        false => String::new(),
    };
    match &v.ticket.assignee {
        None => String::new(),
        Some(a) => match a.kind {
            PartyKind::Session if !live(&a.id) && v.ticket.state == TicketState::Doing => {
                format!("{NO_SESSION} ({}was session {})", name(a), a.id)
            }
            PartyKind::Session if !live(&a.id) => {
                format!("{}(session {}, no longer running)", name(a), a.id)
            }
            PartyKind::Session => match login(&a.id) {
                Some(l) => format!("{}(session {}, on login {l})", name(a), a.id),
                None => format!("{}(session {})", name(a), a.id),
            },
            PartyKind::Agent => format!("{} (agent {})", a.name, a.id),
            _ => a.name.clone(),
        },
    }
}

/// The tickets of one board as a table, in the order of their columns and
/// then of the board. `waits` names what each blocked ticket waits on.
/// What a ticket waits on that another scope holds now reads as.
const ELSEWHERE: &str = "a ticket now in another group";

fn table(
    views: &[&TicketView],
    waits: &HashMap<Uuid, String>,
    live: &dyn Fn(&str) -> bool,
    login: &dyn Fn(&str) -> Option<String>,
    named: &dyn Fn(&str) -> bool,
) -> String {
    let mut rows: Vec<(Column, &TicketView)> = views
        .iter()
        .filter_map(|v| column(v).map(|c| (c, *v)))
        .collect();
    rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.ticket.rank.total_cmp(&b.1.ticket.rank))
    });
    let mut out =
        String::from("| Key | Title | Column | Has it | Waits on |\n|---|---|---|---|---|\n");
    for (c, v) in rows {
        // One it waits on that is another scope's now (it moved there) is
        // said, never named.
        let mut waiting = v
            .blockers
            .iter()
            .map(|b| waits.get(b).map_or(ELSEWHERE, String::as_str))
            .collect::<Vec<_>>();
        waiting.dedup();
        let waiting = waiting.join(", ");
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            v.key.as_deref().unwrap_or("-"),
            cell(&v.ticket.said_title()),
            c.word(),
            cell(&holder(v, live, login, named)),
            cell(&waiting),
        ));
    }
    out
}

impl CrewHub {
    /// The sessions that have `views`: those named in a clean table, which
    /// started on what carried nothing in, and the rest's names as lines of
    /// their own (a session's name is its start's words).
    async fn session_names(&self, views: &[&TicketView]) -> (HashSet<String>, Vec<String>) {
        let sessions: Vec<&crew::Party> = views
            .iter()
            .filter_map(|v| v.ticket.assignee.as_ref())
            .filter(|a| a.kind == PartyKind::Session)
            .collect();
        let clean = self
            .clean_starts(sessions.iter().map(|a| a.id.as_str()))
            .await;
        let mut theirs = std::collections::BTreeSet::new();
        for a in sessions.iter().filter(|a| !clean.contains(&a.id)) {
            theirs.insert(format!("- session {}: {}", a.id, cell(&a.name)));
        }
        (clean, theirs.into_iter().collect())
    }

    /// Of `sessions` (by id), those Desk started on what carried nothing
    /// in (`session_starts` none), read at once; none when it can't be.
    pub(super) async fn clean_starts<'a>(
        &self,
        sessions: impl IntoIterator<Item = &'a str>,
    ) -> HashSet<String> {
        let ids: Vec<Uuid> = sessions
            .into_iter()
            .filter_map(|s| s.parse().ok())
            .collect();
        if ids.is_empty() {
            return HashSet::new();
        }
        match self.desk.store().session_starts(&ids).await {
            Ok(starts) => starts
                .into_iter()
                .filter(|(_, outside)| outside.is_none())
                .map(|(id, _)| id.to_string())
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "sessions' starts couldn't be read");
                HashSet::new()
            }
        }
    }

    /// `crew.board`, for the boss `b`: the board, or with `plan_id` one
    /// plan in its sight read back, briefs too when asked.
    pub(super) async fn board_tool(&self, b: &Bound, input: &Value) -> Result<Value, String> {
        let Some(raw) = input
            .get("plan_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            if input
                .get("briefs")
                .is_some_and(|v| !v.is_null() && *v != Value::Bool(false))
            {
                return Err("Briefs are read for one plan: give its plan_id with briefs.".into());
            }
            return Box::pin(self.board(&b.seen)).await;
        };
        let briefs = super::plan::briefs_of(input)?;
        let id: Uuid = raw
            .parse()
            .map_err(|_| "That isn't a plan_id from crew.board's plans.".to_string())?;
        match self.desk.plan(id).await {
            Ok(p) if b.seen.sees(p.summary.plan.group.as_deref()) => {
                // Each brief is fenced by who wrote it: the board's by its
                // ticket's writers, one the plan holds by its boss's turn.
                let mut carries = super::plan::Carries {
                    plan: self.desk.plan_carries(&p.summary.plan).await,
                    tickets: HashMap::new(),
                };
                if briefs != super::plan::Briefs::None {
                    for t in &p.tickets {
                        let why = self.desk.ticket_carries(&t.ticket.ticket).await;
                        carries.tickets.insert(t.ticket.ticket.id, why);
                    }
                }
                Ok(json!({ "plan": super::plan::plan_out_with(&p, &briefs, &carries) }))
            }
            _ => Err(self.not_ours(&b.oversight.scope)),
        }
    }

    /// Whether session `id` (as a ticket's assignee names it) runs here
    /// now: live and not closed. A session on a machine isn't seen here:
    /// it is taken to run.
    pub(crate) fn session_runs(&self, id: &str) -> bool {
        let Ok(id) = id.parse::<Uuid>() else {
            return true;
        };
        match self.desk.view(id) {
            Ok(v) => v.live && v.state != workforce_desk::model::SessionState::Closed,
            Err(workforce_desk::DeskError::NotFound) => false,
            Err(_) => true,
        }
    }

    /// `crew.board`: what is ready, being done and blocked, board by board,
    /// of the boards `seen` sees. What a ticket waits on is named only when
    /// it is on one of those boards too.
    pub(super) async fn board(&self, seen: &Seen) -> Result<Value, String> {
        let internal = |e: workforce_desk::DeskError| {
            tracing::warn!(error = %e, "reading the board for crew.board failed");
            "The board could not be read just now.".to_string()
        };
        let mut counts: HashMap<Column, usize> = HashMap::new();
        let mut out = String::new();
        let mut boards = Vec::new();
        for b in self.desk.boards().await.map_err(internal)? {
            if !seen.sees(b.group.as_deref()) {
                continue;
            }
            let views = self
                .desk
                .tickets(b.id, &TicketQuery::default())
                .await
                .map_err(internal)?;
            boards.push((b, views));
        }
        let visible: HashSet<Uuid> = boards
            .iter()
            .flat_map(|(_, views)| views.iter().map(|v| v.ticket.id))
            .collect();
        for (b, views) in &boards {
            let on: Vec<&TicketView> = views.iter().filter(|v| column(v).is_some()).collect();
            if on.is_empty() {
                continue;
            }
            for v in &on {
                if let Some(c) = column(v) {
                    *counts.entry(c).or_default() += 1;
                }
            }
            let blockers: Vec<Uuid> = on
                .iter()
                .flat_map(|v| v.blockers.clone())
                .filter(|b| visible.contains(b))
                .collect();
            let waits = match blockers.is_empty() {
                true => HashMap::new(),
                false => self
                    .desk
                    .store()
                    .ticket_keys(&blockers)
                    .await
                    .map_err(|e| internal(workforce_desk::DeskError::Internal(e)))?,
            };
            let name = match &b.prefix {
                Some(p) => format!("{} ({p})", b.name),
                None => b.name.clone(),
            };
            // Its tickets fenced by where their words came from: the
            // person's own apart from those that may carry outside content.
            let mut clean = Vec::new();
            let mut carrying = Vec::new();
            for v in on {
                match self.desk.ticket_carries(&v.ticket).await {
                    None => clean.push(v),
                    Some(why) => carrying.push((v, why)),
                }
            }
            let rows = |views: &[&TicketView], named: &dyn Fn(&str) -> bool| {
                table(
                    views,
                    &waits,
                    &|id| self.session_runs(id),
                    &|id| {
                        let id = id.parse::<Uuid>().ok()?;
                        self.desk.view(id).ok()?.account.map(|a| a.name)
                    },
                    named,
                )
            };
            out.push_str(&format!("Board “{}”:\n", cell(&name)));
            if !clean.is_empty() {
                let (own_names, mut theirs) = Box::pin(self.session_names(&clean)).await;
                out.push_str(&as_carried(
                    &rows(&clean, &|id| own_names.contains(id)),
                    "the board's tickets",
                    None,
                ));
                out.push('\n');
                theirs.dedup();
                if !theirs.is_empty() {
                    out.push_str(&reported(
                        &theirs.join("\n"),
                        "the names of the sessions that have them",
                    ));
                    out.push('\n');
                }
            }
            if !carrying.is_empty() {
                let views: Vec<&TicketView> = carrying.iter().map(|(v, _)| *v).collect();
                let why: Vec<&str> = carrying.iter().map(|(_, w)| w.as_str()).collect();
                out.push_str(&reported(
                    &rows(&views, &|_| true),
                    &format!(
                        "the board's tickets that may carry outside content ({})",
                        why.join("; ")
                    ),
                ));
                out.push('\n');
            }
        }
        if out.is_empty() {
            out.push_str("No ticket is ready, being done or blocked.");
        }
        let count = |c: Column| counts.get(&c).copied().unwrap_or(0);
        let (plans, finished_plans) = self.plans_seen(seen).await;
        Ok(json!({
            "counts": {
                "ready": count(Column::Ready),
                "doing": count(Column::Doing),
                "blocked": count(Column::Blocked),
            },
            "table": out,
            "plans": plans,
            "finished_plans": finished_plans,
        }))
    }

    /// The plans `seen` sees, read once: those that haven't ended, with
    /// where they stand, and those done or ended, still on the board until
    /// removed (`crew.plan_update` remove).
    pub(super) async fn plans_seen(&self, seen: &Seen) -> (Value, Value) {
        use workforce_desk::plan::PlanState;
        let plans = match self.desk.plans(None, None).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "reading the plans for the overseer failed");
                return (json!([]), json!([]));
            }
        };
        let (finished, going): (Vec<_>, Vec<_>) = plans
            .into_iter()
            .filter(|s| seen.sees(s.plan.group.as_deref()))
            .partition(|s| matches!(s.plan.state, PlanState::Done | PlanState::Dropped));
        // Each goal fenced by what the boss's turn writing it had read.
        let mut shown = Vec::new();
        for s in &going {
            let carries = self.desk.plan_carries(&s.plan).await;
            shown.push(json!({
                "plan_id": s.plan.id.to_string(),
                "goal": as_carried(&s.plan.goal, "a plan's goal", carries.as_deref()),
                "state": s.plan.state.as_str(),
                "paused": s.plan.paused.map(|p| p.as_str()),
                "revision": s.plan.revision,
                "approved_revision": s.plan.approved_revision,
                "progress": s.progress,
            }));
        }
        let mut ended = Vec::new();
        for s in &finished {
            let carries = self.desk.plan_carries(&s.plan).await;
            ended.push(json!({
                "plan_id": s.plan.id.to_string(),
                "goal": as_carried(&s.plan.goal, "a plan's goal", carries.as_deref()),
                "state": s.plan.state.as_str(),
            }));
        }
        (json!(shown), json!(ended))
    }

    /// `line`, the wake for `session`'s turn ending, with its ticket if that
    /// is still in Doing.
    /// A review whose changes went to no session is said to be one too.
    pub(super) async fn with_doing(&self, session: Uuid, line: String) -> String {
        let line = match self.desk.doing_key(session).await {
            Some(key) => format!("{line}; {key} is still Doing"),
            None => line,
        };
        match self.ended_unpassed(session).await {
            true => format!("{line}. {UNPASSED}"),
            false => line,
        }
    }

    /// The tickets that became ready with no one on them since `seen` last
    /// looked, as wakes when their board's overseer may hand work out
    /// (`oversight_of` its board's group). `seen` keeps, for each board, the
    /// ready tickets nobody has, so that each is said once as it becomes
    /// so; it is kept up to date whether or not the overseer may hand work
    /// out, so that switching that on doesn't wake it for what has long been
    /// waiting. Each wake carries its board's group.
    pub(super) async fn ready_unhanded(
        &self,
        seen: &mut HashMap<Uuid, HashSet<Uuid>>,
        oversight_of: impl Fn(Option<&str>) -> Option<Oversight>,
    ) -> Vec<Trigger> {
        let Ok(boards) = self.desk.boards().await else {
            return Vec::new();
        };
        // A plan's tickets are started by its runner, never handed out.
        let planned = self
            .desk
            .store()
            .planned_tickets()
            .await
            .unwrap_or_default();
        let mut out = Vec::new();
        for b in boards {
            let Ok(views) = self.desk.tickets(b.id, &TicketQuery::default()).await else {
                continue;
            };
            let unhanded: Vec<&TicketView> = views
                .iter()
                .filter(|v| v.ready && v.ticket.assignee.is_none() && !v.snoozed)
                .filter(|v| !planned.contains(&v.ticket.id))
                .collect();
            let known = seen.entry(b.id).or_default();
            let fresh: Vec<&TicketView> = unhanded
                .iter()
                .filter(|v| !known.contains(&v.ticket.id))
                .copied()
                .collect();
            *known = unhanded.iter().map(|v| v.ticket.id).collect();
            let Some(o) = oversight_of(b.group.as_deref()) else {
                continue;
            };
            // Only a level that acts hands out what is ready.
            if !o.level.acts() || !o.act.hand_out_work {
                continue;
            }
            out.extend(fresh.into_iter().map(|v| Trigger {
                line: format!(
                    "{} “{}” is ready on the board and has no one on it yet",
                    v.key.as_deref().unwrap_or("A ticket"),
                    crew::one_line(&v.ticket.said_title(), 80),
                ),
                approvals: Vec::new(),
                hop: 0,
                about: None,
                group: b.group.clone(),
                session: None,
                handed: None,
                routine: false,
            }));
        }
        out
    }
}
