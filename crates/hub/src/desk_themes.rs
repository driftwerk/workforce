//! `theme.*`: an agent makes the person a Desk theme when they ask for one.
//!
//! Themes are Desk's, on the person's computer: their files are in Desk's
//! themes folder, and Desk works every colour out from a few (its
//! `derive`), then checks how they read. So the hub does none of that
//! itself. It carries each call to the person's Desk and hands the agent
//! Desk's answer ([`crate::desk_jobs`], at `/api/me/desk-theme-jobs`).
//!
//! - `theme.current` reads the theme the person has on, every colour of
//!   it, and the themes they have.
//! - `theme.propose` and `theme.revise` save a proposal beside the person's
//!   themes. Nothing is applied: the person keeps it, discards it, or asks
//!   for changes, on its card in the conversation or in Settings.
//!
//! **Who may do what.** A call is the person's of the turn
//! (`CURRENT_USER_ID`), and a proposal is made in their conversation only.
//! Only that person's Desk is handed it or may answer it. The hub reads
//! nothing of what is asked beyond its size: Desk checks every colour and
//! name, and writes only theme proposals, only in its themes folder. A turn
//! run as the person unattended (a schedule, a workflow) may propose too:
//! nothing is applied, so the person still decides.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use serde_json::{json, Value};
use workforce_agent::tools::{Tool, ToolResult};

use crate::desk_jobs::{current_person, current_session, Errand, Jobs};
use crate::gateway::GatewayState;

/// The tools, the one that changes nothing first.
pub const NAMES: [&str; 3] = ["theme.current", "theme.propose", "theme.revise"];

pub static ERRAND: Errand = Errand {
    path: "/api/me/desk-theme-jobs",
    what: "theme",
    no_person: "Themes are made for a person, in their conversation with you.",
    taken: "Desk took this but didn't answer in time; it may have saved it. Call theme.current to \
            see the person's proposals before trying again.",
};

static JOBS: OnceLock<Arc<Jobs>> = OnceLock::new();

/// The hub's one queue of theme calls.
pub fn jobs() -> Arc<Jobs> {
    Arc::clone(JOBS.get_or_init(|| Arc::new(Jobs::new(&ERRAND))))
}

/// The routes the person's Desk takes and answers theme calls on.
pub fn router(state: Arc<GatewayState>) -> Router {
    crate::desk_jobs::router(state, jobs())
}

/// One of the `theme.*` tools, for one agent.
pub struct ThemeTool {
    name: &'static str,
    agent: String,
}

impl ThemeTool {
    pub fn all(agent: &str) -> Vec<Self> {
        NAMES
            .into_iter()
            .map(|name| Self {
                name,
                agent: agent.to_string(),
            })
            .collect()
    }

    fn kind(&self) -> &'static str {
        match self.name {
            "theme.current" => "current",
            "theme.propose" => "propose",
            _ => "revise",
        }
    }
}

/// Registers `theme.*` for `service`, on every hub: a hub agent makes the
/// person's theme as a local one does.
pub fn register(service: &crate::serve::AgentService) {
    for tool in ThemeTool::all(service.agent_id.as_str()) {
        if !service.tools.has(tool.name) {
            service.tools.register(Arc::new(tool));
        }
    }
}

const PROPOSE: &str =
    "Make the person a Desk theme, when they ask for one. Give its name, whether \
it is dark or light, and its base colours: the background, the signal (the accent: buttons, the \
cursor, what is chosen) and, if you like, the text. Desk works out every other colour from them, \
the terminal's 16 colours, cursor and selection included, then checks every pair it draws one on \
the other and moves any that read too faintly, and says which it moved. Set any other colour \
yourself under `colors` (theme.current lists them all, by name). If the person shared an image (a \
screenshot, a brand palette, a photo), pick the colours from it. It is saved as a proposal: \
nothing changes until the person keeps it, on the card Desk shows them in this conversation. \
Optionally set `density` and `corners`, else the person's own are kept, and `reason`: what they \
asked for, in their words, shown on the card. Tell them in a sentence what you made, and what Desk \
moved, if anything.";

const REVISE: &str = "Change a theme proposal, or one of the person's own themes, from what they \
said about it: give its id (from theme.propose, or theme.current's list) and only what changes. A \
colour under `colors` set to null goes back to what Desk works out. Desk checks how it reads \
again. Revising a proposal replaces it; revising one of their themes saves the change as a \
proposal beside it, and their theme is never changed until they keep it. Desk's built-in themes \
can't be revised (that fails): propose a new one from their colours (theme.current) instead.";

const CURRENT: &str = "The theme the person has on in Desk: its id, name, whether it is dark, its \
base colours, every colour Desk draws with by name (the terminal's included), and the themes and \
proposals they have. It takes nothing. Start a theme from it, or change one, by name.";

fn hex(what: &str) -> Value {
    json!({ "type": "string", "pattern": "^#[0-9A-Fa-f]{6}$", "description": what })
}

const BACKGROUND: &str = "The background, like \"#13201A\"";
const SIGNAL: &str = "The accent: buttons, the cursor, what is chosen";
const TEXT: &str = "The text; left out, Desk picks one that reads on the background";

fn colors(nullable: bool) -> Value {
    json!({
        "type": "object",
        "description": if nullable {
            "Colours to set by Desk's names (theme.current lists them), like \"#1E2A35\"; the shadows and rings may carry alpha, \"#00000059\". null: back to what Desk works out."
        } else {
            "Colours to set by Desk's names (theme.current lists them), like \"#1E2A35\"; the shadows and rings may carry alpha, \"#00000059\". Leave out what Desk should work out."
        },
        "additionalProperties": if nullable { json!({ "type": ["string", "null"] }) } else { json!({ "type": "string" }) }
    })
}

#[async_trait]
impl Tool for ThemeTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        match self.name {
            "theme.current" => CURRENT,
            "theme.propose" => PROPOSE,
            _ => REVISE,
        }
    }

    fn input_schema(&self) -> Value {
        let shape = json!({
            "density": { "type": "string", "enum": ["compact", "cozy"] },
            "corners": { "type": "string", "enum": ["sharp", "soft", "round"] },
        });
        let reason = json!({ "type": "string", "description": "What the person asked for, in their words, for the card" });
        match self.name {
            "theme.current" => json!({ "type": "object", "properties": {} }),
            "theme.propose" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "maxLength": 48 },
                    "dark": { "type": "boolean", "description": "true for a dark theme, false for a light one" },
                    "background": hex(BACKGROUND),
                    "signal": hex(SIGNAL),
                    "text": hex(TEXT),
                    "colors": colors(false),
                    "density": shape["density"],
                    "corners": shape["corners"],
                    "reason": reason,
                },
                "required": ["name", "dark", "background", "signal"]
            }),
            _ => json!({
                "type": "object",
                "properties": {
                    "theme": { "type": "string", "description": "The proposal's or theme's id" },
                    "name": { "type": "string", "maxLength": 48 },
                    "dark": { "type": "boolean" },
                    "background": hex(BACKGROUND),
                    "signal": hex(SIGNAL),
                    "text": { "type": ["string", "null"], "description": "The text colour, or null for one Desk picks" },
                    "colors": colors(true),
                    "density": shape["density"],
                    "corners": shape["corners"],
                    "reason": reason,
                },
                "required": ["theme"]
            }),
        }
    }

    /// Nothing on this computer changes: Desk saves a proposal, and only
    /// the person keeps one.
    fn effect(&self, _input: &Value) -> workforce_core::computer::Effect {
        workforce_core::computer::Effect::None
    }

    fn soft_deadline(&self) -> Option<Duration> {
        Some(crate::desk_jobs::SOFT_DEADLINE)
    }

    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        // A turn that is no person's is refused by `call`, as such.
        let outside_conversation = self.name != "theme.current" && current_session().is_none();
        if outside_conversation && current_person().is_some() {
            return Ok(ToolResult::failure(
                "A theme is proposed in the person's conversation with you, where its card shows.",
                0,
            ));
        }
        Ok(jobs().call(&self.agent, self.kind(), input).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> ThemeTool {
        ThemeTool::all("atlas")
            .into_iter()
            .find(|t| t.name == name)
            .unwrap()
    }

    #[tokio::test]
    async fn a_call_outside_a_persons_turn_is_refused() {
        let r = tool("theme.propose")
            .execute(json!({ "name": "Moss" }))
            .await
            .unwrap();
        assert_eq!(r.error.as_deref(), Some(ERRAND.no_person));
    }

    #[tokio::test]
    async fn a_turn_of_someone_without_an_identity_is_refused_at_once() {
        use workforce_agent::runner::{CURRENT_SESSION_ID, CURRENT_USER_ID};
        let r = CURRENT_USER_ID
            .scope(
                "slack-U123".into(),
                CURRENT_SESSION_ID.scope("s1".into(), tool("theme.current").execute(json!({}))),
            )
            .await
            .unwrap();
        assert_eq!(r.error.as_deref(), Some(ERRAND.no_person));
        assert!(jobs().take("slack-U123").is_empty());
    }

    #[tokio::test]
    async fn a_proposal_outside_a_conversation_is_refused() {
        use workforce_agent::runner::CURRENT_USER_ID;
        let r = CURRENT_USER_ID
            .scope(
                "6f1c2a3b-4d5e-4f60-8a1b-2c3d4e5f6a7b".into(),
                tool("theme.propose").execute(json!({ "name": "Moss" })),
            )
            .await
            .unwrap();
        assert!(!r.success);
        assert!(jobs()
            .take("6f1c2a3b-4d5e-4f60-8a1b-2c3d4e5f6a7b")
            .is_empty());
    }

    #[test]
    fn the_tools_change_nothing_on_this_computer() {
        for t in ThemeTool::all("atlas") {
            assert_eq!(t.effect(&json!({})), workforce_core::computer::Effect::None);
        }
    }
}
