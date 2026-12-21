//! FreeAgent agent-callable tools.
//!
//! Every tool accepts an optional `workspace` selecting which connected
//! FreeAgent business to target (the caller's default when omitted, never
//! one they have none of). Read tools default to `allow`; mutating tools to
//! `require_approval` so the agent proposes and a human confirms before
//! anything touches the ledger, and `freeagent.api` holds every call but a
//! `GET` itself. All response bodies are routed through
//! `wrap_external_content` to neutralise prompt injection in
//! attacker-influenceable fields (contact names, invoice references, notes).

mod accounting;
mod api;
mod banking;
mod files;
mod purchases;
mod sales;
mod spec;
mod work;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use serde_json::{json, Value};
use tracing::warn;

use workforce_agent::tools::{Requirement, Tool, ToolResult};

use super::client::FreeAgentContext;
use crate::adapters::utils::LIVE_INSTANCE_DESCRIPTION;
use spec::{Access, ToolSpec};

#[derive(Clone)]
struct Ctx {
    context: Arc<FreeAgentContext>,
}

fn workspace_prop() -> Value {
    json!({ "type": "string", "description": LIVE_INSTANCE_DESCRIPTION })
}

/// Insert the `workspace` property into a schema's `properties` block.
fn with_workspace(mut schema: Value) -> Value {
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        props.insert("workspace".to_string(), workspace_prop());
    }
    schema
}

struct FreeAgentTool {
    ctx: Ctx,
    spec: ToolSpec,
}

impl FreeAgentTool {
    fn held(&self, input: &Value) -> bool {
        self.spec.access == Access::ByMethod && !self.spec.access.reads(input)
    }
}

#[async_trait]
impl Tool for FreeAgentTool {
    fn name(&self) -> &str {
        self.spec.name
    }

    fn description(&self) -> &str {
        self.spec.description
    }

    fn input_schema(&self) -> Value {
        with_workspace(self.spec.schema.clone())
    }

    fn reach(&self, input: &Value) -> Option<workforce_agent::tools::Reach> {
        self.spec
            .access
            .reads(input)
            .then_some(workforce_agent::tools::Reach::Reads)
    }

    fn approval_requirement_for(&self, input: &Value) -> Option<String> {
        self.held(input).then(|| {
            format!(
                "{} {} changes the books in FreeAgent, so a person approves it first",
                self.spec.name,
                input["method"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_uppercase()
            )
        })
    }

    fn approval_requirement_kind(&self, input: &Value) -> Requirement {
        match self.held(input) {
            true => Requirement::Chosen,
            false => Requirement::Default,
        }
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let result = match self.ctx.context.client(input["workspace"].as_str()) {
            Ok(client) => (self.spec.handler)(client, input).await,
            Err(e) => Err(e),
        };
        let elapsed = start.elapsed().as_millis() as u64;
        Ok(match result {
            Ok(output) => ToolResult::success(output, elapsed),
            Err(e) => {
                warn!(tool = self.spec.name, error = %e, "FreeAgent tool failed");
                ToolResult::from_report(&e, elapsed)
            }
        })
    }
}

/// The full FreeAgent tool surface — the single source of truth for names,
/// schemas, policies, and behaviour.
fn specs() -> Vec<ToolSpec> {
    [
        accounting::specs(),
        sales::specs(),
        banking::specs(),
        purchases::specs(),
        work::specs(),
        vec![api::spec()],
    ]
    .into_iter()
    .flatten()
    .collect()
}

pub(super) fn build_tools(context: Arc<FreeAgentContext>) -> Vec<Arc<dyn Tool>> {
    let ctx = Ctx { context };
    specs()
        .into_iter()
        .map(|spec| {
            Arc::new(FreeAgentTool {
                ctx: ctx.clone(),
                spec,
            }) as Arc<dyn Tool>
        })
        .collect()
}

pub(super) fn tool_names() -> Vec<&'static str> {
    specs().into_iter().map(|s| s.name).collect()
}

pub(super) fn skill_tools_and_policies() -> (
    Vec<crate::definition::SkillTool>,
    Vec<crate::definition::SkillPolicy>,
) {
    use crate::definition::{SkillPolicy, SkillTool};
    specs()
        .into_iter()
        .map(|spec| {
            let tool = SkillTool {
                name: spec.name.to_string(),
                description: spec.description.to_string(),
                input_schema: with_workspace(spec.schema.clone()),
            };
            let policy = SkillPolicy {
                tool: spec.name.to_string(),
                action: spec.access.policy_action().to_string(),
            };
            (tool, policy)
        })
        .unzip()
}
