//! `crew.agent_asks_in`: the person says where an agent's asks from its
//! jobs and monitors should open ("ask me about Kat's jobs in her own
//! chat") and the boss changes that agent's `[sentinel] asks_in`, then says
//! what it changed. It is the person's setting, so it is saved as theirs,
//! through the switch's own path ([`crate::sentinel_switch::flip`]), and
//! only on their word.
//!
//! - **Their word only.** It changes it only in a turn answering the
//!   person's own message in the boss's DM ([`CrewHub::persons_turn`]).
//! - **Its own scope only.** An agent the boss oversees, or the boss
//!   itself ([`CrewHub::boss_may_change`]).

use serde_json::{json, Value};
use workforce_common::sentinel_asks::AsksIn;

use super::tools::Bound;
use super::CrewHub;
use crate::sentinel_switch::{flip, said_in, By, Change};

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

impl CrewHub {
    /// `crew.agent_asks_in` for the boss `b`: where the asks of an agent of
    /// its scope open, or changed as `input` says, in a turn answering the
    /// person's own message alone.
    pub(super) async fn asks_in_tool(&self, b: &Bound, input: &Value) -> Result<Value, String> {
        let agent = input["agent"]
            .as_str()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .ok_or("Say which agent: its id.")?;
        let change = asks_in_of(input)?;
        self.boss_may_change(b.service.agent_id.as_str(), agent)?;
        let service = self
            .state
            .registry
            .get(agent)
            .ok_or_else(|| self.not_ours(&b.oversight.scope))?;
        let store = self.state.def_store.as_deref();
        let Some(asks_in) = change else {
            let now = crate::sentinel_asks::sentinel_in(&service, store).await;
            return Ok(json!(said_in(now.asks_in)));
        };
        let theirs = workforce_agent::runner::CURRENT_SESSION_ID
            .try_with(Clone::clone)
            .ok()
            .is_some_and(|sid| self.persons_turn(b, &sid));
        if !theirs {
            return Err("Only the person changes where an agent's asks open, in their own message to you: suggest it to them instead.".into());
        }
        let person = self
            .person(Some(&b.service))
            .ok_or("There is no person to change it for.")?;
        let by = By {
            person: Some(&person),
            admin: false,
            via: "boss",
        };
        let change = Change {
            asks: None,
            asks_in: Some(asks_in),
        };
        let now = flip(&service, store, change, by)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!(format!(
            "Changed. {} Tell the person in one line what you changed.",
            said_in(now.asks_in)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_with_nothing_given_and_changes_only_to_a_place_it_knows() {
        assert_eq!(asks_in_of(&json!({"agent": "kat"})), Ok(None));
        assert_eq!(
            asks_in_of(&json!({"agent": "kat", "asks_in": " agent "})),
            Ok(Some(AsksIn::Agent))
        );
        assert!(asks_in_of(&json!({"asks_in": "slack"})).is_err());
        assert!(asks_in_of(&json!({"asks_in": 1})).is_err());
        assert!(only_reads(&json!({"agent": "kat"})));
        assert!(!only_reads(&json!({"agent": "kat", "asks_in": "boss"})));
    }
}
