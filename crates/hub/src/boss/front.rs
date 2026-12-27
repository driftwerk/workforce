//! Main, the person's front conversation, stays free (DW-1231 §2.5): it
//! does quick work itself, and nothing long holds it. Each call of a main
//! turn running here is weighed by what it is ([`weigh`]): a quick one runs
//! as ever, one that may run a while runs under [`FRONT_CALL`], and one
//! that never ends in seconds is refused at once. Helpers, channels and
//! threads are never weighed: their turns are what long work is for.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;
use uuid::Uuid;
use workforce_agent::tools::ToolResult;

/// How long one call of main's may run before it is stopped.
pub(crate) const FRONT_CALL: Duration = Duration::from_secs(20);

/// How long main's turn runs before it is told, once, to hand what is left
/// to a helper.
pub(crate) const FRONT_SOFT: Duration = Duration::from_secs(45);

/// What main is told, once, when its turn runs past [`FRONT_SOFT`].
pub(crate) const RUNNING_LONG: &str = "You have been on this turn 45 s. Hand what is left to a helper with crew.helper start and end the turn: the helper answers the person, so end it with no words of your own.";

/// What [`RUNNING_LONG`] is known by in `turn`.
pub(crate) fn long_as(turn: &str) -> String {
    format!("front-soft:{turn}")
}

/// What a call of main's is answered with when it is refused or stopped as
/// too long for the front.
pub(crate) const HAND_IT_OVER: &str = "This ran past 20 s in your front, so it was stopped: give it to a helper with crew.helper start.";

/// What a call of main's that never ends in seconds is answered with.
pub(crate) const LONG_REFUSED: &str = "Not run: this takes longer than your front may, so it was not started: give it to a helper with crew.helper start.";

/// How long a call of main's may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Weight {
    /// It runs as ever.
    Quick,
    /// It runs under [`FRONT_CALL`].
    Capped,
    /// It is refused.
    Long,
}

/// The tools whose every call is long work: a clone among them, as one
/// stopped part way would leave its token in a half-made checkout.
const LONG: [&str; 5] = [
    "github.clone",
    "investigate",
    "research_report",
    "subagent",
    "web.research",
];

/// The words in a GitHub tool's name that say it lists, searches or reads
/// at length.
const GITHUB_PAGED: [&str; 6] = ["list", "search", "logs", "diff", "compare", "changed"];

/// The tools of the web that fetch.
const WEB_FETCHES: [&str; 2] = ["web.fetch", "web.search"];

/// How long a call of `tool` with `input` takes, as far as what it is says,
/// `reads` when it only reads.
pub(crate) fn weigh(tool: &str, input: &Value, reads: bool) -> Weight {
    let action = input["action"].as_str().map(str::trim).unwrap_or_default();
    let coding = tool.starts_with("code.") || tool.starts_with("coding.");
    let paged = || {
        tool.starts_with("github.")
            && GITHUB_PAGED
                .iter()
                .any(|w| tool.contains(w) || action.contains(w))
    };
    if LONG.contains(&tool) || (coding && !reads) {
        Weight::Long
    } else if tool.starts_with("exec.") || WEB_FETCHES.contains(&tool) || paged() {
        Weight::Capped
    } else {
        Weight::Quick
    }
}

/// The main turns running here, by their conversation.
static FRONTS: LazyLock<Arc<Mutex<HashSet<Uuid>>>> = LazyLock::new(Arc::default);

/// Main's turn of `conversation` running here, for as long as it is held.
pub(crate) struct Front(Uuid);

impl Front {
    pub(crate) fn mark(conversation: Uuid) -> Self {
        FRONTS.lock().insert(conversation);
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
        .is_ok_and(|id| FRONTS.lock().contains(&id))
}

/// The main conversation whose turn running here the call in scope is
/// one of, if any.
fn in_front() -> Option<Uuid> {
    workforce_agent::runner::CURRENT_SESSION_ID
        .try_with(|s| s.parse::<Uuid>().ok())
        .ok()
        .flatten()
        .filter(|id| FRONTS.lock().contains(id))
}

/// `input`, a call of `tool` weighed [`Weight::Capped`], held to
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

/// Runs the call of `tool` with `input`, `reads` when it only reads,
/// through `run`, held to the front when it is one of a main turn's:
/// refused when long, stopped at [`FRONT_CALL`] when capped, as ever when
/// quick or not in front.
pub(crate) async fn held<F, Fut>(
    tool: &str,
    input: Value,
    reads: bool,
    run: F,
) -> eyre::Result<ToolResult>
where
    F: FnOnce(Value) -> Fut,
    Fut: Future<Output = eyre::Result<ToolResult>>,
{
    let weight = weigh(tool, &input, reads);
    let Some(main) = in_front().filter(|_| weight != Weight::Quick) else {
        return run(input).await;
    };
    let started = Instant::now();
    if weight == Weight::Long {
        tracing::info!(target: super::HELPERS, main = %main, tool, long_refused = true, "a long call refused in main's front");
        return Ok(ToolResult::failure(LONG_REFUSED, 0));
    }
    let stopped = |ms: u64| {
        tracing::info!(target: super::HELPERS, main = %main, tool, ms, "a call stopped in main's front");
        Ok(ToolResult::failure(HAND_IT_OVER, ms))
    };
    let ran = tokio::time::timeout(FRONT_CALL + GRACE, run(capped_input(tool, input))).await;
    let ms = started.elapsed().as_millis() as u64;
    match ran {
        Ok(Ok(result)) if ran_out(&result, started.elapsed()) => stopped(ms),
        Ok(ran) => ran,
        Err(_) => stopped(ms),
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
    fn each_call_is_weighed_by_what_it_is() {
        let none = json!({});
        for (tool, input, weight) in [
            ("code.edit", none.clone(), Weight::Long),
            ("coding.session", none.clone(), Weight::Long),
            ("investigate", none.clone(), Weight::Long),
            ("research_report", none.clone(), Weight::Long),
            ("subagent", none.clone(), Weight::Long),
            ("web.research", none.clone(), Weight::Long),
            ("exec.run", json!({"command": "ls"}), Weight::Capped),
            ("github.pr_list", none.clone(), Weight::Capped),
            ("github.search_issues", none.clone(), Weight::Capped),
            ("github.clone", none.clone(), Weight::Long),
            ("web.fetch", none.clone(), Weight::Capped),
            ("web.search", none.clone(), Weight::Capped),
            ("crew.sessions", none.clone(), Weight::Quick),
            ("crew.github", json!({"action": "pull"}), Weight::Quick),
            ("github.pr_get", none.clone(), Weight::Quick),
            ("linear.issue_get", none.clone(), Weight::Quick),
            ("memory.recall", none.clone(), Weight::Quick),
            ("code.read", none.clone(), Weight::Quick),
        ] {
            assert_eq!(weigh(tool, &input, tool == "code.read"), weight, "{tool}");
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

    #[tokio::test]
    async fn only_a_main_turn_running_here_is_held_to_its_front() {
        let ran = |id: Uuid, tool: &'static str| {
            workforce_agent::runner::CURRENT_SESSION_ID.scope(id.to_string(), async move {
                held(tool, json!({}), false, |_| async {
                    Ok(ToolResult::success(json!("ran"), 0))
                })
                .await
                .unwrap()
            })
        };
        let main = Uuid::new_v4();
        assert!(ran(main, "investigate").await.success, "not in front");
        let front = Front::mark(main);
        let refused = ran(main, "investigate").await;
        assert!(!refused.success);
        assert_eq!(refused.error.as_deref(), Some(LONG_REFUSED));
        assert!(ran(main, "memory.recall").await.success);
        assert!(
            ran(Uuid::new_v4(), "investigate").await.success,
            "a helper's"
        );
        drop(front);
        assert!(ran(main, "investigate").await.success, "its turn ended");
    }

    #[tokio::test(start_paused = true)]
    async fn a_capped_call_past_the_front_s_time_is_stopped_and_says_so() {
        let main = Uuid::new_v4();
        let _front = Front::mark(main);
        let stopped = workforce_agent::runner::CURRENT_SESSION_ID
            .scope(main.to_string(), async {
                held("web.fetch", json!({}), true, |_| async {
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
