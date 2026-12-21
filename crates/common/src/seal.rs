//! What sealed memory is sealed to (DW-965). A scope names what makes
//! something sensitive: one of the person's private connectors (their bank:
//! [`PERSONAL`]), or [`PRIVATE`], what they asked be kept between them and
//! the agent and what the agent judged sensitive (health, HR, legal, their
//! relationships). A seal is a set of scopes, read only where every one of
//! them may be read.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::connector_binding::{connector_of, PERSONAL};

/// The scope of what the person asked be kept private, or the agent judged
/// sensitive.
pub const PRIVATE: &str = "private";

/// Where a session, or a tool's answer, says which scopes it read: beside
/// [`crate::session::PERSONAL_READ_KEY`].
pub const SEALED_SCOPES_KEY: &str = "sealed_scopes";

/// A set of scopes.
pub type Scopes = BTreeSet<String>;

/// The scope `tool` reads, when it is a private connector's.
pub fn scope_of_tool(tool: &str) -> Option<&'static str> {
    connector_of(tool).filter(|c| PERSONAL.contains(c))
}

/// Whether `name` is a scope.
pub fn is_scope(name: &str) -> bool {
    name == PRIVATE || PERSONAL.contains(&name)
}

/// Every private connector's scope: what a read with no scopes said read,
/// as only those connectors marked a read before scopes were kept.
pub fn personal_scopes() -> Scopes {
    PERSONAL.iter().map(|c| c.to_string()).collect()
}

/// The scopes `value` lists, when it is a list of them; names that are no
/// scope are dropped.
pub fn scopes_in(value: &Value) -> Option<Scopes> {
    value.as_array().map(|names| {
        names
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| is_scope(name))
            .map(str::to_string)
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_private_connectors_tools_have_a_scope() {
        assert_eq!(scope_of_tool("bank.transactions"), Some("bank"));
        assert_eq!(scope_of_tool("linear.issue_get"), None);
        assert_eq!(scope_of_tool("bank"), None);
        assert!(is_scope("bank") && is_scope(PRIVATE) && !is_scope("linear"));
    }

    #[test]
    fn a_list_keeps_only_scopes() {
        let listed = scopes_in(&serde_json::json!(["bank", "linear", 3, "private"]));
        assert_eq!(
            listed,
            Some(Scopes::from(["bank".to_string(), PRIVATE.to_string()]))
        );
        assert_eq!(scopes_in(&serde_json::json!(true)), None);
    }
}
