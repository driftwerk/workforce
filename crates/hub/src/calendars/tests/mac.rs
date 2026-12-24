use super::super::mac::{self, Access, Answer, Link};
use super::*;

fn mirrored(id: &str, uid: Option<&str>, when: When) -> Mirrored {
    Mirrored {
        uid: uid.map(str::to_string),
        occurrence: None,
        event: event(id, when),
    }
}

fn on_mac(source: &str, calendar: &str) -> Source {
    Source::Mac {
        source: source.into(),
        calendar: calendar.into(),
    }
}

async fn mirror_contract(store: &dyn CalendarStore) {
    let home = added(
        store,
        new_calendar(ANN, on_mac("iCloud", "cal-home"), "Home"),
    )
    .await;
    let other = added(store, new_calendar(BOB, on_mac("iCloud", "cal-bob"), "Bob")).await;
    let synced = |n: i64| Synced {
        calendar: home.id,
        from: at(0),
        to: at(60 * 24 * 30),
        at: at(n),
    };
    let dinner = mirrored("d1", Some("u1"), timed(at(60 * 20), 60));
    let trip = mirrored(
        "t1",
        None,
        When::AllDay {
            date: day(2026, 12, 28),
            until: day(2026, 12, 30),
        },
    );
    assert!(store.synced(&[home.id]).await.unwrap().is_empty());
    assert!(store
        .mirror(&synced(1), &[dinner.clone(), trip.clone(), dinner.clone()])
        .await
        .unwrap());
    assert!(
        !store
            .mirror(&synced(2), &[trip.clone(), dinner.clone()])
            .await
            .unwrap(),
        "the same events again, in any order, changed nothing"
    );
    assert_eq!(store.synced(&[home.id]).await.unwrap(), [synced(2)]);
    let mut kept = store
        .mirrored(&[home.id, other.id], at(0), at(60 * 24 * 30))
        .await
        .unwrap();
    kept.sort_by(|a, b| a.1.key().cmp(&b.1.key()));
    assert_eq!(kept, [(home.id, dinner.clone()), (home.id, trip.clone())]);
    assert!(store
        .mirrored(&[home.id], at(60 * 24 * 3), at(60 * 24 * 4))
        .await
        .unwrap()
        .is_empty());

    assert!(store
        .mirror(&synced(3), std::slice::from_ref(&trip))
        .await
        .unwrap());
    assert_eq!(
        store
            .mirrored(&[home.id], at(0), at(60 * 24 * 30))
            .await
            .unwrap(),
        [(home.id, trip)]
    );
    let every: Vec<Uuid> = store
        .every("mac")
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert!(every.contains(&home.id) && every.contains(&other.id));
    assert!(store.every("ics").await.unwrap().is_empty());

    assert!(store.remove(ANN, home.id).await.unwrap());
    assert!(store.synced(&[home.id]).await.unwrap().is_empty());
    assert!(store
        .mirrored(&[home.id], at(0), at(60 * 24 * 30))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn the_memory_calendars_keep_what_the_mac_sent() {
    mirror_contract(&MemoryCalendars::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_calendars_keep_what_the_mac_sent() {
    workforce_postgres::test_support::with_test_pool(
        super::super::postgres::PostgresCalendars::build_pool,
        |pool| async move {
            mirror_contract(
                &super::super::postgres::PostgresCalendars::with_pool(pool)
                    .await
                    .unwrap(),
            )
            .await;
        },
    )
    .await;
}

/// Desk.app on the Mac as a test plays it: what it answers, and every
/// change it was asked to make.
struct FakeDesk {
    access: &'static str,
    events: Value,
    asked: Mutex<Vec<Value>>,
}

impl FakeDesk {
    fn granted(events: Value) -> Arc<Self> {
        Arc::new(Self {
            access: "granted",
            events,
            asked: Mutex::default(),
        })
    }

    fn answer(&self, call: &Value) -> Answer {
        match call["op"].as_str() {
            Some("calendars") => Answer::Ok(json!({
                "access": self.access,
                "calendars": if self.access == "granted" { json!([
                    { "id": "cal-home", "name": "Home", "source": "iCloud", "kind": "caldav", "colour": "#1BADF8FF", "writable": true },
                    { "id": "cal-hols", "name": "UK Holidays", "source": "Subscribed", "kind": "subscription", "colour": "#63DA38", "writable": false }
                ]) } else { json!([]) }
            })),
            Some("events") => Answer::Ok(json!({ "events": self.events })),
            Some("save") => {
                self.asked.lock().unwrap().push(call.clone());
                Answer::Ok(json!({ "event": {} }))
            }
            Some("remove") => {
                self.asked.lock().unwrap().push(call.clone());
                Answer::Ok(json!({}))
            }
            _ => Answer::Error("unknown".into()),
        }
    }

    fn asked(&self) -> Vec<Value> {
        self.asked.lock().unwrap().clone()
    }

    /// Carries `link`'s asks until the test ends.
    fn carry(self: &Arc<Self>, link: Arc<Link>) -> tokio::task::JoinHandle<()> {
        let desk = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                for call in link.take().await {
                    let asked = serde_json::to_value(&call).unwrap();
                    assert!(asked["leftMs"].as_u64().unwrap() > 0);
                    link.answer(call.id, desk.answer(&asked));
                }
            }
        })
    }
}

async fn carried(desk: &Arc<FakeDesk>, link: &Arc<Link>) -> tokio::task::JoinHandle<()> {
    let carrying = desk.carry(Arc::clone(link));
    while !link.carried() {
        tokio::task::yield_now().await;
    }
    carrying
}

#[tokio::test]
async fn without_desk_on_the_mac_its_calendars_say_to_open_it() {
    let (parts, _) = parts(FakeTools::default());
    let refused = mac::offer(&parts, ANN).await.unwrap_err();
    assert!(refused.said().contains("Open Desk on your Mac"));
    let home = added(
        parts.store.as_ref(),
        new_calendar(ANN, on_mac("iCloud", "cal-home"), "Home"),
    )
    .await;
    let read = ops::events(&parts, &window(at(0), 2), std::slice::from_ref(&home)).await;
    assert!(read.occurrences.is_empty());
    assert!(read.problems[0].said.contains("hasn't sent"));
    let done = mac::write(
        &parts,
        &home,
        mac::Change::Delete {
            event: "d1".into(),
            scope: Scope::This,
            occurrence: None,
        },
    )
    .await;
    assert!(done.unwrap_err().contains("Open Desk on your Mac"));

    let synced = Synced {
        calendar: home.id,
        from: at(0),
        to: at(60),
        at: utc(2026, 12, 21, 8, 0),
    };
    assert_eq!(
        mac::stale(Some(&synced), utc(2026, 12, 21, 8, 30), Zone::UTC),
        None
    );
    assert!(
        mac::stale(Some(&synced), utc(2026, 12, 21, 10, 0), Zone::UTC)
            .unwrap()
            .contains("21 Dec 08:00")
    );
}

#[tokio::test]
async fn denied_and_restricted_access_say_how_to_allow_it() {
    assert!(Access::Denied
        .said()
        .unwrap()
        .contains("System Settings › Privacy & Security › Calendars"));
    assert!(Access::Restricted
        .said()
        .unwrap()
        .contains("manages the Mac"));
    assert_eq!(Access::Granted.said(), None);
    let (parts, _) = parts(FakeTools::default());
    let desk = Arc::new(FakeDesk {
        access: "denied",
        events: json!([]),
        asked: Mutex::default(),
    });
    let carrying = carried(&desk, &parts.mac).await;
    let offer = mac::offer(&parts, ANN).await.unwrap();
    assert_eq!((offer.access, offer.calendars.len()), (Access::Denied, 0));
    let refused = ops::add(
        &parts,
        ANN,
        "atlas",
        Adding::Mac {
            calendar: "cal-home".into(),
            name: None,
            colour: None,
        },
    )
    .await
    .unwrap_err();
    assert!(refused.said().contains("System Settings"));
    carrying.abort();
}

#[tokio::test]
async fn the_macs_calendars_are_added_sent_kept_and_shown_once_beside_google() {
    let (parts, _) = parts(FakeTools::with([(
        "google.calendar.events",
        Ok(json!({ "items": [{
            "id": "g1", "iCalUID": "u1", "summary": "Dinner",
            "start": { "dateTime": "2026-12-21T20:00:00Z" }, "end": { "dateTime": "2026-12-21T21:00:00Z" }
        }] })),
    )]));
    let desk = FakeDesk::granted(json!([
        {
            "id": "d1", "uid": "u1", "title": "Dinner",
            "when": { "start": "2026-12-21T20:00:00Z", "end": "2026-12-21T21:00:00Z" }, "busy": true
        },
        {
            "id": "d2", "uid": "u2", "occurrence": "2026-12-22T09:00:00Z", "title": "  ",
            "when": { "start": "2026-12-22T09:00:00Z", "end": "2026-12-22T09:30:00Z" }, "busy": false,
            "notes": "Bring the plan", "url": "https://example.com/meet"
        }
    ]));
    let carrying = carried(&desk, &parts.mac).await;
    let store = parts.store.as_ref();
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;

    let offer = mac::offer(&parts, ANN).await.unwrap();
    assert_eq!(offer.access, Access::Granted);
    assert_eq!(
        offer
            .calendars
            .iter()
            .map(|c| (c.name.as_str(), c.colour, c.writable))
            .collect::<Vec<_>>(),
        [("Home", 1, true), ("UK Holidays", 3, false)]
    );
    let home = ops::add(
        &parts,
        ANN,
        "atlas",
        Adding::Mac {
            calendar: "home".into(),
            name: None,
            colour: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (home.source.clone(), home.name.as_str(), home.writable),
        (on_mac("iCloud", "cal-home"), "Home", true)
    );
    assert_eq!(
        mac::offer(&parts, ANN).await.unwrap().calendars[0].added,
        Some(home.id)
    );
    mac::send(&parts, std::slice::from_ref(&home)).await;
    assert!(store.synced(&[home.id]).await.unwrap()[0].at > at(0));

    let read = ops::events(&parts, &window(at(0), 3), &[home.clone(), work.clone()]).await;
    assert!(read.problems.is_empty(), "{:?}", read.problems);
    let shown: Vec<(&str, Uuid, Option<&str>, Vec<Uuid>)> = read
        .occurrences
        .iter()
        .map(|o| {
            (
                o.title.as_str(),
                o.calendar,
                o.also.as_deref(),
                o.elsewhere.clone(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("Dinner", work.id, Some("Also on Home"), vec![home.id]),
            ("Busy", home.id, None, Vec::new())
        ],
        "the Mac's copy of a Google event shows once, on the Google calendar"
    );
    let standup = &read.occurrences[1];
    assert_eq!(
        (
            standup.busy,
            standup.notes.as_str(),
            standup.link.as_deref(),
            standup.editable
        ),
        (
            false,
            "Bring the plan",
            Some("https://example.com/meet"),
            true
        )
    );
    carrying.abort();
}

#[tokio::test]
async fn agents_change_mac_calendars_through_desk_once_the_person_lets_them() {
    let (parts, _) = parts(FakeTools::default());
    let desk = FakeDesk::granted(json!([]));
    let carrying = carried(&desk, &parts.mac).await;
    let home = added(
        parts.store.as_ref(),
        new_calendar(ANN, on_mac("iCloud", "cal-home"), "Home"),
    )
    .await;
    let reference = format!("mac:{}", home.id);
    let create = tool(&parts, "calendar.create_event");
    let new = json!({
        "calendar": reference,
        "title": "Gym",
        "when": { "start": "2026-12-21T18:00:00Z", "end": "2026-12-21T19:00:00Z" }
    });
    assert!(create.approval_requirement_for(&new).is_some());
    let done = call(&create, new).await;
    assert!(done.success, "{:?}", done.error);
    let update = tool(&parts, "calendar.update_event");
    let moved = call(
        &update,
        json!({
            "calendar": reference, "event": "d2", "occurrence": "2026-12-22T09:00:00Z",
            "scope": "following", "title": "Standup"
        }),
    )
    .await;
    assert!(moved.success, "{:?}", moved.error);
    let all = call(
        &update,
        json!({
            "calendar": reference, "event": "d2", "occurrence": "2026-12-22T09:00:00Z", "scope": "all",
            "when": { "start": "2026-12-22T10:00:00Z", "end": "2026-12-22T10:30:00Z" }
        }),
    )
    .await;
    assert!(all.error.unwrap().contains("Calendar on the Mac"));
    let repeating = call(
        &create,
        json!({
            "calendar": reference, "title": "Run", "rrule": "FREQ=DAILY",
            "when": { "start": "2026-12-21T07:00:00Z", "end": "2026-12-21T07:30:00Z" }
        }),
    )
    .await;
    assert!(repeating.error.unwrap().contains("repeat it in Calendar"));
    let removed = call(
        &tool(&parts, "calendar.delete_event"),
        json!({ "calendar": reference, "event": "d3", "scope": "all", "occurrence": "2026-12-22T09:00:00Z" }),
    )
    .await;
    assert!(removed.success, "{:?}", removed.error);

    let asked = desk.asked();
    assert_eq!(asked.len(), 3);
    assert_eq!(
        (
            &asked[0]["op"],
            &asked[0]["calendar"],
            &asked[0]["title"],
            &asked[0]["span"]
        ),
        (
            &json!("save"),
            &json!("cal-home"),
            &json!("Gym"),
            &json!("this")
        )
    );
    assert!(asked[0].get("event").is_none());
    assert_eq!(
        (
            &asked[1]["event"],
            &asked[1]["occurrence"],
            &asked[1]["span"]
        ),
        (
            &json!("d2"),
            &json!("2026-12-22T09:00:00Z"),
            &json!("future")
        )
    );
    assert_eq!(
        (
            &asked[2]["op"],
            &asked[2]["span"],
            asked[2].get("occurrence")
        ),
        (&json!("remove"), &json!("future"), None)
    );
    assert_eq!(parts.store.synced(&[home.id]).await.unwrap().len(), 1);
    carrying.abort();
}

#[tokio::test]
async fn a_late_or_doubled_answer_is_turned_away() {
    let link = Arc::new(Link::default());
    assert!(!link.answer(Uuid::new_v4(), Answer::Ok(json!({}))));
    assert_eq!(
        serde_json::from_value::<Answer>(json!({ "error": "Calendar access is off" })).unwrap(),
        Answer::Error("Calendar access is off".into())
    );
    assert!(serde_json::from_value::<Answer>(json!({ "ok": 1, "error": "both" })).is_err());
}

#[tokio::test]
async fn an_occurrence_moved_off_its_date_is_looked_for_where_it_is_now() {
    let (parts, _) = parts(FakeTools::default());
    let desk = FakeDesk::granted(json!([]));
    let carrying = carried(&desk, &parts.mac).await;
    let home = added(
        parts.store.as_ref(),
        new_calendar(ANN, on_mac("iCloud", "cal-home"), "Home"),
    )
    .await;
    let original = utc(2026, 12, 22, 9, 0);
    let moved = Mirrored {
        uid: Some("u4".into()),
        occurrence: Some(original),
        event: event("d4", timed(utc(2026, 12, 29, 9, 0), 30)),
    };
    let kept = Mirrored {
        occurrence: Some(utc(2026, 12, 23, 9, 0)),
        event: event("d4", timed(utc(2026, 12, 23, 9, 0), 30)),
        ..moved.clone()
    };
    let synced = Synced {
        calendar: home.id,
        from: at(0),
        to: at(60 * 24 * 60),
        at: Utc::now(),
    };
    for occurrence in [original, utc(2026, 12, 23, 9, 0)] {
        parts
            .store
            .mirror(&synced, &[moved.clone(), kept.clone()])
            .await
            .unwrap();
        mac::write(
            &parts,
            &home,
            mac::Change::Delete {
                event: "d4".into(),
                scope: Scope::This,
                occurrence: Some(occurrence),
            },
        )
        .await
        .unwrap();
    }
    let asked = desk.asked();
    assert_eq!(
        (&asked[0]["occurrence"], &asked[0]["starts"]),
        (
            &json!("2026-12-22T09:00:00Z"),
            &json!("2026-12-29T09:00:00Z")
        ),
        "the moved one is looked for where it is now, too"
    );
    assert!(
        asked[1].get("starts").is_none(),
        "one on its own date needs nothing more"
    );
    carrying.abort();
}

#[tokio::test]
async fn a_hub_that_isnt_the_macs_carries_nothing_for_it() {
    let (mut parts, _) = parts(FakeTools::default());
    parts.mac = Arc::new(Link::of(|| false));
    let desk = FakeDesk::granted(json!([]));
    let carrying = desk.carry(Arc::clone(&parts.mac));
    let refused = mac::offer(&parts, ANN).await.unwrap_err();
    assert_eq!(refused.said(), mac::NOT_HERE);
    let home = added(
        parts.store.as_ref(),
        new_calendar(ANN, on_mac("iCloud", "cal-home"), "Home"),
    )
    .await;
    let done = mac::write(
        &parts,
        &home,
        mac::Change::Delete {
            event: "d1".into(),
            scope: Scope::This,
            occurrence: None,
        },
    )
    .await;
    assert_eq!(done.unwrap_err(), mac::NOT_HERE);
    assert!(desk.asked().is_empty());
    carrying.abort();
}

#[test]
fn write_only_access_says_to_choose_full_access() {
    let access: Access = serde_json::from_value(json!("writeOnly")).unwrap();
    assert!(access.said().unwrap().contains("Full Access"));
}
