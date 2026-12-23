use workforce_common::oversight::{Act, Level, WorkStyle};

use super::*;

const LEVELS: [Level; 4] = [Level::Watch, Level::Suggest, Level::Act, Level::Full];

fn act(on: bool) -> Act {
    Act {
        nudge: on,
        resume_restart: on,
        read_only_approvals: on,
        hand_out_work: on,
        interrupt: on,
        message_agents: on,
        message_terminal_sessions: on,
        answer_sessions: on,
        hand_off: on,
        set_mode: on,
    }
}

/// Every switch on but the one Desk shows as `label`.
fn without(label: &str) -> Act {
    let mut a = act(true);
    let switch = match label {
        switch::NUDGE => &mut a.nudge,
        switch::RESUME_RESTART => &mut a.resume_restart,
        switch::READ_ONLY_APPROVALS => &mut a.read_only_approvals,
        switch::HAND_OUT_WORK => &mut a.hand_out_work,
        switch::INTERRUPT => &mut a.interrupt,
        switch::MESSAGE_AGENTS => &mut a.message_agents,
        switch::MESSAGE_TERMINAL_SESSIONS => &mut a.message_terminal_sessions,
        switch::ANSWER_SESSIONS => &mut a.answer_sessions,
        switch::SET_MODE => &mut a.set_mode,
        _ => &mut a.hand_off,
    };
    *switch = false;
    a
}

/// Every acting call the table weighs, with the switch it needs at Act
/// (none: it runs at Act whatever the switches say).
fn every() -> Vec<(Acting, Option<&'static str>)> {
    use switch::*;
    let send = |to, answer, urgent| Acting::Send { to, answer, urgent };
    vec![
        (send(Recipient::Session, false, false), Some(NUDGE)),
        (send(Recipient::Session, true, false), Some(ANSWER_SESSIONS)),
        (
            send(Recipient::Terminal, false, false),
            Some(MESSAGE_TERMINAL_SESSIONS),
        ),
        (send(Recipient::Agent, false, false), Some(MESSAGE_AGENTS)),
        (send(Recipient::Session, false, true), Some(INTERRUPT)),
        (Acting::Start { from: false }, Some(HAND_OUT_WORK)),
        (Acting::Control(Control::Interrupt), Some(INTERRUPT)),
        (Acting::Control(Control::Restart), Some(RESUME_RESTART)),
        (
            Acting::Control(Control::SetMode { asks: true }),
            Some(SET_MODE),
        ),
        (
            Acting::Decide {
                allow: true,
                read_only: true,
                persons: None,
            },
            Some(READ_ONLY_APPROVALS),
        ),
        (Acting::Ticket(Ticket::HandOut), Some(HAND_OUT_WORK)),
        (Acting::MakeFolder, Some(HAND_OUT_WORK)),
        (Acting::MachineRun, Some(HAND_OUT_WORK)),
        (Acting::Control(Control::End { charge: true }), None),
        (Acting::Ticket(Ticket::Write), None),
    ]
}

#[test]
fn at_watch_every_acting_call_is_refused_plainly_and_never_a_card() {
    for on in [true, false] {
        for (acting, _) in every() {
            assert_eq!(
                allowed(Level::Watch, &act(on), WorkStyle::Direct, &acting),
                Allowed::Refuse(WATCH_ONLY.into()),
                "{acting:?}"
            );
        }
    }
    assert!(WATCH_ONLY.starts_with("At Watch I only look"));
}

#[test]
fn at_suggest_every_acting_call_is_a_card() {
    for on in [true, false] {
        for (acting, _) in every() {
            assert!(
                matches!(
                    allowed(Level::Suggest, &act(on), WorkStyle::Direct, &acting),
                    Allowed::Suggest(_)
                ),
                "{acting:?}"
            );
        }
    }
}

#[test]
fn handing_a_session_to_another_engine_is_never_suggested_with_its_switch_off() {
    for level in [Level::Suggest, Level::Act] {
        let at = |a: &Act| allowed(level, a, WorkStyle::Direct, &Acting::Start { from: true });
        assert_eq!(
            at(&Act {
                hand_off: false,
                ..act(true)
            }),
            Allowed::Refuse(HAND_OFF_OFF.into()),
            "{level:?}"
        );
        assert!(matches!(at(&act(true)), Allowed::Suggest(_)), "{level:?}");
    }
}

#[test]
fn at_act_each_switch_on_runs_its_call_and_off_makes_a_card_naming_it() {
    for (acting, needs) in every() {
        assert_eq!(
            allowed(Level::Act, &act(true), WorkStyle::Direct, &acting),
            Allowed::Run,
            "{acting:?} with every switch on"
        );
        let off = allowed(
            Level::Act,
            &needs.map_or(act(false), without),
            WorkStyle::Direct,
            &acting,
        );
        match needs {
            Some(label) => assert_eq!(
                off,
                Allowed::Suggest(switch::off(label).into()),
                "{acting:?} with “{label}” off"
            ),
            None => assert_eq!(off, Allowed::Run, "{acting:?} needs no switch"),
        }
    }
}

#[test]
fn at_act_one_switch_off_is_the_one_the_card_names() {
    let mut only_terminal_off = act(true);
    only_terminal_off.message_terminal_sessions = false;
    let to_terminal = Acting::Send {
        to: Recipient::Terminal,
        answer: false,
        urgent: false,
    };
    assert_eq!(
        allowed(
            Level::Act,
            &only_terminal_off,
            WorkStyle::Direct,
            &to_terminal
        ),
        Allowed::Suggest(switch::off(switch::MESSAGE_TERMINAL_SESSIONS).into())
    );
    let mut nudge_off = act(true);
    nudge_off.nudge = false;
    assert_eq!(
        allowed(Level::Act, &nudge_off, WorkStyle::Direct, &to_terminal),
        Allowed::Suggest(switch::off(switch::NUDGE).into()),
        "a terminal's session is nudged first"
    );
    let mut interrupt_off = act(true);
    interrupt_off.interrupt = false;
    let urgent = Acting::Send {
        to: Recipient::Session,
        answer: false,
        urgent: true,
    };
    assert_eq!(
        allowed(Level::Act, &interrupt_off, WorkStyle::Direct, &urgent),
        Allowed::Suggest(switch::off(switch::INTERRUPT).into())
    );
}

#[test]
fn at_act_what_stays_the_persons_is_a_card_or_refused_whatever_the_switches() {
    for on in [true, false] {
        let a = act(on);
        let at = |acting: &Acting| allowed(Level::Act, &a, WorkStyle::Direct, acting);
        assert!(matches!(
            at(&Acting::Control(Control::End { charge: false })),
            Allowed::Suggest(_)
        ));
        assert!(matches!(
            at(&Acting::Ticket(Ticket::Delete)),
            Allowed::Suggest(_)
        ));
        assert!(matches!(
            at(&Acting::Control(Control::SetMode { asks: false })),
            Allowed::Refuse(_)
        ));
        for allow in [true, false] {
            assert_eq!(
                at(&Acting::Decide {
                    allow,
                    read_only: false,
                    persons: None
                }),
                Allowed::Refuse(REQUEST_PERSONS.into()),
                "a request that does more than read is the person's at Act"
            );
        }
        assert_eq!(
            at(&Acting::Start { from: true }),
            match on {
                true => Allowed::Suggest(HAND_OFF.into()),
                false => Allowed::Refuse(HAND_OFF_OFF.into()),
            }
        );
    }
}

#[test]
fn at_act_fully_everything_runs_but_what_desks_rules_keep_the_persons() {
    for on in [true, false] {
        for (acting, _) in every() {
            assert_eq!(
                allowed(Level::Full, &act(on), WorkStyle::Direct, &acting),
                Allowed::Run,
                "{acting:?}"
            );
        }
        let full = |acting: &Acting| allowed(Level::Full, &act(on), WorkStyle::Direct, acting);
        assert_eq!(full(&Acting::Start { from: true }), Allowed::Run);
        assert_eq!(full(&Acting::Ticket(Ticket::Delete)), Allowed::Run);
        assert_eq!(
            full(&Acting::Control(Control::SetMode { asks: false })),
            Allowed::Run
        );
        let merge = Acting::Decide {
            allow: true,
            read_only: false,
            persons: Some("its checks are still running at the head".into()),
        };
        assert_eq!(
            full(&merge),
            Allowed::Refuse(
                "Not done: its checks are still running at the head. That stays the person's at every level, and it waits for them.".into()
            )
        );
        let deny = Acting::Decide {
            allow: false,
            read_only: false,
            persons: Some("anything".into()),
        };
        assert_eq!(full(&deny), Allowed::Run, "denying is never shipping");
    }
}

#[test]
fn only_in_sessions_refuses_a_machine_command_at_every_level_and_nothing_else() {
    for level in LEVELS {
        assert_eq!(
            allowed(
                level,
                &act(true),
                WorkStyle::SessionsOnly,
                &Acting::MachineRun
            ),
            Allowed::Refuse(SESSIONS_ONLY.into()),
            "{level:?}"
        );
        for style in [WorkStyle::PreferSessions, WorkStyle::Direct] {
            assert_ne!(
                allowed(level, &act(true), style, &Acting::MachineRun),
                Allowed::Refuse(SESSIONS_ONLY.into())
            );
        }
        for start in [Acting::Start { from: false }, Acting::Ticket(Ticket::Write)] {
            assert_eq!(
                allowed(level, &act(true), WorkStyle::SessionsOnly, &start),
                allowed(level, &act(true), WorkStyle::Direct, &start),
                "{level:?}: the style holds only commands"
            );
        }
    }
}

#[test]
fn a_preference_or_directive_change_is_a_card_at_every_level() {
    for level in LEVELS {
        for on in [true, false] {
            assert_eq!(
                allowed(level, &act(on), WorkStyle::Direct, &Acting::Preference),
                Allowed::Suggest(PREFERENCE.into()),
                "{level:?}"
            );
        }
    }
}

#[test]
fn the_persons_update_settings_change_on_their_word_at_every_level_and_are_a_card_otherwise() {
    for level in LEVELS {
        for on in [true, false] {
            let at = |theirs| {
                allowed(
                    level,
                    &act(on),
                    WorkStyle::Direct,
                    &Acting::Updates { theirs },
                )
            };
            assert_eq!(at(true), Allowed::Run, "{level:?}");
            assert_eq!(at(false), Allowed::Suggest(PREFERENCE.into()), "{level:?}");
        }
    }
}

#[test]
fn a_close_the_person_asked_for_in_their_own_words_runs_at_every_level() {
    for level in LEVELS {
        for on in [true, false] {
            for style in [WorkStyle::Direct, WorkStyle::SessionsOnly] {
                let run = allowed(level, &act(on), style, &Acting::PersonsClose);
                assert_eq!(run, Allowed::Run, "{level:?}");
            }
        }
    }
}

#[test]
fn a_desk_plan_is_its_own_rules_to_weigh_at_every_level_but_watch() {
    for on in [true, false] {
        for style in [WorkStyle::Direct, WorkStyle::SessionsOnly] {
            for level in LEVELS {
                let weighed = allowed(level, &act(on), style, &Acting::Plan);
                match level {
                    Level::Watch => assert_eq!(weighed, Allowed::Refuse(WATCH_ONLY.into())),
                    _ => assert_eq!(weighed, Allowed::Run, "{level:?}"),
                }
            }
        }
    }
}
