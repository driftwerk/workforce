//! What Desk records that a boss running as one conversation hears of
//! (DW-868): a session's turn ending, its question, its failure, the
//! person's own words in it or taking it back, a session's ask on its line,
//! and a boss's message that never went in.
//! Each notice goes into the boss's inbox in the same transaction as the
//! change it reports, so a crash never loses one, and a retry looks for what
//! an earlier try told before it tells anyone. The hub says which bosses
//! hear of a change, and in what words.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use tokio_postgres::Transaction;

use crate::charge::Charge;
use crate::crew::ItemQuestion;
use crate::line::LineMessage;
use crate::model::SessionView;

/// A change Desk is recording, as the row it writes says it.
#[derive(Debug, Clone, Copy)]
pub enum Noticed<'a> {
    Session(&'a SessionChange),
    Line(&'a LineMessage),
    Charge(&'a Charge),
}

/// What one change of a session did that a boss may hear of.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionChange {
    /// The session as the change left it.
    pub session: SessionView,
    pub happened: Vec<Happened>,
    /// The whole reply its last turn ended on, when Desk heard it whole.
    pub reply: Option<String>,
}

/// What [`Happened::Stopped`] says of a session the person closed in its
/// terminal.
pub const CLOSED_IN_TERMINAL: &str = "closed in its terminal";

#[derive(Debug, Clone, PartialEq)]
pub enum Happened {
    /// Its turn ended, done.
    Finished,
    /// Its turn ended on a question.
    Asked(ItemQuestion),
    /// Its turn failed: on a limit, an error, a refusal.
    Failed,
    /// It stopped by itself or was lost, in words.
    Stopped(String),
    /// The person's own words into it, at its terminal or from Desk.
    PersonSaid(String),
}

/// The notices one change makes, addressed to the bosses that hear of it.
#[async_trait]
pub trait Addressed: Send + Sync {
    /// Writes them on `tx`, the transaction the change is written in.
    async fn record(&self, tx: &Transaction<'_>) -> Result<()>;
    /// Whether every one of them is there already, as `tx` reads it. Ones
    /// that can't say aren't: told twice is better than not told.
    async fn recorded(&self, _tx: &Transaction<'_>) -> Result<bool> {
        Ok(false)
    }
    /// Once that transaction has committed: what they wake may read them.
    async fn committed(&self) {}
}

/// A session's change whose bosses are still to be told, tried until they
/// are. A commit whose answer is lost may have told them all the same, and
/// another boss may have the session by the next try: what that try made is
/// kept, and looked for before the change is told to whom it is for then.
pub(crate) struct Untold {
    pub(crate) change: SessionChange,
    /// What each try made whose commit didn't say it was written.
    unsure: parking_lot::Mutex<Vec<Arc<dyn Addressed>>>,
}

impl Untold {
    pub(crate) fn of(change: SessionChange) -> Self {
        Self {
            change,
            unsure: Default::default(),
        }
    }

    /// Keeps what a try made whose commit failed: it may be written.
    pub(crate) fn may_be_told(&self, notices: Arc<dyn Addressed>) {
        self.unsure.lock().push(notices);
    }

    /// The tries that may have told it, oldest first.
    pub(crate) fn may_have_told(&self) -> Vec<Arc<dyn Addressed>> {
        self.unsure.lock().clone()
    }
}

/// The hub's side: who hears of what Desk records, and in what words.
#[async_trait]
pub trait BossNotices: Send + Sync {
    /// The bosses that hear of what Desk records now; none while none
    /// does, and Desk then writes as it always has.
    async fn listening(&self) -> Option<Box<dyn Listening>>;

    /// [`Self::listening`], for what can be told again later: an error when
    /// a boss can't be looked up now but may be then
    /// ([`crate::store::told_later`]). One that never can be is left out, so
    /// the others still hear.
    async fn all_listening(&self) -> Result<Option<Box<dyn Listening>>> {
        Ok(self.listening().await)
    }
}

/// The bosses that hear of what Desk records, found before the change's
/// transaction opens: a line or a charge is addressed with nothing more
/// read, so its rows are never held while the hub looks things up.
#[async_trait]
pub trait Listening: Send + Sync {
    /// The notices `noticed` makes; none when no boss hears of it.
    async fn address(&self, noticed: Noticed<'_>) -> Option<Box<dyn Addressed>>;
}

#[cfg(test)]
mod tests;
