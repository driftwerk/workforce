//! Whether an agent on a linked hub takes talks, asked of its hub before
//! the person is asked to allow one, and again as they allow it.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use workforce_desk::board_sync::RemoteError;

use super::{Linked, TalkError};
use crate::desk_board_sync::{
    hub_http, listed_agents, ListedAgent, Secret, TakesTalks, LINKS_OFF, NOT_DESKS_KEY,
};
use crate::recent::Recent;
use crate::remote_mcp::server::NoTalks;

/// Why an agent on a linked hub can't be talked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotOffered {
    NoAgent,
    NeedsUpdating,
    SwitchedOff,
    NotForPerson,
    /// It says it takes none, and no reason this hub knows.
    TakesNoTalks,
    KeyRefused,
    /// The key kept for it here can't be read. Mended as a refused one is, by
    /// linking it again, so Desk is told the same.
    #[serde(rename = "key_refused")]
    KeyUnreadable,
    HubRefused,
    Busy,
    Unusable,
    Unreachable,
}

impl NotOffered {
    /// Why, in this hub's own words, for the person and their agent alike.
    pub fn words(self) -> &'static str {
        match self {
            Self::NoAgent => "That hub has no such agent, or doesn't offer it to this account.",
            Self::NeedsUpdating => "That hub needs updating before its agents take talks from other hubs.",
            Self::SwitchedOff => "That hub has talks from other hubs switched off: an administrator there can switch them on.",
            Self::NotForPerson => "That hub doesn't let this account talk to that agent from here, or asks first each time: an administrator there can change that.",
            Self::TakesNoTalks => "That agent takes no talks from other hubs.",
            Self::KeyRefused => "That hub no longer takes the key this one has for it: it needs linking again in Desk.",
            Self::KeyUnreadable => "This hub can't read the key it keeps for that one: it needs linking again in Desk.",
            Self::HubRefused => "That hub turned this account away: whoever runs it can say why.",
            Self::Busy => "That hub is being asked too often: try again in a few minutes.",
            Self::Unusable => "That hub answered in a way this one can't use: whoever runs it can look into it.",
            Self::Unreachable => "That hub can't be reached right now: try again in a few minutes.",
        }
    }

    fn of(e: &RemoteError) -> Self {
        match e {
            RemoteError::NoToken => Self::KeyRefused,
            RemoteError::Refused(why) if why == NOT_DESKS_KEY => Self::KeyRefused,
            RemoteError::Refused(why) if why == LINKS_OFF => Self::SwitchedOff,
            RemoteError::Refused(_) => Self::HubRefused,
            RemoteError::RateLimited { .. } => Self::Busy,
            RemoteError::Offline(_) => Self::Unreachable,
            _ => Self::Unusable,
        }
    }
}

/// The agents a hub lets its person reach (none from one too old to list
/// them), or why it doesn't say.
type Listed = Result<Option<Vec<ListedAgent>>, NotOffered>;

static HTTP: LazyLock<Arc<reqwest::Client>> = LazyLock::new(|| hub_http(Duration::from_secs(20)));

/// What each hub last answered each key an agent asked it with, so an agent
/// that asks over and over doesn't call it each time.
static LATELY: LazyLock<Recent<(String, Secret), Listed>> =
    LazyLock::new(|| Recent::new(Duration::from_secs(10)));

/// Refuses `agent` when its hub says it takes no talks, or doesn't say.
pub(super) fn takes(agent: &ListedAgent) -> Result<(), NotOffered> {
    match agent.talks {
        TakesTalks::Yes => Ok(()),
        TakesTalks::Unsaid => Err(NotOffered::NeedsUpdating),
        TakesTalks::No(Some(NoTalks::OffHere)) => Err(NotOffered::SwitchedOff),
        TakesTalks::No(Some(NoTalks::NotForPerson)) => Err(NotOffered::NotForPerson),
        TakesTalks::No(None) => Err(NotOffered::TakesNoTalks),
    }
}

/// Refuses `peer` unless it is among the agents its hub `listed` and takes
/// talks.
pub(super) fn offered(listed: Option<&[ListedAgent]>, peer: &str) -> Result<(), NotOffered> {
    listed
        .ok_or(NotOffered::NeedsUpdating)?
        .iter()
        .find(|a| a.id == peer)
        .ok_or(NotOffered::NoAgent)
        .and_then(takes)
}

/// The agents `linked` lets its person reach, and which take talks, asked
/// of it now.
pub(super) async fn agents(linked: &Linked) -> Listed {
    listed_agents(&linked.url, &linked.token, &HTTP)
        .await
        .map_err(|e| {
            let why = NotOffered::of(&e);
            tracing::info!(origin = %linked.origin, ?why, "a linked hub didn't list its agents for a talk");
            why
        })
}

/// [`agents`], as `linked` answered a few seconds ago when it did: for an
/// agent's asking, never the person's answer.
pub(super) async fn agents_lately(linked: &Linked) -> Listed {
    let key = (linked.url.clone(), linked.token.clone());
    if let Some(listed) = LATELY.get(&key) {
        return listed;
    }
    let listed = agents(linked).await;
    LATELY.put(key, listed.clone());
    listed
}

/// Refuses a talk with `peer` when the hub that answered `listed` wouldn't
/// take it.
pub(super) fn check(listed: Listed, peer: &str) -> Result<(), TalkError> {
    listed
        .and_then(|listed| offered(listed.as_deref(), peer))
        .map_err(TalkError::NotOffered)
}

/// Lets go of what hubs answered lately.
#[cfg(test)]
pub(super) fn forget() {
    LATELY.age(Duration::from_secs(60));
}
