use super::acts::{Act, Acted, Answer, Ended, Inverse, State};
use super::ops::Removal;
use super::*;

const WEEKLY: &str = "FREQ=WEEKLY;COUNT=6";

fn first() -> DateTime<Utc> {
    utc(2026, 12, 7, 10, 0)
}

fn week(n: i64) -> DateTime<Utc> {
    first() + Duration::weeks(n)
}

/// What a series is, without its revisions: each event's place in it, title,
/// time, rule and skips, masters first.
type Shape = Vec<(
    Uuid,
    Option<DateTime<Utc>>,
    String,
    When,
    Option<String>,
    Vec<DateTime<Utc>>,
)>;

async fn shape(store: &dyn CalendarStore, calendar: Uuid, id: Uuid) -> Shape {
    let mut series: Shape = store
        .series(calendar, id)
        .await
        .unwrap()
        .into_iter()
        .map(|k| (k.id, k.occurrence, k.title, k.when, k.rrule, k.skipped))
        .collect();
    series.sort_by_key(|(_, occurrence, ..)| *occurrence);
    series
}

async fn everything(store: &dyn CalendarStore, calendar: Uuid) -> Vec<String> {
    let mut titles: Vec<String> = store
        .events(&[calendar], week(-10), week(20))
        .await
        .unwrap()
        .into_iter()
        .map(|k| format!("{}@{}", k.title, k.when.key()))
        .collect();
    titles.sort();
    titles
}

/// A weekly Desk series with one occurrence changed on its own and another
/// removed, on Ann's calendar.
async fn series(parts: &Parts) -> (Calendar, Uuid) {
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let made = ops::create_event(
        store,
        ANN,
        desk.id,
        &Fields {
            title: Some("Standup".into()),
            when: Some(timed(first(), 30)),
            rrule: Some(WEEKLY.into()),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
    let id: Uuid = made.id.parse().unwrap();
    ops::edit_event(
        store,
        ANN,
        desk.id,
        id,
        &Edit {
            fields: Fields {
                title: Some("Standup, longer".into()),
                when: Some(timed(week(1), 60)),
                ..Fields::default()
            },
            scope: Scope::This,
            occurrence: Some(week(1)),
            revision: None,
        },
    )
    .await
    .unwrap();
    ops::delete_event(store, ANN, desk.id, id, removal(Scope::This, Some(week(2))))
        .await
        .unwrap();
    (desk, id)
}

fn moved(calendar: Uuid, id: Uuid, scope: Scope, occurrence: DateTime<Utc>, to: When) -> Act {
    Act::Update {
        calendar,
        event: id.to_string(),
        series: None,
        edit: Edit {
            fields: Fields {
                when: Some(to),
                ..Fields::default()
            },
            scope,
            occurrence: Some(occurrence),
            revision: None,
        },
    }
}

/// A change to a series of a calendar, made from their ids.
type Change = fn(Uuid, Uuid) -> Act;

fn act_id(answer: &Answer) -> Uuid {
    match answer {
        Answer::Done { act, .. } | Answer::Asking { act, .. } => *act,
    }
}

#[tokio::test]
async fn each_change_to_a_repeating_desk_event_is_taken_back_whole() {
    let changes: [(&str, Change); 6] = [
        ("all, retimed", |c, id| {
            moved(
                c,
                id,
                Scope::All,
                week(0),
                timed(week(0) + Duration::hours(2), 30),
            )
        }),
        ("this one", |c, id| {
            moved(
                c,
                id,
                Scope::This,
                week(3),
                timed(week(3) + Duration::hours(1), 45),
            )
        }),
        ("this and following", |c, id| {
            moved(
                c,
                id,
                Scope::Following,
                week(1),
                timed(week(1) + Duration::hours(3), 30),
            )
        }),
        ("removing all", |c, id| Act::Delete {
            calendar: c,
            event: id.to_string(),
            series: None,
            removal: Removal::default(),
        }),
        ("removing this one", |c, id| Act::Delete {
            calendar: c,
            event: id.to_string(),
            series: None,
            removal: removal(Scope::This, Some(week(4))),
        }),
        ("removing this and following", |c, id| Act::Delete {
            calendar: c,
            event: id.to_string(),
            series: None,
            removal: removal(Scope::Following, Some(week(3))),
        }),
    ];
    for (what, change) in changes {
        let (parts, _) = parts(FakeTools::default());
        let store = parts.store.as_ref();
        let (desk, id) = series(&parts).await;
        let (was, all) = (
            shape(store, desk.id, id).await,
            everything(store, desk.id).await,
        );
        let answer = acts::act(&parts, ANN, "atlas", change(desk.id, id))
            .await
            .unwrap();
        assert!(matches!(answer, Answer::Done { undo: true, .. }), "{what}");
        assert_ne!(
            (
                shape(store, desk.id, id).await,
                everything(store, desk.id).await
            ),
            (was.clone(), all.clone()),
            "{what} changed something"
        );
        let back = acts::undo(&parts, ANN, "atlas", act_id(&answer))
            .await
            .unwrap();
        assert!(matches!(back, Answer::Done { undo: false, .. }), "{what}");
        assert_eq!(shape(store, desk.id, id).await, was, "{what} is taken back");
        assert_eq!(
            everything(store, desk.id).await,
            all,
            "{what} leaves nothing behind"
        );
    }
}

#[tokio::test]
async fn a_new_desk_event_is_taken_back_once_and_not_after_it_changed() {
    let (parts, _) = parts(FakeTools::default());
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let create = || Act::Create {
        calendar: desk.id,
        fields: Fields {
            title: Some("Gym".into()),
            when: Some(timed(at(18 * 60), 60)),
            ..Fields::default()
        },
        invite: Vec::new(),
        hold: false,
    };
    let made = act_id(&acts::act(&parts, ANN, "atlas", create()).await.unwrap());
    assert_eq!(everything(store, desk.id).await.len(), 1);
    acts::undo(&parts, ANN, "atlas", made).await.unwrap();
    assert!(everything(store, desk.id).await.is_empty());
    assert!(matches!(
        acts::undo(&parts, ANN, "atlas", made).await,
        Err(Refusal::Missing(_))
    ));

    let made = act_id(&acts::act(&parts, ANN, "atlas", create()).await.unwrap());
    let event: Uuid = store.events(&[desk.id], at(0), at(24 * 60)).await.unwrap()[0].id;
    ops::edit_event(
        store,
        ANN,
        desk.id,
        event,
        &Edit {
            fields: Fields {
                title: Some("Gym, later".into()),
                ..Fields::default()
            },
            ..Edit::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        acts::undo(&parts, ANN, "atlas", made).await,
        Err(Refusal::Changed(_))
    ));
    assert_eq!(
        everything(store, desk.id).await.len(),
        1,
        "what changed since stays"
    );

    assert!(matches!(
        acts::undo(&parts, BOB, "atlas", made).await,
        Err(Refusal::Missing(_))
    ));
    assert!(matches!(
        acts::state(store, BOB, made).await,
        Err(Refusal::Missing(_))
    ));
    let stale = acts::act(
        &parts,
        ANN,
        "atlas",
        Act::Update {
            calendar: desk.id,
            event: event.to_string(),
            series: None,
            edit: Edit {
                fields: Fields {
                    title: Some("Too late".into()),
                    ..Fields::default()
                },
                revision: Some(1),
                ..Edit::default()
            },
        },
    )
    .await;
    assert!(matches!(stale, Err(Refusal::Changed(_))), "{stale:?}");
}

fn google_event(id: &str, start: &str, end: &str) -> Value {
    json!({
        "id": id, "summary": "Planning", "description": "Agenda", "location": "Room 2",
        "start": { "dateTime": start }, "end": { "dateTime": end }
    })
}

fn approved(
    id: Uuid,
    outcome: crate::approvals::ApprovalOutcome,
) -> Vec<(
    crate::approvals::PendingApproval,
    crate::approvals::ApprovalOutcome,
)> {
    vec![(
        crate::approvals::PendingApproval {
            requester_id: ANN.into(),
            agent_id: "atlas".into(),
            origin: Some(acts::ORIGIN.into()),
            ..crate::approvals::store::pending_fixture(&id.to_string())
        },
        outcome,
    )]
}

#[tokio::test]
async fn a_google_change_waits_for_the_card_and_is_made_by_the_go_ahead() {
    let mut tools = FakeTools::with([
        ("google.calendar.update", Ok(json!({ "id": "g1_20261222" }))),
        ("google.calendar.create", Ok(json!({ "id": "g9" }))),
    ]);
    tools.events = HashMap::from([
        (
            "g1_20261222",
            google_event(
                "g1_20261222",
                "2026-12-22T10:00:00Z",
                "2026-12-22T11:00:00Z",
            ),
        ),
        (
            "g1",
            google_event("g1", "2026-12-01T10:00:00Z", "2026-12-01T11:00:00Z"),
        ),
    ]);
    let (parts, tools) = parts(tools);
    let store = parts.store.as_ref();
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;

    let this = Act::Update {
        calendar: work.id,
        event: "g1_20261222".into(),
        series: Some("g1".into()),
        edit: Edit {
            fields: Fields {
                when: Some(timed(utc(2026, 12, 22, 14, 0), 90)),
                ..Fields::default()
            },
            scope: Scope::This,
            ..Edit::default()
        },
    };
    let answer = acts::act(&parts, ANN, "atlas", this).await.unwrap();
    let Answer::Asking { act: id, batch } = &answer else {
        panic!("a Google change waits for the person: {answer:?}");
    };
    assert_eq!(batch["id"], format!("batch-{id}"));
    let (owner, asked) = tools.asked.lock().unwrap()[0].clone();
    assert_eq!(
        (owner.as_str(), asked.tool.as_str(), asked.request),
        (ANN, "calendar.update_event", *id)
    );
    assert_eq!(asked.input["calendar"], format!("google:{}", work.id));
    assert!(asked.reason.contains("Work"));
    assert!(
        tools.called("google.calendar.update").is_empty(),
        "nothing is written before the go-ahead"
    );
    assert_eq!(
        store.act(ANN, *id).await.unwrap().unwrap().state,
        State::Asking
    );

    acts::decide(
        &parts,
        approved(*id, crate::approvals::ApprovalOutcome::Approved),
    )
    .await;
    let args = &tools.called("google.calendar.update")[0];
    assert_eq!(
        (&args["event_id"], &args["start"], &args["end"]),
        (
            &json!("g1_20261222"),
            &json!("2026-12-22T14:00:00+00:00"),
            &json!("2026-12-22T15:30:00+00:00")
        )
    );
    let done = store.act(ANN, *id).await.unwrap().unwrap();
    assert_eq!(done.state, State::Done);
    let Some(Act::Update { event, edit, .. }) = done.inverse.as_ref().and_then(|i| match i {
        Inverse::Ask { act, .. } => Some(act.as_ref()),
        Inverse::Desk(_) => None,
    }) else {
        panic!(
            "a Google change is taken back by asking again: {:?}",
            done.inverse
        );
    };
    assert_eq!(
        (
            event.as_str(),
            edit.fields.when,
            edit.fields.title.as_deref()
        ),
        (
            "g1_20261222",
            Some(timed(utc(2026, 12, 22, 10, 0), 60)),
            None
        )
    );
    assert!(acts::state(store, ANN, *id).await.unwrap()["undo_until"].is_string());

    acts::decide(
        &parts,
        approved(*id, crate::approvals::ApprovalOutcome::Approved),
    )
    .await;
    assert_eq!(
        tools.called("google.calendar.update").len(),
        1,
        "a decision makes it once"
    );

    let back = acts::undo(&parts, ANN, "atlas", *id).await.unwrap();
    assert!(
        matches!(back, Answer::Asking { .. }),
        "taking it back asks too"
    );
    let (_, again) = tools.asked.lock().unwrap()[1].clone();
    assert_eq!(again.input["event"], "g1_20261222");
    assert_eq!(again.input["when"]["start"], "2026-12-22T10:00:00Z");

    let all = Act::Update {
        calendar: work.id,
        event: "g1_20261222".into(),
        series: Some("g1".into()),
        edit: Edit {
            fields: Fields {
                when: Some(timed(utc(2026, 12, 22, 9, 0), 30)),
                ..Fields::default()
            },
            scope: Scope::All,
            ..Edit::default()
        },
    };
    let all = act_id(&acts::act(&parts, ANN, "atlas", all).await.unwrap());
    acts::decide(
        &parts,
        approved(all, crate::approvals::ApprovalOutcome::Approved),
    )
    .await;
    let args = &tools.called("google.calendar.update")[1];
    assert_eq!(
        (&args["event_id"], &args["start"], &args["end"]),
        (
            &json!("g1"),
            &json!("2026-12-01T09:00:00+00:00"),
            &json!("2026-12-01T09:30:00+00:00")
        ),
        "the series moves as the occurrence moved, from its own start"
    );
    let Some(Inverse::Ask { act, .. }) = store.act(ANN, all).await.unwrap().unwrap().inverse else {
        panic!("taken back on the series");
    };
    let Act::Update { event, edit, .. } = *act else {
        panic!("taken back on the series");
    };
    assert_eq!((event.as_str(), edit.scope), ("g1", Scope::All));

    let create = Act::Create {
        calendar: work.id,
        fields: Fields {
            title: Some("Review".into()),
            when: Some(timed(utc(2026, 12, 23, 10, 0), 30)),
            ..Fields::default()
        },
        invite: Vec::new(),
        hold: false,
    };
    let made = act_id(&acts::act(&parts, ANN, "atlas", create).await.unwrap());
    acts::decide(
        &parts,
        approved(made, crate::approvals::ApprovalOutcome::Approved),
    )
    .await;
    assert_eq!(
        store.act(ANN, made).await.unwrap().unwrap().inverse,
        Some(Inverse::Ask {
            act: Box::new(Act::Delete {
                calendar: work.id,
                event: "g9".into(),
                series: None,
                removal: Removal::default(),
            }),
            updated: None,
        })
    );
}

#[tokio::test]
async fn a_google_change_is_taken_back_only_while_google_has_it_as_it_was_left() {
    let stamped = |id: &str, updated: &str| {
        let mut event = google_event(id, "2026-12-22T10:00:00Z", "2026-12-22T11:00:00Z");
        event["updated"] = json!(updated);
        event
    };
    let mut fake = FakeTools::with([(
        "google.calendar.update",
        Ok(json!({ "id": "g2", "updated": "2026-12-22T09:00:00.000Z" })),
    )]);
    fake.events = HashMap::from([
        ("g2", stamped("g2", "2026-12-22T09:00:00.000Z")),
        ("g3", stamped("g3", "2026-12-22T09:30:00.000Z")),
    ]);
    let (parts, tools) = parts(fake);
    let store = parts.store.as_ref();
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    let moved = |event: &str| Act::Update {
        calendar: work.id,
        event: event.into(),
        series: None,
        edit: Edit {
            fields: Fields {
                when: Some(timed(utc(2026, 12, 22, 14, 0), 60)),
                ..Fields::default()
            },
            ..Edit::default()
        },
    };
    let made = |event: &'static str| {
        let parts = parts.clone();
        let act = moved(event);
        async move {
            let id = act_id(&acts::act(&parts, ANN, "atlas", act).await.unwrap());
            acts::decide(
                &parts,
                approved(id, crate::approvals::ApprovalOutcome::Approved),
            )
            .await;
            id
        }
    };

    let kept = made("g2").await;
    let back = acts::undo(&parts, ANN, "atlas", kept).await;
    assert!(
        matches!(back, Ok(Answer::Asking { .. })),
        "Google has it as it was left: {back:?}"
    );

    let changed_since = made("g3").await;
    let back = acts::undo(&parts, ANN, "atlas", changed_since).await;
    assert!(
        matches!(&back, Err(Refusal::Changed(_))),
        "changed in Google meanwhile: {back:?}"
    );
    assert_eq!(
        store.act(ANN, changed_since).await.unwrap().unwrap().state,
        State::Undone,
        "what changed since is not given back to be taken back again"
    );
    assert_eq!(
        tools.asked.lock().unwrap().len(),
        3,
        "two changes and one taking back are asked"
    );
}

#[tokio::test]
async fn moving_every_occurrence_of_a_mac_event_is_refused_before_anyone_is_asked() {
    let (parts, tools) = parts(FakeTools::default());
    let home = added(
        parts.store.as_ref(),
        new_calendar(
            ANN,
            Source::Mac {
                source: "iCloud".into(),
                calendar: "cal-home".into(),
            },
            "Home",
        ),
    )
    .await;
    let move_all = Act::Update {
        calendar: home.id,
        event: "d2".into(),
        series: None,
        edit: Edit {
            fields: Fields {
                when: Some(timed(utc(2026, 12, 22, 10, 0), 30)),
                ..Fields::default()
            },
            scope: Scope::All,
            occurrence: Some(utc(2026, 12, 22, 9, 0)),
            ..Edit::default()
        },
    };

    let refused = acts::act(&parts, ANN, "atlas", move_all).await;

    assert!(
        matches!(&refused, Err(Refusal::Invalid(said)) if said.contains("Calendar on the Mac")),
        "{refused:?}"
    );
    assert!(tools.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_google_change_said_no_to_lapsed_or_refused_is_never_made() {
    let mut fake = FakeTools::with([("google.calendar.update", Err("Google is down".into()))]);
    fake.events = HashMap::from([(
        "g1",
        google_event("g1", "2026-12-22T10:00:00Z", "2026-12-22T11:00:00Z"),
    )]);
    let (parts, tools) = parts(fake);
    let store = parts.store.as_ref();
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    let feed = added(
        store,
        new_calendar(ANN, link("https://example.com/a.ics"), "Holidays"),
    )
    .await;
    let move_to = |calendar: Uuid, scope: Scope| Act::Update {
        calendar,
        event: "g1".into(),
        series: Some("g0".into()),
        edit: Edit {
            fields: Fields {
                when: Some(timed(utc(2026, 12, 22, 14, 0), 60)),
                ..Fields::default()
            },
            scope,
            ..Edit::default()
        },
    };

    let following = acts::act(&parts, ANN, "atlas", move_to(work.id, Scope::Following)).await;
    assert!(
        matches!(&following, Err(Refusal::Invalid(said)) if said.contains("this and following")),
        "{following:?}"
    );
    let linked = acts::act(&parts, ANN, "atlas", move_to(feed.id, Scope::This)).await;
    assert!(
        matches!(&linked, Err(Refusal::Invalid(said)) if said.contains("only be read")),
        "{linked:?}"
    );
    let theirs = acts::act(&parts, BOB, "atlas", move_to(work.id, Scope::This)).await;
    assert!(matches!(theirs, Err(Refusal::Missing(_))));
    assert!(
        tools.asked.lock().unwrap().is_empty(),
        "nothing refused is asked"
    );

    let outcomes = [
        (
            crate::approvals::ApprovalOutcome::Denied,
            State::Refused,
            "said no",
        ),
        (
            crate::approvals::ApprovalOutcome::Expired,
            State::Refused,
            "in time",
        ),
        (
            crate::approvals::ApprovalOutcome::Approved,
            State::Failed,
            "Google is down",
        ),
    ];
    for (outcome, state, said) in outcomes {
        let id = act_id(
            &acts::act(&parts, ANN, "atlas", move_to(work.id, Scope::This))
                .await
                .unwrap(),
        );
        acts::decide(&parts, approved(id, outcome)).await;
        let ended = store.act(ANN, id).await.unwrap().unwrap();
        assert_eq!(ended.state, state);
        assert!(ended.said.unwrap().contains(said));
        assert!(acts::state(store, ANN, id).await.unwrap()["undo_until"].is_null());
        assert!(matches!(
            acts::undo(&parts, ANN, "atlas", id).await,
            Err(Refusal::Missing(_))
        ));
    }
    assert_eq!(
        tools.called("google.calendar.update").len(),
        1,
        "only the go-ahead writes"
    );
}

#[test]
fn only_the_calendars_changes_are_made_by_their_approvals() {
    let id = Uuid::new_v4();
    let (row, _) = approved(id, crate::approvals::ApprovalOutcome::Approved).remove(0);
    assert_eq!(acts::of(&row), Some(id));
    let agents = crate::approvals::PendingApproval {
        origin: None,
        ..row.clone()
    };
    assert_eq!(acts::of(&agents), None);
    let read: Act = serde_json::from_value(json!({ "update": {
        "calendar": id, "event": "e1", "when": { "start": "2026-12-22T10:00:00Z", "end": "2026-12-22T11:00:00Z" },
        "scope": "this", "occurrence": "2026-12-22T09:00:00Z"
    } }))
    .unwrap();
    assert_eq!(
        serde_json::from_value::<Act>(serde_json::to_value(&read).unwrap()).unwrap(),
        read
    );
}

fn acted(calendar: Uuid, state: State, at_minute: i64) -> Acted {
    Acted {
        id: Uuid::new_v4(),
        act: Act::Create {
            calendar,
            fields: Fields {
                title: Some("Gym".into()),
                when: Some(timed(at(18 * 60), 60)),
                ..Fields::default()
            },
            invite: Vec::new(),
            hold: false,
        },
        state,
        inverse: (state == State::Done).then(|| Inverse::Desk(vec![Write::Delete(Uuid::new_v4())])),
        said: None,
        at: at(at_minute),
        done_at: (state == State::Done).then(|| at(at_minute)),
    }
}

async fn changes_contract(store: &dyn CalendarStore) {
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    let done = acted(desk.id, State::Done, 0);
    assert!(store.keep_act(ANN, &done).await.unwrap());
    assert!(
        !store
            .keep_act(BOB, &acted(desk.id, State::Done, 0))
            .await
            .unwrap(),
        "only on your own calendar"
    );
    assert_eq!(store.act(ANN, done.id).await.unwrap(), Some(done.clone()));
    assert_eq!(store.act(BOB, done.id).await.unwrap(), None);

    let id = done.id;
    let taken = |owner: &'static str, since: i64| async move {
        store
            .take_undo(owner, id, at(since), at(2))
            .await
            .unwrap()
            .map(|a| (a.id, a.inverse))
    };
    assert_eq!(taken(ANN, 1).await, None, "too late");
    assert_eq!(taken(BOB, 0).await, None);
    assert_eq!(taken(ANN, 0).await, Some((done.id, done.inverse.clone())));
    assert_eq!(taken(ANN, 0).await, None, "taken back once");
    assert_eq!(
        store.act(ANN, done.id).await.unwrap().unwrap().state,
        State::Undone
    );
    store.untake_undo(done.id).await.unwrap();
    assert_eq!(
        taken(ANN, 0).await,
        Some((done.id, done.inverse.clone())),
        "given back when taking it back failed"
    );

    let asking = acted(work.id, State::Asking, 5);
    store.keep_act(ANN, &asking).await.unwrap();
    assert_eq!(
        store.take_undo(ANN, asking.id, at(0), at(6)).await.unwrap(),
        None,
        "not made yet"
    );
    let back = Inverse::Ask {
        act: Box::new(asking.act.clone()),
        updated: Some("2026-12-22T10:00:00.000Z".into()),
    };
    let ended = Ended::Done {
        inverse: Some(Box::new(back.clone())),
        said: None,
    };
    assert!(store.end_act(asking.id, &ended, at(7)).await.unwrap());
    assert!(
        !store
            .end_act(asking.id, &Ended::Failed("twice".into()), at(8))
            .await
            .unwrap(),
        "it ends once"
    );
    let made = store.act(ANN, asking.id).await.unwrap().unwrap();
    assert_eq!(
        (made.state, made.inverse, made.done_at),
        (State::Done, Some(back), Some(at(7)))
    );

    let stuck = acted(work.id, State::Asking, 10);
    let late = acted(work.id, State::Asking, 100);
    store.keep_act(ANN, &stuck).await.unwrap();
    store.keep_act(ANN, &late).await.unwrap();
    assert_eq!(
        store
            .tidy_acts(at(50), "It wasn't made.", at(-5))
            .await
            .unwrap(),
        [ANN.to_string()]
    );
    let failed = store.act(ANN, stuck.id).await.unwrap().unwrap();
    assert_eq!(
        (failed.state, failed.said.as_deref()),
        (State::Failed, Some("It wasn't made."))
    );
    assert_eq!(
        store.act(ANN, late.id).await.unwrap().unwrap().state,
        State::Asking
    );
    assert!(store
        .tidy_acts(at(50), "again", at(6))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store.act(ANN, done.id).await.unwrap(),
        None,
        "old changes are forgotten"
    );
    assert!(store.act(ANN, late.id).await.unwrap().is_some());

    store.remove(ANN, work.id).await.unwrap();
    assert_eq!(
        store.act(ANN, late.id).await.unwrap(),
        None,
        "a change goes with its calendar"
    );

    let event = kept(desk.id, "Dentist", timed(at(9 * 60), 30));
    store
        .apply(ANN, desk.id, &[Write::Insert(event.clone())], at(0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .apply(
                ANN,
                desk.id,
                &[
                    Write::Check {
                        id: event.id,
                        revision: 2
                    },
                    Write::Delete(event.id)
                ],
                at(1)
            )
            .await
            .unwrap(),
        Err(Refused::Changed)
    );
    assert_eq!(
        store
            .apply(
                ANN,
                desk.id,
                &[Write::Check {
                    id: Uuid::new_v4(),
                    revision: 1
                }],
                at(1)
            )
            .await
            .unwrap(),
        Err(Refused::Missing)
    );
    assert_eq!(
        store.series(desk.id, event.id).await.unwrap().len(),
        1,
        "a refused check keeps everything"
    );
    store
        .apply(
            ANN,
            desk.id,
            &[
                Write::Check {
                    id: event.id,
                    revision: 1,
                },
                Write::Delete(event.id),
            ],
            at(1),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(store.series(desk.id, event.id).await.unwrap().is_empty());

    let kept_change = acted(desk.id, State::Done, 0);
    store.keep_act(ANN, &kept_change).await.unwrap();
    store.reassign(ANN, BOB).await.unwrap();
    assert!(
        store.act(BOB, kept_change.id).await.unwrap().is_some(),
        "a change follows its calendar"
    );
    store.forget(BOB).await.unwrap();
    assert_eq!(store.act(BOB, kept_change.id).await.unwrap(), None);
}

#[tokio::test]
async fn the_memory_calendars_keep_changes_to_take_back() {
    changes_contract(&MemoryCalendars::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_calendars_keep_changes_to_take_back() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresCalendars::build_pool,
        |pool| async move {
            changes_contract(
                &super::postgres::PostgresCalendars::with_pool(pool)
                    .await
                    .unwrap(),
            )
            .await;
        },
    )
    .await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn two_replicas_take_a_change_back_once() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresCalendars::build_pool,
        |pool| async move {
            let a = super::postgres::PostgresCalendars::with_pool(pool.clone())
                .await
                .unwrap();
            let b = super::postgres::PostgresCalendars::with_pool(pool)
                .await
                .unwrap();
            let desk = added(&a, new_calendar(ANN, Source::Desk, "Personal")).await;
            let done = acted(desk.id, State::Done, 0);
            a.keep_act(ANN, &done).await.unwrap();
            let (one, two) = tokio::join!(
                a.take_undo(ANN, done.id, at(0), at(1)),
                b.take_undo(ANN, done.id, at(0), at(1))
            );
            assert_eq!(
                [one.unwrap(), two.unwrap()]
                    .iter()
                    .filter(|t| t.is_some())
                    .count(),
                1
            );
        },
    )
    .await;
}
