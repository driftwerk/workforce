use workforce_postgres::test_support::with_test_pool;

use super::*;

fn notice(link: Uuid, dedupe: &str) -> Outgoing {
    Outgoing {
        link,
        kind: "turn_end".into(),
        about: Some(format!("session:{}", Uuid::new_v4())),
        dedupe: dedupe.into(),
        text: format!("{dedupe} finished its turn."),
        sees: Sees::Replies,
        at: Utc::now(),
    }
}

async fn ids(store: &DeskStore, link: Uuid, now: DateTime<Utc>) -> Vec<Uuid> {
    store
        .outbox_due(link, now, 100)
        .await
        .unwrap()
        .iter()
        .map(|o| o.id)
        .collect()
}

#[test]
fn a_notices_id_is_its_links_and_dedupes_alone() {
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    assert_eq!(notice(a, "x").id(), notice(a, "x").id());
    assert_ne!(notice(a, "x").id(), notice(a, "y").id());
    assert_ne!(notice(a, "x").id(), notice(b, "x").id());
}

#[tokio::test]
async fn a_notice_recorded_twice_is_one_row_owed_oldest_first_as_written() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let store = DeskStore::with_pool(pool).await.unwrap();
        let (link, other) = (Uuid::new_v4(), Uuid::new_v4());
        let first = notice(link, "first");
        let kept = async || {
            let client = store.pool().get().await.unwrap();
            has(&**client, &first).await.unwrap()
        };
        assert!(!kept().await);
        assert!(store.outbox_put(&first).await.unwrap());
        assert!(kept().await);
        assert!(!store.outbox_put(&first).await.unwrap(), "the same row");
        let second = notice(link, "second");
        store.outbox_put(&second).await.unwrap();
        store.outbox_put(&notice(other, "first")).await.unwrap();

        let due = store.outbox_due(link, Utc::now(), 100).await.unwrap();
        assert_eq!(
            due.iter().map(|o| o.id).collect::<Vec<_>>(),
            [first.id(), second.id()]
        );
        let kept = &due[0];
        assert_eq!(
            (
                kept.kind.as_str(),
                &kept.about,
                &kept.text,
                kept.sees,
                kept.tries
            ),
            ("turn_end", &first.about, &first.text, Sees::Replies, 0)
        );
        assert_eq!(
            store.outbox_due(link, Utc::now(), 1).await.unwrap().len(),
            1
        );
    })
    .await;
}

#[tokio::test]
async fn a_notice_sent_goes_again_after_its_wait_and_at_once_on_a_new_socket_until_acked() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let store = DeskStore::with_pool(pool).await.unwrap();
        let link = Uuid::new_v4();
        let n = notice(link, "n");
        store.outbox_put(&n).await.unwrap();
        let now = Utc::now();
        store.outbox_sent(&[n.id()], now).await.unwrap();
        assert!(ids(&store, link, now).await.is_empty(), "sent: not due yet");
        assert_eq!(ids(&store, link, now + RESEND_FIRST).await, [n.id()]);

        store.outbox_sent(&[n.id()], now).await.unwrap();
        assert!(
            ids(&store, link, now + RESEND_FIRST).await.is_empty(),
            "its wait doubles"
        );
        assert_eq!(ids(&store, link, now + RESEND_FIRST * 2).await, [n.id()]);
        for _ in 0..30 {
            store.outbox_sent(&[n.id()], now).await.unwrap();
        }
        assert_eq!(
            ids(&store, link, now + RESEND_MOST).await,
            [n.id()],
            "never past its longest wait"
        );

        store.outbox_again(&[link], now).await.unwrap();
        let again = store.outbox_due(link, now, 10).await.unwrap();
        assert_eq!((again[0].id, again[0].tries), (n.id(), 0), "a new socket");

        assert_eq!(
            store
                .outbox_acked(Uuid::new_v4(), &[n.id()], now)
                .await
                .unwrap(),
            0,
            "another link's ack"
        );
        assert_eq!(store.outbox_acked(link, &[n.id()], now).await.unwrap(), 1);
        assert_eq!(
            store.outbox_acked(link, &[n.id()], now).await.unwrap(),
            0,
            "once"
        );
        store.outbox_again(&[link], now).await.unwrap();
        assert!(
            ids(&store, link, now + RESEND_MOST).await.is_empty(),
            "acked: never again"
        );
        assert!(
            !store.outbox_put(&n).await.unwrap(),
            "recorded again: still the one acked"
        );
    })
    .await;
}

#[tokio::test]
async fn a_notice_dropped_is_never_sent() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let store = DeskStore::with_pool(pool).await.unwrap();
        let link = Uuid::new_v4();
        let (a, b) = (notice(link, "a"), notice(link, "b"));
        store.outbox_put(&a).await.unwrap();
        store.outbox_put(&b).await.unwrap();
        assert!(store
            .outbox_drop(Uuid::new_v4(), &[a.id()])
            .await
            .unwrap()
            .is_empty());
        let dropped = store.outbox_drop(link, &[a.id()]).await.unwrap();
        assert_eq!(dropped.iter().map(|o| o.id).collect::<Vec<_>>(), [a.id()]);
        assert_eq!(dropped[0].card(), None);
        assert_eq!(ids(&store, link, Utc::now()).await, [b.id()]);

        let card = Outgoing {
            kind: CARD.into(),
            about: Some("card:01KC2M7Q4ZJ8V3N5T6W9X0Y1AB".into()),
            dedupe: "card:01KC2M7Q4ZJ8V3N5T6W9X0Y1AB".into(),
            ..notice(link, "c")
        };
        store.outbox_put(&card).await.unwrap();
        let dropped = store.outbox_drop(link, &[card.id()]).await.unwrap();
        assert_eq!(dropped[0].card(), Some("01KC2M7Q4ZJ8V3N5T6W9X0Y1AB"));
    })
    .await;
}

#[tokio::test]
async fn what_is_past_its_keeping_goes_and_the_rest_stays() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let store = DeskStore::with_pool(pool).await.unwrap();
        let (kept, gone) = (Uuid::new_v4(), Uuid::new_v4());
        let (acked, owed) = (notice(kept, "acked"), notice(kept, "owed"));
        for n in [&acked, &owed, &notice(gone, "unlinked")] {
            store.outbox_put(n).await.unwrap();
        }
        let now = Utc::now();
        store.outbox_acked(kept, &[acked.id()], now).await.unwrap();

        assert_eq!(
            store.outbox_prune(&[kept], now).await.unwrap(),
            Pruned {
                acked: 0,
                unacked: 1
            },
            "a link no longer held"
        );
        assert_eq!(ids(&store, kept, now).await, [owed.id()]);
        assert_eq!(
            store
                .outbox_prune(&[kept], now + ACKED_KEPT + Duration::seconds(1))
                .await
                .unwrap(),
            Pruned {
                acked: 1,
                unacked: 0
            }
        );
        assert_eq!(
            ids(&store, kept, now).await,
            [owed.id()],
            "owed: kept longer"
        );
        assert_eq!(
            store
                .outbox_prune(&[kept], now + OWED_KEPT + Duration::seconds(1))
                .await
                .unwrap(),
            Pruned {
                acked: 0,
                unacked: 1
            }
        );
        assert!(ids(&store, kept, now).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_link_is_owed_its_newest_alone_past_the_most_kept() {
    with_test_pool(crate::store::build_pool, |pool| async move {
        let store = DeskStore::with_pool(pool).await.unwrap();
        let link = Uuid::new_v4();
        let all: Vec<Outgoing> = (0..=OWED_MOST)
            .map(|i| notice(link, &format!("n{i}")))
            .collect();
        for n in &all {
            store.outbox_put(n).await.unwrap();
        }
        let now = Utc::now();
        assert_eq!(
            store.outbox_prune(&[link], now).await.unwrap(),
            Pruned {
                acked: 0,
                unacked: 1
            }
        );
        let owed = store.outbox_due(link, now, OWED_MOST + 10).await.unwrap();
        assert_eq!(owed.len() as i64, OWED_MOST);
        assert_eq!(owed[0].id, all[1].id(), "the oldest went");
    })
    .await;
}
