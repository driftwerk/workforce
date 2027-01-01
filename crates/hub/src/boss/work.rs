//! The boss's work list (§7 of the boss design): what it owes, who holds
//! each piece and what each waits on. It is kept in the boss store, so it
//! outlives turns, restarts, replicas and compaction. `crew.work` keeps it;
//! a `due` notice brings an item back when its time comes; an index of its
//! open items is given again whenever the conversation's context starts
//! over, and `crew.work list` reads any item whole by its handle.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, SubsecRound, Utc};
use eyre::Result;
use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::security::external_content::wrap_own_content;
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_core::text_enum;

use super::store::{
    BossStore, Conversation, Holder, ItemKind, ItemState, NewNotice, NoticeKind, WorkItem,
};

pub mod asks;
#[cfg(feature = "postgres")]
pub(crate) mod import;
mod stale;
#[cfg(test)]
mod tests;
pub(crate) mod waits;

#[cfg(feature = "postgres")]
pub use import::{import, work_of, Classic};

pub const NAME: &str = "crew.work";
/// What heads the index of the list given again.
pub const INDEX: &str = "[Your work list's open items by handle, as you keep it with crew.work]";
/// How the index tells the boss to read an item whole.
const INDEX_READS: &str = "crew.work list with an item's handle as id reads it whole, with everything under it, closed items too; update, done and drop take its handle as well.";

/// The most items the boss itself keeps open: a runaway stop. The person's
/// asks and what came from the classic boss take none of it.
pub const OPEN_MAX: usize = 200;
/// From how many of [`OPEN_MAX`] the boss is told its space is short.
const SPACE_SHORT: usize = OPEN_MAX * 9 / 10;
/// The most characters the index of the list given again takes, all told,
/// and the most a list read takes.
const INDEX_CHARS: usize = 6_000;
const LIST_CHARS: usize = 40_000;
/// What the index's header, fence and closing lines are given of it.
const INDEX_FRAME: usize = 1_000;
/// How much of an item's title and of an outside holder the index shows.
const INDEX_TITLE: usize = 80;
const INDEX_WHO: usize = 40;
/// How many of an id's first characters are its handle.
pub(super) const HANDLE: usize = 8;
/// How many of the items a handle shared by several names are said.
const AMBIGUOUS_SHOWN: usize = 10;
/// The most tasks one goal is added with.
const TASKS_MAX: usize = 50;
pub(super) const TITLE_MAX: usize = 200;
/// The most characters a piece of work's name takes.
pub(crate) const NAME_MAX: usize = 60;
/// How many characters of its title a piece of work with no name is shown
/// by.
const UNNAMED_SHOWN: usize = 48;
/// A ticket's key, a PR, an id or a time.
const REF_MAX: usize = 100;
const WAITS_MAX: usize = 500;
const TEXT_MAX: usize = 2_000;
/// How much of an item's detail and evidence the list shows.
const SHOWN_MAX: usize = 300;
/// The most closed items the list shows under one open parent: the latest.
const CLOSED_SHOWN: usize = 5;
/// The most items the Floor is shown of one list, in its order: past it, as
/// an import can take a list, it is told how many more there are. An item
/// a session holds is shown past it, so the session's tile says so.
pub const FLOOR_MAX: usize = 250;

const DESCRIPTION: &str = "Your work list: what you owe the person, who holds each piece and what it waits on. Each thing the person writes to you is on it already as an ask, named by its handle where you are given their words. It stays open until you close it (done here, or done: true with crew.tell_person), and closes only once your reply reached them with crew.tell_person after they asked it; when the work goes on, hold it with what it waits on; an ask left open with nothing it waits on comes back to you to carry on. It outlives your turns, restarts and compaction, an index of its open items by handle is given back to you after a compaction, and the person sees it above your conversation with them. Keep it as you decide, not afterwards. add an item (a goal with its tasks in order, a task, an ask, a promise you made), update what changes (its state, holder, ticket, PR, watch, what it waits on, when it is due), done with evidence (the merged PR, the green run, the ticket's column) once you have checked it, drop what is no longer owed, list to read it, or one item whole with everything under it by its handle. Name an item by its handle or its id. due_at brings the item back to you as a notice at that time.";

text_enum!(Act {
    Add => "add",
    Update => "update",
    Done => "done",
    Drop => "drop",
    List => "list",
});

/// What a call does to the list: the rows to add and to save, in order,
/// and what to tell the boss.
#[derive(Debug, Default, PartialEq)]
struct Change {
    add: Vec<WorkItem>,
    save: Vec<WorkItem>,
    /// The item said done that is already.
    already: Option<Uuid>,
    said: String,
}

/// The fields a call names: each absent, or said to a value; an optional
/// one may be said to nothing.
#[derive(Debug, Default)]
struct Fields {
    kind: Option<ItemKind>,
    title: Option<String>,
    name: Option<Option<String>>,
    detail: Option<String>,
    parent: Option<Option<Uuid>>,
    position: Option<i32>,
    state: Option<ItemState>,
    holder: Option<Holder>,
    ticket: Option<Option<String>>,
    pr: Option<Option<String>>,
    watch: Option<Option<Uuid>>,
    waits_on: Option<Option<String>>,
    due_at: Option<Option<DateTime<Utc>>>,
}

impl Fields {
    fn is_empty(&self) -> bool {
        self.kind.is_none()
            && self.title.is_none()
            && self.name.is_none()
            && self.detail.is_none()
            && self.parent.is_none()
            && self.position.is_none()
            && self.state.is_none()
            && self.holder.is_none()
            && self.ticket.is_none()
            && self.pr.is_none()
            && self.watch.is_none()
            && self.waits_on.is_none()
            && self.due_at.is_none()
    }

    fn read(input: &Value, items: &[WorkItem]) -> Result<Self, String> {
        Ok(Self {
            kind: word(input, "kind")?
                .map(|k| {
                    ItemKind::parse(&k)
                        .map_err(|_| "kind is goal, task, ask or promise.".to_string())
                })
                .transpose()?,
            title: text(input, "title", TITLE_MAX)?
                .map(|t| {
                    t.map(|t| one_line(&t))
                        .ok_or_else(|| "A title can't be empty.".to_string())
                })
                .transpose()?,
            name: text(input, "name", TEXT_MAX)?
                .map(|n| n.as_deref().map(work_name).transpose())
                .transpose()?,
            detail: text(input, "detail", TEXT_MAX)?.map(Option::unwrap_or_default),
            parent: item_id(input, "parent", items)?,
            position: match &input["position"] {
                Value::Null => None,
                v => Some(
                    v.as_i64()
                        .and_then(|p| i32::try_from(p).ok())
                        .filter(|p| *p >= 0)
                        .ok_or_else(|| "position is a whole number from 0.".to_string())?,
                ),
            },
            state: word(input, "state")?.map(|s| open_state(&s)).transpose()?,
            holder: word(input, "holder")?
                .map(|h| {
                    Holder::parse(&h).map_err(|_| {
                        "holder is session:<id>, person, boss or outside:<who>.".to_string()
                    })
                })
                .transpose()?,
            ticket: text(input, "ticket", REF_MAX)?,
            pr: text(input, "pr", REF_MAX)?,
            watch: id(input, "watch")?,
            waits_on: text(input, "waits_on", WAITS_MAX)?,
            due_at: text(input, "due_at", REF_MAX)?
                .map(|due| due.as_deref().map(due_time).transpose())
                .transpose()?,
        })
    }

    /// `item` with these fields as said; reopened when it was closed and
    /// is given an open state.
    fn onto(self, item: WorkItem) -> WorkItem {
        let reopens = !item.state.is_open() && self.state.is_some();
        WorkItem {
            kind: self.kind.unwrap_or(item.kind),
            title: self.title.unwrap_or(item.title),
            name: self.name.unwrap_or(item.name),
            detail: self.detail.unwrap_or(item.detail),
            parent: self.parent.unwrap_or(item.parent),
            position: self.position.unwrap_or(item.position),
            state: self.state.unwrap_or(item.state),
            holder: self.holder.unwrap_or(item.holder),
            ticket: self.ticket.unwrap_or(item.ticket),
            pr: self.pr.unwrap_or(item.pr),
            watch: self.watch.unwrap_or(item.watch),
            waits_on: self.waits_on.unwrap_or(item.waits_on),
            due_at: self.due_at.unwrap_or(item.due_at),
            evidence: if reopens { None } else { item.evidence },
            done_at: if reopens { None } else { item.done_at },
            ..item
        }
    }
}

/// `text` on one line, its runs of white space one space each.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The name `said` gives a piece of work, on one line, or why it can't be
/// one: it is empty or longer than [`NAME_MAX`] characters.
pub(crate) fn work_name(said: &str) -> Result<String, String> {
    let name = one_line(said);
    match name.chars().count() {
        0 => Err("name it in a few words (name).".into()),
        n if n > NAME_MAX => Err(format!("name is at most {NAME_MAX} characters.")),
        _ => Ok(name),
    }
}

/// How a piece of work is shown by name: its name, else the start of its
/// title.
pub(crate) fn name_of(item: &WorkItem) -> String {
    item.name
        .clone()
        .unwrap_or_else(|| clip(&item.title, UNNAMED_SHOWN))
}

/// The string at `key`, trimmed: absent, or said, to nothing when empty.
fn text(input: &Value, key: &str, max: usize) -> Result<Option<Option<String>>, String> {
    match &input[key] {
        Value::Null if input.get(key).is_none() => Ok(None),
        Value::Null => Ok(Some(None)),
        Value::String(s) => {
            let s = s.trim();
            match s.chars().count() > max {
                true => Err(format!("{key} is at most {max} characters.")),
                false => Ok(Some((!s.is_empty()).then(|| s.to_string()))),
            }
        }
        _ => Err(format!("{key} is a string.")),
    }
}

/// A word at `key`, when one is said.
fn word(input: &Value, key: &str) -> Result<Option<String>, String> {
    Ok(text(input, key, REF_MAX)?.flatten())
}

/// A watch's id at `key`: absent, or said, to none when empty.
fn id(input: &Value, key: &str) -> Result<Option<Option<Uuid>>, String> {
    text(input, key, REF_MAX)?
        .map(|v| {
            v.map(|s| {
                s.parse()
                    .map_err(|_| format!("{key} is an id, as crew.watch gives it."))
            })
            .transpose()
        })
        .transpose()
}

/// The item of `items` at `key`, by its id or its handle: absent, or said,
/// to none when empty.
fn item_id(input: &Value, key: &str, items: &[WorkItem]) -> Result<Option<Option<Uuid>>, String> {
    text(input, key, REF_MAX)?
        .map(|v| v.map(|s| resolved(items, &s)).transpose())
        .transpose()
}

/// The one of `items` `said` names: by its id, or by its handle or any
/// longer start of its id, so long as no other item's id starts so.
pub(super) fn resolved(items: &[WorkItem], said: &str) -> Result<Uuid, String> {
    if said.chars().count() < HANDLE {
        return Err(format!(
            "Say which item: its handle ({HANDLE} characters) or id."
        ));
    }
    let said = said
        .parse::<Uuid>()
        .map_or_else(|_| said.to_ascii_lowercase(), |id| id.to_string());
    let named: Vec<&WorkItem> = items
        .iter()
        .filter(|i| i.id.to_string().starts_with(&said))
        .collect();
    match named.as_slice() {
        [] => Err(format!("No item {said} is on your work list.")),
        [one] => Ok(one.id),
        many => Err(format!(
            "{said} starts the ids of {} items: say the whole id of one of them: {}.",
            many.len(),
            many.iter()
                .take(AMBIGUOUS_SHOWN)
                .map(|i| format!("“{}” {}", clip(&i.title, INDEX_TITLE), i.id))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The short name an item is given by: the start of its id.
pub(crate) fn handle(id: Uuid) -> String {
    id.to_string()[..HANDLE].to_string()
}

/// Refuses a due time already passed, as it would never come back, and a
/// watch that isn't one of the conversation's open `watches`.
fn checked(fields: &Fields, now: DateTime<Utc>, watches: &HashSet<Uuid>) -> Result<(), String> {
    match (fields.due_at, fields.watch) {
        (Some(Some(due)), _) if due <= now => Err(format!(
            "due_at {} has passed: say a time to come.",
            when(due)
        )),
        (_, Some(Some(watch))) if !watches.contains(&watch) => Err(format!(
            "No watch {watch} is open: start one with crew.watch, or say the id it gave."
        )),
        _ => Ok(()),
    }
}

fn open_state(s: &str) -> Result<ItemState, String> {
    match ItemState::parse(s) {
        Ok(state) if state.is_open() => Ok(state),
        Ok(_) => Err("Close an item with action done (with evidence) or drop.".into()),
        Err(_) => Err("state is open, doing or waiting.".into()),
    }
}

fn due_time(s: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc).trunc_subsecs(6))
        .map_err(|_| "due_at is a time like 2026-12-10T16:00:00Z.".into())
}

fn when(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// `text` trimmed, and cut to at most `max` characters.
pub(super) fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.chars().count() > max {
        true => format!("{}…", text.chars().take(max - 1).collect::<String>()),
        false => text.to_string(),
    }
}

/// A title from `text`: its first line with words on it.
fn first_line(text: &str) -> String {
    clip(
        text.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("(no words)"),
        TITLE_MAX,
    )
}

/// `text` whole, when its title doesn't say all of it.
fn beyond_title(text: &str) -> Option<String> {
    (text.trim().lines().count() > 1 || text.trim().chars().count() > TITLE_MAX)
        .then(|| text.to_string())
}

/// A new open task of the boss's, made at `created_at`.
pub(crate) fn blank(
    id: Uuid,
    conversation: Uuid,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> WorkItem {
    WorkItem {
        id,
        conversation,
        parent: None,
        position: 0,
        kind: ItemKind::Task,
        title: String::new(),
        name: None,
        detail: String::new(),
        state: ItemState::Open,
        holder: Holder::Boss,
        ticket: None,
        pr: None,
        watch: None,
        waits_on: None,
        due_at: None,
        due_told_at: None,
        evidence: None,
        source: None,
        carries: 0,
        carry_at: None,
        replied_at: None,
        work: Vec::new(),
        work_rev: 0,
        created_at,
        updated_at: now,
        done_at: None,
        held_by: None,
    }
}

fn open_count(items: &[WorkItem]) -> usize {
    items.iter().filter(|i| i.state.is_open()).count()
}

/// How many of `items` the boss itself added are open: what [`OPEN_MAX`]
/// bounds.
fn own_open(items: &[WorkItem]) -> usize {
    items
        .iter()
        .filter(|i| i.state.is_open() && i.source.is_none())
        .count()
}

/// What the boss is told when its own open items fill [`OPEN_MAX`].
fn full(own: usize) -> String {
    format!(
        "{own} items you added are open, and a list keeps at most {OPEN_MAX} of them: close or \
         drop what is finished first (crew.work list shows them). The person's asks are kept \
         however full it is."
    )
}

/// What the boss is told when `own` of its own open items leave little
/// space, if they do.
fn space(own: usize) -> Option<String> {
    (own >= SPACE_SHORT).then(|| {
        format!(
            "Space is short: {own} of the {OPEN_MAX} places for items you add are taken. Close \
             or drop what is finished; the person's asks are kept however full it is."
        )
    })
}

fn holder_words(holder: &Holder) -> String {
    match holder {
        Holder::Session(id) => format!("session {id}"),
        Holder::Person => "the person".into(),
        Holder::Boss => "you".into(),
        Holder::Outside(who) => who.clone(),
    }
}

/// One item on one line, as the boss reads it.
fn line(item: &WorkItem) -> String {
    line_within(item, SHOWN_MAX)
}

/// [`line`], its evidence cut to `max` characters.
fn line_within(item: &WorkItem, max: usize) -> String {
    let closed = item.evidence.as_deref().and_then(|e| match item.state {
        ItemState::Done => Some(format!("shown by: {}", clip(e, max))),
        ItemState::Dropped => Some(format!("why: {}", clip(e, max))),
        _ => None,
    });
    [
        Some(format!(
            "“{}” [{}] {} {}",
            item.title,
            item.state.as_str(),
            item.kind.as_str(),
            handle(item.id)
        )),
        item.name.as_ref().map(|n| format!("named {n}")),
        Some(format!("held by {}", holder_words(&item.holder))),
        item.ticket.as_ref().map(|t| format!("ticket {t}")),
        item.pr.as_ref().map(|p| format!("PR {p}")),
        item.watch.map(|w| format!("watch {w}")),
        item.waits_on.as_ref().map(|w| format!("waits on {w}")),
        item.due_at.map(|d| format!("due {}", when(d))),
        closed,
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

/// `items` by the parent each stands under, `None` for the top.
fn by_parent<'a>(
    items: impl IntoIterator<Item = &'a WorkItem>,
) -> HashMap<Option<Uuid>, Vec<&'a WorkItem>> {
    let items: Vec<&WorkItem> = items.into_iter().collect();
    let ids: HashSet<Uuid> = items.iter().map(|i| i.id).collect();
    items
        .into_iter()
        .fold(HashMap::new(), |mut children, item| {
            children
                .entry(item.parent.filter(|p| ids.contains(p)))
                .or_default()
                .push(item);
            children
        })
}

/// The items of `children` as a tree in their order, each with its depth:
/// an item whose parent isn't among them stands at the top.
fn in_order<'a>(children: &HashMap<Option<Uuid>, Vec<&'a WorkItem>>) -> Vec<(usize, &'a WorkItem)> {
    fn walk<'a>(
        under: Option<Uuid>,
        depth: usize,
        children: &HashMap<Option<Uuid>, Vec<&'a WorkItem>>,
    ) -> Vec<(usize, &'a WorkItem)> {
        children
            .get(&under)
            .into_iter()
            .flatten()
            .flat_map(|item| {
                std::iter::once((depth, *item)).chain(walk(Some(item.id), depth + 1, children))
            })
            .collect()
    }
    walk(None, 0, children)
}

/// `items` as a tree under their parents, in their order, an entry each,
/// what they say cut to `max` characters.
fn render(items: &[WorkItem], max: usize) -> Vec<String> {
    in_order(&by_parent(items))
        .into_iter()
        .map(|(depth, item)| {
            let indent = "  ".repeat(depth);
            let detail = (!item.detail.is_empty())
                .then(|| format!("\n{indent}  {}", clip(&one_line(&item.detail), max)));
            format!(
                "{indent}- {}{}",
                line_within(item, max),
                detail.unwrap_or_default()
            )
        })
        .collect()
}

/// As many of `entries` as `chars` characters and `most` entries hold, in
/// their order, and how many are left out.
pub(super) fn cut(entries: Vec<String>, most: usize, chars: usize) -> (Vec<String>, usize) {
    let all = entries.len();
    let kept: Vec<String> = entries
        .into_iter()
        .take(most)
        .scan(0, |used, entry| {
            *used += entry.chars().count() + 1;
            (*used <= chars).then_some(entry)
        })
        .collect();
    let left = all - kept.len();
    (kept, left)
}

/// `entries` cut to what a list read holds, and what reads the rest.
fn listed(entries: Vec<String>, rest: &str) -> String {
    let (kept, left) = cut(entries, usize::MAX, LIST_CHARS);
    let more = (left > 0).then(|| format!("\n{left} more aren't shown: {rest}"));
    format!("{}{}", kept.join("\n"), more.unwrap_or_default())
}

/// Who holds an item, as the person's Floor shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShownHolder {
    /// The session, by its id, so Desk shows the item on its tile.
    Session {
        session: Uuid,
    },
    Person,
    Boss,
    Outside {
        who: String,
    },
}

impl From<&Holder> for ShownHolder {
    fn from(holder: &Holder) -> Self {
        match holder {
            Holder::Session(session) => Self::Session { session: *session },
            Holder::Person => Self::Person,
            Holder::Boss => Self::Boss,
            Holder::Outside(who) => Self::Outside { who: who.clone() },
        }
    }
}

/// An item as the person's Floor shows it: no id of its own, its children
/// under it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShownItem {
    pub kind: ItemKind,
    pub title: String,
    pub detail: String,
    pub state: ItemState,
    pub holder: ShownHolder,
    pub ticket: Option<String>,
    pub pr: Option<String>,
    pub waits_on: Option<String>,
    pub due_at: Option<DateTime<Utc>>,
    pub evidence: Option<String>,
    pub children: Vec<ShownItem>,
}

/// The list as the person's Floor shows it: what `crew.work list` reads of
/// it ([`current`]), as a tree in its order, cut after `max` items but for
/// each open item a session holds, shown with the items it stands under;
/// and how many more there are.
pub fn shown(items: &[WorkItem], max: usize) -> (Vec<ShownItem>, usize) {
    fn under(
        parent: Option<Uuid>,
        children: &HashMap<Option<Uuid>, Vec<&WorkItem>>,
        held: &HashSet<Uuid>,
        room: &mut usize,
    ) -> Vec<ShownItem> {
        children
            .get(&parent)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let fits = room.checked_sub(1).map(|left| *room = left).is_some();
                (fits || held.contains(&item.id)).then(|| ShownItem {
                    kind: item.kind,
                    title: item.title.clone(),
                    detail: clip(&item.detail, SHOWN_MAX),
                    state: item.state,
                    holder: (&item.holder).into(),
                    ticket: item.ticket.clone(),
                    pr: item.pr.clone(),
                    waits_on: item.waits_on.as_deref().map(|w| clip(w, SHOWN_MAX)),
                    due_at: item.due_at,
                    evidence: item.evidence.as_deref().map(|e| clip(e, SHOWN_MAX)),
                    children: under(Some(item.id), children, held, room),
                })
            })
            .collect()
    }
    fn count(tree: &[ShownItem]) -> usize {
        tree.iter().map(|i| 1 + count(&i.children)).sum()
    }
    let current = current(items);
    let mut room = max;
    let tree = under(
        None,
        &by_parent(&current),
        &session_held(&current),
        &mut room,
    );
    let more = current.len() - count(&tree);
    (tree, more)
}

/// Each open item of `items` a session holds, and each item it stands
/// under among them.
fn session_held(items: &[WorkItem]) -> HashSet<Uuid> {
    let parents: HashMap<Uuid, Option<Uuid>> = items.iter().map(|i| (i.id, i.parent)).collect();
    let mut held = HashSet::new();
    for item in items
        .iter()
        .filter(|i| i.state.is_open() && matches!(i.holder, Holder::Session(_)))
    {
        std::iter::successors(Some(item.id), |id| {
            parents[id].filter(|p| parents.contains_key(p))
        })
        .take_while(|id| held.insert(*id))
        .for_each(drop);
    }
    held
}

/// What `crew.work list` reads of the list: every open item, and the latest
/// closed ones beside them under an open parent, so a goal's finished
/// tasks still show where it stands.
pub fn current(items: &[WorkItem]) -> Vec<WorkItem> {
    let open: HashSet<Uuid> = items
        .iter()
        .filter(|i| i.state.is_open())
        .map(|i| i.id)
        .collect();
    let mut closed: HashMap<Uuid, Vec<&WorkItem>> = HashMap::new();
    for item in items.iter().filter(|i| !i.state.is_open()) {
        if let Some(parent) = item.parent.filter(|p| open.contains(p)) {
            closed.entry(parent).or_default().push(item);
        }
    }
    let shown: HashSet<Uuid> = closed
        .into_values()
        .flat_map(|mut under| {
            under.sort_by_key(|i| std::cmp::Reverse((i.done_at, i.updated_at)));
            under.into_iter().take(CLOSED_SHOWN).map(|i| i.id)
        })
        .collect();
    items
        .iter()
        .filter(|i| i.state.is_open() || shown.contains(&i.id))
        .cloned()
        .collect()
}

fn fenced(text: &str) -> String {
    wrap_own_content(text, "your work list").wrapped_content
}

/// The index of the list given again when the conversation's context
/// starts over (after a compaction, on a fresh transcript, on its first
/// turn): its open items as a tree in their order, each by its handle,
/// state, title and holder, with how many closed items stand under it;
/// never the closed items themselves, and never past [`OPEN_MAX`] items or
/// [`INDEX_CHARS`] characters, kept by [`urgency`] and shown as a tree of
/// what is kept.
pub fn regiven(items: &[WorkItem]) -> String {
    regiven_as(INDEX, items)
}

/// [`regiven`]'s index of `items` headed `head`.
pub(crate) fn regiven_as(head: &str, items: &[WorkItem]) -> String {
    let open: Vec<&WorkItem> = items.iter().filter(|i| i.state.is_open()).collect();
    let open_ids: HashSet<Uuid> = open.iter().map(|i| i.id).collect();
    let closed_under = items
        .iter()
        .filter(|i| !i.state.is_open())
        .filter_map(|i| i.parent.filter(|p| open_ids.contains(p)))
        .fold(HashMap::<Uuid, usize>::new(), |mut counts, parent| {
            *counts.entry(parent).or_default() += 1;
            counts
        });
    let entry = |(depth, item): (usize, &WorkItem)| {
        indexed(depth, item, closed_under.get(&item.id).copied())
    };
    let mut ranked = in_order(&by_parent(open.iter().copied()));
    ranked.sort_by_key(|(_, item)| urgency(item));
    let (fits, _) = cut(
        ranked.iter().copied().map(entry).collect(),
        OPEN_MAX,
        INDEX_CHARS - INDEX_FRAME,
    );
    let kept: HashSet<Uuid> = ranked
        .iter()
        .take(fits.len())
        .map(|(_, item)| item.id)
        .collect();
    let shown: Vec<String> = in_order(&by_parent(
        open.iter().copied().filter(|item| kept.contains(&item.id)),
    ))
    .into_iter()
    .map(entry)
    .collect();
    let left = open.len() - shown.len();
    let closed_elsewhere = items.len() - open.len() - closed_under.values().sum::<usize>();
    let listing = match shown.is_empty() {
        true => "Nothing is open on it.".to_string(),
        false => shown.join("\n"),
    };
    let body = std::iter::once(listing)
        .chain((left > 0).then(|| {
            format!(
                "{} not shown: crew.work list reads them.",
                counted(left, "more open item")
            )
        }))
        .chain((closed_elsewhere > 0).then(|| {
            format!(
                "{} under no open item: crew.work list with all reads them.",
                counted(closed_elsewhere, "closed item")
            )
        }))
        .chain(space(own_open(items)))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{head}\n{INDEX_READS}\n{}", fenced(&body))
}

/// How soon `item` is to be seen again, the least first: the person's
/// asks, promises to them and what waits on them, then what is being done,
/// then the rest.
fn urgency(item: &WorkItem) -> u8 {
    match (&item.kind, &item.holder, &item.state) {
        (ItemKind::Ask | ItemKind::Promise, _, _) | (_, Holder::Person, _) => 0,
        (_, _, ItemState::Doing) => 1,
        _ => 2,
    }
}

/// `n` of `what`, as said.
fn counted(n: usize, what: &str) -> String {
    match n {
        1 => format!("1 {what}"),
        n => format!("{n} {what}s"),
    }
}

/// `item`'s line in the index, `depth` deep, with `closed` items under it.
fn indexed(depth: usize, item: &WorkItem, closed: Option<usize>) -> String {
    let holder = match &item.holder {
        Holder::Outside(who) => clip(who, INDEX_WHO),
        holder => holder_words(holder),
    };
    let title = clip(&one_line(&item.title), INDEX_TITLE);
    let closed = closed.map(|n| format!(" · {n} closed")).unwrap_or_default();
    format!(
        "{}- {} [{}] {title} · {holder}{closed}",
        "  ".repeat(depth),
        handle(item.id),
        item.state.as_str()
    )
}

/// The `due` notice of `item`, due at `due_at`: one per item and due time.
pub fn due_notice(item: &WorkItem, due_at: DateTime<Utc>) -> NewNotice {
    NewNotice {
        conversation: item.acting(),
        kind: NoticeKind::Due,
        source: "hub".into(),
        about: Some(format!("item:{}", item.id)),
        dedupe: format!("due:{}:{}", item.id, due_at.timestamp_micros()),
        text: format!(
            "Due now: you set this to come back to you at {}.\n{}",
            when(due_at),
            fenced(&line(item))
        ),
        at: due_at,
        digest: None,
    }
}

/// What a sweep of due items did: the conversations it recorded a `due`
/// notice for, with its `seq`, to wake; the items it couldn't; and the asks
/// given up on whose person is still to be told, each with the conversation
/// to wake for it.
#[derive(Debug, Default)]
pub struct Told {
    pub told: Vec<(Uuid, i64)>,
    pub failed: Vec<Uuid>,
    pub given_up: Vec<(Uuid, Uuid)>,
}

/// Records the `due` notice of up to `limit` items whose time has come,
/// each once however many replicas sweep, past the items in `skipping`
/// (ones that failed of late), so they never hold up the rest. An ask whose
/// work was never heard to end has no notice: it is due again while
/// `at_work` finds one of its sessions still at work, else it comes back
/// to the boss now ([`waits::come_due`]).
pub async fn tell_due<F, Fut>(
    store: &dyn BossStore,
    limit: usize,
    skipping: &HashSet<Uuid>,
    at_work: F,
) -> Result<Told>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Option<bool>>,
{
    let mut told = Told::default();
    let due = store.due_items(limit + skipping.len()).await?;
    for item in due
        .into_iter()
        .filter(|i| !skipping.contains(&i.id))
        .take(limit)
    {
        let Some(due_at) = item.due_at else { continue };
        let fired = match waits::work_waited(&item) {
            true => waits::come_due(store, &item, &at_work).await.map(|()| None),
            false => {
                store
                    .fire_due(item.id, due_at, &due_notice(&item, due_at))
                    .await
            }
        };
        match fired {
            Ok(Some(seq)) => told.told.push((item.acting(), seq)),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(item = %item.id, error = %e, "a work item's due notice wasn't recorded");
                told.failed.push(item.id);
            }
        }
    }
    Ok(told)
}

/// Every item under `id`, at any depth.
pub(crate) fn under(items: &[WorkItem], id: Uuid) -> Vec<&WorkItem> {
    let mut found = Vec::new();
    let mut seen = HashSet::from([id]);
    let mut next = vec![id];
    while let Some(parent) = next.pop() {
        for child in items.iter().filter(|i| i.parent == Some(parent)) {
            if seen.insert(child.id) {
                found.push(child);
                next.push(child.id);
            }
        }
    }
    found
}

fn named(items: &[WorkItem], id: Option<Uuid>) -> Result<&WorkItem, String> {
    let id = id.ok_or("Say which item: its handle or id, as crew.work list gives it.")?;
    items
        .iter()
        .find(|i| i.id == id)
        .ok_or_else(|| format!("No item {id} is on your work list."))
}

/// Where an item may go under `parent`: an open item of the list, never
/// itself or one under it.
fn placed(items: &[WorkItem], item: Uuid, parent: Option<Uuid>) -> Result<(), String> {
    let Some(parent) = parent else { return Ok(()) };
    let p = named(items, Some(parent))?;
    if !p.state.is_open() {
        return Err(format!(
            "“{}” is {}: reopen it first.",
            p.title,
            p.state.as_str()
        ));
    }
    if parent == item || under(items, item).iter().any(|i| i.id == parent) {
        return Err("An item can't go under itself.".into());
    }
    Ok(())
}

fn next_position(items: &[WorkItem], parent: Option<Uuid>) -> i32 {
    items
        .iter()
        .filter(|i| i.parent == parent)
        .map(|i| i.position + 1)
        .max()
        .unwrap_or(0)
}

/// The list as `crew.work list` reads it ([`current`]), or every item when
/// `all`.
fn read_list(items: &[WorkItem], all: bool) -> String {
    let shown = match all {
        true => items.to_vec(),
        false => current(items),
    };
    match shown.is_empty() {
        true => "Your work list is empty.".into(),
        false => format!(
            "Your work list ({} open):\n{}",
            open_count(items),
            fenced(&listed(
                render(&shown, SHOWN_MAX),
                "read an item by its handle for what is under it."
            ))
        ),
    }
}

/// The items of `c`'s family's list that `c` acts on, ordered as the list
/// is.
pub(crate) async fn held(store: &dyn BossStore, c: &Conversation) -> Result<Vec<WorkItem>> {
    Ok(store
        .items(c.root(), false)
        .await?
        .into_iter()
        .filter(|i| i.held_by == c.holds())
        .collect())
}

/// `item` whole, with everything under it, open and closed.
pub(crate) fn read_whole(items: &[WorkItem], item: &WorkItem) -> String {
    let whole: Vec<WorkItem> = std::iter::once(item)
        .chain(under(items, item.id))
        .cloned()
        .collect();
    format!(
        "“{}”, whole, with everything under it:\n{}",
        item.title,
        fenced(&listed(
            render(&whole, TEXT_MAX),
            "read one of those shown by its handle for what is under it."
        ))
    )
}

/// What `act` with `input` does to `items`, the conversation's whole list,
/// at `now`.
fn change(
    conversation: Uuid,
    items: &[WorkItem],
    watches: &HashSet<Uuid>,
    act: Act,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Change, String> {
    let item = || named(items, item_id(input, "id", items)?.flatten());
    match act {
        Act::List => Ok(Change {
            said: match item_id(input, "id", items)?.flatten() {
                Some(id) => read_whole(items, named(items, Some(id))?),
                None => read_list(items, input["all"].as_bool().unwrap_or(false)),
            },
            ..Change::default()
        }),
        Act::Add => add(conversation, items, watches, input, now),
        Act::Update => {
            let item = item()?;
            let fields = Fields::read(input, items)?;
            checked(&fields, now, watches)?;
            if fields.is_empty() {
                return Err("Say what changes.".into());
            }
            let reopens = !item.state.is_open() && fields.state.is_some();
            if !item.state.is_open() && !reopens && fields.kind.is_some_and(|k| k != item.kind) {
                return Err(format!(
                    "“{}” is {}: reopen it to change its kind.",
                    item.title,
                    item.state.as_str()
                ));
            }
            let own = own_open(items);
            if reopens && item.source.is_none() && own >= OPEN_MAX {
                return Err(full(own));
            }
            let updated = fields.onto(item.clone());
            if reopens || updated.parent != item.parent {
                placed(items, item.id, updated.parent)?;
            }
            Ok(Change {
                said: format!("Updated: {}", line(&updated)),
                save: vec![updated],
                ..Change::default()
            })
        }
        Act::Done => {
            let item = item()?;
            match item.state {
                ItemState::Done => {
                    return Ok(Change {
                        already: Some(item.id),
                        said: format!("Already done: {}", line(item)),
                        ..Change::default()
                    })
                }
                ItemState::Dropped => {
                    return Err(format!(
                        "“{}” was dropped: give it an open state to reopen it first.",
                        item.title
                    ))
                }
                _ if asks::unreplied(item) => return Err(asks::UNREPLIED.into()),
                _ => {}
            }
            let evidence = text(input, "evidence", TEXT_MAX)?.flatten();
            if evidence.is_none() && matches!(item.kind, ItemKind::Goal | ItemKind::Task) {
                return Err("Say what shows it done in evidence, as you checked it: the merged PR, the green run, the ticket's column.".into());
            }
            let open: Vec<String> = under(items, item.id)
                .into_iter()
                .filter(|i| i.state.is_open())
                .map(|i| format!("“{}” {}", i.title, handle(i.id)))
                .collect();
            if !open.is_empty() {
                return Err(format!(
                    "Still open under “{}”: {}. Finish or drop them first.",
                    item.title,
                    open.join(", ")
                ));
            }
            let done = WorkItem {
                state: ItemState::Done,
                evidence,
                done_at: Some(now),
                ..item.clone()
            };
            let next = item.parent.and_then(|parent| {
                items
                    .iter()
                    .filter(|i| i.parent == Some(parent) && i.id != item.id && i.state.is_open())
                    .min_by_key(|i| (i.position, i.created_at))
                    .map(|i| format!("\nNext under its goal: {}", line(i)))
                    .or_else(|| {
                        items
                            .iter()
                            .find(|i| i.id == parent && i.state.is_open())
                            .map(|g| format!("\nEverything under “{}” is closed: check it, then mark it done.", g.title))
                    })
            });
            Ok(Change {
                said: format!("Done: {}{}", line(&done), next.unwrap_or_default()),
                save: vec![done],
                ..Change::default()
            })
        }
        Act::Drop => {
            let item = item()?;
            match item.state {
                ItemState::Dropped => {
                    return Ok(Change {
                        said: format!("Already dropped: {}", line(item)),
                        ..Change::default()
                    })
                }
                ItemState::Done => {
                    return Err(format!(
                        "“{}” is done, so nothing of it is owed: give it an open state to reopen it first.",
                        item.title
                    ))
                }
                _ => {}
            }
            let why = text(input, "why", TEXT_MAX)?.flatten();
            let dropped = |i: &WorkItem, why: Option<String>| WorkItem {
                state: ItemState::Dropped,
                evidence: why,
                done_at: Some(now),
                ..i.clone()
            };
            let with: Vec<WorkItem> = under(items, item.id)
                .into_iter()
                .filter(|i| i.state.is_open())
                .map(|i| dropped(i, Some(format!("“{}” was dropped", item.title))))
                .collect();
            let gone = dropped(item, why);
            let said = match with.len() {
                0 => format!("Dropped: {}", line(&gone)),
                n => format!("Dropped: {}\nAnd the {n} open under it.", line(&gone)),
            };
            Ok(Change {
                save: std::iter::once(gone).chain(with).collect(),
                said,
                ..Change::default()
            })
        }
    }
}

/// The items an add makes: the item, and a goal's tasks under it in order.
fn add(
    conversation: Uuid,
    items: &[WorkItem],
    watches: &HashSet<Uuid>,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Change, String> {
    let fields = Fields::read(input, items)?;
    checked(&fields, now, watches)?;
    if fields.title.is_none() {
        return Err("Give it a title.".into());
    }
    let parent = fields.parent.flatten();
    placed(items, Uuid::nil(), parent)?;
    let fresh = |parent: Option<Uuid>, position: i32| WorkItem {
        parent,
        position,
        ..blank(Uuid::new_v4(), conversation, now, now)
    };
    let item = fields.onto(fresh(parent, next_position(items, parent)));
    let tasks = match (&input["tasks"], item.kind) {
        (Value::Null, _) => Vec::new(),
        (Value::Array(tasks), ItemKind::Goal) if tasks.len() > TASKS_MAX => {
            return Err(format!("A goal is added with at most {TASKS_MAX} tasks."))
        }
        (Value::Array(tasks), ItemKind::Goal) => tasks
            .iter()
            .enumerate()
            .map(|(n, task)| {
                let fields = Fields::read(task, items)?;
                checked(&fields, now, watches)?;
                if fields.title.is_none() {
                    return Err(format!("Task {} has no title.", n + 1));
                }
                Ok(WorkItem {
                    parent: Some(item.id),
                    ..fields.onto(fresh(Some(item.id), n as i32))
                })
            })
            .collect::<Result<_, String>>()?,
        _ => return Err("tasks are a goal's, as a list of items in order.".into()),
    };
    let own = own_open(items);
    if own + 1 + tasks.len() > OPEN_MAX {
        return Err(full(own));
    }
    let said = std::iter::once(format!("Added: {}", line(&item)))
        .chain(tasks.iter().map(|t| format!("  - {}", line(t))))
        .chain(space(own + 1 + tasks.len()))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Change {
        add: std::iter::once(item).chain(tasks).collect(),
        said,
        ..Change::default()
    })
}

/// `crew.work`, for the boss agent `agent`: it keeps the list of the
/// conversation whose turn calls it.
pub struct WorkTool {
    store: Arc<dyn BossStore>,
    agent: String,
}

impl WorkTool {
    pub fn new(store: Arc<dyn BossStore>, agent: impl Into<String>) -> Self {
        Self {
            store,
            agent: agent.into(),
        }
    }

    /// The conversation whose turn this is, when it is this agent's.
    async fn conversation(&self) -> Result<Conversation, String> {
        let found = super::this_turns(self.store.as_ref())
            .await
            .map_err(unread)?;
        found.filter(|c| c.key.agent == self.agent).ok_or_else(|| {
            "Your work list is kept in your boss conversation, and this turn isn't one of it."
                .into()
        })
    }

    async fn run(&self, input: &Value) -> Result<String, String> {
        let act = Act::parse(input["action"].as_str().unwrap_or_default().trim())
            .map_err(|_| "action is add, update, done, drop or list.".to_string())?;
        let conversation = self.conversation().await?;
        let items = self
            .store
            .items(conversation.root(), false)
            .await
            .map_err(unread)?;
        let now = self.store.now().await.map_err(unread)?;
        let watches: HashSet<Uuid> = self
            .store
            .watches(conversation.id)
            .await
            .map_err(unread)?
            .into_iter()
            .map(|w| w.id)
            .collect();
        let change = change(conversation.root(), &items, &watches, act, input, now)?;
        let touched = change
            .save
            .iter()
            .map(|i| i.id)
            .chain(change.add.iter().filter_map(|i| i.parent));
        for id in touched {
            let Some(item) = items.iter().find(|i| i.id == id) else {
                continue;
            };
            let held = super::channels::item_held(self.store.as_ref(), &conversation, item)
                .await
                .map_err(unread)?;
            if let Some(why) = held {
                return Err(why);
            }
        }
        for item in &change.add {
            let held = WorkItem {
                held_by: conversation.holds(),
                ..item.clone()
            };
            self.store.add_item(&held).await.map_err(unkept)?;
        }
        // What main says is done of a helper's is main's from then on, or that
        // helper's failure would take it for one it closed unanswered.
        let takes = |item: &WorkItem| {
            conversation.child.is_none() && item.held_by.is_some() && asks::is_ask(item)
        };
        let already = change.already;
        for item in items.iter().filter(|i| already == Some(i.id) && takes(i)) {
            self.store
                .hand_from(item.id, item.held_by, conversation.id)
                .await
                .map_err(unkept)?;
        }
        for item in &change.save {
            let takes = takes(item)
                && item.state == ItemState::Done
                && items.iter().any(|i| i.id == item.id && i.state.is_open());
            let saved = match takes {
                true => self.store.save_taken(item).await,
                false => self.store.save_item(item).await,
            };
            if saved.map_err(unkept)?.is_none() {
                return Err(self.unsaved(&conversation, item).await);
            }
        }
        Ok(change.said)
    }

    /// Why `item` wasn't saved for `c`: it is gone, or another conversation
    /// of its family took it meanwhile.
    async fn unsaved(&self, c: &Conversation, item: &WorkItem) -> String {
        let Some(now) = self.store.item(item.id).await.ok().flatten() else {
            return format!("“{}” is no longer on your work list.", item.title);
        };
        super::channels::item_held(self.store.as_ref(), c, &now)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                format!(
                    "“{}” changed meanwhile: read it with crew.work list before you change it again.",
                    item.title
                )
            })
    }
}

fn unread(e: eyre::Report) -> String {
    tracing::warn!(error = %e, "the boss's work list couldn't be read");
    "Your work list couldn't be read just now.".into()
}

fn unkept(e: eyre::Report) -> String {
    tracing::warn!(error = %e, "the boss's work list couldn't be kept");
    "Your work list couldn't be kept just now: read it with crew.work list before you change it again.".into()
}

#[async_trait]
impl Tool for WorkTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        let item = json!({
            "kind": { "type": "string", "enum": ["goal", "task", "ask", "promise"], "description": "add: task unless said; an ask is one of the person's to you, or yours of them" },
            "title": { "type": "string", "description": "What it is, in a few words" },
            "name": { "type": ["string", "null"], "description": "Its short name in plain words, at most 60 characters, shown wherever the piece of work is listed; an ask's title stays the person's words" },
            "detail": { "type": "string" },
            "parent": { "type": ["string", "null"], "description": "The item it is under, by handle or id: a goal's task" },
            "position": { "type": "integer", "minimum": 0, "description": "Its place among its parent's items; after them unless said" },
            "state": { "type": "string", "enum": ["open", "doing", "waiting"], "description": "open unless said; a closed item given one is reopened" },
            "holder": { "type": "string", "description": "Who holds it: session:<id>, person, boss (you) or outside:<who>; boss unless said" },
            "ticket": { "type": ["string", "null"], "description": "Its ticket's key, like DW-901" },
            "pr": { "type": ["string", "null"], "description": "Its pull request, like driftwerk/workforce#620" },
            "watch": { "type": ["string", "null"], "description": "The watch that waits for it, by id from crew.watch" },
            "waits_on": { "type": ["string", "null"], "description": "What it waits on, and who moves it next" },
            "due_at": { "type": ["string", "null"], "description": "When it comes back to you as a notice (RFC 3339, like 2026-12-10T16:00:00Z)" }
        });
        let mut properties = item.as_object().cloned().unwrap_or_default();
        properties.extend(
            json!({
                "action": { "type": "string", "enum": ["add", "update", "done", "drop", "list"] },
                "id": { "type": "string", "description": "update, done, drop: the item, by its handle or id; list: the item to read whole, with everything under it" },
                "tasks": { "type": "array", "items": { "type": "object", "properties": item, "required": ["title"] }, "description": "add a goal: its tasks, in order" },
                "evidence": { "type": "string", "description": "done: what shows it done, as you checked it (needed for a goal or task)" },
                "why": { "type": "string", "description": "drop: why it is no longer owed" },
                "all": { "type": "boolean", "description": "list: the done and dropped items too" }
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
        );
        json!({ "type": "object", "properties": properties, "required": ["action"] })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let started = Instant::now();
        let ran = self.run(&input).await;
        let ms = started.elapsed().as_millis() as u64;
        Ok(match ran {
            Ok(said) => ToolResult::success(Value::String(said), ms),
            Err(why) => ToolResult::failure(why, ms),
        })
    }

    /// The boss's own bookkeeping, at every level: it touches nothing of
    /// the person's.
    fn standing_choice(&self, _input: &Value) -> bool {
        true
    }

    fn reach(&self, input: &Value) -> Option<Reach> {
        Some(match input["action"].as_str().map(str::trim) {
            Some("list") => Reach::Reads,
            _ => Reach::Stays,
        })
    }
}
