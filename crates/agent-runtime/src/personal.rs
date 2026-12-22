//! Whether the run in hand has read the person's private connector (their
//! bank: [`PERSONAL`](workforce_common::connector_binding::PERSONAL)): from
//! the moment one of its tools is called, or a tool hands back a
//! conversation that read it, or because its session already had. What
//! would keep something of it (memory, notes, a fine-tuning trace) asks
//! here, so it holds within the turn, not only once the turn is saved.
//!
//! Each run has its own flag ([`scoped`]), a child of the one around it:
//! marking a run marks the runs it is part of, and a run begun inside one
//! that has read it starts read. The flag also keeps which scopes the run
//! read ([`workforce_common::seal`]): a private connector's, or a sealed
//! memory's, so what the run keeps is sealed to all of them. Runs side by
//! side are kept apart.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use workforce_common::seal::{
    personal_scopes, scope_of_tool, scopes_in, Scopes, SEALED_SCOPES_KEY,
};
use workforce_common::session::PERSONAL_READ_KEY;

/// What a run's end is told: whether it read the bank.
type OnEnd = Box<dyn FnOnce(bool) + Send>;

/// One run's flag.
#[derive(Default)]
pub struct RunPersonal {
    read: AtomicBool,
    scopes: Mutex<Scopes>,
    parent: Option<Arc<RunPersonal>>,
    /// What is told when the run ends ([`on_end`]), however it ends.
    ends: Mutex<Vec<OnEnd>>,
}

impl std::fmt::Debug for RunPersonal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunPersonal")
            .field("read", &self.read)
            .field("scopes", &self.scopes)
            .field("parent", &self.parent)
            .finish_non_exhaustive()
    }
}

/// A run ends when the last of it lets its flag go: its own scope, and
/// every task it spawned under it. What it held for its end is told then,
/// whether it finished, failed or was dropped part way.
impl Drop for RunPersonal {
    fn drop(&mut self) {
        let read = self.read.load(Ordering::SeqCst);
        let ends = std::mem::take(self.ends.get_mut().unwrap_or_else(|e| e.into_inner()));
        for end in ends {
            end(read);
        }
    }
}

impl RunPersonal {
    fn mark(&self, scopes: &Scopes) {
        self.read.store(true, Ordering::SeqCst);
        self.scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(scopes.iter().cloned());
        if let Some(parent) = &self.parent {
            parent.mark(scopes);
        }
    }

    fn scopes(&self) -> Scopes {
        let marked = self
            .scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match (self.read.load(Ordering::SeqCst), marked.is_empty()) {
            (true, true) => personal_scopes(),
            _ => marked,
        }
    }
}

tokio::task_local! {
    static RUN: Arc<RunPersonal>;
}

/// The flag in scope, if any: what a spawned task carries across.
pub fn current() -> Option<Arc<RunPersonal>> {
    RUN.try_with(Arc::clone).ok()
}

/// The flag in scope, or a new one for a run that begins outside any (a
/// CLI engine's round, bound for its turn): every call made under it, in
/// any of the turn's rounds, marks the one flag.
pub fn current_or_new() -> Arc<RunPersonal> {
    current().unwrap_or_default()
}

/// `fut` as a run of its own, under the flag around it: it has read the
/// bank already when `read`, or when the run around it has.
pub async fn scoped<F: std::future::Future>(read: bool, fut: F) -> F::Output {
    let scopes = match read {
        true => personal_scopes(),
        false => Scopes::new(),
    };
    scoped_with(scopes, fut).await
}

/// `fut` as a run of its own, under the flag around it, having read
/// `scopes` already (a session's, [`workforce_common::session::Session::read_scopes`]),
/// and whatever the run around it has.
pub async fn scoped_with<F: std::future::Future>(scopes: Scopes, fut: F) -> F::Output {
    let run = child();
    if !scopes.is_empty() {
        run.mark(&scopes);
    }
    RUN.scope(run, fut).await
}

/// `fut` as a run of its own, under the flag around it, and whether it read
/// something private: what a sink outside the run decides what to keep by.
pub async fn noting<F: std::future::Future>(fut: F) -> (F::Output, bool) {
    let run = child();
    let out = RUN.scope(Arc::clone(&run), fut).await;
    (out, run.read.load(Ordering::SeqCst))
}

/// A new run's flag under the one around it, having read what it has.
fn child() -> Arc<RunPersonal> {
    let parent = current();
    let inherited = parent.as_ref().filter(|p| p.read.load(Ordering::SeqCst));
    Arc::new(RunPersonal {
        read: AtomicBool::new(inherited.is_some()),
        scopes: Mutex::new(inherited.map(|p| p.scopes()).unwrap_or_default()),
        parent,
        ends: Default::default(),
    })
}

/// `fut` under `flag` itself (a spawned task's share of its run's), or as
/// it is when there is none.
pub async fn within<F: std::future::Future>(flag: Option<Arc<RunPersonal>>, fut: F) -> F::Output {
    match flag {
        Some(flag) => RUN.scope(flag, fut).await,
        None => fut.await,
    }
}

/// [`within`], for a blocking body.
pub fn sync_within<T>(flag: Option<Arc<RunPersonal>>, f: impl FnOnce() -> T) -> T {
    match flag {
        Some(flag) => RUN.sync_scope(flag, f),
        None => f(),
    }
}

/// Whether the run in hand has read the bank. False outside any run.
pub fn read() -> bool {
    RUN.try_with(|r| r.read.load(Ordering::SeqCst))
        .unwrap_or(false)
}

/// `text` as a log, a floor or a notice outside the run keeps it: a stand-in
/// when the run in hand read something private, else with its bank and
/// financial identifiers masked ([`workforce_common::seal::shown_for`]).
pub fn shown(text: &str) -> std::borrow::Cow<'_, str> {
    workforce_common::seal::shown_for(read(), text)
}

/// Marks the run in hand, and those it is part of, as having read the bank.
pub fn mark() {
    mark_scopes(&personal_scopes());
}

/// Marks the run in hand, and those it is part of, as having read
/// `scopes`; no scopes, no mark.
pub fn mark_scopes(scopes: &Scopes) {
    if !scopes.is_empty() {
        let _ = RUN.try_with(|r| r.mark(scopes));
    }
}

/// The scopes the run in hand has read: none outside any run, or when it
/// read nothing private.
pub fn scopes() -> Scopes {
    RUN.try_with(|r| r.scopes()).unwrap_or_default()
}

/// What tells one run's lines from another's: the address of its flag,
/// while it runs.
pub fn run_key() -> Option<usize> {
    RUN.try_with(|r| Arc::as_ptr(r) as usize).ok()
}

/// Tells `end` whether the run in hand read the bank once it ends, however
/// it ends; told at once (unread) outside any run.
pub fn on_end(end: impl FnOnce(bool) + Send + 'static) {
    let mut end: Option<OnEnd> = Some(Box::new(end));
    // A poisoned list is still the run's: `end` waits for the run's end
    // there, never told early.
    let _ = RUN.try_with(|r| {
        r.ends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(end.take());
    });
    if let Some(end) = end {
        end(false);
    }
}

/// Notes a call of `tool` before it runs: a personal connector's marks the
/// run with its scope, whether or not it then succeeds.
pub fn calling(tool: &str) {
    if let Some(scope) = scope_of_tool(tool) {
        mark_scopes(&Scopes::from([scope.to_string()]));
    }
}

/// Notes what `tool` handed back: a conversation that read something
/// private, read back, or a sealed memory recalled, marks the run with the
/// scopes it says, or every private connector's when it says none.
pub fn answered(output: &Value) {
    if output[PERSONAL_READ_KEY] == Value::Bool(true) {
        mark_scopes(
            &scopes_in(&output[SEALED_SCOPES_KEY])
                .filter(|scopes| !scopes.is_empty())
                .unwrap_or_else(personal_scopes),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_run_is_marked_by_its_bank_call_and_marks_the_runs_around_it_only() {
        assert!(!read());
        mark();
        assert!(!read(), "outside any run nothing is kept");
        let (outer, sibling) = scoped(false, async {
            let inner = scoped(false, async {
                calling("linear.issue_get");
                assert!(!read());
                calling("bank.transactions");
                read()
            })
            .await;
            assert!(inner);
            let sibling = scoped(false, async { read() }).await;
            (read(), sibling)
        })
        .await;
        assert!(outer, "the run it is part of is marked");
        assert!(sibling, "a run begun after inherits what it is part of");
        let (ann, bob) = tokio::join!(
            scoped(false, async {
                calling("bank.accounts");
                tokio::task::yield_now().await;
                read()
            }),
            scoped(false, async {
                tokio::task::yield_now().await;
                read()
            }),
        );
        assert!(ann && !bob, "another person's run alongside is untouched");
        let apart = scoped(false, async {
            scoped(false, async { calling("bank.accounts") }).await;
            scoped(false, async { read() }).await
        })
        .await;
        assert!(apart);
        assert!(
            !scoped(false, async { read() }).await,
            "a new run starts clean"
        );
    }

    #[tokio::test]
    async fn a_session_that_read_it_or_a_read_back_of_one_marks_the_run() {
        assert!(scoped(true, async { read() }).await);
        assert!(
            scoped(false, async {
                answered(&serde_json::json!({ "personal_read": false }));
                let before = read();
                answered(&serde_json::json!({ "personal_read": true }));
                !before && read()
            })
            .await
        );
    }

    #[tokio::test]
    async fn a_run_keeps_the_scopes_it_read_and_hands_them_up() {
        let scopes = |names: &[&str]| -> Scopes { names.iter().map(|n| n.to_string()).collect() };
        mark_scopes(&scopes(&["private"]));
        assert!(self::scopes().is_empty(), "outside any run, none");
        assert!(
            !scoped(false, async {
                mark_scopes(&Scopes::new());
                read()
            })
            .await,
            "marking no scopes reads nothing"
        );
        let (inner, outer) = scoped(false, async {
            let inner = scoped(false, async {
                calling("bank.accounts");
                answered(
                    &serde_json::json!({ "personal_read": true, "sealed_scopes": ["private"] }),
                );
                self::scopes()
            })
            .await;
            (inner, self::scopes())
        })
        .await;
        assert_eq!(inner, scopes(&["bank", "private"]));
        assert_eq!(outer, inner, "the run it is part of has read them too");
        assert_eq!(
            scoped(true, async { self::scopes() }).await,
            scopes(&["bank"]),
            "a session read before scopes were kept read the bank"
        );
        assert_eq!(
            scoped(false, async {
                answered(&serde_json::json!({ "personal_read": true }));
                self::scopes()
            })
            .await,
            scopes(&["bank"])
        );
        let seeded = scoped_with(scopes(&["private"]), async {
            let child = scoped(false, async { (read(), self::scopes()) }).await;
            (read(), child)
        })
        .await;
        assert_eq!(seeded, (true, (true, scopes(&["private"]))));
        assert!(scoped(false, async { self::scopes() }).await.is_empty());
    }

    #[tokio::test]
    async fn a_spawned_task_under_the_run_s_flag_marks_it() {
        let marked = scoped(false, async {
            let flag = current();
            tokio::spawn(within(flag, async { calling("bank.balances") }))
                .await
                .unwrap();
            read()
        })
        .await;
        assert!(marked);
    }

    /// A run's end is told once the last of it is done, whether it read
    /// the bank; outside any run, at once.
    #[tokio::test]
    async fn a_run_s_end_is_told_whether_it_read_the_bank() {
        let told = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tell = |name: &'static str| {
            let told = Arc::clone(&told);
            move |read: bool| told.lock().unwrap().push((name, read))
        };
        on_end(tell("outside"));
        let held = scoped(false, async {
            on_end(tell("plain"));
            current()
        })
        .await;
        scoped(false, async {
            on_end(tell("bank"));
            calling("bank.transactions");
        })
        .await;
        assert_eq!(*told.lock().unwrap(), [("outside", false), ("bank", true)]);
        drop(held);
        assert_eq!(
            told.lock().unwrap()[2],
            ("plain", false),
            "told once its last share goes"
        );
    }
}
