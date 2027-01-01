//! Where the messages a turn has taken in came from, for what it keeps of
//! them to carry.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use parking_lot::Mutex;
use workforce_core::origin::MessageOrigin;

/// The origins of the person's messages one turn has taken in so far: the
/// one it began on, and each follow-up once its run has it.
#[derive(Default)]
pub struct TurnOrigins {
    taken: Mutex<BTreeSet<MessageOrigin>>,
    handed: Mutex<Vec<Handed>>,
}

/// Messages handed to a turn that its run may not have yet.
struct Handed {
    origins: Vec<MessageOrigin>,
    /// Whether the run has them.
    taken: Box<dyn Fn() -> bool + Send + Sync>,
}

impl std::fmt::Debug for TurnOrigins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TurnOrigins").field(&self.so_far()).finish()
    }
}

impl TurnOrigins {
    /// Of a turn that has taken in messages from `origins`.
    pub fn of(origins: impl IntoIterator<Item = MessageOrigin>) -> Arc<Self> {
        Arc::new(Self {
            taken: Mutex::new(origins.into_iter().collect()),
            handed: Mutex::default(),
        })
    }

    /// Notes that the turn took in messages from `origins`.
    pub fn take_in(&self, origins: impl IntoIterator<Item = MessageOrigin>) {
        self.taken.lock().extend(origins);
    }

    /// Notes that the turn was handed messages from `origins`, and has them
    /// once `taken` says so.
    pub fn take_in_once(
        &self,
        origins: Vec<MessageOrigin>,
        taken: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        let taken = Box::new(taken);
        self.handed.lock().push(Handed { origins, taken });
    }

    pub fn so_far(&self) -> Vec<MessageOrigin> {
        let handed = self.handed.lock();
        let since = handed.iter().filter(|handed| (handed.taken)());
        let since = since.flat_map(|handed| handed.origins.iter().copied());
        let mut all = self.taken.lock().clone();
        all.extend(since);
        all.into_iter().collect()
    }
}

tokio::task_local! {
    static TURN_ORIGINS: Arc<TurnOrigins>;
}

/// Runs `fut` as part of the turn `origins` are of, or of what was said
/// before when it keeps that instead.
pub fn within<F: Future>(
    origins: Arc<TurnOrigins>,
    fut: F,
) -> tokio::task::futures::TaskLocalFuture<Arc<TurnOrigins>, F> {
    TURN_ORIGINS.scope(origins, fut)
}

/// [`within`], for blocking work.
pub fn sync_within<T>(origins: Arc<TurnOrigins>, f: impl FnOnce() -> T) -> T {
    TURN_ORIGINS.sync_scope(origins, f)
}

/// The turn running here's, to carry across a spawn.
pub fn current() -> Option<Arc<TurnOrigins>> {
    TURN_ORIGINS.try_with(Arc::clone).ok()
}

/// Where what is kept here came from: nowhere known outside a turn.
pub fn so_far() -> Vec<MessageOrigin> {
    TURN_ORIGINS
        .try_with(|origins| origins.so_far())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::SessionContext;
    use workforce_core::origin::{App, Mode};

    /// A follow-up's origin is the turn's once its run has it, not before.
    #[test]
    fn a_follow_up_counts_once_the_run_has_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let aloud = MessageOrigin::new(App::Iphone, Mode::Voice);
        let typed = MessageOrigin::new(App::Desk, Mode::Text);
        let origins = TurnOrigins::of([typed]);
        let read = Arc::new(AtomicBool::new(false));
        let has = Arc::clone(&read);
        origins.take_in_once(vec![aloud], move || has.load(Ordering::SeqCst));
        assert_eq!(origins.so_far(), [typed]);
        read.store(true, Ordering::SeqCst);
        assert_eq!(origins.so_far(), [typed, aloud]);
    }

    /// What a tool keeps in its own task is the turn's, follow-ups taken in
    /// since it began with it.
    #[tokio::test]
    async fn a_spawned_tool_task_keeps_the_turns_origins() {
        let aloud = MessageOrigin::new(App::Iphone, Mode::Voice);
        let typed = MessageOrigin::new(App::Desk, Mode::Text);
        let origins = TurnOrigins::of([aloud]);
        let kept = within(Arc::clone(&origins), async {
            let tool = SessionContext::capture();
            origins.take_in([typed]);
            tool.spawn(async { so_far() }).await.unwrap()
        })
        .await;
        assert_eq!(kept, [typed, aloud]);
        assert!(so_far().is_empty(), "nowhere outside a turn");
    }
}
