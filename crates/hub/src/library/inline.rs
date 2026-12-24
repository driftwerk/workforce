//! Items in a conversation: the line that shows a widget or an app inline,
//! which Desk draws from the hub the conversation is on, and copying one
//! shown from another hub into the person's own Library, its feeds linked
//! to that hub's, which only Desk reads.

use std::collections::BTreeMap;

use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_desk::rooms::LOCAL_HUB;

use super::feed::{self, Link};
use super::ops::{self, unreadable, Refusal};
use super::widget::{self, WidgetSpec};
use super::{free_name, Draft, Entry, Filter, Kind, LibraryStore};

/// Who a copy's entries are recorded as made by: the person, from Desk.
pub const COPIED_BY: &str = "desk";
/// The most of a person's items of one kind looked through for the names
/// they have and the feeds they linked.
const OWNED_SCAN: usize = 1000;

/// `name` as a directive's label: on one line, its brackets escaped.
pub(crate) fn label(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .flat_map(|c| match c {
            '\\' | '[' | ']' => vec!['\\', c],
            c => vec![c],
        })
        .collect()
}

/// A link to `id` in the person's Library in Desk.
pub fn library_link(id: Uuid) -> String {
    format!("desk://library/{id}")
}

/// What shows `entry` at `version` in a reply: a directive Desk draws, or
/// where the conversation isn't in Desk, its name and its Library link.
pub fn line(entry: &Entry, version: i32, in_desk: bool) -> String {
    match in_desk {
        true => format!(
            "::{}[{}]{{id={} v={version}}}",
            entry.kind.as_str(),
            label(&entry.name),
            entry.id
        ),
        false => format!(
            "{} (in the Library in Desk: {})",
            entry.name,
            library_link(entry.id)
        ),
    }
}

/// The line that shows `reader`'s item `id` in their conversation: its
/// owner's at `version` (else its latest), anyone else's as published.
pub async fn show(
    store: &dyn LibraryStore,
    reader: &str,
    id: Uuid,
    version: Option<i32>,
    in_desk: bool,
) -> Result<Value, Refusal> {
    let entry = ops::readable(store, reader, id).await?;
    if entry.kind == Kind::Feed {
        return Err(Refusal::Invalid(format!(
            "\"{}\" is a feed, which a widget shows: save one over it with library.save_widget, \
             then show that.",
            entry.name
        )));
    }
    let mine = entry.owner == reader;
    if let Some(v) = version.filter(|v| mine && !(1..=entry.head).contains(v)) {
        return Err(Refusal::Invalid(format!(
            "\"{}\" has versions 1 to {}; there's no version {v}.",
            entry.name, entry.head
        )));
    }
    let shown = match mine {
        true => version.unwrap_or(entry.head),
        false => entry.live(),
    };
    let said = match in_desk {
        true => format!(
            "Put this line in your reply on a line of its own, exactly as it is: Desk draws \"{}\" \
             there, live.",
            entry.name
        ),
        false => format!(
            "This conversation isn't in Desk, so \"{}\" can't be drawn here: put this line in \
             your reply to point the person to it.",
            entry.name
        ),
    };
    Ok(json!({
        "line": line(&entry, shown, in_desk),
        "said": said,
        "item": ops::summary(&entry),
    }))
}

/// One feed of a copied widget, as the hub it's on names it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopiedFeed {
    pub id: Uuid,
    pub name: String,
}

/// A widget, or an app's widget, that Desk was shown on hub `hub`, to be
/// kept in the person's own Library.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyAsk {
    pub hub: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub spec: Value,
    #[serde(default)]
    pub feeds: Vec<CopiedFeed>,
}

/// `owner`'s own items of `kind`, each with its live spec.
async fn owned(
    store: &dyn LibraryStore,
    owner: &str,
    kind: Kind,
) -> Result<Vec<(Entry, Value)>, Refusal> {
    let filter = Filter {
        kind: Some(kind),
        ..Filter::default()
    };
    let ids: Vec<Uuid> = store
        .list(owner, &filter, OWNED_SCAN)
        .await
        .map_err(|e| unreadable(&e))?
        .into_iter()
        .filter(|e| e.owner == owner)
        .map(|e| e.id)
        .collect();
    store.live(&ids).await.map_err(|e| unreadable(&e))
}

fn names(items: &[(Entry, Value)]) -> Vec<String> {
    items.iter().map(|(e, _)| e.name.clone()).collect()
}

/// Keeps `draft` at version 1, and publishes it when `publish`.
async fn keep(store: &dyn LibraryStore, draft: &Draft, publish: bool) -> Result<Entry, Refusal> {
    let at = Utc::now();
    let entry = store
        .save(draft, at)
        .await
        .map_err(|e| unreadable(&e))?
        .map_err(|refused| Refusal::Invalid(refused.said(draft.kind)))?;
    match publish {
        true => store
            .publish(&draft.owner, entry.id, Some(entry.head), at)
            .await
            .map_err(|e| unreadable(&e))?
            .ok_or_else(|| Refusal::Broken("The copy went missing as it was kept.".into())),
        false => Ok(entry),
    }
}

/// `owner`'s linked feed for `link`: the one they have, else a new one
/// named as its hub names it.
async fn linked_feed(
    store: &dyn LibraryStore,
    owner: &str,
    link: Link,
    named: Option<&str>,
    feeds: &mut Vec<(Entry, Value)>,
) -> Result<Uuid, Refusal> {
    if let Some((had, _)) = feeds
        .iter()
        .find(|(_, spec)| feed::linked(spec).as_ref() == Some(&link))
    {
        return Ok(had.id);
    }
    let name = named.map(str::trim).filter(|n| !n.is_empty()).map_or_else(
        || format!("A feed from {}", link.hub),
        |n| n.chars().take(ops::MAX_NAME).collect(),
    );
    let spec = feed::linked_spec(&link);
    let draft = Draft {
        id: None,
        owner: owner.to_string(),
        kind: Kind::Feed,
        name: free_name(&name, &names(feeds)),
        description: String::new(),
        shared: false,
        agent: COPIED_BY.into(),
        spec: spec.clone(),
        note: format!("Linked from {}", link.hub),
    };
    let entry = keep(store, &draft, true).await?;
    let id = entry.id;
    feeds.push((entry, spec));
    Ok(id)
}

/// Copies `copy` into `owner`'s Library on this hub as a draft widget,
/// each of its feeds a linked feed: Desk reads them on their own hub, and
/// this hub never fetches them. A feed linked before is used again.
pub async fn copy(store: &dyn LibraryStore, owner: &str, copy: CopyAsk) -> Result<Entry, Refusal> {
    if copy.hub == LOCAL_HUB {
        return Err(Refusal::Invalid(
            "That's on this hub already, so it's in your Library as it is.".into(),
        ));
    }
    workforce_desk::check_hub_id(&copy.hub).map_err(|e| Refusal::Invalid(e.to_string()))?;
    ops::named(&copy.name, &copy.description).map_err(Refusal::Invalid)?;
    let shown: WidgetSpec = widget::validate(&copy.spec)
        .map_err(|e| Refusal::Invalid(format!("That isn't a widget this hub can keep: {e}.")))?;
    let mut feeds = owned(store, owner, Kind::Feed).await?;
    let mut linked: BTreeMap<Uuid, Uuid> = BTreeMap::new();
    for theirs in shown.feeds() {
        let link = Link {
            hub: copy.hub.clone(),
            feed: theirs,
        };
        let named = copy
            .feeds
            .iter()
            .find(|f| f.id == theirs)
            .map(|f| f.name.as_str());
        let ours = linked_feed(store, owner, link, named, &mut feeds).await?;
        linked.insert(theirs, ours);
    }
    let kept = WidgetSpec {
        parts: shown
            .parts
            .into_iter()
            .map(|part| widget::Part {
                feed: linked.get(&part.feed).copied().unwrap_or(part.feed),
                ..part
            })
            .collect(),
        ..shown
    };
    let widgets = owned(store, owner, Kind::Widget).await?;
    let draft = Draft {
        id: None,
        owner: owner.to_string(),
        kind: Kind::Widget,
        name: free_name(copy.name.trim(), &names(&widgets)),
        description: copy.description,
        shared: false,
        agent: COPIED_BY.into(),
        spec: serde_json::to_value(&kept).map_err(|e| Refusal::Broken(e.to_string()))?,
        note: format!("Copied from {}", copy.hub),
    };
    let entry = keep(store, &draft, false).await?;
    super::changed(&[owner.to_string()]).await;
    Ok(entry)
}

pub fn copied_said(entry: &Entry, hub: &str) -> String {
    format!(
        "Copied \"{}\" into your Library as a draft. Its data still comes from {hub}, read there \
         as you.",
        entry.name
    )
}
