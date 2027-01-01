use std::borrow::Cow;

use super::*;

fn suggest(why: &'static str) -> Allowed {
    Allowed::Suggest(Cow::Borrowed(why))
}

#[test]
fn the_stricter_of_the_level_table_and_desks_rules_always_wins() {
    let table = [
        Allowed::Run,
        suggest("the table's"),
        Allowed::Refuse("the table's".into()),
    ];
    let rules = [
        None,
        Some(Gate::Run),
        Some(Gate::Suggest("Desk's".into())),
        Some(Gate::Refuse),
        Some(Gate::No("Desk's".into())),
    ];
    let rank = |a: &Allowed| match a {
        Allowed::Run => 0,
        Allowed::Suggest(_) => 1,
        Allowed::Refuse(_) => 2,
    };
    let rank_rules = |g: &Option<Gate>| match g {
        None | Some(Gate::Run) => 0,
        Some(Gate::Suggest(_)) => 1,
        Some(Gate::Refuse | Gate::No(_)) => 2,
    };
    for a in &table {
        for g in &rules {
            let v = verdict(a.clone(), g.as_ref());
            assert_eq!(
                rank(&v),
                rank(a).max(rank_rules(g)),
                "{a:?} with {g:?} came to {v:?}"
            );
        }
    }
    assert_eq!(
        verdict(Allowed::Run, Some(&Gate::Refuse)),
        Allowed::Refuse(DESK_REFUSES.into())
    );
    assert_eq!(
        verdict(Allowed::Run, Some(&Gate::Suggest("Desk's".into()))),
        suggest("Desk's")
    );
}

#[test]
fn a_queued_message_says_what_it_waits_on_and_never_to_send_it_again() {
    use workforce_desk::crew::Party;
    use workforce_desk::line::LineKind;
    let mut m = LineMessage::new(
        Party::manager("desk", "Desk"),
        Party::agent("acme-web", "acme-web"),
        LineKind::Tell,
        "Run the tests.".into(),
        1,
    );
    for (wait, says) in [
        (Wait::Typing, "the person typing"),
        (Wait::Awaited, "takes this as the answer"),
        (Wait::NextCall, "next tool call"),
    ] {
        let said = delivered("acme-web", &m, Some(wait), false).unwrap();
        assert!(said.starts_with("Queued: acme-web"), "{said}");
        assert!(said.contains(says), "{wait:?}: {said}");
        assert!(said.contains("don't send it again"), "{said}");
    }
    m.delivery = Delivery::Unreceived;
    assert!(delivered("acme-web", &m, None, false)
        .unwrap_err()
        .starts_with("Not sent: acme-web"));
}

#[test]
fn a_message_goes_in_behind_its_sessions_turn_only_once_that_turn_ends() {
    let queued = |waits, in_turn, steered| behind(Delivery::Queued, waits, in_turn, steered);
    assert!(
        queued(Some(Wait::Working), true, false),
        "mid-turn, urgent or not, but not steered in: it waits for the turn's end"
    );
    assert!(
        !queued(Some(Wait::Working), true, true),
        "steered: in this turn, with its next step"
    );
    assert!(
        queued(Some(Wait::Typing), true, false),
        "held for the person's typing while a turn runs: after that turn"
    );
    assert!(
        !queued(Some(Wait::Typing), false, false),
        "held for their typing while it is idle: it starts its own turn"
    );
    assert!(
        !queued(None, false, false),
        "free to go in now: it starts the turn whose end is its own"
    );
    assert!(
        queued(Some(Wait::Dialog), true, false),
        "a dialog's turn ends first"
    );
    assert!(
        queued(Some(Wait::Behind), false, false),
        "behind an earlier message, which starts a turn of its own"
    );
    assert!(
        !queued(Some(Wait::NextCall), true, false),
        "read with its next call's result"
    );
    assert!(
        !queued(Some(Wait::Awaited), true, false),
        "the answer a call of its turn waits on"
    );
    assert!(
        !behind(Delivery::Delivered, Some(Wait::Working), true, false),
        "it has it"
    );
    assert!(!behind(Delivery::Held, None, true, false));
}

/// DW-1308: a call that started a session sets that session to work for
/// the requests it serves though what followed failed; one that failed
/// without starting one sets none going, and a message sent sets its
/// session going, read by its line message.
#[test]
fn a_session_started_is_set_to_work_though_what_followed_failed() {
    let (s, started, line) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let nudge = Action::Nudge {
        to: Target::Session(s),
        message: "Rerun the tests.".into(),
        reply_to: None,
    };
    let done = |line| Performed {
        said: "told it".into(),
        line,
        steered: false,
        started: None,
    };
    assert_eq!(
        set_to_work("crew.assign_ticket", &nudge, Some(started), None),
        Going::of(&started.to_string(), None),
        "started, then failed"
    );
    assert_eq!(
        set_to_work("crew.nudge", &nudge, None, None),
        None,
        "failed"
    );
    assert_eq!(
        set_to_work("crew.nudge", &nudge, None, Some(&done(Some(line)))),
        Going::of(&s.to_string(), None).map(|g| g.line(Some(line)))
    );
    assert_eq!(
        set_to_work("crew.approve", &nudge, None, Some(&done(None))),
        None,
        "it sets nothing going"
    );
}
