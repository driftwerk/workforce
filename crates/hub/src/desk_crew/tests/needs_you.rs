//! The person's Needs you list (DW-972): what waits on them is one item,
//! one card in its boss's DM (its channel's anchor) and one popup, however
//! often it is asked; and every way it is settled, from its form or
//! anywhere else, settles its popup.

use super::*;
use workforce_desk::crew::{ItemRefused, NeedsAct};
use workforce_desk::needs_you::{NeedsKind, NeedsState, Snooze};
use workforce_desk::open_item::OpenItem;

fn tool(crew: &Arc<CrewHub>, name: &str) -> super::super::tools::CrewTool {
    super::super::tools::CrewTool::for_level(crew, "desk", &Default::default(), false)
        .into_iter()
        .find(|t| workforce_agent::tools::Tool::name(t) == name)
        .unwrap()
}

async fn notices() -> Arc<dyn crate::notices::NoticeStore> {
    crate::notices::install(&Default::default()).await.unwrap()
}

/// The popups of item `id` nobody has acted on.
async fn popups(id: uuid::Uuid) -> usize {
    notices()
        .await
        .open_items(PERSON)
        .await
        .unwrap()
        .iter()
        .filter(|(_, item)| *item == id)
        .count()
}

/// Item `id` once its card is in its boss's DM.
async fn anchored(d: &Desk, id: uuid::Uuid) -> OpenItem {
    eventually("its card in the DM", async || {
        d.store()
            .open_item(id)
            .await
            .unwrap()
            .filter(|i| i.anchor.is_some())
    })
    .await
}

/// Asks the person `text` as the boss, offering `options`, suggesting
/// `recommendation`: the item.
async fn asked(
    crew: &Arc<CrewHub>,
    d: &Desk,
    text: &str,
    options: &[&str],
    recommendation: &str,
) -> OpenItem {
    notices().await;
    let r = workforce_agent::tools::Tool::execute(
        &tool(crew, super::super::items::ASK),
        json!({
            "text": text,
            "options": options,
            "recommendation": recommendation,
            "option_notes": { options[0]: format!("Desk does {}.", options[0]) },
        }),
    )
    .await
    .unwrap();
    assert!(r.success, "{:?}", r.error);
    let item = d
        .store()
        .items_not_closed(Some("desk"))
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.text.contains(text))
        .expect("its item");
    anchored(d, item.id).await
}

/// A session's question the boss couldn't answer is one item of kind
/// decision, from the session, holding it up: its first card is its
/// channel's anchor and pops up once, given again it is neither posted nor
/// popped again, and answering it from its form settles the popup.
#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_question_is_one_item_one_card_and_one_popup() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"watch\"\n",
            &[],
        )
        .await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        let asked = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "desk", "text": "May I erase the staging records?", "wait_seconds": 60}),
                Some(std::time::Duration::from_millis(10)),
            )
            .await
            .unwrap();
        let ask: uuid::Uuid = serde_json::from_value(asked["id"].clone()).unwrap();
        let item = eventually("its item", async || d.store().item_of_line(ask).await.unwrap()).await;
        let item = anchored(&d, item.id).await;
        assert_eq!(item.needs, Some(NeedsKind::Decision));
        assert_eq!(item.source.as_deref(), Some("acme-web"));
        let card = super::items::dm_posts(&overseer, "acme-web asks:");
        assert_eq!(card.len(), 1);
        assert_eq!(item.anchor.as_deref(), Some(card[0].id.as_str()));
        eventually("its popup", async || (popups(item.id).await == 1).then_some(())).await;

        let q = d.store().line_message(ask).await.unwrap().unwrap();
        crew.post_question(&q).await;
        assert_eq!(super::items::dm_posts(&overseer, "acme-web asks:").len(), 1);
        assert_eq!(popups(item.id).await, 1, "one popup");

        let listed = crew.needs_listed().await.unwrap();
        let shown = listed.iter().find(|n| n.id == item.id).expect("listed");
        assert!(shown.blocking);
        assert_eq!(shown.state, NeedsState::Open);
        assert_eq!(shown.anchor, item.anchor);

        let unread = NeedsAct::Answer("Yes".into());
        assert_eq!(
            crew.needs_act(item.id, unread, Some("before it was reworded"))
                .await,
            Err(ItemRefused::Reworded)
        );
        let after = crew
            .needs_act(
                item.id,
                NeedsAct::Answer("Not yet".into()),
                Some(&shown.revision),
            )
            .await
            .unwrap();
        assert_eq!(after.state, NeedsState::Answered);
        assert_eq!(after.result.as_deref(), Some("You answered: Not yet"));
        assert!(!after.undo, "the session has the answer");
        assert_eq!(popups(item.id).await, 0, "its popup settled");
        let q = d.store().line_message(ask).await.unwrap().unwrap();
        assert_eq!(q.asked, Some(workforce_desk::line::Asked::Answered));
        assert_eq!(
            crew.needs_act(item.id, NeedsAct::Answer("Yes".into()), None).await,
            Err(ItemRefused::Closed)
        );
    })
    .await;
}

/// Waits until `crew`'s loop over the open items, stopped, has ended.
pub(crate) async fn looks_ended(crew: &CrewHub) {
    eventually("its last look at the items ended", async || {
        crew.items_looped
            .load(std::sync::atomic::Ordering::SeqCst)
            .then_some(())
    })
    .await;
}

/// A snooze settles the popup and hides the item until it wakes; Wake
/// brings it back. Not needed any more is taken back by Undo, its boss told
/// each time; and the boss closing it settles its popup at the next look.
#[tokio::test(flavor = "multi_thread")]
async fn snoozing_dismissing_and_undoing_settle_and_keep_the_popup_right() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let stop = CancellationToken::new();
        let (_overseer, crew, d, _llm) = overseeing_until(
            dir.path(),
            d,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"suggest\"\n",
            &[],
            FAST,
            stop.clone(),
        )
        .await;
        let item = asked(
            &crew,
            &d,
            "Rename the billing service?",
            &["Rename it", "Keep it"],
            "Keep it",
        )
        .await;
        eventually("its popup", async || {
            (popups(item.id).await == 1).then_some(())
        })
        .await;
        let shown = crew.needs_listed().await.unwrap();
        let shown = shown.iter().find(|n| n.id == item.id).unwrap();
        assert_eq!(
            shown.choices[0].then.as_deref(),
            Some("Desk does Rename it.")
        );
        assert!(shown.choices[1].suggested);

        let snoozed = crew
            .needs_act(item.id, NeedsAct::Snooze(Snooze::Hour), None)
            .await
            .unwrap();
        assert_eq!(snoozed.state, NeedsState::Snoozed);
        assert!(snoozed.snoozed_until.is_some());
        assert_eq!(popups(item.id).await, 0, "a snooze settles its popup");
        let woken = crew.needs_act(item.id, NeedsAct::Wake, None).await.unwrap();
        assert_eq!(woken.state, NeedsState::Open);

        let dropped = crew
            .needs_act(item.id, NeedsAct::Dismiss, None)
            .await
            .unwrap();
        assert_eq!(dropped.state, NeedsState::Dismissed);
        assert!(dropped.undo);
        let back = crew.needs_act(item.id, NeedsAct::Undo, None).await.unwrap();
        assert_eq!(back.state, NeedsState::Open);

        let other = asked(
            &crew,
            &d,
            "Move the nightly job to 2am?",
            &["Move it", "Leave it"],
            "Move it",
        )
        .await;
        eventually("its popup", async || {
            (popups(other.id).await == 1).then_some(())
        })
        .await;
        // A look at the items settles popups too: the last one ends before
        // this one closes, so only the call below settles its popup.
        stop.cancel();
        looks_ended(&crew).await;
        d.store()
            .item_close(
                other.id,
                workforce_desk::open_item::ClosedBy::Boss,
                "The job was moved by its owner.",
            )
            .await
            .unwrap();
        assert_eq!(crew.settle_alerts().await, 1);
        assert_eq!(popups(other.id).await, 0);
        let listed = crew.needs_listed().await.unwrap();
        let settled = listed
            .iter()
            .find(|n| n.id == other.id)
            .expect("kept a day");
        assert_eq!(settled.state, NeedsState::Resolved);
        assert_eq!(
            settled.result.as_deref(),
            Some("The job was moved by its owner.")
        );
    })
    .await;
}

/// "You decide, Desk" with a suggestion is the person's answer with it,
/// said as left to Desk; with none it goes to the boss to decide.
#[tokio::test(flavor = "multi_thread")]
async fn you_decide_desk_goes_with_the_suggestion_or_hands_it_to_the_boss() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"suggest\"\n",
            &[],
        )
        .await;
        let item = asked(
            &crew,
            &d,
            "Which region for the replica?",
            &["London", "Dublin"],
            "Dublin",
        )
        .await;
        let left = crew
            .needs_act(item.id, NeedsAct::Delegate, None)
            .await
            .unwrap();
        assert_eq!(left.state, NeedsState::Delegated);
        assert_eq!(
            left.result.as_deref(),
            Some("You left it to Desk: it went with “Dublin”.")
        );
        assert!(!left.undo, "its boss already has the answer");
        assert!(matches!(
            crew.needs_act(item.id, NeedsAct::Undo, None).await,
            Err(ItemRefused::Cant(why)) if why.contains("already has your answer")
        ));
        assert_eq!(popups(item.id).await, 0);
    })
    .await;
}

/// A session's question set aside from its form is dismissed for good: its
/// popup settles, and Undo says in words that the session has it.
#[tokio::test(flavor = "multi_thread")]
async fn setting_a_sessions_question_aside_dismisses_it_for_good() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"watch\"\n",
            &[],
        )
        .await;
        let s = new_session(&d, dir.path(), "acme-api").await;
        let asked = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "desk", "text": "May I drop the legacy table?", "wait_seconds": 60}),
                Some(std::time::Duration::from_millis(10)),
            )
            .await
            .unwrap();
        let ask: uuid::Uuid = serde_json::from_value(asked["id"].clone()).unwrap();
        let item = eventually("its item", async || {
            d.store().item_of_line(ask).await.unwrap()
        })
        .await;
        let item = anchored(&d, item.id).await;
        eventually("its popup", async || {
            (popups(item.id).await == 1).then_some(())
        })
        .await;

        let dropped = crew
            .needs_act(item.id, NeedsAct::Dismiss, None)
            .await
            .unwrap();
        assert_eq!(dropped.state, NeedsState::Dismissed);
        assert!(!dropped.undo, "the session's question stays set aside");
        assert_eq!(popups(item.id).await, 0);
        assert!(matches!(
            crew.needs_act(item.id, NeedsAct::Undo, None).await,
            Err(ItemRefused::Cant(why)) if why.contains("set the session's question aside")
        ));
    })
    .await;
}

/// Two hubs on one database: a question one has given the person is
/// neither posted nor popped up again by the other, and both settling its
/// popup at once settle it once. Both hubs' loops have ended before the item
/// closes: each look at the items settles popups too, and would settle
/// this one first.
#[tokio::test(flavor = "multi_thread")]
async fn two_hubs_make_one_item_one_popup_and_settle_it_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let watch = "[oversight]\nenabled = true\nlevel = \"watch\"\n";
        let d = desk(pool, one.path()).await;
        let stop = CancellationToken::new();
        let (_overseer, crew, d, _llm) =
            overseeing_until(one.path(), d, "ok", watch, &[], FAST, stop.clone()).await;
        let (overseer2, _llm2) = agent(two.path(), "desk", "ok").await;
        write_config(&overseer2, watch);
        let still = CancellationToken::new();
        still.cancel();
        let crew2 = CrewHub::start(
            hub(std::slice::from_ref(&overseer2)),
            d.clone(),
            FAST,
            still,
        );
        crew2.tooled(&overseer2).await;
        let s = new_session(&d, one.path(), "acme-web").await;
        let asked = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "desk", "text": "May I rotate the signing key?", "wait_seconds": 60}),
                Some(std::time::Duration::from_millis(10)),
            )
            .await
            .unwrap();
        let ask: uuid::Uuid = serde_json::from_value(asked["id"].clone()).unwrap();
        let item = eventually("its item", async || {
            d.store().item_of_line(ask).await.unwrap()
        })
        .await;
        let item = anchored(&d, item.id).await;
        eventually("its popup", async || {
            (popups(item.id).await == 1).then_some(())
        })
        .await;

        // The second hub's boss has the DM too: with no one in it, it would
        // neither post nor settle anything, whatever the first had done.
        let dm = overseer2
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer2.sessions.save(&dm).unwrap();
        assert_eq!(crew2.person(None).as_deref(), Some(PERSON));
        let q = d.store().line_message(ask).await.unwrap().unwrap();
        crew2.post_question(&q).await;
        assert!(super::items::dm_posts(&overseer2, "acme-web asks:").is_empty());
        assert_eq!(popups(item.id).await, 1, "one popup");

        stop.cancel();
        for c in [&crew, &crew2] {
            looks_ended(c).await;
        }
        assert_eq!(popups(item.id).await, 1, "still one, and open");
        d.store()
            .item_close(
                item.id,
                workforce_desk::open_item::ClosedBy::Boss,
                "Not needed.",
            )
            .await
            .unwrap();
        let (a, b) = tokio::join!(crew.settle_alerts(), crew2.settle_alerts());
        assert_eq!(a + b, 1, "settled once");
        assert_eq!(popups(item.id).await, 0);
    })
    .await;
}

/// What the person said they'd do by a time is one promise, from the
/// promises source, out of sight until its check-in; said again, it is
/// the same one.
#[tokio::test(flavor = "multi_thread")]
async fn a_promise_waits_out_of_sight_until_its_check_in() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"watch\"\n",
            &[],
        )
        .await;
        let at = chrono::Utc::now() + chrono::Duration::hours(20);
        let ask = tool(&crew, super::super::items::ASK);
        let promise = |check_in: &str| {
            workforce_agent::tools::Tool::execute(
                &ask,
                json!({"text": "Send the contract to the landlord", "kind": "promise", "check_in": check_in}),
            )
        };
        let r = promise(&at.to_rfc3339()).await.unwrap();
        assert!(r.success, "{:?}", r.error);
        assert!(promise(&at.to_rfc3339()).await.unwrap().success);
        let items: Vec<OpenItem> = d
            .store()
            .items_not_closed(None)
            .await
            .unwrap()
            .into_iter()
            .filter(|i| i.dedupe_key.starts_with("follow:"))
            .collect();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].dedupe_key, "follow:send the contract to the landlord");
        assert_eq!(items[0].needs, Some(NeedsKind::Promise));
        assert_eq!(
            items[0].snoozed_until.map(|t| t.timestamp()),
            Some(at.timestamp())
        );
        assert_eq!(popups(items[0].id).await, 0, "nothing pops before its check-in");

        let refused = workforce_agent::tools::Tool::execute(
            &ask,
            json!({"text": "Which plan?", "check_in": at.to_rfc3339()}),
        )
        .await
        .unwrap();
        assert!(!refused.success, "a question has no check-in");
    })
    .await;
}
