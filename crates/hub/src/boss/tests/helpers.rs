//! DW-1231 §2 on the hub's own turn loop: main hands what takes longer to
//! a helper and stays free; each helper answers under its own request,
//! beside the others, and main hears of it without being woken; a stopped
//! helper's request is main's again, and one answer never closes another.

use serde_json::json;

use super::*;
use crate::boss::store::ChannelState;
use crate::boss::work::{self, asks};

/// The handle of the person's words `text`, as the hub records them.
fn handle_of(c: &Conversation, text: &str) -> String {
    work::handle(asks::ask_id(c.id, text))
}

/// What begins the first round of the helper on the ask `handle`.
fn brief_of(handle: &str) -> String {
    format!("You are at work on ask {handle}")
}

/// The row of main's DM the helper on `text`, words the hub recorded,
/// hangs on, as the id its answer replies to.
fn row_of(c: &Conversation, text: &str) -> Uuid {
    Uuid::new_v5(
        &c.id,
        format!("helper:{}", asks::ask_id(c.id, text)).as_bytes(),
    )
}

/// The helper of `c`'s for the ask of `text`, once it has one, archived or
/// not.
async fn helper_on(kept: &Kept, c: &Conversation, text: &str) -> Conversation {
    let ask = asks::ask_id(c.id, text);
    eventually("its helper", async || {
        kept.store
            .children(c.id, true)
            .await
            .unwrap()
            .into_iter()
            .find(|h| h.child.as_ref().and_then(|k| k.helps()) == Some(ask))
    })
    .await
}

/// What the message saying `said` in the person's DM replies to.
fn replying_to(hub: &Hub, said: &str) -> Option<Uuid> {
    hub.overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .and_then(|dm| {
            dm.messages
                .iter()
                .find(|m| m.content.contains(said))
                .and_then(|m| m.desk.as_ref())
                .and_then(|mark| mark.in_reply_to)
        })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_answers_under_its_request_and_main_hears_of_it_unwoken() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let asked = "Find why the export is slow.";
        let handle = handle_of(&c, asked);
        hub.calls(
            asked,
            "crew.helper",
            json!({ "action": "start", "ask": handle, "brief": "Look at its queries." }),
        )
        .await;
        let said = "The export scans every row: an index on its date fixes it.";
        hub.calls(
            &brief_of(&handle),
            "crew.tell_person",
            json!({ "text": said, "done": true }),
        )
        .await;

        hub.tell(&c, NoticeKind::Person, asked).await;

        eventually("the helper's answer", async || {
            (hub.posted(said) == 1).then_some(())
        })
        .await;
        assert_eq!(
            replying_to(&hub, said),
            Some(row_of(&c, asked)),
            "under the request it answers"
        );
        let ask = store
            .item(asks::ask_id(c.id, asked))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ask.state, ItemState::Done);
        let helper = helper_on(&kept, &c, asked).await;
        eventually("archived once answered", async || {
            let now = store.conversation(helper.id).await.unwrap().unwrap();
            (now.child.unwrap().state == ChannelState::Archived).then_some(())
        })
        .await;
        let brief = kept.texts(helper.id, "handed").await;
        assert!(
            brief
                .iter()
                .any(|b| b.contains(asked) && b.contains("Look at its queries.")),
            "briefed with the person's words and main's: {brief:?}"
        );
        let heard = kept.texts(c.id, "channel").await;
        assert!(
            heard.iter().any(|t| t.contains("answered the person")),
            "main heard of it: {heard:?}"
        );
        assert!(
            kept.inbox(c.id)
                .await
                .iter()
                .filter(|r| r.kind == "channel")
                .all(|r| r.state == "pending" && r.gives == 0),
            "and wasn't woken for it"
        );
        assert!(
            !hub.sent()
                .await
                .iter()
                .any(|b| b.contains("answered the person")),
            "no round of main's ran for it"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn main_answers_at_once_while_a_helper_works_and_another_answers_beside_it() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;

        let slow = "Audit every migration for locks.";
        let slow_handle = handle_of(&c, slow);
        hub.calls(
            slow,
            "crew.helper",
            json!({ "action": "start", "ask": slow_handle, "brief": "Read each one." }),
        )
        .await;
        hub.stalls(&brief_of(&slow_handle)).await;
        hub.tell(&c, NoticeKind::Person, slow).await;
        let busy = helper_on(&kept, &c, slow).await;
        eventually("its helper at work", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(&brief_of(&slow_handle)))
                .then_some(())
        })
        .await;

        let other = "Check the nightly build.";
        let other_handle = handle_of(&c, other);
        hub.calls(
            other,
            "crew.helper",
            json!({ "action": "start", "ask": other_handle }),
        )
        .await;
        let built = "The nightly build is green.";
        hub.calls(
            &brief_of(&other_handle),
            "crew.tell_person",
            json!({ "text": built, "done": true }),
        )
        .await;
        hub.tell(&c, NoticeKind::Person, other).await;
        eventually("the second helper answers beside the first", async || {
            (hub.posted(built) == 1).then_some(())
        })
        .await;
        assert_eq!(replying_to(&hub, built), Some(row_of(&c, other)));

        let quick = "What time is the standup?";
        let at = "The standup is at 10:00.";
        hub.calls(
            quick,
            "crew.tell_person",
            json!({ "text": at, "done": true, "ask": handle_of(&c, quick) }),
        )
        .await;
        hub.tell(&c, NoticeKind::Person, quick).await;
        eventually("main answers itself meanwhile", async || {
            (hub.posted(at) == 1).then_some(())
        })
        .await;

        let slow_ask = store.item(asks::ask_id(c.id, slow)).await.unwrap().unwrap();
        assert!(slow_ask.state.is_open(), "nobody else's answer closed it");
        assert_eq!(slow_ask.held_by, Some(busy.id), "still its helper's");
        for done in [other, quick] {
            let ask = store.item(asks::ask_id(c.id, done)).await.unwrap().unwrap();
            assert_eq!(ask.state, ItemState::Done, "{done}");
        }

        let stop = "Stop the migration audit.";
        hub.calls(
            stop,
            "crew.helper",
            json!({ "action": "stop", "helper": busy.id.to_string() }),
        )
        .await;
        hub.tell(&c, NoticeKind::Person, stop).await;
        eventually("stopped, its request main's again", async || {
            let now = store.conversation(busy.id).await.unwrap().unwrap();
            let ask = store.item(asks::ask_id(c.id, slow)).await.unwrap().unwrap();
            (now.child.unwrap().state == ChannelState::Archived && ask.held_by == c.holds())
                .then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_answer_said_done_never_closes_two_of_the_persons_requests() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let (first, second) = ("Rename the export job.", "Bump its timeout.");
        let said = "Renamed it.";
        hub.calls(
            second,
            "crew.tell_person",
            json!({ "text": said, "done": true }),
        )
        .await;

        hub.record(&c, NoticeKind::Person, first).await;
        hub.tell(&c, NoticeKind::Person, second).await;

        eventually("the tell refused, naming both", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| {
                    b.contains("2 of their messages are open")
                        && b.contains(&handle_of(&c, first))
                        && b.contains(&handle_of(&c, second))
                })
                .then_some(())
        })
        .await;
        assert_eq!(hub.posted(said), 0, "not told");
        for words in [first, second] {
            let ask = store
                .item(asks::ask_id(c.id, words))
                .await
                .unwrap()
                .unwrap();
            assert!(ask.state.is_open(), "{words} still open");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_starting_a_helper_on_one_request_make_one_briefed_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        let asked = "Find the flaky test.";
        hub.record(&c, NoticeKind::Person, asked).await;
        let words = kept.store.pending(c.id, 10).await.unwrap();
        asks::track(kept.store.as_ref(), &c, &words).await.unwrap();
        let ask = kept
            .store
            .item(asks::ask_id(c.id, asked))
            .await
            .unwrap()
            .unwrap();
        let replica = Bosses::local(kept.store.clone());
        let sessions = hub.overseer.sessions.as_ref();

        let (one, two) = tokio::join!(
            crate::boss::helpers::start(&hub.bosses, sessions, &c, &ask, "", chrono_tz::UTC),
            crate::boss::helpers::start(&replica, sessions, &c, &ask, "", chrono_tz::UTC),
        );
        let (one, two) = (one.unwrap(), two.unwrap());

        assert_eq!(one.id, two.id, "one helper");
        assert_eq!(kept.texts(one.id, "handed").await.len(), 1, "briefed once");
        assert_eq!(
            kept.store.item(ask.id).await.unwrap().unwrap().held_by,
            Some(one.id)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_main_turn_past_its_soft_time_is_told_once_to_hand_the_rest_to_a_helper() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let timing = Timing {
            front_soft: std::time::Duration::ZERO,
            ..FAST
        };
        let hub = Hub::timed(dir.path(), pool, &kept, &conversing(""), timing).await;
        let c = hub.conversation().await;
        let asked = "Review every open pull request.";
        hub.calls(asked, "crew.helper", json!({ "action": "list" }))
            .await;

        hub.tell(&c, NoticeKind::Person, asked).await;

        let told = eventually("told to hand it over", async || {
            hub.sent()
                .await
                .into_iter()
                .find(|b| b.contains(crate::boss::front::RUNNING_LONG))
        })
        .await;
        assert_eq!(
            told.matches(crate::boss::front::RUNNING_LONG).count(),
            1,
            "once a turn: {told}"
        );
    })
    .await;
}
