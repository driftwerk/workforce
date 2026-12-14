//! What the classic boss left that went stale: a question or to-do it put to
//! the person, brought onto a work list and untouched for [`STALE`], is
//! archived, dropped with why, so the list holds what is still owed and its
//! index what still matters. What the person asked for, their orders, the
//! plans they agreed and the work under them, is never archived.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{asks, under};
use crate::boss::store::{Holder, ItemKind, ItemState, WorkItem};

/// How long an item brought from the classic boss stays untouched before
/// it is archived.
pub const STALE: chrono::Duration = chrono::Duration::days(7);

/// Whether `item` is a question or to-do the classic boss put to the
/// person, brought from it.
fn put_to_person(item: &WorkItem) -> bool {
    item.source.is_some()
        && !asks::is_ask(item)
        && item.kind == ItemKind::Ask
        && item.holder == Holder::Person
}

/// When `item` was last touched: its own time while nothing changed it
/// since it was brought over at `imported_at`.
fn touched(item: &WorkItem, imported_at: Option<DateTime<Utc>>) -> DateTime<Utc> {
    match imported_at.is_some_and(|at| item.updated_at <= at) {
        true => item.created_at,
        false => item.updated_at,
    }
}

/// The open questions and to-dos of `items` brought over at `imported_at`
/// and archived at `now`, as they are to be saved: each untouched for
/// [`STALE`], with every open item under it as stale, so nothing still owed
/// is closed under it.
pub fn archived(
    items: &[WorkItem],
    imported_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Vec<WorkItem> {
    let stale: HashSet<Uuid> = items
        .iter()
        .filter(|i| {
            i.state.is_open()
                && put_to_person(i)
                && i.due_at.is_none_or(|due| due <= now)
                && touched(i, imported_at) < now - STALE
        })
        .map(|i| i.id)
        .collect();
    items
        .iter()
        .filter(|i| stale.contains(&i.id))
        .filter(|i| {
            under(items, i.id)
                .iter()
                .all(|c| !c.state.is_open() || stale.contains(&c.id))
        })
        .map(|i| WorkItem {
            state: ItemState::Dropped,
            evidence: Some(format!(
                "Archived: brought from the classic boss and untouched since {}.",
                touched(i, imported_at).format("%-d %b %Y")
            )),
            done_at: Some(now),
            ..i.clone()
        })
        .collect()
}
