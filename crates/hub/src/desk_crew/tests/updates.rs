//! A boss's updates (overseer H7): nothing changed is no post, a result
//! goes out within the gather, decisions read as their rows, the composer
//! off or failing gives the plain update, Suggest's check-in is the one
//! post, and a restart neither loses nor repeats an update.

use super::super::actions::{Action, Target};
use super::super::updates::UpdateWriter;
use super::slow_bosses::failing;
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
pub(super) fn updates(overseer: &AgentService) -> Vec<workforce_common::session::SessionMessage> {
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
pub(super) async fn account(d: &Desk, s: uuid::Uuid, done: &[&str], now: &str, next: &str) {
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
                ..Default::default()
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
        // The session never moves, and would soon be said to have gone
        // quiet: a check-in of its own, and not what this is about.
        let (overseer, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "Here is where things are.",
            "[oversight]\nenabled = true\nlevel = \"suggest\"\nwake = { quiet_minutes = 0 }\n",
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
        let latest = d.store().latest_check_in("desk").await.unwrap().unwrap();
        assert_eq!(latest.id, check_in.id, "told once, then: {}", latest.prompt);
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
    let stopped = CancellationToken::new();
    stopped.cancel();
    let d = desk(pool, dir).await;
    let (overseer, crew, d, llm) = overseeing_until(
        dir,
        d,
        "Here is where things are.",
        "[oversight]\nenabled = true\nlevel = \"suggest\"\n",
        &[],
        FAST,
        stopped,
    )
    .await;
    let writer = Arc::new(Holding::default());
    crew.set_update_writer(writer.clone());
    begun(&crew).await;
    let s = new_session(&d, dir, "acme-web").await;
    account(&d, s.id, &["Opened PR #622"], "", "Merge it").await;
    (overseer, crew, d, writer, llm)
}

/// What the test's wake-ups are about.
const WOKEN_FOR: &str = "acme-web opened PR #622.";

/// A wake-up's check-in about the session's PR, under the boss's mind as
/// the wake loop runs it: whether it ran.
fn woken(crew: &Arc<CrewHub>) -> tokio::task::JoinHandle<bool> {
    let crew = Arc::clone(crew);
    tokio::spawn(async move {
        let (service, o) = crew.overseer_named("desk").unwrap();
        let t = super::super::watcher::Trigger::line(WOKEN_FOR.into());
        crew.with_mind("desk", "a check-in", crew.wake(service, o, vec![t]))
            .await
    })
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

/// A wake-up whose check-in got no reply, the model down for it: the
/// update it carried, handed and not yet told.
async fn carried_unanswered(
    crew: &Arc<CrewHub>,
    d: &Desk,
    writer: &Holding,
    llm: &wiremock::MockServer,
) -> workforce_desk::update::Pending {
    // Mounted for its one call, never scoped: a guard's drop takes off
    // whichever mock its index points at once priorities are sorted.
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains(WOKEN_FOR))
        .respond_with(
            wiremock::ResponseTemplate::new(400)
                .set_body_json(json!({"error": {"message": "down"}})),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(llm)
        .await;
    writer.open.notify_one();
    assert!(!woken(crew).await.unwrap(), "no reply");
    d.store()
        .update_state("desk", chrono::Utc::now())
        .await
        .unwrap()
        .pending
        .filter(|p| p.handed && p.sent.is_none())
        .expect("handed, not told")
}

/// A `kind` check-in of the boss's, prompted `prompt`, that answered.
async fn answered(d: &Desk, kind: &str, prompt: String) {
    let c = workforce_desk::CheckIn {
        id: workforce_desk::crew::new_id(),
        at: chrono::Utc::now(),
        agent_id: "desk".into(),
        kind: kind.into(),
        prompt,
        reply: Some("Here is where things are.".into()),
    };
    d.store().put_check_in(&c).await.unwrap();
}

/// A check-in that carried `p` and answered, its reply kept but `p` never
/// marked told: as a restart, or a failed mark, leaves it.
async fn answered_unmarked(d: &Desk, p: &workforce_desk::update::Pending) {
    let prompt = format!("Your update to the person is due (update {}).", p.id);
    answered(d, "wake", prompt).await;
}

/// The update is told, with `check_ins` check-ins since `since`.
async fn told_after(d: &Desk, since: chrono::DateTime<chrono::Utc>, check_ins: i64) {
    let state = d
        .store()
        .update_state("desk", chrono::Utc::now())
        .await
        .unwrap();
    assert!(state.pending.is_none(), "{:?}", state.pending);
    assert!(state.last_update_at.is_some(), "told");
    assert_eq!(
        d.store().wake_ups_since("desk", since).await.unwrap(),
        check_ins,
        "check-ins"
    );
}

/// A wake-up whose check-in gets no reply leaves the update it carried
/// for the next look, which posts it once in a check-in of its own.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_a_wake_up_carried_unanswered_goes_with_the_next_look() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, llm) = suggesting_by_hand(dir.path(), pool).await;
        carried_unanswered(&crew, &d, &writer, &llm).await;
        crew.look_at_updates().await;
        told_once(&overseer, &d, since, 2, false).await;
    })
    .await;
}

/// A wake-up first after a restart, its update's check-in answered but
/// never marked told (a heartbeat answered after it when `heartbeat`),
/// marks it told and carries it no second time.
async fn wakes_after_an_unmarked_answer(pool: workforce_postgres::PostgresPool, heartbeat: bool) {
    let dir = tempfile::tempdir().unwrap();
    let since = chrono::Utc::now();
    let (_overseer, crew, d, writer, llm) = suggesting_by_hand(dir.path(), pool).await;
    let p = carried_unanswered(&crew, &d, &writer, &llm).await;
    answered_unmarked(&d, &p).await;
    if heartbeat {
        answered(
            &d,
            "heartbeat",
            "Your own scheduled check-in found something.".into(),
        )
        .await;
    }
    assert!(woken(&crew).await.unwrap(), "the wake-up ran");
    let c = d.store().latest_check_in("desk").await.unwrap().unwrap();
    assert!(
        !c.prompt.contains("Your update to the person is due"),
        "carried again: {}",
        c.prompt
    );
    crew.look_at_updates().await;
    told_after(&d, since, 3).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_up_after_an_answered_unmarked_check_in_carries_its_update_no_second_time() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        wakes_after_an_unmarked_answer(pool, false).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_heartbeat_answered_after_an_unmarked_check_in_does_not_hide_its_answer() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        wakes_after_an_unmarked_answer(pool, true).await;
    })
    .await;
}

/// An update sent on its own (the check-ins spent) that reached the DM
/// but was never marked sent is told by the next look, not handed to a
/// check-in and posted again.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_in_the_dm_but_never_marked_sent_is_not_posted_again() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, llm) = suggesting_by_hand(dir.path(), pool).await;
        let p = carried_unanswered(&crew, &d, &writer, &llm).await;
        let mut delivery =
            crate::desk_surface::Delivery::text(DeliveryKind::Update, p.text.clone());
        delivery.request_id = Some(p.id.to_string());
        let target =
            DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
        crate::desk_surface::deliver(&overseer, PERSON, &target, delivery)
            .await
            .unwrap();
        crew.look_at_updates().await;
        told_after(&d, since, 1).await;
        let dm = overseer
            .sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .unwrap();
        let id = p.id.to_string();
        let posts = dm
            .messages
            .iter()
            .filter(|m| m.desk.as_ref().and_then(|d| d.request_id.as_deref()) == Some(&id))
            .count();
        assert_eq!(posts, 1, "posted once");
    })
    .await;
}

/// After a check-in that carried an update, the DM has its prompt and
/// then `after`, its row no reply. The next look tells the update without
/// a post when `after` ends on a settled answer, and posts it once
/// otherwise.
async fn in_the_dm_after_its_check_in(
    after: Vec<workforce_common::session::SessionMessage>,
    settled: bool,
) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, llm) = suggesting_by_hand(dir.path(), pool).await;
        let p = carried_unanswered(&crew, &d, &writer, &llm).await;
        let mut dm = overseer
            .sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .unwrap();
        let prompt = format!("Your update to the person is due (update {}).", p.id);
        dm.messages
            .push(workforce_common::session::SessionMessage::user(
                &prompt, None, None, None,
            ));
        dm.messages.extend(after);
        overseer.sessions.save(&dm).unwrap();
        crew.look_at_updates().await;
        told_after(&d, since, if settled { 1 } else { 2 }).await;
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
        assert_eq!(posts, 1, "posted once");
    })
    .await;
}

/// The boss's `words`, as its turn keeps them.
fn said(words: &str) -> workforce_common::session::SessionMessage {
    workforce_common::session::SessionMessage {
        role: workforce_common::session::MessageRole::Assistant,
        ..workforce_common::session::SessionMessage::user(words, None, None, None)
    }
}

/// A check-in that answered in the DM, stopped before its row kept the
/// answer, leaves its update told and posted no second time.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_answered_in_the_dm_but_never_kept_is_not_posted_again() {
    in_the_dm_after_its_check_in(vec![said("Here is where things are.")], true).await;
}

/// A check-in cut off by a restart, whose rerun failed too, leaves its update
/// to be posted: the hub's apology is no answer of the check-in's.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_whose_cut_off_check_in_was_only_apologised_for_is_still_posted() {
    let apology = said(crate::slack_manager::RESUME_APOLOGY);
    in_the_dm_after_its_check_in(vec![apology], false).await;
}

/// A check-in that failed, followed by a card of Desk's own, leaves its
/// update to be posted: the card is no answer of the check-in's.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_whose_check_in_failed_before_a_card_is_still_posted() {
    let card = workforce_common::session::SessionMessage {
        desk: Some(workforce_common::channels::desk::DeskMark {
            delivery: Some(DeliveryKind::Question),
            ..Default::default()
        }),
        ..said("acme-web asks whether to merge PR #622.")
    };
    in_the_dm_after_its_check_in(vec![card], false).await;
}

/// A check-in whose turn never settled on an answer, its tool call the
/// last thing in the DM, leaves its update to be posted.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_whose_check_in_never_settled_is_still_posted() {
    let call = workforce_common::session::SessionMessage::tool(
        "crew.status",
        &json!({}),
        &json!({"ok": true}),
        true,
        1,
        None,
    );
    in_the_dm_after_its_check_in(vec![said("Let me look first."), call], false).await;
}

/// A look queued behind a busy mind, whose update a wake-up's check-in
/// answered meanwhile without marking it told, marks it told and posts
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_look_after_a_failed_mark_posts_nothing_more() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (_overseer, crew, d, writer, llm) = suggesting_by_hand(dir.path(), pool).await;
        let p = carried_unanswered(&crew, &d, &writer, &llm).await;
        let free = Arc::new(tokio::sync::Notify::new());
        let busy = {
            let (crew, free) = (Arc::clone(&crew), Arc::clone(&free));
            tokio::spawn(async move { crew.with_mind("desk", "a test", free.notified()).await })
        };
        eventually("the mind busy", async || {
            (!crew.mind_free("desk")).then_some(())
        })
        .await;
        let queued = {
            let crew = Arc::clone(&crew);
            tokio::spawn(async move { crew.look_at_update_once().await })
        };
        eventually("a check-in queued", async || {
            crew.handing.lock().contains("desk").then_some(())
        })
        .await;
        answered_unmarked(&d, &p).await;
        free.notify_one();
        busy.await.unwrap();
        assert!(queued.await.unwrap(), "a look of its own");
        told_after(&d, since, 2).await;
    })
    .await;
}

/// A writer that holds its first write until let go, and then fails, as
/// one past its bound does.
#[derive(Default)]
struct HeldThenDown(Holding);

#[async_trait::async_trait]
impl UpdateWriter for HeldThenDown {
    async fn write(&self, a: &str, b: &str, c: &str, user: &str) -> eyre::Result<String> {
        self.0.write(a, b, c, user).await?;
        eyre::bail!("the writer is down")
    }
}

/// A look whose writer fails (as past its bound) while a wake-up waits
/// for its gather writes the update plainly and lets go, and the wake-up
/// carries it as the one post.
#[tokio::test(flavor = "multi_thread")]
async fn a_gather_past_its_bound_leaves_the_wake_up_the_one_post() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, _writer, _llm) = suggesting_by_hand(dir.path(), pool).await;
        let writer = Arc::new(HeldThenDown::default());
        crew.set_update_writer(writer.clone());
        let looking = {
            let (crew, writer) = (Arc::clone(&crew), Arc::clone(&writer));
            tokio::spawn(async move {
                while !writer.0.entered() {
                    crew.look_at_updates().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        };
        eventually("the look gathering", async || {
            writer.0.entered().then_some(())
        })
        .await;
        let waits = crew.update_waits();
        let wake = woken(&crew);
        eventually("the wake-up waiting for the gather", async || {
            (crew.update_waits() > waits).then_some(())
        })
        .await;
        assert!(!looking.is_finished(), "the look still gathering");
        writer.0.open.notify_one();
        assert!(in_time(wake).await.unwrap(), "the wake-up ran");
        in_time(looking).await.unwrap();
        crew.look_at_updates().await;
        told_once(&overseer, &d, since, 1, true).await;
    })
    .await;
}

/// A wake-up whose own writer outlasts its bound carries the update
/// written plainly, as its one post.
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_ups_gather_past_its_bound_still_carries_its_update() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, _writer, _llm) = suggesting_by_hand(dir.path(), pool).await;
        crew.set_update_write_within(Duration::from_millis(300));
        assert!(in_time(woken(&crew)).await.unwrap(), "the wake-up ran");
        crew.look_at_updates().await;
        told_once(&overseer, &d, since, 1, true).await;
    })
    .await;
}

/// `f`, failed past a minute rather than left to hang.
async fn in_time<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), f)
        .await
        .expect("done within a minute")
}

/// An assignment's news waits for the person's own turn and then for the
/// boss's mind before its check-in begins.
#[tokio::test(flavor = "multi_thread")]
async fn an_assignments_news_is_written_once_the_bosss_mind_is_free() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (_overseer, crew, d, writer, _llm) = suggesting_by_hand(dir.path(), pool).await;
        writer.open.notify_one();
        let wake_ups = async || d.store().wake_ups_since("desk", since).await.unwrap();
        let person = crew.person_turn_began("desk");
        let free = Arc::new(tokio::sync::Notify::new());
        let busy = {
            let (crew, free) = (Arc::clone(&crew), Arc::clone(&free));
            tokio::spawn(async move { crew.with_mind("desk", "a plan", free.notified()).await })
        };
        eventually("the mind busy", async || {
            (!crew.mind_free("desk")).then_some(())
        })
        .await;
        let s = uuid::Uuid::new_v4();
        crew.wake_about("desk", s, format!("assignment:{s}"), NEWS.into());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!crew.mind_waited_for("desk"), "the person's turn first");
        drop(person);
        eventually("the news waiting for the mind", async || {
            crew.mind_waited_for("desk").then_some(())
        })
        .await;
        assert_eq!(wake_ups().await, 0, "the boss's mind first");
        free.notify_one();
        busy.await.unwrap();
        eventually("the news told", async || {
            (wake_ups().await == 1).then_some(())
        })
        .await;
    })
    .await;
}

/// A wake-up under the boss's mind takes the update a look handed to a
/// check-in of its own, which waits for that mind and then has nothing
/// left to say.
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_up_takes_the_update_that_waits_for_the_bosss_mind() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let since = chrono::Utc::now();
        let (overseer, crew, d, writer, _llm) = suggesting_by_hand(dir.path(), pool).await;
        writer.open.notify_one();
        let mut look = None;
        crew.with_mind("desk", "a test", async {
            let looking = {
                let (crew, d) = (Arc::clone(&crew), d.clone());
                tokio::spawn(async move {
                    // Looks until one hands the update on, past its gather;
                    // that one waits for the mind.
                    while d
                        .store()
                        .update_state("desk", chrono::Utc::now())
                        .await
                        .unwrap()
                        .last_update_at
                        .is_none()
                    {
                        crew.look_at_update_once().await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
            };
            look = Some(looking);
            eventually("the update handed to a check-in", async || {
                crew.handing.lock().contains("desk").then_some(())
            })
            .await;
            let (service, o) = crew.overseer_named("desk").unwrap();
            let t = super::super::watcher::Trigger::line(WOKEN_FOR.into());
            assert!(crew.wake(service, o, vec![t]).await, "the wake-up ran");
        })
        .await;
        in_time(look.expect("the look begun")).await.unwrap();
        told_once(&overseer, &d, since, 1, true).await;
    })
    .await;
}

/// What a boss's news says in these tests.
const NEWS: &str = "a held assignment wasn't sent";

/// How many of the boss's check-ins that say `news` ran, or were begun.
pub(super) async fn check_ins_with(
    pool: &workforce_postgres::PostgresPool,
    news: &str,
    ran: bool,
) -> i64 {
    let client = pool.get().await.unwrap();
    let sql = "SELECT count(*) FROM check_ins \
               WHERE strpos(prompt, $1) > 0 AND (reply IS NOT NULL OR NOT $2)";
    client.query_one(sql, &[&news, &ran]).await.unwrap().get(0)
}

/// A boss at Suggest that nothing else wakes, its crew's loops running,
/// its update written by a [`Holding`] writer, and a session.
struct Apart {
    overseer: Arc<AgentService>,
    crew: Arc<CrewHub>,
    d: Desk,
    llm: wiremock::MockServer,
    writer: Arc<Holding>,
    s: uuid::Uuid,
}

async fn told_apart(dir: &Path, pool: &workforce_postgres::PostgresPool) -> Apart {
    told_apart_at(dir, pool, FAST).await
}

/// Suggest, with nothing that wakes the boss by itself.
const APART: &str = "[oversight]\nenabled = true\nlevel = \"suggest\"\n\
    wake = { quiet_minutes = 0, waiting_minutes = 0, on_finish = false }\n";

/// [`told_apart`], its crew keeping `timing`.
async fn told_apart_at(
    dir: &Path,
    pool: &workforce_postgres::PostgresPool,
    timing: Timing,
) -> Apart {
    let reply = "Here is where things are.";
    let (overseer, crew, d, llm) =
        overseeing_at(dir, pool.clone(), reply, APART, &[], timing).await;
    let writer = Arc::new(Holding::default());
    crew.set_update_writer(writer.clone());
    begun(&crew).await;
    let s = new_session(&d, dir, "acme-web").await.id;
    Apart {
        overseer,
        crew,
        d,
        llm,
        writer,
        s,
    }
}

/// `tell` tells the boss [`NEWS`] about a session as an update is being
/// written, and the person's own turn begins while that is waited for: the
/// news still reaches the boss once their turn is over, and once only.
async fn news_outlasts_the_persons_turn(tell: fn(&Arc<CrewHub>, uuid::Uuid)) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (overseer, crew, d, writer, s) =
            (&boss.overseer, &boss.crew, &boss.d, &boss.writer, boss.s);
        account(d, s, &["Opened PR #622"], "", "Merge it").await;
        eventually("the update being written", async || {
            writer.entered().then_some(())
        })
        .await;
        tell(crew, s);
        eventually("the news waits for the update", async || {
            crew.mind_holder("desk").map(|_| ())
        })
        .await;
        let person = crew.person_turn_began("desk");
        let dm = overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let turn = hold_session(overseer, &dm.unwrap().id).await;
        writer.open.notify_one();
        eventually("its check-in found the DM busy", async || {
            let begun = check_ins_with(&pool, NEWS, false).await;
            (begun == 1 && crew.mind_holder("desk").is_none()).then_some(())
        })
        .await;
        assert_eq!(check_ins_with(&pool, NEWS, true).await, 0, "none ran");
        drop(turn);
        drop(person);
        eventually("the news told", async || {
            (check_ins_with(&pool, NEWS, true).await > 0).then_some(())
        })
        .await;
        // Past when the wake loop would have tried it again: 30 of its
        // minutes.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!(check_ins_with(&pool, NEWS, true).await, 1, "told once");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_assignments_news_outlasts_the_persons_turn_and_is_told_once() {
    news_outlasts_the_persons_turn(|crew, s| {
        crew.wake_about("desk", s, format!("assignment:{s}"), NEWS.into());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalls_news_outlasts_the_persons_turn_and_is_told_once() {
    news_outlasts_the_persons_turn(|crew, s| {
        crew.wake_on("desk", s, NEWS.into(), format!("stall:{s}"), "a stall");
    })
    .await;
}

/// News whose check-in found the DM held by a turn that outlasts the
/// person's yield and many of the wake loop's tries is told once that
/// turn is over, and once only.
#[tokio::test(flavor = "multi_thread")]
async fn news_outlasts_a_dm_held_past_the_wake_loops_tries() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (overseer, crew, s) = (&boss.overseer, &boss.crew, boss.s);
        boss.writer.open.notify_one();
        let dm = overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let turn = hold_session(overseer, &dm.unwrap().id).await;
        crew.wake_about("desk", s, format!("assignment:{s}"), NEWS.into());
        eventually("its check-in found the DM busy", async || {
            (check_ins_with(&pool, NEWS, false).await == 1).then_some(())
        })
        .await;
        // Past the wake loop's try and its one retry: 30 of its minutes.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!(
            check_ins_with(&pool, NEWS, false).await,
            1,
            "tried again while held"
        );
        drop(turn);
        eventually("the news told", async || {
            (check_ins_with(&pool, NEWS, true).await > 0).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(check_ins_with(&pool, NEWS, true).await, 1, "told once");
    })
    .await;
}

/// News `tell` tells the boss, whose turn the person stopped, isn't told
/// again: Desk never goes past their Stop.
async fn news_stopped(tell: fn(&Arc<CrewHub>, uuid::Uuid)) {
    use wiremock::matchers::{body_string_contains, method, path};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (overseer, crew, s) = (&boss.overseer, &boss.crew, boss.s);
        boss.writer.open.notify_one();
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(NEWS))
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .with_priority(1)
            .mount(&boss.llm)
            .await;
        tell(crew, s);
        eventually("its turn asks the model", async || {
            let asked = boss.llm.received_requests().await.unwrap_or_default();
            let mut asked = asked.iter().map(|r| String::from_utf8_lossy(&r.body));
            asked.any(|b| b.contains(NEWS)).then_some(())
        })
        .await;
        let dm = overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let dm = dm.unwrap().id;
        assert!(crate::session_handlers::stop_turn(&crew.state, overseer, &dm).await);
        eventually("the turn over", async || {
            crew.mind_holder("desk").is_none().then_some(())
        })
        .await;
        // Past when the wake loop would have told it again.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(check_ins_with(&pool, NEWS, false).await, 1, "told again");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn news_whose_turn_the_person_stopped_is_not_told_again() {
    news_stopped(|crew, s| {
        crew.wake_about("desk", s, format!("assignment:{s}"), NEWS.into());
    })
    .await;
}

/// As above, for news the person's turn kept back, stopped once the wake
/// loop tells it.
#[tokio::test(flavor = "multi_thread")]
async fn news_handed_back_whose_turn_the_person_stopped_is_not_told_again() {
    news_stopped(|crew, s| {
        let t = super::super::watcher::Trigger {
            routine: true,
            ..crew.news_about("desk", s, format!("assignment:{s}"), NEWS.into())
        };
        crew.wake_back.0.send(("desk".into(), vec![t])).unwrap();
    })
    .await;
}

/// A re-check after the person's answer still finds a session stuck when a
/// refresh said an older line of its again since: that is nothing done.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_only_said_again_hides_no_stuck_session_from_its_re_check() {
    const STILL: &str = "It still says it waits or is stuck";
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (d, s) = (&boss.d, boss.s);
        boss.writer.open.notify_one();
        let re_check = async || {
            let mut due = NewItem::ask(
                "desk",
                OpenKind::Promise,
                Some(s),
                "Check again on acme-web.",
            );
            let at = chrono::Utc::now() - chrono::Duration::seconds(1);
            due.dedupe_key = format!("recheck:{s}:{}", at.to_rfc3339());
            due.said = false;
            due.sessions = vec![s];
            due.holding_up = Some("the release key".into());
            due.done_when = Some("after the person's answer".into());
            d.store().item_open(&due).await.unwrap();
        };
        // Its own newest line says so.
        account(d, s, &["Blocked on the release key"], "", "").await;
        re_check().await;
        eventually("the boss told it is stuck", async || {
            (check_ins_with(&pool, STILL, true).await == 1).then_some(())
        })
        .await;
        // Its newest is an older one, only said again.
        let mut again = d.session_accounts_of(&[s]).await.unwrap().remove(0);
        again.done.push(Done {
            text: "Set up the release checklist".into(),
            refs: vec![],
            at: chrono::Utc::now(),
            restated: true,
        });
        d.store().session_account_put(&again).await.unwrap();
        re_check().await;
        eventually("the boss told it is still stuck", async || {
            (check_ins_with(&pool, STILL, true).await == 2).then_some(())
        })
        .await;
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

/// Once `n` check-ins that say `news` were begun, and none is under way.
async fn begun_with(
    boss: &Apart,
    pool: &workforce_postgres::PostgresPool,
    news: &'static str,
    n: i64,
) {
    eventually("the news tried", async || {
        let begun = check_ins_with(pool, news, false).await;
        (begun >= n && boss.crew.mind_holder("desk").is_none()).then_some(())
    })
    .await;
}

async fn told_with(pool: &workforce_postgres::PostgresPool, news: &'static str) {
    eventually("the news told", async || {
        (check_ins_with(pool, news, true).await > 0).then_some(())
    })
    .await;
}

/// Past when news is told again after its second time: 30 of the test's
/// minutes.
const PAST_THE_NEXT: Duration = Duration::from_millis(3500);

/// The crew's minute long enough to act within one.
const A_SECOND: Timing = Timing {
    minute: Duration::from_secs(1),
    ..FAST
};

fn assignment() -> String {
    format!("assignment:{}", uuid::Uuid::new_v4())
}

/// The boss's config no longer has it oversee.
async fn gone(boss: &Apart) {
    super::directives::set_level(&boss.overseer, "[oversight]\nenabled = false\n");
    eventually("the boss gone", async || {
        boss.crew.overseer_named("desk").is_none().then_some(())
    })
    .await;
}

/// A turn that began and failed may have acted: news is told in three of
/// those at most.
#[tokio::test(flavor = "multi_thread")]
async fn news_whose_turns_fail_is_let_go_after_the_third() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        boss.writer.open.notify_one();
        failing(&boss.llm, NEWS, 3).await;
        boss.crew
            .wake_about("desk", boss.s, assignment(), NEWS.into());
        begun_with(&boss, &pool, NEWS, 3).await;
        tokio::time::sleep(PAST_THE_NEXT + Duration::from_secs(1)).await;
        assert_eq!(
            check_ins_with(&pool, NEWS, false).await,
            3,
            "told in a fourth"
        );
        let unfinished = super::super::watcher::UNFINISHED;
        assert_eq!(
            check_ins_with(&pool, unfinished, false).await,
            2,
            "said to check what the last one did"
        );
    })
    .await;
}

/// A boss gone for a moment (its config reloading) is told its news once it
/// oversees again, all of it in one check-in.
#[tokio::test(flavor = "multi_thread")]
async fn all_that_waits_for_a_boss_gone_for_a_moment_is_told_at_once() {
    const FIRST: &str = "the first assignment wasn't sent";
    const SECOND: &str = "the second assignment wasn't sent";
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart_at(dir.path(), &pool, A_SECOND).await;
        boss.writer.open.notify_one();
        gone(&boss).await;
        for line in [FIRST, SECOND] {
            boss.crew
                .wake_about("desk", boss.s, assignment(), line.into());
        }
        super::directives::set_level(&boss.overseer, APART);
        told_with(&pool, FIRST).await;
        told_with(&pool, SECOND).await;
        let client = pool.get().await.unwrap();
        let sql = "SELECT count(*) FROM check_ins \
                   WHERE strpos(prompt, $1) > 0 OR strpos(prompt, $2) > 0";
        let row = client.query_one(sql, &[&FIRST, &SECOND]).await.unwrap();
        assert_eq!(row.get::<_, i64>(0), 1, "one for both");
    })
    .await;
}

/// A boss gone for good has its news let go: none is kept for one that
/// comes much later.
#[tokio::test(flavor = "multi_thread")]
async fn news_for_a_boss_gone_for_good_is_let_go() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        boss.writer.open.notify_one();
        gone(&boss).await;
        boss.crew
            .wake_about("desk", boss.s, assignment(), NEWS.into());
        assert!(!boss.crew.news_settled("desk"), "it waits a moment");
        eventually("the news let go", async || {
            boss.crew.news_settled("desk").then_some(())
        })
        .await;
        super::directives::set_level(&boss.overseer, APART);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(check_ins_with(&pool, NEWS, false).await, 0, "told late");
    })
    .await;
}

/// News isn't told again while the person types to the boss, but once they
/// pause.
#[tokio::test(flavor = "multi_thread")]
async fn news_told_again_waits_while_the_person_types() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart_at(dir.path(), &pool, A_SECOND).await;
        boss.writer.open.notify_one();
        failing(&boss.llm, NEWS, 1).await;
        boss.crew
            .wake_about("desk", boss.s, assignment(), NEWS.into());
        begun_with(&boss, &pool, NEWS, 1).await;
        // Told again a second from now; their typing holds it for three at
        // most.
        let typing = std::time::Instant::now();
        while typing.elapsed() < Duration::from_millis(1600) {
            assert!(boss.crew.typing_in("desk"));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            check_ins_with(&pool, NEWS, false).await,
            1,
            "told as they type"
        );
        told_with(&pool, NEWS).await;
    })
    .await;
}

const LOST: &str = "may never have received your message";
const ARRIVED: &str = "received your message after all";

/// Newer news about the same takes the place of news that waits to be told
/// again: the boss never hears the older one, least of all last.
#[tokio::test(flavor = "multi_thread")]
async fn newer_news_takes_the_place_of_older_that_waits() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        boss.writer.open.notify_one();
        let about = format!("unreceived:{}", uuid::Uuid::new_v4());
        failing(&boss.llm, LOST, 2).await;
        boss.crew
            .wake_about("desk", boss.s, about.clone(), LOST.into());
        // Told next in 30 of its minutes.
        begun_with(&boss, &pool, LOST, 2).await;
        boss.crew.wake_about("desk", boss.s, about, ARRIVED.into());
        told_with(&pool, ARRIVED).await;
        tokio::time::sleep(PAST_THE_NEXT).await;
        assert_eq!(check_ins_with(&pool, LOST, true).await, 0, "the older told");
        assert_eq!(check_ins_with(&pool, ARRIVED, true).await, 1, "told once");
    })
    .await;
}

/// Nor is it told when newer news about the same came while both waited for
/// the person's own turn, before either was first told.
#[tokio::test(flavor = "multi_thread")]
async fn older_news_is_not_told_once_newer_waits_with_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        boss.writer.open.notify_one();
        let about = format!("unreceived:{}", uuid::Uuid::new_v4());
        let person = boss.crew.person_turn_began("desk");
        for line in [LOST, ARRIVED] {
            boss.crew
                .wake_about("desk", boss.s, about.clone(), line.into());
        }
        drop(person);
        told_with(&pool, ARRIVED).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(check_ins_with(&pool, LOST, false).await, 0, "told too");
    })
    .await;
}

/// Older news handed back once the DM's turn is over comes after newer news
/// about the same: it is not told, and takes no newer one's place as they
/// wait in the wake loop.
#[tokio::test(flavor = "multi_thread")]
async fn older_news_handed_back_never_follows_newer() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        boss.writer.open.notify_one();
        let about = format!("unreceived:{}", uuid::Uuid::new_v4());
        for line in [LOST, ARRIVED] {
            boss.crew
                .wake_about("desk", boss.s, about.clone(), line.into());
            told_with(&pool, line).await;
        }
        // As the DM's turn hands them back: the newer, then the older.
        for line in [ARRIVED, LOST] {
            let t = boss
                .crew
                .news_about("desk", boss.s, about.clone(), line.into());
            let back = ("desk".to_string(), vec![t]);
            boss.crew.wake_back.0.send(back).unwrap();
        }
        eventually("the newer told again", async || {
            (check_ins_with(&pool, ARRIVED, true).await == 2).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(check_ins_with(&pool, LOST, false).await, 1, "told after it");
    })
    .await;
}

/// The boss's DM, held by another turn: no check-in runs meanwhile.
async fn dm_held(boss: &Apart) -> (crate::live_turns::LiveTurn, crate::serve::TurnInbox) {
    let dm = boss.overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
    hold_session(&boss.overseer, &dm.unwrap().id).await
}

/// News that no longer holds isn't told again: a promise closed while its
/// news waited for the DM's turn to end isn't said to be due.
#[tokio::test(flavor = "multi_thread")]
async fn news_that_no_longer_holds_is_not_told_again() {
    use workforce_desk::open_item::ClosedBy;
    use workforce_desk::open_item_store::Opened;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        // An update that says the promise waits for no writer.
        boss.writer.open.notify_one();
        let store = boss.d.store();
        let promise = NewItem::ask(
            "desk",
            OpenKind::Promise,
            Some(boss.s),
            "Report the release",
        );
        let Opened::New(promise) = store.item_open(&promise).await.unwrap() else {
            panic!("a new promise");
        };
        let turn = dm_held(&boss).await;
        let about = format!("owed:{}", promise.id);
        boss.crew
            .wake_on("desk", boss.s, NEWS.into(), about, "a promise due");
        begun_with(&boss, &pool, NEWS, 1).await;
        let closed = store.item_close(promise.id, ClosedBy::Boss, "brought in the DM");
        assert!(closed.await.unwrap().is_some());
        drop(turn);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            check_ins_with(&pool, NEWS, true).await,
            0,
            "told all the same"
        );
    })
    .await;
}

/// Nor is news told that stopped holding before its first check-in: a
/// promise closed while that waited for the person's own turn.
#[tokio::test(flavor = "multi_thread")]
async fn news_that_stopped_holding_while_it_first_waited_is_not_told() {
    use workforce_desk::open_item::ClosedBy;
    use workforce_desk::open_item_store::Opened;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        // An update that says the promise waits for no writer.
        boss.writer.open.notify_one();
        let store = boss.d.store();
        let promise = NewItem::ask(
            "desk",
            OpenKind::Promise,
            Some(boss.s),
            "Report the release",
        );
        let Opened::New(promise) = store.item_open(&promise).await.unwrap() else {
            panic!("a new promise");
        };
        let person = boss.crew.person_turn_began("desk");
        let about = format!("owed:{}", promise.id);
        boss.crew
            .wake_on("desk", boss.s, NEWS.into(), about, "a promise due");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(check_ins_with(&pool, NEWS, false).await, 0, "it waits");
        let closed = store.item_close(promise.id, ClosedBy::Boss, "brought in the DM");
        assert!(closed.await.unwrap().is_some());
        drop(person);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(check_ins_with(&pool, NEWS, false).await, 0, "told as due");
    })
    .await;
}

/// News of a hold is told only while it is so: that nothing asks the person
/// about it, or that its session wasn't told it is over.
#[tokio::test(flavor = "multi_thread")]
async fn news_of_a_hold_holds_until_it_is_asked_about_or_held_again() {
    use workforce_desk::hold_store::{Hold, Until};
    use workforce_desk::open_item::ClosedBy;
    use workforce_desk::preference::{PrefState, MAIN};
    use workforce_desk::rooms::YOU;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (crew, s, store) = (&boss.crew, boss.s, boss.d.store());
        let at = chrono::Utc::now();
        let holds = async |about: &str| crew.still_holds(Some(about), at).await;
        let ask = async |text: &str| {
            let ask = NewItem::ask("desk", OpenKind::Ask, Some(s), text);
            store.item_open(&ask).await.unwrap().item().id
        };
        let close = async |id: uuid::Uuid| {
            let closed = store.item_close(id, ClosedBy::Session, "It ended.").await;
            assert!(closed.unwrap().is_some());
        };
        let held = async |says: &str, question: uuid::Uuid| {
            let directive = store.directive_own(YOU, MAIN, says).await;
            let h = Hold {
                session: s,
                boss: "desk".into(),
                owner: YOU.into(),
                directive_id: directive.unwrap().unwrap().id,
                question,
                until: Until::PersonAnswers,
            };
            store.hold_put(&h).await.unwrap();
            h
        };

        let question = ask("Merge it now?").await;
        let h = held("Releases need my OK", question).await;
        let unasked = format!("unasked:{s}:{question}");
        assert!(!holds(&unasked).await, "its question is open");
        close(question).await;
        assert!(holds(&unasked).await, "nothing asks them");
        let again = ask("Ship it today?").await;
        assert!(!holds(&unasked).await, "asked again");
        close(again).await;
        assert!(holds(&unasked).await, "nothing asks them again");

        let unheld = format!("unheld:{s}:{}", h.directive_id);
        assert!(!holds(&unheld).await, "still held");
        let gone = store.preference_set_state(h.directive_id, PrefState::Retired);
        assert!(gone.await.unwrap().is_some());
        assert!(holds(&unheld).await, "over, and not told");
        assert!(!holds(&unasked).await, "its hold ended");
        held("Migrations need my OK", question).await;
        assert!(!holds(&unheld).await, "held again on another");
    })
    .await;
}

/// What news is about says whether it still holds when it is told;
/// what can't be told does.
#[tokio::test(flavor = "multi_thread")]
async fn news_holds_until_what_it_is_about_moved_on() {
    use workforce_desk::assignment::{Assignment, AssignmentState};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (crew, d, s) = (&boss.crew, &boss.d, boss.s);
        let at = chrono::Utc::now();
        let holds = async |about: String| crew.still_holds(Some(&about), at).await;

        for kept in ["stall", "recheck", "close-asked", "assignment", "owed"] {
            assert!(holds(format!("{kept}:{s}")).await, "{kept}");
        }
        assert!(holds(format!("close-asked:studio/{s}")).await);
        assert!(holds(format!("unreceived:{}", uuid::Uuid::new_v4())).await);
        assert!(crew.still_holds(None, at).await);

        for (state, still) in [
            (AssignmentState::Failed, true),
            (AssignmentState::Done, false),
        ] {
            // Its job declared, as on every assignment the hub saves: the
            // crew's loop closes one without as it starts.
            let mut a = Assignment::new("desk", s, "Release 1.2");
            let release = workforce_desk::assignment::Job::new("release", "acme/web", "1.2");
            let release = release.unwrap();
            a.job = Some(release.said());
            a.job_key = Some(release.as_key());
            d.store().assignment_reserve(&a, None).await.unwrap();
            assert!(holds(format!("assignment:{}", a.id)).await, "not sent yet");
            let closed = d.store().assignment_close(a.id, state, "desk", "a test");
            assert!(closed.await.unwrap().is_some());
            assert_eq!(holds(format!("assignment:{}", a.id)).await, still);
        }

        account(d, s, &["Blocked on the release key"], "", "").await;
        assert!(holds(format!("stall:{s}")).await, "it still says so");
        let mut again = d.session_accounts_of(&[s]).await.unwrap().remove(0);
        again.done.push(Done {
            text: "Set up the release checklist".into(),
            refs: vec![],
            at: chrono::Utc::now(),
            restated: true,
        });
        d.store().session_account_put(&again).await.unwrap();
        assert!(holds(format!("stall:{s}")).await, "only said again");
        assert!(holds(format!("recheck:{s}")).await, "only said again");
        account(d, s, &["Published the release"], "", "").await;
        assert!(!holds(format!("stall:{s}")).await, "it moved on");
        assert!(!holds(format!("recheck:{s}")).await, "it moved on");
        assert!(holds(format!("close-asked:{s}")).await, "it is open");

        // Of a later stall, its last new line saying nothing of it.
        let later = chrono::Utc::now();
        let stalled = async || {
            let about = format!("stall:{s}");
            crew.still_holds(Some(&about), later).await
        };
        let said_again = async |text: &str| {
            let mut again = d.session_accounts_of(&[s]).await.unwrap().remove(0);
            again.done.push(Done {
                text: text.into(),
                refs: vec![],
                at: chrono::Utc::now(),
                restated: true,
            });
            d.store().session_account_put(&again).await.unwrap();
        };
        said_again("Put the release out").await;
        assert!(stalled().await, "nothing but a line said again since");
        account(d, s, &["Tagged the release"], "", "").await;
        assert!(!stalled().await, "it did something since");
        said_again("Stuck on the release key").await;
        assert!(stalled().await, "it says it is stuck, if only again");
        account(d, s, &["Closed the milestone"], "", "").await;
        assert!(!stalled().await, "it moved on");
    })
    .await;
}

/// News of no session (a machine's) that came while the boss of one group
/// was gone is still that boss's: the DM's turn hands it back, and it is
/// told.
#[tokio::test(flavor = "multi_thread")]
async fn a_machines_news_for_a_group_s_boss_gone_for_a_moment_is_told() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart_at(dir.path(), &pool, A_SECOND).await;
        boss.writer.open.notify_one();
        boss.d
            .change_layout(|l| l.create("acme", "Acme", &[], None))
            .await
            .unwrap();
        gone(&boss).await;
        boss.crew
            .wake_about("desk", uuid::Uuid::nil(), assignment(), NEWS.into());
        let turn = dm_held(&boss).await;
        let of_acme = APART.replacen("enabled = true\n", "enabled = true\ngroup = \"acme\"\n", 1);
        super::directives::set_level(&boss.overseer, &of_acme);
        begun_with(&boss, &pool, NEWS, 1).await;
        drop(turn);
        told_with(&pool, NEWS).await;
    })
    .await;
}
