//! `crew.rich_output`: the rich blocks' whole syntax, read when the boss is
//! about to write one, so its every turn carries only their names.

use serde_json::{json, Value};

use crate::serve::AgentService;

pub const NAME: &str = crate::turn_loop::held::RICH_GUIDE;

pub const DESCRIPTION: &str = "The exact syntax, rules and examples of the rich blocks this chat draws (tables, charts, forms and the others your prompt's Rich output names). Read it before you write one: a block that breaks them shows as raw JSON.";

pub fn schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

/// What the conversation the call is made in is taught of its rich blocks.
pub(super) fn guide(service: &AgentService) -> Value {
    let taught = workforce_agent::runner::CURRENT_SESSION_ID
        .try_with(String::clone)
        .ok()
        .and_then(|sid| service.sessions.get(&sid).ok().flatten())
        .and_then(|session| crate::turn_loop::rich_taught(service, &session).system_block());
    match taught {
        Some(block) => json!({ "rich_output": block.trim_start() }),
        None => {
            json!({ "rich_output": "This chat draws no rich blocks: answer in plain markdown." })
        }
    }
}
