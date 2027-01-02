//! DW-1231 §2 on the hub's own turn loop: main hands what takes longer to
//! a helper and stays free; each helper answers under its own request,
//! beside the others, and its Watch hears of it without being woken; a
//! stopped helper's request is main's again, and one answer never closes
//! another.

use serde_json::json;

use super::*;
use crate::boss::store::{ChannelState, NoticeState};
use crate::boss::work::{self, asks};

/// What only the Watch's rounds are sent, of the prompt it is told it is
/// itself by.
const TO_THE_WATCH: &str = "You are Watch, a conversation of your own";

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

/// The helper briefed on the ask `handle` holds it as waiting on its work
/// before its brief's turn ends, so the words it ends on finish nothing.
async fn works_on(hub: &Hub, handle: &str) {
    hub.calls(
        &brief_of(handle),
        "crew.work",
        json!({ "action": "update", "id": handle, "state": "waiting", "waits_on": "its own work" }),
    )
    .await;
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

/// A `channel` notice as an inbox keeps it: its dedupe, text, state and how
/// many turns were given it.
type Noted = (String, String, String, i32);

/// Every `channel` notice `conversation` has, oldest first.
async fn noted(kept: &Kept, conversation: Uuid) -> Vec<Noted> {
    kept.rows
        .get()
        .await
        .unwrap()
        .query(
            "SELECT dedupe, text, state, gives FROM inbox \
             WHERE conversation = $1 AND kind = 'channel' ORDER BY seq",
            &[&conversation],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect()
}

/// Asserts `main` was given none of what its `watch` is to hear. It may keep
/// a second telling, one recorded after the first was handed to its Watch,
/// which the next hand-over marks done where it is.
async fn given_none(kept: &Kept, main: Uuid, watch: Uuid) {
    let mains = noted(kept, main).await;
    for (dedupe, _, state, gives) in &mains {
        let watchs = kept.store.noticed(watch, dedupe).await.unwrap().is_some();
        assert!(
            watchs && state == "done" && *gives == 0,
            "main never hears of it, but has: {mains:?}"
        );
    }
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

/// What the calls of the boss's and its helpers' turns were answered, each
/// once.
async fn tools_said(hub: &Hub) -> std::collections::BTreeSet<String> {
    hub.sent()
        .await
        .iter()
        .filter_map(|b| serde_json::from_str::<serde_json::Value>(b).ok())
        .flat_map(|b| b["messages"].as_array().cloned().unwrap_or_default())
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].to_string())
        .collect()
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
async fn a_helper_answers_under_its_request_and_the_watch_hears_of_it_unwoken() {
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
            json!({ "action": "start", "name": "Their request", "ask": handle, "brief": "Look at its queries." }),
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
        let named = store.item(ask_of(&c, asked)).await.unwrap().unwrap();
        assert_eq!(
            (named.name.as_deref(), named.title.as_str()),
            (Some("Their request"), asked),
            "named as it started, their words its title"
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
        let watch = hub.watch().await;
        hub.bosses.bus.kick(c.id).await;
        eventually("the Watch handed it by main", async || {
            kept.texts(watch.id, "channel")
                .await
                .iter()
                .any(|t| t.contains("answered the person"))
                .then_some(())
        })
        .await;
        assert!(
            kept.inbox(watch.id)
                .await
                .iter()
                .filter(|r| r.kind == "channel")
                .all(|r| r.state == "pending" && r.gives == 0),
            "and wasn't woken for it"
        );
        // The answer is told twice: as it is given and as the helper's turn
        // ends. A second telling may still wait to be handed over.
        eventually("main's notices handed over", async || {
            let mains = noted(&kept, c.id).await;
            mains
                .iter()
                .all(|(_, _, state, _)| state != "pending")
                .then_some(())
        })
        .await;
        given_none(&kept, c.id, watch.id).await;
        assert!(
            !hub.sent()
                .await
                .iter()
                .any(|b| b.contains("answered the person")),
            "no round ran for it"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_told_again_after_the_watch_has_it_is_never_given_to_main() {
    use crate::boss::channels::{tell_main, Event};
    use crate::boss::inbox::{Heard, ROUND_NOTICES};

    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        // Nothing hands over but the test.
        let hub = Hub::stopped(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let watch = hub.watch().await;
        let helper = store
            .ensure_helper(Uuid::new_v4(), &c, Uuid::new_v4(), "row-told-twice")
            .await
            .unwrap();
        let tell = async |said: &str| {
            tell_main(&hub.bosses, &helper, Event::Answered, "ask", said)
                .await
                .unwrap();
        };

        // Whatever main has for its Watch already goes first.
        store.hand_to_watch(c.id, watch.id).await.unwrap();
        tell("It scans every row.").await;
        assert_eq!(store.hand_to_watch(c.id, watch.id).await.unwrap(), 1);
        tell("It is done.").await;
        let front = store
            .pending_heard(c.id, Heard::Front, ROUND_NOTICES)
            .await
            .unwrap();
        assert!(front.is_empty(), "no round of main's takes it: {front:?}");
        assert_eq!(store.hand_to_watch(c.id, watch.id).await.unwrap(), 0);

        given_none(&kept, c.id, watch.id).await;
        let mains = noted(&kept, c.id).await;
        assert_eq!(mains.len(), 1, "the second telling: {mains:?}");
        let watchs = noted(&kept, watch.id).await;
        assert!(
            matches!(
                watchs.as_slice(),
                [(_, text, state, 0)] if text.contains("It scans every row.") && state == "pending"
            ),
            "the Watch has one copy, the first: {watchs:?}"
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
            json!({ "action": "start", "name": "Their request", "ask": slow_handle, "brief": "Read each one." }),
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
            json!({ "action": "start", "name": "Their request", "ask": other_handle }),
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

        let more = "Look at the indexes too.";
        hub.calls(
            more,
            "crew.helper",
            json!({ "action": "tell", "helper": busy.id.to_string(), "text": "Check its indexes too." }),
        )
        .await;
        says(&hub, &c, more, true).await;
        eventually("the running helper told", async || {
            kept.texts(busy.id, "handed")
                .await
                .iter()
                .any(|t| t.contains("Main: Check its indexes too."))
                .then_some(())
        })
        .await;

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
async fn a_tell_said_done_naming_neither_of_two_requests_is_refused_and_the_reply_closes_both() {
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
            done(store, ask_of(&c, words)).await;
            let ask = store.item(ask_of(&c, words)).await.unwrap().unwrap();
            assert_eq!(
                ask.evidence.as_deref(),
                Some(asks::REPLIED),
                "{words}: closed by the reply that answered both, never by the refused tell"
            );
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
        hub.stalls(&brief_of(&work::handle(ask.id))).await;

        let (one, two) = tokio::join!(
            crate::boss::helpers::start(&hub.bosses, sessions, &c, &ask, "", None, chrono_tz::UTC),
            crate::boss::helpers::start(&replica, sessions, &c, &ask, "", None, chrono_tz::UTC),
        );
        let ((one, _), (two, _)) = (one.unwrap(), two.unwrap());

        assert_eq!(one.id, two.id, "one helper");
        assert_eq!(kept.texts(one.id, "handed").await.len(), 1, "briefed once");
        assert_eq!(
            kept.store.item(ask.id).await.unwrap().unwrap().held_by,
            Some(one.id)
        );

        let held = kept.store.item(ask.id).await.unwrap().unwrap();
        let (again, briefed) =
            crate::boss::helpers::start(&hub.bosses, sessions, &c, &held, "", None, chrono_tz::UTC)
                .await
                .unwrap();
        assert_eq!(again.id, one.id);
        assert!(!briefed);
        assert_eq!(
            kept.texts(one.id, "handed").await.len(),
            1,
            "a helper at work is never briefed again"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_posted_before_its_hub_went_is_posted_once_and_closes_its_request() {
    on_postgres(|pool, kept| async move {
        use workforce_common::session::{MessageRole, SessionMessage};
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        let asked = "Count the open incidents.";
        says(&hub, &c, asked, false).await;
        let words = kept.store.pending(c.id, 10).await.unwrap();
        asks::track(kept.store.as_ref(), &c, &words).await.unwrap();
        let ask = kept.store.item(ask_of(&c, asked)).await.unwrap().unwrap();
        let sessions = hub.overseer.sessions.as_ref();
        let again = "There are three open incidents, as I said.";
        hub.calls(
            &brief_of(&handle_of(&c, asked)),
            "crew.tell_person",
            json!({ "text": again, "done": true }),
        )
        .await;
        let thread = sessions
            .get_or_create(
                &workforce_common::channels::desk::dm_thread_channel(
                    &row_of(&c, asked).to_string(),
                ),
                PERSON,
                hub.overseer.agent_id.as_str(),
            )
            .unwrap();
        let helper: Uuid = thread.id.parse().unwrap();
        let first = "There are three open incidents.";
        let mut dm = sessions
            .get_or_create(DESK_CHANNEL, PERSON, hub.overseer.agent_id.as_str())
            .unwrap();
        dm.push_message(SessionMessage {
            id: crate::boss::helpers::answer_id(helper, 1, std::slice::from_ref(&ask)),
            role: MessageRole::Assistant,
            ..SessionMessage::user(first, None, None, None)
        });
        sessions.save(&dm).unwrap();

        let (started, _) =
            crate::boss::helpers::start(&hub.bosses, sessions, &c, &ask, "", None, chrono_tz::UTC)
                .await
                .unwrap();
        assert_eq!(started.id, helper);

        done(kept.store.as_ref(), ask.id).await;
        assert_eq!(hub.posted(first), 1);
        assert_eq!(hub.posted(again), 0, "posted once");
        eventually("the helper told it was posted already", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Told the person already"))
                .then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_holding_two_requests_names_the_one_its_done_answers() {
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
            json!({ "action": "start", "name": "Their request", "ask": handle }),
        )
        .await;
        works_on(&hub, &handle).await;
        says(&hub, &c, asked, true).await;
        let helper = helper_on(&kept, &c, asked).await;
        eventually("its helper briefed", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(&brief_of(&handle)))
                .then_some(())
        })
        .await;

        let more = "And why the import is slow.";
        hub.calls(
            more,
            "crew.helper",
            json!({
                "action": "tell",
                "helper": helper.id.to_string(),
                "text": "The import too.",
                "ask": handle_of(&c, more),
            }),
        )
        .await;
        hub.calls(
            "Main: The import too.",
            "crew.tell_person",
            json!({ "text": "Both are slow on one index.", "done": true }),
        )
        .await;
        says(&hub, &c, more, true).await;

        eventually("the tell refused, naming both", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| {
                    b.contains("you hold 2 of their requests")
                        && b.contains(&handle)
                        && b.contains(&handle_of(&c, more))
                })
                .then_some(())
        })
        .await;
        assert_eq!(hub.posted("Both are slow on one index."), 0, "not told");
        for words in [asked, more] {
            let ask = store.item(ask_of(&c, words)).await.unwrap().unwrap();
            assert!(ask.state.is_open(), "{words} still open");
            assert_eq!(ask.held_by, Some(helper.id), "{words} still its helper's");
        }
    })
    .await;
}

/// A helper's `crew.tell_person` naming a request it had marked done answers
/// that one too, beside one it closes: kept as answered, it isn't opened again
/// should the helper's turn fail, and the person not answered twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_s_answer_naming_a_request_it_marked_done_is_kept_as_its_answer() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let (asked, more) = (
            "Find why the export is slow.",
            "And why the import is slow.",
        );
        let (handle, other) = (handle_of(&c, asked), handle_of(&c, more));
        hub.calls(
            asked,
            "crew.helper",
            json!({ "action": "start", "name": "Their request", "ask": handle }),
        )
        .await;
        works_on(&hub, &handle).await;
        says(&hub, &c, asked, true).await;
        let helper = helper_on(&kept, &c, asked).await;
        eventually("its helper briefed", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(&brief_of(&handle)))
                .then_some(())
        })
        .await;

        hub.calls(
            more,
            "crew.helper",
            json!({
                "action": "tell",
                "helper": helper.id.to_string(),
                "text": "The import too.",
                "ask": other,
            }),
        )
        .await;
        // A first word on its own request lets it mark that one done, and the
        // whole answer to both comes after.
        let said = "Both are slow on one index.";
        for (tool, arguments) in [
            (
                "crew.tell_person",
                json!({ "text": "The export is slow on its index.", "ask": [handle] }),
            ),
            (
                "crew.work",
                json!({ "action": "done", "id": handle, "evidence": "its index is missing" }),
            ),
            (
                "crew.tell_person",
                json!({ "text": said, "done": true, "ask": [handle, other] }),
            ),
        ] {
            hub.calls("Main: The import too.", tool, arguments).await;
        }
        says(&hub, &c, more, true).await;

        super::chained::eventually_or(
            "told, and what it closed said to it",
            async || {
                hub.sent()
                    .await
                    .iter()
                    .any(|b| b.contains("Closed as answered: ask "))
                    .then_some(())
            },
            async || format!("; its calls were answered: {:#?}", tools_said(&hub).await),
        )
        .await;
        let marked = format!("[done] ask {handle}");
        assert!(
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(&marked) && b.contains("shown by: its index is missing")),
            "marked done with crew.work before its answer"
        );
        assert_eq!(hub.posted(said), 1);
        for words in [more, asked] {
            let ask = store.item(ask_of(&c, words)).await.unwrap().unwrap();
            assert_eq!(
                ask.evidence.as_deref(),
                Some(asks::HELPER_ANSWERED),
                "{words} kept as answered"
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn main_closes_an_earlier_request_it_names_as_answered() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let (earlier, now) = ("Is the nightly build green?", "Thanks, and the docs?");
        says(&hub, &c, earlier, true).await;
        eventually("the earlier request given", async || {
            store
                .item(ask_of(&c, earlier))
                .await
                .unwrap()
                .filter(|a| a.state.is_open())
        })
        .await;
        let said = "The nightly build is green; the docs are up.";
        hub.calls(
            now,
            "crew.tell_person",
            json!({ "text": said, "done": true, "ask": [handle_of(&c, earlier), handle_of(&c, now)] }),
        )
        .await;
        says(&hub, &c, now, true).await;

        for words in [earlier, now] {
            done(store, ask_of(&c, words)).await;
        }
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
            json!({ "action": "start", "name": "Their request", "ask": first_handle }),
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
            json!({ "action": "start", "name": "Their request", "ask": second_handle }),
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

/// How main acknowledges the person's request `words` on Claude Code.
fn ack_of(words: &str) -> String {
    format!("On it: {words}")
}

/// How the helper on the request `words` answers it on Claude Code.
fn answer_of(words: &str) -> String {
    format!("Done: {words}")
}

/// What main answers the quick question with on Claude Code.
const QUICK: &str = "The standup is at 10:00.";

/// One scripted `claude` for main and its helpers on Claude Code, each
/// round told apart by the boss's words it is given with its message. Main makes `first` (its answer
/// kept in `<n>.front<i>`), then acknowledges each of the requests `slow`
/// it is given once, naming it, and starts a helper on it; it answers
/// `quick` itself. Each helper makes `first` too (`<n>.helped`), shows it
/// runs (`running-<i>`), waits for `release`, and answers its request.
fn front_door(
    c: &Conversation,
    slow: &[&str],
    quick: &str,
    first: Option<(&str, Value)>,
) -> String {
    use crate::agent_turn::tests::{mcp_call, MCP_CONFIG};
    use crate::claude_code::tests::scripted::{answer, claims, print};
    let first_call = |kept: &str| {
        first
            .as_ref()
            .map(|(tool, input)| mcp_call(9, tool, input, kept))
            .unwrap_or_default()
    };
    let mut script = String::from(MCP_CONFIG);
    for (i, words) in slow.iter().enumerate() {
        script.push_str(&format!(
            "if grep -qF 'ask {}, while main' \"$dir/$n.stdin\"; then\n{}echo 1 > \"$dir/running-{i}\"\nwhile [ ! -f \"$dir/release\" ]; do sleep 0.05; done\n{}{}exit 0\nfi\n",
            handle_of(c, words),
            first_call("helped"),
            mcp_call(
                1,
                "crew_tell_person",
                &json!({ "text": answer_of(words), "done": true }),
                "told"
            ),
            print(&answer("Answered."))
        ));
    }
    script.push_str("if grep -qF \"You are the person's front\" \"$dir/$n.stdin\"; then\n");
    for (i, words) in slow.iter().enumerate() {
        let handle = handle_of(c, words);
        script.push_str(&format!(
            "if grep -qF '{words}' \"$dir/$n.stdin\" && {}; then\n{}{}{}fi\n",
            claims(&format!("acked-{i}")),
            first_call(&format!("front{i}")),
            mcp_call(
                1,
                "crew_tell_person",
                &json!({ "text": ack_of(words), "ask": handle }),
                &format!("ack{i}")
            ),
            mcp_call(
                2,
                "crew_helper",
                &json!({ "action": "start", "name": "Their request", "ask": handle }),
                &format!("start{i}")
            ),
        ));
    }
    // Main's quick answer, in a turn of its own or in a round its live
    // turn was given the words in, as a follow-up without the front's words.
    script.push_str(&format!(
        "fi\nif grep -qF '{quick}' \"$dir/$n.stdin\" && {}; then\n{}fi\n",
        claims("acked-quick"),
        mcp_call(
            1,
            "crew_tell_person",
            &json!({ "text": QUICK, "done": true, "ask": handle_of(c, quick) }),
            "quick"
        ),
    ));
    script.push_str(&print(&answer("On it.")));
    script
}

/// How many of the helpers on `slow` are at work on Claude Code.
fn running(claude: &crate::agent_turn::tests::Hub, slow: &[&str]) -> usize {
    (0..slow.len())
        .filter(|i| !claude.claude.file(&format!("running-{i}")).is_empty())
        .count()
}

/// What each run of `claude`'s scripted `claude` was given and left, to
/// say why a scenario on it never came to pass.
fn seen(claude: &crate::agent_turn::tests::Hub) -> String {
    let clip = |text: String| text.chars().take(400).collect::<String>();
    (1..=claude.claude.runs())
        .map(|n| {
            let given = claude.claude.recorded(n, "stdin");
            let left = ["ack0", "start0", "front0", "helped", "told", "quick"]
                .iter()
                .map(|f| format!("{f}={}", clip(claude.claude.recorded(n, f))))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "run {n}: args {:?}\n given {} chars, front {}, helper {}\n stdin {}\n {left}",
                claude
                    .claude
                    .recorded(n, "args")
                    .lines()
                    .collect::<Vec<_>>(),
                given.len(),
                given.contains("You are the person's front"),
                given.contains("You are a helper"),
                clip(given.clone()),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Until `check` holds on `claude`'s scenario, else why not.
async fn on_claude_until(
    claude: &crate::agent_turn::tests::Hub,
    what: &str,
    mut check: impl AsyncFnMut() -> bool,
) {
    for _ in 0..600 {
        if check().await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{what} never happened; claude ran:\n{}", seen(claude));
}

#[tokio::test(flavor = "multi_thread")]
async fn on_claude_code_a_flood_of_requests_is_each_acknowledged_at_once_and_answered_by_its_own_helper(
) {
    super::chained::logged();
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let claude = crate::agent_turn::tests::hub(crate::agent_turn::tests::claude_first).await;
        let hub = Hub::on_claude(dir.path(), pool, &kept, &conversing(""), &claude).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let slow = [
            "Audit the export queries.",
            "Find the flaky login test.",
            "Check the nightly build.",
            "Review the open dependency bumps.",
            "Trace the slow search page.",
            "Sum up the last incident.",
        ];
        let quick = "What time is the standup?";
        claude
            .claude
            .script(None, &front_door(&c, &slow, quick, None));

        for words in slow {
            says(&hub, &c, words, true).await;
        }

        for words in slow {
            on_claude_until(&claude, "each acknowledged at once", async || {
                hub.posted(&ack_of(words)) == 1
            })
            .await;
        }
        let pool_of = workforce_common::oversight::HELPERS_PARALLEL as usize;
        on_claude_until(&claude, "the helpers' pool full", async || {
            running(&claude, &slow) == pool_of
        })
        .await;
        says(&hub, &c, quick, true).await;
        on_claude_until(
            &claude,
            "main answers while every helper works",
            async || hub.posted(QUICK) == 1,
        )
        .await;
        done(store, ask_of(&c, quick)).await;
        assert_eq!(
            running(&claude, &slow),
            pool_of,
            "no more at once than the pool"
        );
        for words in slow {
            let ask = store.item(ask_of(&c, words)).await.unwrap().unwrap();
            assert!(ask.state.is_open(), "{words}: no other answer closed it");
        }

        claude.claude.put("release", "1");

        for words in slow {
            let answered = format!("“{words}” answered once, under its own request,");
            on_claude_until(&claude, &answered, async || {
                hub.posted(&answer_of(words)) == 1
            })
            .await;
            assert_eq!(
                replying_to(&hub, &answer_of(words)),
                Some(row_of(&c, words)),
                "{words}"
            );
            done(store, ask_of(&c, words)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn on_claude_code_main_is_refused_a_long_call_its_helper_makes() {
    refused_in_main_made_by_its_helper("investigate").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn on_claude_code_main_is_refused_a_tool_it_has_no_weight_for_and_its_helper_makes_it() {
    refused_in_main_made_by_its_helper("email.read").await;
}

/// Main's turn on Claude Code is refused its call of `tool`, hands it to a
/// helper, and the helper's call of it runs.
async fn refused_in_main_made_by_its_helper(tool: &'static str) {
    super::chained::logged();
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let claude = crate::agent_turn::tests::hub(crate::agent_turn::tests::claude_first).await;
        let long = crate::agent_turn::tests::Canned::new(tool, json!({ "found": true }), false);
        claude
            .service
            .tools
            .register(Arc::clone(&long) as Arc<dyn workforce_agent::tools::Tool>);
        let hub = Hub::on_claude(dir.path(), pool, &kept, &conversing(""), &claude).await;
        let c = hub.conversation().await;
        let asked = "Why is the export slow?";
        let served = tool.replace('.', "_");
        let call = (served.as_str(), json!({ "question": asked }));
        claude.claude.script(
            None,
            &front_door(&c, &[asked], "What time is it?", Some(call)),
        );
        claude.claude.put("release", "1");

        says(&hub, &c, asked, true).await;

        on_claude_until(&claude, "its helper answers", async || {
            hub.posted(&answer_of(asked)) == 1
        })
        .await;
        let refused = (1..=claude.claude.runs())
            .map(|n| claude.claude.recorded(n, "front0"))
            .find(|a| !a.is_empty())
            .expect("main made the call");
        assert!(
            refused.contains("crew.helper start") && refused.contains("isError"),
            "refused in main's front: {refused}"
        );
        assert_eq!(long.runs(), 1, "made by its helper alone");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_whose_turn_fails_hands_its_request_back_to_the_watch_which_steers_helpers() {
    on_postgres(|pool, kept| async move {
        use wiremock::matchers::{body_string_contains, method, path};
        use wiremock::{Mock, ResponseTemplate};
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let asked = "Find why the export is slow.";
        let handle = handle_of(&c, asked);
        hub.calls(
            asked,
            "crew.helper",
            json!({ "action": "start", "name": "Their request", "ask": handle }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(brief_of(&handle)))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                json!({ "error": { "message": "this request can't be served", "type": "invalid_request_error" } }),
            ))
            .with_priority(1)
            .mount(&hub.llm)
            .await;
        let back = "Its request is yours again";
        hub.calls(back, "crew.helper", json!({ "action": "list" }))
            .await;

        says(&hub, &c, asked, true).await;

        let helper = helper_on(&kept, &c, asked).await;
        eventually("archived, its request main's again", async || {
            let now = store.conversation(helper.id).await.unwrap().unwrap();
            let ask = store.item(ask_of(&c, asked)).await.unwrap().unwrap();
            (now.child.unwrap().state == ChannelState::Archived
                && ask.state.is_open()
                && ask.held_by == c.holds())
            .then_some(())
        })
        .await;
        eventually("the Watch woken to tell the person", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(back) && b.contains(TO_THE_WATCH))
                .then_some(())
        })
        .await;
        eventually("the Watch steering main's helpers", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("You have no helpers running."))
                .then_some(())
        })
        .await;

        kept.earlier(helper.id, std::time::Duration::from_secs(600))
            .await;
        assert!(
            !store
                .waiting(std::time::Duration::ZERO)
                .await
                .unwrap()
                .iter()
                .any(|w| w.id == helper.id),
            "no sweep wakes it again"
        );

        let late = |kind, dedupe: &str, text: &str| NewNotice {
            conversation: helper.id,
            kind,
            source: "hub".into(),
            about: None,
            dedupe: dedupe.into(),
            text: text.into(),
            at: Utc::now(),
            digest: None,
        };
        for notice in [
            late(NoticeKind::Handed, "main:late", "Main: one more thing."),
            late(NoticeKind::WatchEnd, "watch_end:late", "The pull request merged."),
            late(NoticeKind::CarryOn, "carry_on:late", "Carry it on."),
            late(NoticeKind::Limit, "limit-back:late", "You're running again."),
        ] {
            store.record(&notice).await.unwrap().unwrap();
        }
        hub.bosses.bus.kick(helper.id).await;
        eventually("what came for it once it ended left done", async || {
            store
                .pending(helper.id, 10)
                .await
                .unwrap()
                .is_empty()
                .then_some(())
        })
        .await;
        let noticed = async |dedupe: &str| {
            crate::boss::channels::noticed(store, c.id, dedupe)
                .await
                .unwrap()
        };
        assert!(
            noticed(&format!("channel:{}:unheard:main:late", helper.id))
                .await
                .is_some(),
            "main's words it never heard are its family's again"
        );
        assert!(
            noticed("watch_end:late")
                .await
                .is_some_and(|n| n.notice.kind == NoticeKind::WatchEnd),
            "news that came for it once it ended reaches its family as it came"
        );
        for own in ["carry_on:late", "limit-back:late"] {
            assert!(
                noticed(own).await.is_none(),
                "{own}, of its own running, is not its family's"
            );
        }
    })
    .await;
}

/// A helper said where it stood, marked its request done and failed before
/// it told the person the answer: the request is open again, main's, and the
/// Watch alone is given it to see to.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_a_failed_helper_marked_done_unanswered_is_opened_again_and_given_to_the_watch() {
    on_postgres(|pool, kept| async move {
        use wiremock::matchers::{body_string_contains, method, path};
        use wiremock::{Mock, ResponseTemplate};
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let asked = "Find why the export is slow.";
        let handle = handle_of(&c, asked);
        hub.calls(
            asked,
            "crew.helper",
            json!({ "action": "start", "name": "Their request", "ask": handle }),
        )
        .await;
        works_on(&hub, &handle).await;
        let more = "Main: Look at its indexes.";
        for (tool, arguments) in [
            (
                "crew.tell_person",
                json!({ "text": "The export is slow on its index.", "ask": [handle] }),
            ),
            (
                "crew.work",
                json!({ "action": "done", "id": handle, "evidence": "its index is missing" }),
            ),
        ] {
            hub.calls(more, tool, arguments).await;
        }
        // Its round after those two calls fails.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(more))
            .and(body_string_contains("shown by: its index is missing"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                json!({ "error": { "message": "this request can't be served", "type": "invalid_request_error" } }),
            ))
            .with_priority(1)
            .mount(&hub.llm)
            .await;

        says(&hub, &c, asked, true).await;

        let helper = helper_on(&kept, &c, asked).await;
        // Main's own turn on the request is over before its helper fails, so
        // nothing main ends it on is kept as a reply after.
        for (of, key) in [(c.id, dm(asked)), (helper.id, "helper:brief:1".into())] {
            eventually("main's turn and its helper's first over", async || {
                store
                    .noticed(of, &key)
                    .await
                    .unwrap()
                    .filter(|n| n.state == NoticeState::Done)
            })
            .await;
        }
        let helper = store.conversation(helper.id).await.unwrap().unwrap();
        let said = "Look at its indexes.";
        assert!(crate::boss::helpers::tell(&hub.bosses, &c, &helper, said, None)
            .await
            .unwrap());
        let again = "Open again, marked done but maybe never answered";
        super::chained::eventually_or(
            "the Watch given the request opened again",
            async || {
                hub.sent()
                    .await
                    .iter()
                    .any(|b| b.contains(again) && b.contains(TO_THE_WATCH))
                    .then_some(())
            },
            async || format!("; its calls were answered: {:#?}", tools_said(&hub).await),
        )
        .await;
        let sent = hub.sent().await;
        let marked = format!("[done] ask {handle}");
        assert!(
            sent.iter()
                .any(|b| b.contains(more) && b.contains(&marked)),
            "marked done by its helper before it failed"
        );
        assert!(
            sent.iter()
                .filter(|b| b.contains(again))
                .all(|b| b.contains(TO_THE_WATCH) && b.contains(&format!("ask {handle}"))),
            "given to the Watch alone, by its handle"
        );
        let watch = hub.watch().await;
        assert!(
            kept.texts(watch.id, "channel")
                .await
                .iter()
                .any(|t| t.contains(again)),
            "in the Watch's own inbox"
        );
        let now = store.conversation(helper.id).await.unwrap().unwrap();
        assert_eq!(now.child.unwrap().state, ChannelState::Archived);
        let ask = store.item(ask_of(&c, asked)).await.unwrap().unwrap();
        assert!(asks::unreplied(&ask), "open, and still owed them: {ask:?}");
        assert_eq!(ask.held_by, c.holds(), "main's");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_lost_with_its_hub_mid_turn_goes_on_after_the_restart_and_answers_once() {
    on_postgres(|pool, kept| async move {
        super::chained::logged();
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let hub = Hub::start(first.path(), pool.clone(), &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let asked = "Audit every migration for locks.";
        let handle = handle_of(&c, asked);
        hub.calls(
            asked,
            "crew.helper",
            json!({ "action": "start", "name": "Their request", "ask": handle }),
        )
        .await;
        hub.stalls(&brief_of(&handle)).await;
        says(&hub, &c, asked, true).await;
        let helper = helper_on(&kept, &c, asked).await;
        eventually("its helper at work", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(&brief_of(&handle)))
                .then_some(())
        })
        .await;

        // The hub goes with the helper's turn: its process, and the turn
        // live in it, are gone, so the turn's model call never returns.
        hub.cancel.cancel();
        hub.overseer.live_turns.forget(&helper.id.to_string());
        kept.earlier(helper.id, std::time::Duration::from_secs(600))
            .await;
        let said = "No migration takes a lock longer than a second.";
        hub.calls(
            &brief_of(&handle),
            "crew.tell_person",
            json!({ "text": said, "done": true }),
        )
        .await;
        let hub = hub.again(second.path(), pool, &kept).await;

        eventually("the helper goes on and answers", async || {
            (hub.posted(said) == 1).then_some(())
        })
        .await;
        done(store, ask_of(&c, asked)).await;
        eventually("archived once answered", async || {
            let now = store.conversation(helper.id).await.unwrap().unwrap();
            (now.child.unwrap().state == ChannelState::Archived).then_some(())
        })
        .await;
        hub.replica()
            .swept(std::time::Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(hub.posted(said), 1, "answered once");
        assert_eq!(
            store
                .children(c.id, true)
                .await
                .unwrap()
                .iter()
                .filter(|h| h.child.as_ref().and_then(|k| k.helps()).is_some())
                .count(),
            1,
            "one helper for the request"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_told_again_by_a_turn_lost_after_it_closed_its_request_is_posted_once() {
    on_postgres(|pool, kept| async move {
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let hub = Hub::start(first.path(), pool.clone(), &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let asked = "List the services without an owner.";
        let handle = handle_of(&c, asked);
        let said = "Two services have no owner: billing and search.";
        hub.calls(
            asked,
            "crew.helper",
            json!({ "action": "start", "name": "Their request", "ask": handle }),
        )
        .await;
        hub.calls(
            &brief_of(&handle),
            "crew.tell_person",
            json!({ "text": said, "done": true }),
        )
        .await;
        hub.stalls("Closed as answered").await;
        says(&hub, &c, asked, true).await;
        let helper = helper_on(&kept, &c, asked).await;
        done(store, ask_of(&c, asked)).await;
        eventually("the helper's turn going on after it answered", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Closed as answered"))
                .then_some(())
        })
        .await;
        assert_eq!(hub.posted(said), 1);
        assert_eq!(
            store
                .conversation(helper.id)
                .await
                .unwrap()
                .unwrap()
                .child
                .unwrap()
                .state,
            ChannelState::Open,
            "a helper at work on its turn still is when its request closes"
        );

        hub.cancel.cancel();
        hub.overseer.live_turns.forget(&helper.id.to_string());
        kept.earlier(helper.id, std::time::Duration::from_secs(600))
            .await;
        let again = "Billing and search have no owner.";
        hub.calls(
            &brief_of(&handle),
            "crew.tell_person",
            json!({ "text": again, "done": true }),
        )
        .await;
        let hub = hub.again(second.path(), pool, &kept).await;

        eventually("the helper told it was posted already", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Told the person already"))
                .then_some(())
        })
        .await;
        eventually("archived once answered", async || {
            let now = store.conversation(helper.id).await.unwrap().unwrap();
            (now.child.unwrap().state == ChannelState::Archived).then_some(())
        })
        .await;
        assert_eq!(hub.posted(said), 1);
        assert_eq!(hub.posted(again), 0, "posted once");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_stopped_and_started_again_is_briefed_again_and_runs() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let asked = "Audit every migration for locks.";
        says(&hub, &c, asked, false).await;
        let words = store.pending(c.id, 10).await.unwrap();
        asks::track(store, &c, &words).await.unwrap();
        let ask = store.item(ask_of(&c, asked)).await.unwrap().unwrap();
        let sessions = hub.overseer.sessions.as_ref();
        let start = async || {
            crate::boss::helpers::start(&hub.bosses, sessions, &c, &ask, "", None, chrono_tz::UTC)
                .await
                .unwrap()
        };

        let (helper, briefed) = start().await;
        assert!(briefed);
        assert!(crate::boss::helpers::tell(
            &hub.bosses,
            &c,
            &helper,
            "Check the indexes too.",
            None
        )
        .await
        .unwrap());
        assert!(
            crate::boss::helpers::stop(&hub.bosses, &hub.overseer, &helper)
                .await
                .unwrap()
        );
        assert!(
            !store
                .pending(c.id, 50)
                .await
                .unwrap()
                .iter()
                .any(|n| n.notice.dedupe.contains(":unheard:")),
            "main is not told back what it told a helper it stopped"
        );
        assert_eq!(
            store.item(ask.id).await.unwrap().unwrap().held_by,
            c.holds()
        );
        let (again, briefed) = start().await;
        assert!(briefed && again.id == helper.id);
        assert!(crate::boss::helpers::tell(
            &hub.bosses,
            &c,
            &again,
            "Check the indexes too.",
            None
        )
        .await
        .unwrap());
        let said = Uuid::new_v5(&helper.id, b"Main: Check the indexes too.");
        let starts = again.child.as_ref().unwrap().starts;
        assert!(
            store
                .noticed(
                    helper.id,
                    &format!("main:{}:{starts}:{said}", c.latest_turn())
                )
                .await
                .unwrap()
                .is_some(),
            "the same words in the same turn reach it once it is started again"
        );
        let watch = hub.watch().await;
        assert!(crate::boss::helpers::tell(
            &hub.bosses,
            &watch,
            &again,
            "Check the indexes too.",
            None
        )
        .await
        .unwrap());
        let watch_said = Uuid::new_v5(&helper.id, b"Watch: Check the indexes too.");
        assert!(
            store
                .noticed(
                    helper.id,
                    &format!("main:{}:{starts}:{watch_said}", watch.latest_turn())
                )
                .await
                .unwrap()
                .is_some(),
            "Watch's words are said as its own, kept by its own turn"
        );
        assert_eq!(
            store.item(ask.id).await.unwrap().unwrap().held_by,
            Some(helper.id)
        );
        assert!(
            !crate::boss::helpers::stop(&hub.bosses, &hub.overseer, &helper)
                .await
                .unwrap(),
            "a stop of the helper as it was before it was started again leaves it be"
        );
        eventually(
            "its second brief taken, however few turns it took",
            async || {
                store
                    .noticed(helper.id, "helper:brief:2")
                    .await
                    .unwrap()
                    .filter(|n| n.state != NoticeState::Pending && n.note.is_none())
            },
        )
        .await;
        let now = store.conversation(helper.id).await.unwrap().unwrap();
        assert_eq!(now.child.unwrap().state, ChannelState::Open);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_an_older_build_paused_or_closed_as_a_channel_goes_on_or_ends() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let asked = "Audit every migration for locks.";
        let handle = handle_of(&c, asked);
        hub.calls(
            asked,
            "crew.helper",
            json!({ "action": "start", "name": "Their request", "ask": handle }),
        )
        .await;
        works_on(&hub, &handle).await;
        says(&hub, &c, asked, true).await;
        let helper = helper_on(&kept, &c, asked).await;
        let ask = ask_of(&c, asked);
        eventually(
            "its request handed to it, its brief's turn over",
            async || {
                let held = store.item(ask).await.unwrap().unwrap().held_by;
                let tally = store.tally(helper.id).await.unwrap();
                (held == Some(helper.id) && tally.pending + tally.given == 0).then_some(())
            },
        )
        .await;
        let state = async || {
            store
                .conversation(helper.id)
                .await
                .unwrap()
                .unwrap()
                .child
                .unwrap()
                .state
        };

        store
            .pause(helper.id, crate::boss::store::PauseWhy::Channels, None)
            .await
            .unwrap();
        says(&hub, &c, "What else is open?", true).await;
        eventually("let go on while it holds its request", async || {
            let now = store.conversation(helper.id).await.unwrap().unwrap();
            now.pause.is_none().then_some(())
        })
        .await;
        assert_eq!(state().await, ChannelState::Open);

        store.hand(ask, c.id).await.unwrap();
        store
            .set_channel_state(helper.id, ChannelState::Done)
            .await
            .unwrap();
        says(&hub, &c, "Anything new?", true).await;
        eventually("ended once its request was given back", async || {
            (state().await == ChannelState::Archived).then_some(())
        })
        .await;
        assert_eq!(store.item(ask).await.unwrap().unwrap().held_by, c.holds());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn main_hears_the_person_behind_a_full_round_of_routine_words() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        let helper = hub
            .bosses
            .store
            .ensure_helper(Uuid::new_v4(), &c, Uuid::new_v4(), "row-routine")
            .await
            .unwrap();
        for n in 0..crate::boss::inbox::ROUND_NOTICES {
            crate::boss::channels::tell_main(
                &hub.bosses,
                &helper,
                crate::boss::channels::Event::Answered,
                &n.to_string(),
                &format!("Answered request {n}."),
            )
            .await
            .unwrap();
        }
        let asked = "Is the export done yet?";
        says(&hub, &c, asked, true).await;
        eventually("main given the person's words behind them", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(asked))
                .then_some(())
        })
        .await;
    })
    .await;
}
