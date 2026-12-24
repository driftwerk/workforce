//! What every hub's Library holds of its own: a feed for each stream the hub
//! serves itself (what runs now, what waits on the person, their plans'
//! usage, the pipelines they may read, their calendars' agenda, their day's
//! timeline and what happened on the hub's Desk) and a widget for each.
//! Their data
//! is read live as whoever reads it, never kept or refreshed, so each person
//! sees only their own and every replica reads the same. Together they make
//! the Overview, the dashboard a person starts with.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::desk::DeskSignal;

use super::dashboard::{
    new_area, Area, Follow, Placement, Plan, Rect, Renew, Renewal, DESK_THEME, HERE, MAX_AREAS,
};
use super::frame::{self, Column, ColumnType, Frame};
use super::{
    ActionLog, Call, Clash, Dashboard, Draft, Due, Entry, Filter, Kind, LibraryStore, Placed,
    Refused, Settled, Snapshot, Version,
};
use crate::identity_lifecycle::OwnedRows;

/// Who the built-in items say made them.
pub const MADE_BY: &str = "hub";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stream {
    Sessions,
    Needs,
    Plans,
    Pipelines,
    Agenda,
    Timeline,
    Activity,
}

impl Stream {
    pub const ALL: [Self; 7] = [
        Self::Sessions,
        Self::Needs,
        Self::Plans,
        Self::Pipelines,
        Self::Agenda,
        Self::Timeline,
        Self::Activity,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Needs => "needs",
            Self::Plans => "plans",
            Self::Pipelines => "pipelines",
            Self::Agenda => "agenda",
            Self::Timeline => "timeline",
            Self::Activity => "activity",
        }
    }

    /// Its feed's id, the same on every hub.
    pub const fn feed(self) -> Uuid {
        Uuid::from_u128(match self {
            Self::Sessions => 0xd980_b11e_0000_4000_8000_0000_0000_0001,
            Self::Needs => 0xd980_b11e_0000_4000_8000_0000_0000_0002,
            Self::Plans => 0xd980_b11e_0000_4000_8000_0000_0000_0003,
            Self::Pipelines => 0xd980_b11e_0000_4000_8000_0000_0000_0004,
            Self::Agenda => 0xd980_b11e_0000_4000_8000_0000_0000_0005,
            Self::Timeline => 0xd980_b11e_0000_4000_8000_0000_0000_0006,
            Self::Activity => 0xd980_b11e_0000_4000_8000_0000_0000_0007,
        })
    }

    /// Its widget's id, the same on every hub.
    pub const fn widget(self) -> Uuid {
        Uuid::from_u128(match self {
            Self::Sessions => 0xd980_b11e_0000_4000_8000_0000_0000_0101,
            Self::Needs => 0xd980_b11e_0000_4000_8000_0000_0000_0102,
            Self::Plans => 0xd980_b11e_0000_4000_8000_0000_0000_0103,
            Self::Pipelines => 0xd980_b11e_0000_4000_8000_0000_0000_0104,
            Self::Agenda => 0xd980_b11e_0000_4000_8000_0000_0000_0105,
            Self::Timeline => 0xd980_b11e_0000_4000_8000_0000_0000_0106,
            Self::Activity => 0xd980_b11e_0000_4000_8000_0000_0000_0107,
        })
    }

    /// The stream whose feed `id` is.
    pub fn of(id: Uuid) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.feed() == id)
    }

    /// What the hub signals when its data may have changed.
    pub const fn signals(self) -> &'static [DeskSignal] {
        match self {
            Self::Sessions | Self::Needs | Self::Timeline | Self::Activity => &[DeskSignal::Floor],
            Self::Plans => &[DeskSignal::Usage],
            Self::Pipelines => &[DeskSignal::Pipelines],
            Self::Agenda => &[DeskSignal::Calendars],
        }
    }

    pub fn columns(self) -> Vec<Column> {
        use ColumnType::{Bool, Date, Number, Text};
        let columns: &[(&str, &str, ColumnType)] = match self {
            Self::Sessions => &[
                ("name", "Who", Text),
                ("doing", "Doing", Text),
                ("state", "State", Text),
                ("tone", "Tone", Text),
                ("since", "Since", Date),
            ],
            Self::Needs => &[
                ("who", "Who", Text),
                ("kind", "Kind", Text),
                ("ask", "Asks", Text),
                ("why", "Why", Text),
                ("since", "Since", Date),
            ],
            Self::Plans => &[
                ("label", "Plan", Text),
                ("window", "Window", Text),
                ("used", "Used (%)", Number),
                ("max", "Out of", Number),
                ("resets_at", "Resets", Date),
                ("tone", "Tone", Text),
            ],
            Self::Pipelines => &[
                ("pipeline", "Pipeline", Text),
                ("place", "Whose", Text),
                ("moving", "Moving", Number),
                ("finished", "Finished", Number),
                ("items", "Items", Number),
                ("last_moved", "Last moved", Date),
            ],
            Self::Agenda => &[
                ("start", "Starts", Date),
                ("end", "Ends", Date),
                ("all_day", "All day", Bool),
                ("title", "What", Text),
                ("calendar", "Calendar", Text),
                ("colour", "Colour", Number),
                ("location", "Where", Text),
            ],
            Self::Timeline => &[
                ("lane", "Lane", Text),
                ("who", "Who", Text),
                ("state", "State", Text),
                ("tone", "Tone", Text),
                ("from", "From", Date),
                ("to", "To", Date),
                ("link", "Opens", Text),
            ],
            Self::Activity => &[
                ("at", "When", Date),
                ("who", "Who", Text),
                ("text", "What", Text),
                ("reason", "Why", Text),
                ("kind", "Kind", Text),
                ("tone", "Tone", Text),
                ("filter", "Shown under", Text),
                ("link", "Opens", Text),
            ],
        };
        columns
            .iter()
            .map(|&(key, label, kind)| Column {
                key: key.into(),
                label: label.into(),
                kind,
            })
            .collect()
    }

    /// Its feed's name and description.
    const fn feed_named(self) -> (&'static str, &'static str) {
        match self {
            Self::Sessions => (
                "Sessions right now",
                "Every agent and session at work for you now, and what each is doing.",
            ),
            Self::Needs => (
                "Approvals and questions",
                "What waits on you: approvals to give and questions to answer.",
            ),
            Self::Plans => (
                "Plan usage",
                "How much of each window of your Claude and ChatGPT plans is used, and when it resets.",
            ),
            Self::Pipelines => (
                "Pipelines",
                "The pipelines you can see, with how many items are moving and how many finished.",
            ),
            Self::Agenda => (
                "Your calendars",
                "What your shown calendars hold today and the next three days.",
            ),
            Self::Timeline => (
                "Today's work",
                "When each agent and session worked, waited on you and finished, since the start \
                 of your day.",
            ),
            Self::Activity => (
                "Activity",
                "What happened on this hub's Desk, newest first: sessions started and finished, \
                 approvals, questions and the boss's actions.",
            ),
        }
    }

    /// Its widget's name and description.
    const fn widget_named(self) -> (&'static str, &'static str) {
        match self {
            Self::Sessions => (
                "Work right now",
                "What every agent and session is doing for you now.",
            ),
            Self::Needs => ("Needs you", "The approvals and questions waiting on you."),
            Self::Plans => ("Plans and usage", "How full each window of your plans is."),
            Self::Pipelines => ("Pipeline runs", "Where the items of your pipelines stand."),
            Self::Agenda => (
                "Agenda",
                "Today and the next few days, from every calendar you show.",
            ),
            Self::Timeline => (
                "Today's timeline",
                "Who worked today, and when something waited on you.",
            ),
            Self::Activity => (
                "Activity log",
                "What happened, newest first, with what needs you and what the boss did.",
            ),
        }
    }

    /// How its widget draws it: one part, named by the stream's columns.
    fn view(self) -> Value {
        let table = |columns: &[(&str, &str)]| {
            json!({
                "kind": "table",
                "columns": columns
                    .iter()
                    .map(|(key, label)| json!({ "key": key, "label": label }))
                    .collect::<Vec<_>>(),
            })
        };
        match self {
            Self::Sessions => table(&[
                ("name", "Who"),
                ("doing", "Doing"),
                ("state", "State"),
                ("since", "Since"),
            ]),
            Self::Needs => table(&[
                ("who", "Who"),
                ("kind", "Kind"),
                ("ask", "Asks"),
                ("since", "Since"),
            ]),
            Self::Plans => {
                json!({ "kind": "bars", "label": "label", "value": "used", "max": "max" })
            }
            Self::Pipelines => table(&[
                ("pipeline", "Pipeline"),
                ("moving", "Moving"),
                ("finished", "Finished"),
                ("last_moved", "Last moved"),
            ]),
            Self::Agenda => json!({
                "kind": "agenda",
                "start": "start",
                "end": "end",
                "title": "title",
                "all_day": "all_day",
                "label": "calendar",
                "colour": "colour",
            }),
            Self::Timeline => json!({
                "kind": "timeline",
                "lane": "lane",
                "from": "from",
                "to": "to",
                "label": "who",
                "state": "state",
                "tone": "tone",
                "link": "link",
            }),
            Self::Activity => json!({
                "kind": "log",
                "at": "at",
                "text": "text",
                "who": "who",
                "detail": "reason",
                "tone": "tone",
                "link": "link",
                "filter": "filter",
                "filters": [NEEDS_YOU, BOSS],
            }),
        }
    }

    fn feed_item(self) -> (Entry, Value) {
        let (name, description) = self.feed_named();
        (
            entry(self.feed(), Kind::Feed, name, description),
            json!({ "stream": self.key() }),
        )
    }

    fn widget_item(self) -> (Entry, Value) {
        let (name, description) = self.widget_named();
        (
            entry(self.widget(), Kind::Widget, name, description),
            json!({ "title": name, "parts": [{ "feed": self.feed(), "view": self.view() }] }),
        )
    }

    /// A frame of this stream's columns, from rows in their order.
    pub fn frame(self, rows: impl Iterator<Item = Vec<Value>>) -> Frame {
        frame::built(self.columns(), rows)
    }
}

/// The Activity log's filter of what waits on the person.
pub const NEEDS_YOU: &str = "Needs you";
/// The Activity log's filter of what the boss did.
pub const BOSS: &str = "Boss";

/// When the built-in items were first made: the same on every hub.
fn since() -> DateTime<Utc> {
    DateTime::from_timestamp(1_797_984_000, 0).unwrap_or_default()
}

fn entry(id: Uuid, kind: Kind, name: &str, description: &str) -> Entry {
    Entry {
        id,
        owner: String::new(),
        kind,
        name: name.into(),
        description: description.into(),
        shared: true,
        agent: MADE_BY.into(),
        head: 1,
        published: Some(1),
        created_at: since(),
        updated_at: since(),
    }
}

/// Every built-in item, with its one version's spec.
pub fn items() -> impl Iterator<Item = (Entry, Value)> {
    Stream::ALL
        .into_iter()
        .flat_map(|s| [s.feed_item(), s.widget_item()])
}

/// The built-in item `id`, if it is one.
pub fn item(id: Uuid) -> Option<(Entry, Value)> {
    items().find(|(entry, _)| entry.id == id)
}

pub fn is(id: Uuid) -> bool {
    Stream::ALL
        .into_iter()
        .any(|s| s.feed() == id || s.widget() == id)
}

/// Why built-in item `id` can't be published, taken back or removed, if it
/// is one.
pub fn fixed(id: Uuid) -> Option<String> {
    item(id).map(|(entry, _)| {
        format!(
            "\"{}\" comes with this hub, so it can't be published, taken back to a draft or \
             removed. Ask an agent to make one of your own from it instead.",
            entry.name
        )
    })
}

/// What a built-in feed's data is read from, as one reader.
#[async_trait]
pub trait Streams: Send + Sync {
    async fn frame(&self, stream: Stream) -> Result<Frame, String>;
}

/// Where there's no one to read a stream as: an agent's tool, which sees
/// what a built-in feed gives but not anyone's data in it.
pub struct Unread;

#[async_trait]
impl Streams for Unread {
    async fn frame(&self, stream: Stream) -> Result<Frame, String> {
        Err(format!(
            "\"{}\" is read live as whoever looks at it on Desk, so an agent sees no data in it.",
            stream.feed_named().0
        ))
    }
}

/// `stream`'s data at `at`, read through `streams`, as a kept feed's reads.
pub async fn snapshot(streams: &dyn Streams, stream: Stream, at: DateTime<Utc>) -> Snapshot {
    let (frame, error) = match streams.frame(stream).await {
        Ok(frame) => (Some(frame), None),
        Err(error) => (None, Some(error)),
    };
    Snapshot {
        feed: stream.feed(),
        version: 1,
        fingerprint: frame.as_ref().map(frame::fingerprint),
        frame,
        error,
        failures: 0,
        needs_grant: None,
        sealed_scopes: Vec::new(),
        fetched_at: Some(at),
        next_at: DateTime::<Utc>::MAX_UTC,
    }
}

/// The ids of `ids` the store keeps: none of the built-in ones.
fn kept(ids: &[Uuid]) -> Vec<Uuid> {
    ids.iter().copied().filter(|id| !is(*id)).collect()
}

/// A Library with the built-in items beside what it keeps: they list and
/// read as items shared with everyone, and are never saved over, published,
/// removed, watched or refreshed.
pub struct Builtins(Arc<dyn LibraryStore>);

impl Builtins {
    pub fn over(store: Arc<dyn LibraryStore>) -> Self {
        Self(store)
    }
}

#[async_trait]
impl OwnedRows for Builtins {
    async fn people(&self) -> Result<Vec<(String, u64)>> {
        self.0.people().await
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        self.0.held(owner).await
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<()> {
        self.0.reassign(from, into).await
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        self.0.forget(owner).await
    }
}

#[async_trait]
impl LibraryStore for Builtins {
    async fn save(&self, draft: &Draft, at: DateTime<Utc>) -> Result<Result<Entry, Refused>> {
        match draft.id.is_some_and(is) {
            true => Ok(Err(Refused::Missing)),
            false => self.0.save(draft, at).await,
        }
    }

    async fn entry(&self, id: Uuid) -> Result<Option<Entry>> {
        match item(id) {
            Some((entry, _)) => Ok(Some(entry)),
            None => self.0.entry(id).await,
        }
    }

    async fn live(&self, ids: &[Uuid]) -> Result<Vec<(Entry, Value)>> {
        let mut found = self.0.live(&kept(ids)).await?;
        found.extend(ids.iter().filter_map(|id| item(*id)));
        Ok(found)
    }

    async fn version(&self, id: Uuid, version: i32) -> Result<Option<Version>> {
        match item(id) {
            Some((entry, spec)) => Ok((version == entry.head).then(|| Version {
                entry: id,
                version,
                spec,
                note: String::new(),
                agent: entry.agent,
                made_at: entry.created_at,
            })),
            None => self.0.version(id, version).await,
        }
    }

    async fn list(&self, reader: &str, filter: &Filter, limit: usize) -> Result<Vec<Entry>> {
        let mut found = self.0.list(reader, filter, limit).await?;
        let room = limit.saturating_sub(found.len());
        found.extend(
            items()
                .filter(|(entry, spec)| filter.holds(entry, spec))
                .map(|(entry, _)| entry)
                .take(room),
        );
        Ok(found)
    }

    async fn publish(
        &self,
        owner: &str,
        id: Uuid,
        version: Option<i32>,
        at: DateTime<Utc>,
    ) -> Result<Option<Entry>> {
        match is(id) {
            true => Ok(None),
            false => self.0.publish(owner, id, version, at).await,
        }
    }

    async fn delete(&self, owner: &str, id: Uuid, at: DateTime<Utc>) -> Result<bool> {
        match is(id) {
            true => Ok(false),
            false => self.0.delete(owner, id, at).await,
        }
    }

    async fn snapshots(&self, feeds: &[Uuid]) -> Result<Vec<Snapshot>> {
        self.0.snapshots(&kept(feeds)).await
    }

    async fn watch(&self, feeds: &[Uuid], person: &str, until: DateTime<Utc>) -> Result<()> {
        self.0.watch(&kept(feeds), person, until).await
    }

    async fn watchers(&self, feed: Uuid, at: DateTime<Utc>) -> Result<Vec<String>> {
        match is(feed) {
            true => Ok(Vec::new()),
            false => self.0.watchers(feed, at).await,
        }
    }

    async fn take_due(
        &self,
        at: DateTime<Utc>,
        lease: TimeDelta,
        limit: usize,
    ) -> Result<Vec<Due>> {
        self.0.take_due(at, lease, limit).await
    }

    async fn settle(&self, feed: Uuid, version: i32, settled: &Settled) -> Result<bool> {
        self.0.settle(feed, version, settled).await
    }

    async fn due_now(&self, feeds: &[Uuid], at: DateTime<Utc>) -> Result<()> {
        self.0.due_now(&kept(feeds), at).await
    }

    async fn log_action(&self, log: &ActionLog) -> Result<()> {
        self.0.log_action(log).await
    }

    async fn claim_undo(
        &self,
        owner: &str,
        id: Uuid,
        since: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<Option<ActionLog>> {
        self.0.claim_undo(owner, id, since, at).await
    }

    async fn undo_left(&self, id: Uuid, left: &[Call]) -> Result<()> {
        self.0.undo_left(id, left).await
    }

    async fn prune(&self, before: DateTime<Utc>) -> Result<u64> {
        self.0.prune(before).await
    }

    async fn granted(&self, skill: &str, owner: Option<&str>, at: DateTime<Utc>) -> Result<u64> {
        self.0.granted(skill, owner, at).await
    }

    async fn dashboards(&self, owner: &str) -> Result<Vec<Dashboard>> {
        self.0.dashboards(owner).await
    }

    async fn dashboard(&self, owner: &str, id: Uuid) -> Result<Option<Dashboard>> {
        self.0.dashboard(owner, id).await
    }

    async fn save_dashboard(
        &self,
        owner: &str,
        at_revision: Option<(Uuid, i32)>,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Result<Dashboard, Clash>> {
        self.0.save_dashboard(owner, at_revision, plan, at).await
    }

    async fn start_dashboards(
        &self,
        owner: &str,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Option<Dashboard>> {
        self.0.start_dashboards(owner, plan, at).await
    }

    async fn renew_dashboards(
        &self,
        owner: &str,
        edition: i32,
        renew: Renew,
        at: DateTime<Utc>,
    ) -> Result<Option<Dashboard>> {
        self.0.renew_dashboards(owner, edition, renew, at).await
    }

    async fn delete_dashboard(&self, owner: &str, id: Uuid) -> Result<bool> {
        self.0.delete_dashboard(owner, id).await
    }

    async fn placing(&self, items: &[Uuid]) -> Result<Vec<Placed>> {
        self.0.placing(items).await
    }
}

/// The name of the dashboard a person starts with.
pub const OVERVIEW: &str = "Overview";

/// The Overview's edition now. Each edition shows more of the built-in
/// widgets, and a person given an older one is given what it adds once.
pub const EDITION: i32 = 2;

const FIRST: [(Stream, Rect); 4] = [
    (Stream::Sessions, Rect::new(0, 0, 8, 7)),
    (Stream::Needs, Rect::new(8, 0, 4, 7)),
    (Stream::Plans, Rect::new(0, 7, 6, 5)),
    (Stream::Pipelines, Rect::new(6, 7, 6, 5)),
];

const SECOND: [(Stream, Rect); 6] = [
    (Stream::Sessions, Rect::new(0, 0, 8, 4)),
    (Stream::Needs, Rect::new(8, 0, 4, 4)),
    (Stream::Timeline, Rect::new(0, 4, 8, 4)),
    (Stream::Activity, Rect::new(8, 4, 4, 8)),
    (Stream::Plans, Rect::new(0, 8, 4, 4)),
    (Stream::Pipelines, Rect::new(4, 8, 4, 4)),
];

/// The built-in widgets edition `edition` of the Overview shows, and where.
fn shown(edition: i32) -> &'static [(Stream, Rect)] {
    match edition {
        ..=1 => &FIRST,
        _ => &SECOND,
    }
}

fn placed(area: String, stream: Stream) -> Placement {
    Placement {
        area,
        hub: HERE.into(),
        item: stream.widget(),
        follow: Follow::Published,
    }
}

/// Edition `edition` of the Overview: what runs now beside what waits on
/// the person, their day beside what happened, over their plans and their
/// pipelines, each the built-in widget on this hub, as far as the edition
/// shows them.
pub fn overview_of(edition: i32) -> Plan {
    let (areas, placements) = shown(edition)
        .iter()
        .map(|(stream, rect)| {
            (
                Area {
                    id: stream.key().into(),
                    rect: Some(*rect),
                },
                placed(stream.key().into(), *stream),
            )
        })
        .unzip();
    Plan {
        name: OVERVIEW.into(),
        areas,
        placements,
        theme: DESK_THEME.into(),
    }
}

/// The Overview a person starts with.
pub fn overview() -> Plan {
    overview_of(EDITION)
}

/// Whether `plan` is laid out and placed exactly as edition `edition`.
fn untouched(plan: &Plan, edition: i32) -> bool {
    let sorted = |plan: &Plan| {
        let mut areas = plan.areas.clone();
        let mut placements = plan.placements.clone();
        areas.sort_by(|a, b| a.id.cmp(&b.id));
        placements.sort_by(|a, b| a.area.cmp(&b.area));
        (areas, placements)
    };
    sorted(plan) == sorted(&overview_of(edition))
}

/// `plan` with each of `streams`' widgets it doesn't show yet kept aside in
/// a parked area of its own, while it has room.
fn kept_aside(plan: Plan, streams: impl Iterator<Item = Stream>) -> Plan {
    streams.fold(plan, |plan, stream| {
        let shows = plan
            .placements
            .iter()
            .any(|p| p.here() && p.item == stream.widget());
        if shows || plan.areas.len() >= MAX_AREAS {
            return plan;
        }
        let area = match plan.areas.iter().any(|a| a.id == stream.key()) {
            true => new_area(),
            false => stream.key().into(),
        };
        Plan {
            areas: [
                plan.areas,
                vec![Area {
                    id: area.clone(),
                    rect: None,
                }],
            ]
            .concat(),
            placements: [plan.placements, vec![placed(area, stream)]].concat(),
            ..plan
        }
    })
}

/// What the person's Overview, among `theirs`, becomes as they're given
/// what this edition adds to edition `from`: laid out as this edition when
/// they never changed it, else with what it adds kept aside. Nothing when
/// they have no Overview any more, or it already shows it all.
pub fn renewal(theirs: &[Dashboard], from: i32) -> Option<Renewal> {
    let board = theirs
        .iter()
        .find(|d| d.name.to_lowercase() == OVERVIEW.to_lowercase())?;
    let plan = board.plan();
    let renewed = match untouched(&plan, from) {
        true => Plan {
            name: plan.name.clone(),
            theme: plan.theme.clone(),
            ..overview()
        },
        false => kept_aside(
            plan.clone(),
            shown(EDITION)
                .iter()
                .map(|(stream, _)| *stream)
                .filter(|stream| !shown(from).iter().any(|(had, _)| had == stream)),
        ),
    };
    let renewed = renewed.checked().ok()?;
    (renewed != plan).then_some(Renewal {
        id: board.id,
        revision: board.revision,
        plan: renewed,
    })
}
