//! `wasm_skill.ask_grant`: the agent asks the person, on an Allow card, to
//! let a WASM skill call the platform tools it declares
//! ([`super::grant`]). The agent names the skill and nothing else; the
//! person's Allow is the grant.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_wasm_runtime::host::ASK_GRANT_TOOL;

use super::grant::{self, Asking, Raised};
use crate::boss::deliver::CARD_SHOWN;

const DESCRIPTION: &str = "Ask the person to let a WASM skill call the platform tools it \
declares in [[permissions]]: what to do when a skill \"has not been granted tool access\", its \
tools grant is stale, or a feed or widget waits for that grant. It puts an Allow card in this \
conversation and in their Needs you list, saying in plain words what each declared tool does, \
whether the skill only reads, and who can use it; they allow it with one click (an admin can \
allow it for everyone). Never ask them to type a command for it. Answers whether it was asked, \
whether its card is in your chat with them (card_shown), or that the skill may already use its \
tools. Nothing resumes when they answer: a feed waiting for \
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
    if !service.tools.has(ASK_GRANT_TOOL) {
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
            Ok(Raised::Asked { shown, .. }) => Ok(asked(&skill, shown)),
            Err(refusal) => Err(refusal.to_string()),
        }
    }
}

/// What the agent is told of its grant ask for `skill`, its Allow card in
/// its chat with the person when `shown`.
fn asked(skill: &str, shown: bool) -> Value {
    json!({
        "asked": true,
        CARD_SHOWN: shown,
        "said": match shown {
            true => format!(
                "It is an Allow card in your chat with them now, and in their Needs you \
                 list: they answer it Allow or No, ticking first the accounts a skill that reads \
                 their bank may read. When they allow it, {skill} may use \
                 its tools and its feeds are fetched again. Tell them in a sentence \
                 what it's for; never ask them to type a command."
            ),
            false => format!(
                "It waits for their Allow on Desk, but no card of it is in your chat \
                 with them, so never point them to one: tell them in words what \
                 {skill} is for and that it waits for their OK; never ask them to type \
                 a command."
            ),
        },
    })
}

#[async_trait]
impl Tool for AskGrantTool {
    fn name(&self) -> &str {
        ASK_GRANT_TOOL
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
    fn an_agents_held_call_of_it_is_never_taken_for_a_grant_ask() {
        let ask = grant::Ask {
            skill: "pr-board".into(),
            contract: "c1".into(),
            build: None,
            description: "Only reads your calendar".into(),
            tools: vec![],
            hosts: vec![],
            reach: "yours".into(),
        };
        let mut held = crate::approvals::store::pending_fixture("r1");
        held.tool_name = ASK_GRANT_TOOL.into();
        held.tool_input = serde_json::to_value(&ask).unwrap();
        assert_ne!(ASK_GRANT_TOOL, grant::TOOL);
        assert_eq!(grant::Ask::of_row(&held), None);
        assert!(crate::approvals::resumes(&held));
    }

    /// The agent points the person to the Allow card only when it is in
    /// its chat with them, naming its buttons, as every card's tool says.
    #[test]
    fn a_grant_ask_says_its_card_is_shown_only_when_it_is_in_the_chat() {
        let shown = asked("pr-board", true);
        assert_eq!(shown[CARD_SHOWN], true, "{shown}");
        assert!(
            shown["said"].as_str().unwrap().contains("Allow or No"),
            "{shown}"
        );
        let unshown = asked("pr-board", false);
        assert_eq!(unshown[CARD_SHOWN], false, "{unshown}");
        assert!(
            unshown["said"]
                .as_str()
                .unwrap()
                .contains("never point them to one"),
            "{unshown}"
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
