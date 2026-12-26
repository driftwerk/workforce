//! Requests to talk in the person's Needs you list (DW-1020): each talk an
//! agent asks is one item, which the person only turns down there; allowing
//! it is for its own card, which settles its item.

use super::*;
use crate::agent_talks::{Choice, NewTalk, PgTalks, TalkState};
use workforce_desk::crew::{ItemRefused, NeedsAct};
use workforce_desk::needs_you::approvals::{
    TalkRef, Verdict, APPROVE_ALL, NO, TALK_KEY, TALK_ON_ITS_CARD,
};
use workforce_desk::needs_you::{NeedsKind, NeedsState};

/// Robin asking `person` to talk to `peer`.
fn asks(person: &str, peer: &str) -> NewTalk {
    NewTalk {
        person: person.into(),
        agent: "robin".into(),
        hub: "patchwork-example".into(),
        peer: peer.into(),
        purpose: "Check the release notes".into(),
        shares: vec!["the changelog".into()],
        message: "Hello".into(),
        boss: None,
    }
}

/// A hub whose boss oversees Robin, with `person`'s DM open: the crew and
/// its Desk.
async fn talks_hub(
    base: &Path,
    pool: workforce_postgres::PostgresPool,
    person: &str,
) -> (Arc<CrewHub>, Desk) {
    let (robin, _) = agent_configured(base, "robin", "ok", &[], |c| c.desk.enabled = true).await;
    let (overseer, crew, d, _llm) = overseeing(
        base,
        pool,
        "ok",
        "[oversight]\nenabled = true\n",
        std::slice::from_ref(&robin),
    )
    .await;
    let dm = overseer
        .sessions
        .get_or_create(DESK_CHANNEL, person, "desk")
        .unwrap();
    overseer.sessions.save(&dm).unwrap();
    (crew, d)
}

/// The crew's request-to-talk items synced with `talks`: how many opened
/// and closed.
async fn synced(crew: &CrewHub, talks: &PgTalks, d: &Desk, person: &str) -> (usize, usize) {
    let open = d.store().items_keyed_from(TALK_KEY).await.unwrap();
    crew.sync_talks(talks, person, &open.iter().collect::<Vec<_>>())
        .await
}

/// What came of item `id`, as the person's list shows it.
async fn result_of(crew: &CrewHub, id: uuid::Uuid) -> Option<String> {
    crew.needs_listed()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.id == id)
        .and_then(|n| n.result)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_to_talk_is_one_item_the_person_alone_decides() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        with_test_pool(PgTalks::build_pool, |talks| async move {
            let talks = PgTalks::with_pool(talks).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let person = uuid::Uuid::new_v4().to_string();
            let (crew, d) = talks_hub(&base, pool, &person).await;
            crate::notices::install(&Default::default()).await.unwrap();
            let asking = talks
                .start(asks(&person, "lattice"), None, chrono::Utc::now())
                .await
                .unwrap();
            assert_eq!(asking.state, TalkState::Asking);

            assert_eq!(synced(&crew, &talks, &d, &person).await, (1, 0));
            assert_eq!(synced(&crew, &talks, &d, &person).await, (0, 0));
            let open = d.store().items_keyed_from(TALK_KEY).await.unwrap();
            assert_eq!(open.len(), 1, "one item for the request: {open:?}");
            let item = &open[0];
            let n = crew
                .needs_listed()
                .await
                .unwrap()
                .into_iter()
                .find(|n| n.id == item.id)
                .expect("in the list");
            assert_eq!((n.kind, n.state), (NeedsKind::Approval, NeedsState::Open));
            assert!(
                n.title.starts_with("Robin wants to talk to lattice"),
                "{}",
                n.title
            );
            assert!(n.what.contains("the changelog"), "{}", n.what);
            assert_eq!(n.talk, Some(TalkRef { id: asking.id }));

            for act in [
                NeedsAct::Dismiss,
                NeedsAct::Delegate,
                NeedsAct::Answer(APPROVE_ALL.into()),
            ] {
                assert!(
                    matches!(
                        crew.needs_act(item.id, act, None).await,
                        Err(ItemRefused::Cant(_))
                    ),
                    "only its own decisions settle it"
                );
            }
            assert!(n.what.contains(TALK_ON_ITS_CARD), "{}", n.what);
            let at = TalkRef { id: asking.id };
            let still_asks = async |by: &str| {
                let (talk, _) = talks
                    .talk(&person, asking.id, 0, chrono::Utc::now())
                    .await
                    .unwrap();
                assert_eq!(talk.state, TalkState::Asking, "{by}");
            };
            let on_its_card = || Err(ItemRefused::Cant(TALK_ON_ITS_CARD.into()));
            for allows in ["Allow once", "Allow for this pair", " allow ONCE "] {
                let act = NeedsAct::Answer(allows.into());
                let listed = crew.needs_act(item.id, act, None).await;
                assert_eq!(listed.map(drop), on_its_card(), "the list: {allows}");
                let chat = crew.answer_item(item.id, allows).await;
                assert_eq!(chat.map(drop), on_its_card(), "the chat: {allows}");
                still_asks(allows).await;
            }
            for verdict in [Verdict::Allow, Verdict::Approve, Verdict::ForEveryone] {
                let decided = crew.decide_talk_in(&talks, at, verdict).await;
                assert_eq!(decided, on_its_card(), "{verdict:?}");
                still_asks("a verdict").await;
            }
            crew.decide_talk_in(&talks, at, Verdict::No).await.unwrap();
            let (talk, _) = talks
                .talk(&person, asking.id, 0, chrono::Utc::now())
                .await
                .unwrap();
            assert_eq!(talk.state, TalkState::Declined);
            assert_eq!(synced(&crew, &talks, &d, &person).await, (0, 1));
            assert_eq!(
                result_of(&crew, item.id).await.as_deref(),
                Some("You said no.")
            );
            assert!(matches!(
                crew.decide_talk_in(&talks, at, Verdict::No).await,
                Err(ItemRefused::Closed)
            ));
        })
        .await;
    })
    .await;
}

/// However much it would share, its item says where to allow it.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_request_still_says_where_to_allow_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        with_test_pool(PgTalks::build_pool, |talks| async move {
            let talks = PgTalks::with_pool(talks).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let person = uuid::Uuid::new_v4().to_string();
            let (crew, d) = talks_hub(&base, pool, &person).await;
            crate::notices::install(&Default::default()).await.unwrap();
            let long = NewTalk {
                shares: vec!["the changelog and its notes ".repeat(10); 5],
                ..asks(&person, "lattice")
            };
            let now = chrono::Utc::now();
            talks.start(long, None, now).await.unwrap();
            assert_eq!(synced(&crew, &talks, &d, &person).await, (1, 0));
            let listed = crew.needs_listed().await.unwrap();
            let item = listed.iter().find(|n| n.talk.is_some()).unwrap();
            assert!(item.what.contains(TALK_ON_ITS_CARD), "{}", item.what);
        })
        .await;
    })
    .await;
}

/// One an older hub opened, or an older replica opens still, offers all
/// three: wherever it is read, only No is left of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_opened_with_its_yeses_offers_only_no() {
    use workforce_desk::open_item::{NewItem, OpenKind};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (_crew, d) = talks_hub(&base, pool, "p").await;
        let three = ["Allow once", "Allow for this pair", NO].map(str::to_string);
        let asked = |key: String| NewItem {
            dedupe_key: key,
            options: three.to_vec(),
            cant_decide: Some("Only you decide".into()),
            ..NewItem::ask("desk", OpenKind::Ask, None, "May they talk?")
        };
        let talk = TalkRef {
            id: uuid::Uuid::new_v4(),
        };
        for (key, left) in [
            (talk.key(), vec![NO.to_string()]),
            ("asked:q1".into(), three.to_vec()),
        ] {
            d.store().item_open(&asked(key.clone())).await.unwrap();
            let kept = d.store().items_keyed_from(&key).await.unwrap();
            for full in [true, false] {
                assert_eq!(kept[0].mention_at(full).options, left, "{key}");
            }
        }
    })
    .await;
}

/// The card's own route allows it, once its hub is linked and its agent
/// takes talks, and that closes its item.
#[tokio::test(flavor = "multi_thread")]
async fn the_cards_own_route_allows_a_request_and_closes_its_item() {
    use crate::desk_board_sync::tests::local_hub;
    use axum::http::StatusCode;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        with_test_pool(PgTalks::build_pool, |talks| async move {
            let talks = Arc::new(PgTalks::with_pool(talks).await.unwrap());
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let (overseer, crew, d, _llm) =
                overseeing(&base, pool, "ok", "[oversight]\nenabled = true\n", &[]).await;
            crate::notices::install(&Default::default()).await.unwrap();
            let mut local = local_hub(d.clone(), &base.join("local"));
            let person = local.person.id.to_string();
            let dm = overseer
                .sessions
                .get_or_create(DESK_CHANNEL, &person, "desk")
                .unwrap();
            overseer.sessions.save(&dm).unwrap();

            let listing = axum::Router::new().route(
                "/mcp/agents",
                axum::routing::get(|| async {
                    axum::Json(json!({ "agents": [{ "id": "lattice", "talks": true }] }))
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, listing).await });
            let link = json!({ "name": "Harbor", "url": url,
                "token": "wfr_abcdefghijklmnopqrstuvwxyz0123" });
            let linked = local
                .send("PUT", "/api/desk/sync-hubs/harbor-example", link)
                .await;
            assert_eq!(linked.0, StatusCode::OK, "{}", linked.1);

            let asking = NewTalk {
                agent: "desk".into(),
                hub: "harbor-example".into(),
                ..asks(&person, "lattice")
            };
            let long_ago = chrono::Utc::now() - chrono::TimeDelta::minutes(5);
            let asking = talks.start(asking, None, long_ago).await.unwrap();
            assert_eq!(synced(&crew, &talks, &d, &person).await, (1, 0));
            let item = d.store().items_keyed_from(TALK_KEY).await.unwrap()[0].id;

            local.app = crate::agent_talks::router(
                Arc::clone(&local.fx.state),
                d.clone(),
                Some(Arc::clone(&talks)),
            );
            let decide = format!("/api/desk/agent-talks/{}/decide", asking.id);
            let allowed = local
                .send("POST", &decide, json!({ "choice": "once" }))
                .await;
            assert_eq!(allowed.0, StatusCode::OK, "{}", allowed.1);
            let (talk, _) = talks
                .talk(&person, asking.id, 0, chrono::Utc::now())
                .await
                .unwrap();
            assert_eq!(talk.state, TalkState::Open);
            assert_eq!(synced(&crew, &talks, &d, &person).await, (0, 1));
            assert_eq!(
                result_of(&crew, item).await.as_deref(),
                Some("You allowed it once.")
            );
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_decided_on_its_card_settles_its_item() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        with_test_pool(PgTalks::build_pool, |talks| async move {
            let talks = PgTalks::with_pool(talks).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let person = uuid::Uuid::new_v4().to_string();
            let (crew, d) = talks_hub(&base, pool, &person).await;
            crate::notices::install(&Default::default()).await.unwrap();
            let now = chrono::Utc::now();
            let pair = talks
                .start(asks(&person, "lattice"), None, now)
                .await
                .unwrap();
            let once = talks
                .start(asks(&person, "other"), None, now)
                .await
                .unwrap();
            assert_eq!(synced(&crew, &talks, &d, &person).await, (2, 0));
            let item_of = |id| {
                let d = &d;
                async move {
                    d.store()
                        .items_keyed_from(TALK_KEY)
                        .await
                        .unwrap()
                        .into_iter()
                        .find(|i| i.dedupe_key == TalkRef { id }.key())
                        .expect("its item")
                        .id
                }
            };
            let (pair_item, once_item) = (item_of(pair.id).await, item_of(once.id).await);

            let origin = Some("https://patchwork.example");
            for (id, choice) in [(pair.id, Choice::Pair), (once.id, Choice::Once)] {
                talks
                    .decide(&person, id, choice, None, origin, now)
                    .await
                    .unwrap();
            }
            assert_eq!(synced(&crew, &talks, &d, &person).await, (0, 2));
            assert_eq!(
                result_of(&crew, pair_item).await.as_deref(),
                Some("You allowed this pair.")
            );
            assert_eq!(
                result_of(&crew, once_item).await.as_deref(),
                Some("You allowed it once.")
            );
        })
        .await;
    })
    .await;
}
