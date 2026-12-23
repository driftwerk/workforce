//! `crew.agent_asks_in`: the person says where an agent's asks from its
//! jobs and monitors should open ("ask me about Robin's jobs in her own
//! chat") and the boss changes that agent's `[sentinel] asks_in`, then says
//! what it changed. It is the person's setting, so it is saved as theirs,
//! through the switch's own path ([`crate::sentinel_switch::flip`]), and
//! only on their word.
//!
//! - **Their word only.** It changes it only in a turn answering the
//!   person's own message in the boss's DM ([`CrewHub::persons_turn`]).
//! - **Its own scope only.** An agent the boss oversees, or the boss
//!   itself ([`CrewHub::boss_may_change`]).
//!
//! A boss of a Desk elsewhere, and a boss conversation of a Desk group,
//! answer it the same way ([`answer`]), on the person's word in their own
//! conversation, for an agent the person may change.

use serde_json::{json, Value};
use workforce_common::sentinel_asks::AsksIn;
use workforce_orchestrator::workflow_store::WorkflowStore;

use super::tools::Bound;
use super::CrewHub;
use crate::sentinel_switch::{flip, said_in, By, Change};
use crate::serve::AgentService;

pub const NAME: &str = "crew.agent_asks_in";

pub const DESCRIPTION: &str = "Say where an agent's approval requests from its jobs, monitors and webhooks open, or change it when the person says so in their own message to you: asks_in boss (your chat with them, the default) or agent (that agent's own chat). agent is one of your agents' ids, or your own. With no asks_in it says where they open now. It changes it only in a turn answering their own message; then tell them in one line what you changed.";

pub fn schema() -> Value {
    json!({ "type": "object", "properties": {
        "agent": { "type": "string", "description": "The agent's id: one you oversee, or your own" },
        "asks_in": { "type": "string", "enum": ["boss", "agent"], "description": "Where its asks open; leave out to read it" }
    }, "required": ["agent"] })
}

/// Where `input` says the asks should open: none to read it.
fn asks_in_of(input: &Value) -> Result<Option<AsksIn>, String> {
    match &input["asks_in"] {
        Value::Null => Ok(None),
        said => said
            .as_str()
            .and_then(|s| AsksIn::parse(s.trim()))
            .map(Some)
            .ok_or_else(|| "asks_in must be boss or agent.".to_string()),
    }
}

/// Whether the call with `input` only reads where the asks open.
pub(crate) fn only_reads(input: &Value) -> bool {
    input["asks_in"].is_null()
}

/// The agent `input` names.
pub(crate) fn agent_of(input: &Value) -> Result<&str, String> {
    input["agent"]
        .as_str()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "Say which agent: its id.".to_string())
}

/// Where `service`'s agent's asks open, or changed as `input` says for
/// `person` when it is their own word this turn (`theirs`), saved as theirs
/// through the switch's own path: what a boss of any kind answers.
pub(crate) async fn answer(
    service: &AgentService,
    store: Option<&WorkflowStore>,
    input: &Value,
    person: Option<&str>,
    theirs: bool,
) -> Result<Value, String> {
    let Some(asks_in) = asks_in_of(input)? else {
        let now = crate::sentinel_asks::sentinel_in(service, store).await;
        return Ok(json!(said_in(now.asks_in)));
    };
    if !theirs {
        return Err("Only the person changes where an agent's asks open, in a message of their own. If they just asked, ask them to say it again; else suggest it to them.".into());
    }
    let person = person.ok_or("There is no person to change it for.")?;
    let by = By {
        person: Some(person),
        admin: false,
        via: "boss",
    };
    let change = Change {
        asks: None,
        asks_in: Some(asks_in),
    };
    let now = flip(service, store, change, by)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!(format!(
        "Changed. {} Tell the person in one line what you changed.",
        said_in(now.asks_in)
    )))
}

impl CrewHub {
    /// `crew.agent_asks_in` for the boss `b`: where the asks of an agent of
    /// its scope open, or changed as `input` says, in a turn answering the
    /// person's own message alone.
    pub(super) async fn asks_in_tool(&self, b: &Bound, input: &Value) -> Result<Value, String> {
        let theirs = workforce_agent::runner::CURRENT_SESSION_ID
            .try_with(Clone::clone)
            .ok()
            .is_some_and(|sid| self.persons_turn(b, &sid));
        let person = self.person(Some(&b.service));
        self.asks_in_as(
            b.service.agent_id.as_str(),
            input,
            person.as_deref(),
            theirs,
        )
        .await
    }

    /// Where the asks of an agent of `boss`'s scope open, or changed as
    /// `input` says for `person` on their own word this turn (`theirs`).
    pub(crate) async fn asks_in_as(
        &self,
        boss: &str,
        input: &Value,
        person: Option<&str>,
        theirs: bool,
    ) -> Result<Value, String> {
        let agent = agent_of(input)?;
        self.boss_may_change(boss, agent)?;
        let service = self
            .state
            .registry
            .get(agent)
            .ok_or_else(|| format!("There is no agent {agent} on this hub."))?;
        answer(
            &service,
            self.state.def_store.as_deref(),
            input,
            person,
            theirs,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_with_nothing_given_and_changes_only_to_a_place_it_knows() {
        assert_eq!(asks_in_of(&json!({"agent": "robin"})), Ok(None));
        assert_eq!(
            asks_in_of(&json!({"agent": "robin", "asks_in": " agent "})),
            Ok(Some(AsksIn::Agent))
        );
        assert!(asks_in_of(&json!({"asks_in": "slack"})).is_err());
        assert!(asks_in_of(&json!({"asks_in": 1})).is_err());
        assert!(only_reads(&json!({"agent": "robin"})));
        assert!(!only_reads(&json!({"agent": "robin", "asks_in": "boss"})));
    }
}
