use super::*;

fn enum_of(schema: &Value, key: &str) -> Vec<String> {
    serde_json::from_value(schema["properties"][key]["enum"].clone()).unwrap_or_default()
}

#[test]
fn every_call_a_remote_boss_makes_is_one_an_engine_serves_or_its_own() {
    let served_or_refused = [
        ("crew.sessions", json!({}), true),
        ("crew.read", json!({"session_id": "devbox/s"}), true),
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
    for name in NAMES.iter().filter(|n| **n != work::NAME) {
        assert!(!describe(name).is_empty(), "{name}");
    }
}

#[test]
fn an_engine_not_reached_is_said_in_plain_words() {
    assert_eq!(
        unreached("Sam's Mac", Unreached::Offline),
        "Sam's Mac isn't connected now (asleep, or Desk closed there)."
    );
    assert!(unreached("devbox", Unreached::Late).starts_with("devbox didn't answer in time"));
}
