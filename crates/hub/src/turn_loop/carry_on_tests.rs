use super::*;
use std::sync::Arc;
use workforce_agent::runner::ToolInvocation;
use workforce_common::session::{InMemorySessionStore, SessionStore, BOSS_KEY};

fn session() -> Session {
    let mut session = Session::new("desk", "u1", "agent");
    session.add_user_message("build the audit skill", None);
    session
}

fn config() -> FollowThroughConfig {
    FollowThroughConfig::default()
}

fn read(path: &str) -> ToolInvocation {
    ToolInvocation {
        tool_name: "file_read".into(),
        input: serde_json::json!({ "path": path }),
        output: serde_json::json!("contents"),
        success: true,
        policy_decision: "allow".into(),
        duration_ms: 0,
        denial_reason: None,
        error: None,
    }
}

/// A pass that spent its rounds, its working note `response`, having read
/// `paths`.
fn capped(response: &str, paths: &[&str]) -> RunResult {
    RunResult {
        budget_capped: true,
        hit_round_cap: true,
        tool_invocations: paths.iter().map(|path| read(path)).collect(),
        ..crate::serve::reply_only(response.to_string())
    }
}

fn note(handover: &str) -> String {
    workforce_agent::carry_on::working_note(&pass(0), handover)
}

fn pass(taken: u32) -> Pass {
    Pass {
        taken,
        most: 6,
        last: None,
    }
}

fn carry(passes: u32) -> AtCap {
    AtCap::CarryOn(pass(passes))
}

fn request_of(session: &Session, user: &str, message: &str) -> Option<Carrying> {
    request(session, None, user, message, Utc::now())
}

#[test]
fn a_persons_message_starts_a_request_and_nothing_else_does() {
    let now = Utc::now();
    let session = session();
    assert_eq!(
        request(&session, None, "u1", "build it", now),
        Some(Carrying::asked(now))
    );

    // A talk's turn never carries on after it.
    let talk = Session::new(&workforce_agent::talk::new_channel("u1"), "u1", "allan");
    assert_eq!(request_of(&talk, "u1", "build it"), None);

    for automated in ["heartbeat", "scheduler", "monitor", "agent:other", "system"] {
        assert_eq!(
            request_of(&session, automated, "build it"),
            None,
            "{automated}"
        );
    }
    let mut boss = session.clone();
    boss.metadata = serde_json::json!({ (BOSS_KEY): {} });
    assert_eq!(request_of(&boss, "u1", "build it"), None);
}

#[test]
fn a_pass_or_a_resume_continues_the_request_in_progress_and_only_that() {
    let mut session = session();
    assert_eq!(request_of(&session, "u1", CARRY_ON_PROMPT), None);
    assert_eq!(request_of(&session, "u1", RESUME_PROMPT), None);

    let mut held = Carrying::asked(Utc::now() - chrono::Duration::minutes(5));
    held.passes = 2;
    held.due = true;
    held.kept(&mut session);
    assert_eq!(
        request_of(&session, "u1", CARRY_ON_PROMPT),
        Some(held.clone())
    );
    assert_eq!(request_of(&session, "u1", RESUME_PROMPT), Some(held));
    assert!(is_pass(CARRY_ON_PROMPT));
    assert!(!crate::desk_floor::asked_by_person(
        None,
        "u1",
        CARRY_ON_PROMPT
    ));
}

#[test]
fn only_a_persons_request_carries_on_and_heartbeats_and_conversations_keep_theirs() {
    let now = Utc::now();
    let fresh = Carrying::asked(now);
    assert_eq!(at_cap(&config(), Some(&fresh), "u1", now), carry(0));
    assert_eq!(at_cap(&config(), None, "heartbeat", now), AtCap::Summarise);
    assert_eq!(at_cap(&config(), None, "scheduler", now), AtCap::Summarise);
    assert_eq!(at_cap(&config(), None, "u1", now), AtCap::Answer);
    let unchecked = FollowThroughConfig {
        enabled: false,
        ..config()
    };
    assert_eq!(
        at_cap(&unchecked, Some(&fresh), "u1", now),
        carry(0),
        "the check's switch leaves carrying on alone"
    );
    let never = FollowThroughConfig {
        carry_ons: 0,
        ..config()
    };
    let AtCap::Report(blocked) = at_cap(&never, Some(&fresh), "u1", now) else {
        panic!("carry_ons = 0 keeps a request to its rounds, and it never says 'continue'");
    };
    assert!(blocked.what.contains("set not to carry on"));
}

#[test]
fn a_request_is_bounded_by_its_passes_and_its_minutes() {
    let now = Utc::now();
    let mut request = Carrying::asked(now - chrono::Duration::minutes(59));
    request.passes = 5;
    assert_eq!(request.at_cap(&config(), now), carry(5));
    assert_eq!(request.overdue(&config(), now), None);

    request.passes = 6;
    let AtCap::Report(blocked) = request.at_cap(&config(), now) else {
        panic!("six passes are the most");
    };
    assert_eq!(
        blocked.lead(),
        "Blocked: I've carried this on by myself 6 times, the most one request may — I need a \
         go-ahead to keep going from you."
    );

    request.passes = 1;
    request.since = now - chrono::Duration::minutes(60);
    let AtCap::Report(blocked) = request.at_cap(&config(), now) else {
        panic!("an hour is the longest");
    };
    assert!(blocked.what.contains("60 minutes"));
    assert_eq!(request.overdue(&config(), now), Some(blocked));
}

#[test]
fn a_pass_that_spent_its_rounds_hands_over_and_offers_no_continue() {
    let mut session = session();
    let request = Carrying::asked(Utc::now());
    let mut result = capped(&note("built a"), &["a"]);
    let settled = settle(
        &mut session,
        Some(request.clone()),
        &carry(0),
        "build it",
        false,
        "token-1",
        &mut result,
    );

    assert_eq!(settled, Settled::CarriesOn);
    assert!(!result.budget_capped && !result.hit_round_cap);
    assert_eq!(result.response, note("built a"));
    let held = Carrying::of(&session).unwrap();
    assert_eq!((held.passes, held.due), (1, true));
    assert_eq!(held.record.as_deref(), Some("token-1"));
    assert_eq!(held.taker, None, "the next pass is anyone's to take");
    assert_eq!(
        held.since, request.since,
        "the deadline stays the request's"
    );
    assert!(pass_due(&session));
}

#[test]
fn each_pass_is_held_to_what_the_one_before_did_and_ends_when_found_stuck() {
    let mut session = session();
    let mut first = capped(&note("read a"), &["a"]);
    settle(
        &mut session,
        Some(Carrying::asked(Utc::now())),
        &carry(0),
        "build it",
        false,
        "t1",
        &mut first,
    );
    let held = Carrying::of(&session).unwrap();
    let last = workforce_agent::follow_through::did(&first.tool_invocations);
    assert!(last.is_some());
    assert_eq!(held.did, last);
    assert_eq!(
        held.at_cap(&config(), Utc::now()),
        AtCap::CarryOn(Pass { last, ..pass(1) }),
        "the next pass's runner compares its calls with these"
    );

    let mut stuck = capped(
        &workforce_agent::carry_on::stuck().led("read a again"),
        &["a"],
    );
    let held = Carrying::of(&session);
    let settled = settle(
        &mut session,
        held,
        &carry(1),
        CARRY_ON_PROMPT,
        false,
        "t2",
        &mut stuck,
    );
    assert_eq!(settled, Settled::Over);
    assert_eq!(Carrying::of(&session), None);
    assert!(blocked_line(&stuck.response).is_some());
}

#[test]
fn a_finished_blocked_or_overtaken_request_ends() {
    let finished = |at_cap: &AtCap, capped_run: bool, heard: bool| {
        let mut session = session();
        let request = Carrying::asked(Utc::now());
        request.kept(&mut session);
        let mut result = match capped_run {
            true => capped(&note("handover"), &["a"]),
            false => crate::serve::reply_only("answer".to_string()),
        };
        let settled = settle(
            &mut session,
            Some(request),
            at_cap,
            "x",
            heard,
            "t",
            &mut result,
        );
        (settled, Carrying::of(&session), result.response)
    };
    assert_eq!(
        finished(&carry(0), false, false),
        (Settled::Over, None, "answer".into())
    );
    assert_eq!(
        finished(&carry(0), true, true),
        (Settled::Over, None, note("handover")),
        "the person spoke meanwhile: their message is the next turn"
    );
    let report = AtCap::Report(Blocked::new("x", "y"));
    assert_eq!(finished(&report, true, false).0, Settled::Over);

    let mut untouched = session();
    let mut result = capped("answer", &["a"]);
    assert_eq!(
        settle(
            &mut untouched,
            None,
            &AtCap::Summarise,
            "x",
            false,
            "t",
            &mut result
        ),
        Settled::Over
    );
    assert!(result.budget_capped);
}

#[test]
fn a_resumed_request_tells_the_person_it_carried_on_once() {
    let mut session = session();
    let request = Carrying::asked(Utc::now());
    let mut result = crate::serve::reply_only("done".to_string());
    for _ in 0..2 {
        settle(
            &mut session,
            Some(request.clone()),
            &carry(0),
            RESUME_PROMPT,
            false,
            "t",
            &mut result,
        );
    }
    assert_eq!(result.response, format!("done\n\n{RESUMED_NOTE}"));

    let blocked = Blocked::new("no GitHub token", "a token").lead();
    let mut stopped = crate::serve::reply_only(blocked.clone());
    settle(
        &mut session,
        Some(request.clone()),
        &carry(0),
        RESUME_PROMPT,
        false,
        "t",
        &mut stopped,
    );
    assert_eq!(blocked_line(&stopped.response), Some(blocked.as_str()));

    let mut other = crate::serve::reply_only("done".to_string());
    settle(
        &mut session,
        None,
        &AtCap::Answer,
        RESUME_PROMPT,
        false,
        "t",
        &mut other,
    );
    assert_eq!(other.response, "done", "only a person's request is told");
}

#[test]
fn a_request_is_kept_in_the_session_so_another_replica_takes_its_pass_once() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
    let mut session = session();
    let since = Utc::now() - chrono::Duration::minutes(10);
    let request = Carrying::asked(since);
    begun(&mut session, Some(&request));
    let mut result = capped(&note("handover"), &["a"]);
    settle(
        &mut session,
        Some(request),
        &carry(0),
        "build it",
        false,
        "t",
        &mut result,
    );
    store.save(&session).unwrap();

    let elsewhere = store.get(&session.id).unwrap().unwrap();
    assert!(pass_due(&elsewhere));
    let held = request_of(&elsewhere, "u1", RESUME_PROMPT).unwrap();
    assert_eq!((held.passes, held.since), (1, since));
    assert_eq!(
        held.at_cap(&config(), Utc::now()),
        AtCap::CarryOn(Pass {
            last: held.did.clone(),
            ..pass(1)
        })
    );
    assert_eq!(
        held.at_cap(&config(), since + chrono::Duration::minutes(60)),
        AtCap::Report(Blocked::new(
            "I've worked on this for 60 minutes, the longest one request runs by itself",
            GO_AHEAD
        )),
        "the deadline is the request's, wherever it is read"
    );
    assert!(store.take_pass(&session.id, held.passes).unwrap());
    assert!(
        !store.take_pass(&session.id, held.passes).unwrap(),
        "a pass is taken once"
    );
}

#[test]
fn only_a_pass_the_turn_may_run_is_run() {
    let err: eyre::Report = PassTaken.into();
    assert!(taken_elsewhere(&err));
    assert!(taken_elsewhere(&err.wrap_err("resuming")));
    assert!(!taken_elsewhere(&eyre::eyre!("other")));
}
