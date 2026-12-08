//! What a coding session driven by a tool does, read from its CLI's stream
//! as [`SessionEvent`]s: one line per action, in the same words whichever
//! CLI ran it, and its plan where it keeps one. A Desk turn's card shows them.

use serde_json::Value;
use workforce_agent::runner::SessionEvent;
use workforce_common::channels::desk::PlanState;

/// A Claude Code `tool_use` block as the session's action, or its plan when
/// it is the session's to-do list.
pub(crate) fn claude_tool_use(block: &Value) -> Option<SessionEvent> {
    let name = text(block, "name");
    let input = &block["input"];
    if name == "TodoWrite" {
        return Some(SessionEvent::Planned(
            input["todos"]
                .as_array()?
                .iter()
                .map(|todo| {
                    let state = match text(todo, "status") {
                        "completed" => PlanState::Done,
                        "in_progress" => PlanState::Active,
                        _ => PlanState::Todo,
                    };
                    (text(todo, "content").to_string(), state)
                })
                .collect(),
        ));
    }
    let path = || shortened(text(input, "file_path"));
    let action = match name {
        "Edit" => edited(
            &path(),
            lines(text(input, "new_string")),
            lines(text(input, "old_string")),
        ),
        "MultiEdit" => {
            let edits = input["edits"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            edited(
                &path(),
                edits.iter().map(|e| lines(text(e, "new_string"))).sum(),
                edits.iter().map(|e| lines(text(e, "old_string"))).sum(),
            )
        }
        "Write" => format!("Wrote {} (+{})", path(), lines(text(input, "content"))),
        "Read" | "NotebookEdit" => format!("Read {}", path()),
        "Bash" => ran(text(input, "command")),
        "Glob" | "Grep" => format!("Searched for {}", text(input, "pattern")),
        "WebFetch" => format!("Fetched {}", text(input, "url")),
        "WebSearch" => format!("Searched the web for {}", text(input, "query")),
        "Task" | "Agent" => format!("Asked a helper: {}", text(input, "description")),
        other => format!("Used {}", crate::slack_manager::friendly_tool_name(other)),
    };
    Some(SessionEvent::Began {
        id: text(block, "id").to_string(),
        action,
    })
}

/// A Claude Code `tool_result` block as the end of the action it answers.
pub(crate) fn claude_tool_result(block: &Value) -> Option<SessionEvent> {
    (text(block, "type") == "tool_result").then(|| SessionEvent::Ended {
        id: text(block, "tool_use_id").to_string(),
        ok: !block["is_error"].as_bool().unwrap_or(false),
    })
}

/// A Codex item starting, as the session's action or its plan.
pub(crate) fn codex_started(item: &Value) -> Option<SessionEvent> {
    let action = match text(item, "type") {
        "command_execution" => ran(text(item, "command")),
        "file_change" => format!("Edited {}", changed_paths(item)),
        "mcp_tool_call" => format!("Used {}.{}", text(item, "server"), text(item, "tool")),
        "web_search" => format!("Searched the web for {}", text(item, "query")),
        "todo_list" => return codex_plan(item),
        _ => return None,
    };
    Some(SessionEvent::Began {
        id: text(item, "id").to_string(),
        action,
    })
}

/// A Codex item ending: the end of its action, or its plan as it now stands.
pub(crate) fn codex_completed(item: &Value) -> Option<SessionEvent> {
    let ok = match text(item, "type") {
        "command_execution" => item["exit_code"]
            .as_i64()
            .map_or(text(item, "status") == "completed", |code| code == 0),
        "file_change" | "mcp_tool_call" | "web_search" => text(item, "status") != "failed",
        "todo_list" => return codex_plan(item),
        _ => return None,
    };
    Some(SessionEvent::Ended {
        id: text(item, "id").to_string(),
        ok,
    })
}

/// A Codex to-do list as the session's plan: its first item not done is
/// the one under way.
pub(crate) fn codex_plan(item: &Value) -> Option<SessionEvent> {
    let items = item["items"].as_array()?;
    let active = items
        .iter()
        .position(|i| !i["completed"].as_bool().unwrap_or(false));
    Some(SessionEvent::Planned(
        items
            .iter()
            .enumerate()
            .map(|(at, i)| {
                let state = if i["completed"].as_bool().unwrap_or(false) {
                    PlanState::Done
                } else if Some(at) == active {
                    PlanState::Active
                } else {
                    PlanState::Todo
                };
                (text(i, "text").to_string(), state)
            })
            .collect(),
    ))
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn ran(command: &str) -> String {
    format!("Ran {command}")
}

fn edited(path: &str, added: usize, removed: usize) -> String {
    format!("Edited {path} (+{added} −{removed})")
}

fn lines(text: &str) -> usize {
    text.lines().count()
}

fn changed_paths(item: &Value) -> String {
    item["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| shortened(text(c, "path")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The last three parts of `path`: where a file is in its project, without
/// the sandbox it was checked out into.
fn shortened(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    match parts.len() {
        0..=3 => path.to_string(),
        n => parts[n - 3..].join("/"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn began(event: Option<SessionEvent>) -> String {
        match event {
            Some(SessionEvent::Began { action, .. }) => action,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn claude_actions_read_as_one_line_each() {
        let edit = json!({"type": "tool_use", "id": "t1", "name": "Edit", "input": {
            "file_path": "/tmp/sandbox-9/repo/src/TowerBridge.tsx",
            "old_string": "a\nb\nc", "new_string": "a\nb\nc\nd",
        }});
        assert_eq!(
            claude_tool_use(&edit),
            Some(SessionEvent::Began {
                id: "t1".into(),
                action: "Edited repo/src/TowerBridge.tsx (+4 −3)".into(),
            })
        );
        let multi = json!({"name": "MultiEdit", "input": {"file_path": "a.rs", "edits": [
            {"old_string": "x", "new_string": "y\nz"}, {"old_string": "p\nq", "new_string": ""},
        ]}});
        assert_eq!(began(claude_tool_use(&multi)), "Edited a.rs (+2 −3)");
        let bash = json!({"name": "Bash", "input": {"command": "npm test"}});
        assert_eq!(began(claude_tool_use(&bash)), "Ran npm test");
        let write = json!({"name": "Write", "input": {"file_path": "out.md", "content": "1\n2"}});
        assert_eq!(began(claude_tool_use(&write)), "Wrote out.md (+2)");
        let mcp = json!({"name": "mcp__workforce__linear.issue_get", "input": {}});
        assert_eq!(began(claude_tool_use(&mcp)), "Used issue_get");
    }

    #[test]
    fn a_claude_to_do_list_is_its_plan_and_a_result_ends_its_action() {
        let todos = json!({"name": "TodoWrite", "input": {"todos": [
            {"content": "Gather images", "status": "completed"},
            {"content": "Write the story", "status": "in_progress"},
            {"content": "Render", "status": "pending"},
        ]}});
        assert_eq!(
            claude_tool_use(&todos),
            Some(SessionEvent::Planned(vec![
                ("Gather images".into(), PlanState::Done),
                ("Write the story".into(), PlanState::Active),
                ("Render".into(), PlanState::Todo),
            ]))
        );
        let failed = json!({"type": "tool_result", "tool_use_id": "t1", "is_error": true});
        assert_eq!(
            claude_tool_result(&failed),
            Some(SessionEvent::Ended {
                id: "t1".into(),
                ok: false
            })
        );
        assert_eq!(
            claude_tool_result(&json!({"type": "text", "text": "hi"})),
            None
        );
    }

    #[test]
    fn codex_items_read_as_actions_their_ends_and_its_plan() {
        let shell = json!({"id": "c", "type": "command_execution", "command": "cargo test"});
        assert_eq!(
            codex_started(&shell),
            Some(SessionEvent::Began {
                id: "c".into(),
                action: "Ran cargo test".into(),
            })
        );
        let failed =
            json!({"id": "c", "type": "command_execution", "exit_code": 101, "status": "failed"});
        assert_eq!(
            codex_completed(&failed),
            Some(SessionEvent::Ended {
                id: "c".into(),
                ok: false
            })
        );
        let change = json!({"id": "f", "type": "file_change", "status": "completed",
            "changes": [{"path": "/w/repo/src/a.rs"}, {"path": "b.rs"}]});
        assert_eq!(began(codex_started(&change)), "Edited repo/src/a.rs, b.rs");
        assert_eq!(
            codex_completed(&change),
            Some(SessionEvent::Ended {
                id: "f".into(),
                ok: true
            })
        );
        let todo = json!({"id": "p", "type": "todo_list", "items": [
            {"text": "Plan", "completed": true}, {"text": "Build", "completed": false},
            {"text": "Ship", "completed": false},
        ]});
        assert_eq!(
            codex_completed(&todo),
            Some(SessionEvent::Planned(vec![
                ("Plan".into(), PlanState::Done),
                ("Build".into(), PlanState::Active),
                ("Ship".into(), PlanState::Todo),
            ]))
        );
        assert_eq!(codex_started(&json!({"type": "reasoning"})), None);
    }
}
