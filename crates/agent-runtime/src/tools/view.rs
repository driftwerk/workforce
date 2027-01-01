//! What an approval card shows of a call: the action in words, what it acts
//! on, its key arguments and whether it can be undone. A tool says it itself
//! ([`super::Tool::approval_view`], often through a [`ViewSpec`] it declares);
//! every other tool is described from its name, schema and input
//! ([`ApprovalView::from_schema`]).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use workforce_core::computer::Effect;

use super::registry::ToolRegistry;

/// The most characters a value is shown with, past which it is cut with "…".
pub const VALUE_CAP: usize = 120;

/// The most fields a view described from a tool's schema shows.
const SCHEMA_FIELDS: usize = 8;

/// A call as an approval card shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalView {
    pub action: ActionWords,
    /// What the call acts on (a connection, a repository, a folder), in
    /// words; `None` for the connection it uses by default.
    pub connection: Option<String>,
    pub fields: Vec<ViewField>,
    pub undo: Undo,
}

/// An action in words: `one` for a single call ("explain a bank
/// transaction"), `many` for several, with `{n}` for how many ("explain {n}
/// bank transactions"), and the service it happens in ("FreeAgent").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionWords {
    pub one: String,
    pub many: String,
    pub service: String,
}

/// One labelled value of a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewField {
    pub label: String,
    pub value: String,
    pub kind: FieldKind,
}

/// How a value is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Mono,
    Amount,
    Date,
    Tag,
    /// Never cut: a command is always shown whole.
    Full,
    /// A record another field points to, shown by the last part of its
    /// address (`…/categories/285` is `285`).
    Ref,
}

/// Whether what a call does can be taken back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Undo {
    Undoable,
    Irreversible,
    Payment,
    Delete,
}

impl ActionWords {
    pub fn new(
        one: impl Into<String>,
        many: impl Into<String>,
        service: impl Into<String>,
    ) -> Self {
        Self {
            one: one.into(),
            many: many.into(),
            service: service.into(),
        }
    }

    /// The action for `n` calls, without the service.
    pub fn counted(&self, n: usize) -> String {
        match n {
            1 => self.one.clone(),
            n => self.many.replace("{n}", &n.to_string()),
        }
    }

    /// The action for `n` calls in its service: "explain 12 bank
    /// transactions in FreeAgent".
    pub fn sentence(&self, n: usize) -> String {
        match self.service.as_str() {
            "" => self.counted(n),
            service => format!("{} in {service}", self.counted(n)),
        }
    }
}

impl ViewField {
    /// `value` labelled `label`, cut to [`VALUE_CAP`] unless `kind` is
    /// [`FieldKind::Full`], with anything that reads as a secret redacted.
    pub fn new(label: impl Into<String>, value: &str, kind: FieldKind) -> Self {
        let value = workforce_common::redact::redact_secrets(value.trim());
        let value = match kind {
            FieldKind::Full => value,
            FieldKind::Ref => last_segment(&value),
            _ => capped(&value),
        };
        Self {
            label: label.into(),
            value,
            kind,
        }
    }
}

impl ApprovalView {
    /// The call's fields on one line: what a one-line surface shows.
    pub fn summary(&self) -> String {
        self.fields
            .iter()
            .map(|field| format!("{}: {}", field.label, field.value))
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// This view with `field` added last.
    pub fn with_field(mut self, field: ViewField) -> Self {
        self.fields.push(field);
        self
    }

    /// A call described from its tool's `name`, `description`, `schema` and
    /// its `input`, for a tool that says nothing of itself. Its fields are
    /// the input's arguments, the required first, labelled by their schema
    /// `title` or their key in words; an id is shown only when nothing in
    /// the input names what it is.
    pub fn from_schema(name: &str, description: &str, schema: &Value, input: &Value) -> Self {
        let empty = Map::new();
        let args = input.as_object().unwrap_or(&empty);
        let props = schema.get("properties").and_then(Value::as_object);
        let named = NAMING_KEYS
            .iter()
            .any(|key| args.get(*key).and_then(shown).is_some());
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|keys| keys.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let ordered = required.iter().copied().chain(
            args.keys()
                .map(String::as_str)
                .filter(|k| !required.contains(k)),
        );
        let fields = ordered
            .filter(|key| !CONNECTION_KEYS.contains(key))
            .filter(|key| !(named && is_id(key)))
            .filter_map(|key| {
                let value = shown(args.get(key)?)?;
                let label = props
                    .and_then(|p| p.get(key))
                    .and_then(|p| p.get("title"))
                    .and_then(Value::as_str)
                    .map_or_else(|| humanised(key), str::to_string);
                Some(ViewField::new(label, &value, FieldKind::Text))
            })
            .take(SCHEMA_FIELDS)
            .collect();
        let connection = CONNECTION_KEYS
            .iter()
            .find_map(|key| args.get(*key).and_then(shown));
        Self {
            action: action_of(name),
            connection,
            fields,
            undo: undo_of(name, description),
        }
    }

    /// What a call does to this computer, as its card shows it: a file
    /// written, deleted or trashed, a command run (always whole), a session
    /// started. `None` for an effect on nothing here.
    pub fn of_effect(tool_name: &str, effect: &Effect, input: &Value) -> Option<Self> {
        let computer = |one: &str, many: &str| {
            ActionWords::new(
                format!("{one} on your computer"),
                format!("{many} on your computer"),
                "",
            )
        };
        let paths = |paths: &[PathBuf]| {
            paths
                .iter()
                .map(|p| ViewField::new("Path", &p.display().to_string(), FieldKind::Mono))
                .collect::<Vec<_>>()
        };
        let folder = |cwd: &Option<PathBuf>| {
            cwd.iter()
                .map(|cwd| ViewField::new("Folder", &cwd.display().to_string(), FieldKind::Mono))
                .collect::<Vec<_>>()
        };
        let (action, fields, undo) = match effect {
            Effect::Write { paths: written } => (
                computer("write a file", "write {n} files"),
                paths(written)
                    .into_iter()
                    .chain(
                        written_size(input)
                            .map(|size| ViewField::new("Size", &size, FieldKind::Text)),
                    )
                    .collect(),
                Undo::Irreversible,
            ),
            Effect::Delete { paths: deleted } => (
                computer("delete a file", "delete {n} files"),
                paths(deleted),
                Undo::Delete,
            ),
            Effect::Trash { paths: trashed } => (
                computer("move a file to the Trash", "move {n} files to the Trash"),
                paths(trashed),
                Undo::Delete,
            ),
            Effect::Move { from, to } => (
                computer("move a file", "move {n} files"),
                paths(from)
                    .into_iter()
                    .chain([ViewField::new(
                        "To",
                        &to.display().to_string(),
                        FieldKind::Mono,
                    )])
                    .collect(),
                Undo::Irreversible,
            ),
            Effect::Exec { command, cwd } => (
                computer("run a command", "run {n} commands"),
                [ViewField::new("Command", command, FieldKind::Full)]
                    .into_iter()
                    .chain(folder(cwd))
                    .collect(),
                Undo::Irreversible,
            ),
            Effect::Session { cwd } => (
                computer("start a coding session", "start {n} coding sessions"),
                folder(cwd)
                    .into_iter()
                    .chain(
                        engine_of(tool_name, input)
                            .map(|engine| ViewField::new("Engine", &engine, FieldKind::Text)),
                    )
                    .collect(),
                Undo::Irreversible,
            ),
            Effect::None | Effect::Read { .. } | Effect::Connector { .. } | Effect::Unknown => {
                return None
            }
        };
        Some(Self {
            action,
            connection: None,
            fields,
            undo,
        })
    }

    /// What a browser call does on `site` (the page's origin, when known),
    /// as its card shows it: the page opened, or the element clicked,
    /// filled, typed into or chosen from, and with what. `None` for a call
    /// that only reads the page.
    pub fn of_browser(tool_name: &str, site: Option<&str>, input: &Value) -> Option<Self> {
        let at = |key: &str| input.get(key).and_then(shown);
        let field = |label: &str, key: &str, kind: FieldKind| {
            at(key).map(|value| ViewField::new(label, &value, kind))
        };
        let (one, many, fields) = match tool_name.strip_prefix("browser.")? {
            "navigate" => (
                "open a page",
                "open {n} pages",
                vec![field("Page", "url", FieldKind::Mono)],
            ),
            "open_for_me" => (
                "show you a page",
                "show you {n} pages",
                vec![field("Page", "url", FieldKind::Mono)],
            ),
            "sign_in" => (
                "open a sign-in page",
                "open {n} sign-in pages",
                vec![field("Page", "url", FieldKind::Mono)],
            ),
            "click" => (
                "click on a page",
                "click {n} times",
                vec![field("Element", "selector", FieldKind::Mono)],
            ),
            "fill" => (
                "fill in a field",
                "fill in {n} fields",
                vec![
                    field("Field", "selector", FieldKind::Mono),
                    field("Value", "value", FieldKind::Text),
                ],
            ),
            "type" => (
                "type into a field",
                "type into {n} fields",
                vec![
                    field("Field", "selector", FieldKind::Mono),
                    field("Text", "text", FieldKind::Text),
                ],
            ),
            "press_key" => (
                "press a key",
                "press {n} keys",
                vec![
                    field("Key", "key", FieldKind::Tag),
                    field("Element", "selector", FieldKind::Mono),
                ],
            ),
            "select_option" => (
                "choose an option",
                "choose {n} options",
                vec![
                    field("Field", "selector", FieldKind::Mono),
                    field("Choice", "value", FieldKind::Text),
                ],
            ),
            "upload_file" => (
                "upload a file",
                "upload {n} files",
                vec![
                    field("Field", "selector", FieldKind::Mono),
                    field("File", "path", FieldKind::Mono),
                ],
            ),
            _ => return None,
        };
        Some(Self {
            action: ActionWords::new(one, many, "your browser"),
            connection: site.map(str::to_string),
            fields: fields.into_iter().flatten().collect(),
            undo: match tool_name {
                "browser.navigate" | "browser.open_for_me" | "browser.sign_in" => Undo::Undoable,
                _ => Undo::Irreversible,
            },
        })
    }
}

/// A tool's declaration of its approval view: its action in words, where in
/// the input its connection and fields are (JSON pointers, the first present
/// one shown), and whether it can be undone. [`ViewSpec::render`] turns one
/// into a call's [`ApprovalView`], so a tool declares it and writes no code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewSpec {
    pub one: &'static str,
    pub many: &'static str,
    pub service: &'static str,
    pub connection: &'static [&'static str],
    pub fields: &'static [FieldSpec],
    pub undo: Undo,
}

/// Where one field of a declared view is in a call's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpec {
    pub label: &'static str,
    pub kind: FieldKind,
    pub at: &'static [&'static str],
}

impl FieldSpec {
    pub const fn new(label: &'static str, kind: FieldKind, at: &'static [&'static str]) -> Self {
        Self { label, kind, at }
    }
}

impl ViewSpec {
    /// The view of a call with `input`.
    pub fn render(&self, input: &Value) -> ApprovalView {
        let at = |pointers: &[&str]| {
            pointers
                .iter()
                .find_map(|pointer| input.pointer(pointer).and_then(shown))
        };
        ApprovalView {
            action: ActionWords::new(self.one, self.many, self.service),
            connection: at(self.connection),
            fields: self
                .fields
                .iter()
                .filter_map(|field| Some(ViewField::new(field.label, &at(field.at)?, field.kind)))
                .collect(),
            undo: self.undo,
        }
    }
}

/// The approval view of a call of `tool_name` with `input`: the tool's own;
/// else, for a tool that works on this computer, what it does there
/// ([`ApprovalView::of_effect`]); else one described from its schema (from
/// its name alone when no tool of that name is registered).
pub fn approval_view(tools: &ToolRegistry, tool_name: &str, input: &Value) -> ApprovalView {
    let Some(tool) = tools.get(tool_name) else {
        return ApprovalView::from_schema(tool_name, "", &Value::Null, input);
    };
    let on_this_computer = tool_name
        .split_once('.')
        .is_some_and(|(namespace, _)| COMPUTER_NAMESPACES.contains(&namespace));
    tool.approval_view(input)
        .or_else(|| {
            on_this_computer
                .then(|| tool.effect(input))
                .and_then(|effect| ApprovalView::of_effect(tool_name, &effect, input))
        })
        .unwrap_or_else(|| {
            ApprovalView::from_schema(tool_name, tool.description(), &tool.input_schema(), input)
        })
}

/// The view of a call of `tool_name` with `input` that a person may trust
/// for the day, when it is one: its tool declares it itself and declares it
/// [`Undo::Undoable`], the call works on neither this computer nor a browser,
/// it isn't asked about every time
/// ([`asks_every_call`](super::dispatch::asks_every_call): it moves money or
/// its tool demands approval of each call) and it deletes nothing. A view
/// described from a tool's schema, and so every MCP or plugin tool's, never
/// is.
pub fn trustable_view(
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> Option<ApprovalView> {
    let acts_here = tool_name.split_once('.').is_some_and(|(namespace, _)| {
        COMPUTER_NAMESPACES.contains(&namespace) || namespace == "browser"
    });
    let held = acts_here
        || super::dispatch::asks_every_call(tools, tool_name, input)
        || workforce_policy::rules::is_destructive(tool_name);
    tools
        .get(tool_name)
        .filter(|_| !held)
        .and_then(|tool| tool.approval_view(input))
        .filter(|view| view.undo == Undo::Undoable)
}

/// The namespaces whose tools work on this computer, each saying what a
/// call does there without side effects ([`super::Tool::effect`]).
const COMPUTER_NAMESPACES: &[&str] = &["filesystem", "exec", "code", "coding"];

/// Keys whose value names what a call acts on.
const NAMING_KEYS: &[&str] = &["name", "title", "subject", "summary"];

/// Keys whose value is the connection a call acts through.
const CONNECTION_KEYS: &[&str] = &["workspace", "connection", "account", "instance"];

/// Services whose names are not their namespace in title case.
const SERVICE_NAMES: &[(&str, &str)] = &[
    ("freeagent", "FreeAgent"),
    ("github", "GitHub"),
    ("hubspot", "HubSpot"),
    ("gmail", "Gmail"),
    ("gdrive", "Google Drive"),
    ("gcal", "Google Calendar"),
    ("sendgrid", "SendGrid"),
    ("elevenlabs", "ElevenLabs"),
    ("fish_audio", "Fish Audio"),
    ("aws", "AWS"),
];

/// Words that say what a tool does, as they lead its action.
const VERBS: &[&str] = &[
    "add",
    "approve",
    "archive",
    "assign",
    "attach",
    "cancel",
    "close",
    "comment",
    "complete",
    "create",
    "delete",
    "destroy",
    "draft",
    "duplicate",
    "edit",
    "explain",
    "forward",
    "invite",
    "link",
    "mark",
    "merge",
    "move",
    "open",
    "pay",
    "pin",
    "post",
    "publish",
    "react",
    "remove",
    "rename",
    "reopen",
    "reply",
    "restore",
    "run",
    "send",
    "set",
    "start",
    "stop",
    "transfer",
    "transition",
    "trash",
    "unpin",
    "update",
    "upload",
    "write",
];

fn capped(value: &str) -> String {
    match value.char_indices().nth(VALUE_CAP) {
        Some((at, _)) => format!("{}…", &value[..at]),
        None => value.to_string(),
    }
}

fn last_segment(value: &str) -> String {
    value
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .map_or_else(|| capped(value), capped)
}

fn is_id(key: &str) -> bool {
    key == "id" || key.ends_with("_id") || key.ends_with("Id") || key == "url"
}

fn humanised(key: &str) -> String {
    let words = key.replace(['_', '-', '.'], " ");
    let mut chars = words.trim().chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// A JSON value as a card shows it; `None` for nothing worth showing.
fn shown(value: &Value) -> Option<String> {
    let said = match value {
        Value::Null => return None,
        Value::String(s) => s.trim().to_string(),
        Value::Bool(true) => "yes".into(),
        Value::Bool(false) => "no".into(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => items
            .iter()
            .filter_map(shown)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(fields) => NAMING_KEYS
            .iter()
            .chain(&["label", "email", "id"])
            .find_map(|key| fields.get(*key).and_then(shown))
            .unwrap_or_else(|| value.to_string()),
    };
    (!said.is_empty()).then_some(said)
}

fn written_size(input: &Value) -> Option<String> {
    let bytes = ["content", "contents", "text", "data"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))?
        .len();
    Some(match bytes {
        b if b < 1024 => format!("{b} bytes"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
    })
}

/// The engine a coding session runs on: as its input names it, else as its
/// tool (`coding.claude`) does.
fn engine_of(tool_name: &str, input: &Value) -> Option<String> {
    input
        .get("engine")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| match tool_name.rsplit('.').next()? {
            "claude" | "claude_code" => Some("Claude Code".into()),
            "codex" => Some("Codex".into()),
            _ => None,
        })
}

fn service_of(namespace: &str) -> String {
    SERVICE_NAMES
        .iter()
        .find(|(ns, _)| *ns == namespace)
        .map_or_else(|| humanised(namespace), |(_, name)| name.to_string())
}

fn article(noun: &str) -> &'static str {
    match noun.chars().next() {
        Some(c) if "aeiou".contains(c.to_ascii_lowercase()) => "an",
        _ => "a",
    }
}

fn plural(noun: &str) -> String {
    let (head, last) = noun.rsplit_once(' ').map_or(("", noun), |(h, l)| (h, l));
    let last = match last {
        l if l.ends_with('s') || l.ends_with('x') || l.ends_with("ch") || l.ends_with("sh") => {
            format!("{l}es")
        }
        l if l.ends_with('y') && !l.ends_with("ay") && !l.ends_with("ey") && !l.ends_with("oy") => {
            format!("{}ies", &l[..l.len() - 1])
        }
        l => format!("{l}s"),
    };
    match head {
        "" => last,
        head => format!("{head} {last}"),
    }
}

/// The action of a tool named `name` (`linear.issue_update`, or an MCP
/// server's `mcp.notes.page_create`), in words: "update an issue" in
/// "Linear".
fn action_of(name: &str) -> ActionWords {
    let (namespace, rest) = match name.split_once('.') {
        Some(("mcp", served)) => served.split_once('.').unwrap_or(("", served)),
        split => split.unwrap_or(("", name)),
    };
    let words: Vec<&str> = rest
        .split(['_', '.', '-'])
        .filter(|w| !w.is_empty())
        .collect();
    let service = service_of(namespace);
    let verb = words.iter().position(|w| VERBS.contains(w));
    let (one, many) = match verb {
        Some(at) => {
            let noun = words
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != at)
                .map(|(_, w)| *w)
                .collect::<Vec<_>>()
                .join(" ");
            match noun.as_str() {
                "" => (words[at].to_string(), format!("{} {{n}} times", words[at])),
                noun => (
                    format!("{} {} {noun}", words[at], article(noun)),
                    format!("{} {{n}} {}", words[at], plural(noun)),
                ),
            }
        }
        None => {
            let said = words.join(" ");
            (format!("use {said}"), format!("use {said} {{n}} times"))
        }
    };
    ActionWords::new(one, many, service)
}

/// Whether a tool's calls can be taken back, by what its name and
/// description say it does.
fn undo_of(name: &str, description: &str) -> Undo {
    let said = format!("{name} {description}").to_lowercase();
    let words: Vec<&str> = said
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let says = |stems: &[&str]| words.iter().any(|w| stems.iter().any(|s| w.starts_with(s)));
    match () {
        _ if says(&["delete", "remove", "trash", "destroy"]) => Undo::Delete,
        _ if says(&["pay", "transfer"]) => Undo::Payment,
        _ if says(&["send", "reply", "forward", "publish", "post"]) => Undo::Irreversible,
        _ => Undo::Undoable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tool_that_says_nothing_is_described_from_its_name_and_schema() {
        let schema = json!({
            "properties": {
                "id": {}, "title": {}, "state": { "title": "Status" }, "workspace": {}
            },
            "required": ["title"],
        });
        let view = ApprovalView::from_schema(
            "linear.issue_update",
            "Change an issue.",
            &schema,
            &json!({ "id": "ISS-1", "title": "Fix it", "state": "Done", "workspace": "Acme" }),
        );
        assert_eq!(view.action.sentence(1), "update an issue in Linear");
        assert_eq!(view.action.sentence(3), "update 3 issues in Linear");
        assert_eq!(view.connection.as_deref(), Some("Acme"));
        assert_eq!(
            view.fields
                .iter()
                .map(|f| (f.label.as_str(), f.value.as_str()))
                .collect::<Vec<_>>(),
            [("Title", "Fix it"), ("Status", "Done")],
            "the required first, labelled by title, and no id beside a name"
        );
        assert_eq!(view.undo, Undo::Undoable);
    }

    #[test]
    fn an_id_is_shown_only_when_nothing_names_the_call() {
        let view = ApprovalView::from_schema(
            "github.issue_close",
            "",
            &Value::Null,
            &json!({ "issue_id": 42 }),
        );
        assert_eq!(view.fields[0].label, "Issue id");
        assert_eq!(view.fields[0].value, "42");
        assert_eq!(view.action.one, "close an issue");
        assert_eq!(view.action.service, "GitHub");
    }

    #[test]
    fn long_values_are_cut_and_commands_never_are() {
        let long = "x".repeat(300);
        let cut = ViewField::new("Body", &long, FieldKind::Text);
        assert_eq!(cut.value.chars().count(), VALUE_CAP + 1);
        assert!(cut.value.ends_with('…'));
        assert_eq!(
            ViewField::new("Command", &long, FieldKind::Full).value,
            long
        );
    }

    #[test]
    fn what_a_tool_says_it_does_decides_whether_it_can_be_undone() {
        let undo = |name: &str, description: &str| {
            ApprovalView::from_schema(name, description, &Value::Null, &json!({})).undo
        };
        assert_eq!(undo("jira.issue_delete", ""), Undo::Delete);
        assert_eq!(
            undo("files.clean", "Moves a file to the trash"),
            Undo::Delete
        );
        assert_eq!(undo("bank.payment_create", ""), Undo::Payment);
        assert_eq!(undo("mail.message", "Sends an email"), Undo::Irreversible);
        assert_eq!(
            undo("crm.contact_update", "Change a contact"),
            Undo::Undoable
        );
    }

    #[test]
    fn an_mcp_tool_is_described_from_its_name_alone() {
        let view = approval_view(
            &ToolRegistry::new(),
            "mcp.notes.page_create",
            &json!({ "name": "Plan", "token": "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789" }),
        );
        assert_eq!(view.action.sentence(2), "create 2 pages in Notes");
        assert!(
            view.fields
                .iter()
                .all(|f| !f.value.contains("abcdefghijklmnop")),
            "{view:?}"
        );
    }

    const EXPLAIN: ViewSpec = ViewSpec {
        one: "explain a bank transaction",
        many: "explain {n} bank transactions",
        service: "FreeAgent",
        connection: &["/workspace"],
        fields: &[
            FieldSpec::new("Date", FieldKind::Date, &["/e/dated_on"]),
            FieldSpec::new("Category", FieldKind::Ref, &["/e/category"]),
            FieldSpec::new("Amount", FieldKind::Amount, &["/e/gross_value"]),
        ],
        undo: Undo::Undoable,
    };

    #[test]
    fn a_declared_view_reads_each_field_where_it_says() {
        let view = EXPLAIN.render(&json!({
            "workspace": "Books Ltd",
            "e": { "dated_on": "2026-12-01", "category": "https://api.example/v2/categories/285", "gross_value": -12.5 }
        }));
        assert_eq!(view.connection.as_deref(), Some("Books Ltd"));
        assert_eq!(
            view.summary(),
            "Date: 2026-12-01 · Category: 285 · Amount: -12.5"
        );
        assert_eq!(EXPLAIN.render(&json!({})).fields, []);
    }

    #[test]
    fn what_a_call_does_to_this_computer_is_its_view() {
        let command = format!("rm -rf build && {}", "echo done; ".repeat(30).trim_end());
        let run = ApprovalView::of_effect(
            "exec.run",
            &Effect::Exec {
                command: command.clone(),
                cwd: Some("/work".into()),
            },
            &json!({}),
        )
        .unwrap();
        assert_eq!(run.fields[0].value, command, "the whole command");
        assert_eq!(run.fields[0].kind, FieldKind::Full);
        assert_eq!(run.undo, Undo::Irreversible);
        let delete = ApprovalView::of_effect(
            "filesystem.delete",
            &Effect::Delete {
                paths: vec!["/work/a.txt".into()],
            },
            &json!({}),
        )
        .unwrap();
        assert_eq!(delete.undo, Undo::Delete);
        assert_eq!(delete.action.sentence(1), "delete a file on your computer");
        let write = ApprovalView::of_effect(
            "filesystem.write",
            &Effect::Write {
                paths: vec!["/work/a.txt".into()],
            },
            &json!({ "content": "hello" }),
        )
        .unwrap();
        assert_eq!(write.summary(), "Path: /work/a.txt · Size: 5 bytes");
        let session = ApprovalView::of_effect(
            "coding.claude",
            &Effect::Session {
                cwd: Some("/work".into()),
            },
            &json!({}),
        )
        .unwrap();
        assert_eq!(session.summary(), "Folder: /work · Engine: Claude Code");
        assert!(ApprovalView::of_effect("memory.save", &Effect::None, &json!({})).is_none());
    }

    #[test]
    fn a_registered_command_is_shown_whole_through_the_registry() {
        let tools = ToolRegistry::new();
        tools.register(std::sync::Arc::new(super::super::exec::ExecCommand::new(
            30,
        )));
        let command = format!("cargo build && {}", "echo ok; ".repeat(40).trim_end());
        let view = approval_view(&tools, "exec.run", &json!({ "command": command }));
        assert_eq!(view.action.sentence(1), "run a command on your computer");
        assert_eq!(view.fields[0].value, command);
    }

    /// A tool `name` whose calls show as `view`, demanding approval of each
    /// when `demands`.
    struct Declared {
        name: &'static str,
        view: Option<ViewSpec>,
        demands: bool,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for Declared {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "Changes things"
        }
        fn input_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        async fn execute(&self, _input: Value) -> eyre::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult::success(json!({}), 0))
        }
        fn approval_requirement_for(&self, _input: &Value) -> Option<String> {
            self.demands.then(|| "always asked".to_string())
        }
        fn approval_view(&self, input: &Value) -> Option<ApprovalView> {
            self.view.map(|view| view.render(input))
        }
    }

    #[test]
    fn only_a_declared_undoable_view_may_be_trusted() {
        let tools = ToolRegistry::new();
        let declared = |name: &'static str, view: Option<ViewSpec>, demands: bool| {
            tools.register(std::sync::Arc::new(Declared {
                name,
                view,
                demands,
            }));
        };
        let deleting = ViewSpec {
            undo: Undo::Delete,
            ..EXPLAIN
        };
        declared("freeagent.explanation_create", Some(EXPLAIN), false);
        declared("notes.page_create", None, false);
        declared("freeagent.explanation_remove", Some(EXPLAIN), false);
        declared("freeagent.explanation_unexplain", Some(deleting), false);
        declared("freeagent.payment_create", Some(EXPLAIN), false);
        declared("freeagent.explanation_update", Some(EXPLAIN), true);
        declared("browser.navigate", Some(EXPLAIN), false);
        declared("filesystem.write_note", Some(EXPLAIN), false);
        let input = json!({ "workspace": "Books Ltd" });
        let trusted = |name| trustable_view(&tools, name, &input);
        assert_eq!(
            trusted("freeagent.explanation_create").and_then(|view| view.connection),
            Some("Books Ltd".to_string())
        );
        for held in [
            "notes.page_create",
            "mcp.notes.page_create",
            "freeagent.explanation_remove",
            "freeagent.explanation_unexplain",
            "freeagent.payment_create",
            "freeagent.explanation_update",
            "browser.navigate",
            "filesystem.write_note",
        ] {
            assert!(trusted(held).is_none(), "{held}");
        }
    }

    #[test]
    fn a_browser_call_is_shown_by_its_site_and_what_it_does_there() {
        let fill = ApprovalView::of_browser(
            "browser.fill",
            Some("https://shop.example"),
            &json!({ "selector": "#email", "value": "sam@example.com" }),
        )
        .unwrap();
        assert_eq!(fill.action.sentence(2), "fill in 2 fields in your browser");
        assert_eq!(fill.connection.as_deref(), Some("https://shop.example"));
        assert_eq!(fill.summary(), "Field: #email · Value: sam@example.com");
        assert_eq!(fill.undo, Undo::Irreversible);
        let open = ApprovalView::of_browser(
            "browser.navigate",
            Some("https://shop.example"),
            &json!({ "url": "https://shop.example/cart" }),
        )
        .unwrap();
        assert_eq!(open.undo, Undo::Undoable);
        assert!(ApprovalView::of_browser("browser.snapshot", None, &json!({})).is_none());
    }
}
