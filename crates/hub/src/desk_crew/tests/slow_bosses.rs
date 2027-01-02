//! At Act fully a boss that is only slow is never what a session's work
//! waits on, and its work never silently becomes the person's (7 Dec: the
//! boss's plan turn failed with "529 Overloaded" and nothing tried it
//! again). Its own turns that fail are tried again, each wait longer:
//! a session's question stays its own, a plan's turn is told again, and a
//! session waiting on it wakes it. Only once it is down (its breaker holds
//! it, or its turns keep failing) is the person told, once, what is stuck,
//! why, and the fix.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};
use workforce_desk::line::Asked;
use workforce_desk::open_item::OpenItem;
use workforce_desk::plan::{Draft, DraftTicket};
use workforce_desk::NewPlan;

use super::super::line::LINE;
use super::super::plan::PLAN;
use super::*;

/// Act fully anywhere, every switch it needs on.
const FULL: &str = "[oversight]\nenabled = true\nlevel = \"full\"\nact = { nudge = true }\n\
    updates = { enabled = false }\n[oversight.full]\nanywhere = true\n";

/// The boss's model fails the next `times` turns whose prompt has `mark`.
pub(super) async fn failing(llm: &wiremock::MockServer, mark: &str, times: u64) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(mark))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"error": {"message": "the request failed"}})),
        )
        .up_to_n_times(times)
        .with_priority(1)
        .mount(llm)
        .await;
}

/// The prompts the boss's model was sent that have every one of `parts`.
async fn sent(llm: &wiremock::MockServer, parts: &[&str]) -> usize {
    llm.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).to_string())
        .filter(|b| parts.iter().all(|p| b.contains(p)))
        .count()
}

/// The open item of `desk`'s keyed `key`.
async fn item(d: &Desk, key: &str) -> Option<OpenItem> {
    d.store()
        .items_not_closed(Some("desk"))
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.dedupe_key == key)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_boss_is_down_once_its_turns_keep_failing_and_up_once_one_runs() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, _d, _llm) = overseeing(dir.path(), pool, "ok", FULL, &[]).await;
        let fail = || crew.turn_went("desk", Some("529 Overloaded"));
        for _ in 1..super::super::down::DOWN_AFTER {
            fail();
        }
        assert_eq!(crew.boss_down("desk"), None, "slow, not down");
        fail();
        let down = crew.boss_down("desk").expect("down");
        assert!(down.contains("529 Overloaded"), "{down}");
        crew.turn_ran(
            "desk",
            &Err::<(), _>(eyre::eyre!(crate::hub_core::live_turns::TurnBusy)),
        );
        assert!(
            crew.boss_down("desk").is_some(),
            "a turn that didn't start says nothing"
        );
        crew.turn_went("desk", None);
        assert_eq!(crew.boss_down("desk"), None);

        fail();
        fail();
        fail();
        assert!(crew.boss_down("desk").is_some());
        tokio::time::sleep(FAST.minute * 11).await;
        assert_eq!(
            crew.boss_down("desk"),
            None,
            "tried again once a while has passed"
        );
    })
    .await;
}

/// A session's question whose line turn failed stays the boss's: asked
/// again in another turn, and answered once one runs; never escalated for
/// the failure.
#[tokio::test(flavor = "multi_thread")]
async fn at_act_fully_a_question_whose_line_turn_failed_is_asked_again_not_given_to_the_person() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, llm) =
            overseeing(dir.path(), pool, "Yes, drop it.", FULL, &[]).await;
        let (_, o) = crew.overseer_service().unwrap();
        assert!(crew.unbound(&o));
        let s = new_session(&d, dir.path(), "Legacy removal").await;
        failing(&llm, LINE, 2).await;
        let asked = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "desk", "text": "Drop the legacy queue table?", "wait_seconds": 60}),
                Some(Duration::from_millis(10)),
            )
            .await
            .unwrap();
        let ask: uuid::Uuid = serde_json::from_value(asked["id"].clone()).unwrap();
        eventually("its line turn tried again", async || {
            (sent(&llm, &[LINE]).await >= 2).then_some(())
        })
        .await;
        let q = d.store().line_message(ask).await.unwrap().unwrap();
        assert_eq!(q.asked, Some(Asked::Open), "still the boss's: {q:?}");
        let q = eventually("its question answered", async || {
            d.store()
                .line_message(ask)
                .await
                .unwrap()
                .filter(|q| q.asked != Some(Asked::Open))
        })
        .await;
        assert_eq!(q.asked, Some(Asked::Answered), "{q:?}");
    })
    .await;
}

/// A plan proposed for `goal`, as the boss proposes it.
async fn proposed(d: &Desk, dir: &std::path::Path, goal: &str) -> uuid::Uuid {
    d.propose_plan(
        NewPlan {
            draft: Draft {
                goal: goal.into(),
                tickets: vec![DraftTicket {
                    title: "Fix the flaky test".into(),
                    folder: dir.to_string_lossy().into_owned(),
                    ..Default::default()
                }],
            },
            board: None,
            parallel: None,
            engine: workforce_desk::engine::Engine::Claude,
            group: None,
            budget: None,
            result: None,
            goal_ticket: None,
        },
        &workforce_desk::crew::Party::manager("desk", "Desk"),
        &By::manager("desk", "Desk", "Sam asked for a green suite."),
    )
    .await
    .unwrap()
    .summary
    .plan
    .id
}

/// The open item keyed `key`, once it opens: within a minute.
async fn opened(d: &Desk, key: &str) -> OpenItem {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(i) = item(d, key).await {
                return i;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the person told")
}

/// The 7 Dec case: a plan's turn that fails is told again after a wait;
/// failing on, the person gets one item saying what is stuck, why and the
/// fix; it is still told again, and the turn that runs closes the item.
#[tokio::test(flavor = "multi_thread")]
async fn at_act_fully_a_failed_plan_turn_is_told_again_and_the_person_told_once_it_keeps_failing() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, llm) = overseeing(dir.path(), pool, "ok", FULL, &[]).await;
        let id = proposed(&d, dir.path(), "Make the suite green").await;
        let key = format!("plan_turns:{id}");
        failing(&llm, PLAN, u64::from(super::super::down::DOWN_AFTER)).await;
        crew.plan_turn(id, vec!["MAN-1 is done.".into()]).await;
        eventually("its turn told again", async || {
            (sent(&llm, &[PLAN, "MAN-1 is done."]).await >= 2).then_some(())
        })
        .await;
        // Told again after each wait and its plan's gathering: up to a
        // minute in all.
        let stuck = opened(&d, &key).await;
        assert!(
            stuck.text.contains("Make the suite green") && stuck.text.contains("To fix it"),
            "{}",
            stuck.text
        );
        // Its model back, the turn it is given again runs, with what it
        // was to review, and closes the item.
        let told = sent(&llm, &[PLAN, "MAN-1 is done."]).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            while item(&d, &key).await.is_some() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("its item closed by a turn that ran");
        assert!(sent(&llm, &[PLAN, "MAN-1 is done."]).await > told);
    })
    .await;
}

/// VEL-88: a line whose turn failed and is told again stays kept as said
/// till then; one whose turn was cancelled doesn't, nor one of a plan that
/// ended while it was under way.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_is_kept_as_said_while_its_failed_turn_is_told_again_and_let_go_when_cancelled() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, llm) = overseeing(dir.path(), pool, "ok", FULL, &[]).await;
        let id = proposed(&d, dir.path(), "Make the suite green").await;
        failing(&llm, PLAN, 1).await;
        let ci = "MAN-1: CI on #7's head 1a2b3c4 is green";
        crew.say_to_boss(id, vec![(ci.into(), vec!["told:7".into()])]);
        let keeps = |record: &str| crew.plan_watch.lock().keeps(record);
        eventually("its turn failed", async || {
            (sent(&llm, &[PLAN, ci]).await >= 1).then_some(())
        })
        .await;
        assert_eq!(keeps("told:7"), (true, 1), "to be told again");
        eventually("told again", async || {
            (sent(&llm, &[PLAN, ci]).await >= 2 && keeps("told:7") == (true, 0)).then_some(())
        })
        .await;

        // Cancelled while its boss is busy with something else.
        let red = "MAN-1: CI on #7's head 1a2b3c4 is red";
        crew.with_mind("desk", "a test", async {
            let c = Arc::clone(&crew);
            crew.say_to_boss(id, vec![(red.into(), vec!["told:red".into()])]);
            let turn = tokio::spawn(async move { c.plan_turn(id, vec![red.into()]).await });
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(keeps("told:red"), (true, 1), "under way");
            turn.abort();
            eventually("let go once cancelled", async || {
                (keeps("told:red") == (false, 0)).then_some(())
            })
            .await;

            // The same words twice, each kept by a record of its own: both
            // stay, and both are let go as the plan ends.
            crew.say_to_boss(id, vec![(red.into(), vec!["told:red".into()])]);
            crew.say_to_boss(id, vec![(red.into(), vec!["told:again".into()])]);
            assert_eq!(keeps("told:red"), (true, 1), "under way");
            assert_eq!(keeps("told:again"), (true, 1), "under way");
            d.drop_plan(id, workforce_desk::OnDrop::Leave, &By::you())
                .await
                .unwrap();
            eventually("let go as its plan ended", async || {
                let gone = (false, 0);
                (keeps("told:red") == gone && keeps("told:again") == gone).then_some(())
            })
            .await;
        })
        .await;
    })
    .await;
}

/// A plan dropped while its turns keep failing has nothing left stuck:
/// its item closes, though its boss's model never came back.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_dropped_while_its_turns_fail_closes_its_item() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, llm) = overseeing(dir.path(), pool, "ok", FULL, &[]).await;
        let id = proposed(&d, dir.path(), "Retire the old queue").await;
        let key = format!("plan_turns:{id}");
        failing(&llm, PLAN, 1_000).await;
        crew.plan_turn(id, vec!["MAN-2 is done.".into()]).await;
        opened(&d, &key).await;
        d.drop_plan(id, workforce_desk::OnDrop::Leave, &By::you())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(60), async {
            while item(&d, &key).await.is_some() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("its item closed once its plan was dropped");
    })
    .await;
}

/// A session stopped on a choice for its Act fully boss wakes the boss,
/// a bound apart, rather than becoming the person's; still unanswered after
/// that, the person has it, saying why.
#[tokio::test(flavor = "multi_thread")]
async fn at_act_fully_a_session_waiting_on_its_boss_wakes_it_before_the_person_has_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, _crew, d, llm) = overseeing(dir.path(), pool, "ok", FULL, &[]).await;
        let (s, _) = super::silent_waits::stopped(&d, dir.path(), "Cufflink Migration").await;
        d.line_call(
            s.id,
            "tell",
            &json!({"to": "desk", "text": "Both need your decision: (a) upgrade staging, \
                    (b) pin the drill. I recommend (a)."}),
            None,
        )
        .await
        .unwrap();
        let woken = ["Cufflink Migration (session_id", "has waited"];
        eventually("the boss woken for it", async || {
            (sent(&llm, &woken).await >= 1).then_some(())
        })
        .await;
        let waiting = |i: &OpenItem| i.dedupe_key.starts_with(&format!("waiting:{}:", s.id));
        assert!(
            !d.store()
                .items_not_closed(Some("desk"))
                .await
                .unwrap()
                .iter()
                .any(waiting),
            "not the person's while the boss is woken for it"
        );
        let given = eventually("the person given it", async || {
            d.store()
                .items_not_closed(Some("desk"))
                .await
                .unwrap()
                .into_iter()
                .find(waiting)
        })
        .await;
        assert!(sent(&llm, &woken).await >= super::super::waiting::WAKES as usize);
        assert!(
            given
                .cant_decide
                .as_deref()
                .unwrap_or_default()
                .contains("was woken for it"),
            "{given:?}"
        );
    })
    .await;
}
