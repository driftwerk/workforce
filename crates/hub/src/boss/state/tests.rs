use std::sync::Arc;

use chrono::TimeZone;

use uuid::Uuid;

use super::*;
use crate::boss::store::{MemoryBossStore, Pause};
use crate::boss::store::{NewNotice, NoticeKind};
use crate::boss::BossKey;

const LONDON: Tz = chrono_tz::Europe::London;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 11, 9, 0, 0).unwrap()
}

fn conversation(pause: Option<(PauseWhy, Option<DateTime<Utc>>)>) -> Conversation {
    Conversation {
        id: Uuid::new_v4(),
        key: BossKey::main("desk", "kingsley"),
        created_at: now(),
        turns: 3,
        pause: pause.map(|(why, until)| Pause {
            why,
            at: now(),
            until,
        }),
        beneath: None,
        go_on_until: None,
        failures: 0,
        last_failure: None,
        reseed: false,
        imported_at: None,
        child: None,
    }
}

/// DW-979: the banner offers Resume on each pause the person's Resume
/// lifts, and none on one a setting holds or while nothing is paused.
#[test]
fn the_banner_offers_resume_only_where_it_lifts_the_pause() {
    for (why, resumable) in [
        (Some(PauseWhy::Runaway), true),
        (Some(PauseWhy::Limit), true),
        (Some(PauseWhy::Stop), true),
        (Some(PauseWhy::Channels), false),
        (Some(PauseWhy::GlobalStop), false),
        (None, false),
    ] {
        let shown = standing(
            &conversation(why.map(|w| (w, None))),
            Tally::default(),
            now(),
            LONDON,
        );
        assert_eq!(shown.resumable, resumable, "{why:?}");
    }
    let runaway = standing(
        &conversation(Some((PauseWhy::Runaway, None))),
        Tally::default(),
        now(),
        LONDON,
    );
    assert!(runaway.said.contains("or resume"), "{}", runaway.said);
}

#[test]
fn a_turn_with_notices_in_hand_is_running_and_none_is_waiting_on_what_it_holds() {
    let c = conversation(None);
    let running = standing(
        &c,
        Tally {
            given: 2,
            ..Tally::default()
        },
        now(),
        LONDON,
    );
    assert_eq!(
        (running.doing, running.said.as_str()),
        (Doing::Running, "Working.")
    );

    let idle = standing(&c, Tally::default(), now(), LONDON);
    assert_eq!(
        (idle.doing, idle.said.as_str()),
        (Doing::Waiting, "Nothing to do right now.")
    );

    let on = standing(
        &c,
        Tally {
            open_work: 3,
            open_watches: 1,
            ..Tally::default()
        },
        now(),
        LONDON,
    );
    assert_eq!(on.said, "Waiting on 1 watch and 3 open items.");
    assert_eq!((on.open_work, on.open_watches), (3, 1));

    let woken = standing(
        &c,
        Tally {
            pending: 1,
            ..Tally::default()
        },
        now(),
        LONDON,
    );
    assert_eq!(woken.said, "Starting on what came in.");
}

#[test]
fn a_pause_says_why_and_when_it_lifts_in_the_persons_time() {
    let reset = Utc.with_ymd_and_hms(2026, 12, 12, 14, 30, 0).unwrap();
    let plan = standing(
        &conversation(Some((PauseWhy::Plan, Some(reset)))),
        Tally {
            given: 1,
            ..Tally::default()
        },
        now(),
        LONDON,
    );
    assert_eq!(
        plan.doing,
        Doing::Paused,
        "a pause outranks notices in hand"
    );
    let paused = plan.paused.as_ref().unwrap();
    assert_eq!((paused.why, paused.until), ("plan", Some(reset)));
    assert_eq!(
        plan.said,
        "Paused: every login your plan could use is at its limit; nobody is steering your sessions. Back at Sat 14:30, or as soon as any login or provider can serve me.",
    );

    let stop = standing(
        &conversation(Some((PauseWhy::Stop, None))),
        Tally::default(),
        now(),
        LONDON,
    );
    assert!(
        stop.said.starts_with("Paused: you stopped me."),
        "{}",
        stop.said
    );

    let mut failing = conversation(Some((
        PauseWhy::Failing,
        Some(now() + chrono::Duration::minutes(10)),
    )));
    failing.failures = 3;
    failing.last_failure = Some("spawn /Users/kim/.local/bin/claude failed: exit status 1".into());
    let failing = standing(&failing, Tally::default(), now(), LONDON);
    assert_eq!(
        failing.said, "I'm failing to run (3 in a row). Trying again at 09:10.",
        "never the raw error, its paths or what it holds"
    );
    let json = serde_json::to_value(&failing).unwrap();
    assert_eq!(json["paused"]["why"], "failing");
    assert_eq!(json["resumable"], true);
    assert_eq!(json["scope"], "main");
    assert!(json.get("id").is_none(), "no id is said: {json}");
}

#[test]
fn only_a_person_signed_in_reads_conversations_and_only_their_own() {
    let as_identity = CallerContext {
        identity_id: Some("id-1".into()),
        device_id: Some("dev-1".into()),
        ..CallerContext::default()
    };
    assert_eq!(person_of(as_identity), Ok("id-1".into()));
    let as_device = CallerContext {
        device_id: Some("dev-1".into()),
        ..CallerContext::default()
    };
    assert_eq!(person_of(as_device), Ok("dev-1".into()));
    let hub_token = CallerContext {
        is_admin: true,
        ..CallerContext::default()
    };
    assert_eq!(person_of(hub_token), Err(StatusCode::UNAUTHORIZED));
    let dead = CallerContext {
        identity_id: Some("id-1".into()),
        auth_failure: Some(AuthFailure::InvalidCredentials),
        ..CallerContext::default()
    };
    assert_eq!(person_of(dead), Err(StatusCode::UNAUTHORIZED));
    let unknown = CallerContext {
        auth_failure: Some(AuthFailure::StoreError),
        ..CallerContext::default()
    };
    assert_eq!(person_of(unknown), Err(StatusCode::SERVICE_UNAVAILABLE));
}

#[tokio::test]
async fn a_person_reads_their_own_conversations_with_that_boss_and_none_set_aside() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let ensure = |agent: &str, person: &str, scope: &str| {
        let bosses = bosses.clone();
        let key = BossKey {
            agent: agent.into(),
            person: person.into(),
            scope: scope.into(),
        };
        async move { bosses.store.ensure(Uuid::new_v4(), &key).await.unwrap() }
    };
    let main = ensure("desk", "kingsley", BossKey::MAIN).await;
    let group = ensure("desk", "kingsley", "acme").await;
    ensure(
        "desk",
        "kingsley",
        &format!("old{}1", conversation::SET_ASIDE),
    )
    .await;
    ensure("lattice", "kingsley", BossKey::MAIN).await;
    ensure("desk", "sam", BossKey::MAIN).await;
    bosses
        .store
        .record(&NewNotice {
            conversation: main.id,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: "dm:1".into(),
            text: "hello".into(),
            at: now(),
            digest: None,
        })
        .await
        .unwrap();

    let read: Vec<Uuid> = theirs(&bosses, "kingsley", "desk", None)
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(read, [main.id, group.id]);
    assert!(theirs(&bosses, "nobody", "desk", None)
        .await
        .unwrap()
        .is_empty());
    let acme: Vec<Uuid> = theirs(&bosses, "kingsley", "desk", Some("acme"))
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(acme, [group.id], "its scope's alone");
    assert!(theirs(&bosses, "kingsley", "desk", Some("atlas"))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(bosses.store.tally(main.id).await.unwrap().pending, 1);
}
