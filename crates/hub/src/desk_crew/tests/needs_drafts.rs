//! Slack drafts in the person's Needs you list (DW-1020): each draft an
//! agent keeps for them is one item, decided only by the person's Send or
//! Don't send, given as theirs; a draft answered on its card settles it,
//! and one shown again is asked again.

use super::*;
use crate::slack_reading::api::HttpSlack;
use crate::slack_reading::sending::{Draft, DraftState, Voice};
use crate::slack_reading::store::PgSlackRules;
use crate::slack_reading::Reader;
use workforce_desk::crew::{ItemRefused, NeedsAct};
use workforce_desk::needs_you::approvals::{DraftRef, Verdict, APPROVE_ALL, DRAFT_KEY};
use workforce_desk::needs_you::{NeedsKind, NeedsState};

/// Robin's draft to #ops in Acme for `person`, waiting on them.
fn drafted(person: &str) -> Draft {
    let at = chrono::Utc::now();
    Draft {
        id: uuid::Uuid::new_v4(),
        person: person.into(),
        agent: "robin".into(),
        voice: Voice::Person,
        team: "T1".into(),
        workspace: "Acme".into(),
        bot: None,
        boss: None,
        channel: Some("C0OPS".into()),
        target: "C0OPS".into(),
        target_name: "#ops".into(),
        direct: false,
        thread_ts: None,
        quote: None,
        text: "The release notes are ready".into(),
        state: DraftState::Held,
        why: None,
        sent_ts: None,
        permalink: None,
        created_at: at,
        updated_at: at,
    }
}

/// A hub whose boss oversees Robin, with `person`'s DM open: the crew and
/// its Desk.
async fn drafts_hub(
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

/// The crew's draft items synced with `reader`'s drafts: how many opened
/// and closed.
async fn synced(crew: &CrewHub, reader: &Reader, d: &Desk, person: &str) -> (usize, usize) {
    let open = d.store().items_keyed_from(DRAFT_KEY).await.unwrap();
    crew.sync_drafts(reader, person, &open.iter().collect::<Vec<_>>())
        .await
}

/// The open item of draft `id`.
async fn item_of(d: &Desk, id: uuid::Uuid) -> uuid::Uuid {
    d.store()
        .items_keyed_from(DRAFT_KEY)
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.dedupe_key == DraftRef { id }.key())
        .expect("its item")
        .id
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
async fn a_draft_is_one_item_the_person_alone_sends_or_not() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        with_test_pool(PgSlackRules::build_pool, |drafts| async move {
            let store = Arc::new(PgSlackRules::with_pool(drafts).await.unwrap());
            let reader = Reader::new(
                Arc::new(HttpSlack::new("http://127.0.0.1:9")),
                store.clone(),
            );
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let person = uuid::Uuid::new_v4().to_string();
            let (crew, d) = drafts_hub(&base, pool, &person).await;
            crate::notices::install(&Default::default()).await.unwrap();
            let draft = drafted(&person);
            store.keep_draft(&draft).await.unwrap();
            store.keep_draft(&drafted("someone-else")).await.unwrap();

            assert_eq!(synced(&crew, &reader, &d, &person).await, (1, 0));
            assert_eq!(synced(&crew, &reader, &d, &person).await, (0, 0));
            let item = item_of(&d, draft.id).await;
            let n = crew
                .needs_listed()
                .await
                .unwrap()
                .into_iter()
                .find(|n| n.id == item)
                .expect("in the list");
            assert_eq!((n.kind, n.state), (NeedsKind::Approval, NeedsState::Open));
            assert!(
                n.title
                    .starts_with("Robin wants to post to #ops in Acme, as you"),
                "{}",
                n.title
            );
            assert!(n.what.contains("release notes"), "{}", n.what);
            assert_eq!(n.draft, Some(DraftRef { id: draft.id }));
            for act in [
                NeedsAct::Dismiss,
                NeedsAct::Delegate,
                NeedsAct::Answer(APPROVE_ALL.into()),
            ] {
                assert!(
                    matches!(
                        crew.needs_act(item, act, None).await,
                        Err(ItemRefused::Cant(_))
                    ),
                    "only its own decisions settle it"
                );
            }

            let at = DraftRef { id: draft.id };
            let Err(ItemRefused::Cant(why)) =
                crew.decide_draft_in(&reader, at, Verdict::Approve).await
            else {
                panic!("a send with no sign-in isn't taken");
            };
            assert!(why.contains("signed Desk out"), "{why}");
            let kept = store.draft(&person, draft.id).await.unwrap().unwrap();
            assert_eq!(kept.state, DraftState::Held, "it waits again");
            assert_eq!(synced(&crew, &reader, &d, &person).await, (0, 0));

            crew.decide_draft_in(&reader, at, Verdict::No)
                .await
                .unwrap();
            assert_eq!(
                store.draft(&person, draft.id).await.unwrap().unwrap().state,
                DraftState::Discarded
            );
            assert_eq!(synced(&crew, &reader, &d, &person).await, (0, 1));
            assert_eq!(
                result_of(&crew, item).await.as_deref(),
                Some("You didn't send it.")
            );
            assert!(matches!(
                crew.decide_draft_in(&reader, at, Verdict::No).await,
                Err(ItemRefused::Closed)
            ));
            assert!(matches!(
                crew.decide_draft_in(&reader, at, Verdict::Allow).await,
                Err(ItemRefused::Cant(_))
            ));

            store.restore(&person, draft.id).await.unwrap().unwrap();
            assert_eq!(
                synced(&crew, &reader, &d, &person).await,
                (1, 0),
                "shown again, it is asked again"
            );
            assert_ne!(item_of(&d, draft.id).await, item);
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_answered_on_its_card_settles_its_item() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        with_test_pool(PgSlackRules::build_pool, |drafts| async move {
            let store = Arc::new(PgSlackRules::with_pool(drafts).await.unwrap());
            let reader = Reader::new(
                Arc::new(HttpSlack::new("http://127.0.0.1:9")),
                store.clone(),
            );
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let person = uuid::Uuid::new_v4().to_string();
            let (crew, d) = drafts_hub(&base, pool, &person).await;
            crate::notices::install(&Default::default()).await.unwrap();
            let (sent, unsure) = (drafted(&person), drafted(&person));
            let gone = Draft {
                team: "T2".into(),
                ..drafted(&person)
            };
            for draft in [&sent, &unsure, &gone] {
                store.keep_draft(draft).await.unwrap();
            }
            assert_eq!(synced(&crew, &reader, &d, &person).await, (3, 0));
            let (sent_item, unsure_item, gone_item) = (
                item_of(&d, sent.id).await,
                item_of(&d, unsure.id).await,
                item_of(&d, gone.id).await,
            );

            for draft in [&sent, &unsure] {
                store.claim(&person, draft.id, None).await.unwrap().unwrap();
            }
            assert_eq!(
                synced(&crew, &reader, &d, &person).await,
                (0, 0),
                "a draft being sent still waits"
            );
            store
                .settle(
                    sent.id,
                    DraftState::Sent,
                    None,
                    Some(("1.2", "https://acme.slack.com/x")),
                )
                .await
                .unwrap()
                .unwrap();
            store
                .settle(
                    unsure.id,
                    DraftState::Unsure,
                    Some("Slack didn't answer."),
                    None,
                )
                .await
                .unwrap()
                .unwrap();
            store.forget_team(&person, "T2").await.unwrap();
            assert_eq!(synced(&crew, &reader, &d, &person).await, (0, 3));
            assert_eq!(
                result_of(&crew, sent_item).await.as_deref(),
                Some("You sent it.")
            );
            assert!(result_of(&crew, unsure_item)
                .await
                .is_some_and(|r| r.contains("check Slack")));
            assert_eq!(
                result_of(&crew, gone_item).await.as_deref(),
                Some("The draft is gone.")
            );
        })
        .await;
    })
    .await;
}
