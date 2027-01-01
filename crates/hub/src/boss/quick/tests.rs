use chrono::Utc;
use uuid::Uuid;
use workforce_common::channels::desk::DeskMark;

use super::*;
use crate::boss::board::Stands;
use crate::boss::store::{ChannelState, Child, DigestState, Facts, NewDigest, Outcome, TurnDigest};
use crate::boss::BossKey;

fn conversation(child: bool) -> Conversation {
    let now = Utc::now();
    Conversation {
        id: Uuid::new_v4(),
        key: BossKey::main("desk", "kingsley"),
        created_at: now,
        turns: 0,
        pause: None,
        beneath: None,
        go_on_until: None,
        failures: 0,
        last_failure: None,
        reseed: false,
        imported_at: None,
        child: child.then(|| Child {
            parent: Uuid::new_v4(),
            item: None,
            anchor: "row-1".into(),
            state: ChannelState::Open,
            done_at: None,
            archived_at: None,
            watch: false,
            helper: false,
            starts: 0,
            retired_at: None,
            retired_item: None,
        }),
    }
}

#[test]
fn spoken_words_are_answered_soonest_then_main_then_elsewhere() {
    assert_eq!(after(&conversation(false), true), SPOKEN_AFTER);
    assert_eq!(after(&conversation(true), true), SPOKEN_AFTER);
    assert_eq!(after(&conversation(false), false), MAIN_AFTER);
    assert_eq!(after(&conversation(true), false), QUICK_AFTER);
}

fn turned(label: &str, minutes_ago: i64, headline: &str) -> TurnDigest {
    let session = Uuid::new_v4();
    let ended = Utc::now() - chrono::Duration::minutes(minutes_ago);
    TurnDigest {
        turn: NewDigest {
            id: NewDigest::id_of(session, ended),
            session,
            ended_at: ended,
            outcome: Outcome::Finished,
            reply: headline.into(),
            facts: Facts {
                label: label.into(),
                headline: headline.into(),
                ..Facts::default()
            },
        },
        reply_chars: 0,
        digest: None,
        state: DigestState::Plain,
        claimed_at: None,
        attempts: 2,
        recorded_at: ended,
    }
}

fn line(name: &str, turn: Option<TurnDigest>) -> BoardRow {
    BoardRow {
        name: name.into(),
        handle: Uuid::new_v4().to_string(),
        state: Stands::Idle,
        headline: None,
        since: Utc::now(),
        asks: 0,
        turn,
    }
}

fn words(text: &str) -> Vec<Heard> {
    vec![Heard {
        text: text.into(),
        user: "kingsley".into(),
        external_id: None,
        at: Utc::now(),
        origin: None,
    }]
}

#[test]
fn the_cards_read_are_of_what_the_waiting_words_name_newest_first_at_most_three() {
    let rows = [
        line(
            "#Billing export",
            Some(turned("Ticket 1", 5, "Export shipped.")),
        ),
        line("Atlas", Some(turned("Atlas", 1, "Login fixed."))),
        line("#Renewal", None),
        line("#Docs", Some(turned("Docs", 9, "Docs written."))),
    ];
    let cards = named(
        &rows,
        &words("how are atlas and the billing export? and renewal?"),
    );
    assert_eq!(cards.len(), 2, "{cards:?}");
    assert!(cards[0].contains("Login fixed."), "{cards:?}");
    assert!(cards[1].contains("Export shipped."), "{cards:?}");
    assert!(named(&rows, &words("hi")).is_empty());

    let many: Vec<BoardRow> = (0..5)
        .map(|n| {
            line(
                &format!("work{n}"),
                Some(turned(&format!("work{n}"), n, "Done.")),
            )
        })
        .collect();
    assert_eq!(
        named(&many, &words("work0 work1 work2 work3 work4")).len(),
        NAMED
    );
}

#[test]
fn only_the_persons_words_and_the_bosss_replies_are_read_as_exchanges() {
    let marked = |role, desk: DeskMark| SessionMessage {
        role,
        desk: Some(desk),
        ..SessionMessage::user("x", None, None, None)
    };
    assert!(exchanged(&SessionMessage::user(
        "ship it", None, None, None
    )));
    assert!(exchanged(&marked(
        MessageRole::Assistant,
        DeskMark::default()
    )));
    assert!(!exchanged(&marked(
        MessageRole::User,
        DeskMark {
            notice: Some("turn_end".into()),
            ..DeskMark::default()
        }
    )));
    assert!(!exchanged(&marked(
        MessageRole::Assistant,
        DeskMark {
            note: true,
            ..DeskMark::default()
        }
    )));
    assert!(!exchanged(&marked(
        MessageRole::System,
        DeskMark::default()
    )));
}
