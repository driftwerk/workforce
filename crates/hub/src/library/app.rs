//! An app: a widget with actions the person runs with a click. An action
//! calls one tool of the app's agent with arguments bound from the row they
//! clicked, the rows they picked in a table part, or a form they filled in,
//! and may name the call that puts it back. Templates only put those values
//! into strings: `{row.k}`, `{form.k}`, and in an undo `{result.k}`, the
//! action's own answer. `validate` accepts, normalises and refuses exactly
//! as `validateApp` in `@workforce/rich` does, which `fixtures/apps` holds
//! it to.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};
use workforce_agent::tools::registry::ToolRegistry;
use workforce_wasm_runtime::manifest::is_denied_family;

use super::feed::library_unread;
use super::widget::{self, View, WidgetSpec};
use super::{Call, Kind, LibraryStore};

pub const MAX_ACTIONS: usize = 12;
/// The most rows one click acts on.
pub const MAX_PICKED: usize = 100;
pub const MAX_FORM_FIELDS: usize = 64;
const MAX_TOOL: usize = 128;
const FORM_FIELD_TYPES: [&str; 9] = [
    "text", "textarea", "email", "number", "date", "select", "checkbox", "radio", "hidden",
];

static HOLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{(row|form|result)\.([A-Za-z0-9_]{1,64})\}").expect("a valid pattern")
});

/// What an action's templates bind to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Binds {
    None,
    Row,
    Picked,
    Form,
}

impl Binds {
    const ALL: [Self; 4] = [Self::None, Self::Row, Self::Picked, Self::Form];

    const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Row => "row",
            Self::Picked => "picked",
            Self::Form => "form",
        }
    }

    const fn rows(self) -> bool {
        matches!(self, Self::Row | Self::Picked)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Action {
    pub name: String,
    pub label: String,
    pub tool: String,
    #[serde(rename = "for")]
    pub binds: Binds,
    /// The table part whose rows it binds, counted from 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<usize>,
    pub args: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo: Option<Call>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub form: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AppSpec {
    #[serde(flatten)]
    pub widget: WidgetSpec,
    pub actions: Vec<Action>,
}

impl AppSpec {
    pub fn action(&self, name: &str) -> Option<&Action> {
        self.actions.iter().find(|a| a.name == name)
    }
}

/// A template's holes, each as `(scope, key, its text)`.
fn holes(s: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    HOLE.captures_iter(s)
        .filter_map(|c| Some((c.get(1)?.as_str(), c.get(2)?.as_str(), c.get(0)?.as_str())))
}

/// Every hole in every string `value` holds.
fn all_holes(value: &Value) -> Vec<(String, String, String)> {
    match value {
        Value::String(s) => holes(s)
            .map(|(scope, key, text)| (scope.to_string(), key.to_string(), text.to_string()))
            .collect(),
        Value::Array(items) => items.iter().flat_map(all_holes).collect(),
        Value::Object(fields) => fields.values().flat_map(all_holes).collect(),
        _ => Vec::new(),
    }
}

fn number(v: &Value) -> Option<usize> {
    v.as_f64()
        .filter(|n| n.fract() == 0.0 && *n >= 1.0 && *n <= f64::from(u32::MAX))
        .and_then(|n| format!("{n:.0}").parse().ok())
}

fn tool_name(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|t| {
            (1..=MAX_TOOL).contains(&t.len())
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        })
        .map(str::to_string)
}

fn args_of(v: Option<&Value>) -> Option<Value> {
    match v {
        None | Some(Value::Null) => Some(Value::Object(Map::new())),
        Some(v @ Value::Object(_)) => Some(v.clone()),
        Some(_) => None,
    }
}

/// The table part an action binding rows names, counted from 1: the one
/// given, else the first.
fn table_part(
    at: &str,
    binds: Binds,
    given: Option<&Value>,
    widget: &WidgetSpec,
) -> Result<usize, String> {
    let is_table = |n: usize| {
        widget
            .parts
            .get(n - 1)
            .is_some_and(|p| matches!(p.view, View::Table { .. }))
    };
    match given {
        None | Some(Value::Null) => {
            (1..=widget.parts.len())
                .find(|n| is_table(*n))
                .ok_or_else(|| {
                    format!(
                        "{at}: a {} action needs a table part to take its rows from",
                        binds.as_str()
                    )
                })
        }
        Some(v) => {
            let n = number(v)
                .filter(|n| *n <= widget.parts.len())
                .ok_or_else(|| {
                    format!(
                        "{at}: \"part\" must be the number of one of its parts, 1 to {}",
                        widget.parts.len()
                    )
                })?;
            match is_table(n) {
                true => Ok(n),
                false => Err(format!(
                    "{at}: part {n} isn't a table, so it has no rows to pick"
                )),
            }
        }
    }
}

/// A form's field names, its shape checked.
fn form_fields(at: &str, given: Option<&Value>) -> Result<Vec<String>, String> {
    let fields = given
        .and_then(Value::as_object)
        .and_then(|f| f.get("fields"))
        .and_then(Value::as_array)
        .filter(|f| !f.is_empty())
        .ok_or_else(|| format!("{at} needs \"form\", the fields it asks for"))?;
    if fields.len() > MAX_FORM_FIELDS {
        return Err(format!(
            "{at}: a form asks for at most {MAX_FORM_FIELDS} fields"
        ));
    }
    fields
        .iter()
        .enumerate()
        .try_fold(Vec::new(), |mut names: Vec<String>, (i, field)| {
            let name = field.get("name").and_then(widget::key).ok_or_else(|| {
                format!(
                    "{at}: form field {} needs \"name\", letters, digits and _ only",
                    i + 1
                )
            })?;
            if !field
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| FORM_FIELD_TYPES.contains(&t))
            {
                return Err(format!(
                    "{at}: form field {}'s type must be one of {}",
                    i + 1,
                    FORM_FIELD_TYPES.join(", ")
                ));
            }
            if names.contains(&name) {
                return Err(format!("{at}: its form asks for \"{name}\" twice"));
            }
            names.push(name);
            Ok(names)
        })
}

/// Refuses the first hole (by its text) in `args` that this action can't
/// fill: a row with no rows, a field its form doesn't ask for, or a result
/// before there is one.
fn holes_ok(
    at: &str,
    binds: Binds,
    fields: &[String],
    args: &Value,
    in_undo: bool,
) -> Result<(), String> {
    let mut bad: Vec<(String, String)> = all_holes(args)
        .into_iter()
        .filter_map(|(scope, key, text)| {
            let why = match scope.as_str() {
                "row" if !binds.rows() => Some(format!(
                    "{at}: {text} needs a row, and this action isn't run on rows"
                )),
                "form" if !fields.contains(&key) => {
                    Some(format!("{at}: {text} isn't one of its form's fields"))
                }
                "result" if !in_undo => Some(format!(
                    "{at}: {text} can only be used in \"undo\", once the action has a result"
                )),
                _ => None,
            };
            why.map(|why| (text, why))
        })
        .collect();
    bad.sort();
    bad.into_iter().next().map_or(Ok(()), |(_, why)| Err(why))
}

fn action(
    index: usize,
    given: &Value,
    widget: &WidgetSpec,
    taken: &BTreeSet<String>,
) -> Result<Action, String> {
    let at = format!("action {}", index + 1);
    let fields = given
        .as_object()
        .ok_or_else(|| format!("{at} must be an object"))?;
    let name = fields
        .get("name")
        .and_then(widget::key)
        .ok_or_else(|| format!("{at} needs \"name\", letters, digits and _ only"))?;
    if taken.contains(&name) {
        return Err(format!("{at}: there's already an action called \"{name}\""));
    }
    let label = widget::label(fields.get("label"))
        .ok_or_else(|| format!("{at} needs \"label\", what its button says"))?;
    let tool = tool_name(fields.get("tool"))
        .ok_or_else(|| format!("{at} needs \"tool\", the name of the tool it runs"))?;
    let binds = match fields.get("for") {
        None | Some(Value::Null) => Binds::None,
        Some(v) => v
            .as_str()
            .and_then(|b| Binds::ALL.into_iter().find(|k| k.as_str() == b))
            .ok_or_else(|| {
                format!(
                    "{at}: \"for\" must be one of {}",
                    Binds::ALL.map(Binds::as_str).join(", ")
                )
            })?,
    };
    let part = match binds.rows() {
        true => Some(table_part(&at, binds, fields.get("part"), widget)?),
        false => None,
    };
    let (form, names) = match binds {
        Binds::Form => {
            let names = form_fields(&at, fields.get("form"))?;
            (fields.get("form").cloned(), names)
        }
        _ => (None, Vec::new()),
    };
    let args =
        args_of(fields.get("args")).ok_or_else(|| format!("{at}: \"args\" must be an object"))?;
    let undo = match fields.get("undo") {
        None | Some(Value::Null) => None,
        Some(undo) => {
            let tool = tool_name(undo.get("tool")).ok_or_else(|| {
                format!("{at}: \"undo\" needs \"tool\", the name of the tool that puts it back")
            })?;
            let args = args_of(undo.get("args"))
                .ok_or_else(|| format!("{at}: \"undo\"'s \"args\" must be an object"))?;
            Some(Call { tool, args })
        }
    };
    holes_ok(&at, binds, &names, &args, false)?;
    if let Some(undo) = &undo {
        holes_ok(&at, binds, &names, &undo.args, true)?;
    }
    Ok(Action {
        name,
        label,
        tool,
        binds,
        part,
        args,
        undo,
        form,
    })
}

/// `value` as an app, normalised, or why it can't be one.
pub fn validate(value: &Value) -> Result<AppSpec, String> {
    let widget = widget::validate(value)?;
    let actions = value
        .get("actions")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "an app needs \"actions\", at least one".to_string())?;
    if actions.len() > MAX_ACTIONS {
        return Err(format!("an app has at most {MAX_ACTIONS} actions"));
    }
    let actions =
        actions
            .iter()
            .enumerate()
            .try_fold(Vec::new(), |mut done: Vec<Action>, (i, given)| {
                let taken: BTreeSet<String> = done.iter().map(|a| a.name.clone()).collect();
                done.push(action(i, given, &widget, &taken)?);
                Ok::<_, String>(done)
            })?;
    Ok(AppSpec { widget, actions })
}

/// The values a click binds into an action's templates.
#[derive(Debug, Default, Clone, Copy)]
pub struct Bound<'a> {
    pub row: Option<&'a Map<String, Value>>,
    pub form: Option<&'a Map<String, Value>>,
    pub result: Option<&'a Value>,
}

impl Bound<'_> {
    fn value(&self, scope: &str, key: &str) -> Result<Value, String> {
        let found = match scope {
            "row" => self.row.and_then(|r| r.get(key)),
            "form" => self.form.and_then(|f| f.get(key)),
            _ => self.result.and_then(|r| r.get(key)),
        };
        found
            .cloned()
            .ok_or_else(|| format!("It needs {{{scope}.{key}}}, and the click didn't give it."))
    }
}

fn spoken(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn fill_text(s: &str, bound: &Bound<'_>) -> Result<Value, String> {
    let found: Vec<_> = HOLE.captures_iter(s).collect();
    match found.as_slice() {
        [only] if only.get(0).is_some_and(|m| m.as_str() == s) => bound.value(&only[1], &only[2]),
        _ => {
            let (mut text, mut from) = (String::with_capacity(s.len()), 0);
            for hole in &found {
                let whole = hole.get(0).ok_or_else(|| "a template hole".to_string())?;
                text.push_str(&s[from..whole.start()]);
                text.push_str(&spoken(&bound.value(&hole[1], &hole[2])?));
                from = whole.end();
            }
            text.push_str(&s[from..]);
            Ok(Value::String(text))
        }
    }
}

/// `template` with its holes filled from `bound`: a string that is one
/// hole alone takes the value as it is, any other has each value's text
/// put in its place.
pub fn fill(template: &Value, bound: &Bound<'_>) -> Result<Value, String> {
    match template {
        Value::String(s) => fill_text(s, bound),
        Value::Array(items) => items
            .iter()
            .map(|item| fill(item, bound))
            .collect::<Result<_, _>>()
            .map(Value::Array),
        Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| Ok((k.clone(), fill(v, bound)?)))
            .collect::<Result<_, String>>()
            .map(Value::Object),
        other => Ok(other.clone()),
    }
}

/// The rows a click on `action` acts on: none, the one row clicked, or the
/// rows picked; why not, in plain words.
pub fn rows_for<'a>(
    action: &Action,
    rows: &'a [Map<String, Value>],
) -> Result<Vec<Option<&'a Map<String, Value>>>, String> {
    match (action.binds, rows.len()) {
        (Binds::None | Binds::Form, _) => Ok(vec![None]),
        (Binds::Row, 1) => Ok(vec![rows.first()]),
        (Binds::Row, _) => Err(format!("\"{}\" is run on one row at a time.", action.label)),
        (Binds::Picked, 0) => Err("Pick at least one row first.".to_string()),
        (Binds::Picked, n) if n > MAX_PICKED => {
            Err(format!("Pick at most {MAX_PICKED} rows at a time."))
        }
        (Binds::Picked, _) => Ok(rows.iter().map(Some).collect()),
    }
}

/// Why `tool` can't be an app's action, if it can't: it is the Library's
/// own, in a family no click may reach, or not one the agent has or can
/// load.
pub fn actionable(tools: &ToolRegistry, tool: &str) -> Result<(), String> {
    if tool.starts_with("library.") {
        return Err(format!(
            "An app's action can't run {tool}: the Library is changed by agents, not by its apps."
        ));
    }
    if is_denied_family(tool) {
        return Err(format!(
            "An app can't run {tool}: the hub's admin, vault and execution tools stay out of reach \
             of a click."
        ));
    }
    match tools.get(tool).is_some() || crate::skill_loader::skill_of_tool(tool).is_some() {
        true => Ok(()),
        false => Err(format!(
            "This agent has no tool called {tool}, so an app's action can't run it. Connect it \
             first, or choose one of the agent's tools."
        )),
    }
}

/// Checks `app`, saved by `owner` with `tools`, against what its feeds and
/// its agent are now: its widget as [`widget::checked`] does, every column
/// an action binds from a row given by that part's feed, and every tool it
/// runs one the agent may run from a click. What it says back is for the
/// feeds whose columns aren't known yet.
pub async fn checked(
    store: &dyn LibraryStore,
    tools: &ToolRegistry,
    owner: &str,
    app: &AppSpec,
    shared: bool,
) -> Result<Vec<String>, String> {
    let unknown = widget::checked(store, owner, &app.widget, shared).await?;
    app.actions
        .iter()
        .flat_map(|a| {
            std::iter::once(a.tool.as_str()).chain(a.undo.as_ref().map(|u| u.tool.as_str()))
        })
        .try_for_each(|tool| actionable(tools, tool))?;
    let feeds = app.widget.feeds();
    let found = store.live(&feeds).await.map_err(|e| library_unread(&e))?;
    let kept = store
        .snapshots(&feeds)
        .await
        .map_err(|e| library_unread(&e))?;
    app.actions
        .iter()
        .filter_map(|a| Some((a, app.widget.parts.get(a.part? - 1)?)))
        .try_for_each(|(action, part)| {
            let Some((feed, spec)) = found
                .iter()
                .find(|(e, _)| e.id == part.feed && e.kind == Kind::Feed)
            else {
                return Ok(());
            };
            let Some(columns) = widget::schema(feed, spec, kept.iter().find(|s| s.feed == feed.id))
            else {
                return Ok(());
            };
            let bound = all_holes(&action.args)
                .into_iter()
                .chain(action.undo.iter().flat_map(|u| all_holes(&u.args)));
            match bound
                .filter(|(scope, _, _)| scope == "row")
                .find(|(_, key, _)| !columns.contains(key))
            {
                Some((_, key, _)) => Err(format!(
                    "\"{}\" binds the column '{key}', which \"{}\" doesn't give. It gives {}.",
                    action.label,
                    feed.name,
                    columns.join(", ")
                )),
                None => Ok(()),
            }
        })?;
    Ok(unknown)
}
