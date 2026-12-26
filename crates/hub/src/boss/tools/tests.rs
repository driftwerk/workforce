use std::collections::HashSet;

use super::*;

#[test]
fn the_boss_has_nineteen_tools_each_said_and_each_with_its_input() {
    let names: HashSet<&str> = NAMES.iter().copied().collect();
    assert_eq!(names.len(), 19);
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
