//! Whether an agent on a linked hub takes talks, asked of its hub before
//! the person is asked to allow one, and again as they allow it.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use workforce_desk::board_sync::RemoteError;

use super::{Linked, TalkError};
use crate::desk_board_sync::{listed_agents, ListedAgent};

/// Why an agent on a linked hub can't be talked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotOffered {
    NoAgent,
    TakesNoTalks,
    KeyRefused,
    HubRefused,
    Unreachable,
}

impl NotOffered {
    /// Why, in this hub's own words, for the person and their agent alike.
    pub fn words(self) -> &'static str {
        match self {
            Self::NoAgent => "There is no such agent on that hub for the person.",
            Self::TakesNoTalks => "That agent takes no talks from other hubs: its hub needs updating, or an administrator there has them off.",
            Self::KeyRefused => "That hub no longer takes the key this one has for it: the person needs to link it again in Desk.",
            Self::HubRefused => "That hub turned the person away: whoever runs it can say why.",
            Self::Unreachable => "That hub can't be reached right now: try again in a few minutes.",
        }
    }

    fn of(e: RemoteError) -> Self {
        match e {
            RemoteError::NoToken => Self::KeyRefused,
            RemoteError::Refused(_) => Self::HubRefused,
            _ => Self::Unreachable,
        }
    }
}

static HTTP: LazyLock<Arc<reqwest::Client>> = LazyLock::new(|| {
    Arc::new(
        reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default(),
    )
});

/// Whether `peer`, among the agents its hub `listed` (none from one too old
/// to list them), takes talks.
pub(super) fn offered(listed: Option<&[ListedAgent]>, peer: &str) -> Result<(), NotOffered> {
    let agents = listed.ok_or(NotOffered::TakesNoTalks)?;
    match agents.iter().find(|a| a.id == peer) {
        None => Err(NotOffered::NoAgent),
        Some(agent) if agent.talks => Ok(()),
        Some(_) => Err(NotOffered::TakesNoTalks),
    }
}

/// The agents `linked` lets its person reach, and which take talks; none
/// from a hub too old to list them.
pub(super) async fn agents(linked: &Linked) -> Result<Option<Vec<ListedAgent>>, NotOffered> {
    listed_agents(&linked.url, &linked.token, &HTTP)
        .await
        .map_err(|e| {
            tracing::info!(
                said = %workforce_common::redact::redact_secrets(&e.to_string()),
                "a linked hub didn't list its agents for a talk"
            );
            NotOffered::of(e)
        })
}

/// Refuses a talk with `peer` on `linked` that its hub wouldn't take.
pub(super) async fn check(linked: &Linked, peer: &str) -> Result<(), TalkError> {
    agents(linked)
        .await
        .and_then(|listed| offered(listed.as_deref(), peer))
        .map_err(TalkError::NotOffered)
}
