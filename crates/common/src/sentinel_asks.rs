//! `[sentinel] asks`: what an agent asks the person about first.
//!
//! ```toml
//! # workforce.toml: the hub's default
//! [sentinel]
//! asks = "dangerous"   # dangerous (the default) | risky
//!
//! # {workspace}/config.toml: this agent's
//! [sentinel]
//! asks = "risky"
//! ```
//!
//! `dangerous` is "Acts on its own": the agent asks only before what is on
//! the never-without-you list ([`workforce_core::never::WithoutYou`]).
//! `risky` is "Asks first": every ask the hub makes, as before the switch.
//! An agent's own table falls back to the hub's, and the hub's to
//! `dangerous`. The agent's table is kept as a raw value and checked here,
//! so what is wrong with it is said in plain words; keys this hub does not
//! know are ignored.

use serde::{Deserialize, Serialize};
use toml::Value;

const ASKS: &str =
    "What the agent asks you about first must be dangerous things only, or anything risky.";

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

/// What an agent's `[sentinel]` table says it asks about first: `None`
/// when it says nothing, so the hub's default stands; or what is wrong
/// with it.
pub fn from_value(value: &Value) -> Result<Option<Asks>, String> {
    let Value::Table(t) = value else {
        return Err(
            "The settings for what the agent asks you need to be a group of settings.".into(),
        );
    };
    t.get("asks")
        .map(|asks| {
            asks.as_str()
                .and_then(|s| Asks::parse(s.trim()))
                .ok_or_else(|| ASKS.to_string())
        })
        .transpose()
}

/// What an agent whose `[sentinel]` is `agent` asks about first, on a hub
/// whose default is `hub`. A table that can't be read asks first.
pub fn resolve(agent: Option<&Value>, hub: Asks) -> Asks {
    match agent.map(from_value) {
        None | Some(Ok(None)) => hub,
        Some(Ok(Some(asks))) => asks,
        Some(Err(_)) => Asks::Risky,
    }
}

/// What the agent whose config.toml is `body` asks about first, on a hub
/// whose default is `hub`. A file that can't be read asks first.
pub fn of_config(body: &str, hub: Asks) -> Asks {
    match toml::from_str::<toml::Table>(body) {
        Ok(table) => resolve(table.get("sentinel"), hub),
        Err(_) => Asks::Risky,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> Value {
        Value::Table(toml::from_str(text).unwrap())
    }

    #[test]
    fn an_agent_falls_back_to_the_hub_and_the_hub_to_acting_on_its_own() {
        assert_eq!(Asks::default(), Asks::Dangerous);
        assert!(Asks::default().on_its_own());
        assert_eq!(resolve(None, Asks::Risky), Asks::Risky);
        assert_eq!(resolve(Some(&table("")), Asks::Risky), Asks::Risky);
        assert_eq!(
            resolve(Some(&table("asks = \"dangerous\"")), Asks::Risky),
            Asks::Dangerous
        );
        assert_eq!(
            resolve(
                Some(&table("asks = \" risky \"\nother = 1")),
                Asks::Dangerous
            ),
            Asks::Risky
        );
    }

    #[test]
    fn what_is_wrong_is_said_in_words_and_asks_first() {
        assert_eq!(
            from_value(&table("asks = \"never\"")),
            Err(ASKS.to_string())
        );
        assert_eq!(from_value(&table("asks = 1")), Err(ASKS.to_string()));
        assert!(from_value(&Value::Boolean(true)).is_err());
        assert_eq!(
            resolve(Some(&table("asks = \"never\"")), Asks::Dangerous),
            Asks::Risky
        );
        assert_eq!(of_config("not toml [", Asks::Dangerous), Asks::Risky);
    }

    #[test]
    fn a_config_says_what_its_agent_asks() {
        assert_eq!(of_config("", Asks::Dangerous), Asks::Dangerous);
        assert_eq!(
            of_config(
                "[llm]\nmodel = \"x\"\n[sentinel]\nasks = \"risky\"\n",
                Asks::Dangerous
            ),
            Asks::Risky
        );
    }

    #[test]
    fn the_hub_default_reads_from_workforce_toml() {
        #[derive(Deserialize)]
        struct Hub {
            #[serde(default)]
            asks: Asks,
        }
        let hub: Hub = toml::from_str("asks = \"risky\"").unwrap();
        assert_eq!(hub.asks, Asks::Risky);
        let hub: Hub = toml::from_str("").unwrap();
        assert_eq!(hub.asks, Asks::Dangerous);
        assert!(toml::from_str::<Hub>("asks = \"never\"").is_err());
    }
}
