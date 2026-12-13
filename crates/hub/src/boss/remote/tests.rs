use chrono::{Duration, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use super::intake::{read, Brought, Read, Sent, TEXT_MAX};
use crate::boss::store::NoticeKind;

fn frame(id: Uuid) -> Value {
    json!({
        "type": "notice",
        "linkId": Uuid::new_v4(),
        "id": id,
        "kind": "turn_end",
        "about": "session:7c0a8f9e-4f6b-4a35-9d3a-0d2f6b1e2a11",
        "at": "2026-12-01T09:00:00Z",
        "text": "acme-web finished its turn:\u{7}\ntests pass",
    })
}

fn with(id: Uuid, key: &str, value: Value) -> Value {
    let mut f = frame(id);
    f[key] = value;
    f
}

#[test]
fn a_notice_is_read_as_the_engine_sent_it_with_nothing_it_may_not_say() {
    let id = Uuid::new_v4();
    let now = Utc::now();
    assert_eq!(
        read(&frame(id), now),
        Read::Taken(Sent {
            id,
            brought: Brought::Notice {
                kind: NoticeKind::TurnEnd,
                session: Some("7c0a8f9e-4f6b-4a35-9d3a-0d2f6b1e2a11".parse().unwrap()),
            },
            at: "2026-12-01T09:00:00Z".parse().unwrap(),
            text: "acme-web finished its turn:\ntests pass".into(),
        })
    );
    let Read::Taken(about_nothing) = read(&with(id, "about", Value::Null), now) else {
        panic!("a notice about no session is taken");
    };
    assert_eq!(
        about_nothing.brought,
        Brought::Notice {
            kind: NoticeKind::TurnEnd,
            session: None
        }
    );
    let ahead = (now + Duration::hours(2)).to_rfc3339();
    let Read::Taken(later) = read(&with(id, "at", json!(ahead)), now) else {
        panic!("a notice from ahead of now is taken");
    };
    assert_eq!(later.at, now, "a time ahead of now is taken as now");
}

#[test]
fn a_notice_this_hub_never_takes_is_refused_by_its_id_and_one_with_none_is_unread() {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let refused = |key: &str, value: Value| match read(&with(id, key, value), now) {
        Read::Refused(by, why) => (by == id).then_some(why),
        _ => None,
    };
    for kind in ["person", "watch_end", "due", "boss"] {
        assert!(refused("kind", json!(kind)).is_some(), "{kind}");
    }
    assert!(refused("about", json!("ticket:ACM-12")).is_some());
    assert!(refused("about", json!("session:not-an-id")).is_some());
    assert!(refused("at", json!("yesterday")).is_some());
    assert!(refused("text", json!("  ")).is_some());
    assert!(refused("text", json!("x".repeat(TEXT_MAX + 1))).is_some());
    assert!(matches!(
        read(&with(id, "text", json!("é".repeat(TEXT_MAX))), now),
        Read::Taken(_)
    ));
    assert_eq!(read(&with(id, "id", json!("n-1")), now), Read::Unread);
    assert_eq!(read(&json!({"type": "notice"}), now), Read::Unread);
}

#[test]
fn a_card_is_read_by_its_id_on_the_engine_and_nothing_else_is_one() {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let card = |about: Value| {
        let mut f = with(id, "kind", json!("card"));
        f["about"] = about;
        read(&f, now)
    };
    let Read::Taken(sent) = card(json!("card:01KC2M7Q4ZJ8V3N5T6W9X0Y1AB")) else {
        panic!("a card is taken");
    };
    assert_eq!(
        sent.brought,
        Brought::Card("01KC2M7Q4ZJ8V3N5T6W9X0Y1AB".into())
    );
    for about in [
        json!("session:7c0a8f9e-4f6b-4a35-9d3a-0d2f6b1e2a11"),
        json!("card:"),
        json!("card:a/b"),
        json!(format!("card:{}", "A".repeat(65))),
        Value::Null,
    ] {
        assert!(
            matches!(card(about.clone()), Read::Refused(by, _) if by == id),
            "{about}"
        );
    }
}
