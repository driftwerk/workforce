//! The conversation runtime end to end on Postgres (DW-868 §15): a boss
//! that runs as one conversation, on its real runner, hands and Desk
//! notices, over Desk's own sessions, its model scripted round by round.

mod chained;
mod chrome;
mod helpers;
mod restart;
mod rounds;
mod scopes;
mod stops;
mod transcripts;
mod updates;
mod waiting;

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::Cadence;
use workforce_desk::Desk;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::{PostgresConfig, PostgresPool};

use super::hands::HubHands;
use super::inbox::AGAIN;
use super::runner::{Hands as _, Runner};
use super::store::postgres::PostgresBossStore;
use super::store::{Conversation, ItemState, NewNotice, NoticeKind, Watch, WatchKind, WorkItem};
use super::watch::{Github, Poller, Unread};
use super::{BossKey, BossStore, Bosses};
use crate::desk_crew::tests::{
    agent, desk, eventually, hook, hook_url, hub_with, looks_ended, new_session, write_config,
    FAST, PERSON,
};
use crate::desk_crew::{CrewHub, Timing};
use crate::serve::AgentService;

const BOSS: &str = "desk";

/// A conversation boss's config, with `scope`: its sessions' turn ends
/// start a round at once, as the scenarios read them, never settling.
fn conversing(scope: &str) -> String {
    format!(
        "[oversight]\nenabled = true\nlevel = \"act\"\nruntime = \"conversation\"\nwake = {{ settle_seconds = 0 }}\n{scope}"
    )
}

/// `c`'s cadence keys as `[oversight.updates]` says them.
fn written(c: &Cadence) -> String {
    let quiet = c.quiet_hours.map_or(String::new(), |((fh, fm), (uh, um))| {
        format!("{fh:02}:{fm:02}-{uh:02}:{um:02}")
    });
    let roundup = c
        .needs_you_roundup
        .map_or(String::new(), workforce_common::oversight::clock_text);
    let keys = c
        .preset_keys()
        .map(|(k, v)| format!("{k} = \"{v}\""))
        .chain([
            format!("quiet_hours = \"{quiet}\""),
            format!("needs_you_roundup = \"{roundup}\""),
        ])
        .collect::<Vec<_>>()
        .join(", ");
    conversing(&format!("updates = {{ {keys} }}\n"))
}

/// `c` with no quiet hours and no morning roundup of what needs the
/// person, so what it lets through and posts never hangs on the time of
/// day.
fn all_day(c: Cadence) -> Cadence {
    Cadence {
        quiet_hours: None,
        needs_you_roundup: None,
        ..c
    }
}

/// A scenario's Postgres: Desk's pool, and the boss store on the same
/// database, with what reaches its rows. However the test ends, what is in
/// [`Kept::running`] is stopped after it ([`stop_hubs`]).
async fn on_postgres<F, Fut>(test: F)
where
    F: FnOnce(PostgresPool, Kept) -> Fut,
    Fut: Future<Output = ()>,
{
    use futures::FutureExt as _;
    let config = Mutex::new(None);
    let config = &config;
    with_test_pool(
        |c| {
            *config.lock().unwrap() = Some(c.clone());
            workforce_desk::store::build_pool(c)
        },
        |pool| async move {
            let c = config.lock().unwrap().take().unwrap();
            let kept = Kept::new(&c).await;
            let running = Arc::clone(&kept.running);
            let test = Box::pin(test(pool, kept));
            let ran = AssertUnwindSafe(test).catch_unwind().await;
            let running = std::mem::take(&mut *running.lock().unwrap());
            let stopped = AssertUnwindSafe(stop_hubs(running)).catch_unwind().await;
            // The test's own error first.
            if let Err(why) = ran.and(stopped) {
                std::panic::resume_unwind(why);
            }
        },
    )
    .await;
}

/// The hubs of a test whose sessions are in Postgres, and their pool.
#[derive(Default)]
struct Running {
    hubs: Vec<(Arc<CrewHub>, CancellationToken)>,
    sessions: Option<deadpool_postgres::Pool>,
}

/// Stops the hubs, and waits until no call to their sessions is left and
/// their loops over the open items have ended. Other loops of theirs call the
/// sessions, and so does what one left to a task: a call can still begin, but
/// with the pool closed it fails at once, without waiting.
async fn stop_hubs(running: Running) {
    for (_, cancel) in &running.hubs {
        cancel.cancel();
    }
    if let Some(sessions) = &running.sessions {
        sessions.close();
        eventually(
            "the end of the last call to the hubs' sessions",
            async || {
                // One given back as the pool closed can be left in it.
                sessions.retain(|_, _| false);
                let left = sessions.status();
                // One still opening its connection only waits.
                (left.size == 0 && left.waiting == 0).then_some(())
            },
        )
        .await;
    }
    for (crew, _) in &running.hubs {
        looks_ended(crew).await;
    }
}

/// Runs `test` on a runtime of its own, as `tokio::test` does, which ends
/// within a fixed time: one that doesn't fails the test.
fn on_a_runtime(test: impl Future<Output = ()>) {
    let limit = std::time::Duration::from_secs(10);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let ran = std::panic::catch_unwind(AssertUnwindSafe(|| runtime.block_on(test)));
    let ending = std::time::Instant::now();
    runtime.shutdown_timeout(limit);
    if let Err(why) = ran {
        std::panic::resume_unwind(why);
    }
    assert!(
        ending.elapsed() < limit,
        "a thread of the test's hubs never ended"
    );
}

/// The boss store, and its rows as a test reads them.
#[derive(Clone)]
struct Kept {
    store: Arc<dyn BossStore>,
    rows: PostgresPool,
    config: PostgresConfig,
    /// What to stop once the test is over.
    running: Arc<Mutex<Running>>,
}

/// A notice's row: its kind, its state, how many turns were given it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    kind: String,
    state: String,
    gives: i32,
}

impl Kept {
    async fn new(config: &PostgresConfig) -> Self {
        Self {
            store: Arc::new(PostgresBossStore::new(config).await.unwrap()),
            rows: PostgresBossStore::build_pool(config).unwrap(),
            config: config.clone(),
            running: Arc::default(),
        }
    }

    /// Every notice `conversation` has had, oldest first.
    async fn inbox(&self, conversation: Uuid) -> Vec<Row> {
        self.rows
            .get()
            .await
            .unwrap()
            .query(
                "SELECT kind, state, gives FROM inbox WHERE conversation = $1 ORDER BY seq",
                &[&conversation],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| Row {
                kind: r.get(0),
                state: r.get(1),
                gives: r.get(2),
            })
            .collect()
    }

    /// The turn each of `conversation`'s notices was given to, oldest first.
    async fn given(&self, conversation: Uuid) -> Vec<Option<String>> {
        self.rows
            .get()
            .await
            .unwrap()
            .query(
                "SELECT given_turn FROM inbox WHERE conversation = $1 ORDER BY seq",
                &[&conversation],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// The texts of `conversation`'s notices of `kind`, oldest first.
    async fn texts(&self, conversation: Uuid, kind: &str) -> Vec<String> {
        self.rows
            .get()
            .await
            .unwrap()
            .query(
                "SELECT text FROM inbox WHERE conversation = $1 AND kind = $2 ORDER BY seq",
                &[&conversation, &kind],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// Moves everything `conversation` keeps `by` into the past: the hub
    /// was away that long.
    async fn earlier(&self, conversation: Uuid, by: std::time::Duration) {
        let client = self.rows.get().await.unwrap();
        for sql in [
            "UPDATE inbox SET recorded_at = recorded_at - make_interval(secs => $2), \
             given_at = given_at - make_interval(secs => $2) WHERE conversation = $1",
            "UPDATE conversations SET imported_at = imported_at - make_interval(secs => $2) \
             WHERE id = $1",
        ] {
            client
                .execute(sql, &[&conversation, &by.as_secs_f64()])
                .await
                .unwrap();
        }
    }
}

/// One hub of a scenario: its Desk, and its crew with the boss `desk`
/// running as one conversation, its notices on, its runner running.
struct Hub {
    d: Desk,
    crew: Arc<CrewHub>,
    overseer: Arc<AgentService>,
    llm: Arc<wiremock::MockServer>,
    bosses: Bosses,
    cancel: CancellationToken,
}

impl Hub {
    /// A hub whose Desk is kept in `pool` and its runtime in `dir`, the
    /// boss overseeing as `oversight`.
    async fn start(dir: &Path, pool: PostgresPool, kept: &Kept, oversight: &str) -> Self {
        Self::timed(dir, pool, kept, oversight, FAST).await
    }

    /// [`Hub::start`], its crew's clocks `timing`.
    async fn timed(
        dir: &Path,
        pool: PostgresPool,
        kept: &Kept,
        oversight: &str,
        timing: Timing,
    ) -> Self {
        let (overseer, llm) = agent(dir, BOSS, "ok").await;
        write_config(&overseer, oversight);
        Self::over(dir, pool, kept, overseer, Arc::new(llm), timing).await
    }

    /// [`Hub::timed`], its boss's turns run as Claude Code rounds on
    /// `claude`'s scripted `claude`, on the Claude login the agent shares:
    /// the person here has no id a login of their own is kept under.
    async fn on_claude(
        dir: &Path,
        pool: PostgresPool,
        kept: &Kept,
        oversight: &str,
        claude: &crate::agent_turn::tests::Hub,
    ) -> Self {
        let overseer = Arc::clone(&claude.service);
        overseer
            .vault
            .as_ref()
            .expect("its vault")
            .set(
                workforce_common::subscription::SubscriptionKind::Claude.vault_key(),
                &format!("shared-{}", Uuid::new_v4()),
            )
            .unwrap();
        std::fs::create_dir_all(&overseer.workspace).unwrap();
        write_config(&overseer, oversight);
        let unused = wiremock::MockServer::start().await;
        Self::over(dir, pool, kept, overseer, Arc::new(unused), FAST).await
    }

    /// The same boss on a hub started again over the same Postgres, its
    /// Desk run from `dir`: this one is gone.
    async fn again(self, dir: &Path, pool: PostgresPool, kept: &Kept) -> Self {
        self.cancel.cancel();
        Self::over(dir, pool, kept, self.overseer, self.llm, FAST).await
    }

    async fn over(
        dir: &Path,
        pool: PostgresPool,
        kept: &Kept,
        overseer: Arc<AgentService>,
        llm: Arc<wiremock::MockServer>,
        timing: Timing,
    ) -> Self {
        let cancel = CancellationToken::new();
        Self::until(cancel, dir, pool, kept, overseer, llm, timing).await
    }

    /// [`Hub::start`], its crew's loops and its runner stopped from the
    /// start: nothing sweeps but the test.
    async fn stopped(dir: &Path, pool: PostgresPool, kept: &Kept, oversight: &str) -> Self {
        let (overseer, llm) = agent(dir, BOSS, "ok").await;
        write_config(&overseer, oversight);
        let cancel = CancellationToken::new();
        cancel.cancel();
        Self::until(cancel, dir, pool, kept, overseer, Arc::new(llm), FAST).await
    }

    /// [`Hub::over`], its loops running until `cancel`.
    async fn until(
        cancel: CancellationToken,
        dir: &Path,
        pool: PostgresPool,
        kept: &Kept,
        overseer: Arc<AgentService>,
        llm: Arc<wiremock::MockServer>,
        timing: Timing,
    ) -> Self {
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, overseer.agent_id.as_str())
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let d = desk(pool, dir).await;
        let bosses = Bosses::local(Arc::clone(&kept.store));
        let crew = CrewHub::start(
            hub_with(std::slice::from_ref(&overseer), Some(bosses.clone())),
            d.clone(),
            timing,
            cancel.clone(),
        );
        crew.tooled(&overseer).await;
        super::notices::install(&crew, &bosses);
        Self {
            d,
            crew,
            overseer,
            llm,
            bosses,
            cancel,
        }
    }

    /// Another replica's runner over this hub's boss.
    fn replica(&self) -> Arc<Runner> {
        Runner::new(
            Arc::new(HubHands::new(&self.crew, self.bosses.clone())),
            self.bosses.clone(),
            CancellationToken::new(),
        )
    }

    /// What a sweep does first: every conversing boss's conversation made
    /// and readied, and those of bosses that no longer run them handed back.
    async fn ready(&self) {
        HubHands::new(&self.crew, self.bosses.clone()).ready().await;
    }

    /// The boss's conversation with the person, made as a sweep makes it.
    async fn conversation(&self) -> Conversation {
        self.ready().await;
        self.bosses
            .store
            .find(&BossKey::main(self.overseer.agent_id.as_str(), PERSON))
            .await
            .unwrap()
            .expect("made once readied")
    }

    /// The Watch beside the boss's conversation with the person, which
    /// works every notice but the person's words, kept as a round keeps it.
    async fn watch(&self) -> Conversation {
        let main = self.conversation().await;
        super::channels::kept_watch(&self.bosses, self.overseer.sessions.as_ref(), &main)
            .await
            .unwrap()
    }

    /// A poller of the boss's watches, on any replica, GitHub saying every
    /// pull request is green.
    fn poller(&self) -> Poller {
        Poller::new(self.bosses.clone(), Arc::new(Green))
    }

    /// Records `text` as a notice of `kind` for `c`, and wakes it.
    async fn tell(&self, c: &Conversation, kind: NoticeKind, text: &str) -> i64 {
        let seq = self.record(c, kind, text).await;
        self.bosses.bus.kick(c.id).await;
        seq
    }

    /// Records `text` as a notice of `kind` for `c`, waking nothing.
    async fn record(&self, c: &Conversation, kind: NoticeKind, text: &str) -> i64 {
        self.bosses
            .store
            .record(&NewNotice {
                conversation: c.id,
                kind,
                source: "hub".into(),
                about: None,
                dedupe: text.into(),
                text: text.into(),
                at: Utc::now(),
                digest: None,
            })
            .await
            .unwrap()
            .unwrap()
    }

    /// The boss's model answers the first round carrying `marker` by
    /// calling `tool` with `arguments`.
    async fn calls(&self, marker: &str, tool: &str, arguments: Value) {
        crate::desk_crew::tests::calls_tool_once(
            &self.llm,
            marker,
            &tool.replace('.', "_"),
            arguments,
        )
        .await;
    }

    /// The boss's model never answers a round carrying `marker` in time:
    /// a streamed request, so the light model's quick reply is no round.
    async fn stalls(&self, marker: &str) {
        use wiremock::matchers::{body_partial_json, body_string_contains, method, path};
        use wiremock::{Mock, ResponseTemplate};
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(marker))
            .and(body_partial_json(serde_json::json!({ "stream": true })))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(600)))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&self.llm)
            .await;
    }

    /// What the boss's model was sent in its rounds, in order: the light
    /// model's calls, made whole and unstreamed, are none of them.
    async fn sent(&self) -> Vec<String> {
        self.llm
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| serde_json::from_slice::<Value>(&r.body).is_ok_and(|b| b["stream"] == true))
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }

    /// The handle of a piece of `c`'s family's work titled `title`, done, put on
    /// its work list: what a word to the person that isn't its answer
    /// names it is about (DW-1302 §8.2).
    async fn work_on(&self, c: &Conversation, title: &str) -> String {
        let now = Utc::now();
        let item = WorkItem {
            title: title.into(),
            state: ItemState::Done,
            ..super::work::blank(Uuid::new_v4(), c.root(), now, now)
        };
        self.bosses.store.add_item(&item).await.unwrap();
        super::work::handle(item.id)
    }

    /// The posts in the boss's DM with the person saying `said`: those the
    /// person sees, not the notes the hub wrote its model there, such as a
    /// turn told what the one before it told them.
    fn posted(&self, said: &str) -> usize {
        let dm = self.overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        said_in(
            dm.map(|mut dm| {
                dm.messages
                    .retain(|m| !crate::desk_surface::hub_note(m.content.trim()));
                dm
            }),
            said,
        )
    }

    /// How often `said` was told `c`'s person: posted in their DM, or held
    /// or kept for them, as Watch's words but the urgent are (DW-1302 H1).
    async fn told(&self, c: &Conversation, said: &str) -> usize {
        let held = self.bosses.store.held(c.root()).await.unwrap();
        self.posted(said) + held.iter().filter(|h| h.text.contains(said)).count()
    }

    /// The rows saying `said` in `c`'s own session: main's DM, or the
    /// thread a child keeps.
    fn shown(&self, c: &Conversation, said: &str) -> usize {
        said_in(self.overseer.sessions.get(&c.id.to_string()).unwrap(), said)
    }
}

/// How many of `session`'s rows say `said`.
fn said_in(session: Option<workforce_common::session::Session>, said: &str) -> usize {
    session.map_or(0, |s| {
        s.messages
            .iter()
            .filter(|m| m.content.contains(said))
            .count()
    })
}

/// `json!` of a work item's call.
fn work(action: &str, fields: Value) -> Value {
    let mut call = json!({ "action": action });
    if let (Some(call), Some(fields)) = (call.as_object_mut(), fields.as_object()) {
        call.extend(fields.clone());
    }
    call
}

/// GitHub, where every pull request's checks have passed.
struct Green;

#[async_trait]
impl Github for Green {
    async fn fetch(&self, _: &BossKey, _: &str, input: &Value) -> Result<Value, Unread> {
        Ok(
            json!({ "number": input["number"], "state": "open", "merged": false,
            "checks": { "overall": "success", "total": 3, "pending": 0, "success": 3, "failure": 0 } }),
        )
    }
}

/// The boss's watch on pull request `number` of `acme/web`, for `item`
/// that `session` works on, due a look now.
pub(super) fn pr_watch(conversation: Uuid, number: i64, item: Uuid, session: Uuid) -> Watch {
    let now = Utc::now();
    Watch {
        id: Uuid::new_v4(),
        conversation,
        kind: WatchKind::Pr,
        repo: Some("acme/web".into()),
        number: Some(number),
        run_id: None,
        branch: None,
        until_merged: false,
        note: format!("Merge PR #{number} once green, then mark its ticket done."),
        session: Some(session),
        item: Some(item),
        created_at: now,
        due_at: None,
        expires_at: now + Duration::hours(4),
        next_poll_at: now,
        polled_at: None,
        failures: 0,
        ended_at: None,
        outcome: None,
    }
}

/// A session of `hub`'s Desk, run from `dir`, working on ticket `ticket`,
/// that ends its turn saying it opened pull request `number`.
async fn opens_pr(hub: &Hub, dir: &Path, ticket: &str, number: i64) -> Uuid {
    let s = new_session(&hub.d, dir, &format!("ticket-{ticket}")).await;
    let url = hook_url(dir, s.id).await;
    for event in [
        json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
        json!({"hook_event_name": "UserPromptSubmit", "prompt": format!("Do ticket {ticket}.")}),
        json!({"hook_event_name": "Stop", "last_assistant_message": format!("Opened PR #{number} for ticket {ticket}; waiting on CI.")}),
    ] {
        hook(&url, event).await;
    }
    s.id
}

/// `c`'s item titled `title`, once it is in `state`.
async fn item_in(store: &dyn BossStore, c: Uuid, title: &str, state: ItemState) -> WorkItem {
    eventually(&format!("{title} {}", state.as_str()), async || {
        store
            .items(c, false)
            .await
            .unwrap()
            .into_iter()
            .find(|i| i.title == title && i.state == state)
    })
    .await
}
