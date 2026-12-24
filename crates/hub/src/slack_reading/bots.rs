//! The agents' own Slack bots, as a post in an agent's voice reaches them:
//! the workspaces each agent's bot is connected to, and a post with it.
//! Tests use a fake in place of the hub's Slack.

use std::sync::Arc;

use async_trait::async_trait;
use workforce_common::channels::OutboundMessage;

use super::api::Failed;
use crate::slack_onboarding::{SlackControl, SlackRefusal};

/// An agent's bot in one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bot {
    /// The workspace, as the agent's Slack setup names it.
    pub workspace: String,
    /// Its team id, once the bot is connected.
    pub team: Option<String>,
    /// Who the bot is there.
    pub name: String,
}

impl Bot {
    /// The team a rule for this bot's posts is kept under.
    pub fn team(&self) -> &str {
        self.team.as_deref().unwrap_or(&self.workspace)
    }
}

#[async_trait]
pub trait Bots: Send + Sync {
    /// `agent`'s own connected bots.
    async fn of(&self, agent: &str) -> Vec<Bot>;

    /// Posts `message` with `agent`'s bot in `workspace`: its `ts`.
    async fn post(
        &self,
        agent: &str,
        workspace: &str,
        message: &OutboundMessage,
    ) -> Result<String, Failed>;
}

/// The hub's own Slack, while it runs.
pub struct HubBots(pub Option<Arc<SlackControl>>);

/// The Slack errors a bot's failed post may name, in the order checked.
const SAID: [&str; 10] = [
    "not_in_channel",
    "channel_not_found",
    "is_archived",
    "msg_too_long",
    "missing_scope",
    "invalid_auth",
    "token_revoked",
    "account_inactive",
    "restricted_action",
    "ratelimited",
];

/// What a bot's failed post says, as Slack's own refusal when it names one.
fn failed_of(refusal: SlackRefusal) -> Failed {
    let said = format!("{refusal:#}");
    match SAID.iter().find(|error| said.contains(*error)) {
        Some(&"ratelimited") => Failed::Limited(super::api::DEFAULT_WAIT),
        Some(error) => Failed::Said((*error).to_string()),
        None => match refusal {
            SlackRefusal::Invalid(_) | SlackRefusal::Conflict(_) => {
                Failed::Said("not_authed".into())
            }
            SlackRefusal::Rejected(_) | SlackRefusal::Failed(_) => Failed::Unreachable,
        },
    }
}

#[async_trait]
impl Bots for HubBots {
    async fn of(&self, agent: &str) -> Vec<Bot> {
        let Some(slack) = &self.0 else {
            return Vec::new();
        };
        slack
            .bots(agent)
            .await
            .into_iter()
            .map(|(workspace, identity)| Bot {
                workspace,
                team: identity.team_id,
                name: identity.display_name,
            })
            .collect()
    }

    async fn post(
        &self,
        agent: &str,
        workspace: &str,
        message: &OutboundMessage,
    ) -> Result<String, Failed> {
        let slack = self
            .0
            .as_ref()
            .ok_or_else(|| Failed::Said("not_authed".into()))?;
        slack
            .bot_post(agent, workspace, message)
            .await
            .map_err(failed_of)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bots_failed_post_reads_as_slacks_refusal_when_it_names_one() {
        assert_eq!(
            failed_of(SlackRefusal::Failed(eyre::eyre!(
                "Slack API error: not_in_channel"
            ))),
            Failed::Said("not_in_channel".into())
        );
        assert_eq!(
            failed_of(SlackRefusal::Failed(eyre::eyre!("ratelimited"))),
            Failed::Limited(super::super::api::DEFAULT_WAIT)
        );
        assert_eq!(
            failed_of(SlackRefusal::Failed(eyre::eyre!("connection reset"))),
            Failed::Unreachable
        );
        assert_eq!(
            failed_of(SlackRefusal::Invalid("no bot".into())),
            Failed::Said("not_authed".into())
        );
        assert_eq!(
            Bot {
                workspace: "acme".into(),
                team: None,
                name: "Lattice".into(),
            }
            .team(),
            "acme"
        );
    }
}
