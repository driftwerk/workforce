//! What agents' tools and Desk's routes both do with the Library, each in
//! one place, said in plain words.

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{feed, Entry, Filter, Kind, LibraryStore, Snapshot, Status};

/// How long a read keeps a feed watched: Desk reads again well before.
pub const WATCH_FOR: TimeDelta = TimeDelta::minutes(2);
/// The most feeds one read asks after.
pub const READ_MAX: usize = 100;
/// The most entries one list holds.
pub const LIST_MAX: usize = 200;
pub const MAX_NAME: usize = 80;
pub const MAX_DESCRIPTION: usize = 500;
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

fn unreadable(e: &eyre::Report) -> Refusal {
    Refusal::Broken(format!("The Library couldn't be read: {e:#}"))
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

pub async fn list(
    store: &dyn LibraryStore,
    reader: &str,
    filter: &Filter,
) -> Result<Vec<Entry>, Refusal> {
    store
        .list(reader, filter, LIST_MAX)
        .await
        .map_err(|e| unreadable(&e))
}

/// `reader`'s view of entry `id`: what it is, its live spec, its latest
/// draft when that is newer, and a feed's data as it is kept now.
pub async fn view(store: &dyn LibraryStore, reader: &str, id: Uuid) -> Result<Value, Refusal> {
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
    let data = match entry.kind {
        Kind::Feed => {
            let at = Utc::now();
            let watched = !store
                .watchers(id, at)
                .await
                .map_err(|e| unreadable(&e))?
                .is_empty();
            snapshot(store, reader, &entry)
                .await?
                .map(|s| data(&s, at, watched, Some(10)))
        }
        Kind::Widget | Kind::App => None,
    };
    Ok(json!({
        "entry": summary(&entry),
        "spec": live,
        "draft": draft,
        "data": data,
    }))
}

async fn readable(store: &dyn LibraryStore, reader: &str, id: Uuid) -> Result<Entry, Refusal> {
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

/// A snapshot as a reader is given it: its whole frame, or its first `rows`.
pub fn data(snapshot: &Snapshot, at: DateTime<Utc>, watched: bool, rows: Option<usize>) -> Value {
    let frame = snapshot.frame.as_ref().map(|f| match rows {
        Some(n) => f.head(n),
        None => f.clone(),
    });
    json!({
        "frame": frame,
        "rows": snapshot.frame.as_ref().map_or(0, |f| f.rows.len()),
        "fingerprint": snapshot.fingerprint,
        "error": snapshot.error,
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
/// isn't the one asked with. Feeds they can't see are said missing.
pub async fn read_feeds(
    store: &dyn LibraryStore,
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
    let kept = store.snapshots(&ids).await.map_err(|e| unreadable(&e))?;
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
    let feeds: Vec<Value> = allowed
        .iter()
        .map(|ask| {
            let snapshot = snapshot_of(ask.id);
            let mut data = snapshot.map_or_else(
                || json!({ "frame": null, "fingerprint": null, "refreshing": true }),
                |s| data(s, at, true, None),
            );
            if snapshot.is_some_and(|s| s.fingerprint.is_some() && s.fingerprint == ask.fingerprint)
            {
                data["frame"] = Value::Null;
                data["same"] = json!(true);
            }
            data["id"] = json!(ask.id);
            data
        })
        .collect();
    let missing: Vec<Uuid> = missing.iter().map(|ask| ask.id).collect();
    Ok(json!({ "feeds": feeds, "missing": missing }))
}

/// The owner publishes `version` of entry `id` (its latest when none), or
/// takes it back to draft. A feed's inputs are checked again, as the
/// version it will run may read others than the one it runs now.
pub async fn publish(
    store: &dyn LibraryStore,
    owner: &str,
    id: Uuid,
    version: Option<i32>,
    draft: bool,
) -> Result<Entry, Refusal> {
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
    if let (Kind::Feed, Some(v)) = (entry.kind, version) {
        let spec = store
            .version(id, v)
            .await
            .map_err(|e| unreadable(&e))?
            .ok_or_else(|| Refusal::Missing(NOT_YOURS.into()))?
            .spec;
        let spec = feed::parse(&spec).map_err(Refusal::Invalid)?;
        feed::inputs_ok(store, owner, Some(id), &spec.source.inputs)
            .await
            .map_err(Refusal::Invalid)?;
    }
    store
        .publish(owner, id, version, Utc::now())
        .await
        .map_err(|e| unreadable(&e))?
        .ok_or_else(|| Refusal::Missing(NOT_YOURS.into()))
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

pub async fn delete(store: &dyn LibraryStore, owner: &str, id: Uuid) -> Result<(), Refusal> {
    match store
        .delete(owner, id, Utc::now())
        .await
        .map_err(|e| unreadable(&e))?
    {
        true => Ok(()),
        false => Err(Refusal::Missing(NOT_YOURS.into())),
    }
}
