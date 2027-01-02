//! The pull requests a session opens, read from its tool calls as they end
//! (VEL-215), so that closing it never rests on what a summary of it
//! remembers to name. Claude Code's hook and Codex's finished items carry
//! what a command printed; a command left running in the background carries
//! nothing, and closing looks at the folder's branches for those.

use serde_json::Value;

use crate::plan::PrRef;

/// The pull requests a tool's hook (`body`, in Claude Code's terms) says
/// its call opened: a shell's `gh pr create`, or a GitHub server's create.
pub fn of_hook(body: &[u8]) -> Vec<PrRef> {
    let Ok(hook) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    if !matches!(
        hook["hook_event_name"].as_str(),
        Some("PostToolUse" | "PostToolUseFailure")
    ) {
        return Vec::new();
    }
    let tool = hook["tool_name"].as_str().unwrap_or_default();
    // A failed call's output is its error.
    let said = [&hook["tool_response"], &hook["error"]];
    let mut opened = Vec::new();
    if tool.starts_with("mcp__") {
        if creates_by_name(tool) {
            said.iter().for_each(|v| of_result(v, &mut opened));
        }
        return opened;
    }
    // Claude Code's own word that a command opened one.
    let git = &hook["tool_response"]["gitOperation"]["pr"];
    if git["action"] == "created" {
        keep(git["url"].as_str().unwrap_or_default(), &mut opened);
    }
    if hook["tool_input"]["command"].as_str().is_some_and(creates) {
        said.iter().for_each(|v| of_lines(v, &mut opened));
    }
    opened
}

/// The pull requests a finished Codex item (`item/completed`'s `item`)
/// opened.
pub fn of_codex_item(item: &Value) -> Vec<PrRef> {
    let mut opened = Vec::new();
    match item["type"].as_str() {
        Some("commandExecution") if item["command"].as_str().is_some_and(creates) => {
            of_lines(&item["aggregatedOutput"], &mut opened);
        }
        Some("mcpToolCall") if item["tool"].as_str().is_some_and(creates_by_name) => {
            of_result(&item["result"], &mut opened);
        }
        _ => {}
    }
    opened
}

fn creates_by_name(tool: &str) -> bool {
    tool.ends_with("create_pull_request") || tool.ends_with("create_pull")
}

/// Whether the shell command `command` runs `gh pr create`.
fn creates(command: &str) -> bool {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || "'\"();&|`".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().any(|w| *w == "gh" || w.ends_with("/gh"))
        && words
            .windows(2)
            .any(|w| w[0] == "pr" && matches!(w[1], "create" | "new"))
}

/// Every line of every text in `said` that is a pull request's address and
/// nothing else, as `gh pr create` prints the one it opened.
fn of_lines(said: &Value, into: &mut Vec<PrRef>) {
    match said {
        Value::String(text) => text.lines().for_each(|line| keep(line, into)),
        Value::Array(all) => all.iter().for_each(|v| of_lines(v, into)),
        Value::Object(all) => all.values().for_each(|v| of_lines(v, into)),
        _ => {}
    }
}

/// The address a create tool's result gives the pull request it made: its
/// own `html_url` or `url`, never one its body mentions.
fn of_result(said: &Value, into: &mut Vec<PrRef>) {
    match said {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(v @ (Value::Object(_) | Value::Array(_))) => of_result(&v, into),
            _ => text.lines().for_each(|line| keep(line, into)),
        },
        Value::Array(all) => all.iter().for_each(|v| of_result(v, into)),
        Value::Object(all) => {
            for key in ["html_url", "url"] {
                if let Some(url) = all.get(key).and_then(Value::as_str) {
                    keep(url, into);
                }
            }
            for key in ["content", "text", "structuredContent"] {
                if let Some(v) = all.get(key) {
                    of_result(v, into);
                }
            }
        }
        _ => {}
    }
}

/// Keeps the pull request `line` is the address of, if it is one.
fn keep(line: &str, into: &mut Vec<PrRef>) {
    let Some(path) = line.trim().strip_prefix("https://github.com/") else {
        return;
    };
    let mut parts = path.split('/');
    let (Some(owner), Some(repo), Some("pull"), Some(number), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return;
    };
    let Ok(number) = number.parse::<i64>() else {
        return;
    };
    let pr = PrRef::new(owner, repo, number);
    if !into.contains(&pr) {
        into.push(pr);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn pr(n: i64) -> PrRef {
        PrRef::new("acme", "web", n)
    }

    fn bash(command: &str, response: Value) -> Vec<PrRef> {
        of_hook(
            json!({"hook_event_name": "PostToolUse", "tool_name": "Bash",
                "tool_input": {"command": command}, "tool_response": response})
            .to_string()
            .as_bytes(),
        )
    }

    #[test]
    fn what_a_command_or_a_tool_opened_is_read_and_nothing_else_named() {
        let url = "https://github.com/acme/web/pull/42";
        // As Claude Code 2.1.358 says it.
        let said = json!({"stdout": url, "stderr": "",
            "gitOperation": {"pr": {"number": 42, "url": url, "action": "created"}}});
        assert_eq!(bash("gh pr create --fill 2>&1 | tail -1", said), [pr(42)]);
        // Its output alone, among other words.
        let said = json!({"stdout": format!("Creating pull request\n{url}\n"), "stderr": ""});
        assert_eq!(
            bash("cd x && /usr/bin/gh pr create -f", said.clone()),
            [pr(42)]
        );
        assert_eq!(bash("gh -R acme/web pr new", said.clone()), [pr(42)]);
        // Only looked at, or only mentioned in a line.
        assert!(bash("gh pr view 42 --json url -q .url", said).is_empty());
        let said = json!({"stdout": format!("see {url} for why"), "stderr": ""});
        assert!(bash("gh pr create -f", said).is_empty());
        // Left running: it carries nothing.
        let said = json!({"stdout": "", "stderr": "", "backgroundTaskId": "b1"});
        assert!(bash("gh pr create -f", said).is_empty());
        let mcp = json!({"hook_event_name": "PostToolUse",
            "tool_name": "mcp__github__create_pull_request", "tool_input": {},
            "tool_response": [{"type": "text", "text": json!({"html_url": url,
                "body": "https://github.com/acme/web/pull/7"}).to_string()}]});
        assert_eq!(of_hook(mcp.to_string().as_bytes()), [pr(42)]);
        let item = json!({"type": "commandExecution",
            "command": "/bin/bash -lc 'gh pr create --fill'",
            "aggregatedOutput": format!("{url}\n")});
        assert_eq!(of_codex_item(&item), [pr(42)]);
    }
}
