//! Which of the crew's calls each of a conversing boss's tools makes
//! (DW-868 §5.1), and the input it takes: the crew calls' own, under the
//! word that picks one.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{json, Map, Value};
use workforce_desk::update_write::EventKind;

use crate::boss::roundup::{Line, Written};

use super::super::{
    assignments, board, closing, digests, directives, find, github, inside, items, machines,
    notifications, plan, plan_conversing, preferences, rich, search, tickets, tools, watches,
};

/// What a tool's call is, as the crew does it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Call {
    /// It only reads, at every level.
    Read(&'static str, Value),
    /// The boss's own bookkeeping, or its words to the person: at every
    /// level, as it touches nothing of theirs.
    Own(&'static str, Value),
    /// It acts, as the boss's level, the person's switches and Desk's
    /// rules let it.
    Act(&'static str, Value),
    /// The sessions in scope, and the person's logins when asked.
    Sessions { logins: bool },
    /// Words of the boss's own for the person, in the thread of its DM
    /// named, or the DM ([`crate::boss::person::DM`]), and whether they
    /// finish what the person asked there in the turn.
    Tell {
        text: String,
        thread: Option<String>,
        /// What kind of report it is, when it isn't their answer.
        kind: Option<EventKind>,
        done: bool,
        /// The asks it answers, by their handles: none named, those of the
        /// turn.
        asks: Vec<String>,
        /// What it is about when it isn't their answer: an item's handle,
        /// or a session's id.
        about: Option<String>,
    },
    /// The boss's roundup, as it wrote it.
    Roundup(Written),
    /// The boss's reaction, an emoji, on the person's message, in the
    /// thread of its DM named, or the DM.
    React {
        emoji: String,
        thread: Option<String>,
    },
}

/// A tool, the word in its input that picks the crew call, and the crew
/// calls it picks between with what each is.
struct Routes {
    pick: &'static str,
    calls: &'static [(&'static str, &'static str, Kind)],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    Own,
    Act,
}

const CONTROL: Routes = Routes {
    pick: "action",
    calls: &[
        ("stop", "crew.stop", Kind::Act),
        ("interrupt", "crew.interrupt", Kind::Act),
        ("resume", "crew.resume", Kind::Act),
        ("restart", "crew.restart", Kind::Act),
        ("close", closing::TOOL, Kind::Act),
        ("set_mode", "crew.set_mode", Kind::Act),
        ("switch_login", tools::SWITCH_LOGIN, Kind::Act),
        ("release", "crew.release", Kind::Act),
    ],
};

const DECIDE: Routes = Routes {
    pick: "decision",
    calls: &[
        ("allow", "crew.approve", Kind::Act),
        ("deny", "crew.deny", Kind::Act),
    ],
};

const TICKET_EDIT: Routes = Routes {
    pick: "action",
    calls: &[
        ("create", tickets::CREATE, Kind::Act),
        ("edit", tickets::EDIT, Kind::Act),
        ("move", "crew.move_ticket", Kind::Act),
        ("assign", "crew.assign_ticket", Kind::Act),
        ("comment", tickets::COMMENT, Kind::Act),
        ("link", tickets::LINK, Kind::Act),
        ("delete", tickets::DELETE, Kind::Act),
        ("create_board", plan::BOARD_CREATE, Kind::Act),
    ],
};

const GITHUB: Routes = Routes {
    pick: "kind",
    calls: &[
        ("pr", github::PR, Kind::Read),
        ("run", github::CI, Kind::Read),
        ("branch", github::BRANCH, Kind::Read),
    ],
};

const MACHINES: Routes = Routes {
    pick: "action",
    calls: &[
        ("list", machines::MACHINES, Kind::Read),
        ("folders", machines::FOLDERS, Kind::Read),
        ("make_folder", machines::MAKE_FOLDER, Kind::Act),
        ("run", machines::RUN, Kind::Act),
    ],
};

const WATCH: Routes = Routes {
    pick: "action",
    calls: &[
        ("start", watches::WATCH, Kind::Own),
        ("list", watches::WATCHES, Kind::Own),
        ("end", watches::WATCHES, Kind::Own),
    ],
};

const ASSIGNMENTS: Routes = Routes {
    pick: "action",
    calls: &[
        ("list", assignments::LIST, Kind::Read),
        ("close", assignments::CLOSE, Kind::Own),
    ],
};

const PLAN: Routes = Routes {
    pick: "action",
    calls: &[
        ("read", board::NAME, Kind::Read),
        ("propose", plan::NAME, Kind::Act),
        ("update", plan::UPDATE, Kind::Act),
        ("finish", plan_conversing::FINISH, Kind::Act),
    ],
};

/// The routes of the tools that pick between crew calls by one word.
fn routes(tool: &str) -> Option<&'static Routes> {
    Some(match tool {
        plan_conversing::TOOL => &PLAN,
        assignments::LIST => &ASSIGNMENTS,
        "crew.control" => &CONTROL,
        "crew.decide" => &DECIDE,
        "crew.ticket_edit" => &TICKET_EDIT,
        "crew.github" => &GITHUB,
        "crew.machines" => &MACHINES,
        "crew.watch" => &WATCH,
        _ => return None,
    })
}

/// The crew calls `tool` makes: their inputs make up its own.
fn crew_calls(tool: &str) -> Vec<&'static str> {
    if let Some(r) = routes(tool) {
        return r.calls.iter().map(|(_, c, _)| *c).collect();
    }
    match tool {
        "crew.sessions" => vec!["crew.overview"],
        "crew.read" => vec![
            "crew.history",
            digests::NAME,
            inside::NAME,
            notifications::NAME,
            rich::NAME,
            search::NAME,
        ],
        "crew.start" => vec![
            "crew.start_session",
            "crew.assign_ticket",
            "crew.handoff",
            "crew.take_on",
        ],
        "crew.send" => vec!["crew.nudge"],
        "crew.tickets" => vec![tickets::READ, find::NAME],
        crate::boss::tools::ASK_PERSON => vec![items::ASK, items::OPEN, items::CLOSE],
        preferences::PREFERENCES => vec![
            preferences::PREFER,
            preferences::PREFERENCES,
            directives::NAME,
            super::super::cadence_tool::NAME,
            super::super::asks_in_tool::NAME,
            super::super::mutes::NAME,
        ],
        _ => Vec::new(),
    }
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// `input` with `key` set to `value`.
fn with(input: &Value, key: &str, value: Value) -> Value {
    let mut out = input.clone();
    if let Some(o) = out.as_object_mut() {
        o.insert(key.into(), value);
    }
    out
}

/// Whether `tool`'s `input` closes several sessions at once: named in
/// `session_ids`, or none named, every one its boss still has.
pub(crate) fn cleans_up(tool: &str, input: &Value) -> bool {
    tool == closing::TOOL && text(input, "session_id").is_none()
}

/// What the conversing boss's tool `tool` makes of `input`.
pub(crate) fn route(tool: &str, input: &Value) -> Result<Call, String> {
    if let Some(r) = routes(tool) {
        let said = text(input, r.pick).unwrap_or_default();
        let (_, call, kind) = r
            .calls
            .iter()
            .find(|(word, _, _)| *word == said)
            .ok_or_else(|| {
                let words: Vec<&str> = r.calls.iter().map(|(w, _, _)| *w).collect();
                format!("Say {}: one of {}.", r.pick, words.join(", "))
            })?;
        let input = match (tool, said) {
            ("crew.watch", "list") => json!({}),
            ("crew.watch", "end") => json!({
                "end": text(input, "watch_id").ok_or("Say which watch: its watch_id from crew.watch list.")?
            }),
            // A plan's calls weigh every field they are given.
            (plan_conversing::TOOL, _) => {
                let mut out = input.clone();
                if let Some(o) = out.as_object_mut() {
                    o.remove(r.pick);
                }
                out
            }
            _ => input.clone(),
        };
        // Letting a held order go sends it to its session: an act of the
        // boss's, where a close Desk checks is its own bookkeeping.
        let kind = match *call == assignments::CLOSE && text(&input, "state") == Some("release") {
            true => Kind::Act,
            false => *kind,
        };
        return Ok(match kind {
            Kind::Read => Call::Read(call, input),
            Kind::Own => Call::Own(call, input),
            Kind::Act => Call::Act(call, input),
        });
    }
    Ok(match tool {
        "crew.sessions" => Call::Sessions {
            logins: input["logins"].as_bool().unwrap_or(false),
        },
        "crew.read" => match (
            input["rich_output"].as_bool(),
            input["notifications"].as_bool(),
            text(input, "facet"),
            text(input, "digest_id").is_some() || !input["turns"].is_null(),
        ) {
            (Some(true), _, _, _) => Call::Read(rich::NAME, input.clone()),
            (_, Some(true), _, _) => Call::Read(notifications::NAME, input.clone()),
            _ if text(input, "search").is_some() || text(input, "memory_ref").is_some() => {
                Call::Read(search::NAME, input.clone())
            }
            (_, _, Some(_), _) => Call::Read(inside::NAME, input.clone()),
            (_, _, _, true) => Call::Read(digests::NAME, input.clone()),
            _ => Call::Read("crew.history", input.clone()),
        },
        "crew.start" => match (
            text(input, "from"),
            text(input, "take_on"),
            text(input, "ticket"),
        ) {
            (Some(from), _, _) => Call::Act("crew.handoff", with(input, "session_id", json!(from))),
            (None, Some(s), _) => Call::Act("crew.take_on", with(input, "session_id", json!(s))),
            (None, None, Some(_)) => Call::Act(
                "crew.assign_ticket",
                with(
                    input,
                    "to",
                    json!({ "newSession": { "folder": input["folder"], "engine": input["engine"] } }),
                ),
            ),
            (None, None, None) => Call::Act("crew.start_session", input.clone()),
        },
        "crew.send" => match text(input, "kind") {
            Some("ask") => Call::Act(
                "crew.ask_session",
                with(input, "question", input["message"].clone()),
            ),
            None | Some("tell") => Call::Act("crew.nudge", input.clone()),
            Some(_) => return Err("Say kind: tell or ask.".into()),
        },
        "crew.tickets" => match text(input, "ticket") {
            Some(_) => Call::Read(tickets::READ, input.clone()),
            None => Call::Read(find::NAME, input.clone()),
        },
        crate::boss::tools::ASK_PERSON => match text(input, "action") {
            None | Some("ask") => Call::Own(items::ASK, input.clone()),
            Some("open") => Call::Own(items::OPEN, input.clone()),
            Some("settle") => Call::Own(items::CLOSE, input.clone()),
            Some(_) => return Err("Say action: ask, open or settle.".into()),
        },
        "crew.tell_person" => match text(input, "kind") {
            Some(ROUNDUP) => Call::Roundup(written(input)?),
            kind => Call::Tell {
                text: text(input, "text")
                    .ok_or("Say what to tell the person, in text.")?
                    .to_string(),
                thread: text(input, "thread").map(str::to_string),
                kind: kind.map(report_kind).transpose()?,
                done: input["done"].as_bool().unwrap_or(false),
                asks: named_asks(&input["ask"])?,
                about: text(input, "about").map(str::to_string),
            },
        },
        "crew.react" => Call::React {
            emoji: text(input, "emoji")
                .filter(|e| crate::boss::dm::is_emoji(e))
                .ok_or("Say one emoji to react with, like 👍.")?
                .to_string(),
            thread: text(input, "thread").map(str::to_string),
        },
        preferences::PREFERENCES => preference_call(input)?,
        _ => return Err(format!("{tool} isn't one of your tools.")),
    })
}

/// The handles `ask` names: one, or a list of them.
fn named_asks(ask: &Value) -> Result<Vec<String>, String> {
    const SAY: &str =
        "Say ask as the handle of the person's message it answers, or a list of them.";
    let handle = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_string)
            .ok_or_else(|| SAY.to_string())
    };
    match ask {
        Value::Null => Ok(Vec::new()),
        Value::Array(all) => all.iter().map(handle).collect(),
        one => handle(one).map(|h| vec![h]),
    }
}

/// The kinds of report a boss's word may be.
const REPORT_KINDS: [&str; 4] = ["problem", "finished", "progress", "routine"];
/// The kind of a tell that is the boss's roundup.
const ROUNDUP: &str = "roundup";

/// The roundup `input` writes: the one its notice named, its headline, and
/// a line a session with the held items and notices each covers.
fn written(input: &Value) -> Result<Written, String> {
    let line = |l: &Value| {
        Some(Line {
            session: text(l, "session_id").map(str::to_string),
            text: text(l, "text")?.to_string(),
            covers: l["covers"]
                .as_array()
                .map(|c| {
                    c.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        })
    };
    Ok(Written {
        slot: text(input, ROUNDUP)
            .ok_or("Say which roundup, in roundup, as its notice names it.")?
            .to_string(),
        headline: text(input, "text")
            .ok_or("Say the roundup's headline, in text.")?
            .to_string(),
        lines: input["sessions"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(line)
            .collect::<Option<_>>()
            .ok_or("Say each line of sessions in its text.")?,
    })
}

/// The kind of report `kind` names.
fn report_kind(kind: &str) -> Result<EventKind, String> {
    match kind.trim() {
        "problem" => Ok(EventKind::Problem),
        "finished" => Ok(EventKind::Finished),
        "progress" => Ok(EventKind::Progress),
        "routine" => Ok(EventKind::Routine),
        _ => Err(format!(
            "Say kind: {}; what needs the person goes in crew.ask_person.",
            REPORT_KINDS.join(", ")
        )),
    }
}

/// `crew.preferences`: what the person keeps for the boss (`of`), listed
/// at every level, or changed only by the person. Where an agent's asks
/// open is the boss's own call either way: it reads at every level, and
/// changes only on the person's own word this turn; so do their mutes.
fn preference_call(input: &Value) -> Result<Call, String> {
    let action = text(input, "action").unwrap_or("list");
    let call = match (text(input, "of").unwrap_or("preferences"), action) {
        ("preferences", "add") => preferences::PREFER,
        ("preferences", _) => preferences::PREFERENCES,
        ("directives", _) => directives::NAME,
        ("updates", _) => super::super::cadence_tool::NAME,
        ("approvals", _) => super::super::asks_in_tool::NAME,
        ("mutes", _) => super::super::mutes::NAME,
        _ => {
            return Err("Say of: preferences, directives, updates, approvals or mutes.".into());
        }
    };
    let lists = match call {
        super::super::cadence_tool::NAME => super::super::cadence_tool::looks_only(input),
        super::super::asks_in_tool::NAME | super::super::mutes::NAME => true,
        _ => action == "list",
    };
    Ok(match lists {
        true => Call::Own(call, input.clone()),
        false => Call::Act(call, input.clone()),
    })
}

/// What the acting crew call `call` does, in the person's words: never the
/// call's own name.
pub(crate) fn plainly(call: &str) -> &'static str {
    match call {
        "crew.start_session" => "start a session",
        "crew.handoff" => "hand a session's work to another engine",
        "crew.take_on" => "take on a session the person runs",
        "crew.assign_ticket" => "hand out a ticket",
        "crew.nudge" => "send a session a message",
        "crew.ask_session" => "ask a session a question",
        "crew.stop" => "stop a session",
        "crew.interrupt" => "interrupt a session's turn",
        "crew.resume" => "resume a session",
        "crew.restart" => "restart a session",
        closing::TOOL => "close a session",
        "crew.set_mode" => "change a session's mode",
        tools::SWITCH_LOGIN => "switch a session's login",
        "crew.release" => "let the person run a session on their own",
        "crew.approve" => "allow a session's request",
        "crew.deny" => "deny a session's request",
        tickets::CREATE => "create a ticket",
        tickets::EDIT => "edit a ticket",
        "crew.move_ticket" => "move a ticket",
        tickets::COMMENT => "comment on a ticket",
        tickets::LINK => "link tickets",
        tickets::DELETE => "delete a ticket",
        plan::BOARD_CREATE => "create a board",
        plan::NAME => "make a Desk plan",
        plan::UPDATE => "change a Desk plan",
        plan_conversing::FINISH => "finish a Desk plan",
        machines::MAKE_FOLDER => "make a folder on a machine",
        machines::RUN => "run a check on a machine",
        assignments::CLOSE => "let a held job go to its new holder",
        preferences::PREFER => "add to the person's preferences",
        directives::NAME => "change the person's directives",
        super::super::cadence_tool::NAME => "change how the person's updates come",
        _ => "act on the person's crew",
    }
}

/// The input `tool` takes: the word that picks its crew call, and every
/// field the calls it picks between take.
pub(crate) fn schema(tool: &str, engines: impl Fn() -> Vec<&'static str>) -> Value {
    schema_served(tool, engines, |_| true)
}

/// [`schema`], with the fields only of the crew calls `served` serves, and
/// of the boss's own bookkeeping: a field of any other would be one its
/// boss can do nothing with.
pub(crate) fn schema_served(
    tool: &str,
    engines: impl Fn() -> Vec<&'static str>,
    served: impl Fn(&str) -> bool,
) -> Value {
    let own = |call: &str| {
        routes(tool).is_some_and(|r| {
            r.calls
                .iter()
                .any(|(_, c, k)| *c == call && *k == Kind::Own)
        })
    };
    let one = crew_calls(tool).len() == 1;
    let calls: Vec<Value> = crew_calls(tool)
        .into_iter()
        .filter(|call| own(call) || served(call))
        .map(|call| match call {
            watches::WATCH | watches::WATCHES => crate::boss::watch::schema(call),
            _ => tools::schema(call, &engines),
        })
        .collect();
    let mut properties = Map::new();
    for p in calls.iter().filter_map(|s| s["properties"].as_object()) {
        for (k, v) in p {
            properties.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    for k in classic_only(tool) {
        properties.remove(*k);
    }
    for (k, v) in own_fields(tool) {
        properties.insert(k.into(), v);
    }
    let mut properties = Value::Object(properties);
    all_in_its_words(&mut properties);
    let required: Vec<Value> = match (routes(tool), calls.as_slice()) {
        (Some(r), _) => {
            let acts = r.calls.iter().all(|(_, _, k)| *k == Kind::Act);
            std::iter::once(r.pick)
                .chain(acts.then_some("reason"))
                .map(Value::from)
                .collect()
        }
        (None, [call]) if one && tool != "crew.sessions" => {
            call["required"].as_array().cloned().unwrap_or_default()
        }
        (None, _) => required_of(tool).iter().map(|f| Value::from(*f)).collect(),
    };
    json!({ "type": "object", "properties": properties, "required": required })
}

fn required_of(tool: &str) -> &'static [&'static str] {
    match tool {
        "crew.start" => &["reason"],
        "crew.tell_person" => &["text"],
        "crew.react" => &["emoji"],
        _ => &[],
    }
}

/// The fields of `tool`'s crew calls only a classic boss takes: one
/// conversation asks at every level.
fn classic_only(tool: &str) -> &'static [&'static str] {
    match tool {
        "crew.ask_person" => &["cant_decide"],
        _ => &[],
    }
}

/// The tools whose answers speak in the crew calls' names, of Desk plans or
/// of the boss's assignments: read in the conversing boss's own
/// ([`all_in_its_words`]). Every tool's input and refusals are.
pub(crate) const REWORDED: [&str; 4] = [
    plan_conversing::TOOL,
    "crew.ask_person",
    "crew.ticket_edit",
    assignments::LIST,
];

/// `text`, written with the crew calls' names, in the words of a conversing
/// boss's tools: each call named as the tool, and the word in it, that
/// makes it. A name of one of its tools, or no tool of its makes, stays as
/// it is.
pub(crate) fn in_its_words(text: &str) -> Cow<'_, str> {
    static CALL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"crew\.[a-z_]+").expect("a crew call's name"));
    CALL.replace_all(text, |c: &Captures| {
        its_name(&c[0]).unwrap_or_else(|| c[0].to_string())
    })
}

/// [`in_its_words`], for every string in `v`.
pub(crate) fn all_in_its_words(v: &mut Value) {
    match v {
        Value::String(s) => {
            if let Cow::Owned(said) = in_its_words(s) {
                *s = said;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(all_in_its_words),
        Value::Object(o) => o.values_mut().for_each(all_in_its_words),
        _ => {}
    }
}

/// The conversing boss's tool that makes the crew call `call`, with the
/// word that picks it there.
fn its_name(call: &str) -> Option<String> {
    let names = crate::boss::tools::NAMES;
    if names.contains(&call) {
        return None;
    }
    // Made by a tool that picks its call by more than one word.
    match call {
        tools::LOGINS => return Some("crew.sessions (logins true)".into()),
        directives::NAME => return Some("crew.preferences (of directives)".into()),
        "crew.ask_session" => return Some("crew.send (kind ask)".into()),
        "crew.account" | "crew.activity" => return Some("crew.read".into()),
        _ => {}
    }
    names.iter().find_map(|tool| match routes(tool) {
        Some(r) => r
            .calls
            .iter()
            .find(|(_, c, _)| *c == call)
            .map(|(word, _, _)| format!("{tool} ({} {word})", r.pick)),
        None => crew_calls(tool).contains(&call).then(|| tool.to_string()),
    })
}

/// Where the boss's words to the person go: the thread their words came
/// from, or the DM.
fn answered_in() -> (&'static str, Value) {
    (
        "thread",
        json!({ "type": "string", "description": "Where to answer: a thread their words this turn came from, by the id their words name, or dm. By default, where they asked what ask names, else where they wrote last" }),
    )
}

/// The fields `tool` takes of its own, beyond its crew calls'.
fn own_fields(tool: &str) -> Vec<(&'static str, Value)> {
    let picked = |r: &Routes, about: &str| {
        let words: Vec<&str> = r.calls.iter().map(|(w, _, _)| *w).collect();
        (
            r.pick,
            json!({ "type": "string", "enum": words, "description": about }),
        )
    };
    match tool {
        "crew.control" => vec![
            picked(&CONTROL, "what to do"),
            (
                "session_ids",
                json!({ "type": "array", "items": { "type": "string" }, "description": "close: several sessions at once. With neither this nor session_id, and person_asked, every session you run but those asking the person something, here and on the person's machines" }),
            ),
        ],
        "crew.ask_person" => vec![(
            "action",
            json!({ "type": "string", "enum": ["ask", "open", "settle"], "description": "ask (default) puts a question to the person; open lists what you asked that is still open, with item ids; settle closes one (item_id) once they answered it anywhere (answer, in their words) or it no longer applies (why)" }),
        )],
        "crew.read" => vec![
            (
                "notifications",
                json!({ "type": "boolean", "description": "Read the person's notifications and reminders instead, newest first: agent_id gives one agent's, older_than reads on" }),
            ),
            (
                "rich_output",
                json!({ "type": "boolean", "description": "Read instead the exact syntax and examples of the rich blocks this chat draws, before you write one" }),
            ),
        ],
        "crew.sessions" => vec![(
            "logins",
            json!({ "type": "boolean", "description": "Also the person's logins (engine accounts), each with what runs on it" }),
        )],
        "crew.start" => vec![
            (
                "name",
                json!({ "type": "string", "description": "A short name for the work in plain words, at most 60 characters: the session's, and the person's request it is for when that has none yet, which it then needs" }),
            ),
            (
                "ticket",
                json!({ "type": "string", "description": "A ready ticket to start the session for (its key, like ACM-12): it moves to Doing" }),
            ),
            (
                "from",
                json!({ "type": "string", "description": "A session whose work to continue in another engine (with engine)" }),
            ),
            (
                "take_on",
                json!({ "type": "string", "description": "A session the person runs, to run for them from now on" }),
            ),
        ],
        "crew.send" => vec![
            (
                "kind",
                json!({ "type": "string", "enum": ["tell", "ask"], "description": "tell (default) or ask: a question it answers on its line" }),
            ),
            (
                "urgent",
                json!({ "type": "boolean", "description": "It gets it now, with its next step, not when its turn ends" }),
            ),
        ],
        "crew.decide" => vec![
            picked(&DECIDE, "allow or deny"),
            (
                "always",
                json!({ "type": "boolean", "description": "allow: what is like it too, for the rest of the session, where its engine offers that" }),
            ),
        ],
        "crew.watch" => vec![
            picked(&WATCH, "start a wait, list yours, or end one"),
            (
                "watch_id",
                json!({ "type": "string", "description": "end: the watch, by its id from list" }),
            ),
        ],
        "crew.tell_person" => vec![
            (
                "text",
                json!({ "type": "string", "description": "What to tell them, in your own words" }),
            ),
            answered_in(),
            (
                "kind",
                json!({ "type": "string", "enum": REPORT_KINDS.iter().chain([&ROUNDUP]).collect::<Vec<_>>(), "description": "What it is when it isn't your answer to what they wrote: problem, finished, progress (the default) or routine. Their settings send it now, hold it for the roundup, or keep it. roundup: the roundup a notice asked you for, text its headline alone: one short sentence, no markdown, links or lists" }),
            ),
            (
                ROUNDUP,
                json!({ "type": "string", "description": "kind roundup: which, as its notice names it" }),
            ),
            (
                "sessions",
                json!({ "type": "array", "description": "kind roundup: one line a session, saying what happened in plain words", "items": { "type": "object", "properties": { "session_id": { "type": "string" }, "text": { "type": "string" }, "covers": { "type": "array", "items": { "type": "string" }, "description": "The held items (h…) and notices (a…) it covers" } }, "required": ["text"] } }),
            ),
            (
                "about",
                json!({ "type": "string", "description": "What it is about when it isn't your answer to what they wrote: the work item's handle, or the session's id (machine/id on a machine); one of their requests makes it your answer to it. Needed then, but for a problem, what needs them or what stopped that is about nothing to name: the hub names it to them as their work and session. Say it in their terms: never helper, Watch, notice or a handle" }),
            ),
            (
                "done",
                json!({ "type": "boolean", "description": "true when this finishes what they asked you in this turn, where it is told: their asks given in it there close as answered, those named in ask alone when it names any. Leave it out while the work goes on" }),
            ),
            (
                "ask",
                json!({ "description": "The handle of the person's message this answers, or a list of them: needed with done when several of theirs are open in this turn. A helper's tell answers its own request unless it names others; with done it names them when it holds several", "oneOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] }),
            ),
        ],
        "crew.react" => vec![
            (
                "emoji",
                json!({ "type": "string", "description": "One emoji, like 👍" }),
            ),
            answered_in(),
        ],
        plan_conversing::TOOL => vec![
            picked(&PLAN, "read your plans, or one with plan_id; propose a new one; update one of yours; or finish one whose tickets are all settled while its goal isn't read met, or one from before your conversation began with nothing left to do"),
            (
                "plan_id",
                json!({ "type": "string", "description": "The plan: read its tickets (with briefs), update it, or finish it" }),
            ),
            (
                "summary",
                json!({ "type": "string", "description": format!("finish: your {}", plan_conversing::FINISH_SUMMARY) }),
            ),
            ("tickets", {
                let mut tickets = plan::schema()["properties"]["tickets"].clone();
                tickets["description"] = json!("propose: the plan's tickets in order. update: every ticket it is to have, in order, each it has by its id or key (leave both out to add one); not with tickets_edit");
                tickets
            }),
            (
                "board",
                json!({ "type": "string", "description": "A board of yours by its prefix, like ACM. propose: where its tickets go (its group's board when not said). update: moves the whole plan there, each ticket re-filed under a new key" }),
            ),
            (
                "group",
                json!({ "type": "string", "description": "A sidebar group, by name, or Ungrouped. propose: where its sessions start (Desk picks one when not said). update: moves the plan there at once, its running sessions too; not with board" }),
            ),
            (
                "machine",
                json!({ "type": "string", "description": "The machine its tickets run on, like devbox, with that machine's own folder paths. propose: for every ticket that doesn't say. update: for new tickets only" }),
            ),
            (
                "model",
                json!({ "type": "string", "description": "The model its sessions run, only when the person named one. propose: for every ticket that doesn't say. update: for new tickets only" }),
            ),
        ],
        preferences::PREFERENCES => vec![(
            "of",
            json!({ "type": "string", "enum": ["preferences", "directives", "updates", "approvals", "mutes"], "description": "preferences (default), directives, how and when you update them, where an agent's approval requests from its jobs and monitors open, or the sessions and projects they muted" }),
        )],
        _ => routes(tool)
            .map(|r| vec![picked(r, "what to do")])
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests;
