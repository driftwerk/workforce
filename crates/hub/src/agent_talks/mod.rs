//! Agents talking to agents on other hubs, for a person, with their OK
//! (DW-1020, `designs/dw-1020-agents-talk-and-slack.md`).
//!
//! - **A talk** is one conversation between an agent here and an agent
//!   (`peer`) on a hub the person linked (`desk_board_sync`'s linked hubs),
//!   about one purpose. **A pair** is the person, the agent, the linked
//!   hub's origin and the peer: a linked hub that moves is a new pair.
//! - **Only the person decides.** A model can only ask: its talk waits in
//!   `asking` until the person answers through their own route here
//!   ([`routes`]). No tool, message or remote reply can answer it.
//! - **A grant** is the person's OK for a pair: once (its own talk alone),
//!   always, or until a time. Revoking one stops its pair's open talks.
//! - Everything is kept in Postgres (schema `talks`), so any replica serves
//!   any step.

mod routes;
mod store;
#[cfg(test)]
mod tests;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workforce_core::text_enum;

pub use routes::routes;
pub use store::{install, installed, PgTalks, TalkError};

text_enum!(TalkState {
    Asking => "asking",
    Open => "open",
    Declined => "declined",
    Lapsed => "lapsed",
    Stopped => "stopped",
    Ended => "ended",
    Failed => "failed",
});

text_enum!(Speaker {
    Agent => "agent",
    Peer => "peer",
    Person => "person",
    Hub => "hub",
});

text_enum!(Passing {
    Queued => "queued",
    Sent => "sent",
    Kept => "kept",
    Dropped => "dropped",
});

text_enum!(Scope {
    Once => "once",
    Always => "always",
    Until => "until",
});

text_enum!(Choice {
    Once => "once",
    Pair => "pair",
    No => "no",
});

text_enum!(Stop {
    Person => "person",
    Time => "time",
    Revoked => "revoked",
});

/// The most talks a person has open or asking at once.
pub const LIVE_MAX: i64 = 5;
/// The most talks waiting on a person's answer at once.
pub const ASKING_MAX: i64 = 3;
/// The most talks a person's agents start in an hour.
pub const STARTS_PER_HOUR: i64 = 20;
/// The most messages one talk holds.
pub const MESSAGES_MAX: i64 = 60;
/// The most characters one message holds.
pub const TEXT_MAX: usize = 8_000;
/// The most characters a purpose, or one thing shared, holds.
pub const LINE_MAX: usize = 200;
/// The most things a talk says it shares.
pub const SHARES_MAX: usize = 10;
/// How long a request waits on the person before it lapses.
pub const ASKING_LASTS: TimeDelta = TimeDelta::hours(24);
/// How long a No keeps a pair from asking again.
pub const REFUSED_FOR: TimeDelta = TimeDelta::hours(24);
/// The furthest a pair's OK may run until.
pub const UNTIL_MAX: TimeDelta = TimeDelta::days(366);
/// How long a talk runs before it stops by itself, unless the person says.
pub const STOP_AFTER_MINUTES: i32 = 30;
/// The most of their own hubs a person names.
pub const OWN_HUBS_MAX: usize = 50;

/// The person's OK for a pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub id: Uuid,
    #[serde(skip)]
    pub person: String,
    pub agent: String,
    pub hub: String,
    pub origin: String,
    pub peer: String,
    pub scope: Scope,
    pub until: Option<DateTime<Utc>>,
    pub talk: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl Grant {
    /// Whether it lets the talk `talk` (none for a new one) run at `now`: a
    /// once grant only its own.
    pub fn covers(&self, talk: Option<Uuid>, now: DateTime<Utc>) -> bool {
        self.revoked_at.is_none()
            && match self.scope {
                Scope::Once => talk.is_some() && talk == self.talk,
                Scope::Always => true,
                Scope::Until => self.until.is_some_and(|until| until > now),
            }
    }
}

/// A grant as the person's list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantView {
    #[serde(flatten)]
    pub grant: Grant,
    pub active: bool,
    pub last_talked_at: Option<DateTime<Utc>>,
    pub topics: Vec<String>,
}

/// One talk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Talk {
    pub id: Uuid,
    #[serde(skip)]
    pub person: String,
    pub agent: String,
    pub hub: String,
    pub origin: Option<String>,
    pub peer: String,
    pub purpose: String,
    pub shares: Vec<String>,
    pub state: TalkState,
    pub why: Option<String>,
    pub grant_id: Option<Uuid>,
    pub scope: Option<Scope>,
    pub until: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One message of a talk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub seq: i32,
    pub speaker: Speaker,
    pub text: String,
    pub passing: Passing,
    pub at: DateTime<Utc>,
}

/// A talk as the person's list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TalkView {
    #[serde(flatten)]
    pub talk: Talk,
    pub messages: i64,
    pub last: Option<Message>,
}

/// What an agent asks to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTalk {
    pub person: String,
    pub agent: String,
    pub hub: String,
    pub peer: String,
    pub purpose: String,
    pub shares: Vec<String>,
    pub message: String,
}

/// How a person wants new pairs asked about and talks run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub stop_after_minutes: Option<i32>,
    pub tell_on_start: bool,
    pub show_in_chat: bool,
    pub own_hubs_free: bool,
    pub own_hubs: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            stop_after_minutes: Some(STOP_AFTER_MINUTES),
            tell_on_start: true,
            show_in_chat: true,
            own_hubs_free: false,
            own_hubs: Vec::new(),
        }
    }
}

impl Settings {
    /// Them, checked: a stop between 5 minutes and a day, and each own hub
    /// a hub's id.
    pub fn checked(self) -> Result<Self, &'static str> {
        if self
            .stop_after_minutes
            .is_some_and(|m| !(5..=1440).contains(&m))
        {
            return Err("A talk stops after between 5 minutes and a day, or never.");
        }
        if self.own_hubs.len() > OWN_HUBS_MAX
            || self
                .own_hubs
                .iter()
                .any(|h| workforce_desk::check_hub_id(h).is_err())
        {
            return Err("Name your own hubs by their ids, at most 50.");
        }
        Ok(Self {
            own_hubs: dedup(self.own_hubs),
            ..self
        })
    }

    /// When a talk that opens at `now` stops by itself.
    pub fn ends_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.stop_after_minutes
            .map(|m| now + TimeDelta::minutes(i64::from(m)))
    }

    /// Whether a talk with an agent on `hub` needs no OK: the person frees
    /// their own hubs, and it is one.
    pub fn frees(&self, hub: &str) -> bool {
        self.own_hubs_free && self.own_hubs.iter().any(|h| h == hub)
    }
}

fn dedup(mut items: Vec<String>) -> Vec<String> {
    items.sort();
    items.dedup();
    items
}

/// How many of a person's talks count against [`refusal`]'s limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub live: i64,
    pub asking: i64,
    pub started_last_hour: i64,
    pub refused_lately: bool,
}

/// Why a new talk can't start, given `counts`, when it would ask the
/// person (`asks`): the first limit it passes, in words.
pub fn refusal(counts: Counts, asks: bool) -> Option<&'static str> {
    if asks && counts.refused_lately {
        Some("The person said no to this pair in the last day: don't ask again yet.")
    } else if counts.live >= LIVE_MAX {
        Some("Five talks are open or waiting already: end one first.")
    } else if asks && counts.asking >= ASKING_MAX {
        Some("Three requests already wait on the person: wait for their answers.")
    } else if counts.started_last_hour >= STARTS_PER_HOUR {
        Some("Twenty talks were started in the last hour: wait a while.")
    } else {
        None
    }
}

/// The grant a decision makes at `now`: none for No.
pub fn scope_of(
    choice: Choice,
    until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<Option<(Scope, Option<DateTime<Utc>>)>, &'static str> {
    match (choice, until) {
        (Choice::No, _) => Ok(None),
        (Choice::Once, None) => Ok(Some((Scope::Once, None))),
        (Choice::Once, Some(_)) => Err("A date is for a pair's OK, not a single talk's."),
        (Choice::Pair, None) => Ok(Some((Scope::Always, None))),
        (Choice::Pair, Some(until)) if until <= now => Err("That date has passed."),
        (Choice::Pair, Some(until)) if until > now + UNTIL_MAX => {
            Err("An OK runs for a year at most.")
        }
        (Choice::Pair, Some(until)) => Ok(Some((Scope::Until, Some(until)))),
    }
}

/// `text` trimmed, when it is something and at most `max` characters, on
/// one line when `line`.
fn said(text: &str, max: usize, line: bool) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()
        && text.chars().count() <= max
        && !(line && text.chars().any(char::is_control)))
    .then(|| text.to_string())
}

/// A message, checked.
pub fn message_of(text: &str) -> Result<String, &'static str> {
    said(text, TEXT_MAX, false).ok_or("A message is some text, at most 8,000 characters.")
}

impl NewTalk {
    /// It, checked and trimmed.
    pub fn checked(self) -> Result<Self, &'static str> {
        workforce_desk::check_hub_id(&self.hub).map_err(|_| "That isn't a linked hub's id.")?;
        if !crate::desk_board_sync::agent_id_ok(&self.peer) {
            return Err("That isn't an agent's id.");
        }
        let purpose =
            said(&self.purpose, LINE_MAX, true).ok_or("Say what it is about, in one line.")?;
        if self.shares.len() > SHARES_MAX {
            return Err("Name at most ten things it shares.");
        }
        let shares = self
            .shares
            .iter()
            .map(|s| said(s, LINE_MAX, true))
            .collect::<Option<Vec<_>>>()
            .ok_or("Name each thing it shares in one line.")?;
        Ok(Self {
            purpose,
            shares,
            message: message_of(&self.message)?,
            ..self
        })
    }
}

/// The origin (`scheme://host[:port]`) of a linked hub's `url`, which a
/// pair is known by.
pub fn origin(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .map(|u| u.origin())
        .filter(url::Origin::is_tuple)
        .map(|o| o.ascii_serialization())
}

/// The origin of `person`'s linked hub `hub`, when this hub keeps it and
/// their token for it: what a talk with an agent there needs.
pub(crate) async fn linked(
    state: &crate::gateway::GatewayState,
    desk: &workforce_desk::Desk,
    person: &str,
    hub: &str,
) -> Option<String> {
    let kept = desk.sync_hub(hub).await.ok().flatten()?;
    crate::desk_board_sync::read_token(state.vault.as_deref()?, person, hub)?;
    origin(&kept.url)
}

/// Tells `person`'s Desks, on every replica, that their talks changed.
pub(crate) async fn changed(person: &str) {
    if let Some(push) = crate::session_push::installed() {
        push.signal(
            workforce_common::channels::desk::DeskSignal::Talks,
            Some(person),
        )
        .await;
    }
}
