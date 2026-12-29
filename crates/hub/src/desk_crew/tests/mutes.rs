//! What the person muted reaches them by nothing (DW-1303): a muted
//! session's questions wait, its boss is told, and once the mute is over
//! each is put to them once, with no popups all at once.

use super::*;
use workforce_desk::mutes::{MuteFor, MuteOf};
use workforce_desk::open_item::OpenItem;

const ACT: &str = "[oversight]\nenabled = true\nlevel = \"act\"\n";

async fn notices() -> Arc<dyn crate::notices::NoticeStore> {
    crate::notices::install(&Default::default()).await.unwrap()
}

/// How many popups are up of the items `ids`.
async fn popups(ids: &[uuid::Uuid]) -> usize {
    notices()
        .await
        .open_items(PERSON)
        .await
        .unwrap()
        .iter()
        .filter(|(_, item)| ids.contains(item))
        .count()
}

/// Session `s` asks the person `text`, by way of its boss who can't decide
/// it: the item it is, its card seen to.
async fn given(crew: &Arc<CrewHub>, d: &Desk, s: uuid::Uuid, text: &str) -> OpenItem {
    let asked = d
        .line_call(
            s,
            "ask",
            &json!({"to": "desk", "text": text, "wait_seconds": 60}),
            Some(std::time::Duration::from_millis(10)),
        )
        .await
        .unwrap();
    let ask: uuid::Uuid = serde_json::from_value(asked["id"].clone()).unwrap();
    let why = "It can't be undone.";
    crew.escalate(ask, &By::manager("desk", "Desk", why), why, vec![], None)
        .await
        .unwrap();
    eventually("its item", async || {
        d.store().item_of_line(ask).await.unwrap()
    })
    .await
}

async fn mute(d: &Desk, s: uuid::Uuid, how: MuteFor) {
    d.mute(MuteOf::Session(s), how).await.unwrap();
}

/// The cards held now, due: as a minute later finds them.
async fn a_minute_on(crew: &Arc<CrewHub>, d: &Desk) {
    for card in d.store().cards_held("desk").await.unwrap() {
        let due = chrono::Utc::now() - chrono::Duration::seconds(1);
        d.store().card_put_off(card.id, due).await.unwrap();
    }
    crew.post_due_cards().await;
}

fn cards(overseer: &AgentService) -> usize {
    super::items::dm_posts(overseer, "acme-web asks:").len()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_muted_sessions_questions_wait_and_come_once_with_no_popups_when_it_is_over() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        mute(&d, s.id, MuteFor::Always).await;

        let mut ids = Vec::new();
        for q in [
            "May I erase the staging records?",
            "May I rotate the preview keys?",
            "May I archive the old invoices?",
        ] {
            ids.push(given(&crew, &d, s.id, q).await.id);
        }
        eventually("every card held", async || {
            (d.store().cards_held("desk").await.unwrap().len() == 3).then_some(())
        })
        .await;
        crew.look_at_items().await;
        a_minute_on(&crew, &d).await;
        assert_eq!(cards(&overseer), 0, "nothing of it is put to them");
        assert_eq!(popups(&ids).await, 0);
        assert_eq!(
            d.store().cards_held("desk").await.unwrap().len(),
            3,
            "kept, none dropped"
        );
        assert!(crew.needs_listed().await.unwrap().is_empty());

        mute(&d, s.id, MuteFor::Off).await;
        a_minute_on(&crew, &d).await;
        a_minute_on(&crew, &d).await;
        assert_eq!(cards(&overseer), 3, "each once");
        assert!(
            super::items::dm_posts(&overseer, "acme-web asks:")
                .iter()
                .all(|m| {
                    let mark = m.desk.as_ref().unwrap();
                    mark.notify == Some(false) && mark.said.as_deref() == Some("muted")
                }),
            "and none of them notifies"
        );
        assert_eq!(popups(&ids).await, 0, "and never popping up all at once");
        assert_eq!(crew.needs_listed().await.unwrap().len(), 3);

        // What it asks from here on pops up as ever.
        let after = given(&crew, &d, s.id, "May I drop the unused index?").await;
        eventually("its popup", async || {
            (popups(&[after.id]).await == 1).then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn muting_a_session_takes_down_what_it_had_up_and_leaves_the_others() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let loud = new_session(&d, dir.path(), "acme-web").await;
        let other = new_session(&d, dir.path(), "acme-api").await;
        let up = given(&crew, &d, loud.id, "May I erase the staging records?").await;
        let kept = given(&crew, &d, other.id, "May I raise the API's rate limit?").await;
        eventually("both popups", async || {
            (popups(&[up.id, kept.id]).await == 2).then_some(())
        })
        .await;

        mute(&d, loud.id, MuteFor::Hour).await;
        crew.needs_moved().await;
        assert_eq!(popups(&[up.id]).await, 0);
        assert_eq!(popups(&[kept.id]).await, 1);
        let listed = crew.needs_listed().await.unwrap();
        assert_eq!(
            listed.iter().map(|n| n.id).collect::<Vec<_>>(),
            [kept.id],
            "listed again once it is over"
        );

        // Due a nudge while muted: none comes, and none is spent.
        let due = chrono::Utc::now() - chrono::Duration::minutes(1);
        d.store()
            .item_nudge_planned(up.id, up.nudges, due)
            .await
            .unwrap();
        crew.look_at_items().await;
        let now = d.store().open_item(up.id).await.unwrap().unwrap();
        assert_eq!(now.nudges, up.nudges);
        assert_eq!(popups(&[up.id]).await, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_is_told_what_is_muted_and_cant_put_it_to_the_person() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        let tool = |name: &str| {
            super::super::tools::CrewTool::for_level(&crew, "desk", &Default::default(), false)
                .into_iter()
                .find(|t| workforce_agent::tools::Tool::name(t) == name)
                .unwrap()
        };
        let seen = async || {
            workforce_agent::tools::Tool::execute(&tool("crew.overview"), json!({}))
                .await
                .unwrap()
                .output
                .to_string()
        };
        assert!(seen().await.contains("Nothing of theirs is muted"));
        mute(&d, s.id, MuteFor::Always).await;
        let told = seen().await;
        assert!(told.contains("Muted now: acme-web"), "{told}");
        assert!(told.contains("until they turn it back on"), "{told}");

        let asked = workforce_agent::tools::Tool::execute(
            &tool(super::super::items::ASK),
            json!({
                "text": "May acme-web erase the staging records?",
                "session_id": s.id,
                "options": ["Yes", "No"],
            }),
        )
        .await
        .unwrap();
        let said = asked.output.to_string();
        assert!(said.contains("Not asked: The person muted it"), "{said}");
        assert!(d
            .store()
            .items_not_closed(Some("desk"))
            .await
            .unwrap()
            .is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_mutes_a_session_or_its_project_only_on_the_persons_word() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        let (_, oversight) = crew.overseer_service().unwrap();
        let b = super::super::tools::Bound {
            seen: crew.desk.seen_by(&oversight.scope),
            service: Arc::clone(&overseer),
            oversight,
            turn: workforce_desk::crew::Turn::Main,
        };
        let ask = json!({ "session_id": s.id, "for": "tomorrow" });
        let refused = crew.mute_tool(&b, &ask).await.unwrap_err();
        assert!(refused.contains("Only the person"), "{refused}");
        assert!(d.muted(s.id).is_none());

        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crew.person_turns
            .lock()
            .insert(dm.id.clone(), "mute acme-web until tomorrow".into());
        let as_asked = |input: Value| {
            workforce_agent::runner::CURRENT_SESSION_ID.scope(dm.id.clone(), {
                let (crew, b) = (&crew, &b);
                async move { crew.mute_tool(b, &input).await }
            })
        };
        let changed = as_asked(ask).await.unwrap();
        assert!(changed.as_str().unwrap().starts_with("Changed."));
        assert!(d.muted(s.id).unwrap().until.is_some());

        as_asked(json!({ "session_id": s.id, "for": "off" }))
            .await
            .unwrap();
        assert!(d.muted(s.id).is_none());
        as_asked(json!({ "session_id": s.id, "project": true, "for": "always" }))
            .await
            .unwrap();
        assert_eq!(
            d.muted(s.id).unwrap().by,
            workforce_desk::mutes::MutedBy::Project
        );
        crew.person_turns.lock().remove(&dm.id);
    })
    .await;
}

/// What an agent sends of a muted session is kept in History alone: no
/// popup, nothing read aloud and no Slack copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_notification_that_opens_a_muted_session_stays_in_history() {
    use crate::notices::send::{ride, Sending};
    use workforce_core::desk::{Importance, NoticeOpen};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let store = notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (overseer, _crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let muted = new_session(&d, dir.path(), "acme-web").await;
        let other = new_session(&d, dir.path(), "acme-api").await;
        mute(&d, muted.id, MuteFor::Hour).await;
        let shows = async |s: uuid::Uuid| {
            let sending = Sending {
                title: format!("{s} is done"),
                body: String::new(),
                open: Some(NoticeOpen::Session(s.to_string())),
                importance: Importance::Important,
                key: None,
                exempt: true,
                item: None,
            };
            ride(
                Arc::clone(&store),
                &overseer,
                PERSON,
                sending,
                chrono::Utc::now(),
            )
            .await
            .unwrap()
            .is_some()
        };
        assert!(!shows(muted.id).await);
        assert!(shows(other.id).await);
    })
    .await;
}
