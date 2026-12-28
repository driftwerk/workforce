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
