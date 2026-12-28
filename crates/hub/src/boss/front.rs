//! Main, the person's front conversation, stays free (DW-1231 §2.5,
//! DW-1302 §4): it answers in seconds, and nothing long holds it. Each call
//! of a main turn running here is weighed by what it is and how long the
//! turn has run ([`weigh`]): Desk's own bookkeeping runs as ever, a quick
//! call runs under [`FRONT_CALL`] while the turn is within [`FRONT_TURN`],
//! and everything else is refused at once. Helpers, channels, threads and
//! Watch are never weighed: their turns are what long work is for.

use std::collections::HashMap;
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;
use workforce_agent::tools::ToolResult;
use workforce_skills::adapters::github;

/// How long one call of main's may run before it is stopped.
pub(crate) const FRONT_CALL: Duration = Duration::from_secs(20);

/// How long main's turn runs, from when it went live, before only its
/// bookkeeping runs in it.
pub(crate) const FRONT_TURN: Duration = Duration::from_secs(30);

/// How long main's turn runs before it is told, once, to hand what is left
/// to a helper.
pub(crate) const FRONT_SOFT: Duration = Duration::from_secs(45);

/// What main is told, once, when its turn runs past [`FRONT_SOFT`].
pub(crate) const RUNNING_LONG: &str = "You have been on this turn 45 s, and past 30 s your front runs only your crew tools, notes and memory. Tell the person you're on it, hand what is left to a helper with crew.helper start and end the turn.";

/// What a call of main's stopped at [`FRONT_CALL`] is answered with.
pub(crate) const HAND_IT_OVER: &str = "This ran past 20 s in your front, so it was stopped. Tell the person you're on it and give this to a helper with crew.helper start.";

/// What a call of main's that its front doesn't run is answered with.
pub(crate) const REFUSED: &str = "Not run: your front answers in seconds. Tell the person you're on it and give this to a helper with crew.helper start.";

/// How a call of main's is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Weight {
    /// Desk's own bookkeeping: it runs as ever, at any point of the turn.
    Bookkeeping,
    /// It runs under [`FRONT_CALL`] while the turn is within [`FRONT_TURN`].
    Quick,
    /// It is refused.
    Long,
}

/// The families of main's bookkeeping: the crew's tools; its own notes,
/// memory, preferences and notifications; and its own calls' answers read
/// back where they were staged.
const BOOKKEEPING: [&str; 7] = [
    "crew",
    "memory",
    "notes",
    "notify",
    "remember_preference",
    "tool.retrieve",
    "data",
];

/// The families of main's quick calls beside GitHub's reads: the crew's
/// read of GitHub, a command, a fetch or search of the web, a single read
/// of a ticket, and a recall of its sessions.
const QUICK: [&str; 7] = [
    "crew.github",
    "exec",
    "web.fetch",
    "web.search",
    "linear.issue_get",
    "jira.get_issue",
    "sessions",
];

/// Whether `tool` is `family` or one of its tools (`family.*`).
fn of(tool: &str, family: &str) -> bool {
    tool.strip_prefix(family)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// How a call of `tool` is held in a main turn that has run `ran`: an
/// allow-list, so a tool it doesn't name is long work.
pub(crate) fn weigh(tool: &str, ran: Duration) -> Weight {
    let quick = github::READ_TOOLS.contains(&tool) || QUICK.iter().any(|f| of(tool, f));
    if !quick && BOOKKEEPING.iter().any(|f| of(tool, f)) {
        Weight::Bookkeeping
    } else if quick && ran < FRONT_TURN {
        Weight::Quick
    } else {
        Weight::Long
    }
}

/// The main turns running here, by their conversation, with when each went
/// live: the turn's own clock, kept by the replica holding its claim.
static FRONTS: LazyLock<Mutex<HashMap<Uuid, Instant>>> = LazyLock::new(Mutex::default);

/// Main's turn of `conversation` running here, for as long as it is held.
pub(crate) struct Front(Uuid);

impl Front {
    pub(crate) fn mark(conversation: Uuid) -> Self {
        FRONTS.lock().insert(conversation, Instant::now());
        Self(conversation)
    }
}

impl Drop for Front {
    fn drop(&mut self) {
        FRONTS.lock().remove(&self.0);
    }
}

/// Whether `session` is a main conversation whose turn is running here:
/// such a turn takes its CLI slot from the fronts' own pool
/// ([`SubscriptionPools::fronts`](crate::subscription::SubscriptionPools::fronts)),
/// so its helpers filling the others never keep the person's front door
/// shut.
pub(crate) fn is_front(session: &str) -> bool {
    session
        .parse::<Uuid>()
        .is_ok_and(|id| FRONTS.lock().contains_key(&id))
}

/// The main conversation whose turn running here the call in scope is
/// one of, if any, with how long that turn has run.
fn in_front() -> Option<(Uuid, Duration)> {
    let id = workforce_agent::runner::CURRENT_SESSION_ID
        .try_with(|s| s.parse::<Uuid>().ok())
        .ok()
        .flatten()?;
    FRONTS.lock().get(&id).map(|live| (id, live.elapsed()))
}

/// `input`, a call of `tool` weighed [`Weight::Quick`], held to
/// [`FRONT_CALL`] by the tool's own timeout where it has one: `exec.run`'s
/// ends its process group as its timeout does.
fn capped_input(tool: &str, input: Value) -> Value {
    match (tool, input) {
        ("exec.run", Value::Object(mut o)) => {
            let asked = o.get("timeout_secs").and_then(Value::as_u64);
            let cap = FRONT_CALL.as_secs();
            o.insert(
                "timeout_secs".into(),
                Value::from(asked.map_or(cap, |s| s.min(cap))),
            );
            Value::Object(o)
        }
        (_, input) => input,
    }
}

/// How long past [`FRONT_CALL`] a capped call is given to stop itself.
const GRACE: Duration = Duration::from_secs(2);

/// What `exec.run` says when its own timeout stopped it.
const TIMED_OUT: &str = "Command timed out after";

/// Runs the call of `tool` with `input` through `run`, held to the front
/// when it is one of a main turn's: as ever when bookkeeping, stopped at
/// [`FRONT_CALL`] when quick, refused when long; as ever when not in front.
pub(crate) async fn held<F, Fut>(tool: &str, input: Value, run: F) -> eyre::Result<ToolResult>
where
    F: FnOnce(Value) -> Fut,
    Fut: Future<Output = eyre::Result<ToolResult>>,
{
    let Some((main, ran)) = in_front() else {
        return run(input).await;
    };
    match weigh(tool, ran) {
        Weight::Bookkeeping => run(input).await,
        Weight::Long => {
            let ran_ms = ran.as_millis() as u64;
            tracing::info!(target: super::HELPERS, main = %main, tool, ran_ms, long_refused = true, "a call refused in main's front");
            Ok(ToolResult::failure(REFUSED, 0))
        }
        Weight::Quick => {
            let started = Instant::now();
            let answer =
                tokio::time::timeout(FRONT_CALL + GRACE, run(capped_input(tool, input))).await;
            let took = started.elapsed();
            match answer {
                Ok(Ok(result)) if !ran_out(&result, took) => Ok(result),
                Ok(Err(e)) => Err(e),
                _ => {
                    let ms = took.as_millis() as u64;
                    tracing::info!(target: super::HELPERS, main = %main, tool, ms, "a call stopped in main's front");
                    Ok(ToolResult::failure(HAND_IT_OVER, ms))
                }
            }
        }
    }
}

/// Whether `result`, after `took`, is a call its own timeout stopped at the
/// front's.
fn ran_out(result: &ToolResult, took: Duration) -> bool {
    took + GRACE >= FRONT_CALL
        && result
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with(TIMED_OUT))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn each_call_is_weighed_by_what_it_is_and_how_long_its_turn_has_run() {
        let within = FRONT_TURN - Duration::from_millis(1);
        for (tool, weight) in [
            ("crew.helper", Weight::Bookkeeping),
            ("crew.ask_person", Weight::Bookkeeping),
            ("crew.tell_person", Weight::Bookkeeping),
            ("crew.work", Weight::Bookkeeping),
            ("memory", Weight::Bookkeeping),
            ("memory.recall", Weight::Bookkeeping),
            ("notes", Weight::Bookkeeping),
            ("notify", Weight::Bookkeeping),
            ("remember_preference", Weight::Bookkeeping),
            ("tool.retrieve", Weight::Bookkeeping),
            ("data.inspect", Weight::Bookkeeping),
            ("crew.github", Weight::Quick),
            ("github.get_pull", Weight::Quick),
            ("github.get_issue", Weight::Quick),
            ("github.list_pulls", Weight::Quick),
            ("github.workflow_run_logs", Weight::Quick),
            ("linear.issue_get", Weight::Quick),
            ("jira.get_issue", Weight::Quick),
            ("exec.run", Weight::Quick),
            ("web.fetch", Weight::Quick),
            ("web.search", Weight::Quick),
            ("sessions", Weight::Quick),
            ("browser.navigate", Weight::Long),
            ("browser.wait", Weight::Long),
            ("time.sleep", Weight::Long),
            ("email.read", Weight::Long),
            ("grafana.loki_query", Weight::Long),
            ("code.read", Weight::Long),
            ("code.edit", Weight::Long),
            ("coding.session", Weight::Long),
            ("investigate", Weight::Long),
            ("subagent", Weight::Long),
            ("web.research", Weight::Long),
            ("github.clone", Weight::Long),
            ("github.pr_merge", Weight::Long),
            ("crewmate.ask", Weight::Long),
            ("memorystore", Weight::Long),
            ("database.query", Weight::Long),
            ("an.unknown_tool", Weight::Long),
        ] {
            assert_eq!(weigh(tool, Duration::ZERO), weight, "{tool} at once");
            assert_eq!(weigh(tool, within), weight, "{tool} within its turn");
            let past = match weight {
                Weight::Bookkeeping => Weight::Bookkeeping,
                Weight::Quick | Weight::Long => Weight::Long,
            };
            assert_eq!(weigh(tool, FRONT_TURN), past, "{tool} past its turn");
        }
    }

    #[test]
    fn what_main_is_told_says_the_front_s_own_times() {
        let secs = |d: Duration| format!("{} s", d.as_secs());
        assert!(RUNNING_LONG.contains(&secs(FRONT_SOFT)), "{RUNNING_LONG}");
        assert!(RUNNING_LONG.contains(&secs(FRONT_TURN)), "{RUNNING_LONG}");
        assert!(HAND_IT_OVER.contains(&secs(FRONT_CALL)), "{HAND_IT_OVER}");
        for told in [RUNNING_LONG, HAND_IT_OVER, REFUSED] {
            assert!(told.contains("Tell the person you're on it"), "{told}");
            assert!(told.contains("crew.helper start"), "{told}");
        }
    }

    #[test]
    fn a_capped_command_is_held_to_the_front_by_its_own_timeout() {
        let capped = |input: Value| capped_input("exec.run", input)["timeout_secs"].clone();
        assert_eq!(capped(json!({"command": "sleep 60"})), json!(20));
        assert_eq!(
            capped(json!({"command": "sleep 60", "timeout_secs": 90})),
            json!(20)
        );
        assert_eq!(
            capped(json!({"command": "ls", "timeout_secs": 5})),
            json!(5)
        );
        assert_eq!(
            capped_input("web.fetch", json!({"url": "https://example.com"})),
            json!({"url": "https://example.com"})
        );
    }

    /// The call of `tool` made in the turn of the conversation `id`.
    async fn ran(id: Uuid, tool: &'static str) -> ToolResult {
        workforce_agent::runner::CURRENT_SESSION_ID
            .scope(id.to_string(), async move {
                held(tool, json!({}), |_| async {
                    Ok(ToolResult::success(json!("ran"), 0))
                })
                .await
                .unwrap()
            })
            .await
    }

    #[tokio::test]
    async fn only_a_main_turn_running_here_is_held_to_its_front() {
        let main = Uuid::new_v4();
        for tool in ["browser.navigate", "time.sleep", "investigate"] {
            assert!(ran(main, tool).await.success, "{tool} not in front");
        }
        let front = Front::mark(main);
        for tool in ["browser.navigate", "time.sleep", "investigate"] {
            let refused = ran(main, tool).await;
            assert!(!refused.success, "{tool}");
            assert_eq!(refused.error.as_deref(), Some(REFUSED), "{tool}");
            assert!(
                ran(Uuid::new_v4(), tool).await.success,
                "{tool} in a helper's or Watch's turn"
            );
        }
        assert!(ran(main, "memory.recall").await.success);
        assert!(ran(main, "github.get_pull").await.success);
        drop(front);
        assert!(ran(main, "investigate").await.success, "its turn ended");
    }

    #[tokio::test(start_paused = true)]
    async fn past_its_turn_s_budget_main_runs_only_its_bookkeeping() {
        let main = Uuid::new_v4();
        let _front = Front::mark(main);
        assert!(ran(main, "web.fetch").await.success, "within its budget");
        tokio::time::advance(FRONT_TURN).await;
        let refused = ran(main, "web.fetch").await;
        assert!(!refused.success);
        assert_eq!(refused.error.as_deref(), Some(REFUSED));
        assert!(ran(main, "crew.helper").await.success, "its bookkeeping");
        assert!(ran(main, "crew.tell_person").await.success);
    }

    #[tokio::test(start_paused = true)]
    async fn a_capped_call_past_the_front_s_time_is_stopped_and_says_so() {
        let main = Uuid::new_v4();
        let _front = Front::mark(main);
        let stopped = workforce_agent::runner::CURRENT_SESSION_ID
            .scope(main.to_string(), async {
                held("web.fetch", json!({}), |_| async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(ToolResult::success(json!("late"), 0))
                })
                .await
                .unwrap()
            })
            .await;
        assert!(!stopped.success);
        assert_eq!(stopped.error.as_deref(), Some(HAND_IT_OVER));
    }

    #[test]
    fn only_a_command_its_own_timeout_stopped_at_the_front_s_ran_out() {
        let timed_out = ToolResult::failure("Command timed out after 20s", 20_000);
        assert!(ran_out(&timed_out, Duration::from_secs(20)));
        assert!(
            !ran_out(&timed_out, Duration::from_secs(5)),
            "its own, shorter"
        );
        let failed = ToolResult::failure("Command exited with code 1", 20_000);
        assert!(!ran_out(&failed, Duration::from_secs(20)));
    }
}
