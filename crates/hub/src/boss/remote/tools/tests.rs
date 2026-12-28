use super::*;

fn enum_of(schema: &Value, key: &str) -> Vec<String> {
    serde_json::from_value(schema["properties"][key]["enum"].clone()).unwrap_or_default()
}

#[test]
fn every_call_a_remote_boss_makes_is_one_an_engine_serves_or_its_own() {
    let served_or_refused = [
        ("crew.sessions", json!({}), true),
        ("crew.read", json!({"session_id": "devbox/s"}), true),
        ("crew.read", json!({"rich_output": true}), true),
        (
            "crew.read",
            json!({"session_id": "devbox/s", "facet": "git"}),
            true,
        ),
        (
            "crew.start",
            json!({"on": "devbox", "folder": "/w", "reason": "r"}),
            true,
        ),
        (
            "crew.start",
            json!({"ticket": "ACM-12", "reason": "r"}),
            false,
        ),
        (
            "crew.start",
            json!({"from": "devbox/s", "reason": "r"}),
            false,
        ),
        (
            "crew.start",
            json!({"take_on": "devbox/s", "reason": "r"}),
            false,
        ),
        (
            "crew.send",
            json!({"session_id": "devbox/s", "message": "hi"}),
            true,
        ),
        (
            "crew.send",
            json!({"session_id": "devbox/s", "kind": "ask"}),
            false,
        ),
        ("crew.control", json!({"action": "stop"}), true),
        ("crew.control", json!({"action": "release"}), true),
        ("crew.control", json!({"action": "close"}), false),
        ("crew.control", json!({"action": "set_mode"}), false),
        ("crew.control", json!({"action": "switch_login"}), false),
        ("crew.decide", json!({"decision": "allow"}), true),
        ("crew.watch", json!({"action": "list"}), true),
        (
            "crew.ask_person",
            json!({"on": "devbox", "message_id": "m"}),
            true,
        ),
        ("crew.tell_person", json!({"text": "done"}), true),
    ];
    for (name, input, offered) in served_or_refused {
        let call = call_of(name, &input).unwrap();
        assert_eq!(served(&call), offered, "{name} {input}");
    }
    assert_eq!(
        call_of("crew.ask_person", &json!({"on": "devbox"})).unwrap(),
        Call::Act("crew.escalate", json!({"on": "devbox"})),
        "a question for the person goes to the engine it came from"
    );
}

#[test]
fn a_remote_boss_is_offered_only_what_an_engine_serves_with_sessions_named_by_engine() {
    let engines = vec!["devbox".to_string(), "mac".to_string()];
    let control = input_schema("crew.control", &engines);
    assert_eq!(
        enum_of(&control, "action"),
        ["stop", "interrupt", "resume", "restart", "release"]
    );
    assert!(control["properties"]["session_id"]["description"]
        .as_str()
        .unwrap()
        .contains("<engine>/<id>"));
    let send = input_schema("crew.send", &engines);
    assert_eq!(enum_of(&send, "kind"), ["tell"]);
    assert_eq!(
        enum_of(&input_schema("crew.watch", &engines), "action"),
        ["start", "list", "end"]
    );
    let start = input_schema("crew.start", &engines);
    assert_eq!(enum_of(&start, "on"), engines);
    for local in LOCAL_ONLY {
        assert!(start["properties"].get(local).is_none(), "{local}");
    }
    assert!(start["required"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "on"));
    let sessions = input_schema("crew.sessions", &engines);
    assert!(sessions["properties"].get("logins").is_none());
    let ask = input_schema("crew.ask_person", &engines);
    assert_eq!(enum_of(&ask, "on"), engines);
    for plans in ["plan_id", "proposal"] {
        assert!(ask["properties"].get(plans).is_none(), "{plans}");
    }
    for name in NAMES.iter().filter(|n| **n != work::NAME) {
        assert!(!describe(name).is_empty(), "{name}");
    }
}

/// It has fewer tools than a boss here: a field it shares with one never
/// sends it to a tool it doesn't have (VEL-135).
#[test]
fn no_text_of_a_remote_bosss_tools_names_one_it_doesnt_have() {
    let store: Arc<dyn BossStore> = Arc::new(crate::boss::store::MemoryBossStore::default());
    let work = WorkTool::new(store, "allan");
    let wrong: Vec<(&str, Vec<String>)> = NAMES
        .into_iter()
        .map(|name| {
            let text = match name {
                work::NAME => format!("{} {}", work.description(), work.input_schema()),
                _ => format!("{} {}", describe(name), input_schema(name, &[])),
            };
            (
                name,
                crate::boss::tools::tests::unknown_tools(&text, &NAMES),
            )
        })
        .filter(|(_, unknown)| !unknown.is_empty())
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn an_engine_not_reached_is_said_in_plain_words() {
    assert_eq!(
        unreached("Sam's Mac", Unreached::Offline),
        "Sam's Mac isn't connected now (asleep, or Desk closed there)."
    );
    assert!(unreached("devbox", Unreached::Late).starts_with("devbox didn't answer in time"));
}

fn tool(name: &'static str) -> RemoteTool {
    RemoteTool {
        name,
        state: Weak::new(),
        store: Arc::new(crate::boss::store::MemoryBossStore::default()),
        key: super::super::key_of(Uuid::nil(), "allan", "k"),
        person: Uuid::nil(),
        group: "Acme".into(),
        engines: Vec::new(),
    }
}

/// With nobody there, exactly the calls a classic boss's wake turn held
/// wait for the person, as the registry offers them: starting a session,
/// and resuming or restarting one; nothing else, and nothing at all with
/// someone there.
#[test]
fn a_turn_with_nobody_there_holds_exactly_what_a_classic_wake_turn_held() {
    use workforce_agent::runner::CURRENT_AUTOMATED_ORIGIN;
    use workforce_agent::tools::dispatch::options_for_tool;
    use workforce_agent::tools::registry::ToolRegistry;
    let calls = [
        ("crew.start", json!({"on": "devbox", "folder": "/w"}), true),
        ("crew.control", json!({"action": "resume"}), true),
        ("crew.control", json!({"action": "restart"}), true),
        ("crew.control", json!({"action": "stop"}), false),
        ("crew.control", json!({"action": "interrupt"}), false),
        ("crew.control", json!({"action": "release"}), false),
        ("crew.decide", json!({"decision": "allow"}), false),
        ("crew.send", json!({"message": "hi"}), false),
        ("crew.sessions", json!({}), false),
    ];
    let registry = ToolRegistry::new();
    for name in NAMES.into_iter().filter(|n| *n != work::NAME) {
        registry.register(Arc::new(tool(name)));
    }
    let asks = |name: &str, input: &Value| {
        !options_for_tool(
            &registry,
            name,
            input,
            workforce_core::policy::PermissionPromptOptions::ask(true),
        )
        .allow_always
    };
    for (name, input, held) in &calls {
        let away = CURRENT_AUTOMATED_ORIGIN.sync_scope(
            crate::boss_links::wake::ORIGIN.to_string(),
            || {
                (
                    registry.get(name).unwrap().approval_requirement_for(input),
                    asks(name, input),
                )
            },
        );
        assert_eq!(away.0.is_some(), *held, "{name} {input}");
        assert_eq!(away.1, *held, "{name} {input}");
        assert_eq!(
            registry.get(name).unwrap().approval_requirement_for(input),
            None,
            "someone there: {name} {input}"
        );
    }
    let said = CURRENT_AUTOMATED_ORIGIN
        .sync_scope(crate::boss_links::wake::ORIGIN.to_string(), || {
            tool("crew.control").held(&json!({"action": "resume"}))
        });
    assert!(
        said.unwrap().contains("resume a session from Acme's"),
        "said in plain words"
    );
}

#[test]
fn a_remote_boss_waits_on_a_time_alone() {
    let watch = input_schema("crew.watch", &[]);
    for local in WATCH_LOCAL_ONLY {
        assert!(watch["properties"].get(local).is_none(), "{local}");
    }
    assert!(watch["properties"].get("minutes").is_some());
    let pr = json!({"repo": "driftwerk/workforce", "number": 642, "note": "n"});
    let run = json!({"repo": "driftwerk/workforce", "run_id": 7, "note": "n"});
    let branch = json!({"repo": "driftwerk/workforce", "branch": "b", "note": "n"});
    for input in [&pr, &run, &branch] {
        assert!(time_only("crew.watch", input).is_err(), "{input}");
    }
    assert!(time_only("crew.watch", &json!({"minutes": 30, "note": "n"})).is_ok());
    assert!(time_only("crew.watches", &json!({"end": "w"})).is_ok());
}
