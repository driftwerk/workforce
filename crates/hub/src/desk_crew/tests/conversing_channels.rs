//! A boss that runs as one conversation keeps its channels with
//! `crew.channel` (DW-927 §4.3): main opens one for a piece of work, tells
//! it, takes its work back and closes it, and makes a thread a channel; a
//! channel tells main and does nothing only main does.

use uuid::Uuid;

use super::conversing::{conversing, with_stores};
use super::*;
use crate::boss::store::{ChannelState, Conversation, Notice, NoticeKind};
use crate::boss::{BossKey, BossStore};

/// `tool` called with `input` in a running turn of the conversation `at`.
async fn call(boss: &AgentService, at: Uuid, tool: &str, input: Value) -> Result<String, String> {
    let t = boss
        .tools
        .get(tool)
        .unwrap_or_else(|| panic!("{tool} isn't registered"));
    let r = workforce_agent::runner::CURRENT_SESSION_ID
        .scope(at.to_string(), t.execute(input))
        .await
        .unwrap();
    match r.success {
        true => Ok(r.output.as_str().unwrap_or_default().to_string()),
        false => Err(r.error.unwrap_or_default()),
    }
}

/// The notice kept for `at` of `text`, said by a turn of `by` to `to`, the
/// key `dedupe` makes of that turn's words: found whichever turn of `by`
/// said it and whether or not a turn of `at` took it since, as the boss
/// runs turns of both meanwhile.
async fn said_to(
    store: &dyn BossStore,
    at: Uuid,
    (by, to): (Uuid, Uuid),
    text: &str,
    dedupe: impl Fn(&str) -> String,
) -> Notice {
    let by = store.conversation(by).await.unwrap().unwrap();
    let said = Uuid::new_v5(&to, text.as_bytes());
    for turns in (0..=by.turns).rev() {
        let turn = Conversation {
            turns,
            ..by.clone()
        }
        .latest_turn();
        if let Some(n) = store
            .noticed(at, &dedupe(&format!("{turn}:{said}")))
            .await
            .unwrap()
        {
            return n;
        }
    }
    panic!("{text:?} was never told")
}

async fn child(store: &dyn BossStore, main: &Conversation) -> Conversation {
    let children = store.children(main.id, true).await.unwrap();
    assert_eq!(children.len(), 1, "{children:?}");
    children.into_iter().next().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn main_opens_tells_takes_back_and_closes_a_channel_that_tells_it_back() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);

        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Billing export" }),
        )
        .await
        .unwrap();
        let goal = store.items(main.id, false).await.unwrap()[0].clone();
        assert_eq!(
            channel(json!({ "action": "list" })).await.unwrap(),
            "You have no channels."
        );
        let opened = channel(json!({ "action": "open", "item": goal.id.to_string() }))
            .await
            .unwrap();
        assert!(opened.starts_with("#Billing export (channel "), "{opened}");
        let billing = child(store.as_ref(), &main).await;
        store.begin_turn(billing.id).await.unwrap();
        let named = json!(billing.id.to_string());
        assert!(channel(json!({ "action": "list" }))
            .await
            .unwrap()
            .contains(&format!("#Billing export (channel {}", billing.id)));

        channel(json!({ "action": "tell", "channel": named, "text": "Semicolons for DE." }))
            .await
            .unwrap();
        let given = said_to(
            store.as_ref(),
            billing.id,
            (main.id, billing.id),
            "Semicolons for DE.",
            |key| format!("main:{key}"),
        )
        .await;
        assert_eq!(
            (given.notice.kind, given.notice.text.as_str()),
            (NoticeKind::Handed, "Main: Semicolons for DE.")
        );

        let beside = |input: Value| call(&boss, billing.id, crate::boss::channels::NAME, input);
        assert!(
            beside(json!({ "action": "open", "item": goal.id.to_string() }))
                .await
                .unwrap_err()
                .starts_with("Only your main conversation does that")
        );
        beside(json!({ "action": "tell", "text": "This changes the release plan." }))
            .await
            .unwrap();
        let told = said_to(
            store.as_ref(),
            main.id,
            (billing.id, billing.id),
            "This changes the release plan.",
            |key| format!("channel:{}:tell_main:{key}", billing.id),
        )
        .await;
        assert_eq!(told.notice.kind, NoticeKind::Channel);
        assert!(
            told.notice.text.contains("tells you")
                && told.notice.text.contains("This changes the release plan."),
            "{told:?}"
        );

        assert!(channel(json!({ "action": "close", "channel": named }))
            .await
            .unwrap_err()
            .contains("is still open"));
        channel(json!({ "action": "take", "item": goal.id.to_string() }))
            .await
            .unwrap();
        assert_eq!(store.item(goal.id).await.unwrap().unwrap().held_by, None);
        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "drop", "id": goal.id.to_string(), "why": "Not needed." }),
        )
        .await
        .unwrap();
        channel(json!({ "action": "close", "channel": named }))
            .await
            .unwrap();
        assert_eq!(
            child(store.as_ref(), &main).await.child.map(|c| c.state),
            Some(ChannelState::Done)
        );
        assert!(
            channel(json!({ "action": "tell", "channel": named, "text": "One more thing." }))
                .await
                .unwrap_err()
                .starts_with("Not told: #Billing export is closed"),
            "a closed channel isn't woken"
        );
        assert_eq!(
            channel(json!({ "action": "close", "channel": named }))
                .await
                .unwrap(),
            "#Billing export is closed already."
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn main_hands_work_to_a_channel_and_reads_it_and_a_thread_tells_main_nothing() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        for title in ["Billing export", "Docs"] {
            call(
                &boss,
                main.id,
                "crew.work",
                json!({ "action": "add", "kind": "goal", "title": title }),
            )
            .await
            .unwrap();
        }
        let items = store.items(main.id, false).await.unwrap();
        let (goal, docs) = (items[0].clone(), items[1].clone());
        channel(json!({ "action": "open", "item": goal.id.to_string() }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        let named = json!(billing.id.to_string());

        assert_eq!(
            channel(json!({ "action": "hand", "item": docs.id.to_string(), "channel": named }))
                .await
                .unwrap(),
            "Handed “Docs”, and its sessions, to #Billing export."
        );
        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            Some(billing.id)
        );

        let mut session = boss.sessions.get(&billing.id.to_string()).unwrap().unwrap();
        session.add_assistant_message("The CSV writer is done.", 6);
        boss.sessions.save(&session).unwrap();
        let read = channel(json!({ "action": "read", "channel": named }))
            .await
            .unwrap();
        assert!(
            read.starts_with("#Billing export:")
                && read.contains("the boss there: The CSV writer is done."),
            "{read}"
        );
        assert!(
            channel(json!({ "action": "read", "channel": named, "since": "yesterday" }))
                .await
                .unwrap_err()
                .starts_with("since is a time")
        );

        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();
        store.begin_turn(thread.id).await.unwrap();
        assert!(call(
            &boss,
            thread.id,
            crate::boss::channels::NAME,
            json!({ "action": "tell", "text": "The person wants this in the release." }),
        )
        .await
        .unwrap_err()
        .starts_with("Not told: a thread of your DM is the person's own place"));
        assert_eq!(
            store
                .pending(main.id, 10)
                .await
                .unwrap()
                .iter()
                .filter(|n| n.notice.text.contains("release"))
                .count(),
            0,
            "a thread tells main nothing"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_is_made_the_channel_for_a_piece_of_work() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Docs" }),
        )
        .await
        .unwrap();
        let docs = store.items(main.id, false).await.unwrap()[0].clone();
        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();

        let made = call(
            &boss,
            main.id,
            crate::boss::channels::NAME,
            json!({ "action": "promote", "channel": thread.id.to_string(), "item": docs.id.to_string() }),
        )
        .await
        .unwrap();
        assert!(made.contains("now the channel for “Docs”"), "{made}");
        assert_eq!(
            child(store.as_ref(), &main).await.child.and_then(|c| c.item),
            Some(docs.id)
        );
        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            Some(thread.id)
        );

        store.hand(docs.id, main.id).await.unwrap();
        call(
            &boss,
            main.id,
            crate::boss::channels::NAME,
            json!({ "action": "promote", "channel": thread.id.to_string(), "item": docs.id.to_string() }),
        )
        .await
        .unwrap();
        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            Some(thread.id),
            "promoting again finishes a promotion that stopped before its work was handed"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_boss_keeps_no_channels() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let key = BossKey {
            scope: "team-billing".into(),
            ..BossKey::main("desk", PERSON)
        };
        let group = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        store.begin_turn(group.id).await.unwrap();

        for action in ["list", "open"] {
            assert!(
                call(
                    &boss,
                    group.id,
                    crate::boss::channels::NAME,
                    json!({ "action": action, "item": "abc" })
                )
                .await
                .unwrap_err()
                .starts_with("Channels are kept beside your main conversation"),
                "{action}"
            );
        }
        assert_eq!(store.children(group.id, true).await.unwrap(), Vec::new());
    })
    .await;
}
