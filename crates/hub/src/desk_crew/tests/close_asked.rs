//! A close the person asked their boss for happens (DW-868): the boss
//! tried five times to close a session the person asked it to clean up,
//! refused each time for what only its own judgement holds a session for
//! (a turn that ended minutes ago, a question to the person they had
//! already answered, a hold on their directive), then told them to close
//! it by hand.
//!
//! - Asked by the person, a session closes and leaves the sidebar whatever
//!   its own close would wait for, and whoever runs it, and what it waited
//!   on them for closes with it; work in its folder stays there, said.
//! - Mid-turn, it closes at once; in a tool call, by itself once that call
//!   ends, or once the wait for it is over whatever it runs, unless the
//!   person typed into it since.
//! - Below Act, the person's ask in the words the boss's turn was given
//!   closes it all the same; the boss's word alone that they asked doesn't.
//! - With no names, a cleanup the boss's word alone asked for closes every
//!   session it still has, those in a tool call once it ends; one the
//!   person asked for in their words closes and removes every session at
//!   rest, whoever started it, the closed ones among them, and leaves only
//!   what asks them something or is mid-turn in a session the boss doesn't
//!   run, each named with why.
//! - The boss settles a question the person answered anywhere, and the
//!   session no longer shows waiting on them.

use super::conversing::{conversing, heard, with_stores, Boss};
use super::*;
use uuid::Uuid;
use workforce_desk::charge::How;
use workforce_desk::close_asked_store::CloseAsked;
use workforce_desk::crew::{Party, Suggestion, SuggestionState};
use workforce_desk::hold_store::{Hold, Until};
use workforce_desk::model::{SessionState, SessionView};
use workforce_desk::open_item::{NewItem, OpenKind};

/// A session the boss started, its turn just ended.
async fn rested(b: &Boss, base: &Path, name: &str) -> SessionView {
    rested_in(b, base, base, name, Some(How::Started)).await
}

/// A session in `cwd` the boss came to run `how` (none: it never ran it),
/// its turn just ended.
async fn rested_in(b: &Boss, base: &Path, cwd: &Path, name: &str, how: Option<How>) -> SessionView {
    let s = new_session(&b.d, cwd, name).await;
    let url = hook_url(base, s.id).await;
    hook(
        &url,
        json!({"hook_event_name": "SessionStart", "session_id": format!("cc-{name}")}),
    )
    .await;
    if let Some(how) = how {
        let boss = Party::manager("desk", &super::super::name_of(&b.overseer));
        b.d.take_on(s.id, &boss, how, &Default::default(), &By::you())
            .await
            .unwrap();
    }
    hook(
        &url,
        json!({"hook_event_name": "Stop", "last_assistant_message": "Shipped it."}),
    )
    .await;
    eventually("its turn to end", async || {
        b.d.view(s.id)
            .ok()
            .filter(|v| v.state == SessionState::Done)
    })
    .await
}

/// `s`, its next turn under way.
async fn prompted(b: &Boss, base: &Path, s: &SessionView) {
    hook(
        &hook_url(base, s.id).await,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": "one more check"}),
    )
    .await;
    eventually("its turn to start", async || {
        b.d.view(s.id)
            .ok()
            .filter(|v| v.state == SessionState::Working)
    })
    .await;
}

/// `s`, its next turn under way and in a tool call.
async fn working(b: &Boss, base: &Path, s: &SessionView) {
    prompted(b, base, s).await;
    in_a_tool_call(b, base, s).await;
}

/// `s` in a tool call, with nothing the person typed into it.
async fn in_a_tool_call(b: &Boss, base: &Path, s: &SessionView) {
    hook(
        &hook_url(base, s.id).await,
        json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
            "tool_input": {"command": "cargo test"}}),
    )
    .await;
    eventually("its tool call to start", async || {
        b.d.view(s.id).ok().filter(|v| v.current_tool.is_some())
    })
    .await;
}

fn close(s: &SessionView, person_asked: bool) -> Value {
    json!({ "action": "close", "session_id": s.id.to_string(), "person_asked": person_asked,
        "reason": "The person asked to clean up the sessions." })
}

async fn closed(d: &Desk, id: Uuid) {
    eventually("it closed", async || {
        d.view(id)
            .map_or(true, |v| v.state == SessionState::Closed)
            .then_some(())
    })
    .await;
}

/// Every close kept for a tool call's end taken, as the crew's own look
/// takes them.
async fn taken(d: &Desk) {
    eventually("the kept closes to be taken", async || {
        d.store()
            .close_asked_all()
            .await
            .unwrap()
            .is_empty()
            .then_some(())
    })
    .await;
}

fn is_open(d: &Desk, id: Uuid) -> bool {
    d.view(id).is_ok_and(|v| v.state != SessionState::Closed)
}

/// A session in `base` the person started, stopped before its CLI said
/// which conversation it is: nothing of its engine's to resume.
async fn stopped_unheard(b: &Boss, base: &Path, name: &str) -> SessionView {
    let s = new_session(&b.d, base, name).await;
    b.d.stop(s.id, None).unwrap();
    eventually("it to stop", async || {
        b.d.view(s.id).ok().filter(|v| !v.live)
    })
    .await
}

/// A question to the person about `s`, still open.
async fn asked_of_person(d: &Desk, s: &SessionView) -> workforce_desk::open_item::OpenItem {
    d.store()
        .item_open(&NewItem::ask(
            "desk",
            OpenKind::Ask,
            Some(s.id),
            "Which Metabase key should it use?",
        ))
        .await
        .unwrap();
    d.store()
        .items_not_closed(Some("desk"))
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.session == Some(s.id))
        .unwrap()
}

async fn boss(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    store: Arc<dyn crate::boss::BossStore>,
) -> Boss {
    let b = Boss::new(dir, pool, store, &conversing("full", "")).await;
    b.d.boss_bounds_with(workforce_desk::charge::Bounds {
        home: dir.to_path_buf(),
        ..Default::default()
    });
    b
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_a_session_whose_turn_just_ended_closes() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;

        let own = b.call("crew.control", close(&s, false)).await.unwrap_err();
        assert!(own.contains("rested"), "{own}");
        assert!(own.contains("person_asked: true"), "{own}");
        assert!(is_open(&b.d, s.id));

        let asked = b.call("crew.control", close(&s, true)).await;
        assert!(asked.is_ok(), "{asked:?}");
        closed(&b.d, s.id).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_a_session_waiting_on_an_answered_question_closes_and_the_question_with_it(
) {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        *b.crew.close_settle.lock() = chrono::Duration::zero();
        let s = rested(&b, &base, "metrics").await;
        let question = asked_of_person(&b.d, &s).await;

        let own = b.call("crew.control", close(&s, false)).await.unwrap_err();
        assert!(own.contains("waits on the person"), "{own}");
        assert!(is_open(&b.d, s.id));

        b.call("crew.control", close(&s, true)).await.unwrap();
        closed(&b.d, s.id).await;
        let open = b.d.store().items_not_closed(Some("desk")).await.unwrap();
        assert!(!open.iter().any(|i| i.id == question.id), "{open:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_a_session_held_on_their_directive_closes_and_its_hold_ends() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        *b.crew.close_settle.lock() = chrono::Duration::zero();
        let s = rested(&b, &base, "metrics").await;
        let question = asked_of_person(&b.d, &s).await;
        let directive =
            b.d.store()
                .directive_own(&question.owner, "main", "Releases need my OK")
                .await
                .unwrap()
                .unwrap();
        b.d.store()
            .hold_put(&Hold {
                session: s.id,
                boss: "desk".into(),
                owner: question.owner.clone(),
                directive_id: directive.id,
                question: question.id,
                until: Until::Condition("CI green at the head".into()),
            })
            .await
            .unwrap();

        let own = b.call("crew.control", close(&s, false)).await.unwrap_err();
        assert!(own.contains("held on the person's directive"), "{own}");
        assert!(is_open(&b.d, s.id));

        b.call("crew.control", close(&s, true)).await.unwrap();
        closed(&b.d, s.id).await;
        assert_eq!(b.d.store().hold_of(s.id).await.unwrap(), None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_mid_turn_a_session_closes_at_once() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        prompted(&b, &base, &s).await;

        b.call("crew.control", close(&s, true)).await.unwrap();
        closed(&b.d, s.id).await;
        assert!(b.d.store().close_asked_all().await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_in_a_tool_call_a_session_closes_by_itself_once_the_call_ends() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        working(&b, &base, &s).await;

        let r = b
            .call(
                "crew.control",
                json!({ "action": "close", "session_ids": [s.id.to_string()], "person_asked": true,
                    "reason": "The person asked to close it." }),
            )
            .await
            .unwrap();
        let said = r["done"][0].as_str().unwrap_or_default();
        assert!(said.contains("as soon as that call ends"), "{r}");
        assert_eq!(b.d.view(s.id).unwrap().state, SessionState::Working);
        let kept = b.d.store().close_asked_all().await.unwrap();
        assert_eq!(kept.iter().map(|k| k.session).collect::<Vec<_>>(), [s.id]);

        hook(
            &hook_url(&base, s.id).await,
            json!({"hook_event_name": "PostToolUse", "tool_name": "Bash",
                "tool_input": {"command": "cargo test"}, "tool_response": "ok"}),
        )
        .await;
        closed(&b.d, s.id).await;
        assert!(b.d.store().close_asked_all().await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn below_act_the_persons_own_ask_closes_a_session_and_the_bosss_word_alone_doesnt() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = Boss::new(&base, pool, store, &conversing("watch", "")).await;
        let s = new_session(&b.d, &base, "metrics").await;

        let claimed = b.call("crew.control", close(&s, true)).await;
        assert!(claimed.is_err(), "{claimed:?}");
        assert!(is_open(&b.d, s.id));

        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        heard(&b.store, &c, "dm:m1", "Close the metrics session.").await;
        b.call("crew.control", close(&s, true)).await.unwrap();
        closed(&b.d, s.id).await;
    })
    .await;
}

/// Acme's sessions are its own boss's, out of the main boss's reach. The
/// person's ask in their own words closes one all the same; the main
/// boss's word alone that they asked, its own close, and anything else it
/// would do to it stay refused, before and after.
#[tokio::test(flavor = "multi_thread")]
async fn the_persons_close_reaches_a_session_in_another_bosss_group_and_nothing_else_does() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = new_session(&b.d, &base, "acme-web").await;
        b.d.change_layout(|l| {
            l.create("acme", "Acme", &[workforce_desk::session_item(s.id)], None)
        })
        .await
        .unwrap();
        b.d.bound_groups_now(["acme".to_string()]);
        let id = s.id.to_string();
        let others = [
            ("crew.control", close(&s, false)),
            (
                "crew.send",
                json!({"session_id": id, "message": "Rebase.", "reason": "Behind main."}),
            ),
            (
                "crew.control",
                json!({"action": "interrupt", "session_id": id, "reason": "Stuck."}),
            ),
            (
                "crew.control",
                json!({"action": "stop", "session_id": id, "reason": "Done."}),
            ),
        ];

        let claimed = b.call("crew.control", close(&s, true)).await;
        assert!(claimed.is_err(), "{claimed:?}");
        for (tool, input) in &others {
            let refused = b.call(tool, input.clone()).await;
            assert!(refused.is_err(), "{tool}: {refused:?}");
        }
        assert!(is_open(&b.d, s.id));

        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        heard(&b.store, &c, "dm:m1", "Close acme-web.").await;
        for (tool, input) in &others {
            let refused = b.call(tool, input.clone()).await;
            assert!(refused.is_err(), "{tool}: {refused:?}");
        }
        assert!(is_open(&b.d, s.id));
        let asked = b.call("crew.control", close(&s, true)).await;
        assert!(asked.is_ok(), "{asked:?}");
        closed(&b.d, s.id).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cleanup_the_person_asked_for_closes_every_session_it_has() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let web = rested(&b, &base, "web").await;
        let api = rested(&b, &base, "api").await;
        let busy = rested(&b, &base, "busy").await;
        working(&b, &base, &busy).await;
        let theirs = new_session(&b.d, &base, "theirs").await;
        asked_of_person(&b.d, &api).await;
        b.crew.show_asks().await;
        assert!(b.d.view(api.id).unwrap().waits_on_you.is_some());

        let unasked = b
            .call(
                "crew.control",
                json!({ "action": "close", "reason": "Tidying up." }),
            )
            .await;
        assert!(unasked.is_err(), "{unasked:?}");

        let r = b
            .call(
                "crew.control",
                json!({ "action": "close", "person_asked": true,
                    "reason": "The person asked to clean up the sessions." }),
            )
            .await
            .unwrap();
        assert_eq!(r["done"].as_array().map(Vec::len), Some(3), "{r}");
        assert_eq!(r["not_done"].as_array().map(Vec::len), Some(0), "{r}");
        for s in [&web, &api] {
            closed(&b.d, s.id).await;
        }
        assert_eq!(b.d.view(busy.id).unwrap().state, SessionState::Working);
        let kept = b.d.store().close_asked_all().await.unwrap();
        assert_eq!(
            kept.iter().map(|k| k.session).collect::<Vec<_>>(),
            [busy.id]
        );
        assert!(is_open(&b.d, theirs.id));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_settles_a_question_the_person_answered_elsewhere() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        let question = asked_of_person(&b.d, &s).await;
        b.crew.show_asks().await;
        assert!(b.d.view(s.id).unwrap().waits_on_you.is_some());

        let open = b
            .call("crew.ask_person", json!({ "action": "open" }))
            .await
            .unwrap();
        assert!(
            open.as_str()
                .is_some_and(|o| o.contains(&question.id.to_string())),
            "{open}"
        );
        let settled = b
            .call(
                "crew.ask_person",
                json!({ "action": "settle", "item_id": question.id.to_string(),
                    "answer": "Use the read-only key." }),
            )
            .await;
        assert!(settled.is_ok(), "{settled:?}");
        let still = b.d.store().items_not_closed(Some("desk")).await.unwrap();
        assert!(!still.iter().any(|i| i.id == question.id), "{still:?}");
        assert_eq!(
            b.d.view(s.id).unwrap().waits_on_you,
            None,
            "no longer waiting on them"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_a_session_the_boss_took_on_or_never_ran_closes() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let taken = rested_in(&b, &base, &base, "taken", Some(How::Taken)).await;
        let theirs = rested_in(&b, &base, &base, "theirs", None).await;

        for s in [&taken, &theirs] {
            let asked = b.call("crew.control", close(s, true)).await;
            assert!(asked.is_ok(), "{}: {asked:?}", s.name);
            closed(&b.d, s.id).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_a_session_with_work_in_its_folder_leaves_the_sidebar_and_its_work_is_said(
) {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let dirty = base.join("web-dirty");
        super::act_fully::repo(&dirty, "git@github.com:acme/web.git");
        let s = rested_in(&b, &base, &dirty, "web", Some(How::Started)).await;
        std::fs::write(dirty.join("half-done.ts"), "export {};\n").unwrap();

        let r = b.call("crew.control", close(&s, true)).await.unwrap();
        let said = r.to_string();
        assert!(said.contains("closed and removed"), "{r}");
        assert!(said.contains("1 uncommitted file"), "{r}");
        assert!(b.d.view(s.id).is_err(), "gone from the sidebar");
        assert!(
            dirty.join("half-done.ts").exists(),
            "its work stays where it ran"
        );
    })
    .await;
}

/// The person asks, in their own words, to clean up: every session at rest
/// goes, whoever started it, the closed one still listed among them; one
/// in the middle of a turn goes once that whole turn ends, never cut off.
#[tokio::test(flavor = "multi_thread")]
async fn a_cleanup_the_person_asked_for_in_their_words_removes_every_session_at_rest_whoever_started_it(
) {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let own = rested(&b, &base, "web").await;
        let theirs = rested_in(&b, &base, &base, "theirs", None).await;
        let taken = rested_in(&b, &base, &base, "taken", Some(How::Taken)).await;
        let closed_by_them = rested_in(&b, &base, &base, "closed", None).await;
        b.d.end(closed_by_them.id, Some(By::you())).await.unwrap();
        assert_eq!(
            b.d.view(closed_by_them.id).unwrap().state,
            SessionState::Closed
        );
        let unheard = stopped_unheard(&b, &base, "unheard").await;
        let watched = rested_in(&b, &base, &base, "watched", None).await;
        prompted(&b, &base, &watched).await;
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        heard(&b.store, &c, "dm:m1", "Clean up the finished sessions.").await;

        let r = b
            .call(
                "crew.control",
                json!({ "action": "close", "person_asked": true,
                    "reason": "The person asked to clean up the finished sessions." }),
            )
            .await
            .unwrap();
        assert_eq!(r["not_done"], json!([]), "{r}");
        for s in [&own, &theirs, &taken, &closed_by_them, &unheard] {
            eventually("it gone from the sidebar", async || {
                b.d.view(s.id).is_err().then_some(())
            })
            .await;
        }
        assert_eq!(r["left_open"], json!([]), "{r}");
        assert!(r.to_string().contains("as soon as that turn ends"), "{r}");
        assert_eq!(b.d.view(watched.id).unwrap().state, SessionState::Working);
        hook(
            &hook_url(&base, watched.id).await,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Checked."}),
        )
        .await;
        eventually("the watched one gone once its turn ended", async || {
            b.d.view(watched.id).is_err().then_some(())
        })
        .await;
    })
    .await;
}

/// A session a cleanup waits on whose turn ends asking the person
/// something stays open for them, said to its boss, never closed.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_a_cleanup_waits_on_that_ends_its_turn_asking_stays_open() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let watched = rested_in(&b, &base, &base, "watched", None).await;
        prompted(&b, &base, &watched).await;
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        heard(&b.store, &c, "dm:m1", "Clean up the finished sessions.").await;

        let r = b
            .call(
                "crew.control",
                json!({ "action": "close", "person_asked": true,
                    "reason": "The person asked to clean up the finished sessions." }),
            )
            .await
            .unwrap();
        assert!(r.to_string().contains("as soon as that turn ends"), "{r}");
        hook(
            &hook_url(&base, watched.id).await,
            json!({"hook_event_name": "Stop",
                   "last_assistant_message": "Step 11 is done. Should I run step 12 against production now?"}),
        )
        .await;
        eventually("it asks", async || {
            (b.d.view(watched.id).unwrap().state == SessionState::Asking).then_some(())
        })
        .await;
        taken(&b.d).await;
        assert!(is_open(&b.d, watched.id), "it asks the person something");
    })
    .await;
}

/// A session that came to ask the person something after a cleanup
/// listed it isn't closed by that cleanup, said why; the person naming it
/// closes it all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_cleanup_looks_again_before_each_close_and_leaves_one_now_asking() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested_in(&b, &base, &base, "asks", None).await;
        prompted(&b, &base, &s).await;
        hook(
            &hook_url(&base, s.id).await,
            json!({"hook_event_name": "Stop",
                   "last_assistant_message": "Step 11 is done. Should I run step 12 against production now?"}),
        )
        .await;
        eventually("it asks", async || {
            (b.d.view(s.id).unwrap().state == SessionState::Asking).then_some(())
        })
        .await;
        let close_in_cleanup = super::super::actions::Action::Close {
            session: s.id,
            asked: true,
        };
        let left = b
            .crew
            .perform_with(
                &close_in_cleanup,
                By::manager("desk", "Desk", "The person asked to clean up."),
                &super::super::assignments::Order {
                    whole_turn: true,
                    ..Default::default()
                },
            )
            .await
            .expect_err("it asks the person something");
        assert!(left.contains("only the person can answer"), "{left}");
        assert!(is_open(&b.d, s.id));

        // The boss can't make a named close wait as a cleanup's does.
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        heard(&b.store, &c, "dm:m1", "Close the asks session.").await;
        let mut named = close(&s, true);
        named["whole_turn"] = json!(true);
        let named = b.call("crew.control", named).await;
        assert!(named.is_ok(), "{named:?}");
        closed(&b.d, s.id).await;
    })
    .await;
}

/// A cleanup's close kept again for a turn begun since keeps when the
/// person asked, so what they typed since still takes it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_cleanups_close_kept_again_keeps_when_the_person_asked() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        prompted(&b, &base, &s).await;
        // Asked after its prompt: typing before the ask is no reason to
        // keep it open.
        let asked_at = chrono::Utc::now();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let kept = b
            .crew
            .perform_with(
                &super::super::actions::Action::Close {
                    session: s.id,
                    asked: true,
                },
                By::manager("desk", "Desk", "The person asked to clean up."),
                &super::super::assignments::Order {
                    whole_turn: true,
                    asked_at: Some(asked_at),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(kept.contains("as soon as that turn ends"), "{kept}");
        let all = b.d.store().close_asked_all().await.unwrap();
        assert_eq!(all.len(), 1, "{all:?}");
        assert!(all[0].whole_turn);
        assert_eq!(
            all[0].asked_at.timestamp_micros(),
            asked_at.timestamp_micros()
        );
        assert!(is_open(&b.d, s.id));
    })
    .await;
}

/// Desk isn't open on the person's computer to carry calls to their
/// machines: the cleanup says nothing on them was closed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cleanup_says_when_the_persons_machines_couldnt_be_reached() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested_in(&b, &base, &base, "theirs", None).await;
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        heard(&b.store, &c, "dm:m1", "Clean up the finished sessions.").await;

        let r = b
            .call(
                "crew.control",
                json!({ "action": "close", "person_asked": true,
                    "reason": "The person asked to clean up the finished sessions." }),
            )
            .await
            .unwrap();
        assert!(
            r["machines"][0]["not_done"]
                .as_str()
                .is_some_and(|w| w.contains("nothing on any machine was closed")),
            "{r}"
        );
        eventually("it gone from the sidebar", async || {
            b.d.view(s.id).is_err().then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_to_close_a_session_the_person_asked_closed_is_withdrawn() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        let card = Suggestion {
            id: "close-metrics".into(),
            at: chrono::Utc::now(),
            text: "Close metrics".into(),
            action: json!({ "tool": super::super::closing::TOOL, "input": { "session_id": s.id.to_string() } }),
            state: SuggestionState::Open,
            subject: None,
            agent_id: b.overseer.agent_id.as_str().into(),
        };
        b.d.store().put_suggestion(&card).await.unwrap();

        b.call("crew.control", close(&s, true)).await.unwrap();
        closed(&b.d, s.id).await;
        let now = b.d.store().suggestion(&card.id).await.unwrap().unwrap();
        assert_eq!(now.state, SuggestionState::Dismissed);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_waiting_on_a_tool_call_is_taken_back_by_the_person_typing_into_it() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        working(&b, &base, &s).await;

        let r = b.call("crew.control", close(&s, true)).await.unwrap();
        assert!(r.to_string().contains("as soon as that call ends"), "{r}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.d.person_typing(s.id).unwrap();
        hook(
            &hook_url(&base, s.id).await,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Checked."}),
        )
        .await;
        taken(&b.d).await;
        assert!(is_open(&b.d, s.id));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_kept_for_a_boss_no_longer_served_still_closes_once_its_tool_call_ended() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        b.d.store()
            .close_asked_put(&CloseAsked {
                session: s.id,
                boss: "gone".into(),
                why: "The person asked.".into(),
                asked_at: chrono::Utc::now(),
                whole_turn: false,
            })
            .await
            .unwrap();

        closed(&b.d, s.id).await;
        taken(&b.d).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_whose_tool_call_outlasts_the_wait_closes_all_the_same() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        in_a_tool_call(&b, &base, &s).await;
        let waited = chrono::Utc::now()
            - super::super::close_asked::TOOL_WAIT
            - chrono::Duration::minutes(1);
        b.d.store()
            .close_asked_put(&CloseAsked {
                session: s.id,
                boss: "desk".into(),
                why: "The person asked.".into(),
                asked_at: waited,
                whole_turn: false,
            })
            .await
            .unwrap();

        closed(&b.d, s.id).await;
        taken(&b.d).await;
    })
    .await;
}
