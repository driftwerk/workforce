//! A turn whose message is kept only when a last look lets it: made once the
//! turn is set up, its conversation compacted if it had to be, just before
//! the message is saved. A turn it refuses keeps nothing and asks no model
//! for an answer.

use std::future::Future;
use std::sync::Arc;

use eyre::Result;
use futures::future::BoxFuture;

/// The look: an error is why the message isn't kept.
pub(crate) type Look = Arc<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>;

tokio::task_local! {
    static LOOK: Look;
}

/// Runs `turn`, its message kept only if `look`, when there is one, lets it.
pub(crate) async fn kept_if<F: Future>(look: Option<Look>, turn: F) -> F::Output {
    match look {
        Some(look) => LOOK.scope(look, turn).await,
        None => turn.await,
    }
}

/// What the look of the turn being set up says now; nothing against it when
/// it has none.
pub(crate) async fn looked() -> Result<()> {
    match LOOK.try_with(Arc::clone) {
        Ok(look) => look().await,
        Err(_) => Ok(()),
    }
}
