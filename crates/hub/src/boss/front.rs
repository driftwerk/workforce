//! Main, the person's front conversation, stays free (DW-1231 §2.5,
//! DW-1302 §4): it answers the person in seconds, and nothing long holds
//! it. Each call of a main turn running here that carries the person's
//! words is weighed by what it is and how long the turn has run since it
//! took their words ([`weigh`]): Desk's own bookkeeping runs as ever, a
//! quick call runs under [`FRONT_CALL`] while the turn is within
//! [`FRONT_TURN`], and everything else is refused at once, with what main
//! can do instead ([`Handover`]). A turn of notices alone, and helpers',
//! channels', threads' and Watch's turns, are never weighed.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;
use workforce_agent::tools::ToolResult;
use workforce_skills::adapters::github;

use super::closing::BossTurn;
use super::store::{BossStore, Conversation};
use super::work::asks;

/// How long one call of main's may run before it is stopped.
pub(crate) const FRONT_CALL: Duration = Duration::from_secs(20);

/// How long main's turn runs, from when its run is set up or it takes the
/// person's words again, before only its bookkeeping runs in it.
pub(crate) const FRONT_TURN: Duration = Duration::from_secs(30);

/// How long main's turn runs before it is told, once, to hand what is left
/// to a helper.
pub(crate) const FRONT_SOFT: Duration = Duration::from_secs(45);

/// What [`RUNNING_LONG`] is known by in `turn`.
pub(crate) fn long_as(turn: &str) -> String {
    format!("front-soft:{turn}")
}

/// What main's front runs [`FRONT_TURN`] after the person's words: its
/// bookkeeping ([`Weight::Bookkeeping`]), as main is told it here and in
/// its prompt ([`FRONT`](super::prompt::FRONT)).
macro_rules! past_budget {
    () => {
        "your crew tools but crew.github and crew.machines, your notes, memory, remember_preference, notify, vault, tool.retrieve, session.set_label and context tools"
    };
}
pub(crate) use past_budget;

/// What main is told, once, when its turn has run [`FRONT_SOFT`] on the
/// person's words.
pub(crate) const RUNNING_LONG: &str = concat!(
    "You have been on this turn 45 s since the person's words, and 30 s after them your front runs only ",
    past_budget!(),
    ". Hand what is left to a helper with crew.helper start and end the turn: the helper answers \
the person, so end it with no words of your own."
);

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

/// The families of main's bookkeeping beside the crew's tools and the
/// runner's own of its conversation: its notes, memory, preferences,
/// notifications, vault and session's label, and its own calls' answers
/// read back where they were spilled.
const BOOKKEEPING: [&str; 7] = [
    "memory",
    "notes",
    "notify",
    "remember_preference",
    "vault",
    "tool.retrieve",
    "session.set_label",
];

/// The crew's tools main is offered ([`super::tools::NAMES`]) that read
/// beyond Desk: GitHub, and the person's machines.
const CREW_QUICK: [&str; 2] = ["crew.github", "crew.machines"];

/// The families of main's quick calls beside GitHub's reads and
/// [`CREW_QUICK`]: a command, a fetch or search of the web, a single read
/// of a ticket, a file the person shared, its staged tables, a recall of
/// its sessions, a reminder or schedule, and who it is.
const QUICK: [&str; 11] = [
    "exec",
    "web.fetch",
    "web.search",
    "linear.issue_get",
    "jira.get_issue",
    "view_attachment",
    "data",
    "sessions",
    "reminder",
    "scheduler",
    "identity.whoami",
];

/// Whether `tool` is `family` or one of its tools (`family.*`).
fn of(tool: &str, family: &str) -> bool {
    tool.strip_prefix(family)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// How a call of `tool` is held in a main turn that has run `ran` since
/// it took the person's words: an allow-list, so a tool it doesn't name is
/// long work.
pub(crate) fn weigh(tool: &str, ran: Duration) -> Weight {
    let quick = CREW_QUICK.contains(&tool)
        || github::READ_TOOLS.contains(&tool)
        || QUICK.iter().any(|f| of(tool, f));
    let bookkeeping = super::tools::NAMES.contains(&tool)
        || crate::mcp_turn::RUNNER_ONLY_TOOLS.contains(&tool)
        || BOOKKEEPING.iter().any(|f| of(tool, f));
    match (quick, bookkeeping) {
        (true, _) if ran < FRONT_TURN => Weight::Quick,
        (false, true) => Weight::Bookkeeping,
        _ => Weight::Long,
    }
}

/// What main can do with a call its front refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Handover {
    /// Give it to a helper, on one of the person's requests open.
    Helper,
    /// None can start: as many conversations are open beside it as may be.
    Full,
    /// None can start: no request of the person's is open.
    NoAsk,
}

/// What main's front did with one of its calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// It never ran it.
    Refused,
    /// It stopped it at [`FRONT_CALL`].
    Stopped,
}

/// What main is told of a call its front `held`, when it can do `handover`.
pub(crate) fn told(held: Held, handover: Handover) -> String {
    let what = match held {
        Held::Refused => "Not run: your front answers in seconds",
        Held::Stopped => "This ran past 20 s in your front, so it was stopped",
    };
    match handover {
        Handover::Helper => format!(
            "{what}. Tell the person you're on it and give this to a helper with crew.helper start."
        ),
        Handover::Full => format!(
            "{what}, and no helper can take it: {} Answer the person from what you know now.",
            super::channels::FULL
        ),
        Handover::NoAsk => format!(
            "{what}, and none of the person's requests is left with you: each is answered or with a helper. Don't tell them again; finish with your crew tools or end your turn."
        ),
    }
}

/// What main of `main`'s can do now with a call its front held: hand it
/// over on a request of the person's it still holds itself.
async fn handover_of(store: &dyn BossStore, main: &Conversation) -> eyre::Result<Handover> {
    let open = store
        .items(main.id, true)
        .await?
        .iter()
        .any(|i| asks::the_boss_holds(i) && i.held_by == main.holds());
    Ok(match open {
        false => Handover::NoAsk,
        true if super::channels::room(store, main).await? => Handover::Helper,
        true => Handover::Full,
    })
}

/// Main's turn running here: what it heard, kept where, and when its clock
/// started, if it has. It lives and dies with the turn, on the replica
/// holding its claim.
struct Live {
    turn: Arc<BossTurn>,
    main: Conversation,
    store: Arc<dyn BossStore>,
    from: Option<Instant>,
}

impl Live {
    /// How long it has run since its clock started: none before.
    fn ran(&self) -> Duration {
        self.from.map_or(Duration::ZERO, |from| from.elapsed())
    }
}

/// The main turns running here, by their conversation.
static FRONTS: LazyLock<Mutex<HashMap<Uuid, Live>>> = LazyLock::new(Mutex::default);

/// Main's turn running here, for as long as it is held.
pub(crate) struct Front {
    main: Uuid,
    turn: String,
}

impl Front {
    /// `turn` of `main`, kept in `store`, running here from now: its clock
    /// starts once its run is set up ([`runs`]).
    pub(crate) fn mark(
        store: &Arc<dyn BossStore>,
        main: &Conversation,
        turn: &Arc<BossTurn>,
    ) -> Self {
        let live = Live {
            turn: Arc::clone(turn),
            main: main.clone(),
            store: Arc::clone(store),
            from: None,
        };
        FRONTS.lock().insert(main.id, live);
        Self {
            main: main.id,
            turn: turn.id().to_string(),
        }
    }
}

impl Drop for Front {
    fn drop(&mut self) {
        let mut fronts = FRONTS.lock();
        if fronts
            .get(&self.main)
            .is_some_and(|live| live.turn.id() == self.turn)
        {
            fronts.remove(&self.main);
        }
    }
}

/// Starts again the clock of main's turn of `main` running here, when
/// `now` says so of it.
fn restart(main: Uuid, now: impl FnOnce(&Live) -> bool) {
    if let Some(live) = FRONTS.lock().get_mut(&main).filter(|live| now(live)) {
        live.from = Some(Instant::now());
    }
}

/// Main's turn of `main` running here has its run set up: its clock starts.
pub(crate) fn runs(main: Uuid) {
    restart(main, |_| true);
}

/// Main's turn of `main` running here was given the follow-up known as
/// `external_id`: when it carries the person's words, its clock starts
/// again, so their words have the whole of [`FRONT_TURN`].
pub(crate) fn followed(main: Uuid, external_id: &str) {
    restart(main, |live| {
        live.turn.person_words_in(external_id).is_some()
    });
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

/// Whether the main turn `live` carries the person's words.
fn carries_words(live: &Live) -> bool {
    live.turn.heard_at().is_some()
}

/// How long main's turn of `main` running here has run since its clock
/// started, none before, while it carries the person's words.
fn ran(main: Uuid) -> Option<Duration> {
    FRONTS
        .lock()
        .get(&main)
        .filter(|live| carries_words(live))
        .map(Live::ran)
}

/// How long [`ran_past`] waits to look again at a turn not yet on the
/// person's words, at the least.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// Until main's turn of `main` running here has run `after` on its clock
/// while it carries the person's words, its clock started again as their
/// words come; never for a turn that hears none of them.
pub(crate) async fn ran_past(main: Uuid, after: Duration) {
    loop {
        match ran(main) {
            Some(ran) if ran >= after => return,
            Some(ran) => tokio::time::sleep(after - ran).await,
            None => tokio::time::sleep(after.max(LOOK_AGAIN)).await,
        }
    }
}

/// A main turn running here that carries the person's words.
struct InFront {
    main: Conversation,
    store: Arc<dyn BossStore>,
    /// How long it has run since its clock started: none before.
    ran: Duration,
}

/// The main turn running here that the call in scope is one of, when it
/// carries the person's words.
fn in_front() -> Option<InFront> {
    let id = workforce_agent::runner::CURRENT_SESSION_ID
        .try_with(|s| s.parse::<Uuid>().ok())
        .ok()
        .flatten()?;
    FRONTS
        .lock()
        .get(&id)
        .filter(|live| carries_words(live))
        .map(|live| InFront {
            main: live.main.clone(),
            store: Arc::clone(&live.store),
            ran: live.ran(),
        })
}

impl InFront {
    /// What main can do now with a call its front held.
    async fn handover(&self) -> Handover {
        handover_of(self.store.as_ref(), &self.main)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(target: super::HELPERS, main = %self.main.id, error = %e, "what main can hand over is unread");
                Handover::Helper
            })
    }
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
/// when it is one of a main turn's that carries the person's words: as
/// ever when bookkeeping, stopped at [`FRONT_CALL`] when quick, refused
/// when long; as ever when not in front.
pub(crate) async fn held<F, Fut>(tool: &str, input: Value, run: F) -> eyre::Result<ToolResult>
where
    F: FnOnce(Value) -> Fut,
    Fut: Future<Output = eyre::Result<ToolResult>>,
{
    let Some(front) = in_front() else {
        return run(input).await;
    };
    let main = front.main.id;
    match weigh(tool, front.ran) {
        Weight::Bookkeeping => run(input).await,
        Weight::Long => {
            let handover = front.handover().await;
            let ran_ms = front.ran.as_millis() as u64;
            tracing::info!(target: super::HELPERS, main = %main, tool, ran_ms, ?handover, long_refused = true, "a call refused in main's front");
            Ok(ToolResult::failure(told(Held::Refused, handover), 0))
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
                    let handover = front.handover().await;
                    let ms = took.as_millis() as u64;
                    tracing::info!(target: super::HELPERS, main = %main, tool, ms, ?handover, "a call stopped in main's front");
                    Ok(ToolResult::failure(told(Held::Stopped, handover), ms))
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
pub(crate) mod testing {
    use chrono::Utc;

    use super::*;
    use crate::boss::store::{MemoryBossStore, NewNotice, Notice, NoticeKind};
    use crate::boss::BossKey;

    /// A main conversation `id`, kept in a store of its own.
    pub(crate) struct Main {
        pub(crate) store: Arc<dyn BossStore>,
        pub(crate) main: Conversation,
    }

    impl Main {
        pub(crate) async fn new(id: Uuid) -> Self {
            let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
            let main = store
                .ensure(id, &BossKey::main("desk", "the-person"))
                .await
                .unwrap();
            Self { store, main }
        }

        /// The notices of `kind` keyed `dedupes`, recorded for main, with
        /// the person's requests among them on its work list when `asked`.
        pub(crate) async fn given(
            &self,
            kind: NoticeKind,
            dedupes: &[&str],
            asked: bool,
        ) -> Vec<Notice> {
            for dedupe in dedupes {
                self.store
                    .record(&NewNotice {
                        conversation: self.main.id,
                        kind,
                        source: "desk".into(),
                        about: None,
                        dedupe: (*dedupe).into(),
                        text: "Why is the export slow?".into(),
                        at: Utc::now(),
                        digest: None,
                    })
                    .await
                    .unwrap();
            }
            let given: Vec<Notice> = self
                .store
                .pending(self.main.id, 100)
                .await
                .unwrap()
                .into_iter()
                .filter(|n| dedupes.contains(&n.notice.dedupe.as_str()))
                .collect();
            if asked {
                asks::track(self.store.as_ref(), &self.main, &given)
                    .await
                    .unwrap();
            }
            given
        }

        /// Main's turn, given `given`, running here, its run set up.
        pub(crate) fn running(&self, given: &[Notice]) -> (Arc<BossTurn>, Front) {
            let turn = BossTurn::new(self.main.latest_turn(), given);
            let front = Front::mark(&self.store, &self.main, &turn);
            runs(self.main.id);
            (turn, front)
        }
    }

    /// Main's turn of `id` running here on the person's words, one of
    /// their requests open.
    pub(crate) async fn hearing(id: Uuid) -> Front {
        let main = Main::new(id).await;
        let given = main.given(NoticeKind::Person, &["dm:asked"], true).await;
        main.running(&given).1
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::testing::{hearing, Main};
    use super::*;
    use crate::boss::store::NoticeKind;

    #[test]
    fn each_call_is_weighed_by_what_it_is_and_how_long_its_turn_has_run() {
        let within = FRONT_TURN - Duration::from_millis(1);
        for (tool, weight) in [
            ("crew.helper", Weight::Bookkeeping),
            ("crew.ask_person", Weight::Bookkeeping),
            ("crew.tell_person", Weight::Bookkeeping),
            ("crew.work", Weight::Bookkeeping),
            ("crew.channel", Weight::Bookkeeping),
            ("context.status", Weight::Bookkeeping),
            ("context.suggest", Weight::Bookkeeping),
            ("context.drop", Weight::Bookkeeping),
            ("session.set_label", Weight::Bookkeeping),
            ("memory", Weight::Bookkeeping),
            ("memory.recall", Weight::Bookkeeping),
            ("notes", Weight::Bookkeeping),
            ("notify", Weight::Bookkeeping),
            ("remember_preference", Weight::Bookkeeping),
            ("vault.get", Weight::Bookkeeping),
            ("vault.set", Weight::Bookkeeping),
            ("vault.list", Weight::Bookkeeping),
            ("tool.retrieve", Weight::Bookkeeping),
            ("crew.github", Weight::Quick),
            ("crew.machines", Weight::Quick),
            ("data.query", Weight::Quick),
            ("data.inspect", Weight::Quick),
            ("github.get_pull", Weight::Quick),
            ("github.get_issue", Weight::Quick),
            ("github.list_pulls", Weight::Quick),
            ("github.workflow_run_logs", Weight::Quick),
            ("linear.issue_get", Weight::Quick),
            ("jira.get_issue", Weight::Quick),
            ("exec.run", Weight::Quick),
            ("web.fetch", Weight::Quick),
            ("web.search", Weight::Quick),
            ("view_attachment", Weight::Quick),
            ("sessions", Weight::Quick),
            ("reminder", Weight::Quick),
            ("scheduler", Weight::Quick),
            ("identity.whoami", Weight::Quick),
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
            ("identity.lifecycle", Weight::Long),
            ("crew.github_pr", Weight::Long),
            ("crew.github_ci", Weight::Long),
            ("crew.github_branch", Weight::Long),
            ("crew.machine_folders", Weight::Long),
            ("crew.machine_make_folder", Weight::Long),
            ("crew.machine_run", Weight::Long),
            ("crew.inside", Weight::Long),
            ("context.fuse", Weight::Long),
            ("session.delete", Weight::Long),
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
    fn every_crew_tool_main_is_offered_is_its_bookkeeping_but_those_reading_beyond_desk() {
        for tool in super::super::tools::NAMES {
            let weight = if CREW_QUICK.contains(&tool) {
                Weight::Quick
            } else {
                Weight::Bookkeeping
            };
            assert_eq!(weigh(tool, Duration::ZERO), weight, "{tool}");
        }
        for tool in CREW_QUICK {
            assert!(
                super::super::tools::NAMES.contains(&tool),
                "{tool} is offered"
            );
        }
    }

    #[test]
    fn what_runs_past_the_budget_is_said_as_it_is_weighed() {
        let said = past_budget!();
        for named in BOOKKEEPING.iter().chain(&CREW_QUICK) {
            assert!(said.contains(named), "{named}: {said}");
        }
        assert!(
            said.contains("crew tools") && said.contains("context tools"),
            "{said}"
        );
        assert!(RUNNING_LONG.contains(said), "{RUNNING_LONG}");
    }

    #[test]
    fn what_main_is_told_of_a_held_call_says_only_what_it_can_do() {
        for (held, first) in [
            (Held::Refused, "Not run: your front answers in seconds"),
            (Held::Stopped, "This ran past 20 s in your front"),
        ] {
            let helper = told(held, Handover::Helper);
            assert!(helper.starts_with(first), "{helper}");
            assert!(helper.contains("Tell the person you're on it"), "{helper}");
            assert!(helper.contains("crew.helper start"), "{helper}");
            let full = told(held, Handover::Full);
            assert!(full.contains(super::super::channels::FULL), "{full}");
            assert!(full.contains("from what you know now"), "{full}");
            let no_ask = told(held, Handover::NoAsk);
            assert!(no_ask.contains("Don't tell them again"), "{no_ask}");
            for told in [full, no_ask] {
                assert!(told.starts_with(first), "{told}");
                for never in ["crew.helper start", "you're on it", "give this to a helper"] {
                    assert!(!told.contains(never), "{held:?}: {told}");
                }
            }
        }
    }

    #[test]
    fn what_main_is_told_says_the_front_s_own_times() {
        let secs = |d: Duration| format!("{} s", d.as_secs());
        assert!(RUNNING_LONG.contains(&secs(FRONT_SOFT)), "{RUNNING_LONG}");
        assert!(RUNNING_LONG.contains(&secs(FRONT_TURN)), "{RUNNING_LONG}");
        assert!(RUNNING_LONG.contains("crew.helper start"), "{RUNNING_LONG}");
        assert!(!RUNNING_LONG.contains("you're on it"), "{RUNNING_LONG}");
        let stopped = told(Held::Stopped, Handover::Helper);
        assert!(stopped.contains(&secs(FRONT_CALL)), "{stopped}");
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

    /// The call of `tool` made in the turn of the conversation `id`,
    /// answered after `takes`.
    async fn ran_for(id: Uuid, tool: &'static str, takes: Duration) -> ToolResult {
        workforce_agent::runner::CURRENT_SESSION_ID
            .scope(id.to_string(), async move {
                held(tool, json!({}), |_| async move {
                    tokio::time::sleep(takes).await;
                    Ok(ToolResult::success(json!("ran"), 0))
                })
                .await
                .unwrap()
            })
            .await
    }

    /// The call of `tool` made in the turn of the conversation `id`.
    async fn ran(id: Uuid, tool: &'static str) -> ToolResult {
        ran_for(id, tool, Duration::ZERO).await
    }

    #[tokio::test]
    async fn only_a_main_turn_on_the_person_s_words_running_here_is_held_to_its_front() {
        let main = Uuid::new_v4();
        let long = ["browser.navigate", "time.sleep", "investigate"];
        for tool in long {
            assert!(ran(main, tool).await.success, "{tool} not in front");
        }
        let front = hearing(main).await;
        for tool in long {
            let refused = ran(main, tool).await;
            assert!(!refused.success, "{tool}");
            assert_eq!(
                refused.error,
                Some(told(Held::Refused, Handover::Helper)),
                "{tool}"
            );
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

    #[tokio::test]
    async fn a_turn_of_notices_alone_runs_as_ever_until_it_is_given_the_person_s_words() {
        let main = Main::new(Uuid::new_v4()).await;
        let given = main.given(NoticeKind::TurnEnd, &["ended"], false).await;
        let (turn, _front) = main.running(&given);
        let id = main.main.id;
        assert!(super::is_front(&id.to_string()));
        assert_eq!(super::ran(id), None);
        for tool in ["browser.navigate", "github.pr_merge", "time.sleep"] {
            assert!(ran(id, tool).await.success, "{tool}");
        }

        let words = main.given(NoticeKind::Person, &["dm:later"], true).await;
        turn.followed_up("f-1", &words);
        followed(id, "f-1");
        assert!(super::ran(id).is_some(), "once given the person's words");
        assert!(!ran(id, "browser.navigate").await.success);
    }

    #[tokio::test]
    async fn with_no_request_of_the_person_s_open_main_is_not_sent_to_a_helper() {
        let main = Main::new(Uuid::new_v4()).await;
        let given = main.given(NoticeKind::Person, &["dm:said"], false).await;
        let (_, _front) = main.running(&given);
        let refused = ran(main.main.id, "browser.navigate").await;
        assert_eq!(refused.error, Some(told(Held::Refused, Handover::NoAsk)));
    }

    #[tokio::test]
    async fn a_request_a_helper_holds_already_is_not_handed_over_again() {
        let main = Main::new(Uuid::new_v4()).await;
        let given = main.given(NoticeKind::Person, &["dm:asked"], true).await;
        let (_, _front) = main.running(&given);
        let helper = main
            .store
            .ensure_child(Uuid::new_v4(), &main.main, None, "thread")
            .await
            .unwrap();
        let ask = asks::ask_id(main.main.id, "dm:asked");
        assert!(main.store.hand(ask, helper.id).await.unwrap());
        let refused = ran(main.main.id, "browser.navigate").await;
        assert_eq!(refused.error, Some(told(Held::Refused, Handover::NoAsk)));
    }

    #[tokio::test]
    async fn with_no_room_beside_it_main_is_not_sent_to_a_helper() {
        let main = Main::new(Uuid::new_v4()).await;
        let given = main.given(NoticeKind::Person, &["dm:asked"], true).await;
        let (_, _front) = main.running(&given);
        for n in 0..super::super::channels::MAX_OPEN {
            main.store
                .ensure_child(Uuid::new_v4(), &main.main, None, &format!("thread-{n}"))
                .await
                .unwrap();
        }
        let refused = ran(main.main.id, "browser.navigate").await;
        assert_eq!(refused.error, Some(told(Held::Refused, Handover::Full)));
    }

    #[tokio::test(start_paused = true)]
    async fn past_its_turn_s_budget_main_runs_only_its_bookkeeping() {
        let main = Uuid::new_v4();
        let _front = hearing(main).await;
        assert!(ran(main, "web.fetch").await.success, "within its budget");
        tokio::time::advance(FRONT_TURN).await;
        let refused = ran(main, "web.fetch").await;
        assert_eq!(refused.error, Some(told(Held::Refused, Handover::Helper)));
        assert!(ran(main, "crew.helper").await.success, "its bookkeeping");
        assert!(ran(main, "crew.tell_person").await.success);
    }

    #[tokio::test(start_paused = true)]
    async fn the_clock_starts_once_the_turn_s_run_is_set_up() {
        let main = Main::new(Uuid::new_v4()).await;
        let given = main.given(NoticeKind::Person, &["dm:asked"], true).await;
        let turn = BossTurn::new(main.main.latest_turn(), &given);
        let _front = Front::mark(&main.store, &main.main, &turn);
        tokio::time::advance(FRONT_TURN * 2).await;
        assert!(
            ran(main.main.id, "web.fetch").await.success,
            "setting up is no time of its"
        );
        runs(main.main.id);
        tokio::time::advance(FRONT_TURN).await;
        assert!(!ran(main.main.id, "web.fetch").await.success);
    }

    #[tokio::test(start_paused = true)]
    async fn the_person_s_words_followed_up_get_the_whole_budget_and_nothing_else_does() {
        let main = Main::new(Uuid::new_v4()).await;
        let given = main.given(NoticeKind::Person, &["dm:asked"], true).await;
        let (turn, _front) = main.running(&given);
        let id = main.main.id;
        tokio::time::advance(FRONT_TURN).await;
        assert!(!ran(id, "web.fetch").await.success);

        assert!(super::ran(id).is_some());
        let ended = main.given(NoticeKind::TurnEnd, &["ended"], false).await;
        turn.followed_up("f-1", &ended);
        followed(id, "f-1");
        followed(id, "front-soft:1");
        assert!(!ran(id, "web.fetch").await.success, "no words of theirs");

        let more = main.given(NoticeKind::Person, &["dm:more"], true).await;
        turn.followed_up("f-2", &more);
        followed(id, "f-2");
        assert!(ran(id, "web.fetch").await.success, "their words again");
        tokio::time::advance(FRONT_TURN).await;
        assert!(!ran(id, "web.fetch").await.success);
    }

    #[tokio::test(start_paused = true)]
    async fn the_running_long_note_waits_on_the_front_s_own_clock() {
        let past = |id| tokio::time::timeout(FRONT_SOFT * 3, ran_past(id, FRONT_SOFT));
        let notices = Main::new(Uuid::new_v4()).await;
        let given = notices.given(NoticeKind::TurnEnd, &["ended"], false).await;
        let (_, _notices) = notices.running(&given);
        assert!(
            past(notices.main.id).await.is_err(),
            "never on notices alone"
        );

        let main = Main::new(Uuid::new_v4()).await;
        let given = main.given(NoticeKind::Person, &["dm:asked"], true).await;
        let (turn, _front) = main.running(&given);
        let id = main.main.id;
        tokio::time::advance(FRONT_TURN).await;
        let more = main.given(NoticeKind::Person, &["dm:more"], true).await;
        turn.followed_up("f-1", &more);
        followed(id, "f-1");
        let early = FRONT_SOFT - Duration::from_millis(1);
        assert!(
            tokio::time::timeout(early, ran_past(id, FRONT_SOFT))
                .await
                .is_err(),
            "counted from their latest words"
        );
        assert!(past(id).await.is_ok());
        assert!(super::ran(id).is_some_and(|ran| ran >= FRONT_SOFT));
    }

    #[tokio::test]
    async fn a_turn_s_end_leaves_the_next_turn_s_front_alone() {
        let main = Main::new(Uuid::new_v4()).await;
        let given = main.given(NoticeKind::Person, &["dm:asked"], true).await;
        let (_, ended) = main.running(&given);
        let next = BossTurn::new(format!("{}:next", main.main.latest_turn()), &given);
        let _next = Front::mark(&main.store, &main.main, &next);
        drop(ended);
        assert!(super::is_front(&main.main.id.to_string()));
        assert!(!ran(main.main.id, "investigate").await.success);
    }

    #[tokio::test(start_paused = true)]
    async fn a_capped_call_past_the_front_s_time_is_stopped_and_says_so() {
        let main = Uuid::new_v4();
        let _front = hearing(main).await;
        let stopped = ran_for(main, "web.fetch", Duration::from_secs(60)).await;
        assert!(!stopped.success);
        assert_eq!(stopped.error, Some(told(Held::Stopped, Handover::Helper)));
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
