//! The person's update settings for a conversation boss (DW-871 §2.2): one
//! source of truth per person, read at each decision on every replica and
//! changed by one writer.
//!
//! - **Their own boss** (this hub's Desk's): its config.toml, theirs, so a
//!   change is written there and hot-reloaded as Desk's settings save it.
//! - **A boss that serves them** (a group's boss for a Desk elsewhere): the
//!   agent's config is its owner's, so the keys they set are kept in their
//!   own row and laid over it.
//!
//! A change made outside the boss's own turn is told to it as a
//! `preference` notice; the gate honours it either way. Each conversation
//! made before this release is told once that its boss now follows them.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::Result;
use serde::Serialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;
use workforce_common::oversight::{Cadence, Oversight, Runtime};
use workforce_desk::update_cadence;

use super::runner::Hands;
use super::store::{
    BossStore, Conversation, Held, HeldKind, Keeping, NewNotice, NoticeKind, SetBy,
};
use super::Bosses;
use crate::desk_crew::cadence_tool::{changes, describe};
use crate::desk_crew::CrewHub;
use crate::serve::AgentService;

/// What Desk may offer, this hub understanding it (§7.1): with
/// `needs_you_roundup`, the time of the morning roundup of what needs the
/// person (DW-972 §4.4). The switch for work channels is offered no more:
/// they are retired, and the `channels` setting is still read and kept but
/// changes nothing (DW-1231 §3.5).
pub(crate) const OPTIONS: [&str; 5] = [
    "needs_you_off",
    "stopped",
    "working_notes",
    "very_quiet",
    "needs_you_roundup",
];

/// The line each conversation made before this release is owed once.
pub(crate) const FOLLOWING: &str = "updates:v1";

/// The most conversations owed a line read a sweep: those another
/// replica runs, or whose boss runs classic, stay owed, and the next sweep
/// reads on past them.
const FOLLOWING_PER_SWEEP: usize = 500;

/// Where a conversation's update settings are kept.
pub(crate) enum Kept<'a> {
    /// In its boss's config.toml, the person's own.
    Config {
        crew: &'a CrewHub,
        service: &'a AgentService,
        oversight: &'a Oversight,
        /// Who a change is recorded as made by: else the one it works for.
        editor: Option<&'a str>,
    },
    /// In the person's own row, laid over `base`, its boss's.
    Row { base: Cadence },
}

impl Kept<'_> {
    /// Its name, as Desk is told where they are kept.
    fn name(&self) -> &'static str {
        match self {
            Self::Config { .. } => "config",
            Self::Row { .. } => "person",
        }
    }
}

/// `c`'s person's settings: their own row, kept by `c`'s main for its
/// family, when they have one, laid over `base`, its boss's. A row that can't be read, or no longer reads as
/// settings, is passed over for its boss's, and said.
pub(crate) async fn of(store: &dyn BossStore, c: &Conversation, base: Cadence) -> Cadence {
    let row = match store.update_settings(c.root()).await {
        Ok(row) => row,
        Err(e) => {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's update settings couldn't be read: their boss's are used");
            return base;
        }
    };
    let Some(row) = row else {
        return base;
    };
    keys(&row.settings)
        .and_then(|keys| base.laid(&keys))
        .unwrap_or_else(|why| {
            tracing::warn!(conversation = %c.id, why, "the person's update settings don't read: their boss's are used");
            base
        })
}

/// `c`'s person's settings and timezone, while `hands` runs it as one
/// conversation.
pub(crate) async fn settings(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
) -> Option<(Cadence, Tz)> {
    let (base, tz) = hands.updates(c)?;
    Some((of(store, c, base).await, tz))
}

/// Settings kept as `[oversight.updates]` keys.
fn keys(settings: &Map<String, Value>) -> Result<toml::Table, String> {
    serde_json::from_value(Value::Object(settings.clone()))
        .map_err(|_| "They aren't settings it reads.".to_string())
}

/// Why the person's settings weren't changed, in the settings' own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotSet {
    /// What was asked isn't settings they take.
    Refused(String),
    /// They couldn't be kept just now: asked again, they may be.
    Unavailable(String),
}

impl From<NotSet> for String {
    fn from(not: NotSet) -> Self {
        match not {
            NotSet::Refused(why) | NotSet::Unavailable(why) => why,
        }
    }
}

/// Changes `c`'s person's settings as `input` says (a preset, then each
/// key given), where `kept` keeps them, as `by` asked: what they are now,
/// or why not, with nothing changed. With nothing given, what they are. A
/// change asked for in Desk is told to the boss of `c`.
pub(crate) async fn set(
    bosses: &Bosses,
    kept: &Kept<'_>,
    c: Option<&Conversation>,
    input: &Value,
    by: SetBy,
) -> Result<Cadence, NotSet> {
    let store = bosses.store.as_ref();
    let changes = changes(input).map_err(NotSet::Refused)?;
    let cadence = match (kept, c) {
        (Kept::Config { oversight, .. }, _) if changes.is_empty() => oversight.updates.cadence,
        (Kept::Row { base }, Some(c)) if changes.is_empty() => of(store, c, *base).await,
        (
            Kept::Config {
                crew,
                service,
                editor,
                ..
            },
            _,
        ) => {
            let cadence = crew
                .write_cadence(service, *editor, &changes)
                .await
                .map_err(NotSet::Refused)?;
            if let Some(c) = c {
                if let Err(e) = store.drop_update_settings(c.root()).await {
                    tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a row of update settings left from before couldn't be dropped");
                }
            }
            cadence
        }
        (Kept::Row { base }, Some(c)) => kept_over(store, c, *base, &changes, by).await?,
        (Kept::Row { .. }, None) => {
            return Err(NotSet::Refused(
                "Not changed: there is no conversation to keep them for.".into(),
            ))
        }
    };
    if let (false, SetBy::Desk, Some(c)) = (changes.is_empty(), by, c) {
        told(bosses, c, &cadence).await;
    }
    Ok(cadence)
}

/// The most times a change to the person's row is tried, another made at
/// the same moment coming first.
const TRIES: usize = 3;

/// Keeps `changes` in `c`'s person's own row, laid over `base`, as `by`
/// asked: over the row as it is when kept, never one another change made
/// meanwhile, on any replica.
async fn kept_over(
    store: &dyn BossStore,
    c: &Conversation,
    base: Cadence,
    changes: &[(&'static str, toml_edit::Value)],
    by: SetBy,
) -> Result<Cadence, NotSet> {
    let unread = |e: eyre::Report| {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's update settings couldn't be read or kept");
        NotSet::Unavailable(
            "Not changed: Desk couldn't keep them just now; try again in a moment.".into(),
        )
    };
    for _ in 0..TRIES {
        let was = store
            .update_settings(c.root())
            .await
            .map_err(unread)?
            .map(|row| row.settings);
        let mut settings = was.clone().unwrap_or_default();
        settings.extend(changes.iter().map(|(k, v)| (k.to_string(), value(v))));
        let cadence = keys(&settings)
            .and_then(|keys| base.laid(&keys))
            .map_err(|why| NotSet::Refused(format!("Not changed: {why}")))?;
        let set = store
            .set_update_settings(c.root(), was.as_ref(), &settings, by)
            .await
            .map_err(unread)?;
        if set.is_some() {
            return Ok(cadence);
        }
    }
    Err(NotSet::Unavailable(
        "Not changed: they were being changed at the same moment; try again.".into(),
    ))
}

/// `v`, a key's value as `[oversight.updates]` says it, as its row keeps
/// it.
fn value(v: &toml_edit::Value) -> Value {
    match v {
        toml_edit::Value::String(s) => json!(s.value()),
        toml_edit::Value::Boolean(b) => json!(b.value()),
        toml_edit::Value::Array(items) => Value::Array(items.iter().map(value).collect()),
        other => json!(other.to_string().trim()),
    }
}

/// Tells the boss of `c` its person's settings are now `cadence`, as a
/// `preference` notice it is given, and wakes it.
async fn told(bosses: &Bosses, c: &Conversation, cadence: &Cadence) {
    let notice = |at| NewNotice {
        conversation: c.id,
        kind: NoticeKind::Preference,
        source: "desk".into(),
        about: None,
        dedupe: format!("updates:{}", Uuid::new_v4()),
        text: format!(
            "Update settings changed in Desk: {}",
            describe(cadence, Runtime::Conversation)
        ),
        at,
        digest: None,
    };
    let recorded = async {
        let at = bosses.store.now().await?;
        bosses.store.record(&notice(at)).await
    };
    match recorded.await {
        Ok(_) => bosses.bus.kick(c.id).await,
        Err(e) => {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the boss couldn't be told its person's new update settings");
        }
    }
}

/// What Desk shows of a conversation's settings (§7.1).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Shown {
    /// Every key, as `[oversight.updates]` says it.
    pub settings: toml::Table,
    /// The preset they are, if one: any other is Custom.
    pub preset: Option<&'static str>,
    pub options: [&'static str; 5],
    pub next_roundup: Option<DateTime<Utc>>,
    pub held: Waiting,
    pub quiet_now: bool,
    /// `config` (the boss's own config.toml) or `person` (their own row).
    pub store: &'static str,
}

/// What waits on the next roundup or the person's asking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Waiting {
    /// Held for the next roundup.
    pub roundup: usize,
    /// Kept for when they ask.
    pub kept: usize,
    /// Of those, the cards only they can answer.
    pub needs_you: usize,
}

impl Waiting {
    /// What of `held` waits.
    fn of(held: &[Held]) -> Self {
        let count = |keeping| held.iter().filter(|h| h.keeping == keeping).count();
        Self {
            roundup: count(Keeping::Hold),
            kept: count(Keeping::Keep),
            needs_you: held.iter().filter(|h| h.kind == HeldKind::NeedsYou).count(),
        }
    }
}

/// What Desk shows of `cadence`, `c`'s person's settings kept where `kept`
/// keeps them, its times read in `tz`, at `now`: with no conversation yet,
/// nothing waits.
pub(crate) async fn shown(
    store: &dyn BossStore,
    kept: &Kept<'_>,
    cadence: Cadence,
    tz: Tz,
    c: Option<&Conversation>,
) -> Result<Shown> {
    let now = store.now().await?;
    let held = match c {
        Some(c) => store.held(c.id).await?,
        None => Vec::new(),
    };
    Ok(Shown {
        settings: cadence.written(),
        preset: cadence.preset_name(),
        options: OPTIONS,
        next_roundup: update_cadence::next_roundup(&cadence, now, &tz),
        held: Waiting::of(&held),
        quiet_now: update_cadence::quiet_now(&cadence, now, &tz),
        store: kept.name(),
    })
}

/// `crew.preferences of: updates` with nothing to change, in `c`, which
/// `hands` runs: its settings said with the next roundup and what waits
/// for it, or with `roundup_now`, the roundup asked for, in a turn given
/// the person's own words alone.
pub(crate) async fn said(
    bosses: &Bosses,
    hands: &dyn Hands,
    c: &Conversation,
    input: &Value,
) -> Result<Value, String> {
    const UNREAD: &str = "Desk couldn't read your update settings just now; try again in a moment.";
    let store = bosses.store.as_ref();
    if input["roundup_now"].as_bool() == Some(true) {
        if !heard(store, c).await {
            return Err("Only the person asks for their roundup now, in a message of their own. If they just did, ask them to say it again; else tell them they can.".into());
        }
        return match super::roundup::asked(bosses, hands, c).await {
            Ok(super::roundup::Asked::Coming) => Ok(json!("Asked: the roundup comes now.")),
            Ok(super::roundup::Asked::Nothing(said)) => Ok(json!(said)),
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's roundup now couldn't be made");
                Err("Desk couldn't ask for the roundup just now; try again in a moment.".into())
            }
        };
    }
    let (cadence, tz) = settings(store, hands, c)
        .await
        .ok_or("You no longer run this conversation: nothing was read.")?;
    let held = store.held(c.id).await.map_err(|e| {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "what waits for a boss's roundup couldn't be read");
        UNREAD.to_string()
    })?;
    let now = store.now().await.map_err(|_| UNREAD.to_string())?;
    let next = update_cadence::next_roundup(&cadence, now, &tz).map_or_else(
        || "No roundup is to come".to_string(),
        |at| format!("Next roundup {}", at.with_timezone(&tz).format("%H:%M")),
    );
    let waiting = Waiting::of(&held);
    Ok(json!(format!(
        "Their updates now: {} {next}; {} held for it, {} kept for when they ask.",
        describe(&cadence, Runtime::Conversation),
        waiting.roundup,
        waiting.kept
    )))
}

/// Whether the turn of `c` now running was given the person's own words
/// alone: a change of theirs, or their roundup now, is theirs to ask for.
pub(crate) async fn heard(store: &dyn BossStore, c: &Conversation) -> bool {
    store
        .heard(c.id, &c.latest_turn())
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether the boss's turn heard the person couldn't be read");
            false
        })
}

/// What the boss is told of a change it made on the person's word.
pub(crate) fn changed(cadence: &Cadence) -> Value {
    json!(format!(
        "Changed. Their updates now: {} Tell the person in one line what you changed.",
        describe(cadence, Runtime::Conversation)
    ))
}

/// What a sweep told of a line conversations are owed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Followed {
    /// The conversations told.
    pub told: Vec<Uuid>,
    /// Where the next sweep reads on from: None, from the first again.
    pub next: Option<Uuid>,
}

/// Says once, in each conversation `hands` runs that is owed it, after
/// `after`, that its boss now follows its person's update settings, as a
/// quiet notice row.
pub(crate) async fn tell_following(
    store: &dyn BossStore,
    hands: &dyn Hands,
    after: Option<Uuid>,
) -> Result<Followed> {
    tell_owed(store, hands, FOLLOWING, after, following).await
}

/// Says once, in each conversation `hands` runs that is owed `what`, after
/// `after`, what `said` makes of its person's settings, as a quiet notice
/// row.
pub(crate) async fn tell_owed(
    store: &dyn BossStore,
    hands: &dyn Hands,
    what: &'static str,
    after: Option<Uuid>,
    said: fn(&Cadence) -> String,
) -> Result<Followed> {
    let owed = store.owed(what, after, FOLLOWING_PER_SWEEP).await?;
    let next = (owed.len() == FOLLOWING_PER_SWEEP)
        .then(|| owed.last().map(|c| c.id))
        .flatten();
    let mut told = Vec::new();
    for c in owed {
        let Some((cadence, _)) = settings(store, hands, &c).await else {
            continue;
        };
        let paid = async {
            let notice = NewNotice {
                conversation: c.id,
                kind: NoticeKind::Preference,
                source: "hub".into(),
                about: None,
                dedupe: what.into(),
                text: said(&cadence),
                at: store.now().await?,
                digest: None,
            };
            store.pay(what, &notice).await
        };
        match paid.await {
            Ok(true) => told.push(c.id),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(conversation = %c.id, what, error = %format!("{e:#}"), "a conversation couldn't be told a line it is owed");
            }
        }
    }
    Ok(Followed { told, next })
}

/// The line saying the boss now follows `cadence`.
fn following(cadence: &Cadence) -> String {
    format!(
        "I now follow your Updates settings: {} Change them beside this chat, or just tell me.",
        describe(cadence, Runtime::Conversation)
    )
}

#[cfg(test)]
mod tests;
