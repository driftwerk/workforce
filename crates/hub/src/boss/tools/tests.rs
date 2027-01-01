use std::collections::HashSet;

use super::*;

#[test]
fn the_boss_has_twenty_tools_each_said_and_each_with_its_input() {
    let names: HashSet<&str> = NAMES.iter().copied().collect();
    assert_eq!(names.len(), 20);
    let own = [
        super::super::work::NAME,
        super::super::channels::NAME,
        super::super::helpers::NAME,
    ];
    for name in NAMES.iter().filter(|n| !own.contains(n)) {
        assert!(!describe(name).is_empty(), "{name}");
        let s = schema(name, || vec!["claude"]);
        assert_eq!(s["type"], "object", "{name}");
        assert!(s["properties"].is_object(), "{name}");
    }
}

/// The tools `text` names that aren't among `names`.
pub(crate) fn unknown_tools(text: &str, names: &[&str]) -> Vec<String> {
    let named = regex::Regex::new(r"\bcrew\.[a-z_]+").unwrap();
    named
        .find_iter(text)
        .map(|m| m.as_str())
        .filter(|n| !names.contains(n))
        .map(str::to_string)
        .collect()
}

/// The options `text` points to, as `crew.sessions (logins true)` does,
/// that the tool it names doesn't take: `tools`, each with its input.
pub(crate) fn unknown_options(text: &str, tools: &[(&str, serde_json::Value)]) -> Vec<String> {
    let pointed = regex::Regex::new(r"\b(crew\.[a-z_]+) \(([a-z_]+) ([a-z_]+)\)").unwrap();
    pointed
        .captures_iter(text)
        // "crew.machines (like devbox)" names no option.
        .filter(|c| &c[2] != "like")
        .filter(|c| {
            let Some((_, input)) = tools.iter().find(|(name, _)| *name == &c[1]) else {
                return true;
            };
            let option = &input["properties"][&c[2]];
            !match option["enum"].as_array() {
                Some(values) => values.iter().any(|v| *v == c[3]),
                None => option["type"] == "boolean" && matches!(&c[3], "true" | "false"),
            }
        })
        .map(|c| c[0].to_string())
        .collect()
}

/// The fields of `gone`, which a tool was not given, that `text` still
/// speaks of: by a name no plain word has (`digest_id`), or as what
/// another goes with ("With turns").
pub(crate) fn gone_fields(text: &str, gone: &[String]) -> Vec<String> {
    let word = regex::Regex::new(r"(\b[Ww]ith )?\b([a-z]+(?:_[a-z]+)*)\b").unwrap();
    word.captures_iter(text)
        .filter(|c| c.get(1).is_some() || c[2].contains('_'))
        .filter(|c| gone.iter().any(|g| *g == c[2]))
        .map(|c| c[0].to_string())
        .collect()
}
