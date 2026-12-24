use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};

use super::acts::{Act, Answer, State};
use super::ops::{Teammates, MAX_TEAMMATES};
use super::*;

fn in_desk() -> DeskScope {
    DeskScope {
        target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
        attended: true,
        relayed: false,
        relayed_by: None,
        owner: ANN.into(),
    }
}

fn freebusy() -> FakeTools {
    FakeTools::with([(
        "google.calendar.freebusy",
        Ok(json!({ "calendars": {
            "sam@example.com": { "busy": [
                { "start": "2026-12-24T09:00:00Z", "end": "2026-12-24T12:00:00Z" }
            ] },
            "lee@example.com": { "errors": [{ "domain": "global", "reason": "notFound" }], "busy": [] }
        } })),
    )])
}

fn made(answer: &Answer) -> Uuid {
    match answer {
        Answer::Done { act, .. } | Answer::Asking { act, .. } => *act,
    }
}

#[test]
fn teammates_are_addresses_each_once_and_twenty_at_most() {
    let checked = |people: &[&str]| {
        Teammates {
            people: people.iter().map(|p| (*p).to_string()).collect(),
            account: None,
        }
        .checked()
    };
    assert_eq!(
        checked(&[" Sam@Example.com", "sam@example.com", "lee@example.com"])
            .unwrap()
            .people,
        ["sam@example.com", "lee@example.com"]
    );
    for wrong in [
        "sam",
        "sam@localhost",
        "@example.com",
        "sam smith@example.com",
        "sam\"@example.com",
        "sam,lee@example.com",
        "sam@lee@example.com",
    ] {
        assert!(
            matches!(checked(&[wrong]), Err(Refusal::Invalid(said)) if said.contains("isn't an email address")),
            "{wrong}"
        );
    }
    let many: Vec<String> = (0..=MAX_TEAMMATES)
        .map(|n| format!("p{n}@example.com"))
        .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert!(matches!(checked(&many), Err(Refusal::Invalid(said)) if said.contains("at most 20")));
}

#[tokio::test]
async fn free_time_says_each_teammate_in_order_and_who_google_cannot_see() {
    let (parts, tools) = parts(freebusy());
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    ops::create_event(
        store,
        ANN,
        desk.id,
        &Fields {
            title: Some("Dentist".into()),
            when: Some(timed(utc(2026, 12, 24, 13, 0), 60)),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
    ops::create_event(
        store,
        ANN,
        desk.id,
        &Fields {
            title: Some("Reading".into()),
            when: Some(timed(utc(2026, 12, 24, 15, 0), 30)),
            busy: Some(false),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
    let window = Window::new(utc(2026, 12, 24, 0, 0), utc(2026, 12, 25, 0, 0), london()).unwrap();
    let found = ops::free(
        &parts,
        ANN,
        "atlas",
        &window,
        Wanted::default(),
        std::slice::from_ref(&desk),
        Teammates {
            people: vec!["lee@example.com".into(), "sam@example.com".into()],
            account: Some("work".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        tools.called("google.calendar.freebusy")[0]["workspace"],
        "work"
    );
    assert_eq!(
        found
            .teammates
            .iter()
            .map(|t| (t.email.as_str(), t.busy.len(), t.problem.is_some()))
            .collect::<Vec<_>>(),
        [("lee@example.com", 0, true), ("sam@example.com", 1, false)]
    );
    assert_eq!(
        found.teammates[0].problem.as_deref(),
        Some("Google can't see when lee@example.com is busy, so they aren't counted.")
    );
    assert_eq!(
        found
            .slots
            .iter()
            .map(|s| (s.start.hour(), s.end.hour()))
            .collect::<Vec<_>>(),
        [(12, 13), (14, 17)],
        "Sam's morning and the dentist are kept clear of; free events aren't"
    );
    let busy: Vec<_> = combined::busy_occurrences(&found.read, &window)
        .map(|(o, span)| (o.title.as_str(), o.calendar, span.start.hour()))
        .collect();
    assert_eq!(busy, [("Dentist", desk.id, 13)]);
}

#[tokio::test]
async fn a_free_time_card_is_a_line_desk_draws_and_elsewhere_the_free_times_in_words() {
    let (parts, tools) = parts(freebusy());
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    let home = added(
        store,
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
    let feed = added(
        store,
        new_calendar(ANN, link("https://example.com/f.ics"), "Rota"),
    )
    .await;
    ops::create_event(
        store,
        ANN,
        desk.id,
        &Fields {
            title: Some("Dentist".into()),
            when: Some(timed(utc(2026, 12, 24, 13, 0), 60)),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
    let show = tool(&parts, "calendar.show");
    let ask = json!({
        "from": "2026-12-24", "to": "2026-12-25", "zone": LONDON,
        "calendars": [format!("desk:{}", desk.id)],
        "people": ["Sam@Example.com", "sam@example.com", "lee@example.com"],
        "calendar": format!("google:{}", work.id),
        "title": "Team \"time\"\n  now",
    });

    let drawn = workforce_agent::runner::with_desk(Some(in_desk()), call(&show, ask.clone())).await;
    assert!(drawn.success, "{:?}", drawn.error);
    assert_eq!(
        drawn.output["line"],
        format!(
            "::calendar[Free time, Thursday 24 December]{{from=\"2026-12-24T00:00:00+00:00\" \
             to=\"2026-12-25T00:00:00+00:00\" zone=\"Europe/London\" minutes=\"60\" \
             day_start=\"09:00\" day_end=\"17:00\" people=\"sam@example.com,lee@example.com\" \
             calendars=\"{}\" calendar=\"google:{}\" title=\"Team time now\"}}",
            desk.id, work.id
        )
    );
    assert!(drawn.output["said"]
        .as_str()
        .unwrap()
        .contains("on a line of its own"));
    assert!(
        tools.called("google.calendar.freebusy").is_empty(),
        "Desk's card reads for itself"
    );

    let week = workforce_agent::runner::with_desk(
        Some(in_desk()),
        call(
            &show,
            json!({ "from": "2026-12-21", "to": "2026-12-26", "zone": LONDON, "minutes": 30 }),
        ),
    )
    .await;
    let line = week.output["line"].as_str().unwrap();
    assert!(
        line.starts_with("::calendar[Free time, Mon 21 Dec – Fri 25 Dec]{"),
        "{line}"
    );
    assert!(line.contains(" minutes=\"30\" ") && !line.contains("people="));

    let words = call(&show, ask.clone()).await;
    assert!(words.success, "{:?}", words.error);
    assert_eq!(
        words.output["line"],
        "Free for everyone (Europe/London): Thu 24 Dec 12:00 – 13:00, Thu 24 Dec 14:00 – 17:00. \
         Google can't see when lee@example.com is busy, so they aren't counted."
    );

    let refused = |patch: Value| {
        let mut asked = ask.clone();
        asked
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        let show = &show;
        async move { call(show, asked).await.error.unwrap_or_default() }
    };
    assert!(refused(json!({ "to": "2027-01-02" }))
        .await
        .contains("at most 7 days"));
    assert!(refused(json!({ "calendar": format!("ics:{}", feed.id) }))
        .await
        .contains("can only be read"));
    assert!(refused(json!({ "calendar": format!("desk:{}", work.id) }))
        .await
        .contains("use it as calendar.list gives it"));
    assert!(refused(json!({ "people": ["sam"] }))
        .await
        .contains("isn't an email address"));
    assert!(refused(json!({ "minutes": 2 }))
        .await
        .contains("5 minutes to a day"));

    let unseen = call(
        &tool(&parts, "calendar.free_time"),
        json!({ "from": "2026-12-24", "to": "2026-12-25", "zone": LONDON, "people": ["lee@example.com"] }),
    )
    .await;
    assert_eq!(
        unseen.output["unseen"],
        json!(["Google can't see when lee@example.com is busy, so they aren't counted."])
    );

    assert!(matches!(
        show.reach(&ask),
        Some(workforce_agent::tools::Reach::Reads)
    ));
    assert!(show.reads_outside_content());
    assert_eq!(show.approval_requirement_for(&ask), None);
    assert!(matches!(
        show.effect(&ask),
        workforce_core::computer::Effect::None
    ));
}

#[tokio::test]
async fn a_hold_or_invite_from_the_card_is_made_as_the_tool_makes_it() {
    let (parts, tools) = parts(FakeTools::with([(
        "google.calendar.create",
        Ok(json!({ "id": "g7" })),
    )]));
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    let home = added(
        store,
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
    let create = |calendar: Uuid, invite: &[&str], hold: bool| Act::Create {
        calendar,
        fields: Fields {
            title: Some("Team time".into()),
            when: Some(timed(utc(2026, 12, 24, 14, 0), 60)),
            ..Fields::default()
        },
        invite: invite.iter().map(|p| (*p).to_string()).collect(),
        hold,
    };

    let held = made(
        &acts::act(&parts, ANN, "atlas", create(desk.id, &[], true))
            .await
            .unwrap(),
    );
    let events = store
        .events(&[desk.id], at(0), at(7 * 24 * 60))
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .map(|k| (k.title.as_str(), k.busy))
            .collect::<Vec<_>>(),
        [("Team time (hold)", true)]
    );
    acts::undo(&parts, ANN, "atlas", held).await.unwrap();
    assert!(store
        .events(&[desk.id], at(0), at(7 * 24 * 60))
        .await
        .unwrap()
        .is_empty());

    for (act, said) in [
        (
            create(desk.id, &["sam@example.com"], true),
            "A hold has no guests",
        ),
        (
            create(work.id, &["sam@example.com"], true),
            "A hold has no guests",
        ),
        (
            create(desk.id, &["sam@example.com"], false),
            "can't send invitations",
        ),
        (
            create(home.id, &["sam@example.com"], false),
            "Invitations go out from Google calendars",
        ),
        (
            create(work.id, &["sam\"@example.com"], false),
            "isn't an email address",
        ),
    ] {
        assert!(
            matches!(acts::act(&parts, ANN, "atlas", act).await, Err(Refusal::Invalid(s)) if s.contains(said)),
            "{said}"
        );
    }
    assert!(store
        .events(&[desk.id], at(0), at(7 * 24 * 60))
        .await
        .unwrap()
        .is_empty());
    assert!(tools.asked.lock().unwrap().is_empty(), "nobody is asked");

    let invited = acts::act(
        &parts,
        ANN,
        "atlas",
        create(work.id, &["sam@example.com"], false),
    )
    .await
    .unwrap();
    let Answer::Asking { act: id, .. } = invited else {
        panic!("an invitation waits for the person: {invited:?}");
    };
    let (_, asked) = tools.asked.lock().unwrap()[0].clone();
    assert_eq!(asked.input["invite"], json!(["sam@example.com"]));
    let card = tool(&parts, "calendar.create_event")
        .approval_view(&asked.input)
        .unwrap();
    assert!(card
        .fields
        .iter()
        .any(|f| f.label == "Invites" && f.value == "sam@example.com"));
    acts::decide(
        &parts,
        vec![(
            crate::approvals::PendingApproval {
                requester_id: ANN.into(),
                agent_id: "atlas".into(),
                origin: Some(acts::ORIGIN.into()),
                ..crate::approvals::store::pending_fixture(&id.to_string())
            },
            crate::approvals::ApprovalOutcome::Approved,
        )],
    )
    .await;
    let args = &tools.called("google.calendar.create")[0];
    assert_eq!(
        (&args["summary"], &args["attendees"], &args["send_updates"]),
        (
            &json!("Team time"),
            &json!(["sam@example.com"]),
            &json!("all")
        )
    );
    assert_eq!(
        store.act(ANN, id).await.unwrap().unwrap().state,
        State::Done
    );

    let kept: Act = serde_json::from_value(json!({
        "create": { "calendar": desk.id, "title": "Gym" }
    }))
    .unwrap();
    assert!(matches!(&kept, Act::Create { invite, hold: false, .. } if invite.is_empty()));
    assert_eq!(
        serde_json::to_value(&kept).unwrap(),
        json!({ "create": { "calendar": desk.id, "title": "Gym" } }),
        "a change kept before invitations reads and writes as it did"
    );
}
