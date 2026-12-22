//! Needs you follows up by itself (DW-972, PR 2): a question left waiting
//! is nudged once a step with only one live popup, however many hubs look;
//! the morning roundup comes once a day; and where the list looks decides
//! what is listed and what pops up.

use super::*;
use chrono::{Duration, Timelike, Utc};
use workforce_common::oversight::Route;
use workforce_desk::crew::ItemRefused;
use workforce_desk::needs_you::{NeedsFrom, SourceChange};
use workforce_desk::open_item::{NewItem, OpenItem, OpenKind};

const WATCH: &str = "[oversight]\nenabled = true\nlevel = \"watch\"\n";

async fn notices() -> Arc<dyn crate::notices::NoticeStore> {
    crate::notices::install(&Default::default()).await.unwrap()
}

/// The popups of item `id` nobody has acted on.
async fn popups(id: uuid::Uuid) -> usize {
    notices()
        .await
        .open_items(PERSON)
        .await
        .unwrap()
        .iter()
        .filter(|(_, item)| *item == id)
        .count()
}

/// A session of `dir` asks `text` on Desk's line: its item, once its card
/// is in the boss's DM.
async fn session_asks(d: &Desk, dir: &std::path::Path, text: &str) -> OpenItem {
    let s = new_session(d, dir, "acme-web").await;
    let asked = d
        .line_call(
            s.id,
            "ask",
            &json!({"to": "desk", "text": text, "wait_seconds": 60}),
            Some(std::time::Duration::from_millis(10)),
        )
        .await
        .unwrap();
    let ask: uuid::Uuid = serde_json::from_value(asked["id"].clone()).unwrap();
    let item = eventually("its item", async || {
        d.store().item_of_line(ask).await.unwrap()
    })
    .await;
    eventually("its card in the DM", async || {
        d.store()
            .open_item(item.id)
            .await
            .unwrap()
            .filter(|i| i.anchor.is_some())
    })
    .await
}

/// Keeps what comes `from` out of the person's Needs you list, so it is
/// followed up as before Needs you: restated and reminded in the DM.
pub(super) async fn outside_needs_you(crew: &CrewHub, from: NeedsFrom) {
    crew.needs_source_set(
        from,
        SourceChange {
            enabled: Some(false),
            ..SourceChange::default()
        },
    )
    .await
    .unwrap();
}

async fn item(d: &Desk, id: uuid::Uuid) -> OpenItem {
    d.store().open_item(id).await.unwrap().unwrap()
}

fn near(at: Option<chrono::DateTime<Utc>>, after: Duration) -> bool {
    at.is_some_and(|at| (at - Utc::now() - after).num_minutes().abs() <= 1)
}

/// A blocking question is planned an hour out by the minute's look; once
/// due, looks racing each other nudge it once, settling its first popup so
/// one stays live; the next comes two hours on; a stale step
/// changes nothing; and the update's restatements say nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_left_waiting_is_nudged_once_a_step_with_one_live_popup() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", WATCH, &[]).await;
        let asked = session_asks(&d, dir.path(), "May I rotate the signing key?").await;
        eventually("its popup", async || {
            (popups(asked.id).await == 1).then_some(())
        })
        .await;

        let planned = eventually("its first nudge planned", async || {
            Some(item(&d, asked.id).await).filter(|i| i.next_nudge_at.is_some())
        })
        .await;
        assert!(near(planned.next_nudge_at, Duration::hours(1)));
        assert_eq!(planned.nudges, 0);

        let due = d
            .store()
            .item_nudged(
                asked.id,
                0,
                false,
                Some(Utc::now() - Duration::minutes(1)),
                Utc::now(),
            )
            .await
            .unwrap();
        assert!(due, "{:?}", item(&d, asked.id).await);
        eventually("its nudge", async || {
            Some(item(&d, asked.id).await).filter(|i| i.nudges > 0)
        })
        .await;
        let items = d.store().items_not_closed(None).await.unwrap();
        let sources = crew.needs_sources_now().await;
        let (a, b) = tokio::join!(
            crew.nudge_needs(&items, &sources),
            crew.nudge_needs(&items, &sources)
        );
        assert_eq!(a + b, 0, "not due again yet");
        assert_eq!(popups(asked.id).await, 1, "one live popup");
        let nudged = item(&d, asked.id).await;
        assert_eq!(nudged.nudges, 1, "nudged once");
        assert!(near(nudged.next_nudge_at, Duration::hours(2)));
        assert!(
            !d.store()
                .item_nudged(asked.id, 0, true, None, Utc::now())
                .await
                .unwrap(),
            "a stale step changes nothing"
        );

        let (_, o) = crew.overseer_named("desk").unwrap();
        let o = workforce_common::oversight::Oversight {
            wake: workforce_common::oversight::Wake {
                remind_minutes: 1,
                ..o.wake
            },
            ..o
        };
        assert!(crew
            .due_again(&[nudged], &o, &sources, Utc::now() + Duration::days(2))
            .is_empty());
    })
    .await;
}

/// Sessions at list only pop nothing up and are never nudged; turned off,
/// their questions still reach the DM but aren't listed; and a part a
/// source doesn't take is refused in words, changing nothing.
#[tokio::test(flavor = "multi_thread")]
async fn where_needs_you_looks_decides_what_is_listed_and_what_pops_up() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", WATCH, &[]).await;
        let quiet = crew
            .needs_source_set(
                NeedsFrom::Sessions,
                SourceChange {
                    loudness: Some(Route::Ask),
                    ..SourceChange::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(quiet.loudness, Route::Ask);
        let asked = session_asks(&d, dir.path(), "May I drop the legacy table?").await;
        assert!(asked.needs.is_some());
        assert_eq!(popups(asked.id).await, 0, "list only");
        let items = d.store().items_not_closed(None).await.unwrap();
        crew.nudge_needs(&items, &crew.needs_sources_now().await)
            .await;
        assert_eq!(item(&d, asked.id).await.next_nudge_at, None);

        crew.needs_source_set(
            NeedsFrom::Sessions,
            SourceChange {
                enabled: Some(false),
                ..SourceChange::default()
            },
        )
        .await
        .unwrap();
        let off = session_asks(&d, dir.path(), "May I rename the bucket?").await;
        assert_eq!(off.needs, None, "not listed");
        let listed = crew.needs_listed().await.unwrap();
        assert!(listed.iter().any(|n| n.id == asked.id));
        assert!(!listed.iter().any(|n| n.id == off.id));
        let (_, o) = crew.overseer_named("desk").unwrap();
        let o = workforce_common::oversight::Oversight {
            wake: workforce_common::oversight::Wake {
                remind_minutes: 1,
                ..o.wake
            },
            ..o
        };
        let still = [item(&d, asked.id).await, item(&d, off.id).await];
        assert_eq!(
            crew.due_again(
                &still,
                &o,
                &crew.needs_sources_now().await,
                Utc::now() + Duration::days(2)
            )
            .len(),
            2,
            "with the source off, both are restated in the DM as before"
        );

        assert_eq!(
            crew.needs_source_set(
                NeedsFrom::Sessions,
                SourceChange {
                    boards: Some(vec!["Ops".into()]),
                    ..SourceChange::default()
                },
            )
            .await,
            Err(ItemRefused::Cant(
                "Not changed: Boards are for tickets only.".into()
            ))
        );
        let sessions = crew.needs_sources().await.unwrap();
        assert!(!sessions[0].enabled && sessions[0].scope.boards.is_empty());
    })
    .await;
}

/// Snoozing or waking an item plans its reminders again; one that wakes
/// in the quiet hours keeps its snooze until the step that pops it.
#[tokio::test(flavor = "multi_thread")]
async fn a_snooze_waking_in_the_quiet_hours_still_pops_once_they_end() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, _crew, d, _llm) = overseeing(dir.path(), pool, "ok", WATCH, &[]).await;
        let asked = session_asks(&d, dir.path(), "May I purge the old builds?").await;
        let store = d.store();
        let snoozed = store
            .item_snooze(asked.id, Some(Utc::now() + Duration::days(1)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snoozed.next_nudge_at, None, "planned again from its wake");
        let woke_at = Utc::now() - Duration::minutes(1);
        store.item_snooze(asked.id, Some(woke_at)).await.unwrap();
        let n = item(&d, asked.id).await.nudges;
        let quiet_end = Utc::now() + Duration::hours(1);
        assert!(store
            .item_nudged(asked.id, n, false, Some(quiet_end), Utc::now())
            .await
            .unwrap());
        assert!(
            item(&d, asked.id).await.snoozed_until.is_some(),
            "its wake still waits for the quiet hours' end"
        );
        assert!(store
            .item_nudged(asked.id, n, true, None, Utc::now())
            .await
            .unwrap());
        let popped = item(&d, asked.id).await;
        assert_eq!((popped.snoozed_until, popped.nudges), (None, n + 1));
    })
    .await;
}

/// At its time, the morning roundup is posted once however many hubs look
/// every minute, listing what waits with its ids, and not again that day.
#[tokio::test(flavor = "multi_thread")]
async fn the_morning_roundup_comes_once_a_day_across_hubs() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (mine, other) = (
            desk(pool.clone(), one.path()).await,
            desk(pool, two.path()).await,
        );
        let local = Utc::now().with_timezone(&mine.timezone());
        let at = format!(
            "{WATCH}[oversight.updates]\nneeds_you_roundup = \"{:02}:{:02}\"\n",
            local.hour(),
            local.minute()
        );
        // Waiting before either hub looks, so the first to take the day has
        // it to say.
        let asked = mine
            .store()
            .item_open(&NewItem {
                holding_up: Some("A session waits.".into()),
                ..NewItem::ask("desk", OpenKind::Ask, None, "May I rotate the signing key?")
            })
            .await
            .unwrap()
            .item()
            .clone();
        let (overseer, crew, d, _llm) = overseeing_on(one.path(), mine, "ok", &at, &[], FAST).await;
        let (overseer2, crew2, _, _llm2) =
            overseeing_on(two.path(), other, "ok", &at, &[], FAST).await;
        // Replicas share their sessions, where the hub learns who the person
        // is; these two keep their own, so each has the person's DM.
        for o in [&overseer, &overseer2] {
            o.sessions
                .get_or_create(DESK_CHANNEL, PERSON, o.agent_id.as_str())
                .unwrap();
        }
        // Whichever hub takes the day posts it, in its own boss's DM.
        let roundups = || {
            [&overseer, &overseer2]
                .into_iter()
                .flat_map(|o| super::items::dm_posts(o, "**Good morning."))
                .collect::<Vec<_>>()
        };
        eventually("the roundup", async || {
            (!roundups().is_empty()).then_some(())
        })
        .await;
        let sources = crew.needs_sources_now().await;
        let (a, b) = tokio::join!(crew.roundup_needs(&sources), crew2.roundup_needs(&sources));
        assert_eq!(a + b, 0, "once a day");
        let posted = roundups();
        assert_eq!(posted.len(), 1);
        assert!(
            posted[0].content.starts_with(
                "**Good morning. 1 thing needs you today, and it is holding up work.**"
            ),
            "{}",
            posted[0].content
        );
        let extras = d.store().extras(&[posted[0].id.clone()]).await.unwrap();
        assert_eq!(extras[&posted[0].id].needs_list, vec![asked.id]);
    })
    .await;
}

/// The boss changes where Needs you looks on the person's word, answering
/// with every source in words; a refused change keeps nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_boss_changes_where_needs_you_looks_on_the_persons_word() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, _llm) = overseeing(dir.path(), pool, "ok", WATCH, &[]).await;
        let tool =
            super::super::tools::CrewTool::for_level(&crew, "desk", &Default::default(), false)
                .into_iter()
                .find(|t| workforce_agent::tools::Tool::name(t) == super::super::cadence_tool::NAME)
                .expect("the cadence tool");
        let dm = overseer
            .sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .unwrap();
        crew.person_turns
            .lock()
            .insert(dm.id.clone(), "stop making items from email".into());
        let run = |input: Value| {
            let (tool, sid) = (&tool, dm.id.clone());
            async move {
                workforce_agent::runner::CURRENT_SESSION_ID
                    .scope(sid, workforce_agent::tools::Tool::execute(tool, input))
                    .await
                    .unwrap()
            }
        };

        let r = run(json!({ "needs_you_from": { "email": { "enabled": false } } })).await;
        assert!(r.success, "{:?}", r.error);
        assert!(r.output.to_string().contains("email (off)"), "{}", r.output);
        let r = run(json!({
            "needs_you_from": {
                "slack": { "dms": true, "mentions": false, "people": ["Ann"] },
                "sessions": { "boards": ["Ops"] }
            }
        }))
        .await;
        assert!(!r.success);
        let sources = crew.needs_sources().await.unwrap();
        assert!(!sources[2].enabled);
        assert!(
            sources[3].scope.mentions,
            "nothing kept of a refused change"
        );
    })
    .await;
}

/// Told only where Needs you looks, a boss that runs as one conversation
/// keeps that alone: its update settings are neither written nor changed.
#[tokio::test(flavor = "multi_thread")]
async fn only_where_needs_you_looks_leaves_the_update_settings_alone() {
    super::conversing::with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, _llm) = overseeing_conversing(
            dir.path(),
            pool,
            &super::conversing::conversing("watch", "nudge = true"),
            store,
        )
        .await;
        let path = overseer
            .workspace
            .join(workforce_common::config_files::WORKSPACE_CONFIG);
        let before = std::fs::read_to_string(&path).unwrap();
        let (service, oversight) = crew.overseer_named("desk").unwrap();
        let b = super::super::tools::Bound {
            seen: crew.desk.seen_by(&oversight.scope),
            service,
            oversight,
            turn: workforce_desk::crew::Turn::Main,
        };
        let said = crew
            .updates_changed(
                &b,
                None,
                &json!({ "needs_you_from": { "slack": { "mentions": false, "people": ["Ann"] } } }),
                crate::boss::store::SetBy::Chat,
            )
            .await
            .unwrap();
        assert!(said.to_string().contains("from Ann"), "{said}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let slack = &crew.needs_sources().await.unwrap()[3];
        assert_eq!(
            (slack.scope.mentions, slack.scope.people.clone()),
            (false, vec!["Ann".to_string()])
        );
    })
    .await;
}
