use std::future::Future;
use std::sync::Arc;

use chrono::{NaiveTime, TimeDelta, Utc};
use workforce_core::desk::{Importance, NoticeOpen};

use super::*;

const LIMITS: Limits = Limits {
    per_hour: 3,
    important_per_hour: 1,
};

fn new(owner: &str, agent: &str, key: &str, importance: Importance) -> NewNotice {
    NewNotice {
        owner: owner.into(),
        agent_id: agent.into(),
        key: key.into(),
        holds: NAMED_KEY_HOLDS,
        title: format!("{key} landed"),
        body: "on main".into(),
        open: Some(NoticeOpen::Url(
            "https://github.com/acme/web/pull/412".into(),
        )),
        importance,
        held: None,
        exempt: false,
        item: None,
        at: Utc::now(),
    }
}

fn taken(admitted: Admitted) -> Notice {
    match admitted {
        Admitted::Taken(notice) => *notice,
        Admitted::Duplicate(id) => panic!("{id} was a duplicate"),
    }
}

/// Runs `test` on a memory store, and on a Postgres one when it has one.
async fn each_store<F, Fut>(test: F)
where
    F: Fn(Arc<dyn NoticeStore>) -> Fut,
    Fut: Future<Output = ()>,
{
    test(Arc::new(MemoryNotices::default())).await;
    #[cfg(feature = "postgres")]
    workforce_postgres::test_support::with_test_pool(
        postgres::PostgresNotices::build_pool,
        |pool| async move {
            test(Arc::new(
                postgres::PostgresNotices::with_pool(pool).await.unwrap(),
            ))
            .await;
        },
    )
    .await;
}

#[test]
fn quiet_hours_may_run_over_midnight_and_end_before_their_until() {
    let t = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
    let night = QuietHours {
        from: t(22, 0),
        until: t(7, 0),
    };
    assert!(night.contains(t(22, 0)) && night.contains(t(3, 15)) && night.contains(t(6, 59)));
    assert!(!night.contains(t(7, 0)) && !night.contains(t(12, 0)));
    let lunch = QuietHours {
        from: t(12, 0),
        until: t(13, 0),
    };
    assert!(lunch.contains(t(12, 30)) && !lunch.contains(t(13, 0)) && !lunch.contains(t(9, 0)));
}

#[test]
fn the_limits_a_person_sets_stay_within_what_they_may() {
    let set = NoticePrefs {
        per_hour: 500,
        important_per_hour: 50,
        time_zone: Some("Not/AZone".into()),
        ..NoticePrefs::default()
    }
    .clamped();
    assert_eq!(
        (set.per_hour, set.important_per_hour, set.time_zone),
        (MAX_PER_HOUR, MAX_IMPORTANT_PER_HOUR, None)
    );
    let low = NoticePrefs {
        per_hour: 2,
        important_per_hour: 0,
        time_zone: Some("Europe/London".into()),
        ..NoticePrefs::default()
    }
    .clamped();
    assert_eq!(
        (
            low.per_hour,
            low.important_per_hour,
            low.time_zone.as_deref()
        ),
        (2, 1, Some("Europe/London"))
    );
}

#[test]
fn the_first_open_or_dismiss_wins_and_seen_marks_only_the_untouched() {
    use Action as A;
    use State as S;
    assert_eq!(S::Unseen.after(A::Opened), Some(S::Opened));
    assert_eq!(S::Seen.after(A::Dismissed), Some(S::Dismissed));
    assert_eq!(S::Unseen.after(A::Seen), Some(S::Seen));
    assert_eq!(S::Opened.after(A::Dismissed), None);
    assert_eq!(S::Dismissed.after(A::Opened), None);
    assert_eq!(S::Seen.after(A::Seen), None);
}

#[tokio::test]
async fn a_key_sent_again_while_it_holds_is_one_notification() {
    each_store(|store| async move {
        let first = taken(
            store
                .admit(&new("p1", "sage", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(
            store
                .admit(&new("p1", "sage", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
            Admitted::Duplicate(first.id)
        );
        // Another agent's, or another person's, same key is its own.
        taken(
            store
                .admit(&new("p1", "scout", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        taken(
            store
                .admit(&new("p2", "sage", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        // Once the key no longer holds, it notifies again.
        let later = NewNotice {
            at: Utc::now() + NAMED_KEY_HOLDS + TimeDelta::minutes(1),
            ..new("p1", "sage", "prs", Importance::Normal)
        };
        assert_ne!(
            taken(store.admit(&later, LIMITS).await.unwrap()).id,
            first.id
        );
    })
    .await;
}

#[tokio::test]
async fn over_the_hourly_limit_one_is_held_and_an_important_one_counts_toward_both_limits() {
    each_store(|store| async move {
        let send = |key: &str, importance| new("p1", "sage", key, importance);
        let a = taken(
            store
                .admit(&send("a", Importance::Important), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(a.held, None);
        let b = taken(
            store
                .admit(&send("b", Importance::Important), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(b.held, Some(Held::Limited), "one important an hour");
        // A muted one never eats the quota.
        let muted = NewNotice {
            held: Some(Held::Muted),
            ..send("m", Importance::Normal)
        };
        assert_eq!(
            taken(store.admit(&muted, LIMITS).await.unwrap()).held,
            Some(Held::Muted)
        );
        // One held for the quiet hours was sent, so does.
        let quiet = NewNotice {
            held: Some(Held::Quiet),
            ..send("q", Importance::Normal)
        };
        assert_eq!(
            taken(store.admit(&quiet, LIMITS).await.unwrap()).held,
            Some(Held::Quiet)
        );
        let c = taken(
            store
                .admit(&send("c", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(c.held, None);
        let d = taken(
            store
                .admit(&send("d", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(
            d.held,
            Some(Held::Limited),
            "three an hour, the important one too"
        );
        assert_eq!(
            (d.title.as_str(), d.body.as_str(), &d.open),
            ("d landed", "", &None),
            "one held over the limit keeps its title alone"
        );
        // Quiet hours don't lift the limit, and a mute still says it is one.
        let quiet = NewNotice {
            held: Some(Held::Quiet),
            ..send("q2", Importance::Normal)
        };
        assert_eq!(
            taken(store.admit(&quiet, LIMITS).await.unwrap()).held,
            Some(Held::Limited)
        );
        let muted = NewNotice {
            held: Some(Held::Muted),
            ..send("m2", Importance::Normal)
        };
        assert_eq!(
            taken(store.admit(&muted, LIMITS).await.unwrap()).held,
            Some(Held::Muted)
        );
        // An hour on, the agent may notify again, and the one held over the
        // limit, which reached nobody, is no duplicate.
        let later = |key: &str, importance| NewNotice {
            at: Utc::now() + LIMIT_WINDOW + TimeDelta::minutes(1),
            ..send(key, importance)
        };
        assert_eq!(
            taken(
                store
                    .admit(&later("e", Importance::Important), LIMITS)
                    .await
                    .unwrap()
            )
            .held,
            None
        );
        let again = taken(
            store
                .admit(&later("d", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!((again.held, again.id == d.id), (None, false));
    })
    .await;
}

#[tokio::test]
async fn the_history_pages_newest_first_and_counts_only_what_waits() {
    each_store(|store| async move {
        let start = Utc::now() - TimeDelta::minutes(30);
        let mut sent = Vec::new();
        for (i, (agent, held, importance)) in [
            ("sage", None, Importance::Normal),
            ("scout", Some(Held::Quiet), Importance::Important),
            ("sage", Some(Held::Muted), Importance::Normal),
            ("sage", None, Importance::Important),
        ]
        .into_iter()
        .enumerate()
        {
            let notice = NewNotice {
                held,
                at: start + TimeDelta::minutes(i as i64),
                ..new("p1", agent, &format!("k{i}"), importance)
            };
            sent.push(taken(store.admit(&notice, LIMITS).await.unwrap()));
        }
        taken(
            store
                .admit(&new("p2", "sage", "theirs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        let page = |filter: Filter| {
            let store = Arc::clone(&store);
            async move {
                store
                    .list("p1", &filter)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|n| n.id)
                    .collect::<Vec<_>>()
            }
        };
        let all = Filter {
            limit: 10,
            ..Filter::default()
        };
        assert_eq!(
            page(all.clone()).await,
            sent.iter().rev().map(|n| n.id).collect::<Vec<_>>()
        );
        let first_two = page(Filter {
            limit: 2,
            ..all.clone()
        })
        .await;
        let rest = page(Filter {
            before: Some(Before {
                at: sent[2].created_at,
                id: sent[2].id,
            }),
            ..all.clone()
        })
        .await;
        assert_eq!(first_two, [sent[3].id, sent[2].id]);
        assert_eq!(rest, [sent[1].id, sent[0].id]);
        assert_eq!(
            page(Filter {
                agent: Some("scout".into()),
                ..all.clone()
            })
            .await,
            [sent[1].id]
        );
        assert_eq!(
            page(Filter {
                show: Show::Held,
                ..all.clone()
            })
            .await,
            [sent[2].id, sent[1].id]
        );
        assert_eq!(
            page(Filter {
                show: Show::Important,
                ..all.clone()
            })
            .await,
            [sent[3].id, sent[1].id]
        );
        assert_eq!(
            page(Filter {
                show: Show::Unseen,
                ..all.clone()
            })
            .await,
            [sent[3].id, sent[1].id, sent[0].id],
            "a muted one waits for nobody"
        );
        assert_eq!(store.unseen("p1", None).await.unwrap(), 3);
        assert_eq!(store.unseen("p1", Some("scout")).await.unwrap(), 1);
        assert_eq!(
            store
                .seen_all("p1", Some("scout"), Utc::now())
                .await
                .unwrap(),
            1
        );
        assert_eq!(store.unseen("p1", None).await.unwrap(), 2);
        assert_eq!(store.unseen("p2", None).await.unwrap(), 1);
    })
    .await;
}

#[tokio::test]
async fn only_its_person_acts_on_a_notification_and_the_first_action_holds() {
    each_store(|store| async move {
        let sent = taken(
            store
                .admit(&new("p1", "sage", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(
            store
                .act("p2", sent.id, Action::Dismissed, None, Utc::now())
                .await
                .unwrap(),
            None
        );
        let (opened, moved) = store
            .act(
                "p1",
                sent.id,
                Action::Opened,
                Some("Studio Mac"),
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(moved);
        assert_eq!(
            (opened.state, opened.acted_on.as_deref()),
            (State::Opened, Some("Studio Mac"))
        );
        let (still, moved) = store
            .act("p1", sent.id, Action::Dismissed, Some("Laptop"), Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert!(!moved);
        assert_eq!(
            (still.state, still.acted_on.as_deref()),
            (State::Opened, Some("Studio Mac"))
        );
        assert_eq!(store.states("p1", &[sent.id]).await.unwrap(), [still]);
        assert!(store.states("p2", &[sent.id]).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_needs_you_popup_is_kept_with_its_item_until_someone_acts_on_it() {
    each_store(|store| async move {
        let item = uuid::Uuid::new_v4();
        let popped = taken(
            store
                .admit(
                    &NewNotice {
                        item: Some(item),
                        exempt: true,
                        ..new("p1", "desk", "needs:1", Importance::Important)
                    },
                    LIMITS,
                )
                .await
                .unwrap(),
        );
        assert_eq!((popped.kind, popped.item), (Kind::NeedsYou, Some(item)));
        assert!(!popped.counted(), "never eats the boss's hourly limit");
        let plain = taken(
            store
                .admit(&new("p1", "desk", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(plain.kind, Kind::Notification);
        assert_eq!(store.open_items("p1").await.unwrap(), [(popped.id, item)]);
        assert!(store.open_items("p2").await.unwrap().is_empty());
        let listed = store
            .list(
                "p1",
                &Filter {
                    kind: Some(Kind::NeedsYou),
                    limit: 10,
                    ..Filter::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            listed.iter().map(|n| n.item).collect::<Vec<_>>(),
            [Some(item)]
        );
        store
            .act("p1", popped.id, Action::Dismissed, Some("Desk"), Utc::now())
            .await
            .unwrap();
        assert!(store.open_items("p1").await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_withdrawn_notification_can_be_sent_again_and_its_place_is_kept() {
    each_store(|store| async move {
        let sent = taken(
            store
                .admit(&new("p1", "sage", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        store.placed(sent.id, "s-1", "m-1").await.unwrap();
        let [placed] = store
            .states("p1", &[sent.id])
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            (placed.session_id.as_deref(), placed.message_id.as_deref()),
            (Some("s-1"), Some("m-1"))
        );
        store.withdraw("p1", sent.id).await.unwrap();
        assert!(store.states("p1", &[sent.id]).await.unwrap().is_empty());
        taken(
            store
                .admit(&new("p1", "sage", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
    })
    .await;
}

#[tokio::test]
async fn settings_are_each_persons_for_each_agent_with_defaults_unsaid() {
    each_store(|store| async move {
        assert_eq!(
            store.prefs("p1", "sage").await.unwrap(),
            NoticePrefs::default()
        );
        let set = NoticePrefs {
            muted: true,
            slack_copy: true,
            quiet: Some(QuietHours {
                from: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
                until: NaiveTime::from_hms_opt(7, 0, 0).unwrap(),
            }),
            quiet_important_through: true,
            per_hour: 99,
            time_zone: Some("Europe/London".into()),
            ..NoticePrefs::default()
        };
        store.set_prefs("p1", "sage", &set).await.unwrap();
        assert_eq!(store.prefs("p1", "sage").await.unwrap(), set.clamped());
        assert_eq!(
            store.prefs("p2", "sage").await.unwrap(),
            NoticePrefs::default()
        );
        assert_eq!(
            store.prefs("p1", "scout").await.unwrap(),
            NoticePrefs::default()
        );
    })
    .await;
}

#[tokio::test]
async fn old_notifications_and_spent_keys_are_pruned() {
    each_store(|store| async move {
        let old = NewNotice {
            at: Utc::now() - KEPT - TimeDelta::hours(1),
            ..new("p1", "sage", "old", Importance::Normal)
        };
        let old = taken(store.admit(&old, LIMITS).await.unwrap());
        let fresh = taken(
            store
                .admit(&new("p1", "sage", "fresh", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(store.prune(Utc::now()).await.unwrap(), 1);
        assert!(store.states("p1", &[old.id]).await.unwrap().is_empty());
        assert_eq!(store.states("p1", &[fresh.id]).await.unwrap().len(), 1);
        assert_eq!(
            store
                .admit(&new("p1", "sage", "fresh", Importance::Normal), LIMITS)
                .await
                .unwrap(),
            Admitted::Duplicate(fresh.id),
            "a key that still holds is kept"
        );
    })
    .await;
}

#[tokio::test]
async fn a_merge_moves_a_persons_notifications_and_a_delete_forgets_them() {
    each_store(|store| async move {
        taken(
            store
                .admit(&new("old", "sage", "a", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        let theirs = NoticePrefs {
            muted: true,
            ..NoticePrefs::default()
        };
        let kept = NoticePrefs {
            slack_copy: true,
            ..NoticePrefs::default()
        };
        store.set_prefs("old", "sage", &theirs).await.unwrap();
        store.set_prefs("old", "scout", &theirs).await.unwrap();
        store.set_prefs("new", "sage", &kept).await.unwrap();
        assert_eq!(store.held("old").await.unwrap(), 3);
        store.reassign("old", "new").await.unwrap();
        assert_eq!(store.held("old").await.unwrap(), 0);
        assert_eq!(store.prefs("new", "sage").await.unwrap(), kept);
        assert_eq!(store.prefs("new", "scout").await.unwrap(), theirs);
        let mut people = store.people().await.unwrap();
        people.sort();
        assert_eq!(people, [("new".to_string(), 3)]);
        store.forget("new").await.unwrap();
        assert!(store.people().await.unwrap().is_empty());
    })
    .await;
}

/// DW-1311: what works on all there is at once isn't held to the limit a
/// boss's turn needs of the rest.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pruning_merging_and_forgetting_outlast_the_statement_limit() {
    let within = std::time::Duration::from_millis(500);
    workforce_postgres::test_support::with_test_pool(
        |config| postgres::PostgresNotices::build_pool_within(config, within),
        |pool| async move {
            let store = postgres::PostgresNotices::with_pool(pool.clone())
                .await
                .unwrap();
            let sent = new("old", "sage", "a", Importance::Normal);
            taken(store.admit(&sent, LIMITS).await.unwrap());
            pool.get()
                .await
                .unwrap()
                .batch_execute(
                    "CREATE FUNCTION public.slow() RETURNS trigger LANGUAGE plpgsql AS \
                     $$ BEGIN PERFORM pg_sleep(1); RETURN NULL; END $$; \
                     CREATE TRIGGER slow AFTER UPDATE OR DELETE ON notices.notices \
                     FOR EACH STATEMENT EXECUTE FUNCTION public.slow()",
                )
                .await
                .unwrap();
            assert_eq!(store.prune(Utc::now()).await.unwrap(), 0);
            store.reassign("old", "new").await.unwrap();
            let conn = pool.get().await.unwrap();
            conn.batch_execute(
                "ALTER TABLE notices.notices RENAME TO kept; \
                 CREATE VIEW notices.notices AS \
                 WITH slow AS MATERIALIZED (SELECT pg_sleep(1)) \
                 SELECT k.* FROM notices.kept k, slow",
            )
            .await
            .unwrap();
            let count = "SELECT count(*) FROM notices WHERE owner = 'new'";
            assert!(conn.query_one(count, &[]).await.is_err(), "slow enough");
            assert_eq!(store.held("new").await.unwrap(), 1);
            let people = store.people().await.unwrap();
            assert_eq!(people, [("new".to_string(), 1)]);
            conn.batch_execute(
                "DROP VIEW notices.notices; ALTER TABLE notices.kept RENAME TO notices",
            )
            .await
            .unwrap();
            store.forget("new").await.unwrap();
            assert_eq!(store.held("new").await.unwrap(), 0);
        },
    )
    .await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn two_replicas_sending_one_key_at_once_notify_once_and_keep_the_limit() {
    workforce_postgres::test_support::with_test_pool(
        postgres::PostgresNotices::build_pool,
        |pool| async move {
            let a = Arc::new(
                postgres::PostgresNotices::with_pool(pool.clone())
                    .await
                    .unwrap(),
            );
            let b = Arc::new(postgres::PostgresNotices::with_pool(pool).await.unwrap());
            let sends = (0..8).map(|i| {
                let store = if i % 2 == 0 {
                    Arc::clone(&a)
                } else {
                    Arc::clone(&b)
                };
                async move {
                    store
                        .admit(&new("p1", "sage", "prs", Importance::Normal), LIMITS)
                        .await
                }
            });
            let admitted: Vec<Admitted> = futures::future::try_join_all(sends).await.unwrap();
            let taken: Vec<Uuid> = admitted
                .iter()
                .filter_map(|a| match a {
                    Admitted::Taken(n) => Some(n.id),
                    Admitted::Duplicate(_) => None,
                })
                .collect();
            assert_eq!(taken.len(), 1);
            assert!(admitted
                .iter()
                .all(|a| matches!(a, Admitted::Duplicate(id) if *id == taken[0])
                    || matches!(a, Admitted::Taken(_))));

            let sends = (0..10).map(|i| {
                let store = if i % 2 == 0 {
                    Arc::clone(&a)
                } else {
                    Arc::clone(&b)
                };
                async move {
                    store
                        .admit(
                            &new("p1", "sage", &format!("k{i}"), Importance::Normal),
                            LIMITS,
                        )
                        .await
                }
            });
            let delivered = futures::future::try_join_all(sends)
                .await
                .unwrap()
                .into_iter()
                .filter(|a| matches!(a, Admitted::Taken(n) if n.held.is_none()))
                .count();
            assert_eq!(
                delivered,
                LIMITS.per_hour as usize - 1,
                "the first counts too"
            );
        },
    )
    .await;
}

/// The ids of what `filter` lists of p1's.
async fn ids(store: &dyn NoticeStore, filter: &Filter) -> Vec<uuid::Uuid> {
    store
        .list("p1", filter)
        .await
        .unwrap()
        .iter()
        .map(|n| n.id)
        .collect()
}

#[test]
fn a_reminder_keeps_its_first_line_as_its_title_and_the_rest_as_its_body() {
    let at = Utc::now();
    let r = Notice::reminder("p1", "sage", "  Stand-up\nRoom 4, bring the notes\n", at);
    assert_eq!(
        (
            r.kind,
            r.title.as_str(),
            r.body.as_str(),
            r.state,
            r.created_at
        ),
        (
            Kind::Reminder,
            "Stand-up",
            "Room 4, bring the notes",
            State::Unseen,
            at
        )
    );
    let long = Notice::reminder("p1", "sage", &"t".repeat(TITLE_MAX + 5), at);
    assert_eq!(
        (long.title.chars().count(), long.body.as_str()),
        (TITLE_MAX, "")
    );
    assert!(
        r.unseen() && !r.counted(),
        "a reminder waits, and is no agent's notification"
    );
}

#[tokio::test]
async fn a_reminder_is_kept_beside_the_notifications_and_never_eats_the_agents_limit() {
    each_store(|store| async move {
        let fired = Notice::reminder("p1", "sage", "Stand-up", Utc::now());
        for _ in 0..LIMITS.per_hour {
            store
                .record(&Notice::reminder(
                    "p1",
                    "sage",
                    "Water the plants",
                    Utc::now(),
                ))
                .await
                .unwrap();
        }
        store.record(&fired).await.unwrap();
        store.placed(fired.id, "s1", "m1").await.unwrap();
        store
            .record(&Notice {
                title: "made again".into(),
                ..fired.clone()
            })
            .await
            .unwrap();
        let sent = taken(
            store
                .admit(&new("p1", "sage", "prs", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        assert_eq!(sent.held, None, "reminders count toward no limit");
        let page = |kind| Filter {
            agent: Some("sage".into()),
            kind,
            limit: 50,
            ..Filter::default()
        };
        let all = store.list("p1", &page(None)).await.unwrap();
        assert_eq!(all.len(), LIMITS.per_hour as usize + 2);
        assert_eq!(all[0].id, sent.id, "newest first");
        let reminders = store.list("p1", &page(Some(Kind::Reminder))).await.unwrap();
        let kept = reminders.iter().find(|n| n.id == fired.id).unwrap();
        assert_eq!(
            (kept.kind, kept.title.as_str(), kept.message_id.as_deref()),
            (Kind::Reminder, "Stand-up", Some("m1")),
            "a firing made again keeps its first row"
        );
        assert!(reminders.iter().all(|n| n.kind == Kind::Reminder));
        assert_eq!(
            store
                .list("p1", &page(Some(Kind::Notification)))
                .await
                .unwrap()
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            [sent.id]
        );
        assert_eq!(
            store.unseen("p1", Some("sage")).await.unwrap(),
            u64::from(LIMITS.per_hour) + 2
        );
        assert!(store.list("p2", &page(None)).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn one_deleted_from_history_is_gone_there_but_the_agent_still_sees_and_counts_it() {
    each_store(|store| async move {
        let send = |key: &str| new("p1", "sage", key, Importance::Normal);
        let a = taken(store.admit(&send("a"), LIMITS).await.unwrap());
        let b = taken(store.admit(&send("b"), LIMITS).await.unwrap());
        let theirs = taken(
            store
                .admit(&new("p2", "sage", "a", Importance::Normal), LIMITS)
                .await
                .unwrap(),
        );
        let at = Utc::now();
        assert!(
            !store.remove("p1", theirs.id, at).await.unwrap(),
            "only their own"
        );
        assert!(store.remove("p1", a.id, at).await.unwrap());
        assert!(!store.remove("p1", a.id, at).await.unwrap(), "once");
        let history = Filter {
            limit: 50,
            ..Filter::default()
        };
        assert_eq!(ids(store.as_ref(), &history).await, [b.id]);
        assert_eq!(store.unseen("p1", None).await.unwrap(), 1);
        assert!(store.states("p1", &[a.id]).await.unwrap().is_empty());
        assert_eq!(
            store
                .act("p1", a.id, Action::Opened, None, at)
                .await
                .unwrap(),
            None
        );
        let agents = Filter {
            agent: Some("sage".into()),
            removed: true,
            limit: 50,
            ..Filter::default()
        };
        assert_eq!(store.list("p1", &agents).await.unwrap().len(), 2);
        assert_eq!(
            store.admit(&send("a"), LIMITS).await.unwrap(),
            Admitted::Duplicate(a.id),
            "its key still holds"
        );
        let c = taken(store.admit(&send("c"), LIMITS).await.unwrap());
        assert_eq!(c.held, None);
        assert_eq!(
            taken(store.admit(&send("d"), LIMITS).await.unwrap()).held,
            Some(Held::Limited),
            "the deleted one still counts toward the limit"
        );

        store
            .record(&Notice::reminder("p1", "scout", "Stand-up", at))
            .await
            .unwrap();
        assert_eq!(store.remove_all("p1", Some("sage"), at).await.unwrap(), 3);
        assert_eq!(
            store
                .list("p1", &history)
                .await
                .unwrap()
                .iter()
                .map(|n| n.agent_id.as_str())
                .collect::<Vec<_>>(),
            ["scout"]
        );
        assert_eq!(store.remove_all("p1", None, at).await.unwrap(), 1);
        assert!(ids(store.as_ref(), &history).await.is_empty());
        assert_eq!(store.seen_all("p1", None, at).await.unwrap(), 0);
        assert_eq!(store.unseen("p2", None).await.unwrap(), 1, "theirs stays");
    })
    .await;
}
