//! A boss that runs as one conversation acts with its twenty tools
//! (DW-868 §5): what it may do is said in each result, by its level and
//! the person's switches, nothing it sends is dropped unseen, and the
//! person's newer word holds what it would do on an old picture.

use std::future::Future;
use std::sync::Mutex;

use chrono::Utc;
use uuid::Uuid;

use workforce_desk::crew::{Suggestion, Turn};
use workforce_desk::decision::DecisionKind;
use workforce_desk::line::Delivery;
use workforce_postgres::PostgresPool;

use workforce_common::channels::desk::DeliveryKind;
use workforce_common::session::SessionMessage;

use super::*;
use crate::boss::store::postgres::PostgresBossStore;
use crate::boss::store::{NewNotice, NoticeKind};
use crate::boss::{BossKey, BossStore};
use crate::desk_crew::actions::Action;
use crate::desk_crew::conversing::cards::card_row;

/// A Desk pool and a boss store beside it, on one test database.
pub(super) async fn with_stores<F, Fut>(test: F)
where
    F: FnOnce(PostgresPool, Arc<dyn BossStore>) -> Fut,
    Fut: Future<Output = ()>,
{
    let config = Mutex::new(None);
    let config = &config;
    with_test_pool(
        |c| {
            *config.lock().unwrap() = Some(c.clone());
            workforce_desk::store::build_pool(c)
        },
        |pool| async move {
            let c = config.lock().unwrap().take().unwrap();
            let boss: Arc<dyn BossStore> = Arc::new(PostgresBossStore::new(&c).await.unwrap());
            test(pool, boss).await
        },
    )
    .await;
}

pub(super) fn conversing(level: &str, act: &str) -> String {
    format!(
        "[oversight]\nenabled = true\nlevel = \"{level}\"\nruntime = \"conversation\"\nact = {{ {act} }}\n"
    )
}

/// The boss's conversation, and a turn of it running.
pub(super) struct Boss {
    pub(super) overseer: Arc<AgentService>,
    pub(super) crew: Arc<CrewHub>,
    pub(super) d: Desk,
    pub(super) store: Arc<dyn BossStore>,
    pub(super) conversation: Uuid,
}

impl Boss {
    pub(super) async fn new(
        dir: &Path,
        pool: PostgresPool,
        store: Arc<dyn BossStore>,
        oversight: &str,
    ) -> Self {
        Self::in_scope(dir, pool, store, oversight, BossKey::MAIN).await
    }

    /// [`Boss::new`], its conversation the one over `scope`.
    pub(super) async fn in_scope(
        dir: &Path,
        pool: PostgresPool,
        store: Arc<dyn BossStore>,
        oversight: &str,
        scope: &str,
    ) -> Self {
        let d = desk(pool, dir).await;
        Self::over(dir, d, store, oversight, scope).await
    }

    /// [`Boss::new`], its crew's loops stopped: no pass starts a ticket or
    /// finishes a plan, and no round gives notices or takes back those given,
    /// so a test does so itself.
    pub(super) async fn stopped(
        dir: &Path,
        pool: PostgresPool,
        store: Arc<dyn BossStore>,
        oversight: &str,
    ) -> Self {
        let stop = CancellationToken::new();
        stop.cancel();
        let d = desk(pool, dir).await;
        Self::running(dir, d, store, oversight, BossKey::MAIN, stop).await
    }

    /// [`Boss::in_scope`], over the desk `d`.
    pub(super) async fn over(
        dir: &Path,
        d: Desk,
        store: Arc<dyn BossStore>,
        oversight: &str,
        scope: &str,
    ) -> Self {
        Self::running(dir, d, store, oversight, scope, CancellationToken::new()).await
    }

    /// [`Boss::over`], its crew's loops running until `stop`.
    async fn running(
        dir: &Path,
        d: Desk,
        store: Arc<dyn BossStore>,
        oversight: &str,
        scope: &str,
        stop: CancellationToken,
    ) -> Self {
        let (overseer, crew, d, _llm) =
            overseeing_conversing_on(dir, d, oversight, Arc::clone(&store), stop).await;
        let key = BossKey {
            scope: scope.into(),
            ..BossKey::main("desk", PERSON)
        };
        let c = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        store.begin_turn(c.id).await.unwrap();
        Self {
            overseer,
            crew,
            d,
            store,
            conversation: c.id,
        }
    }

    /// `tool` called with `input` in the conversation's running turn.
    pub(super) async fn call(&self, tool: &str, input: Value) -> Result<Value, String> {
        let t = self
            .overseer
            .tools
            .get(tool)
            .unwrap_or_else(|| panic!("{tool} isn't registered"));
        let r = workforce_agent::runner::CURRENT_SESSION_ID
            .scope(self.conversation.to_string(), t.execute(input))
            .await
            .unwrap();
        match r.success {
            true => Ok(r.output),
            false => Err(r.error.unwrap_or_default()),
        }
    }

    async fn send(&self, to: Uuid, message: &str) -> Result<Value, String> {
        self.call(
            "crew.send",
            json!({ "session_id": to, "message": message, "reason": "The ticket says so." }),
        )
        .await
    }

    /// What the boss's line to `s` carries, oldest first.
    async fn told(&self, s: Uuid) -> Vec<(String, Delivery)> {
        self.d
            .line_thread(s, None, None)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.from.kind == PartyKind::Manager && m.delivery != Delivery::Noted)
            .map(|m| (m.text, m.delivery))
            .collect()
    }

    pub(super) async fn notices(&self) -> Vec<NewNotice> {
        self.pending_in(self.conversation).await
    }

    /// [`Self::notices`], and those pending for its Watch: what of Watch's
    /// lane the family heard, wherever it waits. One handed to Watch between
    /// the two reads is in both, by the one `seq` it keeps: it counts once.
    /// Main is read before its Watch is looked for, so one handed to a Watch
    /// made meanwhile isn't missed.
    pub(super) async fn heard(&self) -> Vec<NewNotice> {
        let mut heard = self.store.pending(self.conversation, 100).await.unwrap();
        let watch = crate::boss::channels::watching(self.store.as_ref(), self.conversation)
            .await
            .unwrap();
        if let Some(watch) = watch {
            let handed = self.store.pending(watch.id, 100).await.unwrap();
            heard.retain(|n| handed.iter().all(|h| h.seq != n.seq));
            heard.extend(handed);
        }
        heard.into_iter().map(|n| n.notice).collect()
    }

    pub(super) async fn pending_in(&self, conversation: Uuid) -> Vec<NewNotice> {
        self.store
            .pending(conversation, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.notice)
            .collect()
    }

    /// The rows of the person's DM whose buttons carry the card `card`.
    pub(super) async fn rows_carrying(&self, card: &str) -> Vec<SessionMessage> {
        let sessions = &self.overseer.sessions;
        let rows = sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .and_then(|head| sessions.get(&head.id).unwrap())
            .map(|s| s.messages)
            .unwrap_or_default();
        let ids: Vec<String> = rows.iter().map(|m| m.id.clone()).collect();
        let extras = self.d.store().extras(&ids).await.unwrap();
        rows.into_iter()
            .filter(|m| {
                let marked = m.desk.as_ref().and_then(|d| d.card.as_ref());
                marked.is_some_and(|c| c.id == card)
                    || extras
                        .get(&m.id)
                        .is_some_and(|e| e.suggestions.iter().any(|s| s.id == card))
            })
            .collect()
    }

    /// The person's DM with the boss, as Desk opens it: whose Desk it is.
    pub(super) fn open_dm(&self) {
        self.overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, self.overseer.agent_id.as_str())
            .unwrap();
    }

    pub(super) async fn decisions(&self) -> Vec<workforce_desk::decision::BossDecision> {
        self.d
            .store()
            .decisions_since("desk", Utc::now() - chrono::Duration::hours(1), 50)
            .await
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_boss_has_its_twenty_tools_and_none_of_the_classic_ones() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        for name in crate::boss::tools::NAMES {
            assert!(b.overseer.tools.get(name).is_some(), "{name}");
        }
        for gone in [
            "crew.nudge",
            "crew.overview",
            "crew.approve",
            "crew.plan_update",
            "crew.board",
        ] {
            assert!(b.overseer.tools.get(gone).is_none(), "{gone}");
        }
    })
    .await;
}

/// What a tool says to use is there to use: told of one it doesn't have, a
/// boss can't do what it is told to (VEL-135).
#[tokio::test(flavor = "multi_thread")]
async fn no_text_of_a_conversation_bosss_tools_names_one_it_doesnt_have() {
    use crate::boss::tools::tests::{unknown_options, unknown_tools};
    use crate::boss::tools::NAMES;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let input = |name| b.overseer.tools.get(name).unwrap().input_schema();
        let tools = NAMES.map(|name| (name, input(name)));
        let wrong: Vec<(&str, Vec<String>)> = tools
            .iter()
            .map(|(name, input)| {
                let t = b.overseer.tools.get(name).unwrap();
                let text = format!("{} {input}", t.description());
                let mut unknown = unknown_tools(&text, &NAMES);
                unknown.extend(unknown_options(&text, &tools));
                (*name, unknown)
            })
            .filter(|(_, unknown)| !unknown.is_empty())
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_watch_it_only_looks_and_is_told_so() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(
            dir.path(),
            pool,
            store,
            &conversing("watch", "nudge = true"),
        )
        .await;
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        let refused = b.send(s.id, "Run the tests.").await.unwrap_err();
        assert!(refused.starts_with("At Watch I only look"), "{refused}");
        assert!(b.told(s.id).await.is_empty());
        let read = b.call("crew.sessions", json!({})).await.unwrap();
        assert!(read.to_string().contains("acme-web"), "{read}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_suggest_a_send_is_a_card_whose_answer_comes_back_as_a_notice() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(
            dir.path(),
            pool,
            store,
            &conversing("suggest", "nudge = true"),
        )
        .await;
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        let carded = b.send(s.id, "Run the tests.").await.unwrap();
        assert!(
            carded["said"]
                .as_str()
                .unwrap()
                .starts_with("Suggested to the person (card "),
            "{carded}"
        );
        assert!(b.told(s.id).await.is_empty(), "nothing done yet");
        let mut card =
            b.d.store()
                .suggestions(10)
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.id == carded["card"].as_str().unwrap())
                .unwrap();
        card.state = workforce_desk::crew::SuggestionState::Dismissed;
        b.crew.card_answered(&card).await;
        b.crew.card_answered(&card).await;
        let told: Vec<NewNotice> = b
            .notices()
            .await
            .into_iter()
            .filter(|n| n.kind == NoticeKind::PersonElsewhere)
            .collect();
        assert_eq!(told.len(), 1, "once: {told:?}");
        assert!(
            told[0].text.contains("dismissed your card") && told[0].text.contains("OWN_DATA"),
            "fenced as its own card's words: {}",
            told[0].text
        );
        assert_eq!(told[0].about, Some(format!("session:{}", s.id)));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_act_each_switch_runs_what_it_allows_and_cards_the_rest_by_name() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let off = Boss::new(
            dir.path(),
            pool.clone(),
            Arc::clone(&store),
            &conversing("act", "nudge = false"),
        )
        .await;
        let s = new_session(&off.d, dir.path(), "acme-web").await;
        let carded = off.send(s.id, "Run the tests.").await.unwrap();
        let said = carded["said"].as_str().unwrap();
        assert!(
            said.contains(workforce_common::oversight::switch::NUDGE),
            "{said}"
        );
        assert!(off.told(s.id).await.is_empty());
    })
    .await;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let on = Boss::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let s = new_session(&on.d, dir.path(), "acme-web").await;
        let sent = on.send(s.id, "Run the tests.").await.unwrap();
        assert!(sent["said"].is_string(), "{sent}");
        assert_eq!(on.told(s.id).await.len(), 1);
    })
    .await;
}

/// DW-956: what a boss sends a session names the conversation it was sent
/// from, so the session and the person can tell main, the one they read,
/// from a channel or a thread beside it.
#[tokio::test(flavor = "multi_thread")]
async fn what_it_sends_names_the_conversation_it_was_sent_from() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let now = Utc::now();
        let release = b
            .store
            .add_item(&crate::boss::store::WorkItem {
                title: "Release 4.2".into(),
                ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
            })
            .await
            .unwrap();
        let channel = b
            .store
            .ensure_child(Uuid::new_v4(), &main, Some(release.id), "row-release")
            .await
            .unwrap();
        let thread = b
            .store
            .ensure_child(Uuid::new_v4(), &main, None, "row-thread")
            .await
            .unwrap();
        for (from, words, turn) in [
            (main.id, "Run the tests.", Turn::Main),
            (
                channel.id,
                "Tag the release.",
                Turn::Channel {
                    title: "Release 4.2".into(),
                },
            ),
            (thread.id, "Rebase on main.", Turn::Thread),
        ] {
            let s = new_session(&b.d, dir.path(), "acme-web").await;
            if from != main.id {
                b.store
                    .charge(&s.id.to_string(), from, main.id)
                    .await
                    .unwrap();
            }
            b.store.begin_turn(from).await.unwrap();
            let t = b.overseer.tools.get("crew.send").unwrap();
            let sent = workforce_agent::runner::CURRENT_SESSION_ID
                .scope(
                    from.to_string(),
                    t.execute(json!({ "session_id": s.id, "message": words, "reason": "Its work says so." })),
                )
                .await
                .unwrap();
            assert!(sent.success, "{sent:?}");
            let row = b
                .d
                .line_thread(s.id, None, None)
                .await
                .unwrap()
                .into_iter()
                .find(|m| m.text == words)
                .unwrap();
            assert_eq!(row.from.turn, Some(turn.clone()), "{row:?}");
            let read = workforce_desk::line::render(&row, None);
            assert!(read.contains(&turn.said()), "{read}");
        }
    })
    .await;
}

/// DW-1308: the person's request a turn sends a session work for waits on
/// that work from the moment the send is done, so no reply of a turn
/// closes it while the work runs, however the session's end comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_waits_on_the_work_sent_for_it_from_the_moment_it_is_sent() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        let seq = b
            .store
            .record(&NewNotice {
                conversation: main.id,
                kind: NoticeKind::Person,
                source: "desk".into(),
                about: None,
                dedupe: "dm:m1".into(),
                text: "Rerun the tests.".into(),
                at: Utc::now(),
                digest: None,
            })
            .await
            .unwrap()
            .unwrap();
        let given: Vec<_> = b
            .store
            .pending(main.id, 40)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| n.seq == seq)
            .collect();
        crate::boss::work::asks::track(b.store.as_ref(), &main, &given)
            .await
            .unwrap();
        let begun = b.store.begin_turn(main.id).await.unwrap();
        let turn = crate::boss::newer_word::turn_id(main.id, begun);
        b.store.give(main.id, &[seq], &turn).await.unwrap();
        let t = b.overseer.tools.get("crew.send").unwrap();
        let sent = workforce_agent::runner::CURRENT_SESSION_ID
            .scope(
                main.id.to_string(),
                t.execute(json!({ "session_id": s.id, "message": "Rerun the tests.", "reason": "They asked." })),
            )
            .await
            .unwrap();
        assert!(sent.success, "{sent:?}");
        let ask = b
            .store
            .item(crate::boss::work::asks::ask_id(main.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        let sessions: Vec<&str> = ask.work.iter().map(|w| w.session.as_str()).collect();
        assert!(
            crate::boss::work::waits::work_waited(&ask)
                && sessions == [s.id.to_string()]
                && !crate::boss::work::asks::closed_by_reply(&main, &ask),
            "{ask:?}"
        );
    })
    .await;
}

/// DW-1308: a turn given two requests sets a session going for both, and
/// holds the person off with a word about the first by its handle. That
/// work is the first's alone; the second, given no words, is let go of it
/// to come back to be answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_word_about_one_of_two_requests_by_its_handle_ties_their_work_to_it() {
    use crate::boss::closing::BossTurn;
    use crate::boss::work::{asks, waits};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        b.open_dm();
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        let mut seqs = Vec::new();
        for (dedupe, text) in [("dm:m1", "Rerun the tests."), ("dm:m2", "And the docs build.")] {
            let seq = b
                .store
                .record(&NewNotice {
                    conversation: main.id,
                    kind: NoticeKind::Person,
                    source: "desk".into(),
                    about: None,
                    dedupe: dedupe.into(),
                    text: text.into(),
                    at: Utc::now(),
                    digest: None,
                })
                .await
                .unwrap()
                .unwrap();
            seqs.push(seq);
        }
        let given: Vec<_> = b
            .store
            .pending(main.id, 40)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| seqs.contains(&n.seq))
            .collect();
        asks::track(b.store.as_ref(), &main, &given).await.unwrap();
        let begun = b.store.begin_turn(main.id).await.unwrap();
        let id = crate::boss::newer_word::turn_id(main.id, begun);
        b.store.give(main.id, &seqs, &id).await.unwrap();
        let turn = BossTurn::new(id, &given);
        let [first, second] = ["dm:m1", "dm:m2"].map(|d| asks::ask_id(main.id, d));
        let call = |tool: &str, input: serde_json::Value| {
            let tool = b.overseer.tools.get(tool).unwrap();
            let calling = workforce_agent::runner::CURRENT_SESSION_ID
                .scope(main.id.to_string(), async move { tool.execute(input).await });
            crate::boss::hands::within_boss_turn(Some(Arc::clone(&turn)), calling)
        };
        let sent = call(
            "crew.send",
            json!({ "session_id": s.id, "message": "Rerun the tests and the docs build.", "reason": "They asked." }),
        )
        .await
        .unwrap();
        assert!(sent.success, "{sent:?}");
        let held = call(
            "crew.tell_person",
            json!({
                "text": "On it: checking the test run now.",
                "kind": "problem",
                "about": crate::boss::work::handle(first),
            }),
        )
        .await
        .unwrap();
        assert!(held.success, "{held:?}");
        waits::turn_left(b.store.as_ref(), &turn, true).await.unwrap();
        let first = b.store.item(first).await.unwrap().unwrap();
        let second = b.store.item(second).await.unwrap().unwrap();
        assert!(
            waits::work_waited(&first)
                && first.work.len() == 1
                && first.work.iter().all(|w| w.tied),
            "the work is the one named's: {first:?}"
        );
        assert!(
            !waits::work_waited(&second) && second.carry_at.is_some(),
            "given no words, let go of it: {second:?}"
        );
    })
    .await;
}

/// DW-1308: a held job its boss lets go goes to its new holder, so the
/// person's request the turn letting it go was given waits on that work.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_job_let_go_sets_its_new_holder_to_work_for_the_request() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        b.open_dm();
        assert!(b.d.picture_load().await, "the picture is read back");
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let in_folder = |name| super::assignments::session_in(&b.d, dir.path(), "harbor", name);
        let (old, new) = (
            in_folder("harbor-release-3").await,
            in_folder("harbor-auth-reset").await,
        );
        let held = super::assignments::moved_and_held(&b.crew, &b.d, old.id, new.id).await;
        let seq = b
            .store
            .record(&NewNotice {
                conversation: main.id,
                kind: NoticeKind::Person,
                source: "desk".into(),
                about: None,
                dedupe: "dm:m1".into(),
                text: "Ship release 4.".into(),
                at: Utc::now(),
                digest: None,
            })
            .await
            .unwrap()
            .unwrap();
        let given: Vec<_> = b
            .store
            .pending(main.id, 40)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| n.seq == seq)
            .collect();
        crate::boss::work::asks::track(b.store.as_ref(), &main, &given)
            .await
            .unwrap();
        let begun = b.store.begin_turn(main.id).await.unwrap();
        let turn = crate::boss::newer_word::turn_id(main.id, begun);
        b.store.give(main.id, &[seq], &turn).await.unwrap();
        let release = json!({
            "action": "close",
            "id": workforce_desk::assignment::short(held.id),
            "state": "release",
            "note": "Its old holder never started it.",
        });
        let let_go = workforce_agent::runner::CURRENT_USER_ID
            .scope(PERSON.to_string(), b.call("crew.assignments", release))
            .await
            .unwrap();
        assert!(let_go.to_string().contains("let a:"), "{let_go}");
        let ask = b
            .store
            .item(crate::boss::work::asks::ask_id(main.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        let sessions: Vec<&str> = ask.work.iter().map(|w| w.session.as_str()).collect();
        assert!(
            crate::boss::work::waits::work_waited(&ask) && sessions == [new.id.to_string()],
            "{ask:?}"
        );
    })
    .await;
}

/// §15.5: nothing silently drops a send. The same words twice are sent
/// twice, each said where it stands; one to a session that isn't there
/// is refused in words.
#[tokio::test(flavor = "multi_thread")]
async fn no_repeat_or_picture_check_drops_a_send_and_a_refused_one_is_said() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        b.crew.picture_turn_began("dm");
        b.crew.picture_person_told("desk", "Hold on the migration.");
        for _ in 0..2 {
            let sent = b
                .send(s.id, "Rebase on main, then run the tests.")
                .await
                .unwrap();
            let said = sent["said"].as_str().unwrap();
            assert!(
                said.starts_with("Sent to")
                    || said.starts_with("Queued")
                    || said.starts_with("Held"),
                "{said}"
            );
            assert_eq!(
                sent["delivery"].as_str(),
                Some(b.told(s.id).await.last().unwrap().1.as_str())
            );
        }
        assert_eq!(b.told(s.id).await.len(), 2);
        let gone = b.send(Uuid::new_v4(), "Are you there?").await.unwrap_err();
        assert!(!gone.is_empty());
    })
    .await;
}

/// §15.5: a send to a session that has gone is refused in words, and
/// recorded as the boss's decision.
#[tokio::test(flavor = "multi_thread")]
async fn a_send_to_a_session_gone_is_refused_in_words_and_recorded() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        b.d.remove(s.id, workforce_desk::Removal::default())
            .await
            .unwrap();
        let refused = b.send(s.id, "Are you there?").await.unwrap_err();
        assert!(!refused.is_empty());
        let d = b
            .decisions()
            .await
            .into_iter()
            .find(|d| d.kind == DecisionKind::Refused)
            .expect("its decision");
        assert_eq!(d.session, None, "a session it can't see isn't named");
        assert_eq!(d.why, refused);
        assert_eq!(
            d.what, "didn't do: send a session a message",
            "said in words, never by the call's name"
        );
    })
    .await;
}

/// §5.3: at Act a session it runs is its own to stop, which the classic
/// gate leaves to the person below Act fully; one it doesn't run is the
/// person's card.
#[tokio::test(flavor = "multi_thread")]
async fn at_act_it_stops_a_session_it_runs_and_cards_one_it_doesnt() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let mine = new_session(&b.d, dir.path(), "acme-web").await;
        let theirs = new_session(&b.d, dir.path(), "acme-api").await;
        b.d.take_on(
            mine.id,
            &workforce_desk::crew::Party::manager("desk", "Desk"),
            workforce_desk::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        let stop =
            |s: Uuid| json!({ "action": "stop", "session_id": s, "reason": "Its ticket is done." });
        match b.call("crew.control", stop(mine.id)).await {
            Ok(done) => assert!(done.get("suggested").is_none(), "{done}"),
            Err(why) => assert!(
                why.contains("not running"),
                "only Desk's own stop refuses it: {why}"
            ),
        }
        let carded = b.call("crew.control", stop(theirs.id)).await.unwrap();
        assert!(
            carded["said"].as_str().unwrap().starts_with("Suggested"),
            "{carded}"
        );
        assert_eq!(
            b.decisions()
                .await
                .iter()
                .filter(|d| d.session == Some(theirs.id))
                .count(),
            1,
            "its card is drafted as a decision"
        );
    })
    .await;
}

/// A card is a row of its own in the person's DM, its buttons with it:
/// what needs them, never a notice, kept under the card's own id, and on
/// no other row once the turn's answer is kept or streamed.
#[tokio::test(flavor = "multi_thread")]
async fn closing_a_session_it_didnt_start_is_one_card_row_in_the_dm_and_on_no_other() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let theirs = new_session(&b.d, dir.path(), "acme-api").await;
        let carded = b
            .call(
                "crew.control",
                json!({ "action": "close", "session_id": theirs.id, "reason": "Its ticket is done." }),
            )
            .await
            .unwrap();
        let card = carded["card"].as_str().unwrap();
        let [row]: [SessionMessage; 1] = b.rows_carrying(card).await.try_into().unwrap();
        assert_eq!(row.id, card_row(b.conversation, card).to_string());
        let mark = row.desk.unwrap();
        assert_eq!(mark.delivery, Some(DeliveryKind::Question));
        assert!(!mark.noticed && !mark.told, "never a notice: {mark:?}");

        let answer = "I've suggested closing acme-api.";
        let dm = b
            .crew
            .deliver_with_extras(
                &b.overseer,
                PERSON,
                crate::desk_surface::Delivery::told(answer, None),
                &Default::default(),
            )
            .await
            .unwrap();
        b.crew
            .keep_extras(b.overseer.agent_id.as_str(), &dm.session_id, answer)
            .await;
        assert_eq!(b.rows_carrying(card).await.len(), 1, "on no other row");
        assert!(
            crate::desk_crew::mentions_for(&b.overseer, &dm.session_id).is_none(),
            "nor on the live answer"
        );
    })
    .await;
}

/// A check on a machine its level leaves to the person is a card in a row
/// of its own, its answer coming back to the conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_on_a_machine_left_to_the_person_is_one_card_row_in_the_dm() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let oversight = format!(
            "{}[oversight.work]\nstyle = \"direct\"\n",
            conversing("act", "hand_out_work = false")
        );
        let b = Boss::new(dir.path(), pool, store, &oversight).await;
        let carded = b
            .call(
                "crew.machines",
                json!({ "action": "run", "machine": "devbox", "command": "git status",
                        "reason": "Is its tree clean?" }),
            )
            .await
            .unwrap();
        let card = carded["card"].as_str().unwrap();
        let [row]: [SessionMessage; 1] = b.rows_carrying(card).await.try_into().unwrap();
        assert_eq!(
            row.desk.and_then(|d| d.delivery),
            Some(DeliveryKind::Question)
        );
        let kept = b.d.store().suggestion(card).await.unwrap().unwrap();
        assert_eq!(
            kept.action[crate::boss::tools::CONVERSATION],
            json!(b.conversation),
            "its answer comes back to the conversation"
        );
    })
    .await;
}

/// A card for the person to have `session` run its tests, as `crew` makes
/// it in the name of the boss `boss`.
async fn tests_card(crew: &CrewHub, boss: &AgentService, session: Uuid) -> Suggestion {
    let input = json!({ "session_id": session.to_string(), "message": "Run the tests.", "reason": "The ticket says so." });
    let action = Action::parse("crew.nudge", &input).unwrap();
    crew.suggest(
        "crew.nudge",
        &input,
        &action,
        &crew.by_boss(boss, "The ticket says so."),
    )
    .await
    .unwrap()
}

/// A card Desk's own looks make in its name is a row of its own in the
/// DM, as the boss's own are, made in its conversation: "Do it" does it,
/// and the person's answer is told there.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_desks_looks_make_for_it_is_its_own_row_and_its_answer_comes_back() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(
            dir.path(),
            pool,
            store,
            &conversing("suggest", "nudge = true"),
        )
        .await;
        b.open_dm();
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        let mut card = tests_card(&b.crew, &b.overseer, s.id).await;
        assert_eq!(
            card.action[crate::boss::tools::CONVERSATION],
            json!(b.conversation)
        );
        let [row]: [SessionMessage; 1] = b.rows_carrying(&card.id).await.try_into().unwrap();
        assert_eq!(row.id, card_row(b.conversation, &card.id).to_string());
        assert_eq!(
            row.desk.and_then(|d| d.delivery),
            Some(DeliveryKind::Question)
        );

        b.crew.accept(&card).await.unwrap();
        let line = b.d.line_thread(s.id, None, None).await.unwrap();
        let told = line.iter().find(|m| m.text.contains("Run the tests."));
        let told = told.expect("done as the person's own");
        let kept = b.d.store().line_message(told.id).await.unwrap().unwrap();
        assert_eq!(kept.words, Some(workforce_desk::given::Giver::Agent));
        card.state = SuggestionState::Done;
        b.crew.card_answered(&card).await;
        let [told]: [NewNotice; 1] = b
            .notices()
            .await
            .into_iter()
            .filter(|n| n.kind == NoticeKind::PersonElsewhere)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert!(told.text.contains("accepted your card"), "{}", told.text);
    })
    .await;
}

/// A card whose post a failure or a restart cut short is posted by the
/// next look a minute on, once; one just made is left to its own post.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_left_out_of_the_dm_is_posted_once_by_the_next_look() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("suggest", "nudge = true")).await;
        let card = |id: &str, ago: i64| Suggestion {
            id: id.into(),
            at: Utc::now() - chrono::Duration::minutes(ago),
            text: "Close acme-web".into(),
            action: json!({ "tool": "crew.close", "input": {}, crate::boss::tools::CONVERSATION: b.conversation }),
            state: SuggestionState::Open,
            subject: None,
            agent_id: b.overseer.agent_id.as_str().into(),
        };
        b.open_dm();
        let (left, fresh) = (card("left-out", 2), card("just-made", 0));
        for c in [&left, &fresh] {
            b.d.store().put_suggestion(c).await.unwrap();
        }
        b.crew.post_unshown_cards().await;
        b.crew.post_unshown_cards().await;
        assert_eq!(b.rows_carrying(&left.id).await.len(), 1);
        assert!(b.rows_carrying(&fresh.id).await.is_empty());

        // The same row put again, as by a second replica's look, is kept once.
        let row = card_row(b.conversation, &left.id);
        let delivery = crate::desk_surface::Delivery::text(
            DeliveryKind::Question,
            "Suggested: Close acme-web",
        );
        b.crew
            .deliver_with_extras_as(&b.overseer, PERSON, delivery, &Default::default(), row)
            .await
            .unwrap();
        let sessions = &b.overseer.sessions;
        let dm = sessions.find(DESK_CHANNEL, PERSON).unwrap().unwrap();
        let rows = sessions.get(&dm.id).unwrap().unwrap().messages;
        let row = row.to_string();
        assert_eq!(rows.iter().filter(|m| m.id == row).count(), 1);
    })
    .await;
}

/// A classic boss's answer still carries the cards it made in its turn,
/// and they have no row of their own.
#[tokio::test(flavor = "multi_thread")]
async fn a_classic_bosss_answer_still_carries_its_cards() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"suggest\"\n",
            &[],
        )
        .await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        let card = tests_card(&crew, &overseer, s.id).await;
        assert!(card.action[crate::boss::tools::CONVERSATION].is_null());
        let answer = "I've suggested running the tests.";
        let dm = crew
            .deliver_with_extras(
                &overseer,
                PERSON,
                crate::desk_surface::Delivery::told(answer, None),
                &Default::default(),
            )
            .await
            .unwrap();
        crew.keep_extras(overseer.agent_id.as_str(), &dm.session_id, answer)
            .await;
        let rows = overseer
            .sessions
            .get(&dm.session_id)
            .unwrap()
            .unwrap()
            .messages;
        let ids: Vec<String> = rows.iter().map(|m| m.id.clone()).collect();
        let extras = d.store().extras(&ids).await.unwrap();
        let carrying: Vec<&String> = ids
            .iter()
            .filter(|id| {
                extras
                    .get(*id)
                    .is_some_and(|e| e.suggestions.iter().any(|m| m.id == card.id))
            })
            .collect();
        assert_eq!(carrying, [&dm.message_id], "on its answer alone");
        assert!(crate::desk_crew::mentions_for(&overseer, &dm.session_id).is_some());
    })
    .await;
}

/// §15.9: the person's words the boss hasn't read hold its send once,
/// quoted, recorded as its decision; decided again, it goes.
#[tokio::test(flavor = "multi_thread")]
async fn the_persons_newer_word_holds_a_send_once_and_is_quoted() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        let theirs = "Sam owns the fix: don't write your own.";
        b.store
            .record(&NewNotice {
                conversation: b.conversation,
                kind: NoticeKind::Person,
                source: "desk".into(),
                about: None,
                dedupe: "person:1".into(),
                text: theirs.into(),
                at: Utc::now(),
                digest: None,
            })
            .await
            .unwrap();
        let held = b.send(s.id, "Prepare your fix's PR.").await.unwrap_err();
        assert!(held.starts_with("Not sent: "), "{held}");
        assert!(held.contains(theirs), "{held}");
        assert!(b.told(s.id).await.is_empty());
        let refused = b
            .decisions()
            .await
            .into_iter()
            .find(|d| d.kind == DecisionKind::Refused)
            .expect("its decision");
        assert_eq!(refused.action["refused"], "person_spoke");
        assert_eq!(refused.session, Some(s.id));
        b.send(s.id, "Review Sam's PR read-only.").await.unwrap();
        assert_eq!(b.told(s.id).await.len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preference_change_is_a_card_at_every_level_and_a_list_is_read() {
    for level in ["watch", "suggest", "act", "full"] {
        with_stores(|pool, store| async move {
            let dir = tempfile::tempdir().unwrap();
            let b = Boss::new(dir.path(), pool, store, &conversing(level, "nudge = true")).await;
            b.call("crew.preferences", json!({ "action": "list" }))
                .await
                .unwrap();
            let carded = b
                .call(
                    "crew.preferences",
                    json!({ "action": "add", "when": "a PR is green", "then": "merge it", "reason": "They said so." }),
                )
                .await
                .unwrap();
            assert!(carded["said"].as_str().unwrap().starts_with("Suggested"), "{level}: {carded}");
        })
        .await;
    }
}

/// §15.4: past the person's plan limit a conversation boss is refused a
/// new session in words, recorded as its decision; taking on a session
/// the person runs starts none and isn't refused for it.
#[tokio::test(flavor = "multi_thread")]
async fn past_the_plan_limit_a_new_session_is_refused_in_words_and_recorded() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(
            dir.path(),
            pool,
            Arc::clone(&store),
            &conversing("act", "hand_out_work = true"),
        )
        .await;
        crate::boss::limit::desk::install(&b.crew, store);
        b.overseer
            .vault
            .as_ref()
            .unwrap()
            .set(
                "claude_code/oauth_token",
                &format!("token-{}", Uuid::new_v4()),
            )
            .unwrap();
        *b.overseer.active_model.write() = Some("claude-code:sonnet".into());
        let login = crate::turn_loop::route_login(&b.overseer, None)
            .await
            .expect("the boss's plan login");
        b.overseer.cost_governor.plan_guard().observe(
            &login,
            &[workforce_common::usage::Window {
                used_percent: 96.0,
                resets_at: Some(Utc::now() + chrono::Duration::days(2)),
                minutes: workforce_common::usage::SEVEN_DAY,
            }],
            Utc::now(),
        );
        let folder = dir.path().join("acme-web");
        std::fs::create_dir_all(&folder).unwrap();

        let refused = b
            .call(
                "crew.start",
                json!({ "folder": folder, "goal": "Fix the build", "reason": "Ticket 4 is next." }),
            )
            .await
            .unwrap_err();
        assert!(
            refused
                .starts_with("Not started: your weekly Claude plan is at 96%, past the person's "),
            "{refused}"
        );
        assert!(b.d.list().iter().all(|s| s.goal != "Fix the build"));
        let d = b
            .decisions()
            .await
            .into_iter()
            .find(|d| d.kind == DecisionKind::Refused)
            .expect("its decision");
        assert_eq!(d.why, refused);
        assert_eq!(d.action["refused"], "past_limit");

        let s = new_session(&b.d, dir.path(), "acme-api").await;
        let taken = b
            .call(
                "crew.start",
                json!({ "take_on": s.id, "reason": "They asked me to." }),
            )
            .await;
        assert!(
            taken
                .as_ref()
                .err()
                .is_none_or(|e| !e.starts_with("Not started:")),
            "{taken:?}"
        );
    })
    .await;
}

/// A boss's turn on words said aloud is asked for an answer that is heard, as
/// any agent's spoken turn is, and the typed one after it isn't, though it
/// has read the first.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_answers_to_be_heard_only_the_words_that_were_spoken() {
    use crate::boss::runner::{Ended, Hands as _};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let level = conversing("act", "");
        let stop = CancellationToken::new();
        stop.cancel();
        let d = desk(pool, dir.path()).await;
        let (overseer, crew, _d, llm) =
            overseeing_conversing_on(dir.path(), d, &level, Arc::clone(&store), stop).await;
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let bosses = crate::boss::Bosses::local(Arc::clone(&store));
        let hands = crate::boss::hands::HubHands::new(&crew, bosses);
        hands.ready().await;
        let key = BossKey::main("desk", PERSON);
        let id = store.find(&key).await.unwrap().unwrap().id;
        let spoken = crate::boss::person::SPOKEN;
        for (source, words) in [
            (spoken, "Is the export out?"),
            ("desk", "Are the docs out?"),
        ] {
            let said = NewNotice {
                conversation: id,
                kind: NoticeKind::Person,
                source: source.into(),
                about: None,
                dedupe: format!("dm:{words}"),
                text: words.into(),
                at: Utc::now(),
                digest: None,
            };
            let seq = store.record(&said).await.unwrap().unwrap();
            store.begin_turn(id).await.unwrap();
            let c = store.conversation(id).await.unwrap().unwrap();
            let batch = store.pending(id, 10).await.unwrap();
            let round = hands.before_round(&c).await.unwrap();
            let crate::boss::limit::Round::Run(work) = round else {
                panic!("nothing holds it");
            };
            let (input, _) = crate::boss::inbox::laid_out(None, &batch, chrono_tz::UTC);
            let turn = crate::boss::closing::BossTurn::new(c.latest_turn(), &batch);
            store.give(id, &[seq], turn.id()).await.unwrap();
            let ended = hands.run(&c, &input, &turn, work).await;
            assert!(matches!(ended, Ended::Kept { .. }), "{ended:?}");
            store.settle(id, turn.id()).await.unwrap();

            let sent = llm.received_requests().await.unwrap();
            let asked = sent
                .iter()
                .map(|r| String::from_utf8_lossy(&r.body).into_owned())
                .find(|b| b.contains("\"stream\":true") && b.contains(words))
                .expect("the model asked");
            assert_eq!(asked.contains("[VOICE MODE ACTIVE"), source == spoken);
        }
    })
    .await;
}

/// A session a boss starts for a ticket it is then refused is still its
/// conversation's.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_refused_its_ticket_is_charged_to_the_conversation_that_started_it() {
    use workforce_desk::board::TicketState;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(
            dir.path(),
            pool.clone(),
            Arc::clone(&store),
            &conversing("act", "hand_out_work = true"),
        )
        .await;
        let (d, conversation) = (b.d.clone(), b.conversation);
        let board = d
            .create_board(workforce_desk::NewBoard {
                name: "Acme".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap();
        let t = d
            .create_ticket(
                workforce_desk::NewTicket {
                    board: board.id,
                    title: "Fix the login".into(),
                    body: String::new(),
                    state: Some(TicketState::Todo),
                    needs: vec![],
                },
                &By::you(),
            )
            .await
            .unwrap();
        let input = json!({
            "ticket": t.key.unwrap(), "folder": dir.path(), "reason": "It is next."
        });

        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "UPDATE tickets SET state = 'done', version = version + 1 WHERE id = $1",
            &[&t.ticket.id],
        )
        .await
        .unwrap();
        let handed = workforce_postgres::test_support::once_waited_on(tx, async move {
            b.call("crew.start", input).await
        })
        .await;

        let started: Vec<_> = d.list().into_iter().map(|s| s.id).collect();
        assert_eq!(started.len(), 1, "{handed:?}");
        let why = handed.unwrap_err();
        assert!(
            why.contains(&format!("({}) did start for", started[0])),
            "{why}"
        );
        let charge = store.charged_to(&started[0].to_string()).await.unwrap();
        assert_eq!(charge.map(|c| c.conversation), Some(conversation));
    })
    .await;
}

/// A turn its runner runs is its conversation's: the boss's acting call in
/// it passes the turn check and is done.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_its_runner_runs_acts_as_its_conversation() {
    use crate::boss::runner::{Ended, Hands as _};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, llm) = overseeing_conversing(
            dir.path(),
            pool,
            &conversing("act", "nudge = true"),
            Arc::clone(&store),
        )
        .await;
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let hands = crate::boss::hands::HubHands::new(
            &crew,
            crate::boss::Bosses::local(Arc::clone(&store)),
        );
        hands.ready().await;
        let c = store
            .find(&BossKey::main("desk", PERSON))
            .await
            .unwrap()
            .expect("made when readied");
        let now = Utc::now();
        let promised = crate::boss::store::WorkItem {
            kind: crate::boss::store::ItemKind::Promise,
            title: "The build".into(),
            state: crate::boss::store::ItemState::Done,
            ..crate::boss::work::blank(Uuid::new_v4(), c.id, now, now)
        };
        store.add_item(&promised).await.unwrap();
        calls_tool_once(
            &llm,
            "Tell them it's done.",
            "crew_tell_person",
            json!({ "text": "The build is green.", "about": promised.id }),
        )
        .await;

        let crate::boss::limit::Round::Run(work) = hands.before_round(&c).await.unwrap() else {
            panic!("nothing holds it");
        };
        let mut frames = crew.broadcast_tx().subscribe();
        let round = format!("{} Tell them it's done.", crate::desk_surface::CHECK_IN);
        let turn = crate::boss::closing::BossTurn::new(c.latest_turn(), &[]);
        let ended = hands.run(&c, &round, &turn, work).await;

        assert!(matches!(ended, Ended::Kept { .. }), "{ended:?}");
        let sid = c.id.to_string();
        let shown: Vec<String> = std::iter::from_fn(|| frames.try_recv().ok())
            .filter(|f| f.session_id == sid)
            .map(|f| f.msg_type)
            .collect();
        assert_eq!(
            (
                shown.first().map(String::as_str),
                shown.last().map(String::as_str)
            ),
            (Some("typing"), Some("turn_end")),
            "its DM is working from the turn's start to its end: {shown:?}"
        );
        let messages = overseer.sessions.get(&sid).unwrap().unwrap().messages;
        let told = messages
            .iter()
            .find(|m| m.content == "The build: The build is green.")
            .and_then(|m| m.desk.clone())
            .expect("told in its DM, under what it promised");
        assert!(told.told, "marked as the boss's own words to the person");
        assert_eq!(told.turn, Some(c.latest_turn()), "of the turn that told it");
        let note = messages
            .last()
            .and_then(|m| m.desk.clone())
            .expect("its closing words kept");
        assert!(note.note, "its closing words are a working note");
        assert_eq!(note.turn, told.turn, "of the turn that told them");
        assert_eq!(
            told.delivery,
            Some(workforce_common::channels::desk::DeliveryKind::Update)
        );
        let sent: Vec<String> = llm
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        assert!(
            sent.iter().any(|b| b.contains("Told the person.")),
            "its call was done"
        );
        assert!(!sent
            .iter()
            .any(|b| b.contains("isn't one of your conversation's")));
    })
    .await;
}

/// The person's words, keyed `dedupe`, recorded for `c`, given to its
/// latest turn and on its work list as an ask.
pub(super) async fn heard(
    store: &Arc<dyn BossStore>,
    c: &crate::boss::store::Conversation,
    dedupe: &str,
    words: &str,
) -> Vec<crate::boss::store::Notice> {
    let seq = store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: dedupe.into(),
            text: words.into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
    store.give(c.id, &[seq], &c.latest_turn()).await.unwrap();
    let given: Vec<_> = store
        .person_words(c.id, Utc::now() - chrono::Duration::hours(1))
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.seq == seq)
        .collect();
    crate::boss::work::asks::track(store.as_ref(), c, &given)
        .await
        .unwrap();
    given
}

/// The 19 Dec shape: the person asks for a diagram and the turn goes on
/// after it has it. Its tell reaches them the moment it is called, while
/// its turn goes on, and is kept as its reply to their ask; what it closes
/// on, saying more than the tell did, reaches them too, once: its closing
/// note is taken out.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_told_while_its_turn_goes_on_reaches_the_person_at_once() {
    use crate::boss::closing::{BossTurn, Closing};
    use crate::boss::runner::{Ended, Hands as _};
    const DIAGRAM: &str =
        "The build, by status:\n\n```mermaid\nflowchart LR\n  A[Done] --> B[In progress]\n```";
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, llm) = overseeing_conversing(
            dir.path(),
            pool,
            &conversing("act", "nudge = true"),
            Arc::clone(&store),
        )
        .await;
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let hands = crate::boss::hands::HubHands::new(
            &crew,
            crate::boss::Bosses::local(Arc::clone(&store)),
        );
        hands.ready().await;
        let c = store
            .find(&BossKey::main("desk", PERSON))
            .await
            .unwrap()
            .expect("made when readied");
        const MORE: &str = "PR #12 is merged too, and its ticket is Done.";
        let given = heard(&store, &c, "dm:m1", "Draw me the work by status.").await;
        calls_tool_once(
            &llm,
            "Draw me the work by status.",
            "crew_tell_person",
            json!({ "text": DIAGRAM }),
        )
        .await;
        let working = std::time::Duration::from_millis(1500);
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .and(wiremock::matchers::body_string_contains("Told the person."))
            .respond_with(
                streamed_message(json!({ "role": "assistant", "content": MORE }), "stop")
                    .set_delay(working),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&llm)
            .await;
        let crate::boss::limit::Round::Run(work) = hands.before_round(&c).await.unwrap() else {
            panic!("nothing holds it");
        };
        let round = format!(
            "{} the person wrote to you:\nDraw me the work by status.",
            crate::desk_surface::CHECK_IN
        );
        let turn = BossTurn::new(c.latest_turn(), &given);
        let ended = hands.run(&c, &round, &turn, work).await;

        let Ended::Kept { closing, .. } = ended else {
            panic!("{ended:?}");
        };
        assert_eq!(closing, Closing::Answered);
        let ask = store
            .item(crate::boss::work::asks::ask_id(c.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        assert!(ask.replied_at.is_some(), "kept as its reply to their ask");
        let sid = c.id.to_string();
        let messages = overseer.sessions.get(&sid).unwrap().unwrap().messages;
        let told = messages
            .iter()
            .find(|m| m.content == DIAGRAM)
            .expect("told in its DM");
        assert!(told.desk.as_ref().is_some_and(|mark| mark.told));
        let toldall: Vec<&str> = messages
            .iter()
            .filter(|m| m.desk.as_ref().is_some_and(|mark| mark.told))
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            toldall,
            [DIAGRAM, MORE],
            "closing words the tell didn't say are its reply too"
        );
        assert_eq!(
            messages.iter().filter(|m| m.content == MORE).count(),
            1,
            "its closing note is taken out once its words are told"
        );
        let reply = messages
            .iter()
            .find(|m| m.content == MORE)
            .expect("its reply");
        assert!(
            reply.timestamp - told.timestamp >= chrono::Duration::from_std(working).unwrap(),
            "told the moment it was called, while its turn went on: {} then {}",
            told.timestamp,
            reply.timestamp
        );
    })
    .await;
}

/// A thread's own conversation that heard the person in it tells them in
/// the thread, its own session, as its reply to their ask there, though
/// its session was opened before a child's was marked its boss's; its
/// closing words are a working note there.
#[tokio::test(flavor = "multi_thread")]
async fn a_threads_turn_tells_the_person_in_the_thread_as_its_reply() {
    use crate::boss::closing::{BossTurn, Closing};
    use crate::boss::runner::{Ended, Hands as _};
    use workforce_common::channels::desk::dm_thread_channel;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, llm) = overseeing_conversing_unswept(
            dir.path(),
            pool,
            &conversing("act", "nudge = true"),
            Arc::clone(&store),
        )
        .await;
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let hands = crate::boss::hands::HubHands::new(
            &crew,
            crate::boss::Bosses::local(Arc::clone(&store)),
        );
        hands.ready().await;
        let main = store
            .find(&BossKey::main("desk", PERSON))
            .await
            .unwrap()
            .expect("made when readied");
        let parent = Uuid::new_v4().to_string();
        let channel = dm_thread_channel(&parent);
        let session = overseer
            .sessions
            .get_or_create(&channel, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&session).unwrap();
        let c = store
            .ensure_child(session.id.parse().unwrap(), &main, None, &parent)
            .await
            .unwrap();
        assert!(!session.is_boss_conversation(), "opened unmarked");
        const ANSWER: &str = "Here is the build, by status:\n- 3 done\n- 2 in progress";
        let place = format!("thread:{parent}:m1");
        let given = heard(&store, &c, &place, "Draw the build by status.").await;
        calls_tool_once(
            &llm,
            "Draw the build by status.",
            "crew_tell_person",
            json!({ "text": ANSWER }),
        )
        .await;
        says_once(&llm, "Told the person, in their thread.", "Told them.").await;
        let crate::boss::limit::Round::Run(work) = hands.before_round(&c).await.unwrap() else {
            panic!("nothing holds it");
        };
        let round = format!(
            "{} the person wrote to you, in thread {parent} of your DM:\nDraw the build by status.",
            crate::desk_surface::CHECK_IN
        );
        let turn = BossTurn::new(c.latest_turn(), &given);
        assert_eq!(turn.thread(), Some(parent.clone()));
        let ended = hands.run(&c, &round, &turn, work).await;

        let Ended::Kept { closing, .. } = ended else {
            panic!("{ended:?}");
        };
        assert_eq!(closing, Closing::Answered);
        let ask = store
            .item(crate::boss::work::asks::ask_id(c.id, &place))
            .await
            .unwrap()
            .unwrap();
        assert!(
            ask.replied_at.is_some(),
            "its reply to their ask in the thread"
        );
        let sid = c.id.to_string();
        let thread = overseer.sessions.get(&sid).unwrap().unwrap();
        assert!(thread.is_boss_conversation(), "marked as it turned");
        let kept: Vec<_> = thread
            .messages
            .iter()
            .filter(|m| m.content == ANSWER)
            .collect();
        assert_eq!(kept.len(), 1, "one row, in the thread");
        let mark = kept[0].desk.clone().expect("marked");
        assert!(mark.told && !mark.note, "told, never a note: {mark:?}");
        let closing = thread.messages.last().unwrap();
        assert_eq!(closing.content, "Told them.");
        assert!(closing
            .desk
            .as_ref()
            .is_some_and(|mark| mark.note && !mark.told));
        assert!(!overseer
            .sessions
            .get(&main.id.to_string())
            .unwrap()
            .unwrap()
            .messages
            .iter()
            .any(|m| m.content == ANSWER));
    })
    .await;
}

/// The person's reply in a thread of the boss's DM starts a helper on that
/// thread (DW-1231 §3.1): its turn acts as the boss, starting the session
/// they asked for once it names the work, and its answer is a row of main's
/// DM replying to the message their thread is on.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_in_a_thread_of_the_dm_starts_its_helper_that_acts_and_answers_under_it() {
    use crate::boss::runner::Hands as _;
    use workforce_common::channels::desk::{
        dm_thread_channel, DeskPlace, DeskTarget, DeskTurn, DeskTurnContext,
    };
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, llm) = overseeing_conversing(
            dir.path(),
            pool,
            &conversing("act", "hand_out_work = true"),
            Arc::clone(&store),
        )
        .await;
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let hands = crate::boss::hands::HubHands::new(&crew, crew.bosses().unwrap().clone());
        hands.ready().await;
        let c = store
            .find(&BossKey::main("desk", PERSON))
            .await
            .unwrap()
            .expect("made when readied");
        let parent = Uuid::new_v4();
        crate::desk_surface::deliver_as(
            &overseer,
            PERSON,
            &DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false),
            crate::desk_surface::Delivery::told("Ticket 3 is merged.", None),
            parent.to_string(),
        )
        .await
        .unwrap();
        let channel = dm_thread_channel(&parent.to_string());
        let thread = overseer
            .sessions
            .get_or_create(&channel, PERSON, "desk")
            .unwrap();
        let folder = dir.path().join("acme-web");
        std::fs::create_dir_all(&folder).unwrap();
        let asked = "Start a session on the flaky login test.";
        calls_tool_once(
            &llm,
            asked,
            "crew_start",
            json!({
                "folder": folder, "goal": "Fix the flaky login test",
                "name": "Flaky login test", "reason": "They asked for it."
            }),
        )
        .await;
        calls_tool_once(
            &llm,
            r#""tool_call_id":"call_1""#,
            "crew_tell_person",
            json!({ "text": "On it: a session is fixing it." }),
        )
        .await;

        let message = Uuid::new_v4();
        let turn = DeskTurn {
            message: Some(message),
            ..DeskTurn::legacy(&channel).unwrap()
        };
        let context = DeskTurnContext::new(turn, &channel, None, false, None, "r-1".into());
        let words = crate::boss::person::Words {
            id: message.to_string(),
            text: asked,
            shown: asked,
            mark: context.turn.mark(),
            trust: None,
            via: crate::boss::person::Via::desk(&context.turn.place),
            files: &[],
            unseen: None,
            spoken: false,
            origin: None,
        };
        let given =
            crate::boss::person::given(&crew.state, &overseer, &thread.id, PERSON, &context, words)
                .await;
        assert_eq!(given, Some(Ok(())), "the helper's to take");

        let helper = store
            .conversation(thread.id.parse().unwrap())
            .await
            .unwrap();
        let ask = crate::boss::work::asks::ask_id(
            thread.id.parse().unwrap(),
            &format!("thread:{parent}:{message}"),
        );
        assert_eq!(
            helper
                .as_ref()
                .and_then(|h| h.child.as_ref())
                .and_then(|k| k.helps()),
            Some(ask),
            "the thread is the helper on the ask of their reply: {helper:?}"
        );
        eventually("the session it started", async || {
            d.list()
                .into_iter()
                .find(|v| v.goal == "Fix the flaky login test")
        })
        .await;
        let named = store.item(ask).await.unwrap().unwrap();
        assert_eq!(
            (named.name.as_deref(), named.title.as_str()),
            (Some("Flaky login test"), asked),
            "named as the session started, their words its title still"
        );
        let in_dm = eventually("its answer in main's DM", async || {
            overseer
                .sessions
                .get(&c.id.to_string())
                .unwrap()
                .map(|s| s.messages)
                .filter(|m| {
                    m.iter()
                        .any(|m| m.content == "On it: a session is fixing it.")
                })
        })
        .await;
        let told = in_dm
            .iter()
            .find(|m| m.content == "On it: a session is fixing it.")
            .and_then(|m| m.desk.clone())
            .unwrap();
        assert!(told.told);
        assert_eq!(
            told.in_reply_to,
            Some(parent),
            "under the message their thread is on"
        );
        assert!(
            !in_dm
                .iter()
                .any(|m| m.external_id.as_deref() == Some(message.to_string().as_str())),
            "their reply stays in its thread"
        );
        let sent: Vec<String> = llm
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        assert!(!sent
            .iter()
            .any(|b| b.contains("isn't one of your conversation's")
                || b.contains(crate::boss::work::asks::UNNAMED)));
    })
    .await;
}

/// A helper starts only with a short name for the work, which its request
/// is named by, the person's words its title still.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_starts_only_named_and_its_request_keeps_the_persons_words() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, Arc::clone(&store), &conversing("act", "")).await;
        let c = store.conversation(b.conversation).await.unwrap().unwrap();
        let asked = "Find why the export is slow.";
        heard(&store, &c, "dm:m1", asked).await;
        let ask = crate::boss::work::asks::ask_id(c.id, "dm:m1");
        let start = |name: Value| {
            b.call(
                crate::boss::helpers::NAME,
                json!({ "action": "start", "ask": ask.to_string(), "name": name }),
            )
        };
        for (name, why) in [
            (Value::Null, "Not started: name it in a few words (name)."),
            (json!(" "), "Not started: name it in a few words (name)."),
            (
                json!("x".repeat(61)),
                "Not started: name is at most 60 characters.",
            ),
        ] {
            assert_eq!(start(name.clone()).await.unwrap_err(), why, "{name}");
        }
        assert!(
            store.children(c.id, true).await.unwrap().is_empty(),
            "none started"
        );
        assert_eq!(store.item(ask).await.unwrap().unwrap().name, None);

        start(json!("Slow export")).await.unwrap();
        let named = store.item(ask).await.unwrap().unwrap();
        assert_eq!(
            (named.name.as_deref(), named.title.as_str()),
            (Some("Slow export"), asked)
        );
        let helpers = store.children(c.id, true).await.unwrap();
        assert_eq!(helpers.len(), 1, "{helpers:?}");
        assert_eq!(helpers[0].child.as_ref().and_then(|k| k.helps()), Some(ask));
    })
    .await;
}

/// With "Always reply in a thread", the person's message starts the thread
/// on itself: kept in the DM as its parent, out of the model's history, it
/// is main's once, answered in its thread; a reply in a thread on a message
/// no longer in the DM is refused, never run on its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_starting_its_thread_is_mains_once_and_answered_there() {
    use crate::boss::runner::Hands as _;
    use workforce_common::channels::desk::{dm_thread_channel, DeskTurn, DeskTurnContext};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, llm) = overseeing_conversing(
            dir.path(),
            pool,
            &conversing("act", "hand_out_work = true"),
            Arc::clone(&store),
        )
        .await;
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let hands = crate::boss::hands::HubHands::new(&crew, crew.bosses().unwrap().clone());
        hands.ready().await;
        let c = store
            .find(&BossKey::main("desk", PERSON))
            .await
            .unwrap()
            .expect("made when readied");
        let asked = "What's left on the release?";
        calls_tool_once(
            &llm,
            asked,
            "crew_tell_person",
            json!({ "text": "Two tickets: the login fix and the docs." }),
        )
        .await;
        let shot = {
            let mut descriptor = workforce_agent::artifacts::ArtifactDescriptor::from_context(
                workforce_agent::attachments::SESSION_UPLOAD_PRODUCER,
                workforce_agent::artifacts::ContentType::OctetStream,
                "desk",
            )
            .with_file_meta("shot.png", "image/png");
            descriptor.user_id = Some(PERSON.into());
            crate::desk_attachments::tests::store()
                .write(
                    "desk",
                    descriptor,
                    workforce_agent::artifacts::ArtifactBody::Bytes(b"\x89PNG".to_vec()),
                )
                .unwrap()
                .id
        };
        let attached = [workforce_common::session::SessionAttachment::from_artifact(
            "shot.png",
            "image/png",
            shot.as_str(),
        )];
        let give = |parent: Uuid, message: Uuid, starts_thread: bool| {
            let channel = dm_thread_channel(&parent.to_string());
            let thread = overseer
                .sessions
                .get_or_create(&channel, PERSON, "desk")
                .unwrap();
            let turn = DeskTurn {
                message: Some(message),
                starts_thread,
                ..DeskTurn::legacy(&channel).unwrap()
            };
            let context = DeskTurnContext::new(turn, &channel, None, false, None, "r-1".into());
            let (crew, overseer, attached) = (&crew, &overseer, &attached);
            async move {
                let words = crate::boss::person::Words {
                    id: message.to_string(),
                    text: asked,
                    shown: asked,
                    mark: context.turn.mark(),
                    trust: None,
                    via: crate::boss::person::Via::desk(&context.turn.place),
                    files: attached,
                    unseen: None,
                    spoken: false,
                    origin: None,
                };
                crate::boss::person::given(
                    &crew.state,
                    overseer,
                    &thread.id,
                    PERSON,
                    &context,
                    words,
                )
                .await
            }
        };

        let started = Uuid::new_v4();
        assert_eq!(give(started, started, true).await, Some(Ok(())));
        assert_eq!(
            give(started, started, true).await,
            Some(Ok(())),
            "sent again"
        );

        let parent = started.to_string();
        let in_dm = overseer.sessions.get(&c.id.to_string()).unwrap().unwrap();
        let kept: Vec<_> = in_dm.messages.iter().filter(|m| m.id == parent).collect();
        assert_eq!(kept.len(), 1, "kept once in the DM, as the thread's parent");
        let mark = kept[0].desk.as_ref().unwrap();
        assert!(mark.starts_thread && !kept[0].is_replayed(), "{mark:?}");
        assert_eq!(
            mark.files
                .iter()
                .map(|f| (f.filename.as_str(), f.artifact_id.as_str()))
                .collect::<Vec<_>>(),
            [("shot.png", shot.as_str())],
            "its file shown on it in the DM"
        );
        let channel = dm_thread_channel(&parent);
        let own: Uuid = overseer
            .sessions
            .find(&channel, PERSON)
            .unwrap()
            .unwrap()
            .id
            .parse()
            .unwrap();
        let words_of = |id: Uuid| {
            let store = Arc::clone(&store);
            async move {
                store
                    .person_words(id, chrono::Utc::now() - chrono::Duration::days(1))
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            store.conversation(own).await.unwrap(),
            None,
            "the thread is no conversation of its own"
        );
        let notices = words_of(c.id).await;
        assert_eq!(notices.len(), 1, "main given it once: {notices:?}");
        assert!(
            notices[0].notice.text.contains(&format!(
                r#""shot.png" (image/png, id {:?})"#,
                shot.as_str()
            )),
            "given with its file: {notices:?}"
        );
        let answered = eventually("its answer in the thread", async || {
            overseer
                .sessions
                .find(&channel, PERSON)
                .unwrap()
                .map(|s| s.messages)
                .filter(|m| {
                    m.iter()
                        .any(|m| m.content == "Two tickets: the login fix and the docs.")
                })
        })
        .await;
        assert_eq!(
            answered
                .iter()
                .filter(|m| m.external_id.as_deref() == Some(parent.as_str()))
                .count(),
            1,
            "its row in the thread, which Desk shows in the DM alone"
        );

        assert_eq!(
            give(Uuid::new_v4(), Uuid::new_v4(), false).await,
            Some(Err(crate::boss::person::NO_PARENT.to_string())),
            "a thread on no message of the DM"
        );
        assert_eq!(words_of(c.id).await.len(), 1);
    })
    .await;
}

/// The person's words in the thread of a retired channel make it the
/// helper on the ask of their words (DW-1231 §3.1): it is given them, and
/// main none.
#[tokio::test(flavor = "multi_thread")]
async fn words_in_a_retired_channels_thread_make_it_their_helper() {
    use workforce_common::channels::desk::{DeskTurn, DeskTurnContext};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, _llm) = overseeing_conversing_unswept(
            dir.path(),
            pool,
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let bosses = crew.bosses().unwrap().clone();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        let now = Utc::now();
        let goal = store
            .add_item(&crate::boss::store::WorkItem {
                title: "Release 4.2".into(),
                ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
            })
            .await
            .unwrap();
        let parent = Uuid::new_v4().to_string();
        let channel = crate::boss::channels::legacy(
            &bosses,
            overseer.sessions.as_ref(),
            &main,
            Some(&goal),
            &parent,
        )
        .await;
        crate::boss::channels::retire(&bosses, main.id)
            .await
            .unwrap();
        let until = Utc::now() + chrono::Duration::hours(1);
        store
            .pause(
                channel.id,
                crate::boss::store::PauseWhy::Failing,
                Some(until),
            )
            .await
            .unwrap();

        let thread = workforce_common::channels::desk::dm_thread_channel(&parent);
        let message = Uuid::new_v4();
        let turn = DeskTurn {
            message: Some(message),
            ..DeskTurn::legacy(&thread).unwrap()
        };
        let context = DeskTurnContext::new(turn, &thread, None, false, None, "r-1".into());
        let asked = "Is the release out?";
        let words = crate::boss::person::Words {
            id: message.to_string(),
            text: asked,
            shown: asked,
            mark: context.turn.mark(),
            trust: None,
            via: crate::boss::person::Via::desk(&context.turn.place),
            files: &[],
            unseen: None,
            spoken: false,
            origin: None,
        };
        let given = crate::boss::person::given(
            &crew.state,
            &overseer,
            &channel.id.to_string(),
            PERSON,
            &context,
            words,
        )
        .await;
        assert_eq!(given, Some(Ok(())), "the helper's to take");
        let adopted = store.conversation(channel.id).await.unwrap().unwrap();
        assert_eq!(
            adopted.child.as_ref().and_then(|k| k.helps()),
            Some(crate::boss::work::asks::ask_id(
                channel.id,
                &format!("thread:{parent}:{message}")
            )),
            "{adopted:?}"
        );
        assert!(
            adopted.pause.is_none(),
            "given their words as it started, as a new reply lifts its pause: {adopted:?}"
        );
        let since = Utc::now() - chrono::Duration::days(1);
        let heard = store.person_words(channel.id, since).await.unwrap();
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(heard[0].notice.text.contains(asked), "{heard:?}");
        assert!(
            store.person_words(main.id, since).await.unwrap().is_empty(),
            "main hears none of them"
        );
    })
    .await;
}

/// A retired channel's thread is left out of the DM's threads, on every
/// page of one, while a Needs you card on its row waits on the person too,
/// until they write in it again, main taking their words with no helper to
/// start.
async fn a_retired_channels_thread_is_listed_once_the_person_writes_in_it(
    pool: PostgresPool,
    store: Arc<dyn BossStore>,
) {
    use workforce_common::channels::desk::{dm_thread_channel, DeskTurn, DeskTurnContext};
    use workforce_desk::needs_you::NeedsKind;
    use workforce_desk::open_item::{NewItem, OpenKind};
    let dir = tempfile::tempdir().unwrap();
    let (overseer, crew, d, _llm) =
        overseeing_conversing_unswept(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
            .await;
    let mut dm = overseer
        .sessions
        .get_or_create(DESK_CHANNEL, PERSON, "desk")
        .unwrap();
    let other = dm.add_user_message("Anything else for today?", None);
    overseer.sessions.save(&dm).unwrap();
    overseer
        .sessions
        .append_to_archive(&dm.id, dm.messages.last().unwrap())
        .unwrap();
    let mut beside = overseer
        .sessions
        .get_or_create(&dm_thread_channel(&other), PERSON, "desk")
        .unwrap();
    beside.add_assistant_message("Nothing else.", 1);
    overseer.sessions.save(&beside).unwrap();
    overseer
        .sessions
        .append_to_archive(&beside.id, beside.messages.last().unwrap())
        .unwrap();
    let bosses = crew.bosses().unwrap().clone();
    let main = store
        .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
        .await
        .unwrap();
    let now = Utc::now();
    let goal = store
        .add_item(&crate::boss::store::WorkItem {
            title: "Release 4.2".into(),
            ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let parent = Uuid::new_v4().to_string();
    let channel = crate::boss::channels::legacy(
        &bosses,
        overseer.sessions.as_ref(),
        &main,
        Some(&goal),
        &parent,
    )
    .await;
    let thread = dm_thread_channel(&parent);
    let mut head = overseer.sessions.find(&thread, PERSON).unwrap().unwrap();
    head.add_assistant_message("Shipping it now.", 1);
    overseer.sessions.save(&head).unwrap();
    overseer
        .sessions
        .append_to_archive(&head.id, head.messages.last().unwrap())
        .unwrap();
    crate::boss::channels::retire(&bosses, main.id)
        .await
        .unwrap();
    let conversations = crate::desk_conversations::HubConversations::new(Arc::clone(&crew.state));
    let listed = async || {
        let mut before = None;
        let mut parents = Vec::new();
        loop {
            let page = conversations
                .listed(
                    PERSON,
                    "desk",
                    workforce_desk::ThreadsPage { before, limit: 1 },
                )
                .await
                .unwrap();
            assert_eq!(page.threads.len(), 1, "every page full");
            assert_eq!(page.more, page.next.is_some());
            parents.extend(page.threads.into_iter().map(|t| t.parent));
            match page.next {
                Some(next) => before = Some(next.parse().unwrap()),
                None => break,
            }
        }
        assert!(parents.contains(&other));
        parents.contains(&parent)
    };
    assert!(!listed().await, "retired");

    let card = d
        .store()
        .item_open(&NewItem {
            needs: Some(NeedsKind::Decision),
            ..NewItem::ask("desk", OpenKind::Ask, None, "Ship the release?")
        })
        .await
        .unwrap()
        .item()
        .clone();
    d.store().item_anchor(card.id, &parent).await.unwrap();
    assert!(
        !listed().await,
        "its card waits on the person, its answer reaching main"
    );
    for _ in 0..crate::boss::channels::MAX_OPEN {
        store
            .ensure_helper(
                Uuid::new_v4(),
                &main,
                Uuid::new_v4(),
                &Uuid::new_v4().to_string(),
            )
            .await
            .unwrap();
    }
    assert!(
        !crate::boss::channels::room(store.as_ref(), &main)
            .await
            .unwrap(),
        "no helper can start"
    );

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let message = Uuid::new_v4();
    let turn = DeskTurn {
        message: Some(message),
        ..DeskTurn::legacy(&thread).unwrap()
    };
    let context = DeskTurnContext::new(turn, &thread, None, false, None, "r-1".into());
    let asked = "Is the release out?";
    let words = crate::boss::person::Words {
        id: message.to_string(),
        text: asked,
        shown: asked,
        mark: context.turn.mark(),
        trust: None,
        via: crate::boss::person::Via::desk(&context.turn.place),
        files: &[],
        unseen: None,
        spoken: false,
        origin: None,
    };
    let given = crate::boss::person::given(
        &crew.state,
        &overseer,
        &channel.id.to_string(),
        PERSON,
        &context,
        words,
    )
    .await;
    assert_eq!(given, Some(Ok(())), "main's to take");
    assert!(listed().await, "the person wrote in it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retired_channels_thread_is_listed_once_the_person_writes_in_it_postgres() {
    with_stores(a_retired_channels_thread_is_listed_once_the_person_writes_in_it).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retired_channels_thread_is_listed_once_the_person_writes_in_it_memory() {
    with_test_pool(workforce_desk::store::build_pool, |pool| {
        a_retired_channels_thread_is_listed_once_the_person_writes_in_it(
            pool,
            Arc::new(crate::boss::store::MemoryBossStore::default()),
        )
    })
    .await;
}

/// The item id in what `crew.ask_person` said.
pub(super) fn item_of(said: &Value) -> Uuid {
    let said = said["said"].as_str().unwrap();
    let id = said
        .split("item ")
        .nth(1)
        .and_then(|rest| rest.get(..36))
        .unwrap_or_else(|| panic!("no item in {said}"));
    id.parse().unwrap()
}

/// A card is its boss's owner's to settle, however many people speak with
/// the boss and whoever spoke last; no one's when it, or its owner, isn't
/// here.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_is_its_bosss_owners() {
    use workforce_common::settings::OwnerType;
    use workforce_desk::crew::{Card, Crew as _};
    const SOMEONE: &str = "person-2";
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("full", "")).await;
        for person in [PERSON, SOMEONE] {
            let dm = b
                .overseer
                .sessions
                .get_or_create(DESK_CHANNEL, person, "desk")
                .unwrap();
            b.overseer.sessions.save(&dm).unwrap();
        }
        let asked = Card::Item(item_of(
            &b.call(
                "crew.ask_person",
                json!({ "text": "Ship it today?", "kind": "ask" }),
            )
            .await
            .unwrap(),
        ));
        assert!(
            !b.crew.is_theirs(asked, PERSON).await,
            "a boss no one owns has cards for administrators alone"
        );
        *b.overseer.owner_override.write() = Some((Some(PERSON.into()), OwnerType::User));
        assert!(b.crew.is_theirs(asked, PERSON).await);
        assert!(
            !b.crew.is_theirs(asked, SOMEONE).await,
            "speaking with the boss last doesn't make its cards theirs"
        );
        for gone in [Card::Item(Uuid::new_v4()), Card::Decision(Uuid::new_v4())] {
            assert!(!b.crew.is_theirs(gone, PERSON).await, "{gone:?}");
        }
    })
    .await;
}

/// What the boss asks the person at Act fully is asked, with no reason it
/// can't decide; their answer, a drop or a Done comes back to it as a
/// notice, never a turn of its own in the DM.
#[tokio::test(flavor = "multi_thread")]
async fn the_persons_answer_drop_and_done_come_back_to_the_conversation_as_notices() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("full", "nudge = true")).await;
        let dm = b
            .overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        b.overseer.sessions.save(&dm).unwrap();
        let ask = |text: &'static str, kind: &'static str| {
            b.call("crew.ask_person", json!({ "text": text, "kind": kind }))
        };
        let asked = item_of(&ask("Ship the billing fix today?", "ask").await.unwrap());
        let dropped = item_of(&ask("Rename the staging bucket?", "ask").await.unwrap());
        let todo = item_of(&ask("Plug in the YubiKey.", "todo").await.unwrap());

        assert_eq!(
            b.crew.answer_item(asked, "Yes, ship it").await.unwrap(),
            "Answered."
        );
        b.crew.drop_item(dropped).await.unwrap();
        b.crew.done_item(todo).await.unwrap();

        let notices = b.notices().await;
        let of = |id: Uuid, how: &str| {
            notices
                .iter()
                .find(|n| n.dedupe.starts_with(&format!("item:{id}:{how}")))
                .unwrap_or_else(|| panic!("no {how} notice in {notices:?}"))
        };
        assert!(of(asked, "answered").text.contains("Yes, ship it"));
        assert!(of(dropped, "dropped")
            .text
            .contains("Rename the staging bucket?"));
        assert!(of(todo, "done").text.contains("Plug in the YubiKey."));
        assert!(notices
            .iter()
            .all(|n| n.kind == NoticeKind::PersonElsewhere));
        for id in [asked, dropped, todo] {
            assert!(
                b.d.store()
                    .open_item(id)
                    .await
                    .unwrap()
                    .is_none_or(|i| i.closed_at.is_some()),
                "item {id} is closed"
            );
        }
        let dm = b.overseer.sessions.get(&dm.id).unwrap().unwrap();
        assert!(
            dm.messages
                .iter()
                .all(|m| m.desk.as_ref().is_some_and(|d| d.delivery.is_some())),
            "only Desk's cards are in the DM, and no turn ran there: {:?}",
            dm.messages
        );
    })
    .await;
}

/// A form of five questions is one card, with every question's options at
/// Act fully, and one item of Needs you; the person's answers to it come
/// back as one notice naming every question (DW-1302 §5).
#[tokio::test(flavor = "multi_thread")]
async fn a_form_of_five_questions_is_one_card_and_its_answers_come_back_as_one_notice() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("full", "nudge = true")).await;
        let dm = b
            .overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        b.overseer.sessions.save(&dm).unwrap();
        let keys = ["region", "name", "owner", "extras", "start"];
        let asked = item_of(
            &b.call(
                "crew.ask_person",
                json!({
                    "text": "A few details before I set up the export.",
                    "question": "Five details for the new export.",
                    "questions": [
                        { "key": "region", "question": "Which region?", "options": ["EU", "US"] },
                        { "key": "name", "question": "What is it called?" },
                        { "key": "owner", "question": "Who owns it?" },
                        { "key": "extras", "question": "Which extras?", "options": ["Backups", "Alerts"], "multi": true },
                        { "key": "start", "question": "When does it start?", "options": ["Now", "Monday"] },
                    ],
                }),
            )
            .await
            .unwrap(),
        );

        let listed = b.crew.needs_listed().await.unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].id, asked);
        let listed_keys: Vec<&str> = listed[0].questions.iter().map(|q| q.key.as_str()).collect();
        assert_eq!(listed_keys, keys);
        assert_eq!(listed[0].questions[0].options, ["EU", "US"]);
        let card = eventually("the form's card", async || {
            let rows = b.overseer.sessions.get(&dm.id).unwrap()?.messages;
            let ids: Vec<String> = rows.iter().map(|m| m.id.clone()).collect();
            let extras = b.d.store().extras(&ids).await.unwrap();
            let cards: Vec<_> = extras
                .into_values()
                .filter_map(|e| e.item)
                .filter(|i| i.item_id == asked.to_string())
                .collect();
            (!cards.is_empty()).then_some(cards)
        })
        .await;
        assert_eq!(card.len(), 1, "one card: {card:?}");
        assert_eq!(card[0].questions, listed[0].questions);
        assert!(card[0].questions[3].multi);

        // Long answers, together past what a notice's key could hold.
        let given: Vec<workforce_desk::questions::Given> = serde_json::from_value(json!([
            { "key": "region", "answer": "EU" },
            { "key": "name", "answer": "Nightly export of every ledger. ".repeat(30) },
            { "key": "owner", "answer": "The data team, with finance. ".repeat(30) },
            { "key": "extras", "answer": ["Backups", "Alerts"] },
            { "key": "start", "answer": "Monday" },
        ]))
        .unwrap();
        let item = b.d.store().open_item(asked).await.unwrap().unwrap();
        let said = workforce_desk::questions::answered(&item.layout.questions, &given).unwrap();
        assert_eq!(b.crew.answer_item(asked, &said).await.unwrap(), "Answered.");

        let notices = b.notices().await;
        let answered: Vec<_> = notices
            .iter()
            .filter(|n| n.dedupe.starts_with(&format!("item:{asked}:answered")))
            .collect();
        assert_eq!(answered.len(), 1, "{notices:?}");
        for line in [
            "region: EU",
            "name: Nightly export of every ledger.",
            "owner: The data team, with finance.",
            "extras: Backups, Alerts",
            "start: Monday",
        ] {
            assert!(answered[0].text.contains(line), "{line}: {}", answered[0].text);
        }
        let read = b.d.store().open_item(asked).await.unwrap().unwrap().form();
        assert_eq!(read[0].answer.as_deref(), Some("EU"));
        assert_eq!(read[4].answer.as_deref(), Some("Monday"));
    })
    .await;
}

/// A plain ask asked again as a form is the same item, and its card in the
/// DM, posted plain, is the form now.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_ask_asked_again_as_a_form_shows_the_form_on_its_card() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("full", "nudge = true")).await;
        let dm = b
            .overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        b.overseer.sessions.save(&dm).unwrap();
        let text = "Where should the new export run?";
        let asked = item_of(
            &b.call(
                "crew.ask_person",
                json!({ "text": text, "options": ["EU", "US"] }),
            )
            .await
            .unwrap(),
        );
        let card = || async {
            let rows = b.overseer.sessions.get(&dm.id).unwrap()?.messages;
            let ids: Vec<String> = rows.iter().map(|m| m.id.clone()).collect();
            b.d.store()
                .extras(&ids)
                .await
                .unwrap()
                .into_values()
                .filter_map(|e| e.item)
                .find(|i| i.item_id == asked.to_string())
        };
        let plain = eventually("the plain card", async || card().await).await;
        assert!(plain.questions.is_empty());

        let again = b
            .call(
                "crew.ask_person",
                json!({ "text": text, "questions": [
                    { "key": "region", "question": "Which region?", "options": ["EU", "US"] },
                    { "key": "when", "question": "From when?" },
                ] }),
            )
            .await
            .unwrap();
        assert!(again.to_string().contains("already asked"), "{again}");
        let formed = card().await.expect("its card");
        let keys: Vec<&str> = formed.questions.iter().map(|q| q.key.as_str()).collect();
        assert_eq!(keys, ["region", "when"]);
        assert_eq!(b.crew.needs_listed().await.unwrap()[0].questions.len(), 2);
    })
    .await;
}

/// With two people's conversations with the boss on this hub, Desk can't
/// tell whose an answer on its buttons is: it is told to neither, and the
/// item stays open to say it in the DM.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_goes_to_no_conversation_when_two_people_have_one_with_the_boss() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("full", "nudge = true")).await;
        let asked = item_of(
            &b.call(
                "crew.ask_person",
                json!({ "text": "Ship the billing fix today?", "kind": "ask" }),
            )
            .await
            .unwrap(),
        );
        b.store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "sam"))
            .await
            .unwrap();

        let refused = b.crew.answer_item(asked, "Yes, ship it").await.unwrap_err();
        assert!(
            matches!(&refused, workforce_desk::crew::ItemRefused::Cant(why) if why.contains("more than one person")),
            "{refused:?}"
        );
        assert!(b.notices().await.is_empty(), "told to no one");
        let item = b.d.store().open_item(asked).await.unwrap().unwrap();
        assert!(item.closed_at.is_none(), "still open: {item:?}");
    })
    .await;
}

/// A thread beside the person's conversation is no second conversation of
/// theirs: an answer on Desk's buttons is still told to main.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_goes_to_main_while_a_thread_runs_beside_it() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("full", "nudge = true")).await;
        let asked = item_of(
            &b.call(
                "crew.ask_person",
                json!({ "text": "Ship the billing fix today?", "kind": "ask" }),
            )
            .await
            .unwrap(),
        );
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        b.store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();

        assert_eq!(
            b.crew.answer_item(asked, "Yes, ship it").await.unwrap(),
            "Answered."
        );
        let notices = b.notices().await;
        assert!(
            notices
                .iter()
                .any(|n| n.dedupe.starts_with(&format!("item:{asked}:answered"))),
            "{notices:?}"
        );
    })
    .await;
}

/// DW-1302: an answer, a drop or a Done on Desk's buttons goes to Watch
/// only when Watch asked it; main's ask about a session Watch drives is
/// main's to hear.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_goes_to_watch_only_when_watch_asked_it() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("full", "nudge = true")).await;
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        let ask = |text: &'static str, kind: &'static str| {
            b.call(
                "crew.ask_person",
                json!({ "text": text, "kind": kind, "session_id": s.id }),
            )
        };
        let mains = item_of(&ask("Ship the billing fix today?", "ask").await.unwrap());
        let watchs = item_of(&ask("Restart the docs session?", "ask").await.unwrap());
        let todo = item_of(&ask("Plug in the YubiKey.", "todo").await.unwrap());
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let watch = b
            .store
            .ensure_watch(Uuid::new_v4(), &main, "watch-row")
            .await
            .unwrap();
        b.store
            .charge(&s.id.to_string(), watch.id, main.id)
            .await
            .unwrap();
        crate::boss::channels::asked(b.store.as_ref(), &watch, watchs)
            .await
            .unwrap();

        b.crew.answer_item(mains, "Yes, ship it").await.unwrap();
        b.crew.answer_item(watchs, "Yes, restart it").await.unwrap();
        b.crew.done_item(todo).await.unwrap();

        let of = |notices: &[NewNotice], id: Uuid| {
            notices
                .iter()
                .any(|n| n.dedupe.starts_with(&format!("item:{id}:")))
        };
        let in_main = b.notices().await;
        let in_watch = b.pending_in(watch.id).await;
        assert!(of(&in_main, mains) && of(&in_main, todo), "{in_main:?}");
        assert!(of(&in_watch, watchs), "{in_watch:?}");
        assert!(
            !of(&in_watch, mains) && !of(&in_watch, todo),
            "{in_watch:?}"
        );
    })
    .await;
}

/// DW-1302: Watch's words in the turn given the person's answer on its own
/// card answer them, as their words in the DM are: they go at once, never
/// held for the roundup.
#[tokio::test(flavor = "multi_thread")]
async fn watch_s_reply_to_an_answer_on_its_own_card_goes_at_once() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("full", "nudge = true")).await;
        b.open_dm();
        let asked = item_of(
            &b.call(
                "crew.ask_person",
                json!({ "text": "Restart the docs session?", "kind": "ask" }),
            )
            .await
            .unwrap(),
        );
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let watch = b
            .store
            .ensure_watch(Uuid::new_v4(), &main, "watch-row")
            .await
            .unwrap();
        crate::boss::channels::asked(b.store.as_ref(), &watch, asked)
            .await
            .unwrap();
        b.crew.answer_item(asked, "Yes, restart it").await.unwrap();
        b.store.begin_turn(watch.id).await.unwrap();
        let watch = b.store.conversation(watch.id).await.unwrap().unwrap();
        let answer = b.store.pending(watch.id, 10).await.unwrap();
        let seqs: Vec<i64> = answer.iter().map(|n| n.seq).collect();
        assert_eq!(seqs.len(), 1, "{answer:?}");
        b.store
            .give(watch.id, &seqs, &watch.latest_turn())
            .await
            .unwrap();

        let tell = b.overseer.tools.get("crew.tell_person").unwrap();
        let told = workforce_agent::runner::CURRENT_SESSION_ID
            .scope(
                watch.id.to_string(),
                tell.execute(json!({ "text": "Restarting it now.", "kind": "progress" })),
            )
            .await
            .unwrap();
        assert!(told.success, "{:?}", told.error);
        let said = told.output["told"].as_str().unwrap_or_default().to_string();
        assert!(said.starts_with("Told the person"), "{said}");
        assert!(b.store.held(watch.id).await.unwrap().is_empty());
    })
    .await;
}

/// The person's "go on" in their DM lifts the pause their limit put on the
/// boss's conversation, once: the same message sent again lifts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_persons_go_on_in_the_dm_lifts_a_limits_pause_once() {
    use crate::boss::person::{given, Via, Words};
    use crate::boss::store::PauseWhy;

    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let raw = pool.clone();
        let (overseer, crew, _d, _llm) = overseeing_conversing(
            dir.path(),
            pool,
            &conversing("act", "nudge = true"),
            Arc::clone(&store),
        )
        .await;
        crate::boss::limit::desk::install(&crew, Arc::clone(&store));
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let c = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        assert_eq!(c.id.to_string(), dm.id, "the DM is the conversation");
        let message = Uuid::new_v4();
        let turn = crate::turn_loop::tests::dm_turn(message);
        let go_on = || {
            given(
                &crew.state,
                &overseer,
                &dm.id,
                PERSON,
                &turn,
                Words {
                    id: message.to_string(),
                    text: "Go on.",
                    shown: "Go on.",
                    mark: turn.turn.mark(),
                    trust: None,
                    via: Via::Desk,
                    files: &[],
                    unseen: None,
                    spoken: false,
                    origin: None,
                },
            )
        };
        let backs = || async {
            raw.get()
                .await
                .unwrap()
                .query_one(
                    "SELECT count(*) FROM boss.inbox \
                     WHERE conversation = $1 AND dedupe LIKE 'limit-back:%'",
                    &[&c.id],
                )
                .await
                .unwrap()
                .get::<_, i64>(0)
        };
        let paused = || async {
            store
                .conversation(c.id)
                .await
                .unwrap()
                .unwrap()
                .pause
                .map(|p| p.why)
        };

        store.pause(c.id, PauseWhy::Limit, None).await.unwrap();
        assert_eq!(go_on().await, Some(Ok(())));
        assert_eq!(paused().await, None, "lifted");
        assert_eq!(backs().await, 1, "told it's back");

        store.pause(c.id, PauseWhy::Limit, None).await.unwrap();
        assert_eq!(go_on().await, Some(Ok(())));
        assert_eq!(
            paused().await,
            Some(PauseWhy::Limit),
            "sent again, it lifts nothing"
        );
        assert_eq!(backs().await, 1, "back once");
    })
    .await;
}

/// Desk's banner over the boss's conversations, and its Floor's work list
/// and watches, asked with real tokens: a person reads and resumes their
/// own alone, by their sign-in or a device paired to them; the hub's own
/// token is no one, and no id but a holding session's is said.
#[tokio::test(flavor = "multi_thread")]
async fn the_banner_and_the_floor_read_only_the_callers_own_conversations() {
    use crate::boss::store::{
        Holder, ItemKind, ItemState, Opened, PauseWhy, Watch, WatchKind, WorkItem,
    };
    use crate::remote_mcp::testing::{fixture_with_devices, pair_device};
    use workforce_identity::store::IdentityStore;
    use workforce_identity::types::{Identity, IdentityRole};

    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _, _llm) = overseeing_conversing_unswept(
            dir.path(),
            pool,
            &conversing("act", "nudge = true"),
            Arc::clone(&store),
        )
        .await;
        let (fx, devices) = fixture_with_devices(false);
        let mut ann = Identity::new("Ann", IdentityRole::Member);
        let bob = Identity::new("Bob", IdentityRole::Member);
        fx.identities.create(&ann).unwrap();
        fx.identities.create(&bob).unwrap();
        overseer
            .sessions
            .get_or_create(DESK_CHANNEL, &ann.id.to_string(), "desk")
            .unwrap();
        let (_, ann_desk) = pair_device(&fx, &devices, &mut ann, "Ann's Mac");
        let jwt = crate::jwt::JwtConfig::new("a-test-secret-of-at-least-32-bytes!!".into(), 3600)
            .unwrap();
        let state = Arc::new(GatewayState {
            jwt_config: Some(jwt.clone()),
            ..Arc::try_unwrap(fx.state)
                .ok()
                .expect("the fixture's only handle")
        });
        let sign_in = |who: &Identity| {
            crate::jwt::generate_token_with_identity(
                &jwt,
                &who.display_name,
                who.role,
                Some(who.id.to_string()),
            )
            .unwrap()
        };
        let (ann_jwt, bob_jwt) = (sign_in(&ann), sign_in(&bob));
        let hub_token = state.auth_token.clone();
        let app = crate::boss::state::routes(Arc::clone(&state), Some(Arc::clone(&crew)));
        let send =
            |method: &'static str, path: String, bearer: Option<String>, body: Option<Value>| {
                let app = app.clone();
                async move {
                    let mut req = Request::builder().method(method).uri(path);
                    if let Some(b) = bearer {
                        req = req.header("authorization", format!("Bearer {b}"));
                    }
                    let body = match body {
                        Some(json) => {
                            req = req.header("content-type", "application/json");
                            Body::from(json.to_string())
                        }
                        None => Body::empty(),
                    };
                    let res = app.oneshot(req.body(body).unwrap()).await.unwrap();
                    let status = res.status();
                    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    (
                        status,
                        serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
                    )
                }
            };
        let ask = |method: &'static str, path: String, bearer: Option<String>| {
            send(method, path, bearer, None)
        };
        let state_path = || "/api/desk/boss/desk/state".to_string();
        let resume_path = || "/api/desk/boss/desk/resume".to_string();
        let work_path = || "/api/desk/boss/desk/work".to_string();
        let updates_path = || "/api/desk/boss/desk/updates".to_string();

        let anns = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", ann.id.to_string()))
            .await
            .unwrap();
        let bobs = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", bob.id.to_string()))
            .await
            .unwrap();
        store.pause(anns.id, PauseWhy::Stop, None).await.unwrap();
        store.pause(bobs.id, PauseWhy::Stop, None).await.unwrap();

        for bearer in [Some(hub_token), Some("wfp_not-a-device".to_string()), None] {
            let (status, _) = ask("GET", state_path(), bearer.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{bearer:?} reads");
            let (status, _) = ask("POST", resume_path(), bearer.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{bearer:?} resumes");
            let (status, _) = ask("GET", work_path(), bearer.clone()).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{bearer:?} reads the work"
            );
            let (status, _) = ask(
                "POST",
                "/api/desk/boss/desk/updates/roundup".into(),
                bearer.clone(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{bearer:?} asks for a roundup"
            );
            let (status, _) = ask("GET", updates_path(), bearer.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{bearer:?} reads updates");
            let (status, _) = send(
                "PUT",
                updates_path(),
                bearer.clone(),
                Some(json!({ "preset": "very_quiet" })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{bearer:?} changes updates"
            );
        }
        let (status, read) = ask("GET", updates_path(), Some(ann_jwt.clone())).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["store"], "config");
        assert_eq!(read["settings"]["needs_you"], "right_away");
        assert_eq!(read["options"], json!(crate::boss::updates::OPTIONS));
        for key in ["preset", "nextRoundup", "held", "quietNow"] {
            assert!(read.get(key).is_some(), "{key} in {read}");
        }
        let (status, read) = send(
            "PUT",
            updates_path(),
            Some(ann_desk.clone()),
            Some(json!({ "preset": "very_quiet", "roundup": "30m" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["preset"], Value::Null, "Custom");
        assert_eq!(read["settings"]["roundup"], "30m");
        assert_eq!(
            crew.oversight_of(&crew.overseer_named("desk").unwrap().0)
                .updates
                .cadence
                .roundup,
            workforce_common::oversight::RoundupEvery::Minutes(30),
            "kept in its config.toml"
        );
        let (status, read) = send(
            "PUT",
            updates_path(),
            Some(ann_jwt.clone()),
            Some(json!({ "roundup": "weekly" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{read}");
        assert_eq!(read["error"], "refused", "{read}");
        assert!(
            read["said"]
                .as_str()
                .is_some_and(|said| said.contains("How often the roundup comes")),
            "{read}"
        );
        for asked in [json!({ "roundup": "2h", "roundups": "1h" }), json!("quiet")] {
            let (status, read) = send(
                "PUT",
                updates_path(),
                Some(ann_jwt.clone()),
                Some(asked.clone()),
            )
            .await;
            assert_eq!(
                (status, read["error"].clone()),
                (StatusCode::BAD_REQUEST, json!("refused")),
                "{asked} {read}"
            );
        }
        let configured = || {
            crew.oversight_of(&crew.overseer_named("desk").unwrap().0)
                .updates
                .cadence
        };
        let before = configured();
        assert_eq!(
            before.roundup,
            workforce_common::oversight::RoundupEvery::Minutes(30),
            "nothing refused was kept"
        );
        for method in ["GET", "PUT"] {
            let (status, read) = send(
                method,
                updates_path(),
                Some(bob_jwt.clone()),
                Some(json!({ "preset": "as_it_happens" })),
            )
            .await;
            assert_eq!(
                (status, read["error"].clone()),
                (StatusCode::NOT_FOUND, json!("no_boss")),
                "Bob's {method}: the Desk's boss isn't his"
            );
        }
        assert_eq!(configured(), before, "Bob changes nothing of Ann's");
        let (status, read) = ask(
            "GET",
            "/api/desk/boss/nobody/updates".into(),
            Some(ann_jwt.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{read}");
        let (status, _) = ask(
            "GET",
            "/api/desk/boss/nobody/state".into(),
            Some(ann_jwt.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "no such boss");

        for bearer in [ann_jwt.clone(), ann_desk.clone()] {
            let (status, read) = ask(
                "POST",
                "/api/desk/boss/desk/updates/roundup".into(),
                Some(bearer.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{read}");
            assert!(
                read["nothing"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("Nothing new since ")),
                "Ann's alone, with nothing in it: {read}"
            );
            assert!(
                store.roundups(bobs.id, 5).await.unwrap().is_empty(),
                "Bob's is never asked"
            );
            let (status, read) = ask("GET", state_path(), Some(bearer)).await;
            assert_eq!(status, StatusCode::OK, "{read}");
            assert_eq!(read["runtime"], "conversation");
            let conversations = read["conversations"].as_array().unwrap();
            assert_eq!(conversations.len(), 1, "Ann's alone: {read}");
            assert_eq!(conversations[0]["paused"]["why"], "stop");
            let said = read.to_string();
            for id in [anns.id, bobs.id] {
                assert!(!said.contains(&id.to_string()), "no id in {said}");
                assert!(!said.contains(&id.simple().to_string()), "no id in {said}");
            }
        }

        let now = store.now().await.unwrap();
        let item = |conversation: Uuid, title: &str| WorkItem {
            title: title.into(),
            ..crate::boss::work::blank(Uuid::new_v4(), conversation, now, now)
        };
        let goal = WorkItem {
            kind: ItemKind::Goal,
            ..item(anns.id, "Ship the export")
        };
        let session = Uuid::new_v4();
        let held = WorkItem {
            parent: Some(goal.id),
            position: 1,
            state: ItemState::Doing,
            holder: Holder::Session(session),
            ticket: Some("ACM-3".into()),
            ..item(anns.id, "Build the CSV writer")
        };
        let finished = WorkItem {
            parent: Some(goal.id),
            state: ItemState::Done,
            evidence: Some("PR 12 merged".into()),
            done_at: Some(now),
            ..item(anns.id, "Agree the columns")
        };
        let dropped = WorkItem {
            state: ItemState::Dropped,
            ..item(anns.id, "Old idea")
        };
        for i in [
            &goal,
            &held,
            &finished,
            &dropped,
            &item(bobs.id, "Bob's own"),
        ] {
            store.add_item(i).await.unwrap();
        }
        let watch = Watch {
            id: Uuid::new_v4(),
            conversation: anns.id,
            kind: WatchKind::Pr,
            repo: Some("acme/web".into()),
            number: Some(12),
            run_id: Some(9_876_543),
            branch: None,
            until_merged: true,
            note: "Start the docs once it merges".into(),
            session: Some(session),
            item: Some(held.id),
            created_at: now,
            due_at: None,
            expires_at: now + chrono::Duration::hours(72),
            next_poll_at: now,
            polled_at: None,
            failures: 0,
            ended_at: None,
            outcome: None,
        };
        let ended = Watch {
            id: Uuid::new_v4(),
            number: Some(13),
            run_id: None,
            ..watch.clone()
        };
        let thread = store
            .ensure_child(Uuid::new_v4(), &anns, None, "row-1")
            .await
            .unwrap();
        let threads = Watch {
            id: Uuid::new_v4(),
            conversation: thread.id,
            number: Some(14),
            run_id: None,
            note: "Tell the thread once it merges".into(),
            ..watch.clone()
        };
        for w in [&watch, &ended, &threads] {
            assert!(matches!(
                store.open_watch(w, 50).await.unwrap(),
                Opened::New(_)
            ));
        }
        assert!(store
            .cancel_watch(anns.id, ended.id, "not needed")
            .await
            .unwrap());
        for bearer in [ann_jwt.clone(), ann_desk.clone()] {
            let (status, read) = ask("GET", work_path(), Some(bearer)).await;
            assert_eq!(status, StatusCode::OK, "{read}");
            assert_eq!(read["runtime"], "conversation");
            assert_eq!(
                read["conversations"],
                json!([{
                    "scope": "main",
                    "work": [{
                        "kind": "goal", "title": "Ship the export", "detail": "",
                        "state": "open", "holder": { "kind": "boss" },
                        "ticket": null, "pr": null, "waitsOn": null, "dueAt": null,
                        "evidence": null,
                        "children": [
                            {
                                "kind": "task", "title": "Agree the columns", "detail": "",
                                "state": "done", "holder": { "kind": "boss" },
                                "ticket": null, "pr": null, "waitsOn": null, "dueAt": null,
                                "evidence": "PR 12 merged", "children": []
                            },
                            {
                                "kind": "task", "title": "Build the CSV writer", "detail": "",
                                "state": "doing",
                                "holder": { "kind": "session", "session": session },
                                "ticket": "ACM-3", "pr": null, "waitsOn": null, "dueAt": null,
                                "evidence": null, "children": []
                            }
                        ]
                    }],
                    "moreWork": 0,
                    "watches": [{
                        "kind": "pr", "repo": "acme/web", "number": 12, "branch": null,
                        "untilMerged": true, "note": "Start the docs once it merges",
                        "dueAt": null, "expiresAt": watch.expires_at, "failures": 0
                    }, {
                        "kind": "pr", "repo": "acme/web", "number": 14, "branch": null,
                        "untilMerged": true, "note": "Tell the thread once it merges",
                        "dueAt": null, "expiresAt": watch.expires_at, "failures": 0
                    }]
                }]),
                "Ann's open work, its latest closed under an open goal, and her and her thread's open watches: {read}"
            );
            let said = read.to_string();
            for id in [anns.id, bobs.id, goal.id, held.id, watch.id, ended.id, threads.id] {
                assert!(!said.contains(&id.to_string()), "no id in {said}");
                assert!(!said.contains(&id.simple().to_string()), "no id in {said}");
            }
            assert!(!said.contains("9876543"), "no run id in {said}");
        }
        let (_, bobs_read) = ask("GET", work_path(), Some(bob_jwt.clone())).await;
        assert_eq!(
            bobs_read["conversations"][0]["work"][0]["title"],
            "Bob's own"
        );
        assert_eq!(bobs_read["conversations"][0]["watches"], json!([]));

        let (status, resumed) = ask("POST", resume_path(), Some(ann_desk.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            resumed,
            json!({ "resumed": [{ "scope": "main", "why": "stop" }], "stays": [] })
        );
        let pause = |id: Uuid| {
            let store = Arc::clone(&store);
            async move {
                store
                    .conversation(id)
                    .await
                    .unwrap()
                    .unwrap()
                    .pause
                    .map(|p| p.why)
            }
        };
        assert_eq!(pause(anns.id).await, None);
        assert_eq!(
            pause(bobs.id).await,
            Some(PauseWhy::Stop),
            "never another's"
        );

        store.stop_person(&anns.key.person, true).await.unwrap();
        let (_, resumed) = ask("POST", resume_path(), Some(ann_jwt.clone())).await;
        assert_eq!(
            resumed,
            json!({ "resumed": [], "stays": [{
                "scope": "main",
                "said": "It stays paused: you stopped all of Desk's work. Let it go on again to bring it back.",
            }] })
        );
        assert_eq!(pause(anns.id).await, Some(PauseWhy::GlobalStop));
        store.stop_person(&anns.key.person, false).await.unwrap();
        store
            .pause(
                anns.id,
                PauseWhy::Failing,
                Some(Utc::now() + chrono::Duration::hours(1)),
            )
            .await
            .unwrap();
        let (_, resumed) = ask("POST", resume_path(), Some(ann_desk)).await;
        assert_eq!(
            resumed,
            json!({ "resumed": [{ "scope": "main", "why": "failing" }], "stays": [] })
        );

        let (status, read) = ask("GET", state_path(), Some(bob_jwt)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read["conversations"].as_array().unwrap().len(), 1);
        assert_eq!(read["conversations"][0]["paused"]["why"], "stop");
    })
    .await;
}
