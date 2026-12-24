use super::ops::AGENDA_DAYS;
use super::*;

async fn desk_event(store: &dyn CalendarStore, calendar: Uuid, title: &str, when: When) {
    ops::create_event(
        store,
        ANN,
        calendar,
        &Fields {
            title: Some(title.into()),
            when: Some(when),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
}

fn signed_out() -> FakeTools {
    FakeTools::with([(
        "google.calendar.events",
        Err("the account's sign-in expired".into()),
    )])
}

#[tokio::test]
async fn the_agenda_is_today_and_the_next_days_of_the_calendars_shown() {
    let (parts, _) = parts(signed_out());
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let hidden = added(store, new_calendar(ANN, Source::Desk, "Hidden")).await;
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    store
        .change(
            ANN,
            hidden.id,
            &Change {
                shown: Some(false),
                ..Change::default()
            },
            at(0),
        )
        .await
        .unwrap();
    let now = utc(2026, 12, 24, 10, 0);
    for (title, when) in [
        ("Yesterday", timed(utc(2026, 12, 23, 9, 0), 30)),
        ("Early today", timed(utc(2026, 12, 24, 0, 30), 30)),
        (
            "Christmas Eve",
            When::AllDay {
                date: day(2026, 12, 24),
                until: day(2026, 12, 25),
            },
        ),
        ("Last day", timed(utc(2026, 12, 27, 23, 0), 30)),
        ("Too far", timed(utc(2026, 12, 28, 9, 0), 30)),
    ] {
        desk_event(store, desk.id, title, when).await;
    }
    desk_event(store, hidden.id, "Unseen", timed(now, 30)).await;
    let agenda = ops::agenda(&parts, ANN, now).await.unwrap();
    assert_eq!(AGENDA_DAYS, 4);
    assert_eq!(
        agenda
            .calendars
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["Personal", "Work"]
    );
    assert_eq!(
        agenda
            .read
            .occurrences
            .iter()
            .map(|o| o.title.as_str())
            .collect::<Vec<_>>(),
        ["Christmas Eve", "Early today", "Last day"]
    );
    assert_eq!(
        agenda
            .read
            .problems
            .iter()
            .map(|p| p.calendar)
            .collect::<Vec<_>>(),
        [work.id]
    );
}

#[tokio::test]
async fn an_agenda_whose_every_calendar_fails_says_why_and_one_without_any_is_empty() {
    let (parts, _) = parts(signed_out());
    let now = utc(2026, 12, 24, 10, 0);
    let none = ops::agenda(&parts, ANN, now).await.unwrap();
    assert!(none.calendars.is_empty() && none.read.occurrences.is_empty());
    added(
        parts.store.as_ref(),
        new_calendar(ANN, google("work", "primary"), "Work"),
    )
    .await;
    let failed = ops::agenda(&parts, ANN, now).await.unwrap_err();
    assert!(failed.contains("sign-in expired"), "{failed}");
}
