//! The classic boss's state, brought onto a new conversation's work list
//! once: its asks of the person and its promises (`boss_open_items`), its
//! proposed, running and paused plans with their tickets in order, and the
//! orders its sessions hold (`boss_assignments`). Each item names the row
//! it came from as its `source`, and its id is made from that, so the
//! import runs again, on any replica, without a second copy.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_desk::assignment::{Assignment, AssignmentState};
use workforce_desk::board::TicketState;
use workforce_desk::open_item::{OpenItem, OpenKind, OpenState};
use workforce_desk::plan::PlanState;
use workforce_desk::{Desk, PlanDetail};

use super::{beyond_title, blank, clip, first_line, TEXT_MAX, WAITS_MAX};
use crate::boss::store::{BossStore, Conversation, Holder, ItemKind, ItemState, WorkItem};

/// What a classic boss still owes, and the sessions Desk has open.
#[derive(Debug, Clone, Default)]
pub struct Classic {
    pub open: Vec<OpenItem>,
    pub plans: Vec<PlanDetail>,
    pub assignments: Vec<Assignment>,
    pub sessions: HashSet<Uuid>,
}

impl Classic {
    /// What the boss agent `agent` owes on `desk`.
    pub async fn read(desk: &Desk, agent: &str) -> Result<Self> {
        let store = desk.store();
        let mut plans: Vec<_> = store
            .plans(None)
            .await?
            .into_iter()
            .filter(|p| {
                p.boss == agent
                    && matches!(
                        p.state,
                        PlanState::Proposed | PlanState::Running | PlanState::Paused
                    )
            })
            .collect();
        plans.sort_by_key(|p| (p.created_at, p.id));
        Ok(Self {
            open: store.items_not_closed(Some(agent)).await?,
            plans: futures::future::try_join_all(plans.iter().map(|p| desk.plan(p.id))).await?,
            assignments: store.assignments_live_of(agent).await?,
            sessions: desk.list().into_iter().map(|v| v.id).collect(),
        })
    }
}

fn detail(parts: impl IntoIterator<Item = Option<String>>) -> String {
    let joined = parts
        .into_iter()
        .flatten()
        .filter(|p| !p.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    clip(&joined, TEXT_MAX)
}

/// The item for the classic row `source`, with its id made from it.
/// The id of the item `conversation`'s import made of the row `source`.
fn imported_id(conversation: Uuid, source: &str) -> Uuid {
    Uuid::new_v5(&conversation, source.as_bytes())
}

/// The source of the goal a plan is imported as.
fn plan_source(plan: Uuid) -> String {
    format!("plan:{plan}")
}

/// The id of the goal `conversation`'s import made of plan `plan`, when it
/// was open then: its work is the boss's own from then on.
pub(crate) fn plan_goal(conversation: Uuid, plan: Uuid) -> Uuid {
    imported_id(conversation, &plan_source(plan))
}

fn item(
    conversation: Uuid,
    source: String,
    kind: ItemKind,
    title: String,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> WorkItem {
    WorkItem {
        kind,
        title,
        source: Some(source.clone()),
        ..blank(
            imported_id(conversation, &source),
            conversation,
            created_at,
            now,
        )
    }
}

fn of_open_item(conversation: Uuid, i: &OpenItem, now: DateTime<Utc>) -> WorkItem {
    let base = item(
        conversation,
        format!("open_item:{}", i.id),
        ItemKind::Ask,
        first_line(&i.text),
        i.opened_at,
        now,
    );
    let rest = beyond_title(&i.text);
    let parked = (i.state == OpenState::Parked)
        .then(|| format!(" (put to them {} times, then parked)", i.said_count));
    match i.kind {
        OpenKind::Ask | OpenKind::Confirm | OpenKind::Todo => WorkItem {
            detail: detail([
                rest,
                i.holding_up.as_ref().map(|h| format!("Holding up: {h}")),
                i.recommendation
                    .as_ref()
                    .map(|r| format!("You recommended: {r}")),
                (!i.options.is_empty())
                    .then(|| format!("Answers offered: {}", i.options.join(" / "))),
            ]),
            state: ItemState::Waiting,
            holder: Holder::Person,
            waits_on: Some(clip(
                &format!(
                    "{}{}",
                    match i.kind {
                        OpenKind::Todo => "the person to do it",
                        _ => "the person's answer",
                    },
                    parked.unwrap_or_default()
                ),
                WAITS_MAX,
            )),
            ..base
        },
        OpenKind::Promise | OpenKind::Order => WorkItem {
            kind: ItemKind::Promise,
            detail: detail([
                (i.kind == OpenKind::Order).then(|| "The person's order.".to_string()),
                rest,
                i.done_when.as_ref().map(|d| format!("Done when: {d}")),
            ]),
            due_at: i.due_at,
            ..base
        },
    }
}

fn ticket_state(state: TicketState) -> ItemState {
    match state {
        TicketState::Backlog | TicketState::Todo => ItemState::Open,
        TicketState::Doing => ItemState::Doing,
        TicketState::Review => ItemState::Waiting,
        TicketState::Done => ItemState::Done,
        TicketState::Dropped => ItemState::Dropped,
    }
}

/// A plan as a goal, its tickets as its tasks in the plan's order.
fn of_plan(conversation: Uuid, plan: &PlanDetail, now: DateTime<Utc>) -> Vec<WorkItem> {
    let p = &plan.summary.plan;
    let keys: HashMap<Uuid, String> = plan
        .tickets
        .iter()
        .map(|t| {
            let v = &t.ticket;
            (
                v.ticket.id,
                v.key
                    .clone()
                    .unwrap_or_else(|| format!("#{}", v.ticket.number)),
            )
        })
        .collect();
    let (state, holder, waits_on) = match p.state {
        PlanState::Proposed => (
            ItemState::Waiting,
            Holder::Person,
            Some("the person's approval of the plan".to_string()),
        ),
        PlanState::Paused => (
            ItemState::Waiting,
            Holder::Boss,
            plan.summary
                .paused_why
                .clone()
                .or_else(|| p.paused.map(|why| why.why().to_string())),
        ),
        _ => (ItemState::Doing, Holder::Boss, None),
    };
    let goal = WorkItem {
        detail: detail([
            beyond_title(&p.goal),
            p.agreed
                .as_ref()
                .map(|a| format!("Agreed in the person's words: {a}")),
        ]),
        state,
        holder,
        waits_on: waits_on.map(|w| clip(&w, WAITS_MAX)),
        ticket: p.goal_ticket.and_then(|t| keys.get(&t).cloned()),
        ..item(
            conversation,
            plan_source(p.id),
            ItemKind::Goal,
            first_line(&p.goal),
            p.created_at,
            now,
        )
    };
    let goal_id = goal.id;
    let tasks = plan.tickets.iter().enumerate().map(|(n, t)| {
        let ticket = &t.ticket.ticket;
        let key = keys.get(&ticket.id).cloned();
        let state = ticket_state(ticket.state);
        let after: Vec<&str> = t
            .ticket
            .blockers
            .iter()
            .filter_map(|b| keys.get(b).map(String::as_str))
            .collect();
        WorkItem {
            parent: Some(goal_id),
            position: n as i32,
            state,
            holder: ticket.session().map_or(Holder::Boss, Holder::Session),
            waits_on: match ticket.state {
                TicketState::Review => Some("review and merge".into()),
                _ if state.is_open() && !after.is_empty() => {
                    Some(clip(&format!("{} first", after.join(", ")), WAITS_MAX))
                }
                _ => None,
            },
            evidence: match ticket.state {
                TicketState::Done => Some(format!(
                    "{} was in Done on the board when this list began",
                    key.as_deref().unwrap_or("its ticket")
                )),
                TicketState::Dropped => Some("dropped on the board".into()),
                _ => None,
            },
            done_at: (!state.is_open()).then_some(ticket.state_at),
            ticket: key,
            ..item(
                conversation,
                format!("ticket:{}", ticket.id),
                ItemKind::Task,
                first_line(&ticket.said_title()),
                ticket.created_at,
                now,
            )
        }
    });
    std::iter::once(goal).chain(tasks).collect()
}

/// An order a session holds, under the person's order it serves, or else
/// under the task its session holds; closed upstream when its session on
/// this Desk, one of `sessions`, was closed.
fn of_assignment(
    conversation: Uuid,
    a: &Assignment,
    parents: &HashMap<String, Uuid>,
    held: &HashMap<Uuid, Uuid>,
    sessions: &HashSet<Uuid>,
    now: DateTime<Utc>,
) -> WorkItem {
    let closed = a.machine.is_none() && !sessions.contains(&a.session);
    let base = item(
        conversation,
        format!("assignment:{}", a.id),
        ItemKind::Task,
        first_line(
            a.job
                .as_deref()
                .filter(|j| !j.trim().is_empty())
                .unwrap_or(&a.text),
        ),
        a.sent_at,
        now,
    );
    WorkItem {
        parent: a
            .item
            .and_then(|i| parents.get(&format!("open_item:{i}")).copied())
            .or_else(|| held.get(&a.session).copied()),
        detail: detail([
            Some(a.text.clone()),
            a.machine.as_ref().map(|m| format!("On the machine {m}.")),
        ]),
        state: match a.state {
            _ if closed => ItemState::Dropped,
            AssignmentState::Held => ItemState::Waiting,
            _ => ItemState::Doing,
        },
        holder: Holder::Session(a.session),
        waits_on: (a.state == AssignmentState::Held && !closed)
            .then(|| "its session's old holder to stand down".to_string()),
        evidence: closed
            .then(|| "Closed upstream: its session was closed before this list began.".into()),
        done_at: closed.then_some(now),
        ..base
    }
}

/// `classic` as the items of `conversation`'s work list, parents before
/// their children, at `now`.
pub fn work_of(conversation: Uuid, classic: &Classic, now: DateTime<Utc>) -> Vec<WorkItem> {
    let owed = classic
        .open
        .iter()
        .map(|i| of_open_item(conversation, i, now))
        .chain(
            classic
                .plans
                .iter()
                .flat_map(|p| of_plan(conversation, p, now)),
        )
        .collect::<Vec<_>>();
    let parents: HashMap<String, Uuid> = owed
        .iter()
        .filter_map(|i| i.source.clone().map(|s| (s, i.id)))
        .collect();
    let held: HashMap<Uuid, Uuid> = owed
        .iter()
        .filter(|i| i.kind == ItemKind::Task && i.state.is_open())
        .filter_map(|i| match i.holder {
            Holder::Session(s) => Some((s, i.id)),
            _ => None,
        })
        .collect();
    let orders = classic
        .assignments
        .iter()
        .map(|a| of_assignment(conversation, a, &parents, &held, &classic.sessions, now))
        .collect::<Vec<_>>();
    let mut top = 0..;
    owed.into_iter()
        .chain(orders)
        .map(|i| match i.parent {
            Some(_) => i,
            None => WorkItem {
                position: top.next().unwrap_or_default(),
                ..i
            },
        })
        .collect()
}

/// Brings `classic` onto `conversation`'s work list, unless it was
/// imported already, what went stale archived as it comes, and owes the
/// list whole to its next round when it brought anything; how many items
/// it brought. Marking the conversation
/// imported is its creator's, once everything classic is brought over.
pub async fn import(
    store: &dyn BossStore,
    conversation: &Conversation,
    classic: &Classic,
) -> Result<usize> {
    if conversation.imported_at.is_some() {
        return Ok(0);
    }
    let kept: HashSet<String> = store
        .items(conversation.id, false)
        .await?
        .into_iter()
        .filter_map(|i| i.source)
        .collect();
    let now = store.now().await?;
    let new: Vec<WorkItem> = work_of(conversation.id, classic, now)
        .into_iter()
        .filter(|i| i.source.as_ref().is_none_or(|s| !kept.contains(s)))
        .collect();
    let archived: HashMap<Uuid, WorkItem> = super::stale::archived(&new, Some(now), now)
        .into_iter()
        .map(|i| (i.id, i))
        .collect();
    for item in &new {
        store
            .add_item(archived.get(&item.id).unwrap_or(item))
            .await?;
    }
    if !archived.is_empty() {
        tracing::info!(
            conversation = %conversation.id,
            archived = archived.len(),
            "stale items from classic were archived as they were brought over"
        );
    }
    if !new.is_empty() {
        store.set_reseed(conversation.id, true).await?;
    }
    Ok(new.len())
}
