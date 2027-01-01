//! Process-wide shutdown state.
//!
//! Set once when the drain sequence begins. Turn teardown paths consult it to
//! distinguish a user-initiated stop (end the session's turn record — the user
//! chose to abandon the turn) from a shutdown-initiated cancel (leave the
//! record — the successor instance's resume sweep re-runs the turn from the
//! saved transcript).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};
use workforce_common::session::SessionStore;

use crate::agent_registry::AgentRegistry;

static SHUTTING_DOWN: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);

pub fn begin() {
    SHUTTING_DOWN.cancel();
}

pub fn in_progress() -> bool {
    SHUTTING_DOWN.is_cancelled()
}

/// Resolves once the drain sequence has begun.
pub fn begun() -> WaitForCancellationFuture<'static> {
    SHUTTING_DOWN.cancelled()
}

/// Work still settling what it owes the person, counted by the drain.
static SETTLING: AtomicUsize = AtomicUsize::new(0);

/// How much work is still settling ([`Settling`]): the drain waits for it,
/// as it does for in-flight turns.
pub fn settling() -> usize {
    SETTLING.load(Ordering::Acquire)
}

/// Work the drain waits for while it is held, such as an answer of the
/// person's on its way to their boss: told to them as lost, when the drain
/// ends its wait, before the process goes.
pub struct Settling(());

impl Settling {
    pub fn begin() -> Self {
        SETTLING.fetch_add(1, Ordering::AcqRel);
        Self(())
    }
}

impl Drop for Settling {
    fn drop(&mut self) {
        SETTLING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Waits until nothing is settling, `within` at most: whether nothing is.
pub async fn settled(within: Duration) -> bool {
    tokio::time::timeout(within, async {
        while settling() > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok()
}

/// How long the drain waits for ended detached work to unwind.
const DETACHED_GRACE: Duration = Duration::from_secs(5);

/// Work that runs outside an agent runner, such as a `/cc` turn or a fan-out
/// wave, whose rounds a successor collects once this process lets go of them.
static DETACHED: LazyLock<DetachedWork> = LazyLock::new(DetachedWork::default);

#[derive(Default)]
struct DetachedWork {
    tasks: Mutex<HashMap<u64, AbortHandle>>,
    next: AtomicU64,
    gone: Notify,
}

impl DetachedWork {
    fn tasks(&self) -> std::sync::MutexGuard<'_, HashMap<u64, AbortHandle>> {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register(&'static self, task: AbortHandle) -> Detached {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.tasks().insert(id, task);
        Detached { work: self, id }
    }

    /// End every registered task and wait, up to `grace`, for each to let go
    /// of its guard, so that none still runs once claims are released. Their
    /// rounds' jobs keep running: with the drain begun, a round let go of
    /// leaves its job for the successor.
    async fn end(&self, grace: Duration) -> usize {
        let ended = {
            let tasks = self.tasks();
            tasks.values().for_each(AbortHandle::abort);
            tasks.len()
        };
        let unwound = async {
            loop {
                let mut gone = std::pin::pin!(self.gone.notified());
                gone.as_mut().enable();
                if self.tasks().is_empty() {
                    return;
                }
                gone.await;
            }
        };
        if tokio::time::timeout(grace, unwound).await.is_err() {
            tracing::warn!(
                left = self.tasks().len(),
                "detached work still unwinding as the drain releases its claims"
            );
        }
        ended
    }
}

/// A task registered to be ended before the drain releases its claims, for
/// as long as this is held.
pub struct Detached {
    work: &'static DetachedWork,
    id: u64,
}

impl Detached {
    pub fn register(task: AbortHandle) -> Self {
        DETACHED.register(task)
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        self.work.tasks().remove(&self.id);
        self.work.gone.notify_waiters();
    }
}

/// Finish the drain for turns that outlived the natural wait: cancel them
/// cooperatively, give them `grace` to unwind their teardown (which, with
/// [`in_progress`] set, leaves their sessions marked for resume), abort any
/// that still haven't, end the detached work, then bulk-release every turn
/// claim this process owns. The bulk release is the load-bearing guarantee —
/// no claim outlives the process no matter how its turn died — and nothing
/// that could still post or release after it is left running.
pub async fn finish_drain(registry: &AgentRegistry, grace: Duration) -> (usize, u64) {
    let services = registry.all_services();

    let mut cancelled = 0usize;
    for svc in &services {
        for handle in svc.active_runners.read().await.values() {
            handle.cancel_token.cancel();
            cancelled += 1;
        }
    }
    if cancelled > 0 {
        tokio::time::sleep(grace).await;
        for svc in &services {
            for handle in svc.active_runners.read().await.values() {
                handle.abort();
            }
        }
    }

    let cancelled = cancelled + DETACHED.end(DETACHED_GRACE).await;
    (cancelled, release_owned_claims(registry).await)
}

/// How long the stop waits for one release of this process's turn claims.
/// There are two, and Desk ends its own hub 20 s after asking it to stop.
const RELEASE_WITHIN: Duration = Duration::from_secs(2);

/// Bulk-delete every turn claim owned by this process, waiting
/// [`RELEASE_WITHIN`] at most. Idempotent; called once inside
/// [`finish_drain`] and once more at the very end of shutdown to catch a
/// renewal upsert that was already in flight when the drain began.
///
/// A claim not released in time runs out by itself: another hub may take it
/// once this process's heartbeat is 90 s old (the store's
/// `HEARTBEAT_STALE_SECS`), or at the claim's own expiry where there is no
/// heartbeat.
pub async fn release_owned_claims(registry: &AgentRegistry) -> u64 {
    let stores = registry
        .all_services()
        .iter()
        .map(|svc| (svc.agent_id.to_string(), Arc::clone(&svc.sessions)))
        .collect();
    release_within(stores, RELEASE_WITHIN).await
}

/// Releases the claims in each of `stores`, waiting `within` at most for them
/// all: how many were released, or none where that isn't known in time. The
/// store calls block their thread, so they are made on the blocking pool,
/// where the limit can leave them.
async fn release_within(stores: Vec<(String, Arc<dyn SessionStore>)>, within: Duration) -> u64 {
    let releasing = tokio::task::spawn_blocking(move || {
        let mut released = 0u64;
        for (agent, sessions) in stores {
            match sessions.release_owned_turn_claims() {
                Ok(n) => released += n,
                Err(e) => {
                    tracing::warn!(error = %e, agent = %agent, "Releasing owned turn claims failed")
                }
            }
        }
        released
    });
    match tokio::time::timeout(within, releasing).await {
        Ok(Ok(released)) => released,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "Releasing owned turn claims did not complete");
            0
        }
        Err(_) => {
            tracing::warn!(
                limit_secs = within.as_secs_f64(),
                "releasing owned turn claims ran past its limit: the stop goes on, and a claim left behind runs out by itself"
            );
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::mpsc;
    use std::time::Instant;
    use tokio::sync::oneshot;
    use workforce_common::session::{
        ArchivePage, DeletedMessage, InMemorySessionStore, InterruptedTurn, JournalEntry,
        RedactionStats, Session, SessionContextUsage, SessionExport, SessionMessage,
        SessionSearchResult, SessionStats, SetAside, SetAsideRows, ToolCallRecord, TranscriptEntry,
        TurnPrincipal,
    };

    #[tokio::test]
    async fn detached_work_is_ended_and_waited_for_once_the_drain_lets_go() {
        let work: &'static DetachedWork = Box::leak(Box::default());
        let (unwound_tx, unwound) = tokio::sync::oneshot::channel();
        let running = tokio::spawn(std::future::pending::<()>());
        let guard = work.register(running.abort_handle());
        let owner = tokio::spawn(async move {
            let _ = running.await;
            drop(guard);
            let _ = unwound_tx.send(());
        });
        drop(work.register(tokio::spawn(async {}).abort_handle()));

        assert_eq!(work.end(Duration::from_secs(5)).await, 1);
        assert!(work.tasks().is_empty(), "the drain waited for it to unwind");
        unwound.await.unwrap();
        owner.await.unwrap();
        assert_eq!(work.end(Duration::from_secs(5)).await, 0);
    }

    /// A store whose release of this process's claims blocks its thread, as a
    /// call to a database does, until `held`'s sender goes.
    struct Unanswered {
        inner: InMemorySessionStore,
        held: Mutex<Option<oneshot::Receiver<()>>>,
    }

    macro_rules! delegated {
        ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
            $(fn $name(&self, $($arg: $ty),*) -> $ret {
                self.inner.$name($($arg),*)
            })*
        };
    }

    impl SessionStore for Unanswered {
        fn release_owned_turn_claims(&self) -> eyre::Result<u64> {
            let held = self.held.lock().unwrap().take().expect("asked once");
            tokio::task::block_in_place(|| {
                let _ = tokio::runtime::Handle::current().block_on(held);
            });
            Ok(0)
        }

        delegated! {
        end_turn(session_id: &str, token: &str) -> eyre::Result<bool>;
        find(channel: &str, owner: &str) -> eyre::Result<Option<Session>>;
        get_or_create(channel: &str, owner: &str, agent_id: &str) -> eyre::Result<Session>;
        save(session: &Session) -> eyre::Result<()>;
        begin_turn(session_id: &str, message_id: Option<&str>, principal: &TurnPrincipal) -> eyre::Result<String>;
        live_turns(session_ids: &[String]) -> eyre::Result<HashMap<String, String>>;
        journal_append(session_id: &str, entry: &JournalEntry) -> eyre::Result<()>;
        journal(session_id: &str) -> eyre::Result<Vec<JournalEntry>>;
        journal_clear(session_id: &str) -> eyre::Result<()>;
        journals(prefix: &str) -> eyre::Result<Vec<String>>;
        merge_metadata(session_id: &str, patch: serde_json::Map<String, serde_json::Value>, remove: &[&str]) -> eyre::Result<()>;
        take_pass(session_id: &str, passes: u32) -> eyre::Result<bool>;
        claim_store_owned(session_id: &str, key: &str) -> eyre::Result<Option<serde_json::Value>>;
        settle_store_owned(session_id: &str, key: &str, value: Option<serde_json::Value>) -> eyre::Result<bool>;
        interrupted_turns() -> eyre::Result<Vec<InterruptedTurn>>;
        get(session_id: &str) -> eyre::Result<Option<Session>>;
        list(channel: Option<&str>, limit: usize) -> eyre::Result<Vec<Session>>;
        owners() -> eyre::Result<BTreeMap<String, usize>>;
        delete(session_id: &str) -> eyre::Result<()>;
        read_transcript(session_id: &str) -> eyre::Result<Vec<TranscriptEntry>>;
        export_session(session_id: &str) -> eyre::Result<SessionExport>;
        session_stats(session_id: &str) -> eyre::Result<SessionStats>;
        reset_session(session_id: &str) -> eyre::Result<()>;
        set_session_model(session_id: &str, model: Option<String>) -> eyre::Result<()>;
        set_session_label(session_id: &str, label: Option<String>) -> eyre::Result<()>;
        set_session_owner(session_id: &str, owner: &str, label: Option<String>) -> eyre::Result<()>;
        get_context_usage(session_id: &str) -> eyre::Result<SessionContextUsage>;
        get_session_tool_calls(session_id: &str) -> eyre::Result<Vec<ToolCallRecord>>;
        delete_message(session_id: &str, message_id: &str) -> eyre::Result<()>;
        search_sessions(query: &str, limit: usize) -> eyre::Result<Vec<SessionSearchResult>>;
        truncate_from_message(session_id: &str, message_id: &str) -> eyre::Result<()>;
        delete_person_message(session_id: &str, message_id: &str) -> eyre::Result<DeletedMessage>;
        set_aside_from(session_id: &str, aside: &SetAside<'_>) -> eyre::Result<SetAsideRows>;
        scrub_session(session_id: &str, dry_run: bool) -> eyre::Result<RedactionStats>;
        append_to_archive(session_id: &str, message: &SessionMessage) -> eyre::Result<()>;
        read_archive_page(session_id: &str, before_id: Option<&str>, limit: usize) -> eyre::Result<ArchivePage>;
        read_archive_message(session_id: &str, message_id: &str) -> eyre::Result<Option<TranscriptEntry>>;
        }
    }

    #[test]
    fn a_release_never_answered_does_not_hold_up_the_stop() {
        const WITHIN: Duration = Duration::from_millis(200);
        let (answer, held) = oneshot::channel();
        let (tell, told) = mpsc::channel();
        // On a thread of its own, so that a wait with no end fails the test.
        std::thread::spawn(move || {
            let (lines, _logging, _others) = crate::log_testing::Lines::capture();
            let runtime = crate::log_testing::runtime();
            let store: Arc<dyn SessionStore> = Arc::new(Unanswered {
                inner: InMemorySessionStore::new(),
                held: Mutex::new(Some(held)),
            });
            let began = Instant::now();
            let released =
                runtime.block_on(release_within(vec![("alice".to_string(), store)], WITHIN));
            // Closed as the process closes it, with the call still held.
            runtime.shutdown_timeout(WITHIN);
            let _ = tell.send((released, began.elapsed(), lines.text()));
        });
        let (released, took, log) = told
            .recv_timeout(Duration::from_secs(20))
            .expect("the stop never ended");
        drop(answer);
        assert_eq!(released, 0);
        assert!(took >= WITHIN, "{took:?}");
        assert!(log.contains("ran past its limit"), "{log}");
    }
}
