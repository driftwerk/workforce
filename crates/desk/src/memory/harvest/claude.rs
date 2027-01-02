//! Claude Code's transcript (`~/.claude/projects/…/<id>.jsonl`) as parts.

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{asker_of, one_line, time, Said};
use crate::memory::record::Part;

/// The parts one transcript line holds, keyed by the line's `uuid`:
/// - a `user` line's words are an Ask, and its `tool_result` blocks are
///   Results;
/// - an `assistant` line's `text` blocks are Text and its `tool_use`
///   blocks Calls (its `thinking` is never read), and a message that
///   stopped for good (any `stop_reason` but `tool_use` and `pause_turn`:
///   the turn's end, a stop sequence, its token limit, a refusal) is an End;
///   never a line of thinking alone that ended the turn: Claude Code writes
///   each of a message's blocks on a line of its own, each with the
///   message's `stop_reason`, so its reply follows on the next line;
/// - the person stopping it (`[Request interrupted by user…]`) is an End,
///   never an Ask;
/// - the summary Claude Code writes at a compaction (`isCompactSummary`)
///   is Compacted.
///
/// A sub-agent's lines (`isSidechain`) are its parent's step: the parent's
/// call's result holds what it found. Claude Code's own messages
/// (`isMeta`, the tags it writes for slash and shell commands, `<synthetic>`
/// replies) are no one's words; any other prompt, `<` or not, is.
pub fn claude_part(v: &Value) -> Vec<Part> {
    claude_part_with(v, false)
}

/// [`claude_part`], a side line's parts too when `side_lines`: for reading a
/// sub-agent's own record, where every line is one.
pub(crate) fn claude_part_with(v: &Value, side_lines: bool) -> Vec<Part> {
    if !side_lines && v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    let Some(at) = time(v, "/timestamp") else {
        return Vec::new();
    };
    let key = || key_of(v, at);
    let content = v.pointer("/message/content");
    match v.get("type").and_then(Value::as_str) {
        Some("user") => {
            let text = words_of(content);
            if v.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
                return vec![Part::Compacted {
                    key: key(),
                    at,
                    text,
                }];
            }
            if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
                return Vec::new();
            }
            let mut parts: Vec<Part> = content
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|b| b["type"] == "tool_result")
                .map(|b| Part::Result {
                    id: b["tool_use_id"].as_str().unwrap_or_default().to_string(),
                    text: result_text(&b["content"]),
                    failed: b["is_error"] == true,
                })
                .collect();
            if text.trim_start().starts_with(INTERRUPTED) {
                parts.push(Part::End { at });
                return parts;
            }
            let asker = asker_of(&text);
            if !text.trim().is_empty() && !is_own(&text) {
                parts.insert(
                    0,
                    Part::Ask {
                        key: key(),
                        at,
                        asker,
                        text,
                    },
                );
            }
            parts
        }
        Some("assistant") => {
            if v.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>") {
                return Vec::new();
            }
            let mut parts: Vec<Part> = content
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|b| match b["type"].as_str() {
                    Some("text") => b["text"].as_str().map(|t| Part::Text(t.to_string())),
                    Some("tool_use") => Some(call(b)),
                    _ => None,
                })
                .collect();
            let thought = content.and_then(Value::as_array).is_some_and(|blocks| {
                !blocks.is_empty()
                    && blocks.iter().all(|b| {
                        matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking"))
                    })
            });
            let stopped = v.pointer("/message/stop_reason").and_then(Value::as_str);
            let ends = match stopped {
                Some("end_turn") => !thought,
                Some(r) => !matches!(r, "tool_use" | "pause_turn"),
                None => false,
            };
            if ends {
                parts.push(Part::End { at });
            }
            parts
        }
        _ => Vec::new(),
    }
}

fn key_of(v: &Value, at: DateTime<Utc>) -> String {
    v.get("uuid")
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let session = v.get("sessionId").and_then(Value::as_str).unwrap_or("");
            format!("{session}@{}", at.to_rfc3339())
        })
}

/// A prompt's words, its images left out.
fn words_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_own(text: &str) -> bool {
    CLAUDE_TAGS.iter().any(|t| text.trim_start().starts_with(t))
}

/// One transcript line as its conversation reads it: [`claude_part`], and
/// what was typed while Claude Code worked, which it writes as an attachment
/// rather than a prompt.
pub(crate) fn claude_said(v: &Value) -> Said {
    let is = |v: &Value, k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
    // Who the line says it is from; the person, when it doesn't.
    let theirs = |v: &Value| {
        v.pointer("/origin/kind")
            .and_then(Value::as_str)
            .is_none_or(|kind| kind == "human")
    };
    let at = time(v, "/timestamp");
    let queued = v.get("attachment").filter(|a| {
        v.get("type").and_then(Value::as_str) == Some("attachment")
            && a["type"] == "queued_command"
            && a["commandMode"] == "prompt"
            && ![v, *a].into_iter().any(|x| is(x, "isMeta"))
            && !is(v, "isSidechain")
    });
    let Some(queued) = queued else {
        let command = v.get("type").and_then(Value::as_str) == Some("user")
            && is_own(&words_of(v.pointer("/message/content")));
        return Said {
            at,
            parts: claude_part(v),
            theirs: theirs(v),
            again: false,
            command,
        };
    };
    let text = words_of(queued.get("prompt"));
    let ask = at.filter(|_| !text.trim().is_empty()).map(|at| Part::Ask {
        key: key_of(v, at),
        at,
        asker: asker_of(&text),
        text,
    });
    Said {
        at,
        parts: ask.into_iter().collect(),
        theirs: theirs(queued),
        again: is(queued, "hostsOwnTurn"),
        command: false,
    }
}

/// What Claude Code writes when the person stops a turn: the turn's end.
const INTERRUPTED: &str = "[Request interrupted by user";

/// The tags Claude Code wraps its own lines in: a slash command, its
/// output, and a `!` shell command and what it printed.
const CLAUDE_TAGS: [&str; 8] = [
    "<command-name>",
    "<command-message>",
    "<command-args>",
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
];

/// A `tool_use` block as a call: its files from `file_path` (and a
/// notebook's path), its command from a shell's `command`.
fn call(b: &Value) -> Part {
    let tool = b["name"].as_str().unwrap_or("tool").to_string();
    let input = &b["input"];
    let files: Vec<String> = ["file_path", "notebook_path"]
        .iter()
        .filter_map(|k| input[*k].as_str())
        .map(str::to_string)
        .collect();
    let command = matches!(tool.as_str(), "Bash" | "BashOutput" | "PowerShell")
        .then(|| input["command"].as_str().map(str::to_string))
        .flatten();
    let summary = command
        .clone()
        .or_else(|| files.first().cloned())
        .unwrap_or_else(|| one_line(input));
    Part::Call {
        id: b["id"].as_str().unwrap_or_default().to_string(),
        tool,
        input: summary,
        files,
        command,
    }
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| match p["type"].as_str() {
                Some("image") => "[image]".to_string(),
                _ => p["text"].as_str().unwrap_or_default().to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}
