//! The boss as one continuous agent conversation per [`BossKey`] (DW-868).

pub mod newer_word;
#[cfg(feature = "postgres")]
pub mod limit;
#[cfg(feature = "postgres")]
pub mod notices;
pub mod store;
#[cfg(feature = "postgres")]
pub mod tools;
#[cfg(feature = "postgres")]
pub mod watch;
pub mod work;

pub use store::BossStore;
use workforce_core::scope::Scope;

/// Whose conversation: the boss agent, the person it works for, and what it
/// oversees for them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BossKey {
    pub agent: String,
    pub person: String,
    /// [`BossKey::MAIN`] for the person's main overseer on their own hub,
    /// else the bossed group's key.
    pub scope: String,
}

impl BossKey {
    pub const MAIN: &'static str = "main";

    pub fn main(agent: impl Into<String>, person: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            person: person.into(),
            scope: Self::MAIN.into(),
        }
    }

    /// The conversation of `agent` overseeing `scope` for `person`: the
    /// main one for everything ungrouped, else its group's.
    pub fn of(agent: impl Into<String>, person: impl Into<String>, scope: &Scope) -> Self {
        Self {
            agent: agent.into(),
            person: person.into(),
            scope: scope.group().unwrap_or(Self::MAIN).into(),
        }
    }
}
