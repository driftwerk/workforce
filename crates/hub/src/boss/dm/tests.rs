use chrono::Utc;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::InMemorySessionStore;

use super::*;
use crate::boss::store::{NewNotice, NoticeState};

fn notice(conversation: Uuid, seq: i64, kind: NoticeKind, text: &str) -> Notice {
    Notice {
        seq,
        notice: NewNotice {
            conversation,
            kind,
            source: "desk".into(),
            about: None,
            dedupe: seq.to_string(),
            text: text.into(),
            at: Utc::now(),
        },
        recorded_at: Utc::now(),
        state: NoticeState::Given,
        given_turn: None,
        given_at: None,
        gives: 0,
        done_at: None,
        note: None,
        waited_at: None,
        wait_claimed_at: None,
    }
}

fn shown(sessions: &dyn SessionStore, conversation: Uuid) -> Vec<SessionMessage> {
    sessions
        .get(&conversation.to_string())
        .unwrap()
        .unwrap()
        .messages
}

#[test]
fn each_notice_is_one_row_of_its_kind_shown_once_however_often_it_is_given() {
    let sessions = InMemorySessionStore::new();
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "kingsley", "desk")
        .unwrap();
    let c: Uuid = dm.id.parse().unwrap();
    let reply = workforce_agent::security::external_content::wrap_external_content(
        "Merged PR #620.",
        "web's reply",
    )
    .wrapped_content;
    let given = [
        notice(
            c,
            1,
            NoticeKind::TurnEnd,
            &format!("Ticket 3 finished. Its reply:\n{reply}"),
        ),
        notice(c, 2, NoticeKind::Person, "Leave the export alone."),
        notice(c, 3, NoticeKind::WatchEnd, "PR #618 is green."),
    ];

    show(&sessions, c, &given).unwrap();
    show(&sessions, c, &given[..1]).unwrap();

    let rows = shown(&sessions, c);
    let said: Vec<(&str, Option<&str>)> = rows
        .iter()
        .map(|m| {
            (
                m.content.as_str(),
                m.desk.as_ref().and_then(|d| d.notice.as_deref()),
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            (
                "Ticket 3 finished. Its reply:\nMerged PR #620.",
                Some("turn_end")
            ),
            ("PR #618 is green.", Some("watch_end")),
        ],
        "the person's words have their own row; a notice given again makes none"
    );
    for m in &rows {
        let mark = m.desk.as_ref().unwrap();
        assert_eq!(m.role, MessageRole::Assistant);
        assert_eq!(
            mark.delivery,
            Some(DeliveryKind::Notice),
            "never for the person's attention"
        );
        assert!(mark.noticed, "left out of the model's history");
        assert!(sessions
            .read_archive_message(&dm.id, &m.id)
            .unwrap()
            .is_some());
    }
}

#[test]
fn a_notice_row_never_shows_a_secret() {
    let sessions = InMemorySessionStore::new();
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "kingsley", "desk")
        .unwrap();
    let c: Uuid = dm.id.parse().unwrap();
    let token = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789");
    show(
        &sessions,
        c,
        &[notice(
            c,
            1,
            NoticeKind::Failed,
            &format!("The push failed with {token}"),
        )],
    )
    .unwrap();
    let row = &shown(&sessions, c)[0].content;
    assert!(!row.contains("ghp_"), "nor any of its prefix: {row}");
}

#[tokio::test]
async fn a_reaction_is_kept_once_on_the_person_s_words_its_turn_was_given() {
    use crate::boss::store::MemoryBossStore;
    use crate::boss::BossKey;

    let sessions = InMemorySessionStore::new();
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "kingsley", "desk")
        .unwrap();
    let store = MemoryBossStore::default();
    let c = store
        .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", "kingsley"))
        .await
        .unwrap();
    let said = |seq: &str, text: &str| NewNotice {
        conversation: c.id,
        kind: NoticeKind::Person,
        source: "desk".into(),
        about: None,
        dedupe: Via::Desk.dedupe(seq),
        text: text.into(),
        at: Utc::now(),
    };
    assert!(
        react(&store, &sessions, c.id, "👍")
            .await
            .unwrap()
            .is_none(),
        "nothing given to react to"
    );

    let thanks = store
        .record(&said("m-1", "ok thanks"))
        .await
        .unwrap()
        .unwrap();
    store.give(c.id, &[thanks], "t1").await.unwrap();
    store.record(&said("m-2", "one more thing")).await.unwrap();

    let (row, new) = react(&store, &sessions, c.id, "👍").await.unwrap().unwrap();
    assert!(new);
    assert_eq!(row.content, "👍");
    let mark = row.desk.as_ref().unwrap();
    assert_eq!(
        mark.reacts_to.as_deref(),
        Some(row_id(c.id, "m-1").as_str()),
        "on what the turn was given, never on what waits"
    );
    assert!(!row.is_replayed(), "never in the model's history");
    assert!(sessions
        .read_archive_message(&dm.id, &row.id)
        .unwrap()
        .is_some());

    let (again, new) = react(&store, &sessions, c.id, "👍").await.unwrap().unwrap();
    assert!(!new);
    assert_eq!(again.id, row.id);
    assert_eq!(
        shown(&sessions, c.id)
            .iter()
            .filter(|m| m.desk.as_ref().is_some_and(|d| d.reacts_to.is_some()))
            .count(),
        1,
        "kept once"
    );
}
