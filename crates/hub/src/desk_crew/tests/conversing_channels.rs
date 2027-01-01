//! Work channels are retired (DW-1231 §3.1, §3.5): `crew.channel` only
//! tells main and reads, the channels an earlier build opened are retired
//! by a sweep, and Desk's routes list a person's helpers and Watch alone,
//! stop and resume a helper, and answer a change to a channel that it is
//! gone.

use uuid::Uuid;
use workforce_common::channels::desk::dm_thread_channel;

use super::conversing::{conversing, with_stores};
use super::*;
use crate::boss::store::{
    ChannelState, Conversation, Holder, ItemState, Notice, NoticeKind, PauseWhy, WorkItem,
};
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

/// Watch tells main nothing, told to act on what it watches itself, not to
/// tell Watch; what channels did beyond tell and read is retired for it as
/// for main and helpers.
#[tokio::test(flavor = "multi_thread")]
async fn watch_is_refused_main_s_channel_acts_in_words_of_its_own() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) = overseeing_conversing_unswept(
            dir.path(),
            pool,
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let main = main_of(&boss, store.as_ref(), PERSON).await;
        let watch = store
            .ensure_watch(Uuid::new_v4(), &main, "watch-row")
            .await
            .unwrap();
        store.begin_turn(watch.id).await.unwrap();
        let at_watch = |input: Value| call(&boss, watch.id, crate::boss::channels::NAME, input);
        let refused = at_watch(json!({ "action": "take", "item": Uuid::new_v4().to_string() }))
            .await
            .unwrap_err();
        assert_eq!(refused, crate::boss::channels::RETIRED, "{refused}");
        let told = at_watch(json!({ "action": "tell", "text": "Ticket 4 merged." }))
            .await
            .unwrap_err();
        assert!(
            told.starts_with("Not told: main hears only the person")
                && !told.contains("tell Watch"),
            "{told}"
        );
    })
    .await;
}

/// Every action `crew.channel` had beyond tell and read is answered that
/// channels are retired, from main or a helper, and nothing is written;
/// main reads a helper and Watch and tells them nothing there, and a
/// helper tells Watch, whose lane it is, and reads main.
#[tokio::test(flavor = "multi_thread")]
async fn crew_channel_only_tells_main_and_reads_and_answers_the_rest_that_channels_are_retired() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) = overseeing_conversing_unswept(
            dir.path(),
            pool,
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let main = main_of(&boss, store.as_ref(), PERSON).await;
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        let docs = added(&boss, store.as_ref(), &main, "Docs").await;
        let session = boss
            .sessions
            .get_or_create(&dm_thread_channel("row-help"), PERSON, &main.key.agent)
            .unwrap();
        let helper = store
            .ensure_helper(session.id.parse().unwrap(), &main, docs.id, "row-help")
            .await
            .unwrap();
        let named = json!(helper.id.to_string());

        for old in [
            json!({ "action": "list" }),
            json!({ "action": "open", "item": docs.id.to_string() }),
            json!({ "action": "hand", "item": docs.id.to_string(), "channel": named }),
            json!({ "action": "take", "item": docs.id.to_string() }),
            json!({ "action": "close", "channel": named }),
            json!({ "action": "promote", "channel": named, "item": docs.id.to_string() }),
            json!({ "action": "move", "channel": named, "message": "m-1" }),
        ] {
            assert_eq!(
                channel(old.clone()).await,
                Err(crate::boss::channels::RETIRED.to_string()),
                "{old}"
            );
        }
        assert_eq!(
            channel(json!({ "action": "tell", "channel": named, "text": "Semicolons for DE." }))
                .await
                .unwrap_err(),
            "Not told: from main, tell a helper with crew.helper tell, naming it by its id."
        );
        assert_eq!(store.children(main.id, true).await.unwrap().len(), 1);
        assert_eq!(store.item(docs.id).await.unwrap().unwrap(), docs);
        assert_eq!(
            store.conversation(helper.id).await.unwrap().unwrap(),
            helper
        );
        assert!(
            store.pending(helper.id, 100).await.unwrap().is_empty(),
            "the helper was told nothing"
        );

        let mut kept = session.clone();
        kept.add_assistant_message("The guide's first page is done.", 6);
        boss.sessions.save(&kept).unwrap();
        let read = channel(json!({ "action": "read", "channel": named }))
            .await
            .unwrap();
        assert!(
            read.starts_with(&format!("{}:", crate::boss::helpers::name(&docs)))
                && read.contains("The guide's first page is done."),
            "{read}"
        );
        store.begin_turn(helper.id).await.unwrap();
        let beside = |input: Value| call(&boss, helper.id, crate::boss::channels::NAME, input);
        assert_eq!(
            beside(json!({ "action": "open", "item": docs.id.to_string() })).await,
            Err("channels are retired; start a helper with crew.helper".to_string())
        );
        assert_eq!(
            beside(
                json!({ "action": "tell", "text": "This changes the release plan.", "wake": true })
            )
            .await
            .unwrap(),
            "Told Watch."
        );
        let told = said_to(
            store.as_ref(),
            main.id,
            (helper.id, helper.id),
            "This changes the release plan.",
            |key| format!("channel:{}:tell_main:{key}", helper.id),
        )
        .await;
        assert_eq!(told.notice.kind, NoticeKind::Channel);
        assert!(
            told.notice.text.contains("This changes the release plan."),
            "{told:?}"
        );
        assert!(beside(json!({ "action": "read" })).await.is_ok());
        let watched = boss
            .sessions
            .get_or_create(&dm_thread_channel("row-watch"), PERSON, &main.key.agent)
            .unwrap();
        let watch = store
            .ensure_watch(watched.id.parse().unwrap(), &main, "row-watch")
            .await
            .unwrap();
        assert_eq!(watch.id.to_string(), watched.id, "a Watch of its own");
        let mut seen = watched.clone();
        seen.add_assistant_message("CI went green on the billing fix.", 6);
        boss.sessions.save(&seen).unwrap();
        let read = channel(json!({ "action": "read", "channel": watch.id.to_string() }))
            .await
            .unwrap();
        assert!(
            read.starts_with(&format!("{}:", crate::boss::channels::WATCH_NAME))
                && read.contains("CI went green on the billing fix."),
            "{read}"
        );
    })
    .await;
}

/// A sweep retires the channels an earlier build opened and the plain
/// threads of the DM, its helpers left be: archived, their work main's
/// again, main's Watch, whose lane it is, told once of the open work that
/// came back, and a retired channel told nothing more.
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
        let watch = crate::boss::channels::watching(store.as_ref(), main.id)
            .await
            .unwrap()
            .unwrap();
        let came_back: Vec<String> = store
            .pending(watch.id, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.notice.text)
            .filter(|t| t.starts_with("Work channels are retired"))
            .collect();
        assert_eq!(came_back.len(), 1, "Watch, whose lane it is, told once: {came_back:?}");
        assert!(came_back[0].contains("“Billing export”"), "{came_back:?}");

        assert!(call(
            &boss,
            main.id,
            crate::boss::channels::NAME,
            json!({ "action": "tell", "channel": billing.id.to_string(), "text": "One more thing." }),
        )
        .await
        .unwrap_err()
        .starts_with("Not told: from main, tell a helper"));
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

        let channel = |input: Value| call(&boss, group.id, crate::boss::channels::NAME, input);
        assert_eq!(
            channel(json!({ "action": "open", "item": "abc" })).await,
            Err(crate::boss::channels::RETIRED.to_string())
        );
        assert!(channel(json!({ "action": "read", "channel": "abc" }))
            .await
            .unwrap_err()
            .starts_with("Helpers are kept beside your main conversation"));
        assert_eq!(store.children(group.id, true).await.unwrap(), Vec::new());
    })
    .await;
}

/// Desk's channel routes, asked with real tokens: a person lists their own
/// helpers alone, never a channel or a plain thread, retired or not, the
/// archived asked for too, each with the sessions it started or at its
/// open work, and the pull request under its ask, answered or not, but no
/// piece of work of its own; opening, moving words to, marking, stopping or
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
        let now = chrono::Utc::now();
        let invoices = store
            .add_item(&crate::boss::store::WorkItem {
                kind: crate::boss::store::ItemKind::Ask,
                title: "Can you import last month's invoices?".into(),
                name: Some("Invoice import".into()),
                ..crate::boss::work::blank(Uuid::new_v4(), anns.id, now, now)
            })
            .await
            .unwrap();
        let ask = invoices.id;
        let helper = store
            .ensure_helper(Uuid::new_v4(), &anns, ask, "row-help")
            .await
            .unwrap();
        let [finished, reading, importing, started, elsewhere, earlier] =
            [(); 6].map(|_| Uuid::new_v4());
        let pull = |n: u32| format!("https://github.com/example/app/pull/{n}");
        for (title, parent, holder, held_by, pr, state) in [
            (
                "Read the invoices",
                Some(ask),
                finished,
                None,
                Some(pull(8)),
                ItemState::Done,
            ),
            (
                "Check the totals",
                Some(ask),
                reading,
                None,
                None,
                ItemState::Open,
            ),
            (
                "Import them",
                None,
                importing,
                Some(helper.id),
                Some(pull(9)),
                ItemState::Open,
            ),
            (
                "Export the receipts",
                None,
                earlier,
                Some(helper.id),
                Some(pull(7)),
                ItemState::Done,
            ),
            (
                "Billing export run",
                None,
                elsewhere,
                None,
                None,
                ItemState::Open,
            ),
        ] {
            store
                .add_item(&WorkItem {
                    title: title.into(),
                    parent,
                    holder: Holder::Session(holder),
                    held_by,
                    pr,
                    state,
                    ..crate::boss::work::blank(Uuid::new_v4(), anns.id, now, now)
                })
                .await
                .unwrap();
        }
        for session in [importing, started] {
            store
                .charge(&session.to_string(), helper.id, anns.id)
                .await
                .unwrap();
        }
        let mut at_work = [reading, importing, started]
            .map(|s| s.to_string())
            .to_vec();
        at_work.sort();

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
                assert_eq!(shown[0]["name"], "Invoice import", "{read}");
                assert_eq!(shown[0]["item"], Value::Null, "no piece of work: {read}");
                assert_eq!(shown[0]["pr"], json!(pull(8)), "{when}{archived}: {read}");
                let mut sessions: Vec<String> = shown[0]["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s["id"].as_str().unwrap().to_string())
                    .collect();
                sessions.sort();
                assert_eq!(sessions, at_work, "{when}{archived}: {read}");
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

        let answered = store.item(ask).await.unwrap().unwrap();
        store
            .save_item(&crate::boss::store::WorkItem {
                state: crate::boss::store::ItemState::Done,
                ..answered
            })
            .await
            .unwrap()
            .unwrap();
        the_helper_alone("its request answered").await;

        let helpers = "/api/desk/conversations/desk/helpers".to_string();
        for of in [anns.id, billing.id, thread.id] {
            for change in ["stop", "resume"] {
                let path = format!("{helpers}/{of}/{change}");
                let (status, read) = send("POST", path.clone(), &ann_jwt, None).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "no helper: {path}: {read}");
            }
        }
        for change in ["stop", "resume"] {
            let path = format!("{helpers}/{}/{change}", helper.id);
            let (status, read) = send("POST", path.clone(), &bob_jwt, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "Bob's {path}: {read}");
        }
        assert_eq!(paused().await, None, "nothing stopped it");
        let (status, read) = send(
            "POST",
            format!("{helpers}/{}/stop", helper.id),
            &ann_jwt,
            None,
        )
        .await;
        assert_eq!(
            (status, &read["conversation"], &read["stopped"]),
            (StatusCode::OK, &json!(helper.id), &json!(true)),
            "{read}"
        );
        assert_eq!(paused().await, Some(PauseWhy::Stop));
        let (status, read) = send(
            "POST",
            format!("{helpers}/{}/resume", helper.id),
            &ann_jwt,
            None,
        )
        .await;
        assert_eq!(
            (status, &read["resumed"]),
            (StatusCode::OK, &json!("stop")),
            "{read}"
        );
        assert_eq!(paused().await, None, "the thread's Resume lifted its Stop");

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
        crate::boss::channels::tests::acting_on(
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
    let item = crew.desk().store().open_item(asked).await.unwrap().unwrap();
    let closed = Some(item.closed_at.expect("closed by the answer"));
    let answered = store
        .noticed(
            main.id,
            &crate::boss::channels::answered_key(asked, "Yes, ship it", closed),
        )
        .await
        .unwrap()
        .expect("main is told the answer");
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
