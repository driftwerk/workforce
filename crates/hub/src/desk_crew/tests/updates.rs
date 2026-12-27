//! A boss's updates (overseer H7): nothing changed is no post, a result
//! goes out within the gather, decisions read as their rows, the composer
//! off or failing gives the plain update, Suggest's check-in is the one
//! post, and a restart neither loses nor repeats an update.

use super::super::actions::{Action, Target};
use super::super::updates::UpdateWriter;
use super::super::watcher::Trigger;
use super::*;
use workforce_common::channels::desk::{DeliveryKind, DeskPlace, DeskTarget};
use workforce_desk::account::{Account, Done, Ref, RefKind};
use workforce_desk::open_item::{NewItem, OpenKind};

/// A writer that answers `answer`, or fails.
struct Writer(Option<String>);

#[async_trait::async_trait]
impl UpdateWriter for Writer {
    async fn write(&self, _: &str, _: &str, _: &str, user: &str) -> eyre::Result<String> {
        match &self.0 {
            // Each session given, by its id, in the boss's words.
            Some(said) => {
                let ids: Vec<String> = user
                    .lines()
                    .filter_map(|l| l.strip_prefix("Session "))
                    .filter_map(|l| l.split_whitespace().next())
                    .map(|id| format!("{{\"id\": \"{id}\", \"text\": \"{said}\"}}"))
                    .collect();
                Ok(format!("{{\"sessions\": [{}]}}", ids.join(", ")))
            }
            None => eyre::bail!("the model is down"),
        }
    }
}

/// A writer that gives each decision `action` and `why`, and each
/// session `said`.
struct Deciding {
    action: String,
    why: String,
}

#[async_trait::async_trait]
impl UpdateWriter for Deciding {
    async fn write(&self, _: &str, _: &str, system: &str, user: &str) -> eyre::Result<String> {
        assert!(system.contains("at most 12 words"));
        let ids = |prefix: &str| -> Vec<String> {
            user.lines()
                .filter_map(|l| l.strip_prefix(prefix))
                .filter_map(|l| l.split_whitespace().next())
                .map(str::to_string)
                .collect()
        };
        let sessions: Vec<String> = ids("Session ")
            .iter()
            .map(|id| format!("{{\"id\": \"{id}\", \"text\": \"It merged.\"}}"))
            .collect();
        let decisions: Vec<serde_json::Value> = ids("Decision ")
            .iter()
            .map(|id| serde_json::json!({"id": id, "action": self.action, "why": self.why}))
            .collect();
        Ok(format!(
            "{{\"sessions\": [{}], \"decisions\": {}}}",
            sessions.join(", "),
            serde_json::Value::from(decisions)
        ))
    }
}

/// A writer whose first answer is too long and whose second is `again`
/// (too long too, or within bounds), counting its calls.
struct Reasking {
    again: (String, String, String),
    calls: std::sync::atomic::AtomicUsize,
    asked: parking_lot::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl UpdateWriter for Reasking {
    async fn write(&self, _: &str, _: &str, _: &str, user: &str) -> eyre::Result<String> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.asked.lock().push(user.to_string());
        let ids: Vec<String> = user
            .lines()
            .filter_map(|l| l.strip_prefix("Decision "))
            .filter_map(|l| l.split_whitespace().next())
            .map(str::to_string)
            .collect();
        let (headline, action, why) = match n {
            0 => (
                "Today I put a hold on tonight's release of acme-web and told the person all about it",
                "Put a hold on tonight's release of acme-web until the migration check passes on staging",
                "Because the migration check failed twice on staging this afternoon and it might again",
            ),
            _ => (self.again.0.as_str(), self.again.1.as_str(), self.again.2.as_str()),
        };
        let decisions: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| serde_json::json!({"id": id, "action": action, "why": why}))
            .collect();
        Ok(serde_json::json!({"headline": headline, "decisions": decisions}).to_string())
    }
}

/// A writer that counts its calls.
struct Counting(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl UpdateWriter for Counting {
    async fn write(&self, _: &str, _: &str, _: &str, _: &str) -> eyre::Result<String> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok("{\"sessions\": []}".into())
    }
}

/// The DM's messages delivered as updates.
fn updates(overseer: &AgentService) -> Vec<workforce_common::session::SessionMessage> {
    overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .map(|s| s.messages)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.desk
                .as_ref()
                .and_then(|d| d.delivery)
                .is_some_and(|k| k == DeliveryKind::Update)
        })
        .collect()
}

/// Keeps `s`'s account with `done` (each with a PR ref when it names one),
/// `now` and `next`, over whatever it had.
async fn account(d: &Desk, s: uuid::Uuid, done: &[&str], now: &str, next: &str) {
    let mut a = d
        .session_accounts_of(&[s])
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap_or_else(|| Account::new(s, "", chrono::Utc::now()));
    for text in done {
        a.done.push(Done {
            text: (*text).into(),
            refs: text
                .contains("PR")
                .then(|| Ref {
                    kind: RefKind::Pr,
                    id: "#622".into(),
                    url: None,
                })
                .into_iter()
                .collect(),
            at: chrono::Utc::now(),
            restated: false,
        });
    }
    a.now = now.into();
    a.next = next.into();
    d.store().session_account_put(&a).await.unwrap();
}

/// The boss's state is begun before anything is done, so all of it is news.
pub(super) async fn begun(crew: &Arc<CrewHub>) {
    crew.look_at_updates().await;
    crew.desk
        .store()
        .update_state("desk", chrono::Utc::now())
        .await
        .unwrap();
}

const ACT: &str = "[oversight]\nenabled = true\nlevel = \"act\"\nact = { nudge = true }\n";

/// What a session does this minute isn't news; a PR it opened is, sent
/// within the gather, in the writer's words, with its ref.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_changed_is_no_post_and_a_result_goes_out_within_the_gather() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        crew.set_update_writer(Arc::new(Writer(Some(
            "PR #622 is up; I'll merge it once CI is green.".into(),
        ))));
        begun(&crew).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        account(&d, s.id, &[], "Reading the code", "").await;
        // Told once, with nothing done: then only its now moves.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        account(&d, s.id, &[], "Writing the endpoint", "").await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            updates(&overseer).is_empty(),
            "what it does this minute is no news"
        );

        let started = std::time::Instant::now();
        account(
            &d,
            s.id,
            &["Opened PR #622 for the lead picker"],
            "Waiting on CI",
            "Merge it",
        )
        .await;
        let posted = eventually("the update", async || updates(&overseer).into_iter().next()).await;
        // 3 minutes of gather at 100 ms a minute, and a tick.
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "{:?}",
            started.elapsed()
        );
        assert!(
            posted
                .content
                .contains("**acme-web** — PR #622 is up; I'll merge it once CI is green."),
            "{}",
            posted.content
        );
        let extras = d
            .store()
            .extras(std::slice::from_ref(&posted.id))
            .await
            .unwrap()
            .remove(&posted.id)
            .and_then(|e| e.update)
            .expect("the update's extras");
        assert_eq!(extras.sessions.len(), 1);
        assert_eq!(extras.sessions[0].session_id, s.id.to_string());
        assert_eq!(extras.sessions[0].refs[0].id, "#622");
        // Told: nothing new is no second update.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(updates(&overseer).len(), 1);
    })
    .await;
}

/// A boss that runs as one conversation tells the person itself: what
/// would be a classic update or catch-up is never written into its DM, as
/// the same news makes one for a classic boss.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_that_runs_as_one_conversation_writes_no_classic_update() {
    classic_updates_of(ACT, 1).await;
    classic_updates_of(
        "[oversight]\nenabled = true\nlevel = \"act\"\nruntime = \"conversation\"\n\
         act = { nudge = true }\n",
        0,
    )
    .await;
}

/// That a boss overseeing as `oversight` writes `want` classic updates or
/// catch-ups into its DM for a PR one of its sessions opened.
async fn classic_updates_of(oversight: &'static str, want: usize) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", oversight, &[]).await;
        crew.set_update_writer(Arc::new(Writer(Some("PR #622 is up.".into()))));
        begun(&crew).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        account(
            &d,
            s.id,
            &["Opened PR #622 for the lead picker"],
            "Waiting on CI",
            "Merge it",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        crew.look_at_updates().await;
        let classic = overseer
            .sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .map(|s| s.messages)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| m.desk.and_then(|d| d.delivery))
            .filter(|k| matches!(k, DeliveryKind::Update | DeliveryKind::Away))
            .count();
        assert_eq!(classic, want, "{oversight}");
    })
    .await;
}

/// A decision reads as its row, word for word, in the text and the extras;
/// the composer off gives the plain update, and so does a writer that
/// fails.
#[tokio::test(flavor = "multi_thread")]
async fn decisions_read_as_their_rows_and_the_plain_update_stands_in() {
    for (toml, writer) in [
        (
            format!("{ACT}updates = {{ enabled = false }}\n"),
            Some("unused".to_string()),
        ),
        (ACT.to_string(), None),
    ] {
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", &toml, &[]).await;
            crew.set_update_writer(Arc::new(Writer(writer)));
            begun(&crew).await;
            // Held as by a running reply while both rows are written.
            let dm = overseer
                .sessions
                .find(DESK_CHANNEL, PERSON)
                .unwrap()
                .unwrap()
                .id
                .to_string();
            crew.manager_turns
                .lock()
                .insert(dm.clone(), chrono::Utc::now());
            let s = new_session(&d, dir.path(), "acme-web").await;
            let t0 = chrono::Utc::now() - chrono::Duration::minutes(1);
            crew.perform(
                &Action::Nudge {
                    to: Target::Session(s.id),
                    message: "Wait for green CI before merging.".into(),
                    reply_to: None,
                },
                crew.by_overseer("CI is red on main.").unwrap(),
            )
            .await
            .unwrap();
            account(&d, s.id, &["Merged PR #622"], "", "Deploy it").await;
            crew.manager_turns.lock().remove(&dm);
            crew.update_poke.notify_one();
            let row = d
                .store()
                .decisions_since("desk", t0, 10)
                .await
                .unwrap()
                .pop()
                .expect("the decision");
            let posted =
                eventually("the update", async || updates(&overseer).into_iter().next()).await;
            assert!(posted.content.contains(&row.said()), "{}", posted.content);
            assert!(
                posted
                    .content
                    .contains("**acme-web** — Done: Merged PR #622. Next: Deploy it."),
                "written plainly: {}",
                posted.content
            );
            // Its extras are kept just after it posts.
            let extras = eventually("its extras", async || {
                d.store()
                    .extras(std::slice::from_ref(&posted.id))
                    .await
                    .unwrap()
                    .remove(&posted.id)
                    .and_then(|e| e.update)
            })
            .await;
            assert_eq!(extras.decisions, vec![row.line()]);
            // Laid out plainly: a short line that never says the message,
            // which is kept whole beside it.
            assert_eq!(row.brief, "Sent acme-web a message.");
            assert_eq!(row.brief_why, "CI is red on main.");
            assert_eq!(
                row.message.as_deref(),
                Some("Wait for green CI before merging.")
            );
            assert_eq!(row.kind, workforce_desk::decision::DecisionKind::Acted);
            let l = &extras.decisions[0];
            assert_eq!(l.action, "Sent acme-web a message.");
            assert!(!l.action.contains("green CI") && !l.why.contains("green CI"));
            assert_eq!(l.message, row.message);
        })
        .await;
    }
}

/// The composer writes each decision's short line and why, never with the
/// message in them (one that does, or runs past 70 characters, is written
/// plainly), and what needs the person is laid out as the boss gave it.
#[tokio::test(flavor = "multi_thread")]
async fn decisions_and_needs_you_are_laid_out() {
    let message = "Hold the release until the migration check passes on staging.";
    for (action, why, expect_action, expect_why) in [
        (
            "Put a hold on tonight's release.",
            "The migration check failed on staging.",
            "Put a hold on tonight's release.",
            "The migration check failed on staging.",
        ),
        (
            "Told acme-web to hold the release until the migration check passes",
            "It said: hold the release until the migration check passes.",
            "Sent acme-web a message.",
            "The migration check failed on staging.",
        ),
    ] {
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
            crew.set_update_writer(Arc::new(Deciding {
                action: action.into(),
                why: why.into(),
            }));
            begun(&crew).await;
            let s = new_session(&d, dir.path(), "acme-web").await;
            let mut ask = NewItem::ask(
                "desk",
                OpenKind::Ask,
                Some(s.id),
                "Two staging records need a decision before the next PR. Which way?",
            );
            ask.options = vec!["Deactivate the roles".into(), "Leave both".into()];
            ask.recommendation = Some("Deactivate the roles; they can be put back.".into());
            ask.layout = workforce_desk::open_item::AskLayout {
                question: Some("Two staging records need a decision.".into()),
                points: vec!["A user with no organisation.".into()],
                recommended: Some("Deactivate the roles".into()),
                not_blocking: Some("The docs PR doesn't depend on it.".into()),
            };
            d.store().item_open(&ask).await.unwrap();
            crew.perform(
                &Action::Nudge {
                    to: Target::Session(s.id),
                    message: message.into(),
                    reply_to: None,
                },
                crew.by_overseer("The migration check failed on staging. Twice.")
                    .unwrap(),
            )
            .await
            .unwrap();
            let posted =
                eventually("the update", async || updates(&overseer).into_iter().next()).await;
            let u = eventually("its extras", async || {
                d.store()
                    .extras(std::slice::from_ref(&posted.id))
                    .await
                    .unwrap()
                    .remove(&posted.id)
                    .and_then(|e| e.update)
            })
            .await;
            let l = &u.decisions[0];
            assert_eq!(
                (l.action.as_str(), l.why.as_str()),
                (expect_action, expect_why)
            );
            assert!(l.action.chars().count() <= 70);
            assert_eq!(l.message.as_deref(), Some(message));
            // The text is the brief: its headline and short lines, never
            // the message it sent.
            assert!(!posted.content.contains(message), "{}", posted.content);
            assert_eq!(u.headline, "acme-web: 1 done, 1 waiting on you.");
            assert!(
                posted.content.starts_with(&u.headline),
                "{}",
                posted.content
            );
            let b = &u.brief[0];
            assert_eq!(b.session_id.as_deref(), Some(s.id.to_string().as_str()));
            assert_eq!(b.label, "acme-web");
            assert_eq!(b.items[0].kind, workforce_desk::update::BriefKind::Done);
            assert_eq!(b.items[0].action, expect_action.trim_end_matches('.'));
            assert_eq!(
                b.items[0].why.as_deref(),
                workforce_desk::decision::clause(expect_why).as_deref()
            );
            assert!(
                posted.content.contains(&format!("✓ {}", b.items[0].action)),
                "{}",
                posted.content
            );
            let n = &u.needs_you[0];
            assert_eq!(n.question, "Two staging records need a decision.");
            assert_eq!(n.items, vec!["A user with no organisation.".to_string()]);
            assert_eq!(
                n.options
                    .iter()
                    .filter(|o| o.recommended)
                    .map(|o| o.label.as_str())
                    .collect::<Vec<_>>(),
                vec!["Deactivate the roles"]
            );
            assert_eq!(
                n.not_blocking.as_deref(),
                Some("The docs PR doesn't depend on it.")
            );
            assert_eq!(u.waiting[0].options.len(), 2, "waiting stays as it was");
        })
        .await;
    }
}

/// At Suggest the check-in is the one post: no update of its own.
#[tokio::test(flavor = "multi_thread")]
async fn at_suggest_the_check_in_is_the_one_post() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "Here is where things are.",
            "[oversight]\nenabled = true\nlevel = \"suggest\"\n",
            &[],
        )
        .await;
        begun(&crew).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        account(&d, s.id, &["Opened PR #622"], "", "Merge it").await;
        let check_in = eventually("the update's check-in", async || {
            d.store()
                .latest_check_in("desk")
                .await
                .ok()
                .flatten()
                .filter(|c| {
                    c.prompt.contains("Your update to the person is due") && c.reply.is_some()
                })
        })
        .await;
        assert!(
            check_in
                .prompt
                .contains("**acme-web** — Done: Opened PR #622."),
            "{}",
            check_in.prompt
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(updates(&overseer).is_empty(), "no update of its own");
        // Told once: the same check-in is still the latest.
        assert_eq!(
            d.store()
                .latest_check_in("desk")
                .await
                .unwrap()
                .map(|c| c.id),
            Some(check_in.id),
            "told once"
        );
        // Its message, in the DM, is the one post.
        let dm = overseer
            .sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .unwrap();
        assert_eq!(
            dm.messages
                .iter()
                .filter(|m| m.content.contains("Here is where things are."))
                .count(),
            1
        );
    })
    .await;
}

/// A writer that holds its first write until the test lets it go: what
/// gathers an update caught mid-gather.
#[derive(Default)]
struct Holding {
    entered: std::sync::atomic::AtomicBool,
    open: tokio::sync::Notify,
    /// What each write was given, the first first.
    given: parking_lot::Mutex<Vec<String>>,
}

impl Holding {
    fn entered(&self) -> bool {
        self.entered.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl UpdateWriter for Holding {
    async fn write(
        &self,
        boss: &str,
        owner: &str,
        system: &str,
        user: &str,
    ) -> eyre::Result<String> {
        if !self.entered.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.open.notified().await;
        }
        self.given.lock().push(user.to_string());
        Writer(Some("Opened PR #622.".into()))
            .write(boss, owner, system, user)
            .await
    }
}

/// A boss at Suggest whose crew's loops stop as they start, so the looks
/// and wake-ups that matter are the test's own, its update written by a
/// [`Holding`] writer, and a session's PR as its news.
async fn suggesting_by_hand(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
) -> (
    Arc<AgentService>,
    Arc<CrewHub>,
    Desk,
    Arc<Holding>,
    wiremock::MockServer,
) {
    let d = desk(pool, dir).await;
    let (overseer, crew, d, writer, llm, _) = by_hand_on(dir, d, "level = \"suggest\"", FAST).await;
    (overseer, crew, d, writer, llm)
}

/// As [`suggesting_by_hand`] overseeing as `oversight` says, on the desk
/// `d`; and the session.
async fn by_hand_on(
    dir: &Path,
    d: Desk,
    oversight: &str,
    timing: Timing,
) -> (
    Arc<AgentService>,
    Arc<CrewHub>,
    Desk,
    Arc<Holding>,
    wiremock::MockServer,
    uuid::Uuid,
) {
    let stopped = CancellationToken::new();
    stopped.cancel();
    let (overseer, crew, d, llm) = overseeing_until(
        dir,
        d,
        "Here is where things are.",
        &format!("[oversight]\nenabled = true\n{oversight}\n"),
        &[],
        timing,
        stopped,
    )
    .await;
    let writer = Arc::new(Holding::default());
    crew.set_update_writer(writer.clone());
    begun(&crew).await;
    let s = new_session(&d, dir, "acme-web").await;
    account(&d, s.id, &["Opened PR #622"], "", "Merge it").await;
    (overseer, crew, d, writer, llm, s.id)
}

/// A model for sessions' accounts that is never reached: the tests say
/// when an account caught up with a turn end.
struct NoModel;

#[async_trait::async_trait]
impl workforce_desk::account::Accountant for NoModel {
    async fn answer(
        &self,
        _: uuid::Uuid,
        _: workforce_desk::engine::Engine,
        _: &str,
        _: &str,
        _: workforce_desk::account::Call,
    ) -> eyre::Result<workforce_desk::memory::derive::Answered> {
        eyre::bail!("no model for accounts here")
    }

    async fn gist(&self, _: uuid::Uuid, _: Option<String>, _: Option<String>, _: bool) {}
}

/// A boss at `level` as [`by_hand_on`] has it, on a desk that keeps its
/// sessions' accounts, telling finished work and progress at once at any
/// hour.
async fn accounted_by_hand(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    level: &str,
    timing: Timing,
) -> (
    Arc<AgentService>,
    Arc<CrewHub>,
    Desk,
    Arc<Holding>,
    wiremock::MockServer,
    uuid::Uuid,
) {
    let d = desk_with(
        pool,
        dir,
        workforce_desk::Floor {
            accountant: Some(Arc::new(NoModel)),
            ..Default::default()
        },
    )
    .await;
    let oversight = format!(
        "level = \"{level}\"\nupdates = {{ finished = \"right_away\", progress = \"right_away\", quiet_hours = \"\" }}"
    );
    by_hand_on(dir, d, &oversight, timing).await
}

/// Session `s`'s turn end at `at`, as the watcher has it.
fn turn_end(s: uuid::Uuid, at: chrono::DateTime<chrono::Utc>) -> Trigger {
    Trigger {
        news: Some(super::super::watcher::News { session: s, at }),
        ..Trigger::line("acme-web finished · Opened PR #622.".into())
    }
}

/// A wake-up's check-in with `triggers`, as the wake loop runs it: whether
/// it ran.
fn woken_by(crew: &Arc<CrewHub>, triggers: Vec<Trigger>) -> tokio::task::JoinHandle<bool> {
    let crew = Arc::clone(crew);
    tokio::spawn(async move {
        let (service, o) = crew.overseer_named("desk").unwrap();
        crew.wake_settled(service, o, triggers, "a check-in").await
    })
}

/// The boss's update told by a look's own check-in, its update written
/// at once.
async fn told_by_a_look(crew: &CrewHub, d: &Desk, writer: &Holding) {
    writer.open.notify_one();
    while !writer.entered() {
        crew.look_at_updates().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eventually("the update told", async || {
        let s = d
            .store()
            .update_state("desk", chrono::Utc::now())
            .await
            .ok()?;
        (s.pending.is_none() && s.last_update_at.is_some()).then_some(())
    })
    .await;
}

/// The person's posts carrying the boss's words.
fn posts(overseer: &AgentService) -> usize {
    overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .unwrap()
        .messages
        .iter()
        .filter(|m| m.content.contains("Here is where things are."))
        .count()
}

/// A wake-up's check-in about the session's PR, under the boss's mind as
/// the wake loop runs it: whether it ran.
fn woken(crew: &Arc<CrewHub>) -> tokio::task::JoinHandle<bool> {
    woken_by(crew, vec![Trigger::line("acme-web opened PR #622.".into())])
}

/// The person was told once since `since`: one post, the last of
/// `check_ins` check-ins carrying the update (a wake-up's when `by_wake`,
/// else one of its own), no update of its own, and the update told.
async fn told_once(
    overseer: &AgentService,
    d: &Desk,
    since: chrono::DateTime<chrono::Utc>,
    check_ins: i64,
    by_wake: bool,
) {
    let dm = overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .unwrap();
    let posts = dm
        .messages
        .iter()
        .filter(|m| m.content.contains("Here is where things are."))
        .count();
    assert_eq!(posts, 1, "one post");
    assert!(updates(overseer).is_empty(), "no update of its own");
    assert_eq!(
        d.store().wake_ups_since("desk", since).await.unwrap(),
        check_ins,
        "check-ins"
    );
    let c = d.store().latest_check_in("desk").await.unwrap().unwrap();
    assert!(
        c.prompt.contains("Your update to the person is due")
            && c.prompt.contains("Here is what happened on the crew") == by_wake,
        "carrying the update: {}",
        c.prompt
    );
    let state = d
        .store()
        .update_state("desk", chrono::Utc::now())
        .await
        .unwrap();
    assert!(state.pending.is_none(), "{:?}", state.pending);
    assert!(state.last_update_at.is_some(), "told");
}

/// A wake-up while a look is gathering the update waits for the gather,
/// then carries the update: the look's own check-in finds it told when it
/// reads it again under the boss's mind, and posts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_up_beside_a_look_mid_gather_carries_its_update_as_the_one_post() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, _llm) = suggesting_by_hand(dir.path(), pool).await;
        let looking = {
            let (crew, writer) = (Arc::clone(&crew), Arc::clone(&writer));
            tokio::spawn(async move {
                while !writer.entered() {
                    crew.look_at_updates().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        };
        eventually("the look gathering", async || {
            writer.entered().then_some(())
        })
        .await;
        let wake = woken(&crew);
        eventually("the wake-up holding the mind", async || {
            (!crew.mind_free("desk")).then_some(())
        })
        .await;
        writer.open.notify_one();
        assert!(wake.await.unwrap(), "the wake-up ran");
        looking.await.unwrap();
        told_once(&overseer, &d, since, 1, true).await;
    })
    .await;
}

/// A look while a wake-up is gathering the update finds it held, and adds
/// nothing once the wake-up's check-in carried it.
#[tokio::test(flavor = "multi_thread")]
async fn a_look_beside_a_wake_up_mid_gather_adds_no_post_of_its_own() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, _llm) = suggesting_by_hand(dir.path(), pool).await;
        let wake = woken(&crew);
        eventually("the wake-up gathering", async || {
            writer.entered().then_some(())
        })
        .await;
        assert!(
            !crew.look_at_update_once().await,
            "the wake-up holds the update"
        );
        writer.open.notify_one();
        assert!(wake.await.unwrap(), "the wake-up ran");
        crew.look_at_updates().await;
        told_once(&overseer, &d, since, 1, true).await;
    })
    .await;
}

/// A wake-up whose check-in gets no reply leaves the update it carried
/// for the next look, which posts it once in a check-in of its own.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_a_wake_up_carried_unanswered_goes_with_the_next_look() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, llm) = suggesting_by_hand(dir.path(), pool).await;
        let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let is_down = Arc::clone(&down);
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .and(move |_: &wiremock::Request| is_down.load(std::sync::atomic::Ordering::SeqCst))
            .respond_with(
                wiremock::ResponseTemplate::new(400)
                    .set_body_json(json!({"error": {"message": "down"}})),
            )
            .with_priority(1)
            .mount(&llm)
            .await;
        writer.open.notify_one();
        assert!(!woken(&crew).await.unwrap(), "no reply");
        down.store(false, std::sync::atomic::Ordering::SeqCst);
        crew.look_at_updates().await;
        told_once(&overseer, &d, since, 2, false).await;
    })
    .await;
}

/// Looks while the boss's mind is busy queue one check-in of its own for
/// the update between them, which posts it once the mind is free.
#[tokio::test(flavor = "multi_thread")]
async fn looks_behind_a_busy_mind_queue_one_check_in_for_the_update() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, _llm) = suggesting_by_hand(dir.path(), pool).await;
        writer.open.notify_one();
        let free = Arc::new(tokio::sync::Notify::new());
        let busy = {
            let (crew, free) = (Arc::clone(&crew), Arc::clone(&free));
            tokio::spawn(async move { crew.with_mind("desk", "a test", free.notified()).await })
        };
        eventually("the mind busy", async || {
            (!crew.mind_free("desk")).then_some(())
        })
        .await;
        // Looks until one writes the update, which then waits for the mind.
        let queued = {
            let (crew, writer) = (Arc::clone(&crew), Arc::clone(&writer));
            tokio::spawn(async move {
                while !writer.entered() {
                    crew.look_at_update_once().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        };
        eventually("a check-in queued", async || {
            crew.handing.lock().contains("desk").then_some(())
        })
        .await;
        assert!(crew.look_at_update_once().await, "a look of its own");
        assert!(!queued.is_finished(), "the first still waits for the mind");
        free.notify_one();
        busy.await.unwrap();
        queued.await.unwrap();
        told_once(&overseer, &d, since, 1, false).await;
    })
    .await;
}

/// An update written but not sent when the hub stopped goes out once
/// after; one already in the DM isn't sent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_neither_loses_nor_repeats_an_update() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        begun(&crew).await;
        let pending = |text: &str| workforce_desk::update::Pending {
            id: uuid::Uuid::new_v4(),
            text: text.into(),
            update: Default::default(),
            told: Default::default(),
            restated: vec![],
            cutoff: None,
            handed: false,
            sent: None,
            away: None,
        };
        // Kept before it went: sent once.
        d.store()
            .update_pend("desk", &pending("Kept, not sent."))
            .await
            .unwrap();
        let state = async || {
            d.store()
                .update_state("desk", chrono::Utc::now())
                .await
                .unwrap()
        };
        let marked = async || {
            let s = state().await;
            s.pending.is_none() && s.last_update_at.is_some()
        };
        crew.look_at_updates().await;
        crew.look_at_updates().await;
        eventually("sent", async || updates(&overseer).into_iter().next()).await;
        eventually("marked sent", async || marked().await.then_some(())).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(updates(&overseer).len(), 1);
        assert!(marked().await);

        // Sent, but the hub stopped before it was marked: not sent again.
        let p = pending("Sent, not marked.");
        let target =
            DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
        let mut delivery =
            crate::desk_surface::Delivery::text(DeliveryKind::Update, p.text.clone());
        delivery.request_id = Some(p.id.to_string());
        crate::desk_surface::deliver(&overseer, PERSON, &target, delivery)
            .await
            .unwrap();
        d.store().update_pend("desk", &p).await.unwrap();
        crew.look_at_updates().await;
        eventually("its pending let go", async || {
            state().await.pending.is_none().then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(updates(&overseer).len(), 2);
        assert!(state().await.pending.is_none());
    })
    .await;
}

/// An update whose only news is the times the boss left a session alone
/// asks the model nothing: those read as their rows, marked to fold.
#[tokio::test(flavor = "multi_thread")]
async fn left_alone_only_asks_the_composer_nothing() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let writer = Arc::new(Counting(Default::default()));
        crew.set_update_writer(writer.clone());
        begun(&crew).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        crew.record_nothing("desk", s.id, true, "It is still running its tests.")
            .await;
        let posted = eventually("the update", async || updates(&overseer).into_iter().next()).await;
        let u = eventually("its extras", async || {
            d.store()
                .extras(std::slice::from_ref(&posted.id))
                .await
                .unwrap()
                .remove(&posted.id)
                .and_then(|e| e.update)
        })
        .await;
        let l = &u.decisions[0];
        assert_eq!(l.kind, workforce_desk::decision::DecisionKind::LeftAlone);
        assert_eq!(l.action, "Let acme-web wait.");
        assert_eq!(l.why, "It is still running its tests.");
        assert_eq!(l.message, None);
        assert_eq!(writer.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    })
    .await;
}

/// What the composer writes past its bounds is asked again once, listing
/// only those fields; still too long, it is clipped: never over the limits.
#[tokio::test(flavor = "multi_thread")]
async fn an_over_long_update_is_asked_again_once_then_clipped() {
    let long = (
        "Today I put a hold on tonight's release of acme-web and told the person all about it",
        "Put a hold on tonight's release of acme-web until the migration check passes on staging",
        "Because the migration check failed twice on staging this afternoon and it might again",
    );
    for (again, expect) in [
        (
            (
                "Held acme-web's release.",
                "Put a hold on tonight's release.",
                "The migration check failed.",
            ),
            (
                "Held acme-web's release.",
                "Put a hold on tonight's release",
                "the migration check failed",
            ),
        ),
        (
            long,
            (
                "Today I put a hold on tonight's release of acme-web and told…",
                // Still past its bounds: the row's own line.
                "Sent acme-web a message",
                "Because the migration check failed twice on staging…",
            ),
        ),
    ] {
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
            let writer = Arc::new(Reasking {
                again: (again.0.into(), again.1.into(), again.2.into()),
                calls: Default::default(),
                asked: Default::default(),
            });
            crew.set_update_writer(writer.clone());
            begun(&crew).await;
            let s = new_session(&d, dir.path(), "acme-web").await;
            crew.perform(
                &Action::Nudge {
                    to: Target::Session(s.id),
                    message: "Hold the release until the migration check passes on staging.".into(),
                    reply_to: None,
                },
                crew.by_overseer("The migration check failed on staging.")
                    .unwrap(),
            )
            .await
            .unwrap();
            let posted =
                eventually("the update", async || updates(&overseer).into_iter().next()).await;
            let u = eventually("its extras", async || {
                d.store()
                    .extras(std::slice::from_ref(&posted.id))
                    .await
                    .unwrap()
                    .remove(&posted.id)
                    .and_then(|e| e.update)
            })
            .await;
            assert_eq!(
                writer.calls.load(std::sync::atomic::Ordering::SeqCst),
                2,
                "asked once more"
            );
            let second = writer.asked.lock()[1].clone();
            assert!(second.contains("too long in: headline"), "{second}");
            assert!(second.contains("action (at most 12 words"), "{second}");
            assert!(second.contains("why (at most 8 words)"), "{second}");
            assert_eq!(u.headline, expect.0);
            let item = &u.brief[0].items[0];
            assert_eq!(item.action, expect.1);
            assert_eq!(item.why.as_deref(), Some(expect.2));
            assert!(workforce_desk::crew::word_count(&u.headline) <= 12);
            assert!(workforce_desk::crew::word_count(&item.action) <= 12);
            assert!(item.action.chars().count() <= 70);
            assert!(workforce_desk::crew::word_count(item.why.as_deref().unwrap()) <= 8);
        })
        .await;
    }
}

/// An idle session's account refreshed by a restart, a switch of account
/// or a reader (its done lines said again in other words, what it waits on
/// reworded) is no event: no update, no "shipped" line, no "waiting" said
/// again. What it really does next still goes out, naming the session, and
/// says nothing of what was already told.
#[tokio::test(flavor = "multi_thread")]
async fn a_refreshed_or_restarted_idle_session_is_no_update() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        begun(&crew).await;
        let s = new_session(&d, dir.path(), "lead-management").await;
        let waiting = |a: &mut Account, w: &str| a.waiting_on = Some(w.into());
        // Shipped, and waiting on the person: told once.
        account(&d, s.id, &["PLT-3010 shipped"], "Idle", "").await;
        let mut a = d.session_account(s.id).await.unwrap().unwrap();
        waiting(&mut a, "the person's answer on the lead form");
        d.store().session_account_put(&a).await.unwrap();
        let first = eventually("the first update", async || {
            updates(&overseer).into_iter().next()
        })
        .await;
        assert!(first.content.contains("shipped"), "{}", first.content);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(updates(&overseer).len(), 1);

        // Desk restarts every idle session (an account switch, a hub
        // restart): each refresh says its work again, reworded.
        for again in ["Shipped PLT-3010.", "PLT-3010 is shipped"] {
            let mut a = d.session_account(s.id).await.unwrap().unwrap();
            a.done.push(Done {
                text: again.into(),
                refs: vec![],
                at: chrono::Utc::now(),
                restated: true,
            });
            waiting(&mut a, "The person's answer on the lead form.");
            a.now = "Waiting for the person".into();
            d.store().session_account_put(&a).await.unwrap();
            crew.look_at_updates().await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        assert_eq!(
            updates(&overseer).len(),
            1,
            "a refresh is no news: {:?}",
            updates(&overseer)
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );
        let state = d
            .store()
            .update_state("desk", chrono::Utc::now())
            .await
            .unwrap();
        assert!(
            state.pending.is_none() && state.gather_since.is_none(),
            "nothing gathers"
        );

        // A real step (a PR it opened) is news: said of the session, and
        // never the shipped line or the waiting again.
        account(&d, s.id, &["Opened PR #624 for the edit form"], "Idle", "").await;
        let second = eventually("the real update", async || {
            updates(&overseer).into_iter().nth(1)
        })
        .await;
        let text = second.content.to_lowercase();
        assert!(text.contains("pr #624"), "{text}");
        assert!(
            text.contains("lead-management"),
            "it names its session: {text}"
        );
        assert!(!text.contains("shipped"), "{text}");
        assert!(!text.contains("waiting"), "{text}");
    })
    .await;
}

/// The writing contract, end to end: a session named only by its ticket's
/// id is said by what its work is, its ids in brackets, with its link;
/// the update's headline never opens on the id.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_names_the_work_in_words_with_ids_in_brackets_and_its_session() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        // The model is down: written plainly, to the contract.
        crew.set_update_writer(Arc::new(Writer(None)));
        begun(&crew).await;
        let s = new_session(&d, dir.path(), "MAN-636").await;
        let mut a = Account::new(s.id, "", chrono::Utc::now());
        a.purpose = "Stop a bad key file printing the secret key into the logs".into();
        a.done.push(Done {
            text: "MAN-636: stopped it now that #640 has merged".into(),
            refs: vec![Ref {
                kind: RefKind::Pr,
                id: "#640".into(),
                url: Some("https://github.com/acme/keys/pull/640".into()),
            }],
            at: chrono::Utc::now(),
            restated: false,
        });
        d.store().session_account_put(&a).await.unwrap();
        let posted = eventually("the update", async || updates(&overseer).into_iter().next()).await;
        let extras = eventually("its extras", async || {
            d.store()
                .extras(std::slice::from_ref(&posted.id))
                .await
                .unwrap()
                .remove(&posted.id)
                .and_then(|e| e.update)
        })
        .await;
        let said = &extras.said[0];
        assert_eq!(workforce_desk::update_write::breaches(said), vec![]);
        assert_eq!(
            said.headline,
            "Stop a bad key file printing the secret key into the logs: stopped it now that the pull request (#640) has merged."
        );
        assert_eq!(said.ids, vec!["MAN-636".to_string()]);
        let link = said.session.as_ref().expect("its session's link");
        assert_eq!(link.session_id, s.id.to_string());
        assert_eq!(link.name, "MAN-636");
        assert!(
            !extras.headline.starts_with("MAN-636"),
            "{}",
            extras.headline
        );
    })
    .await;
}

/// Balanced: what finished waits for the roundup, a problem comes at
/// once, and the roundup ("Roundup now") says the finished work under
/// Finished, with what came at once folded in.
#[tokio::test(flavor = "multi_thread")]
async fn finished_work_waits_for_the_roundup_and_a_problem_comes_at_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let balanced = format!("{ACT}updates = {{ roundup = \"1h\", quiet_hours = \"\" }}\n");
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", &balanced, &[]).await;
        crew.set_update_writer(Arc::new(Writer(None)));
        begun(&crew).await;
        let web = new_session(&d, dir.path(), "acme-web").await;
        let api = new_session(&d, dir.path(), "acme-api").await;
        account(&d, web.id, &["Merged PR #622 for the lead picker"], "", "").await;
        // Past the gather and the ceiling: nothing goes right away.
        tokio::time::sleep(Duration::from_millis(1600)).await;
        assert!(updates(&overseer).is_empty(), "finished work waits");

        account(
            &d,
            api.id,
            &["The deploy failed on staging"],
            "",
            "Look at the logs",
        )
        .await;
        let posted = eventually("the problem", async || {
            updates(&overseer).into_iter().next()
        })
        .await;
        let extras = eventually("its extras", async || {
            d.store()
                .extras(std::slice::from_ref(&posted.id))
                .await
                .unwrap()
                .remove(&posted.id)
                .and_then(|e| e.update)
        })
        .await;
        assert!(extras.roundup.is_none(), "a message right away");
        assert_eq!(extras.said.len(), 1, "{:?}", extras.said);
        assert_eq!(
            extras.said[0].kind,
            workforce_desk::update_write::EventKind::Problem
        );
        assert_eq!(
            extras.said[0].session.as_ref().unwrap().session_id,
            api.id.to_string()
        );

        assert_eq!(
            crew.roundup_now("desk").await,
            Some(workforce_desk::crew::RoundupNow::Asked)
        );
        let roundup = eventually("the roundup", async || {
            updates(&overseer).into_iter().nth(1)
        })
        .await;
        let r = eventually("its extras", async || {
            d.store()
                .extras(std::slice::from_ref(&roundup.id))
                .await
                .unwrap()
                .remove(&roundup.id)
                .and_then(|e| e.update)
                .and_then(|u| u.roundup)
        })
        .await;
        use workforce_desk::update_cadence::SectionKey;
        let finished = r
            .sections
            .iter()
            .find(|s| s.key == SectionKey::Finished)
            .expect("Finished");
        assert_eq!(
            finished.lines[0].session.as_ref().unwrap().session_id,
            web.id.to_string()
        );
        assert!(
            r.sections.iter().any(|s| s.key == SectionKey::WorthKnowing),
            "what came at once is folded in: {r:?}"
        );
        assert!(
            roundup.content.contains("**Finished**"),
            "{}",
            roundup.content
        );
    })
    .await;
}

/// A roundup with nothing to say is skipped: no message, and the next
/// starts from then. Asked for ("Roundup now"), it says there is nothing
/// new, in one line.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_roundup_is_skipped() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let balanced = format!("{ACT}updates = {{ roundup = \"1h\", quiet_hours = \"\" }}\n");
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", &balanced, &[]).await;
        begun(&crew).await;
        let (service, o) = crew.overseer_named("desk").unwrap();
        let now = chrono::Utc::now();
        let state = d.store().update_state("desk", now).await.unwrap();
        let skipped = crew
            .roundup(&service, PERSON, &o, &state, state.since, now, false)
            .await
            .unwrap();
        assert!(skipped.is_none(), "nothing to say: no roundup");
        let state = d.store().update_state("desk", now).await.unwrap();
        assert!(
            // Kept to the microsecond.
            state
                .roundup_at
                .is_some_and(|at| at >= now - chrono::Duration::milliseconds(1)),
            "the next starts from then"
        );
        assert!(updates(&overseer).is_empty());

        assert_eq!(
            crew.roundup_now("desk").await,
            Some(workforce_desk::crew::RoundupNow::Asked)
        );
        let said = eventually("the answer", async || updates(&overseer).into_iter().next()).await;
        assert!(
            said.content.starts_with("Nothing new since "),
            "{}",
            said.content
        );
        assert_eq!(crew.roundup_now("nobody").await, None);
    })
    .await;
}

/// The boss changes its own cadence on the person's word alone: in the
/// DM turn their message began. Outside any turn, in a check-in, or in a
/// turn another overseer relayed, it is refused and nothing is written.
#[tokio::test(flavor = "multi_thread")]
async fn the_cadence_is_changed_only_on_the_persons_own_word() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let tool =
            super::super::tools::CrewTool::for_level(&crew, "desk", &Default::default(), false)
                .into_iter()
                .find(|t| workforce_agent::tools::Tool::name(t) == super::super::cadence_tool::NAME)
                .expect("the cadence tool");
        let run = |sid: Option<String>| {
            let tool = &tool;
            async move {
                let input = serde_json::json!({ "roundup": "2h" });
                let call = workforce_agent::tools::Tool::execute(tool, input);
                match sid {
                    Some(sid) => workforce_agent::runner::CURRENT_SESSION_ID
                        .scope(sid, call)
                        .await
                        .unwrap(),
                    None => call.await.unwrap(),
                }
            }
        };
        let path = overseer
            .workspace
            .join(workforce_common::config_files::WORKSPACE_CONFIG);
        let written = || std::fs::read_to_string(&path).unwrap();
        let before = written();
        let dm = overseer
            .sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .unwrap();

        // No turn, and the DM with no message of the person's.
        assert!(!run(None).await.success);
        assert!(!run(Some(dm.id.clone())).await.success);
        // A check-in's own channel, though the person spoke in the DM.
        crew.person_turns
            .lock()
            .insert(dm.id.clone(), "roundup every two hours".into());
        let checkin = overseer
            .sessions
            .get_or_create(&format!("{DESK_CHANNEL}:checkin:x"), PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&checkin).unwrap();
        crew.person_turns
            .lock()
            .insert(checkin.id.clone(), "roundup every two hours".into());
        assert!(!run(Some(checkin.id.clone())).await.success, "a check-in");
        // Relayed by another overseer.
        crew.relayed_turns.lock().insert(dm.id.clone());
        assert!(!run(Some(dm.id.clone())).await.success, "relayed");
        assert_eq!(written(), before, "nothing written");
        crew.relayed_turns.lock().remove(&dm.id);

        // The person's own message, in their DM's turn.
        let r = run(Some(dm.id.clone())).await;
        assert!(r.success, "{:?}", r.error);
        assert!(written().contains("roundup = \"2h\""), "{}", written());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_reads_the_decisions_only_once_those_timed_before_it_are_written() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        // A decision still being written: an update waits for it before it
        // reads, as it would otherwise move its mark past it unsaid.
        let writing = crew.keeping.0.read().await;
        let read = {
            let crew = Arc::clone(&crew);
            tokio::spawn(async move {
                let (service, o) = crew.overseer_service().unwrap();
                let now = chrono::Utc::now();
                let state = crew.desk.store().update_state("desk", now).await.unwrap();
                crew.batch(&service, &o, &state, now, None).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !read.is_finished(),
            "read while a decision timed before it was still being written"
        );
        drop(writing);
        tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .expect("read once it is written")
            .unwrap();
        // A decision is timed as it is written, not as it was made: one made
        // before an update read and written after is timed after it.
        let mut late = workforce_desk::decision::BossDecision::new(
            "desk",
            workforce_desk::decision::Need::Question,
            "told it to wait",
            "CI is red.",
            workforce_desk::decision::How::Own,
        );
        late.at -= chrono::Duration::hours(1);
        let before = workforce_desk::crew::now();
        crew.record(&mut late).await;
        let kept = d.store().decision(late.id).await.unwrap().expect("kept");
        assert!(kept.at >= before, "{} < {before}", kept.at);
        assert_eq!(kept.at, late.at);
    })
    .await;
}

/// A look a test waits for while the loop's own look holds the boss's
/// update waits its turn, rather than returning with nothing begun: what
/// a session does after it is news, never before the gathering began.
#[tokio::test(flavor = "multi_thread")]
async fn a_look_waited_for_waits_its_turn_behind_the_loops_own() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        while !crew.updating.lock().insert("desk".to_string()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let look = tokio::spawn({
            let crew = Arc::clone(&crew);
            async move { crew.look_at_updates().await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!look.is_finished(), "it waits for the loop's look");
        crew.updating.lock().remove("desk");
        look.await.unwrap();
        let looked = chrono::Utc::now();
        let state = d
            .store()
            .update_state("desk", looked + chrono::Duration::days(1))
            .await
            .unwrap();
        assert!(state.since <= looked, "{} > {looked}", state.since);
    })
    .await;
}

/// A turn end of session `s` that ends now, its account caught up with
/// it: when it ended.
fn caught_up(d: &Desk, s: uuid::Uuid) -> chrono::DateTime<chrono::Utc> {
    let ended = workforce_desk::crew::now();
    d.account_turn_harvested_now(s);
    d.account_turn_caught_now(s);
    ended
}

/// A wake-up about a turn end the update already told, after its account
/// caught up, posts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_end_wake_up_after_the_update_told_it_posts_nothing() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "suggest", FAST).await;
        let ended = caught_up(&d, s);
        told_by_a_look(&crew, &d, &writer).await;
        assert!(woken_by(&crew, vec![turn_end(s, ended)]).await.unwrap());
        assert_eq!(posts(&overseer), 1, "one post");
        assert_eq!(d.store().wake_ups_since("desk", since).await.unwrap(), 1);
    })
    .await;
}

/// A wake-up about a turn end the update told and something more says
/// only the more.
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_up_about_told_news_and_more_posts_only_the_more() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (_overseer, crew, d, writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "suggest", FAST).await;
        let ended = caught_up(&d, s);
        told_by_a_look(&crew, &d, &writer).await;
        let more = Trigger::line("web asks for a review of PR #640.".into());
        assert!(woken_by(&crew, vec![turn_end(s, ended), more])
            .await
            .unwrap());
        assert_eq!(d.store().wake_ups_since("desk", since).await.unwrap(), 2);
        let c = d.store().latest_check_in("desk").await.unwrap().unwrap();
        assert!(c.prompt.contains("PR #640"), "{}", c.prompt);
        assert!(!c.prompt.contains("acme-web finished"), "{}", c.prompt);
    })
    .await;
}

/// A turn end's wake-up waits for its account, holding nothing, then its
/// one post is the update that tells it, without its line.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_end_wake_up_waits_for_its_account_then_posts_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "suggest", FAST).await;
        writer.open.notify_one();
        let ended = workforce_desk::crew::now();
        d.account_turn_harvested_now(s);
        let wake = woken_by(&crew, vec![turn_end(s, ended)]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!wake.is_finished(), "it waits for the account");
        assert!(crew.mind_free("desk"), "holding nothing");
        d.account_turn_caught_now(s);
        assert!(wake.await.unwrap());
        assert_eq!(posts(&overseer), 1, "one post");
        assert_eq!(d.store().wake_ups_since("desk", since).await.unwrap(), 1);
        let c = d.store().latest_check_in("desk").await.unwrap().unwrap();
        assert!(
            c.prompt.contains("Your update to the person is due"),
            "{}",
            c.prompt
        );
        assert!(!c.prompt.contains("acme-web finished"), "{}", c.prompt);
    })
    .await;
}

/// Looks as the loop makes them, until one gives `writer` a write past its
/// `written`th or a gather's worth of them wrote nothing: what they gave.
async fn looked(crew: &CrewHub, writer: &Holding, written: usize) -> Vec<String> {
    for _ in 0..20 {
        crew.look_at_updates().await;
        if writer.given.lock().len() > written {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    writer.given.lock()[written..].to_vec()
}

/// The wake-up said by its line with no account's refresh coming, then
/// the account coming with `next` as its next step and a new done line:
/// `check` given the person's posts after the next looks, and what they
/// gave the update's writer.
async fn late_account(next: &'static str, check: fn(usize, &[String])) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "suggest", FAST).await;
        caught_up(&d, s);
        told_by_a_look(&crew, &d, &writer).await;
        let written = writer.given.lock().len();
        assert!(
            woken_by(&crew, vec![turn_end(s, workforce_desk::crew::now())])
                .await
                .unwrap()
        );
        assert_eq!(posts(&overseer), 2, "the line went");
        account(&d, s, &["Merged PR #622"], "", next).await;
        d.account_turn_caught_now(s);
        let given = looked(&crew, &writer, written).await;
        check(posts(&overseer), &given);
    })
    .await;
}

/// An account that comes after its line went tells only what it adds:
/// its next step, never the done lines the line said.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_account_adds_only_its_next_step_after_the_line() {
    late_account("Deploy it", |posts, given| {
        assert_eq!(posts, 3, "one more, with what it adds");
        let given = given.join("\n");
        assert!(given.contains("next: Deploy it"), "{given}");
        assert!(!given.contains("did: Merged PR #622"), "{given}");
    })
    .await;
}

/// An account that comes after its line went and adds nothing to it is
/// told without a word.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_account_adding_nothing_beyond_the_line_is_told_silently() {
    late_account("Merge it", |posts, given| {
        assert_eq!(posts, 2, "nothing more");
        assert!(given.is_empty(), "{given:?}");
    })
    .await;
}

/// A turn end said by its line, its account caught up, while a look held
/// the update, is told by the update after only for what the line didn't
/// say.
#[tokio::test(flavor = "multi_thread")]
async fn a_caught_up_turn_end_said_beside_a_busy_update_is_not_told_again() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let timing = Timing {
            gather: Duration::from_secs(1),
            ..FAST
        };
        let (overseer, crew, d, writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "suggest", timing).await;
        writer.open.notify_one();
        let ended = caught_up(&d, s);
        assert!(crew.updating.lock().insert("desk".to_string()));
        assert!(woken_by(&crew, vec![turn_end(s, ended)]).await.unwrap());
        crew.updating.lock().remove("desk");
        assert_eq!(posts(&overseer), 1, "the line went");
        let given = looked(&crew, &writer, 0).await.join("\n");
        assert!(given.contains("next: Merge it"), "{given}");
        assert!(!given.contains("did: Opened PR #622"), "{given}");
    })
    .await;
}

/// An update written before a line's account came, sent after, keeps
/// what the line said told.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_sent_after_a_lines_account_came_keeps_it_told() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "suggest", FAST).await;
        caught_up(&d, s);
        told_by_a_look(&crew, &d, &writer).await;
        assert!(
            woken_by(&crew, vec![turn_end(s, workforce_desk::crew::now())])
                .await
                .unwrap()
        );
        let other = new_session(&d, dir.path(), "acme-api").await;
        account(&d, other.id, &["Opened PR #700"], "", "Merge it").await;
        let free = Arc::new(tokio::sync::Notify::new());
        let busy = {
            let (crew, free) = (Arc::clone(&crew), Arc::clone(&free));
            tokio::spawn(async move { crew.with_mind("desk", "a test", free.notified()).await })
        };
        eventually("the mind busy", async || {
            (!crew.mind_free("desk")).then_some(())
        })
        .await;
        let written = writer.given.lock().len();
        let queued = {
            let (crew, writer) = (Arc::clone(&crew), Arc::clone(&writer));
            tokio::spawn(async move {
                while writer.given.lock().len() == written {
                    crew.look_at_update_once().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        };
        eventually("its check-in queued", async || {
            crew.handing.lock().contains("desk").then_some(())
        })
        .await;
        account(&d, s, &["Merged PR #622"], "", "Merge it").await;
        d.account_turn_caught_now(s);
        free.notify_one();
        busy.await.unwrap();
        queued.await.unwrap();
        let after = writer.given.lock().len();
        let given = looked(&crew, &writer, after).await;
        assert!(given.is_empty(), "{given:?}");
    })
    .await;
}

/// The person's waiting item for session `s`'s question.
async fn waiting_on_person(d: &Desk, s: uuid::Uuid) -> uuid::Uuid {
    d.store()
        .item_open(&NewItem::raised(
            "desk",
            &format!("{}{s}:1", workforce_desk::open_item::WAITING_KEY),
            Some(s),
            "Which port?",
        ))
        .await
        .unwrap()
        .item()
        .id
}

/// The last update put `item` to the person.
fn asked_by_update(crew: &CrewHub, item: uuid::Uuid) {
    let mut p = workforce_desk::update::Pending {
        id: uuid::Uuid::new_v4(),
        text: "Here is where things are.".into(),
        update: Default::default(),
        told: Default::default(),
        restated: vec![],
        cutoff: None,
        handed: false,
        sent: None,
        away: None,
    };
    p.update.waiting = vec![workforce_desk::update::WaitingItem {
        item_id: item.to_string(),
        text: "Which port?".into(),
        age: String::new(),
        holding_up: None,
        recommendation: None,
        options: vec![],
        detail: None,
    }];
    crew.last_told_is("desk", &p);
}

/// Session `s`'s question, as the watcher wakes the boss for it.
fn asking(s: uuid::Uuid) -> Trigger {
    Trigger {
        about: Some(format!("asked:{s}:Which port?")),
        ..Trigger::line("acme-web asks “Which port?”".into())
    }
}

/// A wake-up about a question the last update put to the person, still
/// waiting on them, posts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_up_about_a_question_the_update_listed_posts_nothing() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "suggest", FAST).await;
        let item = waiting_on_person(&d, s).await;
        told_by_a_look(&crew, &d, &writer).await;
        asked_by_update(&crew, item);
        assert!(woken_by(&crew, vec![asking(s)]).await.unwrap());
        assert_eq!(posts(&overseer), 1, "the update's alone");
        assert_eq!(d.store().wake_ups_since("desk", since).await.unwrap(), 1);
    })
    .await;
}

/// A question the last update put to the person that they have since
/// settled leaves a new one of its session's to be said.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_after_the_one_the_update_listed_was_settled_is_said() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "suggest", FAST).await;
        let item = waiting_on_person(&d, s).await;
        told_by_a_look(&crew, &d, &writer).await;
        asked_by_update(&crew, item);
        d.store()
            .item_close(
                item,
                workforce_desk::open_item::ClosedBy::Person,
                "answered",
            )
            .await
            .unwrap();
        assert!(woken_by(&crew, vec![asking(s)]).await.unwrap());
        assert_eq!(posts(&overseer), 2, "the new question said");
        let c = d.store().latest_check_in("desk").await.unwrap().unwrap();
        assert!(c.prompt.contains("acme-web asks"), "{}", c.prompt);
    })
    .await;
}

/// At Act a turn end's wake-up never waits for its account.
#[tokio::test(flavor = "multi_thread")]
async fn an_act_level_wake_up_never_waits_for_an_account() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _writer, _llm, s) =
            accounted_by_hand(dir.path(), pool, "act", FAST).await;
        let ended = workforce_desk::crew::now();
        d.account_turn_harvested_now(s);
        let started = std::time::Instant::now();
        assert!(woken_by(&crew, vec![turn_end(s, ended)]).await.unwrap());
        assert!(
            started.elapsed() < FAST.gather / 2,
            "{:?}",
            started.elapsed()
        );
    })
    .await;
}
