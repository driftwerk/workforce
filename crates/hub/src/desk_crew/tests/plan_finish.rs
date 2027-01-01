//! A plan finishes once nothing is left of it to do (DW-768), whatever
//! told of it or didn't: its tickets settled before the crew ran, or while
//! Desk paused it, are seen on a runner pass; its closing summary is said
//! once; a plan the person paused is never finished under them; a boss
//! that only watches has it finished by Desk, in Desk's words; and the
//! boss ends or removes one only on the person's own words asking for it,
//! or their plain reply to its question, a finished one listed on its board
//! as finished; and one whose finish was refused (a ticket reopened during
//! its closing turn) is finished on a later pass once settled again; and
//! no boss turn is spent on a plan paused at a budget; a plan whose budget
//! pause has lifted is resumed before its closing turn starts, so its boss
//! writes the closing summary; and a boss's question whether to end or
//! remove one is Desk's, done only by the person's answer on its buttons.

use super::*;
use workforce_desk::board::TicketState;
use workforce_desk::plan::{Paused, PlanState};

use super::super::plan::UNMET_SUMMARY;
use super::super::ROSTER_READS;
use super::decides_at_once::said;
use super::goals::{boss_says, run};
use super::plans::{boss_held, hub_with, judged, person_says, proposal, proposed, ACTS};

const WATCHES: &str = "[oversight]\nenabled = true\nlevel = \"watch\"\n";

const CLOSING: &str = "Write the person a short closing summary";

/// A running plan of `n` tickets whose every ticket is settled: the last
/// dropped, the rest done.
async fn settled(d: &Desk, dir: &Path, n: usize) -> uuid::Uuid {
    let p = proposed(d, dir, n).await;
    let id = p.summary.plan.id;
    let p = d.approve_plan(id, 1, &By::you()).await.unwrap();
    for (i, t) in p.tickets.iter().enumerate() {
        let state = match i + 1 == n {
            true => TicketState::Dropped,
            false => TicketState::Done,
        };
        let mv = workforce_desk::Move {
            state,
            before: None,
            after: None,
        };
        d.move_ticket(t.ticket.ticket.id, mv, &By::you())
            .await
            .unwrap();
    }
    id
}

/// A running plan whose two tickets are done while its goal, judged, isn't
/// read met.
async fn settled_unmet(d: &Desk, dir: &Path) -> uuid::Uuid {
    let mut new = proposal(dir, 2);
    new.result = Some(serde_json::from_value(judged()).unwrap());
    let party = workforce_desk::crew::Party::manager("desk", "Desk");
    let id = d
        .propose_plan(new, &party, &By::you())
        .await
        .unwrap()
        .summary
        .plan
        .id;
    let p = d.approve_plan(id, 1, &By::you()).await.unwrap();
    for t in &p.tickets {
        let mv = workforce_desk::Move {
            state: TicketState::Done,
            before: None,
            after: None,
        };
        d.move_ticket(t.ticket.ticket.id, mv, &By::you())
            .await
            .unwrap();
    }
    id
}

/// The crew of `state`, its runner stopped: only the test's passes run.
fn stopped(state: Arc<GatewayState>, d: &Desk) -> Arc<CrewHub> {
    let stopped = CancellationToken::new();
    stopped.cancel();
    CrewHub::start(state, d.clone(), FAST, stopped)
}

/// How many of the boss's turns were asked for its closing summary.
async fn closings(llm: &wiremock::MockServer) -> usize {
    llm.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| String::from_utf8_lossy(&r.body).contains(CLOSING))
        .count()
}

async fn done(d: &Desk, id: uuid::Uuid) {
    eventually("the plan finished", async || {
        (d.plan(id).await.ok()?.summary.plan.state == PlanState::Done).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_settled_before_the_crew_ran_finishes_on_a_pass_and_its_summary_is_asked_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, state, d, llm) = hub_with(dir.path(), pool, ACTS).await;
        let id = settled(&d, dir.path(), 3).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        done(&d, id).await;
        for _ in 0..3 {
            crew.run_plans().await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(closings(&llm).await, 1, "asked once");
        let p = d.plan(id).await.unwrap().summary;
        assert_eq!((p.progress.done, p.progress.total), (2, 2));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_the_person_paused_isnt_finished_under_them_but_one_desk_paused_is() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, state, d, llm) = hub_with(dir.path(), pool, ACTS).await;
        let theirs = proposed(&d, dir.path(), 1).await.summary.plan.id;
        let p = d.approve_plan(theirs, 1, &By::you()).await.unwrap();
        d.pause_plan(theirs, Paused::Person, &By::you())
            .await
            .unwrap();
        let mv = workforce_desk::Move {
            state: TicketState::Done,
            before: None,
            after: None,
        };
        d.move_ticket(p.tickets[0].ticket.ticket.id, mv, &By::you())
            .await
            .unwrap();
        let desks = settled(&d, dir.path(), 2).await;
        d.pause_plan(
            desks,
            Paused::Budget,
            &By::desk("Its budget is nearly spent."),
        )
        .await
        .unwrap();

        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        done(&d, desks).await;
        for _ in 0..3 {
            crew.run_plans().await;
        }
        assert_eq!(
            d.plan(theirs).await.unwrap().summary.plan.state,
            PlanState::Paused
        );
        assert_eq!(closings(&llm).await, 1, "only Desk's pause is finished");

        // Resumed by the person, it finishes.
        d.resume_plan(theirs, &[Paused::Person], &By::you())
            .await
            .unwrap();
        done(&d, theirs).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watching_bosss_plan_is_finished_by_desk_in_its_own_words_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, llm) = hub_with(dir.path(), pool, WATCHES).await;
        let id = settled(&d, dir.path(), 2).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        done(&d, id).await;
        crew.run_plans().await;
        let words = "“Make the suite green” is done: 1 of 1 tickets done.";
        eventually("the person told", async || {
            (said(&overseer, &[words]) == 1).then_some(())
        })
        .await;
        crew.run_plans().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(said(&overseer, &[words]), 1, "once");
        assert_eq!(
            closings(&llm).await,
            0,
            "a boss that only watches takes no turn"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_ends_and_removes_a_plan_only_on_the_persons_own_words() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, _llm) = hub_with(dir.path(), pool, ACTS).await;
        let p = proposed(&d, dir.path(), 2).await;
        let id = p.summary.plan.id;
        d.approve_plan(id, 1, &By::you()).await.unwrap();
        let _crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        eventually("the plan tools", async || {
            overseer.tools.has("crew.plan_update").then_some(())
        })
        .await;
        let ask = |key: &str, said: Option<&str>| {
            let mut input = json!({ "plan_id": id.to_string(), "why": "They asked." });
            input[key] = json!({ "person_said": said });
            input
        };

        let r = run(&overseer, "crew.plan_update", ask("end", None)).await;
        assert!(!r.success);
        assert!(r.error.unwrap().contains("Quote the person's own words"));
        let r = run(
            &overseer,
            "crew.plan_update",
            ask("end", Some("end the plan")),
        )
        .await;
        assert!(!r.success, "words they never said");
        let mut both = ask("end", Some("x"));
        both["goal"] = json!("Something else");
        let r = run(&overseer, "crew.plan_update", both).await;
        assert!(r.error.unwrap().contains("a call of its own"));
        assert_eq!(
            d.plan(id).await.unwrap().summary.plan.state,
            PlanState::Running
        );

        person_says(&overseer, "Please end the suite plan, we're done with it");
        let r = run(
            &overseer,
            "crew.plan_update",
            ask("end", Some("Please end the suite plan, we're done with it")),
        )
        .await;
        assert!(r.success, "{r:?}");
        assert!(r.output["done"].as_str().unwrap().starts_with("Ended"));
        let ended = d.plan(id).await.unwrap();
        assert_eq!(ended.summary.plan.state, PlanState::Dropped);
        assert!(
            ended
                .tickets
                .iter()
                .all(|t| t.ticket.ticket.state != TicketState::Dropped),
            "its tickets stay as they are"
        );

        let board = run(&overseer, "crew.board", json!({})).await;
        assert!(board.success, "{board:?}");
        let finished = board.output["finished_plans"].as_array().unwrap();
        assert_eq!(finished.len(), 1, "{board:?}");
        assert_eq!(finished[0]["plan_id"], id.to_string());

        let r = run(
            &overseer,
            "crew.plan_update",
            ask("end", Some("Please end the suite plan, we're done with it")),
        )
        .await;
        assert!(r.error.unwrap().contains("remove takes it off the board"));
        person_says(&overseer, "Now remove the suite plan from the board");
        let r = run(
            &overseer,
            "crew.plan_update",
            ask("remove", Some("Now remove the suite plan from the board")),
        )
        .await;
        assert!(r.success, "{r:?}");
        assert!(d.plan(id).await.is_err(), "removed");
        let tickets: Vec<_> = p.tickets.iter().map(|t| t.ticket.ticket.id).collect();
        for t in tickets {
            assert!(d.ticket(t).await.is_ok(), "its tickets are kept");
        }
        assert!(d.plan_tickets(id).await.unwrap().is_empty(), "as no plan's");
    })
    .await;
}

/// The boss's request for `key` (end or remove) of plan `id` on `said`.
fn ending(id: uuid::Uuid, key: &str, said: &str) -> Value {
    let mut input = json!({ "plan_id": id.to_string(), "why": "They asked." });
    input[key] = json!({ "person_said": said });
    input
}

/// Lets the next DM message land a moment later than the last.
async fn then(boss: &AgentService, says: fn(&AgentService, &str), text: &str) {
    tokio::time::sleep(Duration::from_millis(20)).await;
    says(boss, text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_is_ended_only_on_words_naming_it_and_its_end_now_or_a_yes_to_the_bosss_question_naming_it(
) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, _llm) = hub_with(dir.path(), pool, ACTS).await;
        let party = workforce_desk::crew::Party::manager("desk", "Desk");
        let running = async |goal: &str| {
            let mut new = proposal(dir.path(), 1);
            new.draft.goal = goal.into();
            let id = d
                .propose_plan(new, &party, &By::you())
                .await
                .unwrap()
                .summary
                .plan
                .id;
            d.approve_plan(id, 1, &By::you()).await.unwrap();
            id
        };
        let mantis = running("Mantis bugs").await;
        let eden = running("Eden v1 for staff").await;
        let _crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        eventually("the plan tools", async || {
            overseer.tools.has("crew.plan_update").then_some(())
        })
        .await;
        let going = async |id| d.plan(id).await.unwrap().summary.plan.state == PlanState::Running;

        let refused = [
            "ok",
            "the tests are green on main",
            "don't stop the plan yet",
            "Please don't end the plan yet",
            "I don't want to stop the plan",
            "We shouldn't end the plan",
            "Should we end the plan?",
            "let's wrap up the plan later",
            "close the PR when CI is green",
            "finish the tests first",
            "end the Mantis plan",
            "close the Mantis bugs PR",
        ];
        for words in refused {
            then(&overseer, person_says, words).await;
        }
        for quote in refused {
            let quote = quote.trim_end_matches('?');
            let r = run(&overseer, "crew.plan_update", ending(eden, "end", quote)).await;
            assert!(!r.success, "{quote} asks for no end of the Eden plan");
        }
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(mantis, "end", "close the Mantis bugs PR"),
        )
        .await;
        assert!(!r.success, "the Mantis bugs PR isn't its plan");
        assert!(going(eden).await && going(mantis).await);

        // A yes in the DM ends nothing: Desk's own question does.
        then(
            &overseer,
            boss_says,
            "Every ticket is done. Shall I end the Mantis bugs plan?",
        )
        .await;
        then(&overseer, person_says, "yes").await;
        let r = run(&overseer, "crew.plan_update", ending(mantis, "end", "yes")).await;
        assert!(!r.success, "a yes in the DM");
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(
                mantis,
                "end",
                "The Mantis bugs plan looks good, close the PR",
            ),
        )
        .await;
        assert!(!r.success, "its close governs the PR");
        then(
            &overseer,
            person_says,
            "Please end the Mantis bugs plan now",
        )
        .await;
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(mantis, "end", "end the Mantis bugs plan"),
        )
        .await;
        assert!(r.success, "{r:?}");
        assert_eq!(
            d.plan(mantis).await.unwrap().summary.plan.state,
            PlanState::Dropped
        );
        assert!(going(eden).await);

        // Its boss's one open plan now: the word plan names it.
        then(&overseer, person_says, "end the Mantis bugs plan").await;
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(eden, "end", "end the Mantis bugs plan"),
        )
        .await;
        assert!(!r.success, "it names the Mantis bugs plan");
        then(&overseer, person_says, "end the plan for Eden now").await;
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(eden, "end", "end the plan for Eden now"),
        )
        .await;
        assert!(r.success, "{r:?}");
        assert_eq!(
            d.plan(eden).await.unwrap().summary.plan.state,
            PlanState::Dropped
        );
    })
    .await;
}

/// The person names a plan by a short name, "the Vellev plan" for "Finish
/// vellev: …", in any case, with another plan open: the boss pauses,
/// resumes and ends it on their words, the clause of a longer message
/// too, and the other plan is left as it is (DW-984).
#[tokio::test(flavor = "multi_thread")]
async fn the_boss_pauses_resumes_and_ends_a_plan_named_by_a_short_name() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, _llm) = hub_with(dir.path(), pool, ACTS).await;
        let party = workforce_desk::crew::Party::manager("desk", "Desk");
        let running = async |goal: &str| {
            let mut new = proposal(dir.path(), 1);
            new.draft.goal = goal.into();
            let id = d
                .propose_plan(new, &party, &By::you())
                .await
                .unwrap()
                .summary
                .plan
                .id;
            d.approve_plan(id, 1, &By::you()).await.unwrap();
            id
        };
        let vellev = running("Finish vellev: memory store on Postgres").await;
        let mantis = running("Mantis bugs").await;
        let _crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        eventually("the plan tools", async || {
            overseer.tools.has("crew.plan_update").then_some(())
        })
        .await;
        let plan = async |id| d.plan(id).await.unwrap().summary.plan;

        let r = run(
            &overseer,
            "crew.plan_update",
            ending(vellev, "pause", "Pause the Vellev plan"),
        )
        .await;
        assert!(!r.success, "words they never wrote: {r:?}");
        then(&overseer, person_says, "pause the VELLEV plan for now").await;
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(vellev, "pause", "pause the VELLEV plan"),
        )
        .await;
        assert!(r.success, "{r:?}");
        let p = plan(vellev).await;
        assert_eq!(p.paused, Some(Paused::Person), "as the person's own pause");
        assert_eq!(plan(mantis).await.state, PlanState::Running);

        then(&overseer, person_says, "Resume the vellev plan").await;
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(vellev, "resume", "Resume the vellev plan"),
        )
        .await;
        assert!(r.success, "{r:?}");
        assert_eq!(plan(vellev).await.state, PlanState::Running);
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(vellev, "resume", "Resume the vellev plan"),
        )
        .await;
        assert!(r.error.unwrap().contains("isn't paused"));

        let mut two = ending(vellev, "pause", "x");
        two["end"] = json!({ "person_said": "x" });
        let r = run(&overseer, "crew.plan_update", two).await;
        assert!(r
            .error
            .unwrap()
            .contains("one of end, remove, pause or resume"));

        then(
            &overseer,
            person_says,
            "OK the docs are merged. End the Vellev plan",
        )
        .await;
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(mantis, "end", "End the Vellev plan"),
        )
        .await;
        assert!(!r.success, "the Mantis plan isn't named: {r:?}");
        let r = run(
            &overseer,
            "crew.plan_update",
            ending(vellev, "end", "End the Vellev plan"),
        )
        .await;
        assert!(r.success, "the clause alone: {r:?}");
        assert_eq!(plan(vellev).await.state, PlanState::Dropped);
        assert_eq!(plan(mantis).await.state, PlanState::Running);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_whose_ticket_reopened_during_its_closing_turn_finishes_once_settled_again() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, state, d, _llm) = hub_with(dir.path(), pool, ACTS).await;
        let id = settled(&d, dir.path(), 2).await;
        let ticket = d.plan(id).await.unwrap().tickets[0].ticket.ticket.id;
        // Moved behind the crew's back, as a lagged event stream misses it.
        let set = async |state| {
            let mut t = d.store().ticket(ticket).await.unwrap().unwrap();
            t.state = state;
            d.store().put_ticket(&mut t).await.unwrap();
        };
        set(TicketState::Doing).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        // Its closing turn ran while it was settled, and ends now it isn't.
        assert!(crew.closing_started(id));
        let p = d.plan(id).await.unwrap().summary.plan;
        crew.close_plan(&p, Some("All done."), &By::desk("Every ticket is settled."))
            .await;
        assert_eq!(
            p.state,
            d.plan(id).await.unwrap().summary.plan.state,
            "refused"
        );
        assert!(!crew.closing_started_for(id), "its closing is over");

        set(TicketState::Done).await;
        crew.run_plans().await;
        done(&d, id).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_paused_at_a_budget_gets_no_bosss_turn_desk_finishes_it_or_it_waits_for_the_lift() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, llm) = hub_with(dir.path(), pool, ACTS).await;
        let no_goal = settled(&d, dir.path(), 2).await;
        let unmet = settled_unmet(&d, dir.path()).await;
        for id in [no_goal, unmet] {
            d.pause_plan(id, Paused::Budget, &By::desk("Its budget is spent."))
                .await
                .unwrap();
        }
        // No runner: nothing lifts the pauses under the test.
        let crew = stopped(state, &d);

        crew.plan_turn_now(no_goal, vec!["Every ticket is done or dropped.".into()])
            .await;
        assert_eq!(
            d.plan(no_goal).await.unwrap().summary.plan.state,
            PlanState::Done
        );
        let words = "“Make the suite green” is done: 1 of 1 tickets done.";
        assert_eq!(said(&overseer, &[words]), 1, "in Desk's words");

        crew.plan_turn_now(unmet, vec!["Every ticket is done or dropped.".into()])
            .await;
        let p = d.plan(unmet).await.unwrap().summary.plan;
        assert_eq!(p.state, PlanState::Paused, "waits for its pause to lift");
        assert!(!crew.closing_started_for(unmet));
        let unmet_turns = llm
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| String::from_utf8_lossy(&r.body).contains("Not read met:"))
            .count();
        assert_eq!(
            (closings(&llm).await, unmet_turns),
            (0, 0),
            "no boss turn past a budget"
        );
    })
    .await;
}

/// Desk lets go of a plan it paused at a budget before it closes it, so the
/// closing turn reads it running: its boss writes the closing summary. The
/// pass is held at the lift, and nothing of its closing has started there.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_desk_paused_is_let_go_before_its_closing_starts_and_its_boss_closes_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let raw = pool.clone();
        let (_overseer, state, d, llm) = hub_with(dir.path(), pool, ACTS).await;
        let id = settled(&d, dir.path(), 2).await;
        d.pause_plan(id, Paused::Budget, &By::desk("Its budget is nearly spent."))
            .await
            .unwrap();
        let crew = stopped(state, &d);

        let writes = d.store().hold_plan_writes().await.unwrap();
        let pass = tokio::spawn({
            let crew = Arc::clone(&crew);
            async move { crew.run_plans().await }
        });
        eventually("the pass waiting to write the plan", async || {
            raw.get()
                .await
                .unwrap()
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() \
                     AND wait_event = 'advisory' AND query LIKE '%desk_plan_writes%')",
                    &[],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
                .then_some(())
        })
        .await;
        let closing = crew.closing_started_for(id);
        drop(writes);
        pass.await.unwrap();
        assert!(!closing, "its closing started before its pause was let go");

        done(&d, id).await;
        assert_eq!(closings(&llm).await, 1, "its boss's closing summary");
    })
    .await;
}

/// A plan whose goal isn't read met, paused by Desk at a budget that has
/// since lifted, gets its boss's turn on a pass; Desk finishes the plan
/// once that turn ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_goal_not_read_met_whose_budget_pause_lifted_gets_its_bosss_turn_on_a_pass() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, state, d, llm) = hub_with(dir.path(), pool, ACTS).await;
        let id = settled_unmet(&d, dir.path()).await;
        d.pause_plan(id, Paused::Budget, &By::desk("Its budget is spent."))
            .await
            .unwrap();
        let crew = stopped(state, &d);

        crew.run_plans().await;
        eventually("its boss's turn", async || {
            llm.received_requests()
                .await
                .unwrap()
                .iter()
                .any(|r| String::from_utf8_lossy(&r.body).contains(UNMET_SUMMARY))
                .then_some(())
        })
        .await;
        done(&d, id).await;
    })
    .await;
}

/// A plan paused while its boss is held over its budget, its hold still
/// on, is finished on a pass by Desk, in Desk's words, with no boss's turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_whose_hold_still_holds_is_finished_on_a_pass_in_desks_words() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, llm) = hub_with(dir.path(), pool, ACTS).await;
        let id = settled(&d, dir.path(), 2).await;
        boss_held(&d);
        d.pause_plan(
            id,
            Paused::BossHeld,
            &By::desk("Its boss is held by Desk's breaker."),
        )
        .await
        .unwrap();
        let crew = stopped(state, &d);

        crew.run_plans().await;
        done(&d, id).await;
        let words = "“Make the suite green” is done: 1 of 1 tickets done.";
        eventually("the person told", async || {
            (said(&overseer, &[words]) == 1).then_some(())
        })
        .await;
        assert_eq!(closings(&llm).await, 0, "no boss's turn past its hold");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bosss_ending_question_is_desks_and_only_the_persons_answer_there_ends_or_removes_a_plan(
) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let raw = pool.clone();
        let (overseer, state, d, _llm) = hub_with(dir.path(), pool, ACTS).await;
        let id = proposed(&d, dir.path(), 1).await.summary.plan.id;
        d.approve_plan(id, 1, &By::you()).await.unwrap();
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        eventually("the plan tools", async || {
            overseer.tools.has("crew.ask_person").then_some(())
        })
        .await;
        let ask = |ending: &str| {
            json!({ "text": "Shall I close out the plan's old PR?", "plan_id": id.to_string(),
                "proposal": { "ending": ending } })
        };
        let asked = async |ending: &str| {
            let r = run(&overseer, "crew.ask_person", ask(ending)).await;
            assert!(r.success, "{r:?}");
            let key = workforce_desk::plan::ending_key(
                id,
                workforce_desk::plan::Ending::parse(ending).unwrap(),
            );
            d.store()
                .items_keyed_from(&key)
                .await
                .unwrap()
                .into_iter()
                .find(|i| i.state != workforce_desk::open_item::OpenState::Closed)
                .expect("Desk's question")
        };
        let state_of = async || d.plan(id).await.unwrap().summary.plan.state;

        let item = asked("end").await;
        assert_eq!(item.text, "End the plan “Make the suite green”? Its tickets stay as they are.");
        assert_eq!(item.options, ["End", "Keep"]);
        assert_eq!(crew.answer_item(item.id, "Keep").await.unwrap(), "Kept the plan as it is.");
        assert_eq!(state_of().await, PlanState::Running);

        // Kept, it isn't asked again for hours.
        let r = run(&overseer, "crew.ask_person", ask("end")).await;
        assert!(!r.success, "asked again straight after Keep");
        let why = r.error.unwrap();
        assert!(why.contains("answered Keep") && why.contains("no sooner than"), "{why}");
        raw.get()
            .await
            .unwrap()
            .execute(
                "UPDATE boss_open_items SET closed_at = now() - interval '7 hours' WHERE id = $1",
                &[&item.id],
            )
            .await
            .unwrap();

        let item = asked("end").await;
        crew.answer_item(item.id, "End").await.unwrap();
        assert_eq!(state_of().await, PlanState::Dropped);
        let r = run(&overseer, "crew.ask_person", ask("end")).await;
        assert!(!r.success, "ended already");

        let item = asked("remove").await;
        assert!(item.text.starts_with("Remove the plan “Make the suite green”"));
        assert_eq!(item.options, ["Remove", "Keep"]);
        crew.answer_item(item.id, "Remove").await.unwrap();
        assert!(d.plan(id).await.is_err(), "removed");

        // Ended some other way, its question closes.
        let other = proposed(&d, dir.path(), 1).await.summary.plan.id;
        d.approve_plan(other, 1, &By::you()).await.unwrap();
        let r = run(
            &overseer,
            "crew.ask_person",
            json!({ "text": "End it?", "plan_id": other.to_string(), "proposal": { "ending": "end" } }),
        )
        .await;
        assert!(r.success, "{r:?}");
        let key = workforce_desk::plan::ending_key(other, workforce_desk::plan::Ending::End);
        let open = async || d.store().items_keyed_from(&key).await.unwrap().len();
        assert_eq!(open().await, 1);
        d.end_plan(other, &By::you()).await.unwrap();
        assert_eq!(open().await, 0, "closed with its plan");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_end_answered_as_the_plan_finishes_stays_the_persons_answer_and_isnt_asked_again() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, _llm) = hub_with(dir.path(), pool, ACTS).await;
        let id = proposed(&d, dir.path(), 1).await.summary.plan.id;
        let p = d.approve_plan(id, 1, &By::you()).await.unwrap();
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        eventually("the plan tools", async || {
            overseer.tools.has("crew.ask_person").then_some(())
        })
        .await;
        let r = run(
            &overseer,
            "crew.ask_person",
            json!({ "text": "End it?", "plan_id": id.to_string(), "proposal": { "ending": "end" } }),
        )
        .await;
        assert!(r.success, "{r:?}");
        let key = workforce_desk::plan::ending_key(id, workforce_desk::plan::Ending::End);
        let item = d.store().items_keyed_from(&key).await.unwrap().remove(0);

        // End is clicked: its question closes, and the plan finishes before
        // the answer is acted on.
        let closed = d
            .store()
            .item_close(
                item.id,
                workforce_desk::open_item::ClosedBy::Person,
                &format!("{}End", workforce_desk::goal::YOU_ANSWERED),
            )
            .await
            .unwrap()
            .unwrap();
        let mv = workforce_desk::Move {
            state: TicketState::Done,
            before: None,
            after: None,
        };
        d.move_ticket(p.tickets[0].ticket.ticket.id, mv, &By::you())
            .await
            .unwrap();
        d.finish_plan(id, &By::you()).await.unwrap();
        done(&d, id).await;

        let said = crew.ending_answer(&closed, "End").await.unwrap();
        assert_eq!(
            said.unwrap(),
            "Its plan had already finished or ended, so there was nothing left to end."
        );
        assert!(d.store().items_keyed_from(&key).await.unwrap().is_empty(), "not asked again");
        let theirs = d
            .store()
            .items_closed_since(&item.boss, item.opened_at, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|i| i.id == item.id)
            .expect("its question");
        let why = "You answered: End. Its plan had already finished or ended";
        assert_eq!(theirs.closed_by, Some(workforce_desk::open_item::ClosedBy::Person));
        assert_eq!(theirs.closed_why.as_deref(), Some(why));
        let (_, last) = d
            .store()
            .item_last_by_person(&item.boss, &key)
            .await
            .unwrap()
            .expect("the person's answer");
        assert_eq!(last, why);
    })
    .await;
}

/// How many times one runner pass works out the roster.
async fn roster_reads(crew: &CrewHub) -> usize {
    // Each pass measured reads the plans' machine sessions, due or not.
    crew.machine_read.lock().clear();
    ROSTER_READS
        .scope(std::cell::Cell::new(0), async {
            crew.run_plans().await;
            ROSTER_READS.with(std::cell::Cell::get)
        })
        .await
}

/// A runner pass asks for the roster no more often for four paused plans of
/// a boss than for one.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_works_out_the_roster_no_more_often_for_more_paused_plans() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, state, d, _llm) = hub_with(dir.path(), pool, ACTS).await;
        let crew = stopped(state, &d);
        let paused = async || {
            let id = proposed(&d, dir.path(), 1).await.summary.plan.id;
            d.approve_plan(id, 1, &By::you()).await.unwrap();
            d.pause_plan(id, Paused::Person, &By::you()).await.unwrap();
        };
        paused().await;
        let one = roster_reads(&crew).await;
        for _ in 0..3 {
            paused().await;
        }
        assert!(one > 0, "counted");
        assert_eq!(roster_reads(&crew).await, one);
    })
    .await;
}

/// A group an agent's config comes to name is a boundary from the next
/// listing on: no config is kept from the last one.
#[tokio::test(flavor = "multi_thread")]
async fn a_boundary_added_to_a_config_holds_on_the_next_listing() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, _llm) = hub_with(dir.path(), pool, ACTS).await;
        let _crew = stopped(state, &d);
        let s = super::new_session(&d, dir.path(), "acme-web").await;
        let boss = workforce_desk::crew::Party::manager("desk", "Desk");
        d.take_on(
            s.id,
            &boss,
            workforce_desk::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        assert_eq!(d.charges().len(), 1);
        assert!(!d.bossed().contains("acme"));

        let beside = overseer.workspace.parent().unwrap().join("acme-boss");
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(
            beside.join(workforce_common::config_files::WORKSPACE_CONFIG),
            "[oversight]\ngroup = \"acme\"\n",
        )
        .unwrap();
        assert_eq!(d.charges().len(), 1);
        assert!(d.bossed().contains("acme"));
    })
    .await;
}
