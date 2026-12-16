use chrono::TimeZone;
use workforce_common::oversight::RoundupEvery;
use workforce_desk::decision::{How, Need};
use workforce_desk::update_cadence::Important;

use super::*;
use crate::boss::store::NoticeState;

fn at(h: u32, m: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 4, h, m, 0).unwrap()
}

fn hourly() -> Cadence {
    Cadence {
        roundup: RoundupEvery::Minutes(60),
        quiet_hours: None,
        ..Cadence::default()
    }
}

fn never(quiet_hours: Option<((u32, u32), (u32, u32))>) -> Cadence {
    Cadence {
        roundup: RoundupEvery::Never,
        quiet_hours,
        ..hourly()
    }
}

fn held(kind: HeldKind, keeping: Keeping, about: Option<&str>, text: &str) -> Held {
    Held {
        id: Uuid::new_v4(),
        conversation: Uuid::nil(),
        kind,
        keeping,
        about: about.map(str::to_string),
        text: text.into(),
        card: None,
        at: at(12, 10),
        roundup: None,
        settled_at: None,
    }
}

fn notice(seq: i64, kind: NoticeKind, session: &str, text: &str) -> Notice {
    Notice {
        seq,
        notice: NewNotice {
            conversation: Uuid::nil(),
            kind,
            source: "desk".into(),
            about: Some(format!("session:{session}")),
            dedupe: format!("n{seq}"),
            text: text.into(),
            at: at(12, 20),
        },
        recorded_at: at(12, 20),
        state: NoticeState::Done,
        given_turn: None,
        given_at: None,
        gives: 1,
        done_at: None,
        note: None,
        waited_at: None,
        wait_claimed_at: None,
    }
}

fn link(session: &str) -> Option<SessionLink> {
    (session == "s1").then(|| SessionLink {
        session_id: "s1".into(),
        name: "Ticket 3".into(),
        closed: false,
    })
}

fn due_at(slot: DateTime<Utc>, since: DateTime<Utc>) -> Due {
    Due {
        slot: slot.to_rfc3339(),
        at: slot,
        since,
    }
}

#[test]
fn a_roundup_is_due_once_its_time_has_come_and_missed_ones_fold_into_the_latest() {
    let c = hourly();
    let tz = chrono_tz::UTC;
    assert_eq!(
        due(&c, Some(at(12, 0)), at(12, 30), &tz),
        None,
        "the next is to come"
    );
    assert_eq!(
        due(&c, Some(at(12, 0)), at(13, 5), &tz),
        Some(due_at(at(13, 0), at(12, 0)))
    );
    assert_eq!(
        due(&c, Some(at(9, 0)), at(13, 5), &tz),
        Some(due_at(at(13, 0), at(9, 0))),
        "a hub away four hours sends one roundup, not four"
    );
    assert_eq!(
        due(&c, None, at(13, 5), &tz),
        Some(due_at(at(13, 0), at(12, 0))),
        "with none before, it tells since the time before its own"
    );
    assert_eq!(
        due(&c, None, at(13, 0), &tz),
        Some(due_at(at(13, 0), at(12, 0))),
        "its time itself has come"
    );
}

#[test]
fn with_no_roundup_to_come_what_was_held_is_told_at_once_and_once() {
    let tz = chrono_tz::UTC;
    let c = never(None);
    let routine = held(HeldKind::Routine, Keeping::Keep, None, "Nudged it.");
    let finished = held(HeldKind::Finished, Keeping::Hold, None, "Merged.");
    assert_eq!(due(&c, None, at(13, 5), &tz), None);
    assert_eq!(
        flush(&c, std::slice::from_ref(&routine), None, at(13, 5), &tz),
        None,
        "what is kept for asking waits for their asking"
    );
    let all = [routine, finished.clone()];
    assert_eq!(
        flush(&c, &all, Some(at(9, 0)), at(13, 5), &tz),
        Some(Due {
            slot: format!("flush:{}", finished.id),
            at: at(13, 5),
            since: at(9, 0),
        })
    );
    assert_eq!(
        flush(&never(Some(((22, 0), (7, 0)))), &all, None, at(13, 5), &tz),
        None,
        "the end of the quiet hours tells it"
    );
    assert_eq!(flush(&hourly(), &all, None, at(13, 5), &tz), None);
}

#[test]
fn a_roundup_says_each_line_where_it_matters_most_and_drops_nothing() {
    let finished = held(
        HeldKind::Finished,
        Keeping::Hold,
        Some("session:s1"),
        "Merged #620.",
    );
    let red = held(
        HeldKind::Problem,
        Keeping::Hold,
        Some("session:s2"),
        "CI is red on lint.",
    );
    let index = held(
        HeldKind::Progress,
        Keeping::Hold,
        None,
        "The index is rebuilding.",
    );
    let nudged = held(
        HeldKind::Routine,
        Keeping::Keep,
        Some("session:s1"),
        "Nudged it.",
    );
    let held = [finished.clone(), red.clone(), index.clone(), nudged.clone()];
    let activity = [
        notice(10, NoticeKind::TurnEnd, "s1", "done"),
        notice(11, NoticeKind::Failed, "s2", "lint failed"),
        notice(
            12,
            NoticeKind::TurnEnd,
            "s3",
            "Rebuilt the shard map\nand more",
        ),
    ];
    let written = Written {
        slot: "s".into(),
        headline: "  The retry budget is merged.  ".into(),
        lines: vec![Line {
            session: None,
            text: "Merged the retry budget.".into(),
            covers: vec![held_handle(&finished), "a10".into()],
        }],
    };
    let a = assemble(
        at(12, 0),
        &held,
        &activity,
        &Aside::default(),
        Some(&written),
        &link,
    );
    assert_eq!(a.headline, "The retry budget is merged.");
    let said: Vec<(SectionKey, Vec<(&str, Option<&str>)>)> = a
        .roundup
        .sections
        .iter()
        .map(|s| {
            (
                s.key,
                s.lines
                    .iter()
                    .map(|l| {
                        (
                            l.headline.as_str(),
                            l.session.as_ref().map(|s| s.session_id.as_str()),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            (
                SectionKey::Finished,
                vec![("Merged the retry budget.", Some("s1"))]
            ),
            (SectionKey::WorthKnowing, vec![("CI is red on lint.", None)]),
            (
                SectionKey::StillGoing,
                vec![
                    ("The index is rebuilding.", None),
                    ("A session finished a turn: Rebuilt the shard map", None),
                ]
            ),
        ],
        "the boss's line under what it covers, a held row it left out in its own words, \
         and a line for the session nobody spoke of"
    );
    assert_eq!(a.roundup.routine, 1);
    assert_eq!(a.roundup.runs[0].headline, "Nudged it.");
    assert_eq!(
        a.folded,
        [finished.id, red.id, index.id, nudged.id],
        "every row it was given is folded, the kept ones too"
    );

    let plain = assemble(at(12, 0), &held, &activity, &Aside::default(), None, &link);
    assert_eq!(plain.headline, plain.roundup.plain_headline());
    assert_eq!(
        plain.roundup.sections[0].lines[0].headline, "Merged #620.",
        "with no words of the boss's, each held row is said as it was told"
    );
}

#[test]
fn a_session_that_only_failed_is_worth_knowing() {
    let activity = [notice(4, NoticeKind::Failed, "s1", "The build broke.")];
    let a = assemble(at(12, 0), &[], &activity, &Aside::default(), None, &link);
    assert_eq!(a.roundup.sections[0].key, SectionKey::WorthKnowing);
    assert_eq!(
        a.roundup.sections[0].lines[0].headline,
        "Ticket 3 failed: The build broke."
    );
    assert!(a.folded.is_empty());
}

#[test]
fn the_boss_is_given_each_item_by_its_handle_and_how_to_write_it() {
    let finished = held(
        HeldKind::Finished,
        Keeping::Hold,
        Some("session:s1"),
        "Merged #620.",
    );
    let nudged = held(HeldKind::Routine, Keeping::Keep, None, "Nudged it.");
    let text = brief(
        &due_at(at(13, 0), at(12, 0)),
        &[finished.clone(), nudged],
        &[notice(7, NoticeKind::TurnEnd, "s1", "done")],
        &Aside::default(),
        chrono_tz::UTC,
        &link,
    );
    assert!(
        text.starts_with("[Roundup due · 13:00 · since 12:00]"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "\"Ticket 3\" (session s1): {} told, finished: \"Merged #620.\"; a7 turn_end 12:20",
            held_handle(&finished)
        )),
        "{text}"
    );
    assert!(text.contains("Kept for asking: 1 (routine)"), "{text}");
    assert!(
        text.contains(&format!("roundup: \"{}\"", at(13, 0).to_rfc3339())),
        "{text}"
    );
}

#[test]
fn a_roundup_is_one_row_whoever_posts_it() {
    let c = Uuid::new_v4();
    assert_eq!(row_id(c, "a"), row_id(c, "a"));
    assert_ne!(row_id(c, "a"), row_id(c, "b"));
    assert_ne!(row_id(c, "a"), row_id(Uuid::new_v4(), "a"));
}

#[test]
fn what_was_decided_without_the_person_is_listed_by_session_and_the_rest_counted() {
    let session = Uuid::new_v4();
    let link = |s: &str| {
        (s == session.to_string()).then(|| SessionLink {
            session_id: s.into(),
            name: "Ticket 3".into(),
            closed: false,
        })
    };
    let decided = |what: &str, important| {
        let mut d = BossDecision::new("desk", Need::Approval, what, "CI was green", How::Own);
        d.at = at(12, 30);
        d.session = Some(session);
        d.important = important;
        d
    };
    let beside = Beside {
        decided: vec![
            decided("merged #620", Some(Important::Merged)),
            decided("allowed a test run", None),
        ],
        ..Beside::default()
    };
    let aside = Aside::of(&beside, &hourly(), at(13, 0), &chrono_tz::UTC, &link);
    let listed: Vec<&Said> = aside
        .lines
        .iter()
        .filter(|(k, _)| *k == SectionKey::Decided)
        .map(|(_, s)| s)
        .collect();
    assert_eq!(listed.len(), 1, "{:?}", aside.lines);
    assert_eq!(
        listed[0].session.as_ref().map(|l| l.name.as_str()),
        Some("Ticket 3")
    );
    assert_eq!(aside.routine, 1, "the routine one is counted");
    assert_eq!(aside.decisions.len(), 2, "each carries its Undo");
    assert!(aside.says());
    assert!(!Aside::of(
        &Beside::default(),
        &hourly(),
        at(13, 0),
        &chrono_tz::UTC,
        &link
    )
    .says());
}
