//! Where a person's role is read. A talk (`workforce_agent::talk`) has a
//! member's powers at most, held at the few places below that every other
//! check goes through; a role read anywhere else would hand a talk its
//! person's own powers, so a new one fails here until it is looked at.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::source_scan::{code, crates, sources};

/// Every read, below its file and why each is right there: `<file> (<why>)`,
/// then `  <function>: <line>`. A `role` of any type is here, as nothing in a
/// line tells a person's from a message's.
const READS: &str = include_str!("role_reads.txt");

/// The reads of `source`, each with the function it is in, sorted.
fn reads(source: &str) -> Vec<String> {
    static READ: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\.role\b|role_key|is_effective_admin\(|can_manage_system\(|can_manage_teams\(|holder_read\(|IdentityRole::SystemAdmin",
        )
        .unwrap()
    });
    // Compared with a message's roles, it is a message's.
    static MESSAGES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\.role (?:==|!=) (?:\w+::)*MessageRole::\w+").unwrap());
    static FUNCTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bfn (\w+)").unwrap());
    let mut within = String::new();
    let mut found = Vec::new();
    for line in code(source).lines() {
        if let Some(function) = FUNCTION.captures(line) {
            within = function[1].to_string();
        }
        if READ.is_match(&MESSAGES.replace_all(line, "")) {
            found.push(format!("{within}: {}", line.trim()));
        }
    }
    found.sort();
    found
}

/// The reads [`READS`] gives, by file.
fn known() -> BTreeMap<String, Vec<String>> {
    let mut files: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut file = String::new();
    for line in READS
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        match line.strip_prefix("  ") {
            Some(read) => files
                .entry(file.clone())
                .or_default()
                .push(read.to_string()),
            None => {
                let (name, why) = line.split_once(" (").expect("`<file> (<why>)`");
                assert!(why.len() > 1, "{name} says why");
                file = name.to_string();
            }
        }
    }
    files.values_mut().for_each(|reads| reads.sort());
    files
}

#[test]
fn a_role_is_read_only_where_a_talk_is_held_or_none_runs() {
    let crates = crates();
    let found: BTreeMap<String, Vec<String>> = std::fs::read_dir(&crates)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("src"))
        .filter(|src| src.is_dir())
        .flat_map(|src| sources(&src))
        .filter(|path| path.extension().is_some_and(|e| e == "rs"))
        .map(|path| {
            let name = path.strip_prefix(&crates).unwrap().display().to_string();
            (name.replace('\\', "/"), path)
        })
        .filter(|(name, _)| !name.contains("test"))
        .map(|(name, path)| (name, reads(&std::fs::read_to_string(path).unwrap())))
        .filter(|(_, reads)| !reads.is_empty())
        .collect();
    let known = known();
    let none = Vec::new();
    let changed: Vec<String> = found
        .keys()
        .chain(known.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|file| found.get(*file) != known.get(*file))
        .map(|file| {
            let now = found.get(file).unwrap_or(&none).join("\n  ");
            let was = known.get(file).unwrap_or(&none).join("\n  ");
            format!("{file} now reads\n  {now}\nand was known to read\n  {was}")
        })
        .collect();
    assert!(
        changed.is_empty(),
        "a role is read somewhere new: ask `authz::authorize` or `authz::is_admin`, which hold a \
         talk to a member's powers, or give the line in role_reads.txt and say why it is right:\n{}",
        changed.join("\n\n")
    );
}

/// One read put in another's place, in the same file and as many, is new.
#[test]
fn a_read_swapped_for_another_is_told_apart() {
    let shown = "fn shown(i: &Identity) {\n    json!({ \"role\": i.role })\n}";
    let let_in = "fn let_in(i: &Identity) {\n    json!({ \"role\": i.role })\n}";
    let decides = "fn shown(i: &Identity) {\n    if i.role == Admin {}\n}";
    assert_eq!(reads(shown).len(), 1);
    assert_ne!(reads(shown), reads(let_in));
    assert_ne!(reads(shown), reads(decides));
    assert!(reads("fn f() {\n    if m.role == MessageRole::User {}\n}").is_empty());
}
