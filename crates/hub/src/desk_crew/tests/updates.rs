//! A boss's updates (overseer H7): nothing changed is no post, a result
//! goes out within the gather, decisions read as their rows, the composer
//! off or failing gives the plain update, Suggest's check-in is the one
//! post, and a restart neither loses nor repeats an update.

use super::super::actions::{Action, Target};
use super::super::updates::UpdateWriter;
use super::super::watcher::Trigger;
use super::*;
use futures::future::BoxFuture;
use std::future::Future;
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

/// A writer that says it began, and answers once let go.
#[derive(Default)]
struct Slow {
    began: tokio::sync::Notify,
    go: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl UpdateWriter for Slow {
    async fn write(&self, a: &str, b: &str, c: &str, user: &str) -> eyre::Result<String> {
        self.began.notify_one();
        self.go.notified().await;
        self.go.notify_one();
        Writer(Some("PR #622 is up.".into()))
            .write(a, b, c, user)
            .await
    }
}

/// At `level`, with an update due: what `wake` does, given a check-in that
/// carries one thing that happened, leaves one post in the DM, which
/// carries both.
async fn one_post_for_an_update_and_a_wake_up<F, Fut>(level: &str, wake: F)
where
    F: FnOnce(Arc<CrewHub>, Desk, Arc<Slow>, BoxFuture<'static, bool>) -> Fut,
    Fut: Future<Output = ()>,
{
    let level = level.to_string();
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        // Nothing else wakes it: the one wake-up is the test's.
        let (overseer, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "Here is where things are.",
            &format!(
                "[oversight]\nenabled = true\nlevel = \"{level}\"\n\
                 wake = {{ quiet_minutes = 0, waiting_minutes = 0, on_finish = false }}\n"
            ),
            &[],
        )
        .await;
        let slow = Arc::new(Slow::default());
        crew.set_update_writer(Arc::clone(&slow) as Arc<dyn UpdateWriter>);
        begun(&crew).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        account(&d, s.id, &["Opened PR #622"], "", "Merge it").await;
        let (service, o) = crew.overseer_named("desk").unwrap();
        let told = Trigger::line("the docs build finished".into());
        let woken = {
            let crew = Arc::clone(&crew);
            async move { crew.wake(service, o, vec![told]).await }
        };
        wake(Arc::clone(&crew), d.clone(), slow, Box::pin(woken)).await;
        eventually("the update told", async || {
            let state = d.store().update_state("desk", chrono::Utc::now()).await;
            let state = state.unwrap();
            (state.pending.is_none() && state.last_update_at.is_some()).then_some(())
        })
        .await;
        // The look that wrote it has had its turn since.
        crew.with_mind("desk", "the test", async {}).await;
        crew.look_at_updates().await;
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
        assert_eq!(posts, 1, "one post, not two");
        assert!(updates(&overseer).is_empty(), "no update of its own");
        let check_in = d.store().latest_check_in("desk").await.unwrap().unwrap();
        assert!(
            check_in.prompt.contains("the docs build finished")
                && check_in.prompt.contains("Your update to the person is due"),
            "{}",
            check_in.prompt
        );
    })
    .await;
}

/// A wake-up that comes while the update is being written, at `level`.
async fn a_wake_up_as_an_update_is_written(level: &str) {
    one_post_for_an_update_and_a_wake_up(level, |crew, _, slow, wake| async move {
        slow.began.notified().await;
        let woken = tokio::spawn(async move { crew.with_mind("desk", "a check-in", wake).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        slow.go.notify_one();
        assert!(woken.await.unwrap());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_watch_a_wake_up_as_an_update_is_written_carries_it_as_the_one_post() {
    a_wake_up_as_an_update_is_written("watch").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_suggest_a_wake_up_as_an_update_is_written_carries_it_as_the_one_post() {
    a_wake_up_as_an_update_is_written("suggest").await;
}

/// A wake-up that holds the boss's mind takes the update written meanwhile,
/// whose own check-in waits for that mind and then has nothing left to say.
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_up_takes_the_update_that_waits_for_the_bosss_mind() {
    one_post_for_an_update_and_a_wake_up("suggest", |crew, d, slow, wake| async move {
        slow.began.notified().await;
        crew.with_mind("desk", "a check-in", async {
            slow.go.notify_one();
            eventually("the update written", async || {
                let state = d.store().update_state("desk", chrono::Utc::now()).await;
                state.unwrap().pending
            })
            .await;
            // Its look goes on to wait for the mind.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(wake.await);
        })
        .await;
    })
    .await;
}

/// How many of the boss's check-ins that say `news` ran, or were begun.
async fn check_ins_with(pool: &workforce_postgres::PostgresPool, news: &str, ran: bool) -> i64 {
    let client = pool.get().await.unwrap();
    let sql = "SELECT count(*) FROM check_ins \
               WHERE strpos(prompt, $1) > 0 AND (reply IS NOT NULL OR NOT $2)";
    client.query_one(sql, &[&news, &ran]).await.unwrap().get(0)
}

/// A boss at Suggest that nothing else wakes, with what writes its updates
/// and a session.
struct Apart {
    overseer: Arc<AgentService>,
    crew: Arc<CrewHub>,
    d: Desk,
    llm: wiremock::MockServer,
    slow: Arc<Slow>,
    s: uuid::Uuid,
}

/// Suggest, with nothing that wakes the boss by itself.
const APART: &str = "[oversight]\nenabled = true\nlevel = \"suggest\"\n\
    wake = { quiet_minutes = 0, waiting_minutes = 0, on_finish = false }\n";

async fn told_apart(dir: &std::path::Path, pool: &workforce_postgres::PostgresPool) -> Apart {
    told_apart_at(dir, pool, FAST).await
}

/// [`told_apart`], its crew keeping `timing`.
async fn told_apart_at(
    dir: &std::path::Path,
    pool: &workforce_postgres::PostgresPool,
    timing: Timing,
) -> Apart {
    let reply = "Here is where things are.";
    let (overseer, crew, d, llm) =
        overseeing_at(dir, pool.clone(), reply, APART, &[], timing).await;
    let slow = Arc::new(Slow::default());
    crew.set_update_writer(Arc::clone(&slow) as Arc<dyn UpdateWriter>);
    begun(&crew).await;
    let s = new_session(&d, dir, "acme-web").await.id;
    Apart {
        overseer,
        crew,
        d,
        llm,
        slow,
        s,
    }
}

const NEWS: &str = "a held assignment wasn't sent";

/// `tell` tells the boss [`NEWS`] about a session as an update is being
/// written, and the person's own turn begins while that is waited for: the
/// news still reaches the boss once their turn is over, and once only.
async fn news_outlasts_the_persons_turn(tell: fn(&Arc<CrewHub>, uuid::Uuid)) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (overseer, crew, d, slow, s) =
            (&boss.overseer, &boss.crew, &boss.d, &boss.slow, boss.s);
        account(d, s, &["Opened PR #622"], "", "Merge it").await;
        slow.began.notified().await;
        tell(crew, s);
        eventually("the news waits for the update", async || {
            crew.mind_holder("desk").map(|_| ())
        })
        .await;
        let person = crew.person_turn_began("desk");
        let dm = overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let turn = hold_session(overseer, &dm.unwrap().id).await;
        slow.go.notify_one();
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
        // Past when it would have been told again: 30 of its minutes.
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

/// An assignment's news waits for the person's own turn and for the boss's
/// mind before its check-in is written.
#[tokio::test(flavor = "multi_thread")]
async fn an_assignments_news_is_written_once_the_bosss_mind_is_free() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (crew, s) = (&boss.crew, boss.s);
        let person = crew.person_turn_began("desk");
        crew.wake_about("desk", s, format!("assignment:{s}"), NEWS.into());
        tokio::time::sleep(Duration::from_millis(500)).await;
        let begun = check_ins_with(&pool, NEWS, false).await;
        assert_eq!(begun, 0, "the person's turn first");
        crew.with_mind("desk", "a plan", async {
            drop(person);
            tokio::time::sleep(Duration::from_millis(800)).await;
            let begun = check_ins_with(&pool, NEWS, false).await;
            assert_eq!(begun, 0, "the boss's mind first");
        })
        .await;
        eventually("the news told", async || {
            (check_ins_with(&pool, NEWS, true).await == 1).then_some(())
        })
        .await;
    })
    .await;
}

/// News whose turn the person stopped isn't told again: Desk never goes past
/// their Stop.
#[tokio::test(flavor = "multi_thread")]
async fn news_whose_turn_the_person_stopped_is_not_told_again() {
    use wiremock::matchers::{body_string_contains, method, path};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (overseer, crew, s) = (&boss.overseer, &boss.crew, boss.s);
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(NEWS))
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .with_priority(1)
            .mount(&boss.llm)
            .await;
        crew.wake_about("desk", s, format!("assignment:{s}"), NEWS.into());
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
        // Past when news whose turn didn't run is told again.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(check_ins_with(&pool, NEWS, false).await, 1, "told again");
    })
    .await;
}

/// The boss's DM, held by another turn: no check-in runs meanwhile.
async fn dm_held(boss: &Apart) -> (crate::live_turns::LiveTurn, crate::serve::TurnInbox) {
    let dm = boss.overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
    hold_session(&boss.overseer, &dm.unwrap().id).await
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

/// Newer news about the same takes the place of news that waits to be told
/// again: the boss never hears the older one, least of all last.
#[tokio::test(flavor = "multi_thread")]
async fn newer_news_takes_the_place_of_older_that_waits() {
    const LOST: &str = "may never have received your message";
    const ARRIVED: &str = "received your message after all";
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let about = format!("unreceived:{}", uuid::Uuid::new_v4());
        let turn = dm_held(&boss).await;
        boss.crew
            .wake_about("desk", boss.s, about.clone(), LOST.into());
        begun_with(&boss, &pool, LOST, 1).await;
        boss.crew.wake_about("desk", boss.s, about, ARRIVED.into());
        begun_with(&boss, &pool, ARRIVED, 1).await;
        drop(turn);
        told_with(&pool, ARRIVED).await;
        tokio::time::sleep(PAST_THE_NEXT).await;
        assert_eq!(check_ins_with(&pool, LOST, true).await, 0, "the older told");
        assert_eq!(check_ins_with(&pool, ARRIVED, true).await, 1, "told once");
    })
    .await;
}

/// News that no longer holds isn't told again: a promise closed while it
/// waited isn't said to be due.
#[tokio::test(flavor = "multi_thread")]
async fn news_that_no_longer_holds_is_not_told_again() {
    use workforce_desk::open_item::ClosedBy;
    use workforce_desk::open_item_store::Opened;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        // An update that says the promise is waited for a second at most.
        boss.crew.set_mind_wait_max(Duration::from_secs(10));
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
        // The next time is 30 of its minutes away: long after the close.
        begun_with(&boss, &pool, NEWS, 2).await;
        let closed = store.item_close(promise.id, ClosedBy::Boss, "brought in the DM");
        assert!(closed.await.unwrap().is_some());
        drop(turn);
        tokio::time::sleep(PAST_THE_NEXT + Duration::from_secs(2)).await;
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
        // An update that says the promise is waited for a second at most.
        boss.crew.set_mind_wait_max(Duration::from_secs(10));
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
        // Well past when it would have been told, even after an update.
        tokio::time::sleep(PAST_THE_NEXT + Duration::from_secs(2)).await;
        assert_eq!(check_ins_with(&pool, NEWS, false).await, 0, "told as due");
    })
    .await;
}

/// The limit on telling news again is the boss's, not each item's: two that
/// didn't reach it are told again in one check-in.
#[tokio::test(flavor = "multi_thread")]
async fn all_that_did_not_reach_a_boss_is_told_again_at_once() {
    const FIRST: &str = "the first assignment wasn't sent";
    const SECOND: &str = "the second assignment wasn't sent";
    const AGAIN: &str = "(again, as the last check-in didn't run)";
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let turn = dm_held(&boss).await;
        for line in [FIRST, SECOND] {
            let about = format!("assignment:{}", uuid::Uuid::new_v4());
            boss.crew.wake_about("desk", boss.s, about, line.into());
        }
        begun_with(&boss, &pool, AGAIN, 1).await;
        // Past the first time either is told again, before the next.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(check_ins_with(&pool, AGAIN, false).await, 1, "one for both");
        drop(turn);
        told_with(&pool, FIRST).await;
        told_with(&pool, SECOND).await;
    })
    .await;
}

/// A turn that began and failed may have acted: news is told in three of
/// those at most.
#[tokio::test(flavor = "multi_thread")]
async fn news_whose_turns_fail_is_let_go_after_the_third() {
    use wiremock::matchers::{body_string_contains, method, path};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(NEWS))
            .respond_with(
                wiremock::ResponseTemplate::new(400)
                    .set_body_json(json!({"error": {"message": "the request failed"}})),
            )
            .with_priority(1)
            .mount(&boss.llm)
            .await;
        let about = format!("assignment:{}", uuid::Uuid::new_v4());
        boss.crew.wake_about("desk", boss.s, about, NEWS.into());
        begun_with(&boss, &pool, NEWS, 3).await;
        tokio::time::sleep(PAST_THE_NEXT + Duration::from_secs(1)).await;
        assert_eq!(
            check_ins_with(&pool, NEWS, false).await,
            3,
            "told in a fourth"
        );
    })
    .await;
}

/// A check-in that never ran counts for nothing: news the DM was too busy
/// for four times still reaches the boss.
#[tokio::test(flavor = "multi_thread")]
async fn news_a_busy_dm_kept_back_time_and_again_is_still_told() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let turn = dm_held(&boss).await;
        let about = format!("assignment:{}", uuid::Uuid::new_v4());
        boss.crew.wake_about("desk", boss.s, about, NEWS.into());
        begun_with(&boss, &pool, NEWS, 4).await;
        drop(turn);
        told_with(&pool, NEWS).await;
    })
    .await;
}

/// A boss gone for a moment (its config reloading) is told its news once it
/// oversees again.
#[tokio::test(flavor = "multi_thread")]
async fn news_waits_for_a_boss_gone_for_a_moment() {
    use super::directives::set_level;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        // It is let go of after the fifth of these.
        let timing = Timing {
            minute: Duration::from_secs(1),
            ..FAST
        };
        let boss = told_apart_at(dir.path(), &pool, timing).await;
        set_level(&boss.overseer, "[oversight]\nenabled = false\n");
        eventually("the boss gone", async || {
            boss.crew.overseer_named("desk").is_none().then_some(())
        })
        .await;
        let about = format!("assignment:{}", uuid::Uuid::new_v4());
        boss.crew.wake_about("desk", boss.s, about, NEWS.into());
        tokio::time::sleep(Duration::from_millis(300)).await;
        set_level(&boss.overseer, APART);
        told_with(&pool, NEWS).await;
    })
    .await;
}

/// Closes on one machine that couldn't be read are each told: news of some
/// sessions there never takes the place of news of others.
#[tokio::test(flavor = "multi_thread")]
async fn news_of_closes_on_one_machine_is_kept_by_its_sessions() {
    use super::super::close_asked::closes_about;
    const FIRST: &str = "whether the first closed couldn't be read";
    const SECOND: &str = "whether the second closed couldn't be read";
    let [a, b] = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()].map(|id| id.to_string());
    assert_eq!(
        closes_about("studio", &[a.clone(), b.clone()]),
        closes_about("studio", &[b.clone(), a.clone(), b.clone()]),
        "the same sessions, in any order"
    );
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let person = boss.crew.person_turn_began("desk");
        let both = [a, b];
        for (ids, line) in [(&both[..1], FIRST), (&both[..], SECOND)] {
            let about = closes_about("studio", ids);
            let holds = boss.crew.still_holds(Some(&about), chrono::Utc::now());
            assert!(holds.await, "{about}");
            boss.crew.wake_on(
                "desk",
                uuid::Uuid::nil(),
                line.into(),
                about,
                "a close the person asked for",
            );
        }
        drop(person);
        told_with(&pool, FIRST).await;
        told_with(&pool, SECOND).await;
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
            let a = Assignment::new("desk", s, "Release 1.2");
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

/// A Stop that lands while a turn is still being set up is the person's
/// Stop, whatever the setup then failed with.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stopped_before_it_ran_was_stopped() {
    use super::super::deliver::{ended_early, stopped};
    use crate::hub_core::live_turns::Control;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (turn, _inbox) = dm_held(&boss).await;
        assert!(!stopped(&ended_early(&turn, eyre::eyre!("no login"))));
        let dm = boss.overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let (overseer, dm) = (Arc::clone(&boss.overseer), dm.unwrap().id);
        let stop =
            tokio::spawn(async move { overseer.live_turns.apply(&dm, Control::Cancel).await });
        eventually("the Stop landed", async || {
            turn.is_cancelled().then_some(())
        })
        .await;
        assert!(stopped(&ended_early(&turn, eyre::eyre!("no login"))));
        drop(turn);
        stop.await.unwrap();
    })
    .await;
}

/// A wake-up waits only so long for an update that is still being written:
/// it goes out without it, and the update is told once it is written.
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_up_goes_on_without_an_update_whose_writer_is_stuck() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let boss = told_apart(dir.path(), &pool).await;
        let (crew, d, slow, s) = (&boss.crew, &boss.d, &boss.slow, boss.s);
        // A tenth of it is what an update is waited for.
        crew.set_mind_wait_max(Duration::from_secs(10));
        account(d, s, &["Opened PR #622"], "", "Merge it").await;
        slow.began.notified().await;
        crew.wake_about("desk", s, format!("assignment:{s}"), NEWS.into());
        eventually("the news told", async || {
            (check_ins_with(&pool, NEWS, true).await == 1).then_some(())
        })
        .await;
        let due = "Your update to the person is due";
        assert_eq!(check_ins_with(&pool, due, false).await, 0, "without it");
        let state = d.store().update_state("desk", chrono::Utc::now()).await;
        assert_eq!(state.unwrap().last_update_at, None, "the update waits");
        slow.go.notify_one();
        eventually("the update told", async || {
            let state = d.store().update_state("desk", chrono::Utc::now()).await;
            let state = state.unwrap();
            (state.pending.is_none() && state.last_update_at.is_some()).then_some(())
        })
        .await;
        assert_eq!(check_ins_with(&pool, due, true).await, 1, "told once");
        assert_eq!(check_ins_with(&pool, NEWS, true).await, 1);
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
