//! DW-1231 §2 on the hub's own turn loop: main hands what takes longer to
//! a helper and stays free; each helper answers under its own request,
//! beside the others, and main hears of it without being woken; a stopped
//! helper's request is main's again, and one answer never closes another.

use serde_json::json;

use super::*;
use crate::boss::store::ChannelState;
use crate::boss::work::{self, asks};

/// The id of the person's message `text` in main's DM.
fn message_of(text: &str) -> String {
    Uuid::new_v5(&Uuid::nil(), text.as_bytes()).to_string()
}

/// The key the person's message `text` in main's DM is kept by.
fn dm(text: &str) -> String {
    format!("dm:{}", message_of(text))
}

/// The ask of the person's message `text`.
fn ask_of(c: &Conversation, text: &str) -> Uuid {
    asks::ask_id(c.id, &dm(text))
}

/// The handle of the person's message `text`, as main is given it.
fn handle_of(c: &Conversation, text: &str) -> String {
    work::handle(ask_of(c, text))
}

/// What begins the first round of the helper on the ask `handle`.
fn brief_of(handle: &str) -> String {
    format!("You are at work on ask {handle}")
}

/// The row of main's DM the person's message `text` is, which the answer
/// of the helper on it replies to.
fn row_of(c: &Conversation, text: &str) -> Uuid {
    Uuid::new_v5(&c.id, message_of(text).as_bytes())
}

/// Until the ask `id` is closed as done.
async fn done(store: &dyn BossStore, id: Uuid) {
    eventually("closed as done", async || {
        store
            .item(id)
            .await
            .unwrap()
            .filter(|ask| ask.state == ItemState::Done)
    })
    .await;
}

/// The person says `text` in main's DM, waking it when `wake`.
async fn says(hub: &Hub, c: &Conversation, text: &str, wake: bool) {
    hub.bosses
        .store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: dm(text),
            text: text.into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
    if wake {
        hub.bosses.bus.kick(c.id).await;
    }
}

/// The helper of `c`'s for the ask of `text`, once it has one, archived or
/// not.
async fn helper_on(kept: &Kept, c: &Conversation, text: &str) -> Conversation {
    let ask = ask_of(c, text);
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

        says(&hub, &c, asked, true).await;

        eventually("the helper's answer", async || {
            (hub.posted(said) == 1).then_some(())
        })
        .await;
        assert_eq!(
            replying_to(&hub, said),
            Some(row_of(&c, asked)),
            "under the request it answers"
        );
        done(store, ask_of(&c, asked)).await;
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
        says(&hub, &c, slow, true).await;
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
        says(&hub, &c, other, true).await;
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
        says(&hub, &c, quick, true).await;
        eventually("main answers itself meanwhile", async || {
            (hub.posted(at) == 1).then_some(())
        })
        .await;

        let slow_ask = store.item(ask_of(&c, slow)).await.unwrap().unwrap();
        assert!(slow_ask.state.is_open(), "nobody else's answer closed it");
        assert_eq!(slow_ask.held_by, Some(busy.id), "still its helper's");
        for answered in [other, quick] {
            done(store, ask_of(&c, answered)).await;
        }

        let stop = "Stop the migration audit.";
        hub.calls(
            stop,
            "crew.helper",
            json!({ "action": "stop", "helper": busy.id.to_string() }),
        )
        .await;
        says(&hub, &c, stop, true).await;
        eventually("stopped, its request main's again", async || {
            let now = store.conversation(busy.id).await.unwrap().unwrap();
            let ask = store.item(ask_of(&c, slow)).await.unwrap().unwrap();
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

        says(&hub, &c, first, false).await;
        says(&hub, &c, second, true).await;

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
            let ask = store.item(ask_of(&c, words)).await.unwrap().unwrap();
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
        says(&hub, &c, asked, false).await;
        let words = kept.store.pending(c.id, 10).await.unwrap();
        asks::track(kept.store.as_ref(), &c, &words).await.unwrap();
        let ask = kept.store.item(ask_of(&c, asked)).await.unwrap().unwrap();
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

        says(&hub, &c, asked, true).await;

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

#[tokio::test(flavor = "multi_thread")]
async fn helpers_past_their_pool_wait_their_turn_while_main_stays_free() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let oversight = conversing("[oversight.updates]\nmax_helpers = 1\n");
        let hub = Hub::start(dir.path(), pool, &kept, &oversight).await;
        let c = hub.conversation().await;
        let sent_brief = async |handle: &str| {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(&brief_of(handle)))
        };

        let first = "Audit every migration for locks.";
        let first_handle = handle_of(&c, first);
        hub.calls(
            first,
            "crew.helper",
            json!({ "action": "start", "ask": first_handle }),
        )
        .await;
        hub.stalls(&brief_of(&first_handle)).await;
        says(&hub, &c, first, true).await;
        let busy = helper_on(&kept, &c, first).await;
        eventually("the first at work", async || {
            sent_brief(&first_handle).await.then_some(())
        })
        .await;

        let second = "Audit every index too.";
        let second_handle = handle_of(&c, second);
        hub.calls(
            second,
            "crew.helper",
            json!({ "action": "start", "ask": second_handle }),
        )
        .await;
        says(&hub, &c, second, true).await;
        helper_on(&kept, &c, second).await;

        let quick = "What time is the standup?";
        let at = "The standup is at 10:00.";
        hub.calls(
            quick,
            "crew.tell_person",
            json!({ "text": at, "done": true, "ask": handle_of(&c, quick) }),
        )
        .await;
        says(&hub, &c, quick, true).await;
        eventually("main answers while its helpers' pool is full", async || {
            (hub.posted(at) == 1).then_some(())
        })
        .await;
        assert!(
            !sent_brief(&second_handle).await,
            "the second waits for the pool's one slot"
        );

        let stop = "Stop the migration audit.";
        hub.calls(
            stop,
            "crew.helper",
            json!({ "action": "stop", "helper": busy.id.to_string() }),
        )
        .await;
        says(&hub, &c, stop, true).await;
        eventually("the second takes the slot freed", async || {
            sent_brief(&second_handle).await.then_some(())
        })
        .await;
    })
    .await;
}
