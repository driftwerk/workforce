use wiremock::matchers::{basic_auth, body_string_contains, header, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::caldav::{self, Failed, REFUSED};
use super::super::icloud::{self, Accounts};
use super::*;

const APPLE_ID: &str = "ann@icloud.com";
const PASSWORD: &str = "abcd-efgh-ijkl-mnop";

fn login() -> Login {
    Login {
        apple_id: APPLE_ID.into(),
        password: PASSWORD.into(),
    }
}

fn dav(server: &MockServer) -> Dav {
    Dav::at(url::Url::parse(&server.uri()).unwrap(), |_| true)
}

fn multistatus(responses: &str) -> ResponseTemplate {
    ResponseTemplate::new(207).set_body_string(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:CS="http://calendarserver.org/ns/" xmlns:A="http://apple.com/ns/ical/">{responses}</multistatus>"#
    ))
}

fn ok(href: &str, prop: &str) -> String {
    format!(
        "<response><href>{href}</href><propstat><prop>{prop}</prop><status>HTTP/1.1 200 OK</status></propstat></response>"
    )
}

fn data(href: &str, etag: &str, ics: &str) -> String {
    ok(
        href,
        &format!(
            "<getetag>{}</getetag><C:calendar-data>{}</C:calendar-data>",
            quick_xml::escape::escape(etag),
            quick_xml::escape::escape(ics)
        ),
    )
}

const HOME: &str = "/123/calendars/home/";

fn vevent(uid: &str, summary: &str, start: &str, extra: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//iCloud//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20261201T000000Z\r\nSUMMARY:{summary}\r\nDTSTART;TZID=Europe/London:{start}\r\nDURATION:PT1H\r\n{extra}END:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

fn lunch() -> String {
    vevent("u1", "Lunch", "20261221T120000", "")
}

fn standup() -> String {
    vevent(
        "u2",
        "Standup",
        "20261221T090000",
        "RRULE:FREQ=DAILY;COUNT=5\r\n",
    )
}

/// The principal and calendar home a real iCloud answers with, and a 401
/// for any other password.
async fn discovery(server: &MockServer) {
    Mock::given(method("PROPFIND"))
        .and(path("/"))
        .and(basic_auth(APPLE_ID, PASSWORD))
        .and(body_string_contains("current-user-principal"))
        .respond_with(multistatus(&ok(
            "/",
            "<current-user-principal><href>/123/principal/</href></current-user-principal>",
        )))
        .mount(server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/123/principal/"))
        .and(basic_auth(APPLE_ID, PASSWORD))
        .and(body_string_contains("calendar-home-set"))
        .respond_with(multistatus(&ok(
            "/123/principal/",
            "<C:calendar-home-set><href>/123/calendars/</href></C:calendar-home-set>",
        )))
        .mount(server)
        .await;
    let comps = |names: &[&str]| {
        names
            .iter()
            .map(|n| format!(r#"<C:comp name="{n}"/>"#))
            .collect::<String>()
    };
    let calendar = |name: &str, colour: &str, comps: String, privilege: &str| {
        format!(
            "<resourcetype><collection/><C:calendar/></resourcetype><displayname>{name}</displayname>\
             <A:calendar-color>{colour}</A:calendar-color><C:supported-calendar-component-set>{comps}</C:supported-calendar-component-set>\
             <current-user-privilege-set><privilege><read/></privilege>{privilege}</current-user-privilege-set>"
        )
    };
    Mock::given(method("PROPFIND"))
        .and(path("/123/calendars/"))
        .and(header("Depth", "1"))
        .and(basic_auth(APPLE_ID, PASSWORD))
        .respond_with(multistatus(
            &[
                ok(
                    "/123/calendars/",
                    "<resourcetype><collection/></resourcetype>",
                ),
                ok(
                    HOME,
                    &calendar(
                        "Home &amp; Family",
                        "#FF2968FF",
                        comps(&["VEVENT"]),
                        "<privilege><write/></privilege>",
                    ),
                ),
                ok(
                    "/123/calendars/tasks/",
                    &calendar("Reminders", "#000000", comps(&["VTODO"]), ""),
                ),
                ok(
                    "/123/calendars/shared/",
                    &calendar("Club", "#63DA38", comps(&["VEVENT", "VTODO"]), ""),
                ),
            ]
            .concat(),
        ))
        .mount(server)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(401))
        .with_priority(10)
        .mount(server)
        .await;
}

#[tokio::test]
async fn icloud_calendars_are_found_from_the_principal_and_a_wrong_password_is_said_plainly() {
    let server = MockServer::start().await;
    discovery(&server).await;
    let (parts, _) = parts_at(FakeTools::default(), dav(&server));
    let store = parts.store.as_ref();
    assert_eq!(
        icloud::accounts(&parts.icloud, store, ANN).await.unwrap(),
        Accounts::default()
    );
    let wrong = icloud::connect(
        &parts.icloud,
        store,
        ANN,
        Login {
            password: "nope".into(),
            ..login()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(wrong.said(), REFUSED);
    assert!(
        parts.icloud.keys.logins(ANN).is_empty(),
        "a refused password isn't kept"
    );

    let typed = icloud::login_of(&format!(" {APPLE_ID} "), &format!(" {PASSWORD}\n")).unwrap();
    assert_eq!(typed, login());
    assert!(icloud::login_of("ann", PASSWORD).is_err());
    assert!(icloud::login_of(APPLE_ID, " ").is_err());
    assert!(icloud::login_of("ann/x@icloud.com", PASSWORD).is_err());
    assert_eq!(
        icloud::login_of("Ann@iCloud.com", PASSWORD).unwrap(),
        login(),
        "an Apple ID is kept as one, however it was typed"
    );

    let connected = icloud::connect(&parts.icloud, store, ANN, typed)
        .await
        .unwrap();
    let [account] = connected.accounts.as_slice() else {
        panic!("one Apple ID: {connected:?}");
    };
    assert_eq!(account.account, APPLE_ID);
    let listed: Vec<(&str, i16, bool)> = account
        .calendars
        .iter()
        .map(|c| (c.name.as_str(), c.colour, c.writable))
        .collect();
    assert_eq!(listed, [("Home & Family", 5, true), ("Club", 3, false)]);
    assert_eq!(account.calendars[0].id, format!("{}{HOME}", server.uri()));

    let home = ops::add(
        &parts,
        ANN,
        "atlas",
        Adding::Caldav {
            calendar: "home & family".into(),
            account: None,
            name: Some("Family".into()),
            colour: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        home.source,
        Source::Caldav {
            account: APPLE_ID.into(),
            calendar: format!("{}{HOME}", server.uri()),
        }
    );
    assert_eq!(
        (home.name.as_str(), home.colour, home.writable),
        ("Family", 5, true)
    );
    let again = icloud::accounts(&parts.icloud, store, ANN).await.unwrap();
    assert_eq!(again.accounts[0].calendars[0].added, Some(home.id));
    assert!(
        !store
            .take_due(Utc::now(), TimeDelta::minutes(2), 8)
            .await
            .unwrap()
            .is_empty(),
        "an iCloud calendar is fetched in turn, by one replica at a time, as links are"
    );

    icloud::forget(&parts.icloud, ANN, APPLE_ID).unwrap();
    assert!(parts.icloud.keys.logins(ANN).is_empty());
    let refused = ops::add(
        &parts,
        ANN,
        "atlas",
        Adding::Caldav {
            calendar: "Club".into(),
            account: None,
            name: None,
            colour: None,
        },
    )
    .await
    .unwrap_err();
    assert!(refused.said().contains("iCloud by password"));
}

fn versions(token: Option<&str>, ctag: &str) -> ResponseTemplate {
    multistatus(&ok(
        HOME,
        &format!(
            "{}<CS:getctag>{ctag}</CS:getctag>",
            token.map_or(String::new(), |t| format!("<sync-token>{t}</sync-token>"))
        ),
    ))
}

async fn fetched(
    parts: &Parts,
    home: &Calendar,
    etag: Option<&str>,
    modified: Option<&str>,
) -> bool {
    let due = Due {
        calendar: home.clone(),
        failures: 0,
        etag: etag.map(str::to_string),
        modified: modified.map(str::to_string),
    };
    refresh::refresh(
        parts.store.as_ref(),
        &Links(Mutex::new(Vec::new())),
        &parts.icloud,
        due,
    )
    .await
    .unwrap()
}

async fn icloud_home(server: &MockServer) -> (Parts, Calendar) {
    let (parts, _) = parts_at(FakeTools::default(), dav(server));
    parts.icloud.keys.keep(ANN, &login()).unwrap();
    let home = added(
        parts.store.as_ref(),
        new_calendar(
            ANN,
            Source::Caldav {
                account: APPLE_ID.into(),
                calendar: format!("{}{HOME}", server.uri()),
            },
            "Home",
        ),
    )
    .await;
    (parts, home)
}

async fn titles(parts: &Parts, home: &Calendar) -> Vec<String> {
    let read = ops::events(
        parts,
        &window(utc(2026, 12, 21, 0, 0), 7),
        std::slice::from_ref(home),
    )
    .await;
    assert!(read.problems.is_empty(), "{:?}", read.problems);
    read.occurrences.into_iter().map(|o| o.title).collect()
}

#[tokio::test]
async fn an_icloud_calendar_is_kept_by_its_sync_token_and_reads_only_what_changed() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path(HOME))
        .and(body_string_contains("getctag"))
        .respond_with(versions(Some("https://example.com/sync/1"), "c1"))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-query"))
        .and(body_string_contains("calendar-data"))
        .respond_with(multistatus(
            &[
                data(&format!("{HOME}a.ics"), "\"e1\"", &lunch()),
                data(&format!("{HOME}b.ics"), "\"e2\"", &standup()),
            ]
            .concat(),
        ))
        .mount(&server)
        .await;
    let (parts, home) = icloud_home(&server).await;
    assert!(fetched(&parts, &home, None, None).await);
    let snap = parts.store.snapshots(&[home.id]).await.unwrap().remove(0);
    assert_eq!(
        (snap.etag.as_deref(), snap.modified.as_deref()),
        (Some("https://example.com/sync/1"), Some("c1"))
    );
    let mut items = parts.store.items(home.id).await.unwrap();
    items.sort_by(|a, b| a.href.cmp(&b.href));
    assert_eq!(
        items
            .iter()
            .map(|i| (i.uid.as_str(), i.etag.as_str()))
            .collect::<Vec<_>>(),
        [("u1", "\"e1\""), ("u2", "\"e2\"")]
    );
    let shown = titles(&parts, &home).await;
    assert_eq!(shown.iter().filter(|t| *t == "Standup").count(), 5);
    assert!(shown.contains(&"Lunch".to_string()));

    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("sync-collection"))
        .and(body_string_contains("https://example.com/sync/1"))
        .respond_with(multistatus(&format!(
            "{}{}<response><href>{HOME}a.ics</href><status>HTTP/1.1 404 Not Found</status></response><sync-token>https://example.com/sync/2</sync-token>",
            ok(&format!("{HOME}b.ics"), "<getetag>\"e3\"</getetag>"),
            ok(&format!("{HOME}c.ics"), "<getetag>\"e4\"</getetag>"),
        )))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-multiget"))
        .respond_with(multistatus(
            &[
                data(
                    &format!("{HOME}b.ics"),
                    "\"e3\"",
                    &vevent(
                        "u2",
                        "Standup",
                        "20261221T093000",
                        "RRULE:FREQ=DAILY;COUNT=2\r\n",
                    ),
                ),
                data(
                    &format!("{HOME}c.ics"),
                    "\"e4\"",
                    &vevent("u3", "Dentist", "20261223T150000", ""),
                ),
            ]
            .concat(),
        ))
        .mount(&server)
        .await;
    assert!(
        fetched(
            &parts,
            &home,
            Some("https://example.com/sync/1"),
            Some("c1")
        )
        .await
    );
    let mut shown = titles(&parts, &home).await;
    shown.sort();
    assert_eq!(shown, ["Dentist", "Standup", "Standup"]);
    let snap = parts.store.snapshots(&[home.id]).await.unwrap().remove(0);
    assert_eq!(snap.etag.as_deref(), Some("https://example.com/sync/2"));
    assert_eq!(parts.store.items(home.id).await.unwrap().len(), 2);

    let stale = MockServer::start().await;
    Mock::given(method("REPORT"))
        .and(body_string_contains("sync-collection"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_string(r#"<error xmlns="DAV:"><valid-sync-token/></error>"#),
        )
        .mount(&stale)
        .await;
    assert_eq!(
        dav(&stale).since(&login(), HOME, "old").await.unwrap_err(),
        Failed::Stale
    );
}

#[tokio::test]
async fn without_a_sync_token_an_icloud_calendar_is_kept_by_its_ctag_and_etags() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path(HOME))
        .respond_with(versions(None, "c1"))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path(HOME))
        .respond_with(versions(None, "c2"))
        .with_priority(2)
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-data"))
        .and(body_string_contains("calendar-query"))
        .respond_with(multistatus(
            &[
                data(&format!("{HOME}a.ics"), "\"e1\"", &lunch()),
                data(&format!("{HOME}b.ics"), "\"e2\"", &standup()),
            ]
            .concat(),
        ))
        .mount(&server)
        .await;
    let (parts, home) = icloud_home(&server).await;
    assert!(fetched(&parts, &home, None, None).await);
    assert!(
        !fetched(&parts, &home, None, Some("c1")).await,
        "the same ctag reads nothing more"
    );

    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-query"))
        .respond_with(multistatus(&ok(
            &format!("{HOME}a.ics"),
            "<getetag>\"e5\"</getetag>",
        )))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-multiget"))
        .and(body_string_contains("a.ics"))
        .respond_with(multistatus(&data(
            &format!("{HOME}a.ics"),
            "\"e5\"",
            &vevent("u1", "Long lunch", "20261221T120000", ""),
        )))
        .mount(&server)
        .await;
    assert!(fetched(&parts, &home, None, Some("c1")).await);
    assert_eq!(titles(&parts, &home).await, ["Long lunch"]);
    let snap = parts.store.snapshots(&[home.id]).await.unwrap().remove(0);
    assert_eq!(snap.modified.as_deref(), Some("c2"));
}

#[tokio::test]
async fn agents_write_icloud_events_over_the_version_read_once_the_person_lets_them() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path(HOME))
        .respond_with(versions(Some("t1"), "c1"))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-query"))
        .respond_with(multistatus(
            &[
                data(&format!("{HOME}a.ics"), "\"e1\"", &lunch()),
                data(&format!("{HOME}b.ics"), "\"e2\"", &standup()),
            ]
            .concat(),
        ))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-multiget"))
        .and(body_string_contains("a.ics"))
        .respond_with(multistatus(&data(
            &format!("{HOME}a.ics"),
            "\"e1\"",
            &lunch(),
        )))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-multiget"))
        .and(body_string_contains("b.ics"))
        .respond_with(multistatus(&data(
            &format!("{HOME}b.ics"),
            "\"e2\"",
            &standup(),
        )))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("{HOME}a.ics")))
        .and(header("If-Match", "\"e1\""))
        .and(body_string_contains("SUMMARY:Lunch with Sam"))
        .and(body_string_contains(
            "DTSTART;TZID=Europe/London:20261221T130000",
        ))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"e6\""))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("{HOME}a.ics")))
        .respond_with(ResponseTemplate::new(412))
        .with_priority(10)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("{HOME}b.ics")))
        .and(header("If-Match", "\"e2\""))
        .and(body_string_contains(
            "EXDATE;TZID=Europe/London:20261223T090000",
        ))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex(r"^/123/calendars/home/[0-9a-f-]+@desk\.ics$"))
        .and(header("If-None-Match", "*"))
        .and(body_string_contains("SUMMARY:Gym"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;
    let (parts, home) = icloud_home(&server).await;
    assert!(fetched(&parts, &home, None, None).await);
    let reference = format!("caldav:{}", home.id);

    let update = tool(&parts, "calendar.update_event");
    let retime = json!({
        "calendar": reference, "event": "u1", "title": "Lunch with Sam",
        "when": { "start": "2026-12-21T13:00:00Z", "end": "2026-12-21T14:00:00Z" }
    });
    assert!(update.approval_requirement_for(&retime).is_some());
    let done = call(&update, retime.clone()).await;
    assert!(done.success, "{:?}", done.error);
    let snap = parts.store.snapshots(&[home.id]).await.unwrap().remove(0);
    assert!(
        snap.next_at <= Utc::now(),
        "a write has the calendar read again at once"
    );

    let changed = call(&update, retime).await;
    assert_eq!(changed.error.unwrap(), Failed::Changed.said());

    let skipped = call(
        &tool(&parts, "calendar.delete_event"),
        json!({ "calendar": reference, "event": "u2", "scope": "this", "occurrence": "2026-12-23T09:00:00Z" }),
    )
    .await;
    assert!(skipped.success, "{:?}", skipped.error);

    let create = tool(&parts, "calendar.create_event");
    let gym = json!({
        "calendar": reference, "title": "Gym",
        "when": { "start": "2026-12-22T18:00:00Z", "end": "2026-12-22T19:00:00Z" }
    });
    assert!(create.approval_requirement_for(&gym).is_some());
    let made = call(&create, gym).await;
    assert!(made.success, "{:?}", made.error);
    let invited = call(
        &create,
        json!({
            "calendar": reference, "title": "Party", "invite": ["sam@example.com"],
            "when": { "date": "2026-12-31", "until": "2027-01-01" }
        }),
    )
    .await;
    assert!(invited.error.unwrap().contains("Google"));

    let puts = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "PUT")
        .count();
    assert_eq!(puts, 4);
    assert!(caldav::icloud_host(
        &url::Url::parse("https://p42-caldav.icloud.com/").unwrap()
    ));
    assert!(!caldav::icloud_host(
        &url::Url::parse("http://caldav.icloud.com/").unwrap()
    ));
    assert!(!caldav::icloud_host(
        &url::Url::parse("https://icloud.com.example.com/").unwrap()
    ));
}

async fn items_contract(store: &dyn CalendarStore) {
    let home = added(
        store,
        new_calendar(
            ANN,
            Source::Caldav {
                account: APPLE_ID.into(),
                calendar: "https://caldav.icloud.com/123/calendars/home/".into(),
            },
            "Home",
        ),
    )
    .await;
    let item = |href: &str, etag: &str| Item {
        href: href.into(),
        etag: etag.into(),
        uid: href.trim_end_matches(".ics").into(),
        unknown: Vec::new(),
    };
    let settled = |items: Option<Vec<Item>>| Settled::Fetched {
        events: Vec::new(),
        note: None,
        etag: Some("t1".into()),
        modified: Some("c1".into()),
        items,
        at: at(1),
        next_at: at(16),
    };
    store
        .settle(
            home.id,
            &settled(Some(vec![item("a.ics", "1"), item("b.ics", "1")])),
        )
        .await
        .unwrap();
    store
        .settle(home.id, &settled(Some(vec![item("b.ics", "2")])))
        .await
        .unwrap();
    assert_eq!(store.items(home.id).await.unwrap(), [item("b.ics", "2")]);
    store.settle(home.id, &settled(None)).await.unwrap();
    assert_eq!(
        store.items(home.id).await.unwrap(),
        [item("b.ics", "2")],
        "a settle without resources keeps those kept"
    );
    assert!(store
        .take_due(at(2), TimeDelta::minutes(2), 8)
        .await
        .unwrap()
        .is_empty());
    store.due_now(home.id, at(2)).await.unwrap();
    let due = store
        .take_due(at(2), TimeDelta::minutes(2), 8)
        .await
        .unwrap();
    assert_eq!(
        due.iter()
            .map(|d| (d.calendar.id, d.etag.as_deref(), d.modified.as_deref()))
            .collect::<Vec<_>>(),
        [(home.id, Some("t1"), Some("c1"))]
    );
    assert!(store.remove(ANN, home.id).await.unwrap());
    assert!(store.items(home.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_memory_calendars_keep_an_icloud_calendars_resources() {
    items_contract(&MemoryCalendars::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_calendars_keep_an_icloud_calendars_resources() {
    workforce_postgres::test_support::with_test_pool(
        super::super::postgres::PostgresCalendars::build_pool,
        |pool| async move {
            items_contract(
                &super::super::postgres::PostgresCalendars::with_pool(pool)
                    .await
                    .unwrap(),
            )
            .await;
        },
    )
    .await;
}

#[tokio::test]
async fn several_apple_ids_are_kept_side_by_side_and_each_calendar_reads_with_its_own() {
    let server = MockServer::start().await;
    discovery(&server).await;
    let (parts, _) = parts_at(FakeTools::default(), dav(&server));
    let store = parts.store.as_ref();
    let other = Login {
        apple_id: "ann.work@icloud.com".into(),
        password: "zzzz-zzzz-zzzz-zzzz".into(),
    };
    parts.icloud.keys.keep(ANN, &login()).unwrap();
    parts.icloud.keys.keep(ANN, &other).unwrap();
    let listed = icloud::accounts(&parts.icloud, store, ANN).await.unwrap();
    let said: Vec<(&str, bool)> = listed
        .accounts
        .iter()
        .map(|a| (a.account.as_str(), a.problem.is_some()))
        .collect();
    assert_eq!(
        said,
        [(APPLE_ID, false), ("ann.work@icloud.com", true)],
        "each Apple ID is listed with its own calendars or its own problem"
    );
    let refused = ops::add(
        &parts,
        ANN,
        "atlas",
        Adding::Caldav {
            calendar: "Club".into(),
            account: Some("someone@icloud.com".into()),
            name: None,
            colour: None,
        },
    )
    .await
    .unwrap_err()
    .said();
    assert!(refused.contains("isn't connected"), "{refused}");
    let club = ops::add(
        &parts,
        ANN,
        "atlas",
        Adding::Caldav {
            calendar: "Club".into(),
            account: Some(APPLE_ID.to_uppercase()),
            name: None,
            colour: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(&club.source, Source::Caldav { account, .. } if account == APPLE_ID));

    icloud::forget(&parts.icloud, ANN, "ann.work@icloud.com").unwrap();
    let left: Vec<String> = parts
        .icloud
        .keys
        .logins(ANN)
        .into_iter()
        .map(|l| l.apple_id)
        .collect();
    assert_eq!(left, [APPLE_ID], "forgetting one Apple ID keeps the other");
}

#[tokio::test]
async fn an_unknown_time_zone_is_said_as_links_say_it_and_stays_said_while_other_resources_change()
{
    let server = MockServer::start().await;
    let on_mars = lunch().replace("TZID=Europe/London", "TZID=Mars/Olympus");
    Mock::given(method("PROPFIND"))
        .and(path(HOME))
        .and(body_string_contains("getctag"))
        .respond_with(versions(Some("https://example.com/sync/1"), "c1"))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-query"))
        .respond_with(multistatus(
            &[
                data(&format!("{HOME}a.ics"), "\"e1\"", &on_mars),
                data(&format!("{HOME}b.ics"), "\"e2\"", &standup()),
            ]
            .concat(),
        ))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("sync-collection"))
        .respond_with(multistatus(&format!(
            "{}<sync-token>https://example.com/sync/2</sync-token>",
            ok(&format!("{HOME}b.ics"), "<getetag>\"e3\"</getetag>"),
        )))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path(HOME))
        .and(body_string_contains("calendar-multiget"))
        .respond_with(multistatus(&data(
            &format!("{HOME}b.ics"),
            "\"e3\"",
            &standup().replace("COUNT=5", "COUNT=3"),
        )))
        .mount(&server)
        .await;
    let (parts, home) = icloud_home(&server).await;
    let said = |parts: &Parts| {
        let parts = parts.clone();
        let id = home.id;
        async move {
            parts.store.snapshots(&[id]).await.unwrap()[0]
                .error
                .clone()
                .unwrap_or_default()
        }
    };
    assert!(fetched(&parts, &home, None, None).await);
    let first = said(&parts).await;
    assert_eq!(
        Some(first.clone()),
        ics::unknown_note(&["Mars/Olympus".to_string()]),
        "the words a link says"
    );
    fetched(
        &parts,
        &home,
        Some("https://example.com/sync/1"),
        Some("c1"),
    )
    .await;
    assert_eq!(
        said(&parts).await,
        first,
        "a.ics wasn't read again, and still names the zone"
    );
}
