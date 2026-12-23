//! Where the person's Needs you list looks (DW-972 §4.5): each source of
//! items on or off, how loudly its items reach them, and what of it is
//! looked at. A source with no setting kept is at its default.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use workforce_common::oversight::Route;

use crate::model::text_enum;
use crate::open_item::{OpenItem, STALLED_KEY, WAITING_KEY};

text_enum!(NeedsFrom {
    Sessions => "sessions",
    Agents => "agents",
    Email => "email",
    Slack => "slack",
    Calendar => "calendar",
    Promises => "promises",
    Tickets => "tickets",
});

/// Every source, in the order the settings show them.
pub const EVERY_SOURCE: [NeedsFrom; 7] = [
    NeedsFrom::Sessions,
    NeedsFrom::Agents,
    NeedsFrom::Email,
    NeedsFrom::Slack,
    NeedsFrom::Calendar,
    NeedsFrom::Promises,
    NeedsFrom::Tickets,
];

/// What the keys of a session's items start with: its question on the
/// line, its wait, its request and its stall.
const SESSION_KEYS: [&str; 4] = ["line:", WAITING_KEY, "approval:", STALLED_KEY];

/// The most names a scope's list keeps, and the longest a name may be.
const MOST_NAMES: usize = 50;
const LONGEST_NAME: usize = 200;

/// What of a source is looked at. Each source takes only some of it
/// ([`NeedsFrom::takes`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Scope {
    /// Which connected accounts: none is every one.
    pub accounts: Vec<String>,
    /// Only from these people: none is anyone.
    pub people: Vec<String>,
    pub dms: bool,
    pub mentions: bool,
    /// The channels chosen: none is no channel.
    pub channels: Vec<String>,
    /// Which boards: none is every one.
    pub boards: Vec<String>,
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            accounts: Vec::new(),
            people: Vec::new(),
            dms: true,
            mentions: true,
            channels: Vec::new(),
            boards: Vec::new(),
        }
    }
}

/// One source as the person set it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSetting {
    pub from: NeedsFrom,
    pub enabled: bool,
    /// Right away: a popup and reminders; roundup: only in the morning
    /// roundup; ask: only in the list.
    pub loudness: Route,
    pub scope: Scope,
    /// It makes items now.
    pub live: bool,
}

/// A change to a source, each part given replacing its own: its keys are
/// one word each, so Desk and the boss's tool say them alike.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SourceChange {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub loudness: Option<Route>,
    #[serde(default)]
    pub accounts: Option<Vec<String>>,
    #[serde(default)]
    pub people: Option<Vec<String>>,
    #[serde(default)]
    pub dms: Option<bool>,
    #[serde(default)]
    pub mentions: Option<bool>,
    #[serde(default)]
    pub channels: Option<Vec<String>>,
    #[serde(default)]
    pub boards: Option<Vec<String>>,
}

/// A part of a scope, by the name a change gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Accounts,
    People,
    Dms,
    Mentions,
    Channels,
    Boards,
}

impl Part {
    fn name(self) -> &'static str {
        match self {
            Self::Accounts => "Accounts",
            Self::People => "Who it's from",
            Self::Dms => "DMs",
            Self::Mentions => "Mentions",
            Self::Channels => "Channels",
            Self::Boards => "Boards",
        }
    }

    /// The sources that take it, in words.
    fn takers(self) -> &'static str {
        match self {
            Self::Accounts => "email and calendar",
            Self::People => "email and Slack",
            Self::Dms | Self::Mentions | Self::Channels => "Slack",
            Self::Boards => "tickets",
        }
    }
}

impl NeedsFrom {
    /// Where an item keyed `key` comes from: a session's own question,
    /// wait, request or stall; a source of the next update by its key;
    /// else the boss's own ask or other item.
    pub fn of(key: &str) -> Self {
        if SESSION_KEYS.iter().any(|k| key.starts_with(k)) {
            return Self::Sessions;
        }
        EVERY_SOURCE
            .into_iter()
            .find(|f| f.key().is_some_and(|k| key.starts_with(k)))
            .unwrap_or(Self::Agents)
    }

    /// What the keys of its own items start with, for a source whose items
    /// are keyed by it alone.
    pub const fn key(self) -> Option<&'static str> {
        match self {
            Self::Sessions | Self::Agents => None,
            Self::Email => Some("email:"),
            Self::Slack => Some("slack:"),
            Self::Calendar => Some("calendar:"),
            Self::Promises => Some("follow:"),
            Self::Tickets => Some("ticket:"),
        }
    }

    /// Whether it makes items now.
    pub const fn live(self) -> bool {
        matches!(
            self,
            Self::Sessions | Self::Agents | Self::Email | Self::Slack
        )
    }

    /// Whether its scope has `part`.
    pub const fn takes(self, part: Part) -> bool {
        matches!(
            (self, part),
            (Self::Email | Self::Calendar, Part::Accounts)
                | (Self::Email | Self::Slack, Part::People)
                | (Self::Slack, Part::Dms | Part::Mentions | Part::Channels)
                | (Self::Tickets, Part::Boards)
        )
    }

    /// What it is called where the person reads it.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Agents => "agents",
            Self::Email => "email",
            Self::Slack => "Slack",
            Self::Calendar => "calendar",
            Self::Promises => "promises",
            Self::Tickets => "tickets",
        }
    }
}

/// `from` as it is with nothing set: sessions and agents pop up, the rest
/// wait for the roundup, and Slack looks at DMs and mentions only.
pub fn default_setting(from: NeedsFrom) -> SourceSetting {
    SourceSetting {
        from,
        enabled: true,
        loudness: match from {
            NeedsFrom::Sessions | NeedsFrom::Agents => Route::RightAway,
            _ => Route::Roundup,
        },
        scope: Scope::default(),
        live: from.live(),
    }
}

/// How loudly an item keyed `key` reaches the person by `sources`: one of
/// a source turned off stays in their list, quietly.
pub fn loudness_of(sources: &[SourceSetting], key: &str) -> Route {
    let from = NeedsFrom::of(key);
    sources
        .iter()
        .find(|s| s.from == from)
        .map_or(default_setting(from).loudness, |s| match s.enabled {
            true => s.loudness,
            false => Route::Ask,
        })
}

/// Whether Needs you follows `item` up by `sources`: it is in the list,
/// from a source that is on. One from a source turned off is restated and
/// reminded in the DM as before Needs you.
pub fn follows(sources: &[SourceSetting], item: &OpenItem) -> bool {
    let from = NeedsFrom::of(&item.dedupe_key);
    item.needs.is_some()
        && sources
            .iter()
            .find(|s| s.from == from)
            .is_none_or(|s| s.enabled)
}

/// `names` trimmed, the empty and repeated ones gone, or what is wrong
/// with them, in words.
fn names(part: Part, names: Vec<String>) -> Result<Vec<String>, String> {
    let mut kept: Vec<String> = Vec::new();
    for name in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        if name.chars().count() > LONGEST_NAME {
            return Err(format!(
                "{} must each be at most {LONGEST_NAME} characters.",
                part.name()
            ));
        }
        if !kept.iter().any(|k| k.eq_ignore_ascii_case(name)) {
            kept.push(name.to_string());
        }
    }
    match kept.len() > MOST_NAMES {
        true => Err(format!("{} can list at most {MOST_NAMES}.", part.name())),
        false => Ok(kept),
    }
}

/// `setting` with `change` laid over it, or why not, in words: a part its
/// source doesn't take is refused, and a list replaces the one kept.
pub fn changed(setting: &SourceSetting, change: SourceChange) -> Result<SourceSetting, String> {
    let from = setting.from;
    let take = |part: Part, given: bool| match !given || from.takes(part) {
        true => Ok(()),
        false => Err(format!("{} are for {} only.", part.name(), part.takers())),
    };
    take(Part::Accounts, change.accounts.is_some())?;
    take(Part::People, change.people.is_some())?;
    take(Part::Dms, change.dms.is_some())?;
    take(Part::Mentions, change.mentions.is_some())?;
    take(Part::Channels, change.channels.is_some())?;
    take(Part::Boards, change.boards.is_some())?;
    let list = |part: Part, given: Option<Vec<String>>, kept: &[String]| match given {
        Some(given) => names(part, given),
        None => Ok(kept.to_vec()),
    };
    let s = &setting.scope;
    Ok(SourceSetting {
        enabled: change.enabled.unwrap_or(setting.enabled),
        loudness: change.loudness.unwrap_or(setting.loudness),
        scope: Scope {
            accounts: list(Part::Accounts, change.accounts, &s.accounts)?,
            people: list(Part::People, change.people, &s.people)?,
            dms: change.dms.unwrap_or(s.dms),
            mentions: change.mentions.unwrap_or(s.mentions),
            channels: list(Part::Channels, change.channels, &s.channels)?,
            boards: list(Part::Boards, change.boards, &s.boards)?,
        },
        ..setting.clone()
    })
}

/// `input` (the cadence tool's `needs_you_from`) as one change a source,
/// or what is wrong with it, in words; none given is no change.
pub fn changes_of(input: &Value) -> Result<Vec<(NeedsFrom, SourceChange)>, String> {
    let Some(by) = input.as_object() else {
        return match input.is_null() {
            true => Ok(Vec::new()),
            false => Err(WRONG_FROM.into()),
        };
    };
    by.iter()
        .map(|(source, change)| {
            let from = NeedsFrom::parse(source.trim()).map_err(|_| {
                format!("{source} isn't a source: {}.", NeedsFrom::TEXTS.join(", "))
            })?;
            serde_json::from_value(change.clone())
                .map(|c| (from, c))
                .map_err(|e| format!("Not changed: {source}'s change doesn't read ({e})."))
        })
        .collect()
}

const WRONG_FROM: &str =
    "needs_you_from is an object of sources, each with what changes: {\"email\": {\"enabled\": false}}.";

/// The schema of the cadence tool's `needs_you_from`.
pub fn from_schema() -> Value {
    let list = json!({ "type": "array", "items": { "type": "string" } });
    let change = json!({ "type": "object", "properties": {
        "enabled": { "type": "boolean" },
        "loudness": { "type": "string", "enum": ["right_away", "roundup", "ask"], "description": "right_away: a popup and reminders; roundup: only in the morning roundup; ask: only in the list" },
        "accounts": list, "people": list, "channels": list, "boards": list,
        "dms": { "type": "boolean" }, "mentions": { "type": "boolean" }
    }, "additionalProperties": false });
    let sources: serde_json::Map<String, Value> = EVERY_SOURCE
        .into_iter()
        .map(|f| (f.as_str().to_string(), change.clone()))
        .collect();
    json!({ "type": "object", "properties": sources, "additionalProperties": false, "description": "Where their Needs you list looks, by source" })
}

/// `names` said as a list: "Ann", "Ann and Bo", "Ann, Bo and Cy".
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// `s` in plain words: "email (morning roundup only, from any account)".
pub fn said(s: &SourceSetting) -> String {
    if !s.enabled {
        return format!("{} (off)", s.from.title());
    }
    let loud = match s.loudness {
        Route::RightAway => "pop up now",
        Route::Roundup => "morning roundup only",
        Route::Ask => "only in the list",
    };
    let f = s.from;
    let sc = &s.scope;
    let parts = [
        f.takes(Part::Accounts)
            .then(|| match sc.accounts.is_empty() {
                true => "from any account".to_string(),
                false => format!("from {}", listed(&sc.accounts)),
            }),
        f.takes(Part::Dms).then(|| {
            let kinds: Vec<String> = [(sc.dms, "DMs"), (sc.mentions, "mentions")]
                .into_iter()
                .filter(|(on, _)| *on)
                .map(|(_, k)| k.to_string())
                .chain((!sc.channels.is_empty()).then(|| listed(&sc.channels)))
                .collect();
            match kinds.is_empty() {
                true => "nothing in Slack".to_string(),
                false => listed(&kinds),
            }
        }),
        (f.takes(Part::People) && !sc.people.is_empty())
            .then(|| format!("only from {}", listed(&sc.people))),
        f.takes(Part::Boards).then(|| match sc.boards.is_empty() {
            true => "every board".to_string(),
            false => listed(&sc.boards),
        }),
    ];
    let detail: Vec<String> = std::iter::once(loud.to_string())
        .chain(parts.into_iter().flatten())
        .collect();
    format!("{} ({})", f.title(), detail.join(", "))
}

/// Every source said in plain words, as the boss tells the person.
pub fn all_said(settings: &[SourceSetting]) -> String {
    format!(
        "Needs you looks at: {}.",
        settings.iter().map(said).collect::<Vec<_>>().join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_key_family_comes_from_its_source() {
        for (key, from) in [
            ("line:9b1c", NeedsFrom::Sessions),
            ("waiting:s:m", NeedsFrom::Sessions),
            ("waiting:s:stall", NeedsFrom::Sessions),
            ("approval:s:a", NeedsFrom::Sessions),
            ("stalled:s", NeedsFrom::Sessions),
            ("ask:none:which fix", NeedsFrom::Agents),
            ("ask:s:which fix", NeedsFrom::Agents),
            ("todo:test the apps", NeedsFrom::Agents),
            ("plan-ending:p", NeedsFrom::Agents),
            ("email:m1", NeedsFrom::Email),
            ("slack:T1:C1:1", NeedsFrom::Slack),
            ("calendar:e1", NeedsFrom::Calendar),
            ("follow:test four apps", NeedsFrom::Promises),
            ("ticket:ACM-1", NeedsFrom::Tickets),
        ] {
            assert_eq!(NeedsFrom::of(key), from, "{key}");
        }
    }

    #[test]
    fn needs_you_follows_up_only_what_it_lists_from_a_source_that_is_on() {
        let mut i = crate::needs_you::test_item(Some(crate::needs_you::NeedsKind::Decision));
        i.dedupe_key = "line:9b1c".into();
        let on: Vec<SourceSetting> = EVERY_SOURCE.into_iter().map(default_setting).collect();
        assert!(follows(&on, &i));
        assert!(follows(&[], &i), "a source with nothing kept is on");
        let off: Vec<SourceSetting> = on
            .iter()
            .cloned()
            .map(|s| SourceSetting {
                enabled: s.from != NeedsFrom::Sessions,
                ..s
            })
            .collect();
        assert!(!follows(&off, &i));
        i.needs = None;
        assert!(!follows(&on, &i));
    }

    #[test]
    fn the_defaults_pop_up_for_sessions_and_agents_and_wait_for_the_rest() {
        let d = |f| default_setting(f);
        for f in [NeedsFrom::Sessions, NeedsFrom::Agents] {
            assert_eq!(
                (d(f).enabled, d(f).loudness, d(f).live),
                (true, Route::RightAway, true)
            );
        }
        for (f, live) in [
            (NeedsFrom::Email, true),
            (NeedsFrom::Slack, true),
            (NeedsFrom::Calendar, false),
            (NeedsFrom::Promises, false),
            (NeedsFrom::Tickets, false),
        ] {
            assert_eq!(
                (d(f).enabled, d(f).loudness, d(f).live),
                (true, Route::Roundup, live),
                "{f:?}"
            );
        }
        let slack = d(NeedsFrom::Slack).scope;
        assert!(slack.dms && slack.mentions && slack.channels.is_empty());
    }

    #[test]
    fn a_change_lays_over_the_setting_and_refuses_what_its_source_lacks() {
        let slack = default_setting(NeedsFrom::Slack);
        let only_ann = changed(
            &slack,
            SourceChange {
                mentions: Some(false),
                channels: Some(vec![]),
                people: Some(vec![" Ann ".into(), "ann".into(), "".into()]),
                ..SourceChange::default()
            },
        )
        .unwrap();
        assert_eq!(only_ann.scope.people, vec!["Ann".to_string()]);
        assert!(only_ann.scope.dms && !only_ann.scope.mentions);
        assert_eq!(only_ann.loudness, Route::Roundup, "what isn't given stays");
        assert_eq!(
            said(&only_ann),
            "Slack (morning roundup only, DMs, only from Ann)"
        );
        assert_eq!(
            changed(
                &slack,
                SourceChange {
                    boards: Some(vec!["x".into()]),
                    ..SourceChange::default()
                }
            ),
            Err("Boards are for tickets only.".into())
        );
        assert_eq!(
            changed(
                &default_setting(NeedsFrom::Sessions),
                SourceChange {
                    accounts: Some(vec![]),
                    ..SourceChange::default()
                }
            ),
            Err("Accounts are for email and calendar only.".into())
        );
        let many = (0..=MOST_NAMES).map(|i| format!("c{i}")).collect();
        assert!(changed(
            &slack,
            SourceChange {
                channels: Some(many),
                ..SourceChange::default()
            }
        )
        .unwrap_err()
        .contains("at most 50"));
        let long = vec!["x".repeat(LONGEST_NAME + 1)];
        assert!(changed(
            &slack,
            SourceChange {
                channels: Some(long),
                ..SourceChange::default()
            }
        )
        .unwrap_err()
        .contains("at most 200 characters"));
        let off = changed(
            &default_setting(NeedsFrom::Email),
            SourceChange {
                enabled: Some(false),
                ..SourceChange::default()
            },
        )
        .unwrap();
        assert_eq!(said(&off), "email (off)");
    }

    #[test]
    fn the_tools_words_read_as_changes_a_source() {
        let read = changes_of(&json!({
            "email": {"enabled": false},
            "slack": {"dms": true, "mentions": false, "channels": [], "people": ["Ann"], "loudness": "ask"}
        }))
        .unwrap();
        assert_eq!(read.len(), 2);
        let slack = &read.iter().find(|(f, _)| *f == NeedsFrom::Slack).unwrap().1;
        assert_eq!(slack.loudness, Some(Route::Ask));
        assert_eq!(slack.people, Some(vec!["Ann".to_string()]));
        assert!(changes_of(&Value::Null).unwrap().is_empty());
        assert!(changes_of(&json!({"fax": {}}))
            .unwrap_err()
            .starts_with("fax isn't a source"));
        assert!(changes_of(&json!({"email": {"volume": 3}}))
            .unwrap_err()
            .starts_with("Not changed"));
        assert!(changes_of(&json!("email off")).is_err());
    }

    #[test]
    fn an_items_loudness_is_its_sources_and_quiet_once_that_is_off() {
        let mut sources: Vec<SourceSetting> =
            EVERY_SOURCE.into_iter().map(default_setting).collect();
        assert_eq!(loudness_of(&sources, "line:1"), Route::RightAway);
        assert_eq!(loudness_of(&sources, "email:1"), Route::Roundup);
        sources[0].enabled = false;
        assert_eq!(loudness_of(&sources, "line:1"), Route::Ask);
        assert_eq!(
            loudness_of(&[], "ask:none:x"),
            Route::RightAway,
            "unread: the defaults"
        );
    }

    #[test]
    fn every_source_is_said_in_plain_words() {
        let all: Vec<SourceSetting> = EVERY_SOURCE.into_iter().map(default_setting).collect();
        assert_eq!(
            all_said(&all),
            "Needs you looks at: sessions (pop up now); agents (pop up now); email (morning roundup only, from any account); Slack (morning roundup only, DMs and mentions); calendar (morning roundup only, from any account); promises (morning roundup only); tickets (morning roundup only, every board)."
        );
    }
}
