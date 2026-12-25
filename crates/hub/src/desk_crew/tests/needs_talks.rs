//! Requests to talk in the person's Needs you list (DW-1020): each talk an
//! agent asks is one item, decided only by the person's Allow once, Allow
//! for this pair or No, given as theirs; allowing needs its hub linked; a
//! request decided anywhere else settles it.

use super::*;
use crate::agent_talks::{Choice, NewTalk, PgTalks, TalkState};
use workforce_desk::crew::{ItemRefused, NeedsAct};
use workforce_desk::needs_you::approvals::{TalkRef, Verdict, APPROVE_ALL, TALK_KEY};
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
            let at = TalkRef { id: asking.id };
            assert!(
                matches!(
                    crew.decide_talk_in(&talks, at, Verdict::Allow).await,
                    Err(ItemRefused::Cant(_))
                ),
                "allowing needs its hub linked"
            );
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
