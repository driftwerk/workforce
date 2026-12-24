//! What agents' tools and Desk's routes both do with the Library, each in
//! one place, said in plain words.

use std::collections::BTreeSet;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::builtin::{self, Stream, Streams};
use super::dashboard::{Follow, Placement, Plan, Preset};
use super::{
    app, feed, widget, Clash, Dashboard, Entry, Filter, Kind, LibraryStore, Placed, Snapshot,
    Status,
};

/// How long a read keeps a feed watched: Desk reads again well before.
pub const WATCH_FOR: TimeDelta = TimeDelta::minutes(2);
/// The most feeds one read asks after.
pub const READ_MAX: usize = 100;
/// The most entries one list holds.
pub const LIST_MAX: usize = 200;
pub const MAX_NAME: usize = 80;
pub const MAX_DESCRIPTION: usize = 500;
/// The most of a reader's items looked through for what uses another.
const USED_BY_SCAN: usize = 1000;
const MISSING: &str = "There's no such item in the Library that you can see.";
const NOT_YOURS: &str = "There's no such item of yours in the Library.";

/// Why the Library didn't do what was asked, in plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// There's no such item the asker may see.
    Missing(String),
    /// What was asked can't be done as asked.
    Invalid(String),
    /// The Library itself couldn't be reached.
    Broken(String),
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Missing(said) | Refusal::Invalid(said) | Refusal::Broken(said) => said,
        }
    }
}

pub(super) fn unreadable(e: &eyre::Report) -> Refusal {
    Refusal::Broken(feed::library_unread(e))
}

pub fn summary(entry: &Entry) -> Value {
    json!({
        "id": entry.id,
        "kind": entry.kind,
        "name": entry.name,
        "description": entry.description,
        "status": entry.status(),
        "version": entry.head,
        "published": entry.published,
        "shared": entry.shared,
        "agent": entry.agent,
        "updated_at": entry.updated_at,
        "builtin": builtin::is(entry.id),
    })
}

pub fn named(name: &str, description: &str) -> Result<(), String> {
    match (name.trim(), description) {
        ("", _) => Err("Give it a name the person will recognise.".into()),
        (n, _) if n.chars().count() > MAX_NAME => {
            Err(format!("A name is at most {MAX_NAME} characters."))
        }
        (_, d) if d.chars().count() > MAX_DESCRIPTION => Err(format!(
            "A description is at most {MAX_DESCRIPTION} characters."
        )),
        _ => Ok(()),
    }
}

/// The feeds an item reads: a feed's inputs, a widget's or an app's parts'.
pub fn reads(kind: Kind, spec: &Value) -> Vec<Uuid> {
    match kind {
        Kind::Feed => feed::inputs_of(spec),
        Kind::Widget | Kind::App => widget::validate(spec)
            .map(|w| w.feeds())
            .unwrap_or_default(),
    }
}

/// An item as a reader finds it: what it is, whether it's theirs, its live
/// spec, what it's wired to, and the reader's items that use it.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub entry: Entry,
    pub mine: bool,
    pub spec: Value,
    pub wired: Vec<Value>,
    pub used_by: Vec<Value>,
}

impl Listed {
    pub fn json(&self, with_spec: bool) -> Value {
        let mut item = summary(&self.entry);
        item["wired"] = json!(self.wired);
        item["used_by"] = json!(self.used_by);
        item["mine"] = json!(self.mine);
        if with_spec {
            item["spec"] = self.spec.clone();
        }
        item
    }
}

fn feed_wire(id: Uuid, feeds: &[(Entry, Value)]) -> Value {
    let found = feeds.iter().find(|(e, _)| e.id == id);
    let parsed = found.and_then(|(_, spec)| feed::parse(spec).ok());
    let mut wire = json!({
        "kind": "feed",
        "id": id,
        "name": found.map(|(e, _)| &e.name),
        "tool": parsed.as_ref().map(|p| &p.source.tool),
        "refresh": parsed.map(|p| p.refresh),
    });
    if let Some(stream) = Stream::of(id) {
        wire["stream"] = json!(stream.key());
    }
    if let Some(link) = found.and_then(|(_, spec)| feed::linked(spec)) {
        wire["linked"] = json!(link);
    }
    wire
}

/// What an app's actions run: each one's label, tool, what it's run on, and
/// whether it can be undone.
fn actions_wired(spec: &Value) -> Vec<Value> {
    app::validate(spec)
        .map(|app| {
            app.actions
                .iter()
                .map(|action| {
                    json!({
                        "kind": "action",
                        "name": action.name,
                        "label": action.label,
                        "tool": action.tool,
                        "for": action.binds,
                        "undo": action.undo.as_ref().map(|u| &u.tool),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What `entry` reads with: a feed's tool and its inputs, the hub's own
/// stream, or the feed of another hub's it's linked to; a widget's feeds;
/// an app's feeds and actions.
fn wired(entry: &Entry, spec: &Value, feeds: &[(Entry, Value)]) -> Vec<Value> {
    if let (Kind::Feed, Some(link)) = (entry.kind, feed::linked(spec)) {
        return vec![json!({ "kind": "linked", "hub": link.hub, "feed": link.feed })];
    }
    match (entry.kind, Stream::of(entry.id)) {
        (Kind::Feed, Some(stream)) => vec![json!({ "kind": "stream", "stream": stream.key() })],
        (Kind::Feed, None) => feed::parse(spec)
            .map(|parsed| {
                std::iter::once(json!({
                    "kind": "tool",
                    "tool": parsed.source.tool,
                    "refresh": parsed.refresh,
                }))
                .chain(parsed.source.inputs.iter().map(|(name, id)| {
                    let mut wire = feed_wire(*id, feeds);
                    wire["input"] = json!(name);
                    wire
                }))
                .collect()
            })
            .unwrap_or_default(),
        (Kind::Widget | Kind::App, _) => reads(entry.kind, spec)
            .into_iter()
            .map(|id| feed_wire(id, feeds))
            .chain(match entry.kind {
                Kind::App => actions_wired(spec),
                _ => Vec::new(),
            })
            .collect(),
    }
}

/// `items`, each with what it's wired to and what of `reader`'s uses it.
async fn wiring(
    store: &dyn LibraryStore,
    reader: &str,
    items: Vec<(Entry, Value)>,
) -> Result<Vec<Listed>, Refusal> {
    let mut read: Vec<Uuid> = items
        .iter()
        .flat_map(|(entry, spec)| reads(entry.kind, spec))
        .collect();
    read.sort();
    read.dedup();
    let feeds: Vec<(Entry, Value)> = store
        .live(&read)
        .await
        .map_err(|e| unreadable(&e))?
        .into_iter()
        .filter(|(e, _)| e.kind == Kind::Feed && e.readable_by(reader))
        .collect();
    let users: Vec<(Entry, Vec<Uuid>)> = match items.iter().any(|(e, _)| e.kind == Kind::Feed) {
        true => {
            let theirs: Vec<Uuid> = store
                .list(reader, &Filter::default(), USED_BY_SCAN)
                .await
                .map_err(|e| unreadable(&e))?
                .iter()
                .map(|e| e.id)
                .collect();
            store
                .live(&theirs)
                .await
                .map_err(|e| unreadable(&e))?
                .into_iter()
                .map(|(entry, spec)| {
                    let read = reads(entry.kind, &spec);
                    (entry, read)
                })
                .collect()
        }
        false => Vec::new(),
    };
    let shown: Vec<Uuid> = items
        .iter()
        .filter(|(e, _)| e.kind != Kind::Feed)
        .map(|(e, _)| e.id)
        .collect();
    let placed: Vec<Placed> = match shown.is_empty() {
        true => Vec::new(),
        false => store
            .placing(&shown)
            .await
            .map_err(|e| unreadable(&e))?
            .into_iter()
            .filter(|p| p.owner == reader)
            .collect(),
    };
    Ok(items
        .into_iter()
        .map(|(entry, spec)| Listed {
            mine: entry.owner == reader,
            wired: wired(&entry, &spec, &feeds),
            used_by: users
                .iter()
                .filter(|(_, read)| read.contains(&entry.id))
                .map(|(user, _)| json!({ "id": user.id, "kind": user.kind, "name": user.name }))
                .chain(
                    placed
                        .iter()
                        .filter(|p| p.item == entry.id)
                        .map(|p| json!({ "id": p.dashboard, "kind": "dashboard", "name": p.name })),
                )
                .collect(),
            entry,
            spec,
        })
        .collect())
}

/// What `reader` finds in the Library under `filter`, newest first.
pub async fn list(
    store: &dyn LibraryStore,
    reader: &str,
    filter: &Filter,
) -> Result<Vec<Listed>, Refusal> {
    let found = store
        .list(reader, filter, LIST_MAX)
        .await
        .map_err(|e| unreadable(&e))?;
    let ids: Vec<Uuid> = found.iter().map(|e| e.id).collect();
    let specs = store.live(&ids).await.map_err(|e| unreadable(&e))?;
    let items = found
        .into_iter()
        .map(|entry| {
            let spec = specs
                .iter()
                .find(|(e, _)| e.id == entry.id)
                .map_or(Value::Null, |(_, spec)| spec.clone());
            (entry, spec)
        })
        .collect();
    wiring(store, reader, items).await
}

/// `reader`'s view of entry `id`: what it is, what it's wired to and what
/// uses it, its live spec, its latest draft when that is newer, a feed's
/// data as it is kept now or as `streams` reads a built-in one, and when
/// `asked` names a version, the one of it they're shown.
pub async fn view(
    store: &dyn LibraryStore,
    streams: &dyn Streams,
    reader: &str,
    id: Uuid,
    asked: Option<i32>,
) -> Result<Value, Refusal> {
    let entry = readable(store, reader, id).await?;
    let spec = |version| async move {
        store
            .version(id, version)
            .await
            .map_err(|e| unreadable(&e))
            .map(|v| v.map(|v| v.spec))
    };
    let live = spec(entry.live()).await?;
    let draft = match entry.head != entry.live() && entry.owner == reader {
        true => spec(entry.head).await?,
        false => None,
    };
    let shown = match asked.map(|v| entry.shown_version(reader, v)) {
        Some(version) => spec(version)
            .await?
            .map(|spec| json!({ "version": version, "spec": spec })),
        None => None,
    };
    let at = Utc::now();
    let data = match (entry.kind, Stream::of(id)) {
        (Kind::Feed, Some(stream)) => Some(data(
            &builtin::snapshot(streams, stream, at).await,
            at,
            false,
            Some(10),
            false,
        )),
        (Kind::Feed, None) => {
            let watched = !store
                .watchers(id, at)
                .await
                .map_err(|e| unreadable(&e))?
                .is_empty();
            snapshot(store, reader, &entry)
                .await?
                .map(|s| data(&s, at, watched, Some(10), entry.owner == reader))
        }
        (Kind::Widget | Kind::App, _) => None,
    };
    let listed = wiring(
        store,
        reader,
        vec![(entry, live.clone().unwrap_or(Value::Null))],
    )
    .await?
    .into_iter()
    .next()
    .ok_or_else(|| Refusal::Missing(MISSING.into()))?;
    Ok(json!({
        "entry": listed.json(false),
        "spec": live,
        "draft": draft,
        "shown": shown,
        "data": data,
    }))
}

pub(super) async fn readable(
    store: &dyn LibraryStore,
    reader: &str,
    id: Uuid,
) -> Result<Entry, Refusal> {
    store
        .entry(id)
        .await
        .map_err(|e| unreadable(&e))?
        .filter(|e| e.readable_by(reader))
        .ok_or_else(|| Refusal::Missing(MISSING.into()))
}

/// `entry`'s kept data, when `reader` may see it: a feed read from the
/// person's own connectors is its owner's only.
async fn snapshot(
    store: &dyn LibraryStore,
    reader: &str,
    entry: &Entry,
) -> Result<Option<Snapshot>, Refusal> {
    let kept = store
        .snapshots(&[entry.id])
        .await
        .map_err(|e| unreadable(&e))?;
    Ok(kept
        .into_iter()
        .next()
        .filter(|s| s.sealed_scopes.is_empty() || entry.owner == reader))
}

/// A snapshot as a reader is given it: its whole frame, or its first `rows`;
/// for its feed's owner (`owned`) the skill whose tools grant it waits for,
/// which only they can give, and for anyone else that it waits for it.
pub fn data(
    snapshot: &Snapshot,
    at: DateTime<Utc>,
    watched: bool,
    rows: Option<usize>,
    owned: bool,
) -> Value {
    let frame = snapshot.frame.as_ref().map(|f| match rows {
        Some(n) => f.head(n),
        None => f.clone(),
    });
    let grant = snapshot.needs_grant.as_deref();
    let error = match (grant, owned) {
        (Some(skill), false) => Some(format!(
            "{skill} needs its owner's OK before it can fetch this."
        )),
        _ => snapshot.error.clone(),
    };
    json!({
        "frame": frame,
        "rows": snapshot.frame.as_ref().map_or(0, |f| f.rows.len()),
        "fingerprint": snapshot.fingerprint,
        "error": error,
        "grant": grant.filter(|_| owned),
        "fetched_at": snapshot.fetched_at,
        "refreshing": snapshot.refreshing(at, watched),
        "sealed": !snapshot.sealed_scopes.is_empty(),
    })
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ask {
    pub id: Uuid,
    #[serde(default)]
    pub fingerprint: Option<String>,
}

/// `person` reads the feeds `asks` names, and so watches them and what they
/// read through: each one's data, its frame only when its fingerprint
/// isn't the one asked with. A built-in feed is read as them through
/// `streams`, and says the signals after which to read it again. Feeds
/// they can't see are said missing.
pub async fn read_feeds(
    store: &dyn LibraryStore,
    streams: &dyn Streams,
    person: &str,
    asks: &[Ask],
    at: DateTime<Utc>,
) -> Result<Value, Refusal> {
    if asks.len() > READ_MAX {
        return Err(Refusal::Invalid(format!(
            "Ask after at most {READ_MAX} feeds at a time."
        )));
    }
    let ids: Vec<Uuid> = asks.iter().map(|ask| ask.id).collect();
    let found = store.live(&ids).await.map_err(|e| unreadable(&e))?;
    let mut asked: Vec<Stream> = ids.iter().filter_map(|id| Stream::of(*id)).collect();
    asked.sort();
    asked.dedup();
    let streamed = futures::future::join_all(
        asked
            .into_iter()
            .map(|stream| builtin::snapshot(streams, stream, at)),
    )
    .await;
    let kept: Vec<Snapshot> = store
        .snapshots(&ids)
        .await
        .map_err(|e| unreadable(&e))?
        .into_iter()
        .chain(streamed)
        .collect();
    let snapshot_of = |id: Uuid| kept.iter().find(|s| s.feed == id);
    let (allowed, missing): (Vec<&Ask>, Vec<&Ask>) = asks.iter().partition(|ask| {
        found.iter().any(|(entry, _)| {
            entry.id == ask.id
                && entry.kind == Kind::Feed
                && entry.readable_by(person)
                && (entry.owner == person
                    || snapshot_of(entry.id).is_none_or(|s| s.sealed_scopes.is_empty()))
        })
    });
    let watched: Vec<Uuid> = allowed.iter().map(|ask| ask.id).collect();
    let watched = feed::with_inputs(store, &watched)
        .await
        .map_err(Refusal::Broken)?;
    store
        .watch(&watched, person, at + WATCH_FOR)
        .await
        .map_err(|e| unreadable(&e))?;
    let owned = |id: Uuid| {
        found
            .iter()
            .any(|(entry, _)| entry.id == id && entry.owner == person)
    };
    let feeds: Vec<Value> = allowed
        .iter()
        .map(|ask| {
            let snapshot = snapshot_of(ask.id);
            let mut data = snapshot.map_or_else(
                || json!({ "frame": null, "fingerprint": null, "refreshing": true }),
                |s| data(s, at, true, None, owned(ask.id)),
            );
            if snapshot.is_some_and(|s| s.fingerprint.is_some() && s.fingerprint == ask.fingerprint)
            {
                data["frame"] = Value::Null;
                data["same"] = json!(true);
            }
            if let Some(stream) = Stream::of(ask.id) {
                data["signals"] = json!(stream
                    .signals()
                    .iter()
                    .map(|signal| signal.frame())
                    .collect::<Vec<_>>());
            }
            data["id"] = json!(ask.id);
            data
        })
        .collect();
    let missing: Vec<Uuid> = missing.iter().map(|ask| ask.id).collect();
    Ok(json!({ "feeds": feeds, "missing": missing }))
}

/// The owner publishes `version` of entry `id` (its latest when none), or
/// takes it back to draft. A feed's inputs and a widget's or an app's
/// feeds are checked again, as the version published may read others than the one
/// live now, and its feeds may have changed since it was saved.
pub async fn publish(
    store: &dyn LibraryStore,
    owner: &str,
    id: Uuid,
    version: Option<i32>,
    draft: bool,
) -> Result<Entry, Refusal> {
    if let Some(said) = builtin::fixed(id) {
        return Err(Refusal::Invalid(said));
    }
    let entry = store
        .entry(id)
        .await
        .map_err(|e| unreadable(&e))?
        .filter(|e| e.owner == owner)
        .ok_or_else(|| Refusal::Missing(NOT_YOURS.into()))?;
    let version = match draft {
        true => None,
        false => Some(version.unwrap_or(entry.head)),
    };
    if let Some(v) = version.filter(|v| *v < 1 || *v > entry.head) {
        return Err(Refusal::Invalid(format!(
            "\"{}\" has versions 1 to {}; there's no version {v}.",
            entry.name, entry.head
        )));
    }
    if let (Kind::Widget | Kind::App, Some(v)) = (entry.kind, version) {
        let spec = store
            .version(id, v)
            .await
            .map_err(|e| unreadable(&e))?
            .ok_or_else(|| Refusal::Missing(NOT_YOURS.into()))?
            .spec;
        let spec = widget::validate(&spec).map_err(Refusal::Invalid)?;
        widget::checked(store, owner, &spec, entry.shared)
            .await
            .map_err(Refusal::Invalid)?;
    }
    if let (Kind::Feed, Some(v)) = (entry.kind, version) {
        let spec = store
            .version(id, v)
            .await
            .map_err(|e| unreadable(&e))?
            .ok_or_else(|| Refusal::Missing(NOT_YOURS.into()))?
            .spec;
        if feed::linked(&spec).is_none() {
            let spec = feed::parse(&spec).map_err(Refusal::Invalid)?;
            feed::inputs_ok(store, owner, Some(id), &spec.source.inputs)
                .await
                .map_err(Refusal::Invalid)?;
        }
    }
    let entry = store
        .publish(owner, id, version, Utc::now())
        .await
        .map_err(|e| unreadable(&e))?
        .ok_or_else(|| Refusal::Missing(NOT_YOURS.into()))?;
    super::changed(&[owner.to_string()]).await;
    Ok(entry)
}

/// The agent `owner`'s feed `id` runs in and the wasm skill whose tools
/// grant it waits for from them.
pub async fn waiting_grant(
    store: &dyn LibraryStore,
    owner: &str,
    id: Uuid,
) -> Result<(String, String), Refusal> {
    let entry = store
        .entry(id)
        .await
        .map_err(|e| unreadable(&e))?
        .filter(|e| e.owner == owner && e.kind == Kind::Feed)
        .ok_or_else(|| Refusal::Missing(NOT_YOURS.into()))?;
    snapshot(store, owner, &entry)
        .await?
        .and_then(|s| s.needs_grant)
        .map(|skill| (entry.agent, skill))
        .ok_or_else(|| {
            Refusal::Invalid(format!("\"{}\" isn't waiting for anyone's OK.", entry.name))
        })
}

pub fn published_said(entry: &Entry) -> String {
    match entry.status() {
        Status::Published => format!(
            "\"{}\" is published at version {}; dashboards and everyone it's shared with see that version.",
            entry.name,
            entry.live()
        ),
        Status::Draft => format!(
            "\"{}\" is back to a draft; only its owner sees it until it's published again.",
            entry.name
        ),
    }
}

/// The owner removes entry `id`. While dashboards show it, only with
/// `force`: they then say it was removed.
pub async fn delete(
    store: &dyn LibraryStore,
    owner: &str,
    id: Uuid,
    force: bool,
) -> Result<(), Refusal> {
    if let Some(said) = builtin::fixed(id) {
        return Err(Refusal::Invalid(said));
    }
    let entry = store.entry(id).await.map_err(|e| unreadable(&e))?;
    if entry.is_none_or(|e| e.owner != owner) {
        return Err(Refusal::Missing(NOT_YOURS.into()));
    }
    let placed = match force {
        true => Vec::new(),
        false => store.placing(&[id]).await.map_err(|e| unreadable(&e))?,
    };
    if !placed.is_empty() {
        return Err(Refusal::Invalid(on_dashboards(owner, &placed)));
    }
    match store
        .delete(owner, id, Utc::now())
        .await
        .map_err(|e| unreadable(&e))?
    {
        true => {
            super::changed(&[owner.to_string()]).await;
            Ok(())
        }
        false => Err(Refusal::Missing(NOT_YOURS.into())),
    }
}

fn on_dashboards(owner: &str, placed: &[Placed]) -> String {
    let (theirs, others): (Vec<&Placed>, Vec<&Placed>) =
        placed.iter().partition(|p| p.owner == owner);
    let named: Vec<String> = theirs
        .iter()
        .map(|p| (&p.name, p.dashboard))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|(name, _)| format!("\"{name}\""))
        .collect();
    let others = others.iter().map(|p| p.dashboard).collect::<BTreeSet<_>>();
    let whose = match (named.is_empty(), others.len()) {
        (false, 0) => format!("your dashboards {}", named.join(", ")),
        (true, n) => format!("{n} of other people's dashboards"),
        (false, n) => format!(
            "your dashboards {} and {n} of other people's",
            named.join(", ")
        ),
    };
    format!(
        "It's shown on {whose}. Take it off them first, or delete it anyway with force: they'll \
         then say it was removed from the Library."
    )
}

/// What became of a dashboard's save.
#[derive(Debug, Clone, PartialEq)]
pub enum Kept {
    Saved(Dashboard),
    /// Someone saved it meanwhile: as it stands now.
    Stale(Dashboard),
}

impl Kept {
    pub fn dashboard(&self) -> &Dashboard {
        match self {
            Self::Saved(d) | Self::Stale(d) => d,
        }
    }

    pub fn json(&self) -> Value {
        match self {
            Self::Saved(d) => json!({ "dashboard": d }),
            Self::Stale(d) => {
                json!({ "dashboard": d, "stale": true, "said": super::dashboard::STALE })
            }
        }
    }
}

pub async fn dashboards(store: &dyn LibraryStore, owner: &str) -> Result<Vec<Dashboard>, Refusal> {
    store.dashboards(owner).await.map_err(|e| unreadable(&e))
}

/// The owner's dashboards, starting them with the Overview when they never
/// had any, else giving their Overview what the built-in widgets' edition
/// adds once.
pub async fn dashboards_from_overview(
    store: &dyn LibraryStore,
    owner: &str,
) -> Result<Vec<Dashboard>, Refusal> {
    let theirs = dashboards(store, owner).await?;
    let now = Utc::now();
    let started = match theirs.is_empty() {
        true => store
            .start_dashboards(owner, &builtin::overview(), now)
            .await
            .map_err(|e| unreadable(&e))?,
        false => None,
    };
    let changed = match started {
        Some(started) => Some(started),
        None => store
            .renew_dashboards(owner, builtin::EDITION, builtin::renewal, now)
            .await
            .map_err(|e| unreadable(&e))?,
    };
    match changed {
        Some(_) => {
            super::changed(&[owner.to_string()]).await;
            dashboards(store, owner).await
        }
        None if theirs.is_empty() => dashboards(store, owner).await,
        None => Ok(theirs),
    }
}

pub async fn dashboard(
    store: &dyn LibraryStore,
    owner: &str,
    id: Uuid,
) -> Result<Dashboard, Refusal> {
    store
        .dashboard(owner, id)
        .await
        .map_err(|e| unreadable(&e))?
        .ok_or_else(|| Refusal::Missing(super::dashboard::MISSING.into()))
}

/// Why `owner` can't show `p`, one of this hub's items, if so: it isn't
/// one of their widgets or apps, or what they may see of one.
pub async fn placeable(
    store: &dyn LibraryStore,
    owner: &str,
    p: &Placement,
) -> Result<(), Refusal> {
    let entry = readable(store, owner, p.item).await?;
    if entry.kind == Kind::Feed {
        return Err(Refusal::Invalid(format!(
            "\"{}\" is a feed; a dashboard shows widgets and apps. Make a widget that shows it.",
            entry.name
        )));
    }
    match p.follow {
        Follow::Version(v) if entry.shown_version(owner, v) != v => {
            Err(Refusal::Invalid(match entry.owner == owner {
                true => format!(
                    "\"{}\" has versions 1 to {}; there's no version {v}.",
                    entry.name, entry.head
                ),
                false => format!(
                    "\"{}\" is someone else's: you can show its published version, {}, not \
                     version {v}.",
                    entry.name,
                    entry.live()
                ),
            }))
        }
        _ => Ok(()),
    }
}

/// Keeps `plan` as the owner's dashboard: a new one when `at_revision` is
/// none, else theirs when nobody has saved it since that revision. What it
/// shows of this hub must be the owner's to see.
pub async fn save_dashboard(
    store: &dyn LibraryStore,
    owner: &str,
    at_revision: Option<(Uuid, i32)>,
    plan: Plan,
) -> Result<Kept, Refusal> {
    let plan = plan.checked().map_err(Refusal::Invalid)?;
    for p in plan.placements.iter().filter(|p| p.here()) {
        placeable(store, owner, p).await?;
    }
    let kept = match store
        .save_dashboard(owner, at_revision, &plan, Utc::now())
        .await
        .map_err(|e| unreadable(&e))?
    {
        Ok(saved) => Kept::Saved(saved),
        Err(Clash::Stale(now)) => Kept::Stale(*now),
        Err(Clash::Missing) => return Err(Refusal::Missing(Clash::Missing.said())),
        Err(clash @ Clash::NameTaken(_)) => return Err(Refusal::Invalid(clash.said())),
    };
    if matches!(kept, Kept::Saved(_)) {
        super::changed(&[owner.to_string()]).await;
    }
    Ok(kept)
}

/// The owner changes dashboard `id` by `change`, from it as it stands now,
/// trying again from the newest when someone saved it meanwhile.
pub async fn change_dashboard<F>(
    store: &dyn LibraryStore,
    owner: &str,
    id: Uuid,
    change: F,
) -> Result<Dashboard, Refusal>
where
    F: Fn(Plan) -> Result<Plan, Refusal> + Send + Sync,
{
    let mut now = dashboard(store, owner, id).await?;
    for _ in 0..CHANGE_TRIES {
        let plan = change(now.plan())?;
        match save_dashboard(store, owner, Some((id, now.revision)), plan).await? {
            Kept::Saved(saved) => return Ok(saved),
            Kept::Stale(newer) => now = newer,
        }
    }
    Err(Refusal::Broken(
        "The dashboard kept changing while this was saved; try again.".into(),
    ))
}

const CHANGE_TRIES: usize = 3;

/// `plan` kept as a new dashboard of the owner's.
pub async fn create_dashboard(
    store: &dyn LibraryStore,
    owner: &str,
    plan: Plan,
) -> Result<Dashboard, Refusal> {
    match save_dashboard(store, owner, None, plan).await? {
        Kept::Saved(saved) | Kept::Stale(saved) => Ok(saved),
    }
}

/// A new dashboard of the owner's called `name`, laid out as `preset`.
pub async fn new_dashboard(
    store: &dyn LibraryStore,
    owner: &str,
    name: &str,
    preset: &Preset,
) -> Result<Dashboard, Refusal> {
    create_dashboard(store, owner, super::dashboard::blank(name, preset)).await
}

pub async fn delete_dashboard(
    store: &dyn LibraryStore,
    owner: &str,
    id: Uuid,
) -> Result<(), Refusal> {
    match store
        .delete_dashboard(owner, id)
        .await
        .map_err(|e| unreadable(&e))?
    {
        true => {
            super::changed(&[owner.to_string()]).await;
            Ok(())
        }
        false => Err(Refusal::Missing(super::dashboard::MISSING.into())),
    }
}
