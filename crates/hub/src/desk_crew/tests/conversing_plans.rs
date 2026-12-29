//! A boss that runs as one conversation makes Desk plans with `crew.plan`
//! and keeps them current, a ticket of one changing through it; its plan
//! moving on reaches it as a `plan` notice in its own tools' words; a plan
//! with nothing left to do is finished by Desk and the boss told once; one
//! settled with its goal not read met is finished by the boss, or by Desk
//! once the goal is met; a goal the person agreed is kept with its facts
//! and checkpoints; an approved plan's tickets start, held for the boss;
//! and a plan made before its conversation began is left to it, and its
//! boss told so once, until the person approves a change to it since.

use workforce_desk::board::TicketState;
use workforce_desk::open_item::OpenKind;
use workforce_desk::plan::{Paused, PlanState};

use super::super::hold::{Hold, Until};
use super::conversing::{conversing, with_stores, Boss};
use super::plans::{judged, person_says, proposed, started};
use super::*;
use crate::boss::store::NoticeKind;
use crate::desk_crew::plan_conversing::{done_dedupe, left_dedupe, settled_dedupe};

const ACTS: &str = "hand_out_work = true";

/// The plan of `made`, a `crew.plan` propose, and its tickets' keys.
fn made_plan(made: &Value) -> (uuid::Uuid, Vec<String>) {
    let plan = &made["proposed"];
    let keys = plan["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap().to_string())
        .collect();
    (plan["plan_id"].as_str().unwrap().parse().unwrap(), keys)
}

/// Every ticket of plan `id` moved to `state`.
async fn all_moved(d: &Desk, id: uuid::Uuid, state: TicketState) {
    for t in d.plan(id).await.unwrap().tickets {
        let mv = workforce_desk::Move {
            state,
            before: None,
            after: None,
        };
        d.move_ticket(t.ticket.ticket.id, mv, &By::you())
            .await
            .unwrap();
    }
}

/// How many rows of the person's DM carry plan `id`'s card.
async fn plan_cards(b: &Boss, id: uuid::Uuid) -> usize {
    let sessions = &b.overseer.sessions;
    let rows = sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .and_then(|head| sessions.get(&head.id).unwrap())
        .map(|s| s.messages)
        .unwrap_or_default();
    let ids: Vec<String> = rows.iter().map(|m| m.id.clone()).collect();
    b.d.store()
        .extras(&ids)
        .await
        .unwrap()
        .values()
        .filter(|e| e.plan.as_ref().is_some_and(|p| p.id == id))
        .count()
}

/// The notice the boss's conversation was given known by `dedupe`, whether
/// or not a turn took it since, or its Watch was handed it.
async fn told(b: &Boss, dedupe: &str) -> Option<crate::boss::store::NewNotice> {
    crate::boss::channels::noticed(b.store.as_ref(), b.conversation, dedupe)
        .await
        .unwrap()
        .map(|n| n.notice)
}

/// The `plan` notices waiting for the boss's conversation or its Watch
/// that say `said`.
async fn plan_notices(b: &Boss, said: &str) -> Vec<crate::boss::store::NewNotice> {
    b.heard()
        .await
        .into_iter()
        .filter(|n| n.kind == NoticeKind::Plan && n.text.contains(said))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_boss_makes_a_desk_plan_of_tickets_and_keeps_it_current() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let folder = dir.path().to_string_lossy().into_owned();
        let tickets: Vec<Value> = (1..=3)
            .map(|i| json!({ "title": format!("Fix flaky test {i}"), "folder": folder }))
            .collect();
        let made = b
            .call(
                "crew.plan",
                json!({ "action": "propose", "goal": "Make the suite green", "result": judged(),
                        "tickets": tickets, "parallel": 1 }),
            )
            .await
            .unwrap();
        assert_eq!(made["proposed"]["state"], "proposed", "{made}");
        let (id, keys) = made_plan(&made);
        assert_eq!(keys.len(), 3, "{made}");
        let plan = b.d.plan(id).await.unwrap();
        assert_eq!(plan.summary.plan.boss, "desk");
        assert_eq!(plan.tickets.len(), 3);
        assert_eq!(b.d.plan_needs().len(), 1, "the person is asked to approve it");
        eventually("its card in the DM", async || {
            (plan_cards(&b, id).await > 0).then_some(())
        })
        .await;
        assert_eq!(made["card_shown"], true, "{made}");
        assert!(
            made["note"].as_str().unwrap().contains("Approve and start button"),
            "the boss names the card's own button: {made}"
        );
        assert!(
            !made.to_string().contains("crew.plan_update"),
            "said in its own tools' words: {made}"
        );

        b.d.approve_plan(id, 1, &By::you()).await.unwrap();
        b.d.pause_plan(id, Paused::Person, &By::you()).await.unwrap();
        let reordered = b
            .call(
                "crew.plan",
                json!({ "action": "update", "plan_id": id.to_string(), "why": "The third unblocks the rest.",
                        "tickets": [
                            { "key": keys[2], "title": "Fix flaky test 3", "folder": folder },
                            { "key": keys[0], "title": "Fix flaky test 1", "folder": folder, "needs": [0] },
                            { "key": keys[1], "title": "Fix flaky test 2", "folder": folder, "needs": [0] },
                        ] }),
            )
            .await
            .unwrap();
        assert_eq!(reordered["change"], "minor", "{reordered}");
        assert_eq!(reordered["applied"], true, "{reordered}");
        let renamed = b
            .call(
                "crew.ticket_edit",
                json!({ "action": "edit", "ticket": keys[0], "title": "Fix the flaky login test",
                        "reason": "It is the login test that flakes." }),
            )
            .await
            .unwrap();
        assert!(
            renamed["note"].as_str().unwrap().contains("went through the plan"),
            "{renamed}"
        );
        assert!(
            !renamed.to_string().contains("crew.plan_update"),
            "said in its own tools' words: {renamed}"
        );

        let read = b
            .call(
                "crew.plan",
                json!({ "action": "read", "plan_id": id.to_string(), "briefs": true }),
            )
            .await
            .unwrap();
        for key in &keys {
            assert!(read.to_string().contains(key.as_str()), "{key}: {read}");
        }
        assert!(read.to_string().contains("Fix the flaky login test"), "{read}");
        let added = b
            .call(
                "crew.plan",
                json!({ "action": "update", "plan_id": id.to_string(), "why": "The docs are stale too.",
                        "tickets": [
                            { "key": keys[2], "title": "Fix flaky test 3", "folder": folder },
                            { "key": keys[0], "title": "Fix flaky test 1", "folder": folder, "needs": [0] },
                            { "key": keys[1], "title": "Fix flaky test 2", "folder": folder, "needs": [0] },
                            { "title": "Update the docs", "folder": folder },
                        ] }),
            )
            .await
            .unwrap();
        assert_eq!(added["change"], "scope", "{added}");
        assert_eq!(added["applied"], false, "a change of scope waits for the person");
        assert_eq!(added["card_shown"], true, "its card for the change is in the chat: {added}");
        assert!(
            added["note"].as_str().unwrap().contains("Approve the change button"),
            "{added}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_watch_a_conversation_boss_makes_no_plan() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("watch", ACTS)).await;
        let refused = b
            .call(
                "crew.plan",
                json!({ "action": "propose", "goal": "Make the suite green", "result": judged(),
                        "tickets": [{ "title": "Fix it", "folder": dir.path().to_string_lossy() }] }),
            )
            .await
            .unwrap_err();
        assert!(refused.starts_with("At Watch I only look"), "{refused}");
        assert!(b.d.plan_needs().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn its_plan_moving_on_reaches_its_conversation_as_a_notice_in_its_own_words() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let id = proposed(&b.d, dir.path(), 2).await.summary.plan.id;
        b.d.approve_plan(id, 1, &By::you()).await.unwrap();
        b.d.pause_plan(id, Paused::Person, &By::you())
            .await
            .unwrap();
        let p = b.d.plan(id).await.unwrap().summary.plan;
        assert!(b.crew.runs_plan(&p).await, "a plan it made is run for it");
        // Held, no turn of the boss runner takes the notice before it is read.
        b.store
            .pause(b.conversation, crate::boss::store::PauseWhy::Stop, None)
            .await
            .unwrap();

        b.crew
            .plan_turn(id, vec!["DES-1 “Fix flaky test 1” is in Review".into()])
            .await;
        let told = plan_notices(&b, "is in Review").await;
        assert_eq!(told.len(), 1, "{told:?}");
        let n = &told[0];
        assert_eq!(n.about.as_deref(), Some(format!("plan:{id}").as_str()));
        assert!(n.text.contains("crew.plan (action update)"), "{}", n.text);
        assert!(n.text.contains("crew.send"), "{}", n.text);
        assert!(!n.text.contains("crew.plan_update"), "{}", n.text);
        assert!(!n.text.contains("crew.nudge"), "{}", n.text);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_with_nothing_left_to_do_is_finished_by_desk_and_its_boss_told_once() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let id = proposed(&b.d, dir.path(), 2).await.summary.plan.id;
        b.d.approve_plan(id, 1, &By::you()).await.unwrap();
        all_moved(&b.d, id, TicketState::Done).await;

        b.crew
            .plan_turn(id, vec!["Every ticket is done.".into()])
            .await;
        assert_eq!(
            b.d.plan(id).await.unwrap().summary.plan.state,
            PlanState::Done
        );
        b.crew
            .plan_turn(id, vec!["Every ticket is done.".into()])
            .await;
        let finished = told(&b, &done_dedupe(id)).await.expect("told");
        assert!(
            finished.text.contains("don't tell them again"),
            "{}",
            finished.text
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_boss_finishes_only_a_plan_settled_with_its_goal_not_read_met() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let folder = dir.path().to_string_lossy().into_owned();
        let made = b
            .call(
                "crew.plan",
                json!({ "action": "propose", "goal": "Make the suite green", "result": judged(),
                        "tickets": [{ "title": "Fix flaky test 1", "folder": folder },
                                    { "title": "Fix flaky test 2", "folder": folder }] }),
            )
            .await
            .unwrap();
        let (id, _) = made_plan(&made);
        b.d.approve_plan(id, 1, &By::you()).await.unwrap();
        let finish = json!({ "action": "finish", "plan_id": id.to_string(),
                             "summary": "Not read met: the suite still flakes. Both fixes landed." });
        let early = b.call("crew.plan", finish.clone()).await.unwrap_err();
        assert!(early.contains("still has tickets"), "{early}");

        all_moved(&b.d, id, TicketState::Dropped).await;
        b.crew.plan_turn(id, vec!["Every ticket is settled.".into()]).await;
        b.crew.plan_turn(id, vec!["Every ticket is settled.".into()]).await;
        let p = b.d.plan(id).await.unwrap().summary.plan;
        let settled = told(&b, &settled_dedupe(&p)).await.expect("told");
        assert!(
            settled.text.contains("crew.plan (action finish)"),
            "{}",
            settled.text
        );
        assert!(b.crew.settled_told(&p).await);
        assert_ne!(
            b.d.plan(id).await.unwrap().summary.plan.state,
            PlanState::Done,
            "left for its boss to add work, ask, or finish"
        );

        let finished = b.call("crew.plan", finish).await.unwrap();
        assert_eq!(finished["finished"], id.to_string(), "{finished}");
        assert_eq!(
            b.d.plan(id).await.unwrap().summary.plan.state,
            PlanState::Done
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_made_before_its_conversation_began_is_left_to_it_and_one_made_since_runs() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let old = proposed(&d, dir.path(), 2).await.summary.plan.id;
        d.approve_plan(old, 1, &By::you()).await.unwrap();
        let b = Boss::over(
            dir.path(),
            d,
            store,
            &conversing("act", ACTS),
            crate::boss::BossKey::MAIN,
        )
        .await;
        b.open_dm();
        let bring = async || {
            let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
            crate::boss::conversation::bring_classic(&b.crew, b.crew.bosses().unwrap(), &c)
                .await
                .unwrap();
            b.store
                .items(b.conversation, false)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|i| i.source)
                .collect::<Vec<_>>()
        };
        assert!(bring().await.contains(&format!("plan:{old}")));
        let p = b.d.plan(old).await.unwrap().summary.plan;
        assert!(
            !b.crew.runs_plan(&p).await,
            "the classic boss's plan never starts by surprise"
        );

        let folder = dir.path().to_string_lossy().into_owned();
        let made = b
            .call(
                "crew.plan",
                json!({ "action": "propose", "goal": "Make the suite green", "result": judged(),
                        "tickets": [{ "title": "Fix flaky test 1", "folder": folder }] }),
            )
            .await
            .unwrap();
        let (id, _) = made_plan(&made);
        b.d.approve_plan(id, 1, &By::you()).await.unwrap();
        assert!(
            !bring().await.contains(&format!("plan:{id}")),
            "brought again as the classic boss's work settles, its own plan isn't"
        );
        let p = b.d.plan(id).await.unwrap().summary.plan;
        assert!(b.crew.runs_plan(&p).await, "a plan it made is run for it");

        all_moved(&b.d, old, TicketState::Done).await;
        let finish = json!({ "action": "finish", "plan_id": old.to_string(),
                             "summary": "Both fixes landed." });
        let finished = b.call("crew.plan", finish).await.unwrap();
        assert_eq!(finished["finished"], old.to_string(), "{finished}");
        assert_eq!(
            b.d.plan(old).await.unwrap().summary.plan.state,
            PlanState::Done,
            "the boss finishes the classic plan Desk leaves to it"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_settled_plan_whose_goal_is_met_later_is_finished_by_desk() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let folder = dir.path().to_string_lossy().into_owned();
        let made = b
            .call(
                "crew.plan",
                json!({ "action": "propose", "goal": "Make the suite green", "result": judged(),
                        "tickets": [{ "title": "Fix flaky test 1", "folder": folder }] }),
            )
            .await
            .unwrap();
        let (id, _) = made_plan(&made);
        b.d.approve_plan(id, 1, &By::you()).await.unwrap();
        all_moved(&b.d, id, TicketState::Dropped).await;
        b.crew
            .plan_turn(id, vec!["Every ticket is settled.".into()])
            .await;
        let p = b.d.plan(id).await.unwrap().summary.plan;
        assert!(told(&b, &settled_dedupe(&p)).await.is_some());

        let met = workforce_desk::goal::Met {
            at: chrono::Utc::now(),
            by: workforce_desk::goal::MetBy::Person,
            why: "The person says the suite is green.".into(),
        };
        b.crew.goal_met(id, met).await.unwrap();
        eventually("the plan finished", async || {
            b.crew.run_plans().await;
            (b.d.plan(id).await.ok()?.summary.plan.state == PlanState::Done).then_some(())
        })
        .await;
        eventually("its boss told", async || told(&b, &done_dedupe(id)).await).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_goal_the_person_agreed_is_kept_with_its_facts_and_checkpoints() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::new(dir.path(), pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        person_says(&b.overseer, "Yes please, make the suite green today");
        let folder = dir.path().to_string_lossy().into_owned();
        let made = b
            .call(
                "crew.plan",
                json!({ "action": "propose", "goal": "Make the suite green", "result": judged(),
                        "agreed": { "person_said": "make the suite green today" },
                        "tickets": [{ "title": "Fix flaky test 1", "folder": folder }] }),
            )
            .await
            .unwrap();
        let (id, _) = made_plan(&made);
        let p = b.d.plan(id).await.unwrap().summary.plan;
        assert_eq!(p.state, PlanState::Running, "agreed, so approved");
        assert_eq!(p.agreed.as_deref(), Some("make the suite green today"));

        let facts = b
            .call(
                "crew.plan",
                json!({ "action": "update", "plan_id": id.to_string(), "why": "Reported.",
                        "facts": [{ "said": "The flaky test is quarantined." }] }),
            )
            .await
            .unwrap();
        assert_eq!(facts["facts"][0]["checked"], false, "{facts}");
        let block = b.crew.goals_block("desk").await.unwrap();
        assert!(block.contains("The flaky test is quarantined. (unchecked)"), "{block}");

        let unshown = b
            .call(
                "crew.plan",
                json!({ "action": "update", "plan_id": id.to_string(), "why": "Showing the work.",
                        "checkpoint": { "part": 1, "said": "Half the suite is green", "evidence": [] } }),
            )
            .await
            .unwrap_err();
        assert!(unshown.starts_with("A checkpoint shows its evidence"), "{unshown}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_plan_starts_its_tickets_held_for_the_conversation_boss() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk_running(
            pool,
            dir.path(),
            Default::default(),
            installed_cli(dir.path()),
            not_installed(dir.path()),
        )
        .await;
        let b = Boss::over(
            dir.path(),
            d,
            store,
            &conversing("act", ACTS),
            crate::boss::BossKey::MAIN,
        )
        .await;
        b.open_dm();
        let folder = dir.path().to_string_lossy().into_owned();
        let made = b
            .call(
                "crew.plan",
                json!({ "action": "propose", "goal": "Make the suite green", "result": judged(),
                        "parallel": 1,
                        "tickets": [{ "title": "Fix flaky test 1", "folder": folder },
                                    { "title": "Fix flaky test 2", "folder": folder }] }),
            )
            .await
            .unwrap();
        let (id, _) = made_plan(&made);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            started(&b.d).is_empty(),
            "nothing runs before the person approves it"
        );

        b.d.approve_plan(id, 1, &By::you()).await.unwrap();
        let first = eventually("its first ticket's session", async || {
            started(&b.d).into_iter().next()
        })
        .await;
        let c = b.d.charge_of(first.id).unwrap();
        assert_eq!(c.boss, "desk", "held for the boss");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(started(&b.d).len(), 1, "its limit holds");
    })
    .await;
}

/// DW-1302: a plan said left once more, as by another hub or one started
/// again that forgot it said so, after its notice went to Watch, is kept
/// once there: main gains no row of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_said_left_again_once_watch_has_its_notice_adds_nothing_to_main() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let id = proposed(&b.d, dir.path(), 2).await.summary.plan.id;
        let plan = b.d.plan(id).await.unwrap().summary.plan;
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let watch = b
            .store
            .ensure_watch(uuid::Uuid::new_v4(), &main, "watch-row")
            .await
            .unwrap();
        let dedupe = left_dedupe(id);

        b.crew.plan_left(&plan).await;
        b.store.hand_to_watch(main.id, watch.id).await.unwrap();
        b.crew.plans_left_keep(&std::collections::HashSet::new());
        b.crew.plan_left(&plan).await;

        assert_eq!(b.store.noticed(main.id, &dedupe).await.unwrap(), None);
        let in_watch = b
            .pending_in(watch.id)
            .await
            .into_iter()
            .filter(|n| n.dedupe == dedupe)
            .count();
        assert_eq!(in_watch, 1, "kept once, in Watch");
    })
    .await;
}

/// VEL-88: a plan's notice wakes the conversation it went to: with a Watch
/// beside main, that is Watch, never main. No runner is up to wake it for
/// another reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_plans_notice_wakes_the_watch_it_was_routed_to() {
    use futures::StreamExt as _;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let id = proposed(&b.d, dir.path(), 2).await.summary.plan.id;
        let detail = b.d.plan(id).await.unwrap();
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let watch = b
            .store
            .ensure_watch(uuid::Uuid::new_v4(), &main, "watch-row")
            .await
            .unwrap();
        let (_, o) = b.crew.overseer_named("desk").unwrap();
        let mut kicks = b.crew.bosses().unwrap().bus.kicks().await.unwrap();

        let lines = ["DES-1: #7 merged.".to_string()];
        let went = b.crew.plan_noticed(&o, &detail, None, &lines).await;

        assert_eq!(went, crate::desk_crew::plan::Went::Told);
        let heard = b.pending_in(watch.id).await;
        assert!(
            heard.iter().any(|n| n.text.contains(&lines[0])),
            "{heard:?}"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while kicks.next().await != Some(watch.id) {}
        })
        .await
        .expect("its Watch woken");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_from_before_its_conversation_is_said_left_once_and_runs_once_the_person_approves_it_since(
) {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let old = proposed(&d, dir.path(), 2).await.summary.plan.id;
        d.approve_plan(old, 1, &By::you()).await.unwrap();
        let b = Boss::over(
            dir.path(),
            d,
            store,
            &conversing("act", ACTS),
            crate::boss::BossKey::MAIN,
        )
        .await;
        // Held, as main's Stop holds Watch too, no turn takes its notices
        // before they are counted.
        b.store
            .pause(b.conversation, crate::boss::store::PauseWhy::Stop, None)
            .await
            .unwrap();
        b.open_dm();
        let plan = async || b.d.plan(old).await.unwrap().summary.plan;
        let runs = async || b.crew.runs_plan(&plan().await).await;
        assert!(!runs().await, "the classic boss's plan is left");
        b.crew.plan_left(&plan().await).await;
        b.crew.plan_left(&plan().await).await;
        let n = eventually("its boss is told the plan is left to it", async || {
            told(&b, &left_dedupe(old)).await
        })
        .await;
        assert!(n.text.contains(&format!("plan_id {old}")), "{}", n.text);
        assert!(
            !n.text.contains("crew.plan_update"),
            "said in its own tools' words: {}",
            n.text
        );
        assert_eq!(
            plan_notices(&b, "Desk doesn't start the tickets").await.len(),
            1,
            "told once"
        );

        let keys: Vec<String> = b
            .d
            .plan(old)
            .await
            .unwrap()
            .tickets
            .iter()
            .map(|t| t.ticket.key.clone().unwrap())
            .collect();
        let folder = dir.path().to_string_lossy().into_owned();
        let update = |tickets: Value| {
            b.call(
                "crew.plan",
                json!({ "action": "update", "plan_id": old.to_string(), "why": "The second unblocks the first.", "tickets": tickets }),
            )
        };
        let reordered = json!([
            { "key": keys[1], "title": "Fix flaky test 2", "folder": folder },
            { "key": keys[0], "title": "Fix flaky test 1", "folder": folder },
        ]);
        let changed = update(reordered).await.unwrap();
        assert_eq!(changed["applied"], true, "{changed}");
        assert!(
            !runs().await,
            "a change of the boss's alone that applies without the person leaves it theirs"
        );
        b.crew.plan_left(&plan().await).await;
        assert_eq!(
            plan_notices(&b, "Desk doesn't start the tickets").await.len(),
            1,
            "and its boss isn't told again"
        );

        let added = json!([
            { "key": keys[1], "title": "Fix flaky test 2", "folder": folder },
            { "key": keys[0], "title": "Fix flaky test 1", "folder": folder },
            { "title": "Fix flaky test 3", "folder": folder },
        ]);
        let waits = update(added.clone()).await.unwrap();
        assert_eq!(waits["applied"], false, "{waits}");
        b.d.reject_plan(old, plan().await.revision, &By::you())
            .await
            .unwrap();
        assert!(!runs().await, "a change the person turned down leaves it theirs");

        let waits = update(added).await.unwrap();
        assert_eq!(waits["applied"], false, "{waits}");
        b.d.approve_plan(old, plan().await.revision, &By::you())
            .await
            .unwrap();
        assert!(
            runs().await,
            "a change the person approved since its conversation began makes it the conversation's own"
        );
        let mut now: Vec<Value> = b
            .d
            .plan(old)
            .await
            .unwrap()
            .tickets
            .iter()
            .map(|t| json!({ "key": t.ticket.key, "title": t.ticket.ticket.title, "folder": folder }))
            .collect();
        now.reverse();
        let changed = update(Value::Array(now)).await.unwrap();
        assert_eq!(changed["applied"], true, "{changed}");
        assert!(runs().await, "and a later change of the boss's alone keeps it so");
    })
    .await;
}

/// VEL-88: what Desk couldn't tell a session itself, that its review is
/// clean or its hold is over, isn't lost under a boss that runs as one
/// conversation, which is never woken: its conversation has it when it is
/// about a plan it runs, and it is the person's to tell otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_session_wasnt_told_reaches_its_conversation_boss_or_the_person() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = Boss::stopped(&base, pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        assert!(!b.crew.runs_classic("desk"));
        // Held, no turn of the boss runner takes the notice before it is read.
        b.store
            .pause(b.conversation, crate::boss::store::PauseWhy::Stop, None)
            .await
            .unwrap();
        let s = new_session(&b.d, &base, "web").await;
        let todos = async || {
            let open = b.d.store().items_not_closed(Some("desk")).await.unwrap();
            let todo = open.into_iter().filter(|i| i.kind == OpenKind::Todo);
            todo.filter(|i| i.session == Some(s.id))
                .map(|i| i.text)
                .collect::<Vec<_>>()
        };
        let why = "it couldn't be sent";
        let clean = async |plan: Option<uuid::Uuid>, said: &str| {
            let review = uuid::Uuid::new_v4();
            let left = b
                .crew
                .clean_untold("desk", plan, review, s.id, said, why)
                .await;
            assert!(left, "{said}");
        };

        let id = proposed(&b.d, &base, 2).await.summary.plan.id;
        b.d.approve_plan(id, 1, &By::you()).await.unwrap();
        b.d.pause_plan(id, Paused::Person, &By::you())
            .await
            .unwrap();
        clean(Some(id), "Desk's review of acme/web#7 is clean").await;
        eventually("its plan's conversation told", async || {
            let told = plan_notices(&b, "acme/web#7 is clean, and Desk couldn't tell web").await;
            (told.len() == 1).then_some(())
        })
        .await;
        assert_eq!(todos().await, Vec::<String>::new());

        clean(None, "Desk's review of acme/web#8 is clean").await;
        let raised = todos().await;
        assert_eq!(raised.len(), 1, "{raised:?}");
        assert!(raised[0].contains("acme/web#8 is clean"), "{raised:?}");
        assert!(raised[0].contains("Tell web"), "{raised:?}");

        // Of a plan that isn't there to be run either.
        let gone = Some(uuid::Uuid::new_v4());
        clean(gone, "Desk's review of acme/web#9 is clean").await;
        let raised = todos().await;
        assert_eq!(raised.len(), 2, "{raised:?}");

        let h = Hold {
            session: s.id,
            boss: "desk".into(),
            owner: "you".into(),
            directive_id: uuid::Uuid::new_v4(),
            question: uuid::Uuid::new_v4(),
            until: Until::DirectiveWithdrawn,
        };
        assert!(b.crew.hold_untold(&h, why).await);
        let raised = todos().await;
        assert_eq!(raised.len(), 3, "{raised:?}");
        assert!(
            raised
                .iter()
                .any(|t| t.contains("The hold on web is over") && t.contains("Tell web")),
            "{raised:?}"
        );
    })
    .await;
}

/// VEL-88: a hold that is over whose session can't be told so, under a boss
/// that runs as one conversation, is kept until the person's to-do to tell
/// it is: neither is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_that_is_over_is_kept_until_the_person_is_asked_to_say_so() {
    use workforce_desk::{charge::How, crew::Party, open_item::NewItem};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let sql = pool.clone();
        // Its boss may message no session.
        let acts = "nudge = false";
        let b = Boss::stopped(&base, pool, store, &conversing("act", acts)).await;
        b.open_dm();
        let s = new_session(&b.d, &base, "web").await;
        let boss = Party::manager("desk", "Desk");
        b.d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        let ask = NewItem::ask("desk", OpenKind::Ask, Some(s.id), "Merge it now?");
        let h = Hold {
            session: s.id,
            boss: "desk".into(),
            owner: "you".into(),
            // One that stands no longer.
            directive_id: uuid::Uuid::new_v4(),
            question: b.d.store().item_open(&ask).await.unwrap().item().id,
            until: Until::DirectiveWithdrawn,
        };
        b.d.store().hold_put(&h).await.unwrap();
        let run = async |statement: &str| {
            let client = sql.get().await.unwrap();
            client.batch_execute(statement).await.unwrap();
        };
        run(
            "CREATE FUNCTION refuse_todo() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$; \
             CREATE TRIGGER refuse_todo BEFORE INSERT ON boss_open_items FOR EACH ROW \
             WHEN (NEW.dedupe_key LIKE 'unheld:%') EXECUTE FUNCTION refuse_todo();",
        )
        .await;
        let kept = async || b.d.store().hold_of(s.id).await.unwrap();
        eventually("Desk to give up on telling it", async || {
            b.crew.sweep_holds().await;
            (b.crew.plan_watch.lock().tries(h.question) == 5).then_some(())
        })
        .await;
        assert_eq!(kept().await.as_ref(), Some(&h), "nobody was asked yet");

        run("DROP TRIGGER refuse_todo ON boss_open_items").await;
        eventually("the hold dropped", async || {
            b.crew.sweep_holds().await;
            kept().await.is_none().then_some(())
        })
        .await;
        let open = b.d.store().items_not_closed(Some("desk")).await.unwrap();
        let asked = open.iter().filter(|i| i.session == Some(s.id));
        let asked: Vec<_> = asked.map(|i| (i.kind, i.text.as_str())).collect();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].0, OpenKind::Todo, "{asked:?}");
        assert!(asked[0].1.contains("Tell web it may go on"), "{asked:?}");
    })
    .await;
}

/// Session `s` run by the boss `b`, held on directive `says` until the
/// person answers, its question closed as its session was.
async fn held_unasked(b: &Boss, s: uuid::Uuid, says: &str) -> Hold {
    use workforce_desk::open_item::{ClosedBy, NewItem};
    use workforce_desk::{charge::How, crew::Party, preference::MAIN, rooms::YOU};
    let boss = Party::manager("desk", "Desk");
    b.d.take_on(s, &boss, How::Handed, &Default::default(), &By::you())
        .await
        .unwrap();
    let store = b.d.store();
    let ask = NewItem::ask("desk", OpenKind::Ask, Some(s), "Merge it now?");
    let directive = store.directive_own(YOU, MAIN, says).await;
    let h = Hold {
        session: s,
        boss: "desk".into(),
        owner: YOU.into(),
        directive_id: directive.unwrap().unwrap().id,
        question: store.item_open(&ask).await.unwrap().item().id,
        until: Until::PersonAnswers,
    };
    store.hold_put(&h).await.unwrap();
    let closed = store.item_close(h.question, ClosedBy::Session, "It ended.");
    assert!(closed.await.unwrap().is_some());
    h
}

/// The person's open to-dos about session `s`: their ids and words.
async fn todos_about(b: &Boss, s: uuid::Uuid) -> Vec<(uuid::Uuid, String)> {
    let open = b.d.store().items_not_closed(Some("desk")).await.unwrap();
    open.into_iter()
        .filter(|i| i.kind == OpenKind::Todo && i.session == Some(s))
        .map(|i| (i.id, i.text))
        .collect()
}

/// VEL-88: a hold nothing asks the person about any more, under a boss that
/// can't be woken, is theirs to see to: raised once, closed once they are
/// asked again or the hold ends, raised again when it is so again, and never
/// again, by a hub started again either, once they closed it.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_nothing_asks_about_is_the_persons_to_see_to_until_they_close_it() {
    use workforce_desk::open_item::{ClosedBy, NewItem, DONE_WHY};
    use workforce_desk::preference::PrefState;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = Boss::stopped(&base, pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let web = new_session(&b.d, &base, "web").await.id;
        let api = new_session(&b.d, &base, "api").await.id;
        held_unasked(&b, web, "Releases need my OK").await;
        let ends = held_unasked(&b, api, "Migrations need my OK").await;
        let look = async || {
            b.crew.sweep_items(chrono::Duration::zero()).await;
            b.crew.sweep_holds().await;
        };
        let close = async |id: uuid::Uuid, by: ClosedBy, why: &str| {
            let closed = b.d.store().item_close(id, by, why).await;
            assert!(closed.unwrap().is_some());
        };

        b.crew.sweep_holds().await;
        let first = todos_about(&b, web).await;
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].1.contains("nothing asks them now"), "{first:?}");
        look().await;
        assert_eq!(todos_about(&b, web).await, first, "kept, and not doubled");
        assert_eq!(todos_about(&b, api).await.len(), 1);

        // Asked again: there is nothing for them to see to.
        let again = NewItem::ask("desk", OpenKind::Ask, Some(web), "Ship it today?");
        let again = b.d.store().item_open(&again).await.unwrap().item().id;
        look().await;
        assert_eq!(todos_about(&b, web).await.len(), 0, "asked again");
        close(again, ClosedBy::Session, "It ended.").await;
        look().await;
        let second = todos_about(&b, web).await;
        assert_eq!(second.len(), 1, "{second:?}");

        // Its hold over, there isn't either.
        let gone = b.d.store();
        let gone = gone.preference_set_state(ends.directive_id, PrefState::Retired);
        assert!(gone.await.unwrap().is_some());
        b.crew.sweep_items(chrono::Duration::zero()).await;
        assert_eq!(todos_about(&b, api).await.len(), 0, "its hold ended");

        // Closed as its session was, it is so again once that is back.
        close(second[0].0, ClosedBy::Session, "web ended.").await;
        look().await;
        let third = todos_about(&b, web).await;
        assert_eq!(third.len(), 1, "{third:?}");

        // They closed it, and it still stands: that is theirs to leave so.
        close(third[0].0, ClosedBy::Person, DONE_WHY).await;
        look().await;
        look().await;
        assert_eq!(todos_about(&b, web).await.len(), 0, "never again");
    })
    .await;
}

/// VEL-88: a to-do on a held session the person closed isn't raised again by
/// another boss that runs the session since.
#[tokio::test(flavor = "multi_thread")]
async fn a_to_do_the_person_closed_isnt_raised_again_by_another_boss() {
    use workforce_desk::open_item::{ClosedBy, NewItem, DONE_WHY};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = Boss::stopped(&base, pool, store, &conversing("act", ACTS)).await;
        b.open_dm();
        let web = new_session(&b.d, &base, "web").await.id;
        let h = held_unasked(&b, web, "Releases need my OK").await;
        let mut theirs = NewItem::ask("before", OpenKind::Todo, Some(web), "web is on hold");
        theirs.dedupe_key = format!("unasked:{web}:{}", h.question);
        let theirs = b.d.store().item_open(&theirs).await.unwrap().item().id;
        let closed = b.d.store().item_close(theirs, ClosedBy::Person, DONE_WHY);
        assert!(closed.await.unwrap().is_some());

        b.crew.sweep_holds().await;
        assert_eq!(todos_about(&b, web).await.len(), 0, "closed already");
    })
    .await;
}

/// VEL-88: until a hub just started has read what Act fully spent today, it
/// doesn't know the level it is at: a clean review and a hold nothing asks
/// about wait for it, neither lost nor said wrong.
#[tokio::test(flavor = "multi_thread")]
async fn what_depends_on_act_fully_waits_until_todays_spend_is_read() {
    use super::super::plan_watch::Untold;
    use workforce_desk::plan::PrRef;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let full = format!(
            "{}[oversight.full]\nanywhere = true\nbudget_usd_per_day = 200\n",
            conversing("full", ACTS)
        );
        let b = Boss::stopped(&base, pool, store, &full).await;
        b.open_dm();
        let web = new_session(&b.d, &base, "web").await.id;
        held_unasked(&b, web, "Releases need my OK").await;
        // Its loops end at the look they are at: none reads it again after.
        let mut syncs = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let now = *b.crew.synced.borrow();
            if now > 0 && now == syncs {
                break;
            }
            syncs = now;
        }
        b.crew.spent_today.lock().clear();
        b.crew.sweep_holds().await;
        assert_eq!(todos_about(&b, web).await.len(), 0, "not known yet");
        let (service, o) = b.crew.overseer_named("desk").unwrap();
        let pr = PrRef::new("acme", "web", 7);
        let told = b.crew.clean_told(&service, &o, web, &pr, "abc").await;
        assert!(matches!(told, Err(Untold::Person(_))), "{told:?}");

        b.crew.read_spent_today(&b.crew.overseers()).await;
        b.crew.sweep_holds().await;
        let raised = todos_about(&b, web).await;
        assert_eq!(raised.len(), 1, "{raised:?}");
        assert!(
            raised[0].1.contains("Have your boss ask you again"),
            "{raised:?}"
        );
    })
    .await;
}

/// VEL-88: on a day Act fully's budget is spent, a clean review and a hold
/// nothing asks about wait until it is in force again, rather than being
/// dropped, or said wrong; a hold that is over is told at once.
#[tokio::test(flavor = "multi_thread")]
async fn what_depends_on_act_fully_waits_while_its_budget_is_spent() {
    use super::super::plan_watch::Untold;
    use workforce_desk::plan::PrRef;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let full = format!(
            "{}[oversight.full]\nanywhere = true\nbudget_usd_per_day = 200\n",
            conversing("full", ACTS)
        );
        let b = Boss::stopped(&base, pool, store, &full).await;
        b.open_dm();
        let web = new_session(&b.d, &base, "web").await.id;
        let h = held_unasked(&b, web, "Releases need my OK").await;
        b.crew.pin_spent_today("desk", 500.0);
        let (service, o) = b.crew.overseer_named("desk").unwrap();
        let pr = PrRef::new("acme", "web", 7);
        let told = b.crew.clean_told(&service, &o, web, &pr, "abc").await;
        assert!(matches!(told, Err(Untold::Person(_))), "{told:?}");
        b.crew.sweep_holds().await;
        assert_eq!(todos_about(&b, web).await.len(), 0, "a later day's");
        let over = b.crew.hold_over_said(&h).await;
        assert!(!matches!(over, Err(Untold::Person(_))), "{over:?}");

        b.crew.pin_spent_today("desk", 0.0);
        b.crew.sweep_holds().await;
        let raised = todos_about(&b, web).await;
        assert_eq!(raised.len(), 1, "{raised:?}");
        assert!(
            raised[0].1.contains("Have your boss ask you again"),
            "{raised:?}"
        );
    })
    .await;
}
