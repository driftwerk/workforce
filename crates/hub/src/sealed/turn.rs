//! Sealed memory from inside a turn: what the memory and notes tools keep
//! and recall. A keep is sealed to every scope the turn has read, and to
//! [`PRIVATE`] when asked (or nothing else applies), so nothing read under a
//! stricter scope is ever kept under a looser one. Anything sealed kept or
//! recalled marks the turn with its scopes ([`workforce_agent::personal`]),
//! so the turn keeps nothing plain and sends nothing on after it.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::ToolResult;
use workforce_common::seal::{Scopes, PRIVATE, SEALED_SCOPES_KEY};
use workforce_common::session::PERSONAL_READ_KEY;

use super::{rank, Owner, SealedItem, SealedMemory};

/// What a keep is told on a hub with nowhere to keep it sealed.
pub(crate) const SEALED_NOWHERE: &str = "Nothing is kept from this conversation: this hub has nowhere to keep it sealed to the person, so it stays in this conversation alone.";

/// What a keep is told when the person keeps as much sealed as one may.
pub(crate) const SEALED_FULL: &str = "The person keeps as much sealed with you as one may: forget what is no longer needed first (memory `sealed` lists it).";

/// What a forget of an item that isn't theirs, or isn't readable here, is told.
pub(crate) const SEALED_UNKNOWN: &str =
    "No sealed item of the person's with that id can be read here.";

/// Sealed memory for the person in scope with `agent`, in the turn in hand.
pub(crate) struct InTurn {
    memory: Arc<SealedMemory>,
    owner: Owner,
}

/// The person in scope's sealed memory with `agent`; why not, in words,
/// when the hub keeps none or no one is in scope.
pub(crate) fn in_turn(
    memory: Option<Arc<SealedMemory>>,
    agent: &str,
) -> std::result::Result<InTurn, &'static str> {
    let memory = memory.ok_or(SEALED_NOWHERE)?;
    let identity = crate::user_config::current_identity_id().ok_or(SEALED_NOWHERE)?;
    Ok(InTurn {
        memory,
        owner: Owner {
            identity,
            agent: agent.to_string(),
        },
    })
}

/// The seal a keep in the turn in hand takes: every scope it has read, and
/// [`PRIVATE`] when `private` or it has read none.
pub(crate) fn seal_for_keep(private: bool) -> Scopes {
    let read = workforce_agent::personal::scopes();
    let private = (private || read.is_empty()).then(|| PRIVATE.to_string());
    read.into_iter().chain(private).collect()
}

/// What a tool's answer carries once it brought sealed `scopes` into the
/// turn: read back, it marks whatever reads it as having read them.
pub(crate) fn marked(mut output: Value, scopes: &Scopes) -> Value {
    if !scopes.is_empty() {
        output[PERSONAL_READ_KEY] = json!(true);
        output[SEALED_SCOPES_KEY] = json!(scopes);
    }
    output
}

/// What a sealed keep's answer says of it.
const KEPT_NOTE: &str = "Kept sealed to the person: recalled (memory `recall`) only where every one of its scopes may be read, never shared. Layer, visibility, tags and lessons don't apply to a sealed item.";

/// A tool's answer for `item`, just kept sealed.
pub(crate) fn kept(item: &SealedItem) -> Value {
    marked(
        json!({
            "memory_id": item.id,
            "content": item.content,
            "scopes": item.scopes,
            "status": "sealed",
            "note": KEPT_NOTE,
        }),
        &item.scopes,
    )
}

/// A tool's answer for what `act` does with the sealed memory of the person
/// in scope with `agent`: its output, or why not, in words.
pub(crate) async fn answer<F, Fut>(
    memory: Option<Arc<SealedMemory>>,
    agent: &str,
    start: Instant,
    act: F,
) -> Result<ToolResult>
where
    F: FnOnce(InTurn) -> Fut,
    Fut: Future<Output = Result<std::result::Result<Value, &'static str>>>,
{
    let elapsed = || start.elapsed().as_millis() as u64;
    let answered = match in_turn(memory, agent) {
        Ok(turn) => act(turn).await?,
        Err(why) => Err(why),
    };
    Ok(match answered {
        Ok(output) => ToolResult::success(output, elapsed()),
        Err(why) => ToolResult::failure(why, elapsed()),
    })
}

/// What a keep that couldn't be sealed is told of its bank details.
pub(crate) const KEPT_MASKED: &str = "Its bank and financial details are kept masked (their last four) because it couldn't be kept sealed here:";

/// How a keep of content holding a bank or financial identifier went.
pub(crate) enum FinancialKeep {
    /// Kept sealed to the person: the tool's answer.
    Sealed(Value),
    /// Not kept: the person keeps as much sealed as one may.
    Full,
    /// To be kept plain, masked: the content to keep, and the note saying why.
    Masked { content: String, note: String },
}

/// Keeps `content`, which holds a bank or financial identifier, sealed to
/// the person in scope with `agent` ([`PRIVATE`] and every scope the turn
/// read); where it can't be sealed, the content masked to keep plain.
pub(crate) async fn keep_financial(
    memory: Option<Arc<SealedMemory>>,
    agent: &str,
    content: &str,
) -> Result<FinancialKeep> {
    let sealed = match in_turn(memory, agent) {
        Ok(turn) => turn.keep(content, true).await?,
        Err(why) => Err(why),
    };
    Ok(match sealed {
        Ok(item) => FinancialKeep::Sealed(kept(&item)),
        Err(SEALED_FULL) => FinancialKeep::Full,
        Err(why) => FinancialKeep::Masked {
            content: workforce_common::financial::masked_text(content),
            note: format!("{KEPT_MASKED} {why}"),
        },
    })
}

pub(crate) fn scopes_of(items: &[SealedItem]) -> Scopes {
    items
        .iter()
        .flat_map(|i| i.scopes.iter().cloned())
        .collect()
}

impl InTurn {
    /// Keeps `content` sealed ([`seal_for_keep`]) where that seal may be
    /// read; the item, or why not in words.
    pub(crate) async fn keep(
        &self,
        content: &str,
        private: bool,
    ) -> Result<std::result::Result<SealedItem, &'static str>> {
        let seal = seal_for_keep(private);
        if let Some(why) = crate::personal_access::seal_refusal(&seal) {
            return Ok(Err(why));
        }
        workforce_agent::personal::mark_scopes(&seal);
        Ok(self
            .memory
            .keep(&self.owner, &seal, content)
            .await?
            .ok_or(SEALED_FULL))
    }

    /// The `max` items readable here that best match `query`, of those kept
    /// since `from` and until `to` where given; the turn marked with their
    /// scopes.
    pub(crate) async fn recall(
        &self,
        query: &str,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        max: usize,
    ) -> Result<Vec<SealedItem>> {
        let mut readable = self.readable().await?;
        readable.retain(|item| {
            from.is_none_or(|from| item.kept_at >= from) && to.is_none_or(|to| item.kept_at <= to)
        });
        let found = rank(readable, query, max);
        workforce_agent::personal::mark_scopes(&scopes_of(&found));
        Ok(found)
    }

    /// Every item readable here that matches `query` (all of them when it
    /// is blank), the turn marked with their scopes; why not, in words,
    /// where nothing sealed may be read.
    pub(crate) async fn list(
        &self,
        query: &str,
    ) -> Result<std::result::Result<Vec<SealedItem>, &'static str>> {
        if let Some(why) = nothing_readable() {
            return Ok(Err(why));
        }
        Ok(Ok(self
            .recall(query, None, None, super::SEALED_MAX)
            .await?))
    }

    /// Forgets the item `id` when it is the person's and readable here.
    pub(crate) async fn forget(&self, id: Uuid) -> Result<std::result::Result<(), &'static str>> {
        let wanted = super::item_id(id);
        if !self.readable().await?.iter().any(|i| i.id == wanted) {
            return Ok(Err(SEALED_UNKNOWN));
        }
        Ok(match self.memory.forget(&self.owner, id).await? {
            true => Ok(()),
            false => Err(SEALED_UNKNOWN),
        })
    }

    /// Forgets everything the person sealed with this agent, in every scope,
    /// only with the person there: it can't be undone.
    pub(crate) async fn forget_all(&self) -> Result<std::result::Result<usize, &'static str>> {
        if let Some(why) = crate::personal_access::attended_refusal() {
            return Ok(Err(why));
        }
        Ok(Ok(self.memory.forget_all(&self.owner).await?))
    }

    /// The person's items whose every scope may be read here; none, and
    /// nothing opened, where no scope may be.
    async fn readable(&self) -> Result<Vec<SealedItem>> {
        let here = crate::personal_access::readable_scopes();
        if here.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .memory
            .items(&self.owner)
            .await?
            .into_iter()
            .filter(|i| i.scopes.is_subset(&here))
            .collect())
    }
}

/// Why nothing sealed may be read in the run in hand; `None` when some
/// scope may.
fn nothing_readable() -> Option<&'static str> {
    crate::personal_access::readable_scopes()
        .is_empty()
        .then(|| crate::personal_access::seal_refusal(&Scopes::from([PRIVATE.to_string()])))
        .flatten()
}
