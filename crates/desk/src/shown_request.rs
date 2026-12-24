//! A session's request as a phone is shown it: everything its engine sent,
//! with secrets hidden, and whether that is all of it. A phone allows only
//! what it could show whole.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use workforce_common::redact::is_credential_field;

use crate::boss_ask::unshown;
use crate::memory::record::cleaned;
use crate::memory::Redactor;
use crate::model::PendingApproval;

/// How much of a request is shown, in bytes.
const SHOWN_MAX: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShownRequest {
    /// The engine's own name for the tool: `Bash`, `mcp__books__invoice_get`.
    pub tool: String,
    /// Where it runs, when the engine says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Every value the tool is given.
    pub fields: Vec<ShownField>,
    /// How many secrets were hidden in it.
    pub hidden: u32,
    /// Exactly what it asks, and all of it: a phone can allow nothing else.
    pub whole: bool,
    /// Moves when anything above does: sent back with an Allow, so it allows
    /// only what was shown.
    pub revision: String,
}

/// One value of a request, by its path in what the tool is given:
/// `command`, `changes.0.diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShownField {
    pub name: String,
    pub value: String,
}

impl ShownRequest {
    /// `pending`'s request; nothing of it is shown without a `redactor`.
    pub fn of(pending: &PendingApproval, redactor: Option<&dyn Redactor>) -> Self {
        let mut showing = Showing {
            redactor,
            left: redactor.map_or(0, |_| SHOWN_MAX),
            hidden: 0,
            whole: true,
        };
        let request = pending.request.as_ref();
        let tool = showing.text(request.map_or(&pending.tool, |r| &r.tool));
        let cwd = request
            .and_then(|r| r.cwd.as_deref())
            .map(|cwd| showing.text(cwd));
        let fields = request.map_or_else(Vec::new, |r| {
            let mut values = Vec::new();
            values_of(String::new(), &r.input, &mut values);
            values
                .iter()
                .filter(|value| !crate::devin::said_already(value, &values))
                .map_while(|(name, value)| showing.field(name, value))
                .collect()
        });
        let told = request.is_some_and(|r| {
            !r.input.is_null() && !r.clipped() && crate::codex::told_whole(&r.input)
        });
        let shown = Self {
            tool,
            cwd,
            fields,
            hidden: showing.hidden,
            whole: showing.whole && told,
            revision: String::new(),
        };
        let revision = crate::needs_you::digest(&serde_json::json!(shown));
        Self { revision, ..shown }
    }

    /// Whether an approval's one-line `detail` says all of it: what an app
    /// that shows only that line may allow. What Claude Code says a command
    /// is for is no part of what it does.
    pub fn said_by(&self, detail: &str) -> bool {
        self.whole
            && self
                .fields
                .iter()
                .filter(|f| !(self.tool == "Bash" && f.name == "description"))
                .all(|f| f.value.trim() == detail)
    }
}

struct Showing<'a> {
    redactor: Option<&'a dyn Redactor>,
    left: usize,
    hidden: u32,
    whole: bool,
}

impl Showing<'_> {
    /// `raw` with its secrets hidden and Windows' line ends shown as any
    /// other, to what is left to show. Hidden before it is cut: a cut
    /// through a secret would show part of it.
    fn text(&mut self, raw: &str) -> String {
        let Some(redactor) = self.redactor else {
            self.whole = false;
            return String::new();
        };
        let raw = raw.replace("\r\n", "\n");
        let mut shown = cleaned(redactor, &raw, &mut self.hidden, None);
        shown.truncate(shown.floor_char_boundary(self.left));
        self.left -= shown.len();
        self.whole &= shown == raw && !raw.contains(unshown);
        shown
    }

    /// None once nothing more can be shown.
    fn field(&mut self, name: &str, value: &str) -> Option<ShownField> {
        if self.left == 0 {
            self.whole = false;
            return None;
        }
        // A bare value has none of the words a secret is known by.
        let secret = name.split('.').any(is_credential_field);
        let name = self.text(name);
        let value = match secret {
            true => {
                self.hidden += 1;
                self.whole = false;
                "[hidden]".to_string()
            }
            false => self.text(value),
        };
        Some(ShownField { name, value })
    }
}

/// Every value in `value`, by its path from `name`.
fn values_of<'a>(name: String, value: &'a Value, out: &mut Vec<(String, Cow<'a, str>)>) {
    let under = |key: &str| match name.is_empty() {
        true => key.to_string(),
        false => format!("{name}.{key}"),
    };
    match value {
        Value::Object(map) if map.is_empty() && name.is_empty() => {}
        Value::Object(map) if !map.is_empty() => map
            .iter()
            .for_each(|(key, value)| values_of(under(key), value, out)),
        Value::Array(items) if !items.is_empty() => items
            .iter()
            .enumerate()
            .for_each(|(i, value)| values_of(under(&i.to_string()), value, out)),
        Value::String(text) => out.push((name, Cow::Borrowed(text))),
        other => out.push((name, Cow::Owned(other.to_string()))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::claude::tool_summary;
    use crate::memory::record::tests::Plain;
    use crate::model::Request;

    fn asks(tool: &str, input: Value) -> PendingApproval {
        let (label, detail) = tool_summary(tool, Some(&input));
        PendingApproval {
            id: Uuid::nil(),
            tool: label,
            detail,
            since: chrono::Utc::now(),
            answerable: true,
            choices: Vec::new(),
            why: None,
            options: None,
            request: Some(Request {
                tool: tool.into(),
                input,
                cwd: Some("/repo".into()),
                read_only: false,
            }),
            call: None,
            agent: None,
            cli_session: None,
        }
    }

    fn shown(pending: &PendingApproval) -> ShownRequest {
        ShownRequest::of(pending, Some(&Plain))
    }

    fn values(shown: &ShownRequest) -> Vec<(&str, &str)> {
        shown
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.value.as_str()))
            .collect()
    }

    #[test]
    fn every_line_of_a_command_is_shown_and_its_ask_doesnt_pass_for_it() {
        let two = asks("Bash", json!({ "command": "npm test\nrm -rf build" }));
        let all = shown(&two);
        assert!(all.whole);
        assert_eq!(values(&all), [("command", "npm test\nrm -rf build")]);
        assert_eq!(
            (all.tool.as_str(), all.cwd.as_deref()),
            ("Bash", Some("/repo"))
        );
        assert_eq!(two.detail, "npm test…");
        assert!(!all.said_by(&two.detail));

        let one = asks(
            "Bash",
            json!({ "command": "npm test", "description": "Run the tests" }),
        );
        assert!(shown(&one).said_by(&one.detail));
        let outside = asks(
            "Bash",
            json!({ "command": "npm test", "dangerouslyDisableSandbox": true }),
        );
        assert!(shown(&outside).whole);
        assert!(!shown(&outside).said_by(&outside.detail));
    }

    #[test]
    fn edits_fetches_and_mcp_calls_show_all_they_are_given() {
        for (tool, input, expected) in [
            (
                "Edit",
                json!({ "file_path": "/repo/a.rs", "old_string": "one", "new_string": "two\nthree" }),
                vec![
                    ("file_path", "/repo/a.rs"),
                    ("new_string", "two\nthree"),
                    ("old_string", "one"),
                ],
            ),
            (
                "WebFetch",
                json!({ "url": "https://example.com/a", "prompt": "Sum it up" }),
                vec![("prompt", "Sum it up"), ("url", "https://example.com/a")],
            ),
            (
                "mcp__books__invoice_send",
                json!({ "to": ["a@example.com"], "lines": [{ "amount": 10, "note": null }], "tags": [] }),
                vec![
                    ("lines.0.amount", "10"),
                    ("lines.0.note", "null"),
                    ("tags", "[]"),
                    ("to.0", "a@example.com"),
                ],
            ),
        ] {
            let pending = asks(tool, input);
            let all = shown(&pending);
            let mut read = values(&all);
            read.sort_unstable();
            assert_eq!(read, expected, "{tool}");
            assert!(all.whole && !all.said_by(&pending.detail), "{tool}");
        }
        let bare = asks("mcp__books__invoices_list", json!({}));
        assert!(shown(&bare).fields.is_empty() && shown(&bare).said_by(&bare.detail));
    }

    #[test]
    fn what_was_hidden_cut_or_cant_be_shown_isnt_whole() {
        let secret = shown(&asks(
            "Bash",
            json!({ "command": "deploy --key SECRET-abc123" }),
        ));
        assert_eq!((secret.hidden, secret.whole), (1, false));
        assert!(!format!("{:?}", secret.fields).contains("abc123"));

        let keyed = shown(&asks(
            "mcp__books__connect",
            json!({ "password": "hunter2", "env": { "BOOKS": "swordfish" }, "max_tokens": 5 }),
        ));
        assert_eq!((keyed.hidden, keyed.whole), (2, false));
        assert!(values(&keyed).contains(&("max_tokens", "5")));
        let said = format!("{:?}", keyed.fields);
        assert!(!said.contains("hunter2") && !said.contains("swordfish"));

        let long = shown(&asks(
            "Write",
            json!({ "content": "é".repeat(SHOWN_MAX), "file_path": "/repo/a" }),
        ));
        assert!(!long.whole);
        let size = |r: &ShownRequest| -> usize {
            r.fields.iter().map(|f| f.name.len() + f.value.len()).sum()
        };
        assert!(size(&long) <= SHOWN_MAX);

        let at_the_cut = format!("{} SECRET-abc123", "x".repeat(SHOWN_MAX - 25));
        let cut = shown(&asks("Bash", json!({ "command": at_the_cut })));
        assert!(!cut.whole && !format!("{:?}", cut.fields).contains("abc"));

        for input in [
            json!({ "command": "echo \u{202e}hs" }),
            json!({ "command": "rm -rf build\rnpm test" }),
            json!({ "command": "npm test\r\r\nls" }),
            json!({ "a\u{200b}b": "x" }),
            json!({ "command": "ls", "clipped": true }),
            Value::Null,
        ] {
            assert!(!shown(&asks("Bash", input.clone())).whole, "{input:?}");
        }
        let unsent = PendingApproval {
            request: None,
            ..asks("Bash", json!({ "command": "ls" }))
        };
        assert!(!shown(&unsent).whole);
        let unread = ShownRequest::of(&asks("Bash", json!({ "command": "ls" })), None);
        assert!(!unread.whole && unread.fields.is_empty() && unread.tool.is_empty());
    }

    #[test]
    fn windows_line_ends_are_shown_as_line_breaks() {
        let edit = asks(
            "Edit",
            json!({ "file_path": "a.cs", "old_string": "one\r\ntwo\r\n", "new_string": "one\r\n" }),
        );
        let all = shown(&edit);
        assert!(all.whole);
        let mut read = values(&all);
        read.sort_unstable();
        assert_eq!(
            read,
            [
                ("file_path", "a.cs"),
                ("new_string", "one\n"),
                ("old_string", "one\ntwo\n"),
            ]
        );
        let two = asks("Bash", json!({ "command": "npm test\r\nrm -rf build" }));
        assert!(shown(&two).whole && !shown(&two).said_by(&two.detail));
    }

    #[test]
    fn a_devin_call_shows_what_devin_sent_once() {
        let hook = json!({ "hook_event_name": "PermissionRequest", "tool_name": "exec",
            "tool_input": { "command": "npm test\nrm -rf build", "workdir": "/repo", "shell_id": "1" } });
        let Ok(crate::claude::Hook::Permission { request, .. }) =
            crate::devin::parse_hook(hook.to_string().as_bytes(), None)
        else {
            panic!("a permission request")
        };
        let all = shown(&PendingApproval {
            request: Some(request),
            ..asks("Bash", json!({}))
        });
        assert!(all.whole && all.cwd.as_deref() == Some("/repo"));
        let mut read = values(&all);
        read.sort_unstable();
        assert_eq!(
            read,
            [
                ("command", "npm test\nrm -rf build"),
                ("devin.input.workdir", "/repo"),
                ("devin.tool", "exec"),
                ("shell_id", "1"),
            ]
        );
    }

    #[test]
    fn a_revision_moves_with_what_is_shown() {
        let ls = asks("Bash", json!({ "command": "ls" }));
        assert_eq!(shown(&ls).revision, shown(&ls).revision);
        let request = ls.request.clone().unwrap();
        let elsewhere = PendingApproval {
            request: Some(Request {
                cwd: Some("/etc".into()),
                ..request
            }),
            ..ls.clone()
        };
        let other = asks("Bash", json!({ "command": "ls -a" }));
        for moved in [&elsewhere, &other] {
            assert_ne!(shown(moved).revision, shown(&ls).revision);
        }
    }

    #[test]
    fn a_codex_edit_is_whole_only_with_every_files_change() {
        let edit = |changes: Value| {
            shown(&asks(
                "Edit",
                json!({ "paths": ["/repo/a", "/repo/b"], "grantRoot": null, "changes": changes }),
            ))
        };
        let a = json!({ "path": "/repo/a", "kind": { "type": "update" }, "diff": "-1\n+2" });
        let b = json!({ "path": "/repo/b", "kind": { "type": "delete" } });
        let all = edit(json!([a, b]));
        assert!(all.whole, "{all:?}");
        assert!(values(&all).contains(&("changes.0.diff", "-1\n+2")));
        let moved = json!({ "path": "/repo/a", "kind": { "type": "update", "move_path": "/repo/b" }, "diff": "" });
        assert!(edit(json!([moved])).whole);
        let untold = json!({ "path": "/repo/b", "kind": { "type": "update" }, "diff": "" });
        for changes in [json!([]), json!([a]), json!([a, untold])] {
            assert!(!edit(changes.clone()).whole, "{changes}");
        }
    }
}
