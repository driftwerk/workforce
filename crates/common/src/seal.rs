//! What sealed memory is sealed to (DW-965). A scope names what makes
//! something sensitive: one of the person's private connectors (their bank:
//! [`PERSONAL`]), or [`PRIVATE`], what they asked be kept between them and
//! the agent and what the agent judged sensitive (health, HR, legal, their
//! relationships). A seal is a set of scopes, read only where every one of
//! them may be read.

use std::borrow::Cow;
use std::collections::BTreeSet;

use serde_json::{json, Value};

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

/// What stands for text read from something private (a private connector,
/// a sealed memory) wherever it would otherwise be kept or shown plain.
pub const PRIVATE_TEXT: &str = "[private: read from the person's bank or sealed memory]";

/// `text` as a sink outside the private conversation keeps it:
/// [`PRIVATE_TEXT`] when it came from a run or session that `read`
/// something private, else with its bank and financial identifiers masked.
pub fn shown_for(read: bool, text: &str) -> Cow<'_, str> {
    match read {
        true => Cow::Borrowed(PRIVATE_TEXT),
        false => crate::financial::mask(text),
    }
}

/// The scopes a tool's answer brought in: its private connector's, or
/// those it says it read (a sealed recall, a private conversation read back).
fn answer_scopes(tool: &str, output: &Value) -> Option<Scopes> {
    match scope_of_tool(tool) {
        Some(scope) => Some(Scopes::from([scope.to_string()])),
        None => {
            (output.get(crate::session::PERSONAL_READ_KEY) == Some(&Value::Bool(true))).then(|| {
                output
                    .get(SEALED_SCOPES_KEY)
                    .and_then(scopes_in)
                    .filter(|scopes| !scopes.is_empty())
                    .unwrap_or_else(personal_scopes)
            })
        }
    }
}

/// Whether `tool`'s answer `output` brought something private in.
pub fn answer_read(tool: &str, output: &Value) -> bool {
    answer_scopes(tool, output).is_some()
}

/// What stands for an answer that brought `scopes` in, once it is kept: it
/// still says what it read, so a reader is marked as one.
fn sealed_answer(scopes: &Scopes) -> Value {
    json!({
        "sealed": scopes,
        "note": PRIVATE_TEXT,
        crate::session::PERSONAL_READ_KEY: true,
        SEALED_SCOPES_KEY: scopes,
    })
}

/// `tool`'s answer `output` as it is kept: one that brought something
/// private in replaced whole, anything else with its identifiers masked.
pub fn kept_output(tool: &str, output: &Value) -> Value {
    match answer_scopes(tool, output) {
        Some(scopes) => sealed_answer(&scopes),
        None => {
            let mut kept = output.clone();
            crate::financial::mask_json(&mut kept);
            kept
        }
    }
}

/// `tool`'s error as it is kept: a private connector's replaced whole,
/// anything else with its identifiers masked.
pub fn kept_error(tool: &str, error: &str) -> String {
    match scope_of_tool(tool) {
        Some(_) => PRIVATE_TEXT.to_string(),
        None => crate::financial::masked_text(error),
    }
}

/// Replaces an answer that brought something private in, and a private
/// connector's error, in a kept tool call's data (`name`, `output`,
/// `error`), in place; whether it changed.
pub fn keep_tool_data(data: &mut Value) -> bool {
    let tool = data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let Some(scopes) = answer_scopes(&tool, data.get("output").unwrap_or(&Value::Null)) else {
        return false;
    };
    let answer = sealed_answer(&scopes);
    let output_changed = data.get("output") != Some(&answer);
    if output_changed {
        data["output"] = answer;
    }
    let error_changed = scope_of_tool(&tool).is_some()
        && data
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e != PRIVATE_TEXT);
    if error_changed {
        data["error"] = json!(PRIVATE_TEXT);
    }
    let stash_dropped = data
        .as_object_mut()
        .is_some_and(|d| d.remove("output_full").is_some());
    output_changed || error_changed || stash_dropped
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

    #[test]
    fn a_private_connector_s_answer_is_kept_as_never_read() {
        let answer = json!({ "balance": 1234.56, "account": "acc_1" });
        assert_eq!(
            kept_output("bank.balances", &answer),
            json!({
                "sealed": ["bank"],
                "note": PRIVATE_TEXT,
                "personal_read": true,
                "sealed_scopes": ["bank"],
            })
        );
        let recalled = json!({ "sealed": [{ "content": "rent is due" }], "personal_read": true, "sealed_scopes": ["private"] });
        assert_eq!(
            kept_output("memory", &recalled)["sealed"],
            json!(["private"])
        );
        assert_eq!(
            kept_error("bank.balances", "upstream said 1234"),
            PRIVATE_TEXT
        );
        let other = json!({ "iban": "GB82WEST12345698765432", "total": 10 });
        assert_eq!(
            kept_output("freeagent.bank_accounts", &other),
            json!({ "iban": "•••• 5432", "total": 10 })
        );
    }

    #[test]
    fn kept_tool_data_is_replaced_once() {
        let mut data = json!({ "name": "bank.transactions", "output": [1, 2], "error": "no" });
        assert!(keep_tool_data(&mut data));
        assert_eq!(data["output"]["sealed"], json!(["bank"]));
        assert_eq!(data["error"], PRIVATE_TEXT);
        assert!(!keep_tool_data(&mut data));
        let mut other = json!({ "name": "linear.issue_get", "output": 1 });
        assert!(!keep_tool_data(&mut other));
    }

    #[test]
    fn shown_text_is_private_after_a_read_and_masked_otherwise() {
        assert_eq!(shown_for(true, "balance £12"), PRIVATE_TEXT);
        assert_eq!(
            shown_for(false, "card 4111 1111 1111 1111"),
            "card •••• 1111"
        );
    }
}
