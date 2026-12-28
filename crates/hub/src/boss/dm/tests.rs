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
            digest: None,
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
        ended_well: None,
        phone: None,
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

#[test]
fn a_notice_row_is_weighed_by_its_kind_and_a_watch_by_how_it_ended() {
    let c = Uuid::new_v4();
    let weighed = |kind, ended_well, dedupe: &str| {
        let mut n = notice(c, 1, kind, "x");
        n.ended_well = ended_well;
        n.notice.dedupe = dedupe.into();
        row(c, &n).desk.unwrap().weight
    };
    for kind in [
        NoticeKind::Failed,
        NoticeKind::Asked,
        NoticeKind::Request,
        NoticeKind::Limit,
        NoticeKind::Quiet,
        NoticeKind::Delivery,
        NoticeKind::PersonElsewhere,
        NoticeKind::Handed,
        NoticeKind::Person,
    ] {
        assert_eq!(
            weighed(kind, None, "a"),
            Some(Weight::Important),
            "{kind:?}"
        );
    }
    for kind in [
        NoticeKind::TurnEnd,
        NoticeKind::Due,
        NoticeKind::CarryOn,
        NoticeKind::Preference,
        NoticeKind::Roundup,
    ] {
        assert_eq!(weighed(kind, None, "a"), Some(Weight::Routine), "{kind:?}");
    }
    assert_eq!(
        weighed(NoticeKind::WatchEnd, Some(true), "a"),
        Some(Weight::Routine),
        "merged, green, its time"
    );
    for ended in [Some(false), None] {
        assert_eq!(
            weighed(NoticeKind::WatchEnd, ended, "a"),
            Some(Weight::Important),
            "red, closed, given up, or from before"
        );
    }
    assert_eq!(
        weighed(
            NoticeKind::Preference,
            None,
            crate::boss::updates::FOLLOWING
        ),
        Some(Weight::Important),
        "the line saying once it follows their settings is seen"
    );
}

#[test]
fn a_channels_notice_in_main_points_to_that_channel_weighed_by_what_it_tells() {
    let (c, channel) = (Uuid::new_v4(), Uuid::new_v4());
    let channel_notice = |kind, about: Option<String>, dedupe: &str| {
        let mut n = notice(c, 1, kind, "x");
        n.notice.about = about;
        n.notice.dedupe = dedupe.into();
        n
    };
    let about = Some(crate::boss::channels::about(channel));
    let opened = channel_notice(
        NoticeKind::Channel,
        about.clone(),
        &format!("channel:{channel}:opened:"),
    );
    let desk = row(c, &opened).desk.unwrap();
    assert_eq!(
        desk.pointer,
        Some(DeskPointer {
            conversation: channel.to_string(),
            updates: 1,
            item_id: None,
        })
    );
    assert_eq!(desk.weight, Some(Weight::Routine), "its opening is routine");
    let failing = channel_notice(
        NoticeKind::Channel,
        about.clone(),
        &format!("channel:{channel}:failing:t1"),
    );
    assert_eq!(
        row(c, &failing).desk.unwrap().weight,
        Some(Weight::Important)
    );
    assert_eq!(
        row(c, &channel_notice(NoticeKind::TurnEnd, about.clone(), "t"))
            .desk
            .unwrap()
            .pointer,
        None
    );
    assert_eq!(
        row(
            c,
            &channel_notice(
                NoticeKind::Channel,
                Some("item:x".into()),
                "channels-full:x"
            )
        )
        .desk
        .unwrap()
        .pointer,
        None,
        "what a full family keeps in main points nowhere"
    );

    let sessions = InMemorySessionStore::new();
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "kingsley", "desk")
        .unwrap();
    let main: Uuid = dm.id.parse().unwrap();
    let asked = channel_notice(
        NoticeKind::Channel,
        about,
        &format!("channel:{channel}:needs:a"),
    );
    show(&sessions, main, &[opened, asked]).unwrap();
    let shown = sessions.get(&dm.id).unwrap().unwrap().messages;
    assert_eq!(
        shown.len(),
        1,
        "what it asked has its own line in main, never its notice's row"
    );
}

#[tokio::test]
async fn the_person_was_told_since_by_any_turn_s_words_never_a_quick_reply_or_a_roundup() {
    let sessions = InMemorySessionStore::new();
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "person", "desk")
        .unwrap();
    let store = crate::boss::store::MemoryBossStore::default();
    let c = store
        .ensure(
            dm.id.parse().unwrap(),
            &crate::boss::BossKey::main("desk", "person"),
        )
        .await
        .unwrap();
    let since = Utc::now();
    let keep = |seconds: i64, mark: DeskMark| {
        let row = SessionMessage {
            id: Uuid::new_v4().to_string(),
            role: MessageRole::Assistant,
            content: "The nightly build finished green.".into(),
            timestamp: since + chrono::Duration::seconds(seconds),
            desk: Some(mark),
            ..SessionMessage::user("", None, None, None)
        };
        keep_once(&sessions, c.id, &row).unwrap();
    };
    let watch_turn = Some(format!("{}:3", Uuid::new_v4()));
    keep(
        -5,
        DeskMark {
            told: true,
            turn: watch_turn.clone(),
            ..DeskMark::default()
        },
    );
    keep(
        5,
        DeskMark {
            told: true,
            turn: watch_turn.clone(),
            delivery: Some(DeliveryKind::QuickReply),
            ..DeskMark::default()
        },
    );
    keep(
        6,
        DeskMark {
            told: true,
            delivery: Some(DeliveryKind::Update),
            ..DeskMark::default()
        },
    );
    keep(
        7,
        DeskMark {
            note: true,
            turn: watch_turn.clone(),
            ..DeskMark::default()
        },
    );
    assert!(
        !told_since(&sessions, &c, None, since),
        "told before, a quick reply, a roundup and a working note are no word since"
    );
    keep(
        8,
        DeskMark {
            told: true,
            turn: watch_turn,
            ..DeskMark::default()
        },
    );
    assert!(told_since(&sessions, &c, None, since), "Watch told them");
    assert!(
        !told_since(
            &sessions,
            &c,
            Some("no-such-row"),
            since + chrono::Duration::seconds(9)
        ),
        "nothing since, in the DM or a thread it hasn't"
    );
}
