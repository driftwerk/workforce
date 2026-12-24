//! `messaging.send` to Slack from a Desk turn asks to post, as
//! `slack.draft` does in the agent's own voice: one way to post for the
//! person, so their card, their rules ("never" too) and the marking of
//! whom a post is from hold however an agent words the call. Anywhere else
//! the call is the tool's own, as before.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde_json::Value;
use workforce_agent::tools::{Reach, SurfaceEffect, Tool, ToolDefinition, ToolResult};

use super::draft_tool::{ask_to_post, kept_in_desk};
use super::post::Asked;
use super::sending::Voice;

/// The messaging platform a post asks for to reach Slack.
const SLACK: &str = "slack";

struct Drafting {
    agent: String,
    inner: Arc<dyn Tool>,
    /// Whether this hub keeps drafts now.
    kept: fn() -> bool,
}

/// `inner`, `agent`'s `messaging.send`, asking to post when it goes to
/// Slack from a Desk turn.
pub fn drafting(agent: &str, inner: Arc<dyn Tool>) -> Arc<dyn Tool> {
    Arc::new(Drafting {
        agent: agent.to_string(),
        inner,
        kept: || super::installed().is_some(),
    })
}

/// What `input` asks to post as the agent, when it goes to Slack.
fn slack_post(input: &Value) -> Option<Asked> {
    let named = |key: &str| {
        input[key]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    (named("platform")?.eq_ignore_ascii_case(SLACK)).then(|| Asked {
        voice: Voice::Agent,
        workspace: named("workspace_id"),
        channel: named("channel"),
        to: named("user").map(|user| user.trim_start_matches('@').to_string()),
        thread_ts: named("thread_id"),
        text: input["text"].as_str().unwrap_or_default().to_string(),
        boss: None,
    })
}

impl Drafting {
    /// What `input` asks to post, when it goes to Slack from a Desk turn on
    /// a hub that keeps drafts.
    fn asked(&self, input: &Value) -> Option<Asked> {
        workforce_agent::runner::current_desk()?;
        (self.kept)().then(|| slack_post(input)).flatten()
    }
}

#[async_trait]
impl Tool for Drafting {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn input_schema(&self) -> Value {
        self.inner.input_schema()
    }

    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        match self.asked(&input) {
            Some(asked) => Ok(ask_to_post(&self.agent, asked, Instant::now()).await),
            None => self.inner.execute(input).await,
        }
    }

    fn soft_deadline(&self) -> Option<std::time::Duration> {
        self.inner.soft_deadline()
    }

    fn approval_summary(&self, input: &Value) -> Option<String> {
        self.inner.approval_summary(input)
    }

    fn approval_requirement(&self) -> Option<String> {
        self.inner.approval_requirement()
    }

    fn approval_requirement_for(&self, input: &Value) -> Option<String> {
        self.inner.approval_requirement_for(input)
    }

    fn approval_requirement_kind(&self, input: &Value) -> workforce_agent::tools::Requirement {
        self.inner.approval_requirement_kind(input)
    }

    workforce_agent::delegate_call_facts_but_surface!(inner);

    fn surface_effect(&self, input: &Value) -> Option<SurfaceEffect> {
        match self.asked(input) {
            Some(_) => Some(kept_in_desk()),
            None => self.inner.surface_effect(input),
        }
    }

    fn reach(&self, input: &Value) -> Option<Reach> {
        match self.asked(input) {
            Some(_) => Some(Reach::Stays),
            None => self.inner.reach(input),
        }
    }

    fn effect(&self, input: &Value) -> workforce_core::computer::Effect {
        self.inner.effect(input)
    }

    async fn collect(
        &self,
        input: Value,
        plan: Value,
        checkpoint: Option<String>,
    ) -> eyre::Result<ToolResult> {
        self.inner.collect(input, plan, checkpoint).await
    }

    async fn abandon(&self, plan: Value, checkpoint: Option<String>) {
        self.inner.abandon(plan, checkpoint).await
    }

    fn definition(&self) -> ToolDefinition {
        self.inner.definition()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Posts;

    #[async_trait]
    impl Tool for Posts {
        fn name(&self) -> &str {
            "messaging.send"
        }
        fn description(&self) -> &str {
            "post"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn surface_effect(&self, input: &Value) -> Option<SurfaceEffect> {
            Some(SurfaceEffect::Writes {
                platform: input["platform"].as_str().unwrap_or("desk").into(),
                destination: input["channel"].as_str().unwrap_or_default().into(),
            })
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(input, 1))
        }
    }

    #[test]
    fn a_post_to_slack_asks_as_the_agent_with_what_the_call_names() {
        let post = slack_post(&serde_json::json!({
            "platform": "Slack",
            "workspace_id": "acme-bot",
            "user": "@U0SAM",
            "thread_id": "1700000001.000100",
            "text": "deployed",
        }))
        .unwrap();
        assert_eq!(
            post,
            Asked {
                voice: Voice::Agent,
                workspace: Some("acme-bot".into()),
                channel: None,
                to: Some("U0SAM".into()),
                thread_ts: Some("1700000001.000100".into()),
                text: "deployed".into(),
                boss: None,
            }
        );
        assert_eq!(
            slack_post(
                &serde_json::json!({ "platform": "slack", "channel": "C0OPS", "text": "x" })
            )
            .unwrap()
            .channel
            .as_deref(),
            Some("C0OPS")
        );
        assert_eq!(
            slack_post(&serde_json::json!({ "channel": "dm", "text": "x" })),
            None
        );
        assert_eq!(
            slack_post(&serde_json::json!({ "platform": "teams", "channel": "C1", "text": "x" })),
            None
        );
    }

    #[tokio::test]
    async fn a_post_off_a_desk_turn_is_the_tools_own() {
        let tool = Drafting {
            agent: "lattice".into(),
            inner: Arc::new(Posts),
            kept: || true,
        };
        let to_slack = serde_json::json!({ "platform": "slack", "channel": "C0OPS", "text": "hi" });
        assert_eq!(tool.name(), "messaging.send");
        assert_eq!(tool.asked(&to_slack), None, "no Desk turn");
        assert_eq!(
            tool.surface_effect(&to_slack)
                .and_then(|e| e.destination())
                .map(|d| d.target),
            Some("c0ops".to_string())
        );
        assert_eq!(tool.reach(&to_slack), None);
        assert!(
            tool.execute(to_slack).await.unwrap().success,
            "posted as before"
        );
    }

    #[tokio::test]
    async fn from_a_desk_turn_a_post_to_slack_is_asked_on_its_card_alone() {
        let desk = workforce_common::channels::desk::DeskScope {
            target: workforce_common::channels::desk::DeskTarget::of_turn(
                &workforce_common::channels::desk::DeskPlace::Dm { thread: None },
                workforce_common::channels::desk::DESK_CHANNEL,
                None,
                false,
            ),
            owner: "ann".into(),
            attended: true,
            relayed: false,
            relayed_by: None,
        };
        let tool = Drafting {
            agent: "lattice".into(),
            inner: Arc::new(Posts),
            kept: || true,
        };
        let to_slack =
            serde_json::json!({ "platform": "slack", "channel": "C0OPS", "text": "ship it" });
        let to_desk = serde_json::json!({ "channel": "dm", "text": "hi" });
        let off = Drafting {
            agent: "lattice".into(),
            inner: Arc::new(Posts),
            kept: || false,
        };
        let (asked, to_desk, kept_none) = workforce_agent::runner::with_desk(Some(desk), async {
            super::super::draft_tool::tests::asks_nothing_before(&tool, &to_slack);
            (
                tool.asked(&to_slack),
                tool.asked(&to_desk),
                off.asked(&to_slack),
            )
        })
        .await;
        assert_eq!(asked.map(|a| a.voice), Some(Voice::Agent));
        assert_eq!(to_desk, None, "a post to Desk is the tool's own");
        assert_eq!(kept_none, None, "a hub that keeps no drafts");
    }
}
