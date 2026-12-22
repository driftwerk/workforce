//! `[sentinel]`: what an agent asks the person about first, and where an
//! ask from its unattended work is put before them.
//!
//! ```toml
//! # workforce.toml: the hub's default
//! [sentinel]
//! asks = "dangerous"   # dangerous (the default) | risky
//! asks_in = "boss"     # boss (the default) | agent
//!
//! # {workspace}/config.toml: this agent's
//! [sentinel]
//! asks = "risky"
//! asks_in = "agent"
//! ```
//!
//! `dangerous` is "Acts on its own": the agent asks only before what is on
//! the never-without-you list ([`workforce_core::never::WithoutYou`]).
//! `risky` is "Asks first": every ask the hub makes, as before the switch.
//! `asks_in` says where an ask from work with no conversation behind it (a
//! job, a monitor, a webhook) opens: the chat of the person's boss, or the
//! agent's own chat. An agent's own table falls back to the hub's, and the
//! hub's to `dangerous` and `boss`. The agent's table is kept as a raw value
//! and checked here, so what is wrong with it is said in plain words; keys
//! this hub does not know are ignored. Each key is read on its own: one
//! that is wrong never changes what the other says.

use serde::{Deserialize, Serialize};
use toml::Value;

const ASKS: &str =
    "What the agent asks you about first must be dangerous things only, or anything risky.";

const ASKS_IN: &str =
    "Where the agent's asks from its jobs and monitors go must be your boss's chat, or the agent's own.";

const NOT_A_TABLE: &str =
    "The settings for what the agent asks you need to be a group of settings.";

/// What an agent asks the person about first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asks {
    /// Acts on its own: only the never-without-you list asks.
    #[default]
    Dangerous,
    /// Asks first: every ask, as before the switch.
    Risky,
}

impl Asks {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "dangerous" => Some(Self::Dangerous),
            "risky" => Some(Self::Risky),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dangerous => "dangerous",
            Self::Risky => "risky",
        }
    }

    /// Whether the agent acts on its own.
    pub fn on_its_own(self) -> bool {
        self == Self::Dangerous
    }
}

/// Where an ask from an agent's unattended work opens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsksIn {
    /// In the chat of the person's boss.
    #[default]
    Boss,
    /// In the agent's own chat.
    Agent,
}

impl AsksIn {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "boss" => Some(Self::Boss),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Boss => "boss",
            Self::Agent => "agent",
        }
    }
}

/// An agent's `[sentinel]` as it is run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sentinel {
    pub asks: Asks,
    pub asks_in: AsksIn,
}

impl Sentinel {
    /// How an agent whose settings can't be read runs: it asks first, in
    /// the boss's chat.
    pub const UNREAD: Self = Self {
        asks: Asks::Risky,
        asks_in: AsksIn::Boss,
    };
}

/// What an agent's `[sentinel]` table says of each key: `None` for a key
/// it leaves to the hub, or what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub asks: Result<Option<Asks>, String>,
    pub asks_in: Result<Option<AsksIn>, String>,
}

/// `key` of `t`, read by `parse`: `None` when it is not there, or `wrong`.
fn key<T>(
    t: &toml::Table,
    key: &str,
    parse: fn(&str) -> Option<T>,
    wrong: &str,
) -> Result<Option<T>, String> {
    t.get(key)
        .map(|v| {
            v.as_str()
                .and_then(|s| parse(s.trim()))
                .ok_or_else(|| wrong.to_string())
        })
        .transpose()
}

/// What an agent's `[sentinel]` table says of each key it knows.
pub fn from_value(value: &Value) -> Said {
    match value {
        Value::Table(t) => Said {
            asks: key(t, "asks", Asks::parse, ASKS),
            asks_in: key(t, "asks_in", AsksIn::parse, ASKS_IN),
        },
        _ => Said {
            asks: Err(NOT_A_TABLE.into()),
            asks_in: Err(NOT_A_TABLE.into()),
        },
    }
}

/// How an agent whose `[sentinel]` is `agent` runs, on a hub whose default
/// is `hub`. What can't be read asks first, and opens in the boss's chat.
pub fn resolve(agent: Option<&Value>, hub: Sentinel) -> Sentinel {
    let Some(said) = agent.map(from_value) else {
        return hub;
    };
    Sentinel {
        asks: said
            .asks
            .map_or(Sentinel::UNREAD.asks, |asks| asks.unwrap_or(hub.asks)),
        asks_in: said.asks_in.map_or(Sentinel::UNREAD.asks_in, |asks_in| {
            asks_in.unwrap_or(hub.asks_in)
        }),
    }
}

/// How the agent whose config.toml is `body` runs, on a hub whose default
/// is `hub`. A file that can't be read asks first, in the boss's chat.
pub fn of_config(body: &str, hub: Sentinel) -> Sentinel {
    match toml::from_str::<toml::Table>(body) {
        Ok(table) => resolve(table.get("sentinel"), hub),
        Err(_) => Sentinel::UNREAD,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> Value {
        Value::Table(toml::from_str(text).unwrap())
    }

    const HUB: Sentinel = Sentinel {
        asks: Asks::Risky,
        asks_in: AsksIn::Agent,
    };

    fn asks(asks: Asks, asks_in: AsksIn) -> Sentinel {
        Sentinel { asks, asks_in }
    }

    #[test]
    fn an_agent_falls_back_to_the_hub_and_the_hub_to_acting_on_its_own_in_the_boss_chat() {
        assert_eq!(Asks::default(), Asks::Dangerous);
        assert!(Asks::default().on_its_own());
        assert_eq!(AsksIn::default(), AsksIn::Boss);
        assert_eq!(Sentinel::default(), asks(Asks::Dangerous, AsksIn::Boss));
        assert_eq!(resolve(None, HUB), HUB);
        assert_eq!(resolve(Some(&table("")), HUB), HUB);
        assert_eq!(
            resolve(Some(&table("asks = \"dangerous\"")), HUB),
            asks(Asks::Dangerous, AsksIn::Agent)
        );
        assert_eq!(
            resolve(
                Some(&table(
                    "asks = \" risky \"\nasks_in = \" boss \"\nother = 1"
                )),
                Sentinel::default()
            ),
            asks(Asks::Risky, AsksIn::Boss)
        );
        assert_eq!(
            resolve(Some(&table("asks_in = \"agent\"")), Sentinel::default()),
            asks(Asks::Dangerous, AsksIn::Agent)
        );
    }

    #[test]
    fn what_is_wrong_is_said_in_words_and_each_key_falls_back_on_its_own() {
        assert_eq!(
            from_value(&table("asks = \"never\"")),
            Said {
                asks: Err(ASKS.to_string()),
                asks_in: Ok(None)
            }
        );
        assert_eq!(from_value(&table("asks = 1")).asks, Err(ASKS.to_string()));
        assert_eq!(
            from_value(&table("asks_in = \"slack\"\nasks = \"risky\"")),
            Said {
                asks: Ok(Some(Asks::Risky)),
                asks_in: Err(ASKS_IN.to_string())
            }
        );
        let not_a_table = from_value(&Value::Boolean(true));
        assert_eq!(not_a_table.asks, Err(NOT_A_TABLE.to_string()));
        assert_eq!(not_a_table.asks_in, Err(NOT_A_TABLE.to_string()));
        assert_eq!(
            resolve(Some(&table("asks = \"never\"")), Sentinel::default()),
            asks(Asks::Risky, AsksIn::Boss),
            "a bad asks asks first and leaves where it asks alone"
        );
        assert_eq!(
            resolve(Some(&table("asks_in = 3")), HUB),
            asks(Asks::Risky, AsksIn::Boss),
            "a bad asks_in opens in the boss chat and leaves what it asks alone"
        );
        assert_eq!(
            resolve(
                Some(&table("asks = \"dangerous\"\nasks_in = \"nowhere\"")),
                HUB
            ),
            asks(Asks::Dangerous, AsksIn::Boss)
        );
        assert_eq!(
            resolve(Some(&Value::Integer(1)), HUB),
            asks(Asks::Risky, AsksIn::Boss)
        );
        assert_eq!(
            of_config("not toml [", HUB),
            asks(Asks::Risky, AsksIn::Boss)
        );
    }

    #[test]
    fn a_config_says_what_its_agent_asks_and_where() {
        assert_eq!(of_config("", HUB), HUB);
        assert_eq!(
            of_config(
                "[llm]\nmodel = \"x\"\n[sentinel]\nasks = \"dangerous\"\nasks_in = \"agent\"\n",
                Sentinel::default()
            ),
            asks(Asks::Dangerous, AsksIn::Agent)
        );
        assert_eq!(AsksIn::parse("agent"), Some(AsksIn::Agent));
        assert_eq!(AsksIn::parse("Boss"), None);
        assert_eq!(AsksIn::Agent.as_str(), "agent");
    }

    #[test]
    fn the_hub_default_reads_from_workforce_toml() {
        #[derive(Deserialize)]
        struct Hub {
            #[serde(default)]
            asks: Asks,
            #[serde(default)]
            asks_in: AsksIn,
        }
        let hub: Hub = toml::from_str("asks = \"risky\"\nasks_in = \"agent\"").unwrap();
        assert_eq!((hub.asks, hub.asks_in), (Asks::Risky, AsksIn::Agent));
        let hub: Hub = toml::from_str("").unwrap();
        assert_eq!((hub.asks, hub.asks_in), (Asks::Dangerous, AsksIn::Boss));
        assert!(toml::from_str::<Hub>("asks = \"never\"").is_err());
        assert!(toml::from_str::<Hub>("asks_in = \"never\"").is_err());
    }
}
