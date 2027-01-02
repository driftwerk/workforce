use serde_json::json;

use super::*;

#[test]
fn each_tool_picks_the_crew_call_its_word_names() {
    let cases = [
        ("crew.control", json!({ "action": "close" }), closing::TOOL),
        (
            "crew.control",
            json!({ "action": "switch_login" }),
            tools::SWITCH_LOGIN,
        ),
        (
            "crew.decide",
            json!({ "decision": "allow" }),
            "crew.approve",
        ),
        ("crew.decide", json!({ "decision": "deny" }), "crew.deny"),
        (
            "crew.ticket_edit",
            json!({ "action": "create_board" }),
            plan::BOARD_CREATE,
        ),
        (
            "crew.ticket_edit",
            json!({ "action": "move" }),
            "crew.move_ticket",
        ),
        ("crew.machines", json!({ "action": "run" }), machines::RUN),
        ("crew.send", json!({ "message": "hi" }), "crew.nudge"),
        (
            "crew.send",
            json!({ "kind": "ask", "message": "why?" }),
            "crew.ask_session",
        ),
        (
            "crew.start",
            json!({ "folder": "/x", "goal": "g" }),
            "crew.start_session",
        ),
        (
            "crew.start",
            json!({ "from": "s", "engine": "codex" }),
            "crew.handoff",
        ),
        ("crew.start", json!({ "take_on": "s" }), "crew.take_on"),
        (
            "crew.start",
            json!({ "ticket": "ACM-1", "folder": "/x" }),
            "crew.assign_ticket",
        ),
        (
            "crew.preferences",
            json!({ "action": "add", "when": "w", "then": "t" }),
            preferences::PREFER,
        ),
        (
            "crew.preferences",
            json!({ "of": "directives", "action": "add" }),
            directives::NAME,
        ),
    ];
    for (tool, input, want) in cases {
        match route(tool, &input) {
            Ok(Call::Act(got, _)) => assert_eq!(got, want, "{tool} {input}"),
            other => panic!("{tool} {input}: {other:?}"),
        }
    }
}

#[test]
fn reads_and_its_own_bookkeeping_are_never_weighed_as_acting() {
    let reads = [
        ("crew.read", json!({ "session_id": "s" }), "crew.history"),
        ("crew.read", json!({ "digest_id": "d" }), digests::NAME),
        (
            "crew.read",
            json!({ "rich_output": true, "session_id": "s" }),
            crate::desk_crew::rich::NAME,
        ),
        (
            "crew.read",
            json!({ "session_id": "s", "turns": 3 }),
            digests::NAME,
        ),
        (
            "crew.read",
            json!({ "session_id": "s", "facet": "git" }),
            inside::NAME,
        ),
        ("crew.tickets", json!({ "ticket": "ACM-1" }), tickets::READ),
        ("crew.tickets", json!({}), find::NAME),
        (
            "crew.read",
            json!({ "search": "northwind checklist" }),
            search::NAME,
        ),
        ("crew.read", json!({ "memory_ref": "x-1" }), search::NAME),
        ("crew.github", json!({ "kind": "run" }), github::CI),
        (
            "crew.machines",
            json!({ "action": "folders" }),
            machines::FOLDERS,
        ),
    ];
    for (tool, input, want) in reads {
        assert_eq!(
            route(tool, &input),
            Ok(Call::Read(want, input.clone())),
            "{tool}"
        );
    }
    assert_eq!(
        route("crew.watch", &json!({ "action": "end", "watch_id": "w" })),
        Ok(Call::Own(watches::WATCHES, json!({ "end": "w" })))
    );
    assert_eq!(
        route("crew.watch", &json!({ "action": "list" })),
        Ok(Call::Own(watches::WATCHES, json!({})))
    );
    assert!(matches!(
        route("crew.preferences", &json!({ "of": "directives" })),
        Ok(Call::Own(directives::NAME, _))
    ));
    assert!(matches!(
        route("crew.preferences", &json!({ "of": "updates" })),
        Ok(Call::Own(super::super::super::cadence_tool::NAME, _))
    ));
    assert!(matches!(
        route(
            "crew.preferences",
            &json!({ "of": "updates", "roundup": "1h" })
        ),
        Ok(Call::Act(super::super::super::cadence_tool::NAME, _))
    ));
    for input in [
        json!({ "of": "approvals", "agent": "robin" }),
        json!({ "of": "approvals", "agent": "robin", "asks_in": "agent" }),
    ] {
        assert!(
            matches!(
                route("crew.preferences", &input),
                Ok(Call::Own(super::super::super::asks_in_tool::NAME, _))
            ),
            "the tool keeps a change to the person's own word: {input}"
        );
    }
    assert!(matches!(
        route("crew.preferences", &json!({ "of": "mutes", "for": "hour" })),
        Ok(Call::Own(super::super::super::mutes::NAME, _))
    ));
    assert_eq!(
        route("crew.sessions", &json!({ "logins": true })),
        Ok(Call::Sessions { logins: true })
    );
    assert_eq!(
        route("crew.tell_person", &json!({ "text": " done " })),
        Ok(Call::Tell {
            text: "done".into(),
            thread: None,
            kind: None,
            done: false,
            asks: Vec::new(),
            about: None
        })
    );
    assert_eq!(
        route(
            "crew.tell_person",
            &json!({ "text": "Lint fails.", "kind": " problem ", "about": " 0a1b2c3d " })
        ),
        Ok(Call::Tell {
            text: "Lint fails.".into(),
            thread: None,
            kind: Some(EventKind::Problem),
            done: false,
            asks: Vec::new(),
            about: Some("0a1b2c3d".into())
        })
    );
    assert!(route(
        "crew.tell_person",
        &json!({ "text": "Pick a region.", "kind": "needs_you" })
    )
    .is_err_and(|e| e.contains("crew.ask_person")));
    assert_eq!(
        route(
            "crew.tell_person",
            &json!({
                "text": " Retry budget is in. ",
                "kind": "roundup",
                "roundup": "2026-03-04T13:00:00+00:00",
                "sessions": [
                    { "session_id": "7f3a", "text": "Merged it.", "covers": ["h1a2b3c", "a7"] },
                    { "text": "Nothing else moved." },
                ],
            })
        ),
        Ok(Call::Roundup(Written {
            slot: "2026-03-04T13:00:00+00:00".into(),
            headline: "Retry budget is in.".into(),
            lines: vec![
                Line {
                    session: Some("7f3a".into()),
                    text: "Merged it.".into(),
                    covers: vec!["h1a2b3c".into(), "a7".into()],
                },
                Line {
                    session: None,
                    text: "Nothing else moved.".into(),
                    covers: vec![],
                },
            ],
        }))
    );
    assert!(route(
        "crew.tell_person",
        &json!({ "text": "Retry budget is in.", "kind": "roundup" })
    )
    .is_err_and(|e| e.contains("which roundup")));
    assert!(route(
        "crew.tell_person",
        &json!({ "text": "Retry budget is in.", "kind": "roundup", "roundup": "r", "sessions": [{ "covers": [] }] })
    )
    .is_err_and(|e| e.contains("each line")));
    assert_eq!(
        route(
            "crew.tell_person",
            &json!({ "text": "All 12 closed.", "thread": " t-1 ", "done": true })
        ),
        Ok(Call::Tell {
            text: "All 12 closed.".into(),
            thread: Some("t-1".into()),
            kind: None,
            done: true,
            asks: Vec::new(),
            about: None
        })
    );
    assert_eq!(
        route(
            "crew.tell_person",
            &json!({ "text": "Both merged.", "done": true, "ask": [" a1b2c3 ", "d4e5f6"] })
        ),
        Ok(Call::Tell {
            text: "Both merged.".into(),
            thread: None,
            kind: None,
            done: true,
            asks: vec!["a1b2c3".into(), "d4e5f6".into()],
            about: None
        })
    );
    assert_eq!(
        route(
            "crew.tell_person",
            &json!({ "text": "On it.", "ask": "a1b2c3" })
        ),
        Ok(Call::Tell {
            text: "On it.".into(),
            thread: None,
            kind: None,
            done: false,
            asks: vec!["a1b2c3".into()],
            about: None
        })
    );
    assert!(route("crew.tell_person", &json!({ "text": "x", "ask": 3 })).is_err());
    for emoji in ["👍", "🙏🏽", "👨‍👩‍👧", "✅", "❤️", "🇬🇧", "1️⃣", "🏴󠁧󠁢󠁳󠁣󠁴󠁿"]
    {
        assert_eq!(
            route("crew.react", &json!({ "emoji": emoji })),
            Ok(Call::React {
                emoji: emoji.into(),
                thread: None
            }),
            "{emoji}"
        );
    }
}

#[test]
fn a_word_it_doesnt_know_is_said_back_with_the_ones_it_does() {
    let e = route("crew.control", &json!({ "action": "pause" })).unwrap_err();
    assert!(e.contains("stop, interrupt, resume"), "{e}");
    assert!(route("crew.watch", &json!({ "action": "end" })).is_err());
    assert!(route("crew.send", &json!({ "kind": "shout", "message": "x" })).is_err());
    assert!(route("crew.tell_person", &json!({ "text": "  " })).is_err());
    for words in [
        "",
        "ok",
        "👍 thanks",
        ":thumbsup:",
        "好",
        "👍👍",
        "→",
        "…",
        "€",
        "1",
        "\u{200D}",
        "\u{FE0F}",
    ] {
        assert!(
            route("crew.react", &json!({ "emoji": words })).is_err(),
            "{words}"
        );
    }
    assert!(route("crew.preferences", &json!({ "of": "limits" })).is_err());
    assert!(route("crew.overview", &json!({})).is_err());
}

#[test]
fn each_tool_takes_its_crew_calls_fields_and_the_word_that_picks_one() {
    let engines = || vec!["claude", "codex"];
    let control = schema("crew.control", engines);
    assert_eq!(control["required"], json!(["action", "reason"]));
    for f in ["session_id", "mode", "login", "prompt", "reason"] {
        assert!(control["properties"].get(f).is_some(), "control: {f}");
    }
    let machines = schema("crew.machines", engines);
    assert_eq!(machines["required"], json!(["action"]));
    let send = schema("crew.send", engines);
    assert!(send["properties"].get("urgent").is_some());
    assert!(send["properties"].get("kind").is_some());
    let watch = schema("crew.watch", engines);
    assert_eq!(watch["required"], json!(["action"]));
    assert!(watch["properties"].get("until_merged").is_some());
    let read = schema("crew.read", engines);
    assert!(read["properties"].get("facet").is_some());
    assert!(read["properties"].get("message_id").is_some());
    for f in ["digest_id", "offset", "turns", "rich_output"] {
        assert!(read["properties"].get(f).is_some(), "read: {f}");
    }
    let ask = schema("crew.ask_person", engines);
    for f in ["text", "options", "question", "session_id"] {
        assert!(ask["properties"].get(f).is_some(), "ask_person: {f}");
    }
    assert!(ask["properties"].get("cant_decide").is_none());
    for f in ["plan_id", "proposal"] {
        assert!(ask["properties"].get(f).is_some(), "ask_person: {f}");
    }
    let plan = schema("crew.plan", engines);
    assert_eq!(plan["required"], json!(["action"]));
    for f in [
        "goal",
        "result",
        "tickets",
        "agreed",
        "start_now",
        "plan_id",
        "revision",
        "why",
        "tickets_edit",
        "facts",
        "checkpoint",
        "met",
        "end",
        "briefs",
        "summary",
    ] {
        assert!(plan["properties"].get(f).is_some(), "plan: {f}");
    }
    let said = plan.to_string();
    for classic in [
        "crew.plan_update",
        "crew.find_tickets",
        "crew.board",
        "crew.nudge",
    ] {
        assert!(!said.contains(classic), "plan: {classic}");
    }
    for f in ["action", "item_id", "answer", "why"] {
        assert!(ask["properties"].get(f).is_some(), "ask_person: {f}");
    }
    for f in ["session_ids", "person_asked"] {
        assert!(control["properties"].get(f).is_some(), "control: {f}");
    }
}

#[test]
fn the_boss_asks_lists_and_settles_what_it_asked_the_person() {
    let question = json!({ "text": "Which key?" });
    assert_eq!(
        route("crew.ask_person", &question),
        Ok(Call::Own(items::ASK, question.clone()))
    );
    for (action, call) in [
        ("ask", items::ASK),
        ("open", items::OPEN),
        ("settle", items::CLOSE),
    ] {
        let input = json!({ "action": action });
        assert_eq!(
            route("crew.ask_person", &input),
            Ok(Call::Own(call, input.clone())),
            "{action}"
        );
    }
    assert!(route("crew.ask_person", &json!({ "action": "forget" })).is_err());
}

#[test]
fn a_close_with_no_one_session_named_cleans_up() {
    let one = json!({ "action": "close", "session_id": "s1" });
    assert!(!cleans_up(closing::TOOL, &one));
    for several in [
        json!({ "action": "close", "session_ids": ["s1", "s2"] }),
        json!({ "action": "close", "person_asked": true }),
        json!({ "action": "close", "session_id": " " }),
    ] {
        assert!(cleans_up(closing::TOOL, &several), "{several}");
    }
    assert!(!cleans_up("crew.stop", &json!({ "action": "stop" })));
}

#[test]
fn a_card_changing_the_persons_settings_is_the_holders_alone() {
    for tool in crew_calls("crew.preferences") {
        assert!(
            workforce_desk::crew::HOLDERS_TOOLS.contains(&tool),
            "{tool}"
        );
    }
}

/// Every call a tool acts by, in words the person reads: what a boss
/// didn't do is never said by a tool's name.
#[test]
fn every_acting_call_is_said_in_plain_words() {
    let tabled = [&CONTROL, &DECIDE, &TICKET_EDIT, &MACHINES]
        .into_iter()
        .flat_map(|r| r.calls)
        .filter(|(_, _, kind)| *kind == Kind::Act)
        .map(|(_, call, _)| *call);
    let acting: Vec<&str> = tabled
        .chain(crew_calls("crew.start"))
        .chain(crew_calls("crew.send"))
        .chain([
            "crew.ask_session",
            assignments::CLOSE,
            preferences::PREFER,
            directives::NAME,
            super::super::super::cadence_tool::NAME,
        ])
        .collect();
    let unknown = plainly("crew.unheard_of");
    for call in acting {
        let said = plainly(call);
        assert_ne!(said, unknown, "{call}");
        assert!(!said.contains("crew."), "{call}: {said}");
    }
}

#[test]
fn a_crew_calls_name_is_said_as_the_tool_and_word_that_make_it_once() {
    let said = in_its_words("Finish it with crew.plan_finish, or change it with crew.plan_update.");
    assert_eq!(
        said,
        "Finish it with crew.plan (action finish), or change it with crew.plan (action update)."
    );
    assert_eq!(in_its_words(&said), said, "said once");
    assert_eq!(in_its_words("crew.no_such_call"), "crew.no_such_call");
    assert_eq!(
        in_its_words("close it with crew.assignment, from crew.assignments or crew.logins"),
        "close it with crew.assignments (action close), from crew.assignments or crew.sessions (logins true)"
    );
    assert_eq!(
        in_its_words("its id, from crew.directives"),
        "its id, from crew.preferences (of directives)"
    );
}

/// A close Desk checks is the boss's own bookkeeping; a held order let go
/// is sent to its session, so its level and switches weigh it.
#[test]
fn an_assignments_close_is_its_own_bookkeeping_and_letting_one_go_an_act() {
    let tool = assignments::LIST;
    let list = json!({ "action": "list" });
    assert_eq!(
        route(tool, &list),
        Ok(Call::Read(assignments::LIST, list.clone()))
    );
    let close = json!({ "action": "close", "id": "a:1234abcd", "state": "done" });
    assert_eq!(
        route(tool, &close),
        Ok(Call::Own(assignments::CLOSE, close.clone()))
    );
    let release = json!({ "action": "close", "id": "a:1234abcd", "state": " release " });
    assert_eq!(
        route(tool, &release),
        Ok(Call::Act(assignments::CLOSE, release.clone()))
    );
    let s = schema(tool, || vec!["claude"]);
    assert_eq!(s["required"], json!(["action"]));
    for f in ["action", "id", "state", "note", "all"] {
        assert!(s["properties"].get(f).is_some(), "{f}");
    }
    assert_eq!(
        s["properties"]["state"]["enum"],
        json!(["done", "release"]),
        "never cancelled on its word"
    );
}
