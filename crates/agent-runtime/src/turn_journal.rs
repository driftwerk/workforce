//! A turn's record of its tool calls as they happen, so a turn that dies with
//! its process is taken up where it stopped rather than rerun: the calls that
//! returned are replayed, and work a call left running is collected.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use eyre::Result;

use crate::runner::ToolInvocation;

/// What a collected call answers when its tool cannot say how it ended.
pub const OUTCOME_UNKNOWN: &str = "This call was interrupted by a restart and its outcome is \
     unknown. Check what it did before repeating it.";

/// Where a turn records its tool calls as they happen.
#[async_trait]
pub trait TurnJournal: Send + Sync {
    /// Call `call` started work that outlives this process; `input` is the
    /// call's input as the transcript keeps it, and `plan` is what its tool
    /// needs to collect that work later.
    async fn pending(
        &self,
        call: &str,
        tool: &str,
        input: &serde_json::Value,
        plan: serde_json::Value,
    ) -> Result<()>;

    /// Call `call`'s work reached `mark`.
    async fn checkpoint(&self, call: &str, mark: &str) -> Result<()>;

    /// Call `call` returned. Recording it is best effort: the turn's own
    /// save still keeps the call if the journal cannot.
    async fn finished(&self, call: &str, invocation: &ToolInvocation);
}

/// Work an interrupted turn left running, to collect before the next turn's
/// first round.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingCall {
    pub call: String,
    pub tool: String,
    /// As the transcript keeps it, secrets as markers.
    pub input: serde_json::Value,
    pub plan: serde_json::Value,
    /// The last mark the work reached, if any.
    pub checkpoint: Option<String>,
}

/// The tool call a tool is executing in: its id, its input as the transcript
/// keeps it, and the journal of the turn it belongs to.
#[derive(Clone)]
pub struct ToolCall {
    id: String,
    input: serde_json::Value,
    journal: Option<Arc<dyn TurnJournal>>,
    /// When whoever made the call stops waiting for it, or the work it is
    /// part of is cut off, where either is known.
    waits_until: Option<Instant>,
}

tokio::task_local! {
    static CURRENT_TOOL_CALL: ToolCall;
    /// When the work running now is cut off by whoever runs it.
    static ENDS_AT: Option<Instant>;
}

/// `work`, which its caller cuts off after `limit`: the calls made in it know
/// how long they have ([`ToolCall::time_left`]). It cuts nothing off itself.
pub async fn ends_within<F: Future>(limit: Duration, work: F) -> F::Output {
    let at = sooner(ends_at(), Instant::now().checked_add(limit));
    ENDS_AT.scope(at, work).await
}

/// [`ends_within`] what [`ends_at`] said where `work` was started, for work
/// that goes on in a task of its own.
pub async fn ends_by<F: Future>(at: Option<Instant>, work: F) -> F::Output {
    ENDS_AT.scope(at, work).await
}

/// When the work running now is cut off, where that is known.
pub fn ends_at() -> Option<Instant> {
    ENDS_AT.try_with(|at| *at).ok().flatten()
}

fn sooner(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    a.into_iter().chain(b).min()
}

impl ToolCall {
    /// A new call of the turn journalled by `journal`.
    pub fn new(journal: Option<Arc<dyn TurnJournal>>, input: serde_json::Value) -> Self {
        Self::resumed(uuid::Uuid::new_v4().to_string(), journal, input)
    }

    /// Call `id` again, to collect what it left running.
    pub fn resumed(
        id: String,
        journal: Option<Arc<dyn TurnJournal>>,
        input: serde_json::Value,
    ) -> Self {
        Self {
            id,
            input,
            journal,
            waits_until: ends_at(),
        }
    }

    /// This call, made now by a client that gives up on it after `patience`.
    pub fn given_up_after(self, patience: Duration) -> Self {
        self.over_by(Instant::now().checked_add(patience))
    }

    /// This call, over by `at` too, when that is sooner.
    pub fn over_by(self, at: Option<Instant>) -> Self {
        Self {
            waits_until: sooner(self.waits_until, at),
            ..self
        }
    }

    /// How long whoever made the call will still wait for it, or the work it
    /// is part of still has; `None` where nothing says they ever stop.
    pub fn time_left(&self) -> Option<Duration> {
        self.waits_until
            .map(|until| until.saturating_duration_since(Instant::now()))
    }

    /// The call the running tool was invoked in; `None` outside a turn.
    pub fn current() -> Option<Self> {
        CURRENT_TOOL_CALL.try_with(Clone::clone).ok()
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Run `fut` as this call's tool execution.
    pub async fn scope<F: Future>(self, fut: F) -> F::Output {
        CURRENT_TOOL_CALL.scope(self, fut).await
    }

    /// Record that this call started work that outlives the process. A turn
    /// without a journal has nowhere to record it, and nothing to resume.
    pub async fn pending(&self, tool: &str, plan: serde_json::Value) -> Result<()> {
        match &self.journal {
            Some(journal) => journal.pending(&self.id, tool, &self.input, plan).await,
            None => Ok(()),
        }
    }

    /// Record that this call's work reached `mark`, before acting on it.
    pub async fn checkpoint(&self, mark: &str) -> Result<()> {
        match &self.journal {
            Some(journal) => journal.checkpoint(&self.id, mark).await,
            None => Ok(()),
        }
    }

    pub(crate) async fn finished(&self, invocation: &ToolInvocation) {
        if let Some(journal) = &self.journal {
            journal.finished(&self.id, invocation).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn call() -> ToolCall {
        ToolCall::new(None, serde_json::Value::Null)
    }

    #[tokio::test]
    async fn a_call_has_no_longer_than_the_work_around_it() {
        assert_eq!(call().time_left(), None);
        let left = |call: ToolCall| call.time_left().expect("a limit");
        ends_within(10 * MINUTE, async {
            assert!(left(call()) <= 10 * MINUTE);
            assert!(left(call().given_up_after(60 * MINUTE)) <= 10 * MINUTE);
            assert!(left(call().given_up_after(MINUTE)) <= MINUTE);
            // Work inside it has what is left of it, at most.
            ends_within(60 * MINUTE, async {
                assert!(left(call()) <= 10 * MINUTE);
            })
            .await;
            // A task of its own knows only what it is told.
            let at = ends_at();
            let told = tokio::spawn(async move {
                let untold = call().time_left();
                (untold, ends_by(at, async { call().time_left() }).await)
            });
            let (untold, told) = told.await.unwrap();
            assert_eq!(untold, None);
            assert!(told.expect("a limit") <= 10 * MINUTE);
        })
        .await;
    }
}
