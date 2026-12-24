use std::sync::Arc;

use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{InMemorySessionStore, SessionStore};

use chrono::TimeZone;
use workforce_agent::security::external_content::fenced_in;

use super::*;
use crate::boss::store::{Facts, MemoryBossStore, NewDigest, NewNotice, NoticeKind, PauseWhy};
use crate::boss::{channels, BossKey, Bosses};

fn row(name: &str, state: Stands, since: DateTime<Utc>) -> BoardRow {
    BoardRow {
        name: name.into(),
        handle: format!("h-{name}"),
        state,
        headline: Some(format!("{name} news")),
        since,
        asks: 0,
        turn: None,
    }
}

/// Christmas Eve 2026, a Thursday, at three in the afternoon.
fn eve() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 24, 15, 0, 0).unwrap()
}

#[test]
fn the_most_pressing_comes_first_then_the_most_recent_each_with_its_handle() {
    let now = eve();
    let rows = [
        row("idle", Stands::Idle, now - Duration::minutes(1)),
        row("old-fail", Stands::Failing, now - Duration::hours(3)),
        row("needs", Stands::NeedsYou, now - Duration::days(2)),
        row("new-fail", Stands::Failing, now - Duration::minutes(5)),
        row("done", Stands::Done, now),
        BoardRow {
            asks: 2,
            ..row("asks", Stands::Working, now)
        },
    ];
    let board = render(&rows, now, Tz::UTC).unwrap();
    assert!(board.starts_with(BOARD_HEAD), "{board}");
    let lines = [
        "- needs [h-needs] · needs you · needs news · Tue 15:00",
        "- new-fail [h-new-fail] · failing · new-fail news · 14:55",
        "- old-fail [h-old-fail] · failing · old-fail news · 12:00",
        "- asks [h-asks] · working · 2 asks · asks news · 15:00",
        "- idle [h-idle] · idle · idle news · 14:59",
        "- done [h-done] · done · done news · 15:00",
    ];
    assert!(
        fenced_in(&board, &lines.join("\n")),
        "in order, fenced as the sessions' words: {board}"
    );
    assert_eq!(
        render(&rows, now + Duration::minutes(7), Tz::UTC),
        Some(board),
        "the same while nothing changes"
    );
    assert!(render(&rows, now, Tz::Asia__Tokyo)
        .unwrap()
        .contains("- idle [h-idle] · idle · idle news · Thu 23:59"));
    assert_eq!(render(&[], now, Tz::UTC), None);
}

#[test]
fn a_board_holds_to_its_rows_and_characters_and_counts_the_rest() {
    let now = eve();
    let many: Vec<BoardRow> = (0..60)
        .map(|n| row(&format!("w{n}"), Stands::Idle, now))
        .collect();
    let board = render(&many, now, Tz::UTC).unwrap();
    assert_eq!(
        board.lines().filter(|l| l.starts_with("- w")).count(),
        BOARD_ROWS
    );
    assert!(board.ends_with("20 more: crew.work list"), "{board}");

    let wide: Vec<BoardRow> = (0..30)
        .map(|n| BoardRow {
            headline: Some("x".repeat(1_000)),
            ..row(&format!("{n}{}", "n".repeat(200)), Stands::Idle, now)
        })
        .collect();
    let board = render(&wide, now, Tz::UTC).unwrap();
    assert!(
        board.chars().count() <= BOARD_CHARS + 400,
        "{}",
        board.len()
    );
    assert!(board.contains("more: crew.work list"));
    assert!(
        board
            .lines()
            .all(|l| !l.contains(&"x".repeat(HEADLINE_SHOWN + 2))),
        "a headline is cut"
    );
}

fn kept(session: Uuid, label: &str, outcome: Outcome, reply: &str) -> NewDigest {
    let ended = Utc::now();
    NewDigest {
        id: NewDigest::id_of(session, ended),
        session,
        ended_at: ended,
        outcome,
        reply: reply.into(),
        facts: Facts {
            label: label.into(),
            headline: reply.into(),
            ..Facts::default()
        },
    }
}

async fn rows_of(store: &dyn BossStore, main: &Conversation) -> Vec<BoardRow> {
    rows(store, main, |_| async { true }, Utc::now())
        .await
        .unwrap()
}

async fn heard(store: &dyn BossStore, c: Uuid, d: &NewDigest) {
    store.record_digest(d).await.unwrap();
    store
        .record(&NewNotice {
            conversation: c,
            kind: NoticeKind::TurnEnd,
            source: "desk".into(),
            about: Some(format!("session:{}", d.session)),
            dedupe: format!("t:{}", d.id),
            text: "It ended.".into(),
            at: d.ended_at,
            digest: Some(d.id),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn the_board_shows_each_channel_each_session_watch_heard_and_work_main_holds() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let store = bosses.store.as_ref();
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "kingsley", "desk")
        .unwrap();
    let main = store
        .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", "kingsley"))
        .await
        .unwrap();
    let now = Utc::now();
    let (held, loose, own_session) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            holder: Holder::Session(held),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = channels::open(&bosses, &sessions, &main, &goal)
        .await
        .unwrap();
    let own = store
        .add_item(&WorkItem {
            title: "Renew the domain".into(),
            state: ItemState::Doing,
            holder: Holder::Session(own_session),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let watch = channels::keep_watch(&bosses, &sessions, &main)
        .await
        .unwrap();
    heard(
        store,
        channel.id,
        &kept(held, "Ticket 1", Outcome::Failed, "The build broke."),
    )
    .await;
    heard(
        store,
        watch.id,
        &kept(loose, "Atlas", Outcome::Finished, "Fixed the login."),
    )
    .await;
    heard(
        store,
        main.id,
        &kept(own_session, "Renewal", Outcome::Finished, "Renewed."),
    )
    .await;

    let rows = rows_of(store, &main).await;
    let found = |handle: &str| rows.iter().find(|r| r.handle == handle).cloned();
    let ch = found(&channel.id.to_string()).expect("the channel");
    assert_eq!(ch.name, "#Billing export");
    assert_eq!(ch.state, Stands::Failing);
    assert_eq!(ch.headline.as_deref(), Some("The build broke."));
    let session = found(&loose.to_string()).expect("the session Watch heard");
    assert_eq!(
        (session.name.as_str(), session.state),
        ("Atlas", Stands::Idle)
    );
    let item = found(&work::handle(own.id)).expect("main's own work");
    assert_eq!(item.state, Stands::Working);
    assert_eq!(item.headline.as_deref(), Some("Renewed."));
    assert_eq!(rows.len(), 3, "{rows:?}");

    store
        .pause(watch.id, PauseWhy::Runaway, None)
        .await
        .unwrap();
    let rows = rows_of(store, &main).await;
    let paused = rows
        .iter()
        .find(|r| r.handle == watch.id.to_string())
        .expect("a paused Watch shows");
    assert_eq!(paused.state, Stands::Blocked);
    assert_eq!(paused.headline.as_deref(), Some("paused (runaway)"));
    store.resume(watch.id, &[PauseWhy::Runaway]).await.unwrap();
    store
        .pause(watch.id, PauseWhy::Channels, None)
        .await
        .unwrap();
    assert!(
        rows_of(store, &main)
            .await
            .iter()
            .all(|r| r.handle != watch.id.to_string()),
        "paused with channels off, its sessions are main's"
    );

    let thread = channels::thread(&bosses, &sessions, &main, Uuid::new_v4(), "row-1")
        .await
        .unwrap();
    assert_eq!(
        of(store, &thread, |_| async { true }, Utc::now(), Tz::UTC)
            .await
            .unwrap(),
        None,
        "a child is given no board"
    );
}
