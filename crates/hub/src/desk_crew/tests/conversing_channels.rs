//! Work channels are retired (DW-1231 §3.5): main's `crew.channel` opens,
//! hands work to, promotes and moves words to none, while the channels an
//! earlier build opened are still listed, told, read, taken back from and
//! closed until a sweep retires them; Desk's routes list a person's helpers
//! and Watch alone and answer a change to a channel that it is gone.

use uuid::Uuid;

use super::conversing::{conversing, with_stores};
use super::*;
use crate::boss::store::{ChannelState, Conversation, Notice, NoticeKind, PauseWhy};
use crate::boss::{BossKey, BossStore};

/// The main conversation of `person` with `boss`, on their Desk DM.
async fn main_of(boss: &AgentService, store: &dyn BossStore, person: &str) -> Conversation {
    let dm = boss
        .sessions
        .get_or_create(DESK_CHANNEL, person, "desk")
        .unwrap();
    boss.sessions.save(&dm).unwrap();
    store
        .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", person))
        .await
        .unwrap()
}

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

/// The work item titled `title`, added to `main`'s list with `crew.work`.
async fn added(
    boss: &AgentService,
    store: &dyn BossStore,
    main: &Conversation,
    title: &str,
) -> crate::boss::store::WorkItem {
    call(
        boss,
        main.id,
        "crew.work",
        json!({ "action": "add", "kind": "goal", "title": title }),
    )
    .await
    .unwrap();
    store
        .items(main.id, false)
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.title == title)
        .unwrap()
}

/// The notice kept for `at` of `text`, said by a turn of `by` to `to`, the
/// key `dedupe` makes of that turn's words: found whichever turn of `by`
/// said it and whether or not a turn of `at` took it since.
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

/// Main opens, hands work to, promotes and moves words to no channel, and
/// nothing changes for asking; a channel an earlier build opened is still
/// listed, told, read, taken back from and closed, and tells main back.
#[tokio::test(flavor = "multi_thread")]
async fn main_opens_no_channel_and_still_tells_reads_takes_back_and_closes_an_earlier_one() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, _d, _llm) = overseeing_conversing_unswept(
            dir.path(),
            pool,
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let main = main_of(&boss, store.as_ref(), PERSON).await;
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        let goal = added(&boss, store.as_ref(), &main, "Billing export").await;
        let docs = added(&boss, store.as_ref(), &main, "Docs").await;

        assert_eq!(
            channel(json!({ "action": "list" })).await.unwrap(),
            "You have no channels."
        );
        assert_eq!(
            channel(json!({ "action": "open", "item": goal.id.to_string() })).await,
            Err(crate::boss::channels::RETIRED.to_string())
        );
        assert!(store.children(main.id, true).await.unwrap().is_empty());

        let bosses = crew.bosses().unwrap();
        let sessions = boss.sessions.as_ref();
        let billing =
            crate::boss::channels::legacy(bosses, sessions, &main, Some(&goal), "row-billing")
                .await;
        let thread = crate::boss::channels::legacy(bosses, sessions, &main, None, "row-1").await;
        let named = json!(billing.id.to_string());
        for refused in [
            json!({ "action": "hand", "item": docs.id.to_string(), "channel": named }),
            json!({ "action": "promote", "channel": thread.id.to_string(), "item": docs.id.to_string() }),
            json!({ "action": "move", "channel": named, "message": "m-1" }),
            json!({ "action": "open", "item": docs.id.to_string() }),
        ] {
            assert_eq!(
                channel(refused.clone()).await,
                Err(crate::boss::channels::RETIRED.to_string()),
                "{refused}"
            );
        }
        assert_eq!(store.item(docs.id).await.unwrap().unwrap().held_by, None);
        assert_eq!(
            store
                .conversation(thread.id)
                .await
                .unwrap()
                .unwrap()
                .child
                .and_then(|c| c.item),
            None,
            "the thread is made no channel"
        );
        assert_eq!(store.children(main.id, true).await.unwrap().len(), 2);
        assert!(channel(json!({ "action": "list" }))
            .await
            .unwrap()
            .contains(&format!("#Billing export (channel {}", billing.id)));

        assert_eq!(
            channel(json!({ "action": "tell", "channel": named, "text": "Semicolons for DE." }))
                .await
                .unwrap(),
            "Told #Billing export."
        );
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

        let mut session = sessions.get(&billing.id.to_string()).unwrap().unwrap();
        session.add_assistant_message("The CSV writer is done.", 6);
        sessions.save(&session).unwrap();
        let read = channel(json!({ "action": "read", "channel": named }))
            .await
            .unwrap();
        assert!(
            read.starts_with("#Billing export:")
                && read.contains("the boss there: The CSV writer is done."),
            "{read}"
        );

        store.begin_turn(billing.id).await.unwrap();
        let beside = |input: Value| call(&boss, billing.id, crate::boss::channels::NAME, input);
        assert!(
            beside(json!({ "action": "open", "item": goal.id.to_string() }))
                .await
                .unwrap_err()
                .starts_with("Only your main conversation does that")
        );
        beside(json!({ "action": "tell", "text": "This changes the release plan.", "wake": true }))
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
            store
                .conversation(billing.id)
                .await
                .unwrap()
                .unwrap()
                .child
                .map(|c| c.state),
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

/// A sweep retires the channels an earlier build opened and the plain
/// threads of the DM, its helpers left be: archived, their work main's
/// again, main told once of the open work that came back, and a retired
/// channel told nothing more.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_retires_main_s_channels_and_tells_main_once_of_the_work_that_came_back() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, _d, _llm) = overseeing_conversing_unswept(
            dir.path(),
            pool,
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let main = main_of(&boss, store.as_ref(), PERSON).await;
        store.begin_turn(main.id).await.unwrap();
        let goal = added(&boss, store.as_ref(), &main, "Billing export").await;
        let bosses = crew.bosses().unwrap();
        let sessions = boss.sessions.as_ref();
        let billing =
            crate::boss::channels::legacy(bosses, sessions, &main, Some(&goal), "row-billing")
                .await;
        let thread = crate::boss::channels::legacy(bosses, sessions, &main, None, "row-1").await;
        let helper = store
            .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), "row-help")
            .await
            .unwrap();

        let hands = crate::boss::hands::HubHands::new(&crew, bosses.clone());
        for _ in 0..2 {
            crate::boss::runner::Hands::ready(&hands).await;
        }
        let child = |id: Uuid| {
            let store = Arc::clone(&store);
            async move { store.conversation(id).await.unwrap().unwrap().child.unwrap() }
        };
        for retired in [billing.id, thread.id] {
            let was = child(retired).await;
            assert!(was.is_retired(), "{was:?}");
            assert_eq!(was.state, ChannelState::Archived);
        }
        let was = child(billing.id).await;
        assert_eq!((was.item, was.retired_item), (None, Some(goal.id)));
        let kept = child(helper.id).await;
        assert!(!kept.is_retired() && kept.state == ChannelState::Open, "{kept:?}");
        assert_eq!(
            store.item(goal.id).await.unwrap().unwrap().held_by,
            None,
            "its work is main's again"
        );
        let came_back: Vec<String> = store
            .pending(main.id, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.notice.text)
            .filter(|t| t.starts_with("Work channels are retired"))
            .collect();
        assert_eq!(came_back.len(), 1, "told once: {came_back:?}");
        assert!(came_back[0].contains("“Billing export”"), "{came_back:?}");

        assert!(call(
            &boss,
            main.id,
            crate::boss::channels::NAME,
            json!({ "action": "tell", "channel": billing.id.to_string(), "text": "One more thing." }),
        )
        .await
        .unwrap_err()
        .starts_with("Not told: #Billing export is closed"));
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

/// Desk's channel routes, asked with real tokens: a person lists their own
/// helpers alone, never a channel or a plain thread, retired or not, the
/// archived asked for too; opening, moving words to, marking, stopping or
/// resuming a channel is gone, while a helper is still stopped and resumed;
/// and another person's are none of theirs.
#[tokio::test(flavor = "multi_thread")]
async fn desk_lists_and_stops_only_the_callers_own_helpers_and_says_channels_are_gone() {
    use crate::remote_mcp::testing::fixture_with_devices;
    use workforce_identity::store::IdentityStore;
    use workforce_identity::types::{Identity, IdentityRole};

    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, _d, _llm) = overseeing_conversing_unswept(
            dir.path(),
            pool,
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let (fx, _devices) = fixture_with_devices(false);
        let ann = Identity::new("Ann", IdentityRole::Member);
        let bob = Identity::new("Bob", IdentityRole::Member);
        fx.identities.create(&ann).unwrap();
        fx.identities.create(&bob).unwrap();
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
        let app = crate::boss::state::routes(Arc::clone(&state), Some(Arc::clone(&crew)));
        let send = |method: &'static str, path: String, bearer: &str, body: Option<Value>| {
            let app = app.clone();
            let bearer = bearer.to_string();
            async move {
                let req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {bearer}"))
                    .header("content-type", "application/json");
                let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
                let res = app.oneshot(req.body(body).unwrap()).await.unwrap();
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };
        let list = "/api/desk/conversations/desk/channels".to_string();
        let anns = main_of(&boss, store.as_ref(), &ann.id.to_string()).await;
        store.begin_turn(anns.id).await.unwrap();
        let goal = added(&boss, store.as_ref(), &anns, "Billing export").await;
        let bosses = crew.bosses().unwrap();
        let sessions = boss.sessions.as_ref();
        let billing =
            crate::boss::channels::legacy(bosses, sessions, &anns, Some(&goal), "row-billing")
                .await;
        let thread = crate::boss::channels::legacy(bosses, sessions, &anns, None, "row-1").await;
        let ask = Uuid::new_v4();
        let helper = store
            .ensure_helper(Uuid::new_v4(), &anns, ask, "row-help")
            .await
            .unwrap();

        let the_helper_alone = async |when: &str| {
            for archived in ["", "?archived=1"] {
                let (status, read) = send("GET", format!("{list}{archived}"), &ann_jwt, None).await;
                assert_eq!(status, StatusCode::OK, "{read}");
                assert_eq!(read["conversations"].as_array().unwrap().len(), 1, "{read}");
                assert_eq!(read["conversations"][0]["conversation"], json!(anns.id));
                let shown = read["conversations"][0]["channels"].as_array().unwrap();
                assert_eq!(shown.len(), 1, "{when}{archived}: {read}");
                assert_eq!(shown[0]["conversation"], json!(helper.id), "{read}");
                assert_eq!(shown[0]["helps"], json!(ask), "{read}");
            }
        };
        the_helper_alone("an earlier build's channels").await;

        let gone = json!({ "error": "channels_retired", "said": "work channels are retired" });
        let (status, read) = send(
            "POST",
            list.clone(),
            &ann_jwt,
            Some(json!({ "title": "Invoice import" })),
        )
        .await;
        assert_eq!((status, &read), (StatusCode::GONE, &gone));
        let changes = [
            ("stop", None),
            ("resume", None),
            ("state", Some(json!({ "state": "done" }))),
            ("move", Some(json!({ "message": "m-1" }))),
        ];
        for of in [billing.id, thread.id] {
            for (change, body) in &changes {
                let path = format!("{list}/{of}/{change}");
                let (status, read) = send("POST", path.clone(), &ann_jwt, body.clone()).await;
                assert_eq!((status, &read), (StatusCode::GONE, &gone), "{path}");
            }
            let c = store.conversation(of).await.unwrap().unwrap();
            assert_eq!(c.pause, None, "nothing stopped it");
            assert_eq!(c.child.map(|k| k.state), Some(ChannelState::Open));
        }
        assert_eq!(
            store.children(anns.id, true).await.unwrap().len(),
            3,
            "none opened"
        );

        let (status, read) = send("GET", list.clone(), &bob_jwt, None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["conversations"], json!([]), "Bob has none");
        for of in [billing.id, helper.id] {
            for (change, body) in &changes {
                let path = format!("{list}/{of}/{change}");
                let (status, read) = send("POST", path.clone(), &bob_jwt, body.clone()).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "Bob's {path}: {read}");
            }
        }
        let paused = || async {
            store
                .conversation(helper.id)
                .await
                .unwrap()
                .unwrap()
                .pause
                .map(|p| p.why)
        };
        assert_eq!(
            paused().await,
            None,
            "nothing of Bob's asking stopped Ann's"
        );

        let (status, read) =
            send("POST", format!("{list}/{}/stop", helper.id), &ann_jwt, None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["stopped"], true);
        assert_eq!(paused().await, Some(PauseWhy::Stop));
        let (_, listed) = send("GET", list.clone(), &ann_jwt, None).await;
        let row = &listed["conversations"][0]["channels"][0];
        assert_eq!(row["paused"], "stop", "{row}");
        assert_eq!(row["resumable"], true, "{row}");
        let resume = |of: Uuid| send("POST", format!("{list}/{of}/resume"), &ann_jwt, None);
        let (status, read) = resume(anns.id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "main is no channel: {read}");
        let (status, read) = resume(helper.id).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["resumed"], "stop");
        assert_eq!(paused().await, None, "its Stop is lifted");
        assert_eq!(resume(helper.id).await.1["resumed"], Value::Null);

        let mut retired: Vec<Uuid> = crate::boss::channels::retire(bosses, anns.id)
            .await
            .unwrap()
            .iter()
            .map(|c| c.id)
            .collect();
        retired.sort();
        let mut earlier = vec![billing.id, thread.id];
        earlier.sort();
        assert_eq!(retired, earlier, "its helper isn't retired");
        assert_eq!(
            store.item(goal.id).await.unwrap().unwrap().held_by,
            None,
            "its work is main's again"
        );
        the_helper_alone("once retired").await;
        let (status, read) = send(
            "POST",
            format!("{list}/{}/stop", billing.id),
            &ann_jwt,
            None,
        )
        .await;
        assert_eq!((status, &read), (StatusCode::GONE, &gone));
    })
    .await;
}

/// A question a channel asked the person outlives the channel: once it is
/// retired its thread is left out of the DM's threads, while the question
/// stays in their Needs you, snoozed too, and their answer goes to main.
async fn a_retired_channels_question_stays_in_needs_you_and_its_answer_goes_to_main(
    pool: workforce_postgres::PostgresPool,
    store: Arc<dyn BossStore>,
) {
    use workforce_common::channels::desk::dm_thread_channel;
    use workforce_desk::crew::NeedsAct;
    use workforce_desk::needs_you::{NeedsState, Snooze};
    let dir = tempfile::tempdir().unwrap();
    let (boss, crew, _d, _llm) = overseeing_conversing_unswept(
        dir.path(),
        pool,
        &conversing("full", "nudge = true"),
        Arc::clone(&store),
    )
    .await;
    let main = main_of(&boss, store.as_ref(), PERSON).await;
    store.begin_turn(main.id).await.unwrap();
    let goal = added(&boss, store.as_ref(), &main, "Release 4.2").await;
    let bosses = crew.bosses().unwrap();
    let sessions = boss.sessions.as_ref();
    let row = Uuid::new_v4().to_string();
    let channel = crate::boss::channels::legacy(bosses, sessions, &main, Some(&goal), &row).await;
    let mut thread = sessions
        .find(&dm_thread_channel(&row), PERSON)
        .unwrap()
        .unwrap();
    thread.add_assistant_message("Shipping it now.", 1);
    sessions.save(&thread).unwrap();
    sessions
        .append_to_archive(&thread.id, thread.messages.last().unwrap())
        .unwrap();
    store.begin_turn(channel.id).await.unwrap();
    let ask = boss.tools.get("crew.ask_person").unwrap();
    let said = workforce_agent::runner::CURRENT_SESSION_ID
        .scope(
            channel.id.to_string(),
            ask.execute(json!({ "text": "Ship the release today?", "kind": "ask" })),
        )
        .await
        .unwrap();
    assert!(said.success, "{:?}", said.error);
    let asked = super::conversing::item_of(&said.output);
    let acting = async || {
        crate::boss::channels::acting_on(
            store.as_ref(),
            main.id,
            &[crate::boss::channels::ask_key(asked).as_str()],
        )
        .await
        .unwrap()
    };
    assert_eq!(acting().await, channel.id, "the channel asked it");

    let conversations = crate::desk_conversations::HubConversations::new(Arc::clone(&crew.state));
    let listed = async || {
        conversations
            .listed(PERSON, "desk", workforce_desk::ThreadsPage::default())
            .await
            .unwrap()
            .threads
            .iter()
            .any(|t| t.parent == row)
    };
    assert!(listed().await, "its thread, before it is retired");
    assert!(!crate::boss::channels::retire(bosses, main.id)
        .await
        .unwrap()
        .is_empty());
    assert!(!listed().await, "retired");
    assert_eq!(acting().await, main.id, "main acts on it");

    let needs = async || {
        crew.needs_listed()
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.id == asked)
            .map(|n| n.state)
    };
    assert_eq!(needs().await, Some(NeedsState::Open));
    crew.needs_act(asked, NeedsAct::Snooze(Snooze::Hour), None)
        .await
        .unwrap();
    assert_eq!(
        needs().await,
        Some(NeedsState::Snoozed),
        "snoozed, still theirs"
    );

    assert_eq!(
        crew.answer_item(asked, "Yes, ship it").await.unwrap(),
        "Answered."
    );
    let answered = store
        .pending(main.id, 100)
        .await
        .unwrap()
        .into_iter()
        .find(|n| {
            n.notice
                .dedupe
                .starts_with(&format!("item:{asked}:answered"))
        })
        .unwrap_or_else(|| panic!("main isn't told the answer"));
    assert!(
        answered.notice.text.contains("Yes, ship it"),
        "{:?}",
        answered.notice
    );
    assert!(!listed().await, "an answer is no word in its thread");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retired_channels_question_stays_in_needs_you_and_its_answer_goes_to_main_postgres() {
    with_stores(a_retired_channels_question_stays_in_needs_you_and_its_answer_goes_to_main).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retired_channels_question_stays_in_needs_you_and_its_answer_goes_to_main_memory() {
    with_test_pool(workforce_desk::store::build_pool, |pool| {
        a_retired_channels_question_stays_in_needs_you_and_its_answer_goes_to_main(
            pool,
            Arc::new(crate::boss::store::MemoryBossStore::default()),
        )
    })
    .await;
}
