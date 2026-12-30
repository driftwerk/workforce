//! A session's request as a phone is shown it: everything its engine sent,
//! with secrets hidden, and whether that is all of it. A phone allows only
//! what it could show whole.

mod secrets;

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::boss_ask::unshown;
use crate::memory::record::cleaned;
use crate::memory::Redactor;
use crate::model::{Engine, PendingApproval};
use crate::service::EXITED_CHARS;

use secrets::Reading;

/// How much of a request is shown, in bytes.
const SHOWN_MAX: usize = 16 * 1024;

/// How far past that a value is read, so a secret the cut goes through is
/// still known for one.
const PAST_THE_CUT: usize = 8 * 1024;

/// As much of the start of `text` as is ever read.
fn start_of(text: &str) -> &str {
    &text[..text.floor_char_boundary(SHOWN_MAX + PAST_THE_CUT)]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShownRequest {
    /// The engine's own name for the tool: `Bash`, `mcp__books__invoice_get`.
    pub tool: String,
    /// Where it runs, as Desk judges it: none when Desk can't tell.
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

/// A session's request on a phone's floor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownOnPhone {
    /// All it asks; none for a question, which its terminal shows.
    pub request: Option<ShownRequest>,
    /// Its one line, with no secret in it.
    pub ask: String,
    /// Allowing it waits for Face ID.
    pub needs_face_id: bool,
}

/// One value of a request, by its path in what the tool is given:
/// `command`, `changes.0.diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShownField {
    pub name: String,
    pub value: String,
}

impl ShownRequest {
    /// `pending`'s request, of a session of `engine`, which runs in `cwd` as
    /// far as Desk can tell; nothing of it is shown without a `redactor`.
    pub fn of(
        pending: &PendingApproval,
        engine: Engine,
        cwd: Option<&Path>,
        redactor: Option<&dyn Redactor>,
    ) -> Self {
        let mut showing = Showing {
            redactor,
            left: redactor.map_or(0, |_| SHOWN_MAX),
            hidden: 0,
            whole: true,
        };
        let request = pending.request.as_ref();
        // A label without its detail, which is cut.
        let label = pending.tool.split('(').next().unwrap_or_default();
        let tool = showing.text(request.map_or(label, |r| r.tool.as_str()));
        let folder = cwd.map(|cwd| showing.text(&cwd.to_string_lossy()));
        let fields = request.map_or_else(Vec::new, |r| {
            let input = match engine {
                Engine::Devin => crate::devin::said_once(&r.input),
                _ => Cow::Borrowed(&r.input),
            };
            let mut values = Vec::new();
            values_of(String::new(), &input, false, &mut values);
            values
                .iter()
                .map_while(|value| showing.field(value))
                .collect()
        });
        let told = request.filter(|r| {
            let runs = || cwd.is_some() && r.input.get("command").is_some_and(Value::is_string);
            !r.input.is_null()
                && !r.clipped()
                && crate::codex::told_whole(&r.input)
                && (r.tool != "Bash" || runs())
        });
        let shown = Self {
            tool,
            cwd: folder,
            fields,
            hidden: showing.hidden,
            whole: showing.whole && told.is_some(),
            revision: String::new(),
        };
        // Of what was sent, unless something of it is hidden: a short
        // secret could be guessed from its digest.
        let read = match told.filter(|_| shown.whole) {
            Some(r) => json!([shown.cwd, r.tool, r.input, r.read_only]),
            None => json!(shown),
        };
        Self {
            revision: crate::needs_you::digest(&read),
            ..shown
        }
    }

    /// Whether an approval's one-line `detail` says all of it, in a session
    /// that works in `own`: what an app that shows only that line may allow.
    /// What Claude Code says a command is for is no part of what it does.
    pub fn said_by(&self, detail: &str, own: &str) -> bool {
        self.whole
            && self.cwd.as_deref() == Some(own)
            && self
                .fields
                .iter()
                .filter(|f| !(self.tool == "Bash" && f.name == "description"))
                .all(|f| f.value.trim() == detail)
    }

    /// How much of it there is to show, in bytes.
    pub fn size(&self) -> usize {
        let fields = self.fields.iter().map(|f| f.name.len() + f.value.len());
        self.tool.len() + self.cwd.as_ref().map_or(0, String::len) + fields.sum::<usize>()
    }

    /// What is left of it where there is no more room: which tool, and that
    /// it can't be allowed there.
    pub fn without_fields(self) -> Self {
        Self {
            cwd: None,
            fields: Vec::new(),
            whole: false,
            revision: String::new(),
            ..self
        }
    }
}

/// Whether `text` has no secret in it.
pub(crate) fn has_no_secret(redactor: Option<&dyn Redactor>, text: &str) -> bool {
    redactor.is_some_and(|r| {
        let mut hidden = 0;
        without_secrets(r, text, Reading::Exactly, &mut hidden);
        hidden == 0
    })
}

/// `text`, read as `reading`, with its secrets hidden, counted in `hidden`:
/// by their pattern first, which may reach past where the value of a name
/// ends.
fn without_secrets(
    redactor: &dyn Redactor,
    text: &str,
    reading: Reading,
    hidden: &mut u32,
) -> String {
    let cleaned = cleaned(redactor, text, hidden, None);
    secrets::hidden_in(&cleaned, reading, hidden)
}

/// A long word that a text was cut in.
static CUT_IN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([^\s…]{12,})…").expect("a valid pattern"));

/// Whether `word` could be the start of a token, which nothing knows for one
/// once it is cut: it has a digit, or upper and lower case mixed inside it.
fn may_be_a_token(word: &str) -> bool {
    let mut inside = word.chars().filter(|c| c.is_alphabetic()).skip(1);
    word.contains(|c: char| c.is_ascii_digit())
        || (word.contains(char::is_lowercase) && inside.any(char::is_uppercase))
}

/// What hides the secrets in an answer.
pub(crate) type Hide = fn(&mut Value, Option<&dyn Redactor>);

/// Every text in `said` with its secrets hidden, by name alone without a
/// `redactor`, and without the start of a token it was cut in.
pub fn hide_in(said: &mut Value, redactor: Option<&dyn Redactor>) {
    hide_as(said, Reading::Prose, redactor);
}

/// [`hide_in`], for the detail of a request: read as strictly as what may be
/// allowed.
pub fn hide_in_detail(detail: &mut Value, redactor: Option<&dyn Redactor>) {
    hide_as(detail, Reading::Exactly, redactor);
}

fn hide_as(said: &mut Value, reading: Reading, redactor: Option<&dyn Redactor>) {
    match said {
        Value::String(text) => {
            let shown = match redactor {
                Some(redactor) => without_secrets(redactor, text, reading, &mut 0),
                None => secrets::hidden_in(text, reading, &mut 0),
            };
            let uncut = |cut: &Captures<'_>| match may_be_a_token(&cut[1]) {
                true => "…".to_string(),
                false => cut[0].to_string(),
            };
            *text = CUT_IN.replace_all(&shown, uncut).into_owned();
        }
        Value::Array(items) => {
            for item in items {
                hide_as(item, reading, redactor);
            }
        }
        Value::Object(map) => {
            for (name, value) in map {
                match (name.as_str(), &mut *value) {
                    // The end of a session's output, cut where its first
                    // line may be the rest of a secret.
                    ("lastOutput", Value::String(end)) if end.chars().count() >= EXITED_CHARS => {
                        *end = end
                            .split_once('\n')
                            .map_or("", |(_, rest)| rest)
                            .to_string();
                        hide_as(value, reading, redactor);
                    }
                    ("detail", _) => hide_in_detail(value, redactor),
                    _ => hide_as(value, reading, redactor),
                }
            }
        }
        _ => {}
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
        let read = &raw[..raw.floor_char_boundary(self.left + PAST_THE_CUT)];
        let lines = read.replace("\r\n", "\n");
        let mut shown = without_secrets(redactor, &lines, Reading::Exactly, &mut self.hidden);
        shown.truncate(shown.floor_char_boundary(self.left));
        self.left -= shown.len();
        self.whole &= read.len() == raw.len() && shown == lines && !lines.contains(unshown);
        shown
    }

    /// None once nothing more can be shown.
    fn field(&mut self, given: &Given<'_>) -> Option<ShownField> {
        if self.left == 0 {
            self.whole = false;
            return None;
        }
        let name = self.text(&given.name);
        let says_none = matches!(&*given.value, "" | "null" | "true" | "false" | "[]" | "{}");
        let value = match given.secret && !says_none {
            true => {
                self.hidden += 1;
                self.whole = false;
                secrets::HIDDEN.to_string()
            }
            false => self.text(&given.value),
        };
        Some(ShownField { name, value })
    }
}

/// A value a tool is given, by its path there, and whether it is a secret by
/// what it is called.
struct Given<'a> {
    name: String,
    value: Cow<'a, str>,
    secret: bool,
}

/// Every value in `value`, by its path from `name`, all secret when `secret`.
fn values_of<'a>(name: String, value: &'a Value, secret: bool, out: &mut Vec<Given<'a>>) {
    let under = |key: &str| {
        let key = key.replace('\\', r"\\").replace('.', r"\.");
        match name.is_empty() {
            true => key,
            false => format!("{name}.{key}"),
        }
    };
    match value {
        Value::Object(map) if map.is_empty() && name.is_empty() => {}
        Value::Object(map) if !map.is_empty() => {
            // `{ "name": "API_KEY", "value": … }`
            let names = |key: &str| ["name", "key"].iter().any(|n| key.eq_ignore_ascii_case(n));
            let named = map
                .iter()
                .any(|(k, v)| names(k) && v.as_str().is_some_and(secrets::holds));
            for (key, value) in map {
                let secret = secret || secrets::holds(key) || (named && !names(key));
                values_of(under(key), value, secret, out);
            }
        }
        Value::Array(items) if !items.is_empty() => {
            // `["--password", …]`
            let curl = items[0].as_str().filter(|c| *c == "curl");
            let given_by = |option: &str, item: &str| {
                let mut hidden = 0;
                if option.starts_with('-') {
                    let (command, item) = (curl.unwrap_or_default(), start_of(item));
                    let given = format!("{command} {} {item}", start_of(option));
                    secrets::hidden_in(&given, Reading::Exactly, &mut hidden);
                }
                hidden > 0
            };
            let mut before = None;
            for (i, item) in items.iter().enumerate() {
                let follows = before
                    .zip(item.as_str())
                    .is_some_and(|(option, item)| given_by(option, item));
                values_of(under(&i.to_string()), item, secret || follows, out);
                before = item.as_str();
            }
        }
        Value::String(text) => out.push(Given {
            name,
            value: match reads_as_another(text) {
                true => Cow::Owned(value.to_string()),
                false => Cow::Borrowed(text),
            },
            secret,
        }),
        other => out.push(Given {
            name,
            value: Cow::Owned(other.to_string()),
            secret,
        }),
    }
}

/// Whether `text` would be taken for a value that isn't text (`10`, `null`),
/// or for one shown quoted because it would.
fn reads_as_another(text: &str) -> bool {
    matches!(text, "null" | "true" | "false" | "[]" | "{}")
        || text.parse::<serde_json::Number>().is_ok()
        || (text.starts_with('"')
            && serde_json::from_str::<String>(text).is_ok_and(|t| reads_as_another(&t)))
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
            permission: false,
            call: None,
            agent: None,
            cli_session: None,
        }
    }

    fn shown(pending: &PendingApproval) -> ShownRequest {
        shown_of(pending, Engine::Claude)
    }

    fn shown_of(pending: &PendingApproval, engine: Engine) -> ShownRequest {
        let cwd = pending.request.as_ref().and_then(|r| r.cwd.as_deref());
        ShownRequest::of(pending, engine, cwd.map(Path::new), Some(&Plain))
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
        assert!(!all.said_by(&two.detail, "/repo"));

        let one = asks(
            "Bash",
            json!({ "command": "npm test", "description": "Run the tests" }),
        );
        assert!(shown(&one).said_by(&one.detail, "/repo"));
        assert!(!shown(&one).said_by(&one.detail, "/elsewhere"));
        let outside = asks(
            "Bash",
            json!({ "command": "npm test", "dangerouslyDisableSandbox": true }),
        );
        assert!(shown(&outside).whole);
        assert!(!shown(&outside).said_by(&outside.detail, "/repo"));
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
            assert!(
                all.whole && !all.said_by(&pending.detail, "/repo"),
                "{tool}"
            );
        }
        let bare = asks("mcp__books__invoices_list", json!({}));
        assert!(shown(&bare).fields.is_empty() && shown(&bare).said_by(&bare.detail, "/repo"));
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

        for input in [
            json!({ "vars": [{ "name": "DB_PASSWORD", "value": "hunter2" }] }),
            json!({ "args": ["login", "--password", "hunter2"] }),
            json!({ "refreshToken": "hunter2", "headers": {} }),
            json!({ "script": "PGPASSWORD=hunter2 psql" }),
            json!({ "args": ["curl", "-u", "sam:hunter2"] }),
            json!({ "args": ["-H", "token: hunter2"] }),
            json!({ "args": ["--password", format!("hunter2{}", "x".repeat(4 << 20))] }),
        ] {
            let named = shown(&asks("mcp__books__run", input));
            assert_eq!((named.hidden, named.whole), (1, false), "{named:?}");
            assert!(!format!("{named:?}").contains("hunter2"));
        }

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
        let ls = asks("Bash", json!({ "command": "ls" }));
        let unread = ShownRequest::of(&ls, Engine::Claude, Some(Path::new("/repo")), None);
        assert!(!unread.whole && unread.fields.is_empty() && unread.tool.is_empty());
        let nowhere = ShownRequest::of(&ls, Engine::Claude, None, Some(&Plain));
        assert!(!nowhere.whole, "a command that runs Desk can't tell where");
        assert!(!shown(&asks("Bash", json!({ "timeout": 5 }))).whole);
    }

    #[test]
    fn everyday_requests_are_shown_whole_and_only_secrets_hidden() {
        let edit = |text: &str| json!({ "file_path": "/repo/a", "new_string": text });
        let run = |command: &str| json!({ "command": command });
        for (tool, input, whole) in [
            (
                "Bash",
                run("cargo test --workspace && git push -u origin main"),
                true,
            ),
            ("Bash", run("sort --key=2 a.txt"), true),
            (
                "Bash",
                run("docker run --rm --user app:staff -e PWD=/app img"),
                true,
            ),
            ("Bash", run("docker exec -u app:staff web ls"), true),
            ("Bash", run("curl http://localhost:3000/@me"), true),
            (
                "Bash",
                run("gh api -H \"Authorization: Bearer $TOKEN\" /user"),
                true,
            ),
            (
                "Bash",
                run("git commit -m 'Fix the token: it was read twice'"),
                true,
            ),
            ("Bash", run("mysql --password=x"), false),
            ("Bash", run("curl -u sam:x https://example.com"), false),
            ("Bash", run("psql postgres://app:x@db/app"), false),
            ("Bash", run("curl -H 'token: x' https://example.com"), false),
            ("Bash", run("sed 's/token=old/token=new/' a"), false),
            ("Edit", edit("<Row key={item.id} />"), true),
            ("Edit", edit("<Login token={token} />"), true),
            ("Edit", edit("rows = sorted(rows, key=len)"), true),
            ("Edit", edit("\"next-auth\": \"^4.2.0\","), true),
            ("Edit", edit("permissions:\n  id-token: write"), true),
            ("Edit", edit("type Login = {\n  password: string\n}"), true),
            (
                "Edit",
                edit("struct Login {\n    password: String,\n}"),
                true,
            ),
            ("Edit", edit("return {\n  token: getToken()\n}"), true),
            ("Edit", edit("db:\n  password: x"), false),
            ("Edit", edit("const password = \"x\""), false),
            ("Edit", edit("connect({ password: 'x' })"), false),
            ("Edit", edit("STRIPE_KEY=x"), false),
            ("Edit", edit("let token=getToken()"), false),
            ("Edit", edit("{ \"password\": \"string\" }"), false),
            ("mcp__jira__issue_get", json!({ "key": "DW-12" }), true),
            ("mcp__books__connect", json!({ "dbPassword": "x" }), false),
        ] {
            let all = shown(&asks(tool, input.clone()));
            assert_eq!((all.whole, all.hidden == 0), (whole, whole), "{input}");
        }
    }

    #[test]
    fn a_secret_is_hidden_in_every_text_and_a_long_word_cut_short_is_left_out() {
        let said = json!({
            "id": Uuid::nil(),
            "live": true,
            "currentTool": "Bash(deploy --password hunter2)",
            "pending": {
                "detail": "curl -H 'x: SECRET-abc123' example.com",
                "options": ["Use postgres://app:hunter2@db", "npm test…"],
            },
            "goal": "Log in with ab12cd34ef56gh… (1 of 2)",
        });
        let mut hidden = said.clone();
        hide_in(&mut hidden, Some(&Plain));
        assert_eq!(hidden["id"], said["id"]);
        assert_eq!(hidden["live"], said["live"]);
        assert_eq!(hidden["currentTool"], "Bash(deploy --password [hidden]");
        assert_eq!(hidden["goal"], "Log in with … (1 of 2)");
        let options = json!(["Use postgres://app:[hidden]@db", "npm test…"]);
        assert_eq!(hidden["pending"]["options"], options);
        assert!(!hidden.to_string().contains("abc123"));

        for (text, shown) in [
            ("Installing dependencies…", "Installing dependencies…"),
            ("Reviewing (Authentication…", "Reviewing (Authentication…"),
            ("Reading the documentation…", "Reading the documentation…"),
            ("Use aBcDeFgHiJkLmNoP…", "Use …"),
        ] {
            let mut said = json!(text);
            hide_in(&mut said, None);
            assert_eq!(said, shown);
        }

        let mut strict = json!({ "detail": "Token: a b", "why": "Token: a b" });
        hide_in(&mut strict, None);
        assert_eq!(
            strict,
            json!({ "detail": "Token: [hidden]", "why": "Token: a b" })
        );

        let whole = "f0e1\nerror: no model";
        let cut = format!("f0e1{}\nerror: no model", "x".repeat(EXITED_CHARS));
        let mut ends = json!([{ "lastOutput": whole }, { "lastOutput": cut }]);
        hide_in(&mut ends, None);
        assert_eq!(ends[0]["lastOutput"], whole);
        assert_eq!(ends[1]["lastOutput"], "error: no model");

        let mut by_name = said;
        hide_in(&mut by_name, None);
        assert!(!by_name.to_string().contains("hunter2"));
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
        assert!(shown(&two).whole && !shown(&two).said_by(&two.detail, "/repo"));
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
        let pending = PendingApproval {
            request: Some(request),
            ..asks("Bash", json!({}))
        };
        let all = shown_of(&pending, Engine::Devin);
        assert!(all.whole && all.cwd.as_deref() == Some("/repo"));
        let mut read = values(&all);
        read.sort_unstable();
        assert_eq!(
            read,
            [
                ("command", "npm test\nrm -rf build"),
                ("devin.input.shell_id", "\"1\""),
                ("devin.input.workdir", "/repo"),
                ("devin.tool", "exec"),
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
        for (one, two) in [
            (json!({ "a.b": "x" }), json!({ "a": { "b": "x" } })),
            (json!({ "n": "10" }), json!({ "n": 10 })),
            (json!({ "n": "null" }), json!({ "n": null })),
            (json!({ "n": "\"10\"" }), json!({ "n": "10" })),
        ] {
            let [one, two] = [one, two].map(|input| shown(&asks("mcp__books__set", input)));
            assert_ne!(one.fields, two.fields);
            assert_ne!(one.revision, two.revision);
        }
        let ends = |text: &str| shown(&asks("Bash", json!({ "command": text })));
        assert_eq!(ends("ls\r\n").fields, ends("ls\n").fields);
        assert_ne!(ends("ls\r\n").revision, ends("ls\n").revision);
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
