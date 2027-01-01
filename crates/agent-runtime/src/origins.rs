//! Where the messages a turn has taken in came from, for what it keeps of
//! them to carry.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use parking_lot::Mutex;
use workforce_core::origin::MessageOrigin;

/// The origins of the person's messages one turn has taken in so far: the
/// one it began on, and each follow-up once its run has it.
#[derive(Debug, Default)]
pub struct TurnOrigins(Mutex<BTreeSet<MessageOrigin>>);

impl TurnOrigins {
    /// Of a turn that has taken in messages from `origins`.
    pub fn of(origins: impl IntoIterator<Item = MessageOrigin>) -> Arc<Self> {
        let origins = origins.into_iter().collect();
        Arc::new(Self(Mutex::new(origins)))
    }

    /// Notes that the turn took in messages from `origins`.
    pub fn take_in(&self, origins: impl IntoIterator<Item = MessageOrigin>) {
        self.0.lock().extend(origins);
    }

    pub fn so_far(&self) -> Vec<MessageOrigin> {
        self.0.lock().iter().copied().collect()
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
