use std::collections::HashSet;

use super::*;

#[test]
fn the_boss_has_seventeen_tools_each_said_and_each_with_its_input() {
    let names: HashSet<&str> = NAMES.iter().copied().collect();
    assert_eq!(names.len(), 17);
    for name in NAMES.iter().filter(|n| **n != super::super::work::NAME) {
        assert!(!describe(name).is_empty(), "{name}");
        let s = schema(name, || vec!["claude"]);
        assert_eq!(s["type"], "object", "{name}");
        assert!(s["properties"].is_object(), "{name}");
    }
}
