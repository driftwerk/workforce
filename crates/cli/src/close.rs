//! Closing the process's runtime within a fixed time.

use std::future::Future;
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;

/// How long the runtime may take to close once `run` is over. By then the
/// hub has released its claims, or stopped waiting to, and written what it
/// saves; what is left is blocking work already started, which normally ends
/// in milliseconds.
///
/// Desk ends its own hub 20 s after asking it to stop, and the drain's time
/// counts towards that:
/// - An ordinary stop has nothing to drain: about 1 s, then 5 s at most here,
///   which leaves about 14 s.
/// - One whose open connections take all of the HTTP close's 10 s leaves
///   about 5 s.
/// - A database that doesn't answer the release of claims adds 4 s at most
///   (`workforce_hub::shutdown`, two waits of 2 s).
/// - A slow one, which waits for turns (60 s by default) or a slow database,
///   may have used up the 20 s before it gets here. Anywhere else has to
///   allow for these 5 s too: `deploy/workforce.service` waits 150 s.
///
/// Local file work still running after this is cut off, and a session started
/// just before the stop may have to be started again.
pub const WITHIN: Duration = Duration::from_secs(5);

/// Runs `work` on `runtime`, then closes the runtime, `within` at most,
/// however `work` ended: its result, an error or a panic comes back after.
pub fn run<T>(runtime: Runtime, within: Duration, work: impl Future<Output = T>) -> T {
    let closing = Closing {
        runtime: Some(runtime),
        within,
    };
    closing
        .runtime
        .as_ref()
        .expect("held until dropped")
        .block_on(work)
}

struct Closing {
    /// Taken as it closes.
    runtime: Option<Runtime>,
    within: Duration,
}

impl Drop for Closing {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        let began = Instant::now();
        runtime.shutdown_timeout(self.within);
        if began.elapsed() >= self.within {
            // The log is written by the thread that says it, this one, so the
            // line gets out with the runtime gone.
            tracing::warn!(
                limit_secs = self.within.as_secs_f64(),
                "the process ends with blocking work still running: its time to close is up"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};

    use eyre::{eyre, Result};
    use tokio::runtime::{Builder, Handle};
    use tokio::sync::oneshot;

    use super::*;

    /// Far more than a close takes: a test that waits this long has failed.
    const NEVER: Duration = Duration::from_secs(20);

    /// Runs `work` as `main` does, on a thread of its own, so that a close
    /// that never ends fails the test: how it ended, and what was logged.
    fn ended<F>(within: Duration, work: F) -> (std::thread::Result<Result<()>>, String)
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let (tell, told) = mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("log");
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(std::fs::File::create(&log).unwrap())
                .finish();
            let result = tracing::subscriber::with_default(subscriber, || {
                let runtime = Builder::new_multi_thread().enable_all().build().unwrap();
                std::panic::catch_unwind(AssertUnwindSafe(|| run(runtime, within, work)))
            });
            let _ = tell.send((result, std::fs::read_to_string(&log).unwrap()));
        });
        told.recv_timeout(NEVER).expect("the runtime never closed")
    }

    /// Starts a task that holds its thread until `held`'s sender goes. Returns
    /// once it does.
    async fn hold_open(held: oneshot::Receiver<()>) {
        let (began, begun) = oneshot::channel();
        tokio::spawn(async move {
            tokio::task::block_in_place(|| {
                let _ = began.send(());
                let _ = Handle::current().block_on(held);
            });
        });
        begun.await.unwrap();
    }

    #[test]
    fn the_process_stops_in_time_with_a_blocking_call_held_open() {
        let (_open, held) = oneshot::channel();
        let (result, log) = ended(Duration::from_millis(200), async move {
            hold_open(held).await;
            Err(eyre!("its own error"))
        });
        assert_eq!(result.unwrap().unwrap_err().to_string(), "its own error");
        assert!(log.contains("its time to close is up"), "{log}");
    }

    #[test]
    fn a_panic_stops_in_time_too() {
        async fn panics(held: oneshot::Receiver<()>) -> Result<()> {
            hold_open(held).await;
            panic!("its own panic")
        }
        let (_open, held) = oneshot::channel();
        let (result, log) = ended(Duration::from_millis(200), panics(held));
        let why = result.unwrap_err();
        assert_eq!(why.downcast_ref::<&str>(), Some(&"its own panic"));
        assert!(log.contains("its time to close is up"), "{log}");
    }

    #[test]
    fn work_that_ends_in_time_is_finished_and_nothing_is_said() {
        let written = Arc::new(AtomicBool::new(false));
        let (result, log) = ended(NEVER / 2, {
            let written = Arc::clone(&written);
            async move {
                let (began, begun) = oneshot::channel();
                tokio::task::spawn_blocking(move || {
                    let _ = began.send(());
                    std::thread::sleep(Duration::from_millis(200));
                    written.store(true, Ordering::SeqCst);
                });
                begun.await.unwrap();
                Ok(())
            }
        });
        result.unwrap().unwrap();
        assert!(written.load(Ordering::SeqCst), "it was cut off");
        assert!(log.is_empty(), "{log}");
    }
}
