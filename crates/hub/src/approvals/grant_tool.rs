//! `wasm_skill.ask_grant`: the agent asks the person, on an Allow card, to
//! let a WASM skill call the platform tools it declares
//! ([`super::grant`]). The agent names the skill and nothing else; the
//! person's Allow is the grant.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use workforce_agent::tools::view::ApprovalView;
use workforce_agent::tools::{Reach, Tool, ToolResult};

use super::grant::{self, Ask, Asking, Raised, TOOL};

const DESCRIPTION: &str = "Ask the person to let a WASM skill call the platform tools it \
declares in [[permissions]]: what to do when a skill \"has not been granted tool access\", its \
tools grant is stale, or a feed or widget waits for that grant. It puts an Allow card in this \
conversation and in their Needs you list, saying in plain words what each declared tool does, \
whether the skill only reads, and who can use it; they allow it with one click (an admin can \
allow it for everyone). Never ask them to type a command for it. Answers whether it was asked \
or the skill may already use its tools. Nothing resumes when they answer: a feed waiting for \
the grant is fetched again at once, so check back afterwards.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    skill: String,
}

/// `wasm_skill.ask_grant` for one agent.
pub struct AskGrantTool {
    agent: String,
}

/// Registers `wasm_skill.ask_grant` for `service`, on every hub.
pub fn register(service: &crate::serve::AgentService) {
    if !service.tools.has(TOOL) {
        service.tools.register(Arc::new(AskGrantTool {
            agent: service.agent_id.as_str().to_string(),
        }));
    }
}

impl AskGrantTool {
    async fn ask(&self, given: Value) -> Result<Value, String> {
        let Input { skill } = serde_json::from_value(given)
            .map_err(|e| format!("Those arguments don't fit: {e}."))?;
        let person = crate::desk_jobs::current_person()
            .ok_or("Only a turn run for a person can ask them to allow a skill's tools.")?;
        let service = crate::boss_links::tools::hub()
            .and_then(|hub| hub.registry.get(&self.agent))
            .ok_or("This agent isn't served here any more.")?;
        let desk = workforce_agent::runner::current_desk();
        match grant::raise(&service, &person, &skill, Asking::Turn(desk.as_ref())).await {
            Ok(Raised::Held) => Ok(json!({
                "asked": false,
                "said": format!("{skill} may already use its tools for them: nothing to ask."),
            })),
            Ok(Raised::Asked(request_id)) => Ok(json!({
                "asked": true,
                "request_id": request_id,
                "said": format!(
                    "Asked them on an Allow card, in this conversation and in Needs you: when \
                     they allow it, {skill} may use its tools and its feeds are fetched again. \
                     Tell them in a sentence what it's for; never ask them to type a command."
                ),
            })),
            Err(refusal) => Err(refusal.to_string()),
        }
    }
}

#[async_trait]
impl Tool for AskGrantTool {
    fn name(&self) -> &str {
        TOOL
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "skill": {
                    "type": "string",
                    "description": "The installed WASM skill's name, like \"pr-board\""
                }
            },
            "required": ["skill"]
        })
    }

    /// A grant ask's card, from the ask the hub keeps; an agent's own call
    /// is described from its schema.
    fn approval_view(&self, input: &Value) -> Option<ApprovalView> {
        serde_json::from_value::<Ask>(input.clone())
            .ok()
            .map(|ask| ask.view())
    }

    fn reach(&self, _input: &Value) -> Option<Reach> {
        Some(Reach::Stays)
    }

    fn effect(&self, _input: &Value) -> workforce_core::computer::Effect {
        workforce_core::computer::Effect::None
    }

    async fn execute(&self, given: Value) -> eyre::Result<ToolResult> {
        let started = Instant::now();
        let done = self.ask(given).await;
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(match done {
            Ok(output) => ToolResult::success(output, ms),
            Err(said) => ToolResult::failure(said, ms),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_ask_is_shown_as_its_card_and_a_call_by_its_schema() {
        let tool = AskGrantTool {
            agent: "desk".into(),
        };
        assert_eq!(tool.approval_view(&json!({ "skill": "pr-board" })), None);
        let ask = Ask {
            skill: "pr-board".into(),
            contract: "c1".into(),
            description: String::new(),
            tools: vec![],
            hosts: vec![],
            reach: "yours".into(),
        };
        assert_eq!(
            tool.approval_view(&serde_json::to_value(&ask).unwrap()),
            Some(ask.view())
        );
    }

    #[tokio::test]
    async fn only_a_skill_name_is_taken() {
        let tool = AskGrantTool {
            agent: "desk".into(),
        };
        let refused = tool
            .execute(json!({ "skill": "pr-board", "contract": "forged" }))
            .await
            .unwrap();
        assert!(!refused.success);
        assert!(refused.error.unwrap().contains("don't fit"));
    }
}
