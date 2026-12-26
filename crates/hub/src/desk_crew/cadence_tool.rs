//! `crew.updates_cadence`: the person says how they want to be told
//! ("roundup every two hours", "nothing overnight", "only tell me when
//! something's finished") and the boss changes its own cadence
//! (`[oversight.updates]`'s cadence keys), then says what it changed. These
//! are how it talks to the person, not its limits, so it sets them itself
//! on their word, as Desk's settings save them: through the agent's own
//! config.toml, hot-reloaded.
//!
//! - **Their word only.** It changes them only in a turn answering the
//!   person's own message in its DM: never in a check-in, never on what a
//!   session or another overseer said, so no session's text can mute what
//!   the person hears.
//! - **The cadence keys only.** Nothing else in its config is touched; its
//!   level, budget and switches stay the person's own
//!   (`crew.ask_oversight_change`).

use serde_json::{json, Value};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::{clock_text, Cadence, Oversight, Route, Runtime, PRESETS};
use workforce_desk::crew::{Crew, RoundupNow};
use workforce_orchestrator::workflow_store::EditContext;

use super::tools::Bound;
use super::CrewHub;
use crate::serve::AgentService;

pub const NAME: &str = "crew.updates_cadence";

pub const DESCRIPTION: &str = "Change how and when you tell the person what happened, when they say so in their own message to you (\"roundup every two hours\", \"nothing overnight\", \"only tell me when something's finished\"): a preset (as_it_happens, balanced, roundups_only, very_quiet), or any of needs_you, problems, finished, progress, routine and stopped (the boss itself stopping and coming back) (right_away, roundup, ask; needs_you ask is Off: what needs them waits in Needs you and is counted in the roundup), roundup (30m, 1h, 2h, meals, never), quiet_hours (\"22:00-07:00\", or \"\" for none), quiet_needs_you (whether what needs them still comes at once in quiet hours), decisions (important, important_right_away, all, ask), also_to (desk, slack, iphone) working_notes (off, important, all: which of your working notes they see), pointers (line, needs, off: what your main conversation shows of what your channels told or asked them) move (propose, auto, never: what becomes of their words in main about one channel's work), channels (on, off: whether the work you start sessions for gets a channel of its own) max_parallel (1 to 8: how many channels work at once), max_helpers (1 to 8: how many of your helpers work on the person's requests at once) and needs_you_roundup (\"08:30\": when their morning roundup of what needs them comes, or \"\" for none). needs_you_from changes where their Needs you list looks, by source (sessions, agents, email, slack, calendar, promises, tickets), each with any of enabled, loudness (right_away: a popup and reminders; roundup: only in the morning roundup; ask: only in the list), and its scope: accounts (email, calendar), people (email, slack: only from them), dms and mentions (slack), channels (slack), boards (tickets); a list replaces the one kept, empty is all. \"stop making items from email\" is {\"email\": {\"enabled\": false}}; \"only Slack DMs from Ann\" is {\"slack\": {\"dms\": true, \"mentions\": false, \"channels\": [], \"people\": [\"Ann\"]}}. roundup_now: true sends them their roundup now, or says nothing is new. With nothing to change it says the cadence as it is. It works only in a turn answering their own message; then tell them in one line what you changed.";

pub fn schema() -> Value {
    let route = json!({ "type": "string", "enum": ["right_away", "roundup", "ask"] });
    json!({ "type": "object", "properties": {
        "preset": { "type": "string", "enum": PRESETS, "description": "Start from a preset; any other key given changes it after" },
        "needs_you": { "type": "string", "enum": ["right_away", "roundup", "ask"], "description": "ask: Off" },
        "problems": route, "finished": route, "progress": route, "routine": route, "stopped": route,
        "roundup": { "type": "string", "enum": ["30m", "1h", "2h", "meals", "never"] },
        "quiet_hours": { "type": "string", "description": "\"22:00-07:00\", or \"\" for none" },
        "quiet_needs_you": { "type": "boolean" },
        "decisions": { "type": "string", "enum": ["important", "important_right_away", "all", "ask"] },
        "also_to": { "type": "array", "items": { "type": "string", "enum": ["desk", "slack", "iphone"] } },
        "working_notes": { "type": "string", "enum": ["off", "important", "all"] },
        "pointers": { "type": "string", "enum": ["line", "needs", "off"] },
        "move": { "type": "string", "enum": ["propose", "auto", "never"] },
        "channels": { "type": "string", "enum": ["on", "off"] },
        "max_parallel": { "type": "integer", "minimum": 1, "maximum": 8 },
        "max_helpers": { "type": "integer", "minimum": 1, "maximum": 8 },
        "needs_you_roundup": { "type": "string", "description": "\"08:30\", or \"\" for none" },
        "needs_you_from": workforce_desk::needs_you::from_schema(),
        "roundup_now": { "type": "boolean", "description": "Send the person their roundup now; nothing else changes" }
    }})
}

/// Whether `input` changes nothing: no cadence key, and no change to
/// where Needs you looks.
pub(crate) fn looks_only(input: &Value) -> bool {
    changes(input).is_ok_and(|c| c.is_empty())
        && workforce_desk::needs_you::changes_of(&input[FROM]).is_ok_and(|c| c.is_empty())
}

/// The key of `input` that changes where Needs you looks.
pub(crate) const FROM: &str = "needs_you_from";

/// The boss `b`'s cadence as it is, in words.
fn look(b: &Bound) -> Value {
    json!(format!(
        "Your cadence now: {}",
        describe(&b.oversight.updates.cadence, b.oversight.runtime)
    ))
}

/// The cadence keys `input` sets, as TOML values: a preset's first, then
/// each key given. None given: nothing to change.
pub(crate) fn changes(input: &Value) -> Result<Vec<(&'static str, toml_edit::Value)>, String> {
    let mut out: Vec<(&'static str, toml_edit::Value)> = Vec::new();
    if let Some(p) = input["preset"].as_str() {
        let c = Cadence::preset(p.trim())
            .ok_or_else(|| format!("preset must be one of {}.", PRESETS.join(", ")))?;
        out.extend(c.preset_keys().map(|(k, v)| (k, v.into())));
    }
    for key in Cadence::KEYS {
        let Some(v) = input.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        let value: toml_edit::Value = match v {
            Value::String(s) => s.trim().into(),
            Value::Bool(b) => (*b).into(),
            Value::Number(n) => n
                .as_i64()
                .ok_or_else(|| format!("{key} must be a whole number."))?
                .into(),
            Value::Array(items) => {
                let mut a = toml_edit::Array::new();
                for i in items {
                    a.push(i.as_str().ok_or("also_to must be a list of names.")?.trim());
                }
                toml_edit::Value::Array(a)
            }
            _ => return Err(format!("{key} isn't a value it takes.")),
        };
        out.retain(|(k, _)| *k != key);
        out.push((key, value));
    }
    Ok(out)
}

/// `body` (a config.toml) with `changes` made in `[oversight.updates]`,
/// everything else kept as written, and the cadence it then reads as; or
/// what is wrong, in the settings' own words, with nothing changed.
pub(crate) fn apply(
    body: &str,
    changes: &[(&'static str, toml_edit::Value)],
) -> Result<(String, Cadence), String> {
    let mut doc: toml_edit::DocumentMut = body
        .parse()
        .map_err(|_| "Its config.toml can't be read, so nothing was changed.".to_string())?;
    {
        let oversight = table_in(doc.as_table_mut(), "oversight")?;
        let updates = table_in(oversight, "updates")?;
        for (k, v) in changes {
            updates.insert(k, toml_edit::Item::Value(v.clone()));
        }
    }
    let out = doc.to_string();
    let parsed: toml::Table = toml::from_str(&out)
        .map_err(|_| "That would make its config.toml unreadable, so nothing was changed.")?;
    let o = Oversight::of(parsed.get("oversight")).map_err(|e| format!("Not changed: {e}"))?;
    let off = o.updates.cadence.needs_you == Route::Ask;
    if off && o.runtime != Runtime::Conversation && changes.iter().any(|(k, _)| *k == "needs_you") {
        return Err(
            "Not changed: what needs you can be off only for a boss that runs as one conversation."
                .into(),
        );
    }
    Ok((out, o.updates.cadence))
}

/// The table `key` of `t`, made when missing; an inline one is kept
/// inline.
fn table_in<'t>(
    t: &'t mut dyn toml_edit::TableLike,
    key: &str,
) -> Result<&'t mut dyn toml_edit::TableLike, String> {
    if !t.contains_key(key) {
        let mut made = toml_edit::Table::new();
        made.set_implicit(false);
        t.insert(key, toml_edit::Item::Table(made));
    }
    t.get_mut(key)
        .and_then(|i| i.as_table_like_mut())
        .ok_or_else(|| format!("[{key}] in its config.toml isn't a table, so nothing was changed."))
}

/// `c` said in plain words, as the card's summary says it, for a boss
/// that runs as `runtime`: what needs the person only on asking is Off for
/// one that runs as one conversation, and right away for any other.
pub fn describe(c: &Cadence, runtime: Runtime) -> String {
    use workforce_common::oversight::{Decided, RoundupEvery, WorkingNotes};
    let off = c.needs_you == Route::Ask && runtime == Runtime::Conversation;
    let rows: Vec<(&str, Route)> = Cadence::ROWS
        .into_iter()
        .zip(c.rows())
        .filter_map(|((k, what), r)| match (k == "needs_you", r) {
            (true, Route::Ask) if off => None,
            (true, Route::Ask) => Some((what, Route::RightAway)),
            _ => Some((what, r)),
        })
        .collect();
    let named = |r: Route| -> Vec<&str> {
        rows.iter()
            .filter(|(_, x)| *x == r)
            .map(|(n, _)| *n)
            .collect()
    };
    let list = |v: Vec<&str>| match v.as_slice() {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    let every = match c.roundup {
        RoundupEvery::Minutes(30) => "every 30 minutes",
        RoundupEvery::Minutes(120) => "every 2 hours",
        RoundupEvery::Minutes(_) => "every hour",
        RoundupEvery::Meals => "at morning, lunch and end of day",
        RoundupEvery::Never => "never",
    };
    let mut out = Vec::new();
    let now = named(Route::RightAway);
    if !now.is_empty() {
        out.push(format!("Right away: {}", list(now)));
    }
    let later = named(Route::Roundup);
    match (later.is_empty(), c.roundup) {
        (_, RoundupEvery::Never) => out.push("No roundups".into()),
        (true, _) => out.push(format!("Roundups {every}")),
        (false, _) => out.push(format!("Roundup {every}: {}", list(later))),
    }
    let ask = named(Route::Ask);
    if !ask.is_empty() {
        out.push(format!("Only if you ask: {}", list(ask)));
    }
    if off {
        out.push(match c.roundup {
            RoundupEvery::Never => "What needs you: off, it waits in Needs you".into(),
            _ => "What needs you: off, it waits in Needs you and is counted in the roundup".into(),
        });
    }
    out.push(format!(
        "Decisions made without you: {}",
        match c.decisions {
            Decided::Important => "the important ones, in the roundup",
            Decided::ImportantRightAway => "the important ones, right away",
            Decided::All => "every one, in the roundup",
            Decided::Ask => "only when you ask",
        }
    ));
    out.push(match c.needs_you_roundup {
        None => "No morning roundup of what needs you".into(),
        Some(at) => format!("Morning roundup of what needs you at {}", clock_text(at)),
    });
    out.push(match c.quiet_hours {
        None => "No quiet hours".into(),
        Some(((fh, fm), (uh, um))) => format!(
            "Quiet {fh:02}:{fm:02}–{uh:02}:{um:02}{}",
            match c.quiet_needs_you {
                true => ", except what needs you",
                false => "",
            }
        ),
    });
    out.push(
        match c.working_notes {
            WorkingNotes::Off => "Working notes: none",
            WorkingNotes::Important => "Working notes: the important ones",
            WorkingNotes::All => "Working notes: all",
        }
        .into(),
    );
    format!("{}.", out.join("; "))
}

impl CrewHub {
    /// Whether `sid`, the turn a tool runs in, is the boss `b`'s DM
    /// answering the person's own message: their words are kept for it and
    /// no other overseer relayed it.
    pub(super) fn persons_turn(&self, b: &Bound, sid: &str) -> bool {
        let in_dm = b
            .service
            .sessions
            .get(sid)
            .ok()
            .flatten()
            .is_some_and(|s| s.channel == DESK_CHANNEL);
        in_dm
            && !self.relayed_turns.lock().contains(sid)
            && self
                .person_turns
                .lock()
                .get(sid)
                .is_some_and(|m| !m.trim().is_empty())
    }

    /// `crew.updates_cadence` for the boss `b`: its cadence as it is, or
    /// changed as `input` says, in a turn answering the person's own
    /// message alone.
    pub(super) async fn cadence_tool(&self, b: &Bound, input: &Value) -> Result<Value, String> {
        let changes = changes(input)?;
        let now = input["roundup_now"].as_bool() == Some(true);
        if looks_only(input) && !now {
            return Ok(look(b));
        }
        // Their word, in their own message this very turn answers: the
        // call runs in the DM's turn, one the person's message began, not
        // relayed by another overseer. Never a check-in, a turn on another
        // channel, or a session's text.
        let turn = workforce_agent::runner::CURRENT_SESSION_ID
            .try_with(Clone::clone)
            .ok();
        let theirs = turn.as_deref().is_some_and(|sid| self.persons_turn(b, sid));
        if !theirs {
            return Err("Only the person changes how you tell them things, or asks for their roundup now, in their own message to you: suggest it to them instead.".into());
        }
        match (now, looks_only(input)) {
            (false, _) => {
                self.with_needs_from(input, || self.keep_cadence(b, &changes))
                    .await
            }
            (true, false) => Err("Ask for the roundup now on its own, once the cadence is changed: nothing was changed.".into()),
            (true, true) => match Crew::roundup_now(self, b.service.agent_id.as_str()).await {
                Some(RoundupNow::Asked) => Ok(json!("Asked: the roundup comes now.")),
                Some(RoundupNow::Nothing(said)) => Ok(json!(said)),
                Some(RoundupNow::Unasked(why)) => Err(why),
                None => Err("You oversee nothing here, so there is no roundup to send.".into()),
            },
        }
    }

    /// Keeps `changes` to the boss `b`'s cadence, on the person's word:
    /// with none, the cadence as it is.
    pub(super) async fn keep_cadence(
        &self,
        b: &Bound,
        changes: &[(&'static str, toml_edit::Value)],
    ) -> Result<Value, String> {
        if changes.is_empty() {
            return Ok(look(b));
        }
        let cadence = self.write_cadence(&b.service, None, changes).await?;
        Ok(json!(format!(
            "Changed. Your cadence now: {} Tell the person in one line what you changed.",
            describe(&cadence, b.oversight.runtime)
        )))
    }

    /// Writes `changes` into the boss `service`'s config.toml, the
    /// person's own, as Desk's settings save it, edited by `editor`, else
    /// the one it works for: the cadence it then reads as, or what is
    /// wrong, in the settings' words, with nothing changed.
    pub(crate) async fn write_cadence(
        &self,
        service: &AgentService,
        editor: Option<&str>,
        changes: &[(&'static str, toml_edit::Value)],
    ) -> Result<Cadence, String> {
        if workforce_desk::grant::is_served(service.agent_id.as_str()) {
            return Err(
                "Your settings are kept on the hub that serves you, so they can't be changed here."
                    .into(),
            );
        }
        let owner = editor
            .map(str::to_string)
            .or_else(|| self.person(Some(service)))
            .ok_or("There is no person to change it for.")?;
        let path = service
            .workspace
            .join(workforce_common::config_files::WORKSPACE_CONFIG);
        let current = workforce_common::config_files::read(&path)
            .map_err(|_| "Its config.toml can't be read, so nothing was changed.".to_string())?
            .unwrap_or_default();
        let (body, cadence) = apply(&current, changes)?;
        crate::agent_config_write::save(
            service,
            service.agent_id.as_str(),
            self.state.def_store.as_deref(),
            &body,
            EditContext::new("web", Some(owner.as_str())),
            |now| now.unwrap_or_default() == current,
        )
        .await
        .map_err(|e| format!("Not changed: {e}."))?;
        Ok(cadence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::oversight::{Decided, RoundupEvery, WorkingNotes};

    /// "roundup every two hours", "nothing overnight": the boss writes the
    /// cadence keys alone, keeps the rest as written, and what it wrote
    /// reads back as the cadence it said.
    #[test]
    fn the_person_says_it_and_only_the_cadence_keys_change() {
        let body = "# mine\n[llm]\nprovider = \"claude-code\"\n\n[oversight]\nenabled = true\nlevel = \"full\"\nupdates = { every_minutes = 5 }\n";
        let c = changes(
            &json!({"roundup": "2h", "quiet_hours": "21:00-08:00", "quiet_needs_you": false}),
        )
        .unwrap();
        let (out, cadence) = apply(body, &c).unwrap();
        assert!(
            out.starts_with("# mine\n[llm]\nprovider = \"claude-code\""),
            "{out}"
        );
        assert!(out.contains("level = \"full\""), "{out}");
        assert!(out.contains("every_minutes = 5"), "{out}");
        assert_eq!(cadence.roundup, RoundupEvery::Minutes(120));
        assert_eq!(cadence.quiet_hours, Some(((21, 0), (8, 0))));
        assert!(!cadence.quiet_needs_you);
        assert_eq!(cadence.preset_name(), None, "Balanced but every 2 hours");
        assert!(describe(&cadence, Runtime::Classic)
            .contains("Roundup every 2 hours: finished work and progress"));
        assert!(describe(&cadence, Runtime::Classic).contains("Quiet 21:00–08:00;"));
        assert!(
            describe(&cadence, Runtime::Classic).ends_with("Working notes: the important ones.")
        );

        let only = changes(&json!({"preset": "roundups_only", "decisions": "all"})).unwrap();
        let (_, c) = apply("", &only).unwrap();
        assert_eq!(c.preset_name(), Some("roundups_only"));
        assert_eq!(c.problems, Route::Roundup);
        assert_eq!(c.decisions, Decided::All);

        // Wrong in the settings' own words, and nothing changed.
        let wrong = changes(&json!({"roundup": "5m"})).unwrap();
        assert!(apply(body, &wrong)
            .unwrap_err()
            .contains("How often the roundup comes"));
        let off = changes(&json!({"needs_you": "ask"})).unwrap();
        assert!(
            apply(body, &off)
                .unwrap_err()
                .contains("only for a boss that runs as one conversation"),
            "a classic boss never turns what needs the person off"
        );
        assert!(changes(&json!({"preset": "loud"})).is_err());
        assert!(changes(&json!({})).unwrap().is_empty());
    }

    /// Very quiet sets the six rows, the roundup and the working notes, and
    /// keeps the quiet hours, decisions and where else it goes as written;
    /// a boss that runs as one conversation may then turn needs-you Off.
    #[test]
    fn very_quiet_sets_every_row_and_needs_you_may_then_be_off() {
        let body = "[oversight]\nruntime = \"conversation\"\nupdates = { quiet_hours = \"21:00-06:00\", decisions = \"all\", also_to = [\"desk\", \"slack\"], working_notes = \"all\", stopped = \"ask\" }\n";
        let (out, quiet) =
            apply(body, &changes(&json!({"preset": "very_quiet"})).unwrap()).unwrap();
        assert_eq!(quiet.preset_name(), Some("very_quiet"));
        assert_eq!(quiet.stopped, Route::Roundup);
        assert_eq!(quiet.working_notes, WorkingNotes::Off);
        assert_eq!(quiet.quiet_hours, Some(((21, 0), (6, 0))));
        assert_eq!(quiet.decisions, Decided::All);
        assert!(quiet.also_to.slack);
        assert_eq!(
            describe(&quiet, Runtime::Conversation),
            "Roundup every 2 hours: what needs you, problems, finished work and the boss stopping; Only if you ask: progress and routine things; Decisions made without you: every one, in the roundup; Morning roundup of what needs you at 08:30; Quiet 21:00–06:00, except what needs you; Working notes: none."
        );

        let (_, off) = apply(&out, &changes(&json!({"needs_you": "ask"})).unwrap()).unwrap();
        assert_eq!(off.needs_you, Route::Ask);
        assert_eq!(off.preset_name(), None, "Custom");
        let said = describe(&off, Runtime::Conversation);
        assert!(!said.contains("Only if you ask: what needs you"), "{said}");
        assert!(
            said.contains("What needs you: off, it waits in Needs you"),
            "{said}"
        );

        let (_, kept) = apply(
            "[oversight]\nupdates = { needs_you = \"ask\" }\n",
            &changes(&json!({"roundup": "30m"})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            kept.roundup,
            RoundupEvery::Minutes(30),
            "a classic boss's file says Off already: what else it changes is kept"
        );
        let classic = describe(&kept, Runtime::Classic);
        assert!(
            classic.starts_with("Right away: what needs you, problems and the boss stopping;"),
            "{classic}"
        );
        assert!(!classic.contains("off"), "{classic}");
        let never = Cadence {
            roundup: RoundupEvery::Never,
            finished: Route::Ask,
            progress: Route::Ask,
            ..off
        };
        assert!(
            describe(&never, Runtime::Conversation)
                .contains("What needs you: off, it waits in Needs you;"),
            "no roundup to count it in"
        );
    }
}
