//! What Desk records that a boss running as one conversation hears of
//! (DW-868): a session's turn ending, its question, its failure, a request
//! it waits on, the person's own words in it or taking it back, a
//! session's ask on its line, and a boss's message that never went in.
//! Each notice goes into the boss's inbox in the same transaction as the
//! change it reports, so a crash never loses one and a retry never doubles
//! one. The hub says which bosses hear of a change, and in what words.

use async_trait::async_trait;
use eyre::Result;
use tokio_postgres::Transaction;

use crate::charge::Charge;
use crate::crew::ItemQuestion;
use crate::floor::Outcome;
use crate::line::LineMessage;
use crate::model::{PendingApproval, SessionView};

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

#[derive(Debug, Clone, PartialEq)]
pub enum Happened {
    /// Its turn ended as `Outcome` says; one that asked is [`Happened::Asked`].
    Ended(Outcome),
    /// Its turn ended on a question.
    Asked(ItemQuestion),
    /// It waits on a permission request.
    Requested(Box<PendingApproval>),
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
    /// Once that transaction has committed: what they wake may read them.
    async fn committed(&self) {}
}

/// The hub's side: who hears of what Desk records, and in what words.
#[async_trait]
pub trait BossNotices: Send + Sync {
    /// Whether any boss hears of what Desk records now: while none does,
    /// Desk writes as it always has.
    fn listening(&self) -> bool;
    /// The notices `noticed` makes; none when no boss hears of it.
    async fn address(&self, noticed: Noticed<'_>) -> Result<Option<Box<dyn Addressed>>>;
}

#[cfg(test)]
mod tests;
