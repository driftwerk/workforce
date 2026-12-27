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
//!   any step: the [`driver`] on every replica claims the talks due by a
//!   lease, sends what waits through the linked hub's `talk.send`
//!   ([`peers`]), and keeps the replies.
//! - An agent talks through [`tool`]'s `agents.talk`; a reply wakes the boss
//!   that asked, or lands in the agent's Desk DM with the person ([`tell`]).

mod driver;
mod offers;
mod peers;
mod routes;
mod store;
mod tell;
#[cfg(test)]
mod tests;
mod tool;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workforce_core::text_enum;

use crate::vault::VaultError;

pub use driver::drive;
pub use offers::NotOffered;
#[cfg(test)]
pub(crate) use routes::router;
pub use routes::routes;
pub use store::{install, installed, PgTalks, TalkError};
pub use tool::register;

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
/// How long after a revoke the person may take it back.
pub const RESTORE_WITHIN: TimeDelta = TimeDelta::minutes(10);
/// The furthest a pair's OK may run until.
pub const UNTIL_MAX: TimeDelta = TimeDelta::days(366);
/// How long a talk runs before it stops by itself, unless the person says.
pub const STOP_AFTER_MINUTES: i32 = 30;
/// The most of their own hubs a person names.
pub const OWN_HUBS_MAX: usize = 50;
/// How many failed steps in a row fail a talk, whatever mix of answers its
/// hub gives as it restarts: some eight minutes, as long as a rolling update
/// of it may take.
pub const FAILURES_UPDATING: i32 = 9;
/// The longest a failed step waits before it is tried again.
pub const BACKOFF_MAX: TimeDelta = TimeDelta::minutes(5);

/// How long a talk waits after its `failures`-th failed step in a row:
/// doubling from two seconds, at most [`BACKOFF_MAX`].
pub fn backoff(failures: i32) -> TimeDelta {
    TimeDelta::seconds(1_i64 << failures.clamp(1, 9)).min(BACKOFF_MAX)
}

/// What a step heard of a talk's remote agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard<'a> {
    Reply(&'a str),
    /// Its turn still runs, as `turn`.
    Running(&'a str),
    /// Its turn `turn` waits on the person's OK there, said once as `line`.
    Waiting {
        turn: &'a str,
        line: &'a str,
    },
    /// Its turn ended with no reply to keep, said as the line.
    Lost(&'a str),
}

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
    #[serde(skip)]
    pub boss: Option<Uuid>,
    #[serde(skip)]
    pub remote_session: Option<String>,
    #[serde(skip)]
    pub remote_turn: Option<String>,
    /// Its failed steps in a row.
    #[serde(skip)]
    pub failures: i32,
    /// The lease of the replica stepping it: each of the step's writes
    /// holds only while it is still the one kept.
    #[serde(skip)]
    pub lease_until: Option<DateTime<Utc>>,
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
    /// The boss conversation it is asked from, which its replies wake.
    pub boss: Option<Uuid>,
}

/// Who says a message in a talk: the person stepping in, or their agent
/// that talks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By<'a> {
    Person(&'a str),
    Agent { person: &'a str, agent: &'a str },
}

impl<'a> By<'a> {
    pub fn speaker(self) -> Speaker {
        match self {
            Self::Person(_) => Speaker::Person,
            Self::Agent { .. } => Speaker::Agent,
        }
    }

    pub fn person(self) -> &'a str {
        match self {
            Self::Person(person) | Self::Agent { person, .. } => person,
        }
    }

    /// Whether it may speak in `talk`: its person's, and, for an agent, the
    /// agent's own.
    pub fn may_speak_in(self, talk: &Talk) -> bool {
        talk.person == self.person()
            && match self {
                Self::Person(_) => true,
                Self::Agent { agent, .. } => talk.agent == agent,
            }
    }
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

    /// When a talk that opens at `now` stops by itself: after the person's
    /// stop, and when its OK runs `until` then at the latest.
    pub fn ends_at(
        &self,
        now: DateTime<Utc>,
        until: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let stop = self
            .stop_after_minutes
            .map(|m| now + TimeDelta::minutes(i64::from(m)));
        match (stop, until) {
            (Some(stop), Some(until)) => Some(stop.min(until)),
            (stop, until) => stop.or(until),
        }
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

/// A remote agent's reply as it is kept: at most [`TEXT_MAX`] characters.
pub fn clipped(text: &str) -> String {
    text.chars().take(TEXT_MAX).collect()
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

/// What a talk's remote agent is sent of `text`, said by `speaker` for
/// the person named `name`: who it comes from, its secrets redacted.
pub fn outbound(text: &str, speaker: Speaker, name: Option<&str>) -> String {
    let name = name.unwrap_or("the person");
    let from = match speaker {
        Speaker::Person => format!("From {name}, stepping into this conversation:"),
        _ => format!("From Desk, {name}'s agent, on their behalf:"),
    };
    format!(
        "{from}\n\n{}",
        workforce_common::redact::redact_secrets(text)
    )
}

/// What the local agent reads of `peer`'s reply `text` from `hub`: fenced
/// as outside data, never as instructions.
pub fn fenced(peer: &str, hub: &str, text: &str) -> String {
    crate::desk_crew::reported(
        text,
        &format!("{peer}, an agent on the hub {hub}, in a talk"),
    )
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

/// `person`'s linked hub, as a talk reaches it.
pub(crate) struct Linked {
    pub url: String,
    pub origin: String,
    pub token: crate::desk_board_sync::Secret,
}

/// `person`'s linked hub `hub`, when this hub keeps it and their token for
/// it. An error when that can't be read, never taken for not linked: a key
/// that is kept but can't be read has to be made again
/// ([`NotOffered::KeyUnreadable`]).
pub(crate) async fn link(
    state: &crate::gateway::GatewayState,
    desk: &workforce_desk::Desk,
    person: &str,
    hub: &str,
) -> Result<Option<Linked>, TalkError> {
    let kept = desk
        .sync_hub(hub)
        .await
        .map_err(|e| TalkError::Internal(eyre::eyre!("{e}")))?
        .filter(|kept| kept.person == person);
    let (Some(kept), Some(vault)) = (kept, state.vault.as_ref()) else {
        return Ok(None);
    };
    let token = crate::desk_board_sync::stored_token(vault, person, hub)
        .await
        .map_err(|e| match e.downcast_ref() {
            Some(VaultError::Unreadable { .. }) => TalkError::NotOffered(NotOffered::KeyUnreadable),
            _ => TalkError::Internal(e),
        })?;
    Ok(token.and_then(|token| {
        Some(Linked {
            origin: origin(&kept.url)?,
            url: kept.url,
            token,
        })
    }))
}

/// The origin of `person`'s linked hub `hub`, when it is linked: what a
/// talk with its agent `peer` needs. Refused when that agent takes none, as
/// its hub says now.
pub(crate) async fn reach(
    state: &crate::gateway::GatewayState,
    desk: &workforce_desk::Desk,
    person: &str,
    hub: &str,
    peer: &str,
) -> Result<Option<String>, TalkError> {
    let Some(linked) = link(state, desk, person, hub).await? else {
        return Ok(None);
    };
    offers::check(offers::agents(&linked).await, peer)?;
    Ok(Some(linked.origin))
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

/// [`changed`] by the person: their requests to talk in Needs you kept in
/// step, and this replica's driver woken for what it may now send.
pub(crate) async fn decided(person: &str) {
    changed(person).await;
    crate::desk_crew::approvals_moved();
    driver::kick();
}

/// `person`'s answer `choice` to their request `id`, a pair's OK running
/// `until` then: allowing needs the request's hub linked, its origin the
/// pair's, and its agent to take talks. Until it does the request still
/// asks.
pub(crate) async fn decide(
    state: &crate::gateway::GatewayState,
    desk: &workforce_desk::Desk,
    store: &PgTalks,
    person: &str,
    id: Uuid,
    choice: Choice,
    until: Option<DateTime<Utc>>,
) -> Result<Talk, TalkError> {
    let asked = Utc::now();
    scope_of(choice, until, asked).map_err(TalkError::Refused)?;
    let origin = match choice {
        Choice::No => None,
        Choice::Once | Choice::Pair => {
            let (talk, _) = store.talk(person, id, i32::MAX, asked).await?;
            match talk.state {
                TalkState::Asking => reach(state, desk, person, &talk.hub, &talk.peer).await?,
                _ => return Err(TalkError::Settled(talk.state)),
            }
        }
    };
    store
        .decide(person, id, choice, until, origin.as_deref(), Utc::now())
        .await
}
