//! DW-1334: what reads or writes in more than one step gives its connection
//! back before it asks the pool for another. Holding it, as many at once as
//! the pool has connections would each wait for the others'.

use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_database;

use crate::crew::Extras;
use crate::decision::{BossDecision, How, Need};
use crate::engine::Engine;
use crate::ledger_store::Cursor;
use crate::memory::carried::KEPT_BYTES;
use crate::memory::record::{Asker, Exchange};
use crate::memory_store::RecordWrite;
use crate::open_item::{ClosedBy, NewItem, OpenKind};
use crate::rooms::tests::{now_micros, room_fixture};
use crate::rooms::{Bound, Page, RoomMessage, Span, YOU};
use crate::store::tests::record_fixture;
use crate::store::{build_pool, DeskStore};
use crate::testing::at_once;
use crate::update::SettledBy;

/// Runs `test` with a store on the pool the hub builds, and how many
/// connections that has.
async fn with_store<F, Fut>(test: F)
where
    F: FnOnce(DeskStore, usize) -> Fut,
    Fut: Future<Output = ()>,
{
    with_test_database(|config| async move {
        let store = DeskStore::with_pool(build_pool(&config).unwrap())
            .await
            .unwrap();
        test(store, config.small().pool_size).await;
    })
    .await;
}

/// The read of every conversation page, of a message with a decision, an
/// item's form and an update: each card as its row is now, not as posted.
#[tokio::test]
async fn page_reads_with_cards_at_once_all_finish() {
    with_store(|store, size| async move {
        let decided = BossDecision::new("desk", Need::Choice, "did it", "why", How::Own);
        store.decision_put(&decided).await.unwrap();
        let mut asked = NewItem::ask("desk", OpenKind::Ask, None, "Where should it run?");
        asked.dedupe_key = "ask:form".into();
        asked.layout.questions = crate::questions::parsed(&json!([
            { "key": "region", "question": "Which region?", "options": ["EU", "US"] },
            { "key": "name", "question": "What is it called?" },
        ]))
        .unwrap();
        let item = store.item_open(&asked).await.unwrap().item().id;
        let posted: Extras = serde_json::from_value(json!({
            "decisions": [{ "id": decided.id, "text": "did it" }],
            "item": { "itemId": item },
            "update": { "needsYou": [{ "itemId": item, "question": "Where should it run?" }] },
        }))
        .unwrap();
        store.put_extras("m1", "desk", &posted).await.unwrap();
        store.decision_claim_undo(decided.id).await.unwrap();
        store
            .item_close(item, ClosedBy::Session, "it chose the EU")
            .await
            .unwrap();

        let ids = ["m1".to_string()];
        for read in at_once(&store, size, (0..size).map(|_| store.extras(&ids))).await {
            let cards = &read.unwrap()["m1"];
            assert!(cards.decisions[0].undone, "the decision as it is now");
            let form = &cards.item.as_ref().unwrap().questions;
            assert_eq!(form, &asked.layout.questions, "the form as last asked");
            let waits = &cards.update.as_ref().unwrap().needs_you[0];
            assert_eq!(waits.settled_by, Some(SettledBy::Session));
        }
    })
    .await;
}

fn said(room: Uuid, content: &str, at: DateTime<Utc>) -> RoomMessage {
    RoomMessage {
        id: Uuid::new_v4(),
        room_id: room,
        thread_id: None,
        author: YOU.into(),
        content: content.into(),
        hop: 0,
        created_at: at,
        attachments: Vec::new(),
        source: None,
        delivery: None,
        request_id: None,
        batch: None,
        in_reply_to: None,
        steps: Vec::new(),
        copy_of: None,
        replies: None,
        reading: None,
    }
}

#[tokio::test]
async fn room_pages_read_from_a_message_at_once_all_finish() {
    with_store(|store, size| async move {
        let room = room_fixture("release");
        store.put_room(&room).await.unwrap();
        let start = now_micros();
        let mut order = Vec::new();
        for n in 0..3 {
            let m = said(room.id, "hello", start + Duration::seconds(n));
            store.add_message(&m).await.unwrap();
            order.push(m.id);
        }
        for (span, expected) in [
            (Span::Before(Bound::Message(order[2])), &order[..2]),
            (Span::After(Bound::Message(order[0])), &order[1..]),
            (Span::Around(order[1]), &order[..]),
        ] {
            let page = Page {
                thread: None,
                span,
                limit: 10,
            };
            let reads = (0..size).map(|_| store.messages(room.id, &page));
            for read in at_once(&store, size, reads).await {
                let read = read.unwrap().expect("the bound is the room's");
                assert_eq!(read.iter().map(|m| m.id).collect::<Vec<_>>(), expected);
            }
        }
    })
    .await;
}

#[tokio::test]
async fn messages_posted_again_at_once_are_all_answered_with_the_one_kept() {
    with_store(|store, size| async move {
        let room = room_fixture("release");
        store.put_room(&room).await.unwrap();
        let sourced = RoomMessage {
            source: Some("dw/allan/m-9".into()),
            ..said(room.id, "the answer", now_micros())
        };
        let copy = RoomMessage {
            copy_of: Some(sourced.id),
            ..said(room.id, "the answer", now_micros())
        };
        for kept in [&sourced, &copy] {
            assert!(store.add_message(kept).await.unwrap().created);
            let again: Vec<RoomMessage> = (0..size)
                .map(|_| RoomMessage {
                    id: Uuid::new_v4(),
                    ..kept.clone()
                })
                .collect();
            let posts = again.iter().map(|m| store.add_message(m));
            for posted in at_once(&store, size, posts).await {
                let posted = posted.unwrap();
                assert_eq!((posted.created, posted.message.id), (false, kept.id));
            }
        }
    })
    .await;
}

fn exchange(key: &str, answer: String) -> Exchange {
    let ended = now_micros();
    Exchange {
        key: key.into(),
        at: ended - Duration::minutes(1),
        ended: Some(ended),
        asker: Asker::Person,
        ask: "do it".into(),
        answer,
        steps: Vec::new(),
        files: Default::default(),
        commands: Vec::new(),
        errors: Vec::new(),
        compaction: false,
        redacted: 0,
        flagged: Default::default(),
    }
}

#[tokio::test]
async fn reads_of_what_to_carry_that_pass_over_one_too_large_at_once_all_finish() {
    with_store(|store, size| async move {
        let session = record_fixture("acme-web");
        store.put(&session).await.unwrap();
        store
            .record_write(&RecordWrite {
                session: session.id,
                engine: Engine::Claude,
                source: "/records/t.jsonl",
                cursor: &Cursor::default(),
                rows: &[],
                closed: &[
                    exchange("too-large", "word ".repeat(KEPT_BYTES / 5 + 1)),
                    exchange("small", "done".into()),
                ],
                open: None,
                project: "/dev/acme-web",
                folder: "/dev/acme-web",
                name: "acme-web",
                cli_session_id: None,
            })
            .await
            .unwrap();

        for read in at_once(&store, size, (0..size).map(|_| store.to_carry(&[]))).await {
            let kept = read.unwrap().expect("one is still to carry").kept;
            let keys: Vec<_> = kept.exchanges.iter().map(|x| x.key.as_str()).collect();
            assert_eq!(keys, ["small"]);
        }
    })
    .await;
}
