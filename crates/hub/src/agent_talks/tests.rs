use axum::http::StatusCode;
use chrono::{TimeZone, Utc};
use workforce_postgres::test_support::with_test_pool;

use super::*;

const ORIGIN: &str = "https://patchwork.example";

fn at(hours: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 10, 0, 0).unwrap() + TimeDelta::hours(hours)
}

fn new(person: &str, peer: &str) -> NewTalk {
    NewTalk {
        person: person.into(),
        agent: "desk".into(),
        hub: "patchwork-example".into(),
        peer: peer.into(),
        purpose: "Check the release notes".into(),
        shares: vec!["The draft notes".into()],
        message: "Hi, can you check these?".into(),
    }
}

fn grant(scope: Scope, until: Option<DateTime<Utc>>, talk: Option<Uuid>) -> Grant {
    Grant {
        id: Uuid::new_v4(),
        person: "p".into(),
        agent: "desk".into(),
        hub: "patchwork-example".into(),
        origin: ORIGIN.into(),
        peer: "lattice".into(),
        scope,
        until,
        talk,
        created_at: at(0),
        revoked_at: None,
    }
}

#[test]
fn a_grant_covers_its_pair_as_its_scope_says() {
    let talk = Uuid::new_v4();
    let once = grant(Scope::Once, None, Some(talk));
    assert!(once.covers(Some(talk), at(0)));
    assert!(!once.covers(None, at(0)), "never a new talk");
    assert!(!once.covers(Some(Uuid::new_v4()), at(0)));
    assert!(grant(Scope::Always, None, None).covers(None, at(1000)));
    let until = grant(Scope::Until, Some(at(2)), None);
    assert!(until.covers(None, at(1)));
    assert!(!until.covers(None, at(2)));
    let revoked = Grant {
        revoked_at: Some(at(0)),
        ..grant(Scope::Always, None, None)
    };
    assert!(!revoked.covers(None, at(0)));
}

#[test]
fn a_decision_makes_the_grant_it_names() {
    assert_eq!(scope_of(Choice::No, None, at(0)), Ok(None));
    assert_eq!(
        scope_of(Choice::Once, None, at(0)),
        Ok(Some((Scope::Once, None)))
    );
    assert!(scope_of(Choice::Once, Some(at(5)), at(0)).is_err());
    assert_eq!(
        scope_of(Choice::Pair, None, at(0)),
        Ok(Some((Scope::Always, None)))
    );
    assert_eq!(
        scope_of(Choice::Pair, Some(at(5)), at(0)),
        Ok(Some((Scope::Until, Some(at(5)))))
    );
    assert!(scope_of(Choice::Pair, Some(at(0)), at(0)).is_err());
    assert!(scope_of(
        Choice::Pair,
        Some(at(0) + UNTIL_MAX + TimeDelta::hours(1)),
        at(0)
    )
    .is_err());
}

#[test]
fn limits_refuse_in_order_and_asking_limits_only_a_request() {
    let calm = Counts::default();
    assert_eq!(refusal(calm, true), None);
    let refused = Counts {
        refused_lately: true,
        ..calm
    };
    assert!(refusal(refused, true).is_some());
    assert_eq!(refusal(refused, false), None, "a grant lets it talk");
    let asking = Counts {
        asking: ASKING_MAX,
        live: ASKING_MAX,
        ..calm
    };
    assert!(refusal(asking, true).is_some());
    assert_eq!(refusal(asking, false), None);
    let live = Counts {
        live: LIVE_MAX,
        ..calm
    };
    assert!(refusal(live, false).is_some());
    let busy = Counts {
        started_last_hour: STARTS_PER_HOUR,
        ..calm
    };
    assert!(refusal(busy, false).is_some());
}

#[test]
fn a_new_talk_is_checked_and_trimmed() {
    let ok = NewTalk {
        purpose: "  Check the notes ".into(),
        message: " hi ".into(),
        ..new("p", "lattice")
    }
    .checked()
    .unwrap();
    assert_eq!(
        (ok.purpose.as_str(), ok.message.as_str()),
        ("Check the notes", "hi")
    );
    for bad in [
        NewTalk {
            hub: "Not A Hub".into(),
            ..new("p", "lattice")
        },
        NewTalk {
            peer: "la ttice".into(),
            ..new("p", "lattice")
        },
        NewTalk {
            purpose: "two\nlines".into(),
            ..new("p", "lattice")
        },
        NewTalk {
            purpose: " ".into(),
            ..new("p", "lattice")
        },
        NewTalk {
            shares: vec!["x".into(); SHARES_MAX + 1],
            ..new("p", "lattice")
        },
        NewTalk {
            shares: vec!["".into()],
            ..new("p", "lattice")
        },
        NewTalk {
            message: "x".repeat(TEXT_MAX + 1),
            ..new("p", "lattice")
        },
    ] {
        assert!(bad.clone().checked().is_err(), "{bad:?}");
    }
}

#[test]
fn settings_are_checked_and_free_only_named_hubs_when_asked_to() {
    let s = Settings::default();
    assert_eq!(s.ends_at(at(0)), Some(at(0) + TimeDelta::minutes(30)));
    assert!(!s.frees("home"));
    let freeing = Settings {
        own_hubs_free: true,
        own_hubs: vec!["home".into(), "home".into()],
        ..s.clone()
    }
    .checked()
    .unwrap();
    assert_eq!(freeing.own_hubs, ["home"]);
    assert!(freeing.frees("home") && !freeing.frees("patchwork-example"));
    let never = Settings {
        stop_after_minutes: None,
        ..s.clone()
    };
    assert_eq!(never.ends_at(at(0)), None);
    for bad in [
        Settings {
            stop_after_minutes: Some(4),
            ..s.clone()
        },
        Settings {
            own_hubs: vec!["Not A Hub".into()],
            ..s.clone()
        },
    ] {
        assert!(bad.checked().is_err());
    }
}

#[test]
fn a_pair_is_known_by_its_hubs_origin() {
    assert_eq!(
        origin("https://patchwork.example/").as_deref(),
        Some(ORIGIN)
    );
    assert_eq!(
        origin("https://patchwork.example:8443/x").as_deref(),
        Some("https://patchwork.example:8443")
    );
    assert_ne!(
        origin("http://patchwork.example"),
        origin("https://patchwork.example")
    );
    assert_eq!(origin("not a url"), None);
}

#[test]
fn each_refusal_answers_in_its_own_words() {
    use super::routes::answer_of;
    assert_eq!(
        answer_of(&TalkError::Refused("no")).0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(answer_of(&TalkError::NotFound).0, StatusCode::NOT_FOUND);
    assert_eq!(
        answer_of(&TalkError::Settled(TalkState::Open)),
        (
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "settled", "state": "open" })
        )
    );
    assert_eq!(
        answer_of(&TalkError::Unlinked).1,
        serde_json::json!({ "error": "hub_not_linked" })
    );
    assert_eq!(
        answer_of(&TalkError::Internal(eyre::eyre!("boom"))),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": "unavailable" })
        )
    );
}

async fn store(pool: workforce_postgres::PostgresPool) -> PgTalks {
    PgTalks::with_pool(pool).await.unwrap()
}

fn settled(r: Result<impl std::fmt::Debug, TalkError>) -> TalkState {
    match r {
        Err(TalkError::Settled(state)) => state,
        other => panic!("not settled: {other:?}"),
    }
}

fn refused(r: Result<impl std::fmt::Debug, TalkError>) {
    assert!(matches!(r, Err(TalkError::Refused(_))), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_waits_on_its_person_alone_and_is_answered_once() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let talk = s.start(new("p", "lattice"), None, at(0)).await.unwrap();
        assert_eq!(talk.state, TalkState::Asking);
        assert_eq!((talk.origin.as_deref(), talk.grant_id), (None, None));
        let (_, messages) = s.talk("p", talk.id, 0, at(0)).await.unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| (m.seq, m.speaker, m.passing))
                .collect::<Vec<_>>(),
            [(1, Speaker::Agent, Passing::Queued)]
        );
        assert!(matches!(
            s.decide("q", talk.id, Choice::Once, None, Some(ORIGIN), at(0))
                .await,
            Err(TalkError::NotFound)
        ));
        assert!(matches!(
            s.decide("p", talk.id, Choice::Once, None, None, at(0))
                .await,
            Err(TalkError::Unlinked)
        ));
        let open = s
            .decide("p", talk.id, Choice::Once, None, Some(ORIGIN), at(0))
            .await
            .unwrap();
        assert_eq!(open.state, TalkState::Open);
        assert_eq!(open.origin.as_deref(), Some(ORIGIN));
        assert_eq!(open.scope, Some(Scope::Once));
        assert_eq!(open.ends_at, Some(at(0) + TimeDelta::minutes(30)));
        assert_eq!(
            settled(s.decide("p", talk.id, Choice::No, None, None, at(0)).await),
            TalkState::Open
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_drops_the_message_and_holds_the_pair_back_for_a_day() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let talk = s.start(new("p", "lattice"), None, at(0)).await.unwrap();
        let declined = s
            .decide("p", talk.id, Choice::No, None, None, at(0))
            .await
            .unwrap();
        assert_eq!(declined.state, TalkState::Declined);
        let (_, messages) = s.talk("p", talk.id, 0, at(0)).await.unwrap();
        assert_eq!(messages[0].passing, Passing::Dropped);
        refused(s.start(new("p", "lattice"), None, at(1)).await);
        assert_eq!(
            s.start(new("p", "atlas"), None, at(1)).await.unwrap().state,
            TalkState::Asking,
            "another pair"
        );
        assert_eq!(
            s.start(new("p", "lattice"), None, at(25))
                .await
                .unwrap()
                .state,
            TalkState::Asking
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_grant_opens_the_next_talk_at_once_and_a_once_grant_does_not() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let first = s
            .start(new("p", "lattice"), Some(ORIGIN), at(0))
            .await
            .unwrap();
        assert_eq!(first.state, TalkState::Asking);
        assert_eq!(first.origin, None, "fixed only once allowed");
        s.decide("p", first.id, Choice::Once, None, Some(ORIGIN), at(0))
            .await
            .unwrap();
        let second = s
            .start(new("p", "lattice"), Some(ORIGIN), at(0))
            .await
            .unwrap();
        assert_eq!(second.state, TalkState::Asking);
        let paired = s
            .decide("p", second.id, Choice::Pair, None, Some(ORIGIN), at(1))
            .await
            .unwrap();
        assert_eq!(paired.scope, Some(Scope::Always));
        let third = s
            .start(new("p", "lattice"), Some(ORIGIN), at(2))
            .await
            .unwrap();
        assert_eq!(third.state, TalkState::Open);
        assert_eq!(third.grant_id, paired.grant_id);
        assert_eq!(
            s.start(
                new("p", "lattice"),
                Some("https://elsewhere.example"),
                at(2)
            )
            .await
            .unwrap()
            .state,
            TalkState::Asking,
            "a hub that moved is a new pair"
        );
        assert_eq!(
            s.start(new("p", "lattice"), None, at(2))
                .await
                .unwrap()
                .state,
            TalkState::Asking,
            "an unlinked hub can't be talked to"
        );
        let grants = s.grants("p", at(2)).await.unwrap();
        assert_eq!(
            grants
                .iter()
                .map(|g| (g.grant.scope, g.active))
                .collect::<Vec<_>>(),
            [(Scope::Always, true), (Scope::Once, false)]
        );
        assert_eq!(grants[0].topics.len(), 2);
        assert_eq!(grants[0].last_talked_at, Some(at(2)));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dated_grant_lapses_and_a_new_pair_grant_replaces_the_old() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let first = s
            .start(new("p", "lattice"), Some(ORIGIN), at(0))
            .await
            .unwrap();
        s.decide(
            "p",
            first.id,
            Choice::Pair,
            Some(at(1)),
            Some(ORIGIN),
            at(0),
        )
        .await
        .unwrap();
        let later = s
            .start(new("p", "lattice"), Some(ORIGIN), at(2))
            .await
            .unwrap();
        assert_eq!(later.state, TalkState::Asking);
        s.decide("p", later.id, Choice::Pair, None, Some(ORIGIN), at(2))
            .await
            .unwrap();
        let grants = s.grants("p", at(2)).await.unwrap();
        assert_eq!(grants.len(), 1, "the dated one replaced");
        assert_eq!(grants[0].grant.scope, Scope::Always);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_stops_the_pairs_open_talks_and_drops_what_waited() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let talk = s
            .start(new("p", "lattice"), Some(ORIGIN), at(0))
            .await
            .unwrap();
        let open = s
            .decide("p", talk.id, Choice::Pair, None, Some(ORIGIN), at(0))
            .await
            .unwrap();
        let said = s
            .say("p", talk.id, "Leave pricing out", at(0))
            .await
            .unwrap();
        assert_eq!((said.seq, said.speaker), (2, Speaker::Person));
        let grant = open.grant_id.unwrap();
        assert!(matches!(
            s.revoke("q", grant, at(0)).await,
            Err(TalkError::NotFound)
        ));
        assert_eq!(s.revoke("p", grant, at(0)).await.unwrap(), 1);
        let (stopped, messages) = s.talk("p", talk.id, 0, at(0)).await.unwrap();
        assert_eq!(
            (stopped.state, stopped.why.as_deref()),
            (TalkState::Stopped, Some("revoked"))
        );
        assert!(messages.iter().all(|m| m.passing == Passing::Dropped));
        assert_eq!(
            settled(s.resume("p", talk.id, at(0)).await),
            TalkState::Stopped
        );
        assert!(matches!(
            s.revoke("p", grant, at(0)).await,
            Err(TalkError::NotFound)
        ));
        assert!(s.grants("p", at(0)).await.unwrap().is_empty());
        assert_eq!(
            s.start(new("p", "lattice"), Some(ORIGIN), at(0))
                .await
                .unwrap()
                .state,
            TalkState::Asking
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_person_stops_steps_in_and_lets_them_carry_on() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let talk = s.start(new("p", "lattice"), None, at(0)).await.unwrap();
        assert_eq!(
            settled(s.say("p", talk.id, "hi", at(0)).await),
            TalkState::Asking
        );
        s.decide("p", talk.id, Choice::Once, None, Some(ORIGIN), at(0))
            .await
            .unwrap();
        refused(s.say("p", talk.id, " ", at(0)).await);
        let stopped = s.stop("p", talk.id, Stop::Person, at(0)).await.unwrap();
        assert_eq!(stopped.state, TalkState::Stopped);
        assert_eq!(
            settled(s.stop("p", talk.id, Stop::Person, at(0)).await),
            TalkState::Stopped
        );
        assert_eq!(
            settled(s.say("p", talk.id, "hi", at(0)).await),
            TalkState::Stopped
        );
        let resumed = s.resume("p", talk.id, at(1)).await.unwrap();
        assert_eq!(resumed.state, TalkState::Open);
        assert_eq!(resumed.why, None);
        assert_eq!(resumed.ends_at, Some(at(1) + TimeDelta::minutes(30)));
        s.say("p", talk.id, "hi", at(1)).await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_talk_holds_sixty_messages_at_most() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let talk = s.start(new("p", "lattice"), None, at(0)).await.unwrap();
        s.decide("p", talk.id, Choice::Once, None, Some(ORIGIN), at(0))
            .await
            .unwrap();
        for _ in 1..MESSAGES_MAX {
            s.say("p", talk.id, "more", at(0)).await.unwrap();
        }
        refused(s.say("p", talk.id, "one too many", at(0)).await);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_are_limited_and_lapse_after_a_day() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let mut asked = Vec::new();
        for peer in ["a1", "a2", "a3"] {
            asked.push(s.start(new("p", peer), None, at(0)).await.unwrap());
        }
        refused(s.start(new("p", "a4"), None, at(0)).await);
        assert_eq!(
            s.start(new("q", "a4"), None, at(0)).await.unwrap().state,
            TalkState::Asking,
            "another person's are their own"
        );
        let listed = s.talks("p", true, at(25)).await.unwrap();
        assert!(listed.is_empty(), "lapsed: {listed:?}");
        assert_eq!(
            settled(
                s.decide("p", asked[0].id, Choice::Once, None, Some(ORIGIN), at(25))
                    .await
            ),
            TalkState::Lapsed
        );
        let all = s.talks("p", false, at(25)).await.unwrap();
        assert!(all.iter().all(|t| t.talk.state == TalkState::Lapsed));
        assert!(all.iter().all(|t| t
            .last
            .as_ref()
            .is_some_and(|m| m.passing == Passing::Dropped)));
        assert_eq!(
            s.start(new("p", "a4"), None, at(25)).await.unwrap().state,
            TalkState::Asking
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn freed_own_hubs_open_without_asking() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        assert_eq!(s.settings("p").await.unwrap(), Settings::default());
        refused(
            s.put_settings(
                "p",
                Settings {
                    stop_after_minutes: Some(2),
                    ..Settings::default()
                },
            )
            .await,
        );
        let kept = s
            .put_settings(
                "p",
                Settings {
                    own_hubs_free: true,
                    own_hubs: vec!["patchwork-example".into()],
                    stop_after_minutes: None,
                    ..Settings::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(s.settings("p").await.unwrap(), kept);
        let talk = s
            .start(new("p", "lattice"), Some(ORIGIN), at(0))
            .await
            .unwrap();
        assert_eq!(
            (talk.state, talk.grant_id, talk.ends_at),
            (TalkState::Open, None, None)
        );
        s.stop("p", talk.id, Stop::Person, at(0)).await.unwrap();
        s.resume("p", talk.id, at(0)).await.unwrap();
        assert_eq!(
            s.start(new("p", "lattice"), None, at(0))
                .await
                .unwrap()
                .state,
            TalkState::Asking,
            "an own hub not linked still asks, so Desk links it"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_answer_a_request_once() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let one = store(pool.clone()).await;
        let two = store(pool).await;
        let talk = one.start(new("p", "lattice"), None, at(0)).await.unwrap();
        let (a, b) = tokio::join!(
            one.decide("p", talk.id, Choice::Pair, None, Some(ORIGIN), at(0)),
            two.decide("p", talk.id, Choice::No, None, None, at(0)),
        );
        assert_eq!(
            [a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(),
            1,
            "{a:?} {b:?}"
        );
        let grants = one.grants("p", at(0)).await.unwrap();
        assert_eq!(grants.len(), usize::from(a.is_ok()));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_or_agent_gone_takes_their_talks_and_oks_with_them() {
    with_test_pool(PgTalks::build_pool, |pool| async move {
        let s = store(pool).await;
        let open = s.start(new("p", "lattice"), None, at(0)).await.unwrap();
        s.decide("p", open.id, Choice::Pair, None, Some(ORIGIN), at(0))
            .await
            .unwrap();
        let asking = s.start(new("p", "atlas"), None, at(0)).await.unwrap();
        s.start(new("q", "lattice"), None, at(0)).await.unwrap();
        assert_eq!(
            s.held("p").await.unwrap(),
            [
                "lets desk talk with lattice on patchwork-example",
                "2 talks between agents"
            ]
        );
        assert_eq!(
            s.holders().await.unwrap(),
            std::collections::BTreeMap::from([("p".to_string(), 3), ("q".to_string(), 1)])
        );
        s.forget_agent("desk", at(1)).await.unwrap();
        assert!(s.grants("p", at(1)).await.unwrap().is_empty());
        let (stopped, _) = s.talk("p", open.id, 0, at(1)).await.unwrap();
        assert_eq!(
            (stopped.state, stopped.why.as_deref()),
            (TalkState::Stopped, Some("revoked"))
        );
        let (lapsed, _) = s.talk("p", asking.id, 0, at(1)).await.unwrap();
        assert_eq!((lapsed.state, lapsed.why), (TalkState::Lapsed, None));
        assert_eq!(s.forget("p").await.unwrap(), 2);
        assert!(s.talks("p", false, at(1)).await.unwrap().is_empty());
        assert_eq!(s.talks("q", false, at(1)).await.unwrap().len(), 1);
    })
    .await;
}
