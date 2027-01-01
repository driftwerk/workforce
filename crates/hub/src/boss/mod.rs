//! The boss as one continuous agent conversation per [`BossKey`] (DW-868).

#[cfg(feature = "postgres")]
pub(crate) mod board;
pub mod bus;
#[cfg(feature = "postgres")]
pub(crate) mod channels;
#[cfg(feature = "postgres")]
pub(crate) mod closing;
#[cfg(feature = "postgres")]
pub(crate) mod conversation;
#[cfg(feature = "postgres")]
pub(crate) mod deliver;
#[cfg(feature = "postgres")]
pub(crate) mod digest;
#[cfg(feature = "postgres")]
pub(crate) mod dm;
pub(crate) mod front;
#[cfg(feature = "postgres")]
pub(crate) mod hands;
#[cfg(feature = "postgres")]
pub(crate) mod helpers;
pub mod inbox;
#[cfg(feature = "postgres")]
pub mod limit;
#[cfg(feature = "postgres")]
pub(crate) mod liveness;
pub mod newer_word;
#[cfg(feature = "postgres")]
pub mod notices;
#[cfg(feature = "postgres")]
pub(crate) mod person;
#[cfg(feature = "postgres")]
pub mod prompt;
#[cfg(feature = "postgres")]
pub(crate) mod quick;
#[cfg(feature = "postgres")]
pub mod remote;
#[cfg(feature = "postgres")]
pub(crate) mod reply;
#[cfg(feature = "postgres")]
pub(crate) mod resent;
#[cfg(feature = "postgres")]
pub(crate) mod resume;
#[cfg(feature = "postgres")]
pub(crate) mod roundup;
#[cfg(feature = "postgres")]
pub(crate) mod runner;
#[cfg(feature = "postgres")]
pub(crate) mod slack;
#[cfg(feature = "postgres")]
pub(crate) mod state;
pub mod store;
#[cfg(all(test, feature = "postgres"))]
mod tests;
#[cfg(feature = "postgres")]
pub mod tools;
pub mod transcript;
#[cfg(feature = "postgres")]
pub(crate) mod turns_claim;
#[cfg(feature = "postgres")]
pub(crate) mod updates;
#[cfg(feature = "postgres")]
pub mod watch;
pub mod work;

use std::sync::Arc;

/// The log target of how long a boss's turns and their parts take, and how
/// big the context its engine reads is, kept at info by the default filter.
pub(crate) const TIMING: &str = "workforce_hub::boss::timing";

/// The log target of Desk's helpers (DW-1231): each started, answered,
/// stopped or failed, and each call main's front refused or stopped, its
/// metadata alone, kept at info by the default filter.
pub(crate) const HELPERS: &str = "workforce_hub::boss::helpers";

pub use bus::BossBus;
pub use store::BossStore;
use uuid::Uuid;
use workforce_core::scope::Scope;

/// The conversation of `store`'s whose turn this is, by the turn's session.
pub(crate) async fn this_turns(store: &dyn BossStore) -> eyre::Result<Option<store::Conversation>> {
    let session = workforce_agent::runner::CURRENT_SESSION_ID
        .try_with(|s| s.parse::<uuid::Uuid>().ok())
        .ok()
        .flatten();
    match session {
        Some(id) => store.conversation(id).await,
        None => Ok(None),
    }
}

/// A hub's boss conversations: where they are kept, and the bus that wakes
/// them.
#[derive(Clone)]
pub struct Bosses {
    pub store: Arc<dyn BossStore>,
    pub bus: Arc<dyn BossBus>,
    /// What of their turns this hub holds ([`turns_claim::TurnsClaim`]).
    #[cfg(feature = "postgres")]
    here: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

/// The id the person's message `id` is heard under once it is sent again,
/// having been marked or told of ([`resent`]): the same on every hub.
#[cfg(feature = "postgres")]
pub(crate) fn again_id(id: uuid::Uuid) -> uuid::Uuid {
    let of = uuid::Uuid::new_v5(&id, b"sent again");
    uuid::Builder::from_custom_bytes(of.into_bytes()).into_uuid()
}

/// Whether the message kept under `id`, a phone's mark before it or not, is
/// one sent again (`again_id`): no other id here is of its version.
pub(crate) fn is_again(id: &str) -> bool {
    let id = id.rsplit(':').next().unwrap_or(id);
    id.parse::<uuid::Uuid>()
        .is_ok_and(|id| id.get_version_num() == 8)
}

/// The id a live turn on the Desk turn `desk` began on, when its message is
/// one sent again: that one is the turn's own, wherever it comes in.
pub(crate) fn opening(
    desk: Option<&workforce_common::channels::desk::DeskTurnContext>,
) -> Option<String> {
    let id = desk?.turn.message?.to_string();
    is_again(&id).then_some(id)
}

impl Bosses {
    /// `store`'s conversations, woken over `bus`: made once for a hub, and
    /// shared by its clones, so all of it knows what of their turns it holds.
    pub fn new(store: Arc<dyn BossStore>, bus: Arc<dyn BossBus>) -> Self {
        Self {
            store,
            bus,
            #[cfg(feature = "postgres")]
            here: Arc::default(),
        }
    }

    /// `store`'s conversations, woken within this process alone.
    pub fn local(store: Arc<dyn BossStore>) -> Self {
        Self::new(store, Arc::new(bus::LocalBus::default()))
    }
}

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

    /// The key of this main conversation's child for the work `item`, or
    /// with none for the thread on `anchor`.
    pub fn child(&self, item: Option<Uuid>, anchor: &str) -> Self {
        let place = match item {
            Some(item) => format!("{}{item}", Self::WORK),
            None => format!("{}{anchor}", Self::THREAD),
        };
        Self {
            scope: format!("{}{place}", self.scope),
            ..self.clone()
        }
    }

    /// The key of this main conversation's helper for the ask `ask`: marked
    /// apart from a channel's, so a hub of a build before helpers finds it of
    /// no family it runs and never takes its turns.
    pub fn helper(&self, ask: Uuid) -> Self {
        Self {
            scope: format!("{}{}{ask}", self.scope, Self::HELPER),
            ..self.clone()
        }
    }

    /// The key of the helper for the ask `ask` in this conversation's family.
    pub fn helper_for(&self, ask: Uuid) -> Self {
        Self {
            scope: self.family().to_string(),
            ..self.clone()
        }
        .helper(ask)
    }

    /// The scope of its family's main conversation: its own, for a main one.
    pub fn family(&self) -> &str {
        [Self::WORK, Self::THREAD, Self::HELPER]
            .iter()
            .filter_map(|mark| self.scope.find(mark))
            .min()
            .map_or(&self.scope, |at| &self.scope[..at])
    }

    const WORK: &'static str = "/w:";
    const THREAD: &'static str = "/t:";
    const HELPER: &'static str = "/h:";
}
