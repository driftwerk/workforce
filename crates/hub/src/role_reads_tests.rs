//! Where the hub reads a person's role. A talk (`workforce_agent::talk`) has
//! a member's powers at most, held at the few places below that every other
//! check goes through; a role read anywhere else would hand a talk its
//! person's own powers, so a new one fails here until it is looked at.

use std::path::{Path, PathBuf};

/// The files that read a role, how many times, and why each is right.
const READS: &[(&str, usize, &str)] = &[
    (
        "hub-core/src/authz.rs",
        5,
        "the shared checks, held in a talk",
    ),
    ("hub-core/src/cap_gate.rs", 1, "scored through `authorize`"),
    ("hub/src/api_handlers/device_pairing.rs", 1, "a route"),
    ("hub/src/api_handlers/identity.rs", 13, "a route"),
    ("hub/src/api_handlers/identity_lifecycle.rs", 1, "a route"),
    ("hub/src/api_handlers/permissions.rs", 2, "a route"),
    (
        "hub/src/desk_connections/mod.rs",
        1,
        "who holds the hub, once an agent is removed",
    ),
    ("hub/src/desk_driver.rs", 1, "a route"),
    ("hub/src/desk_floor.rs", 3, "the holder, held in a talk"),
    ("hub/src/desk_phones/mod.rs", 1, "a route"),
    (
        "hub/src/desk_pool.rs",
        1,
        "whose login the hub's own calls run on",
    ),
    ("hub/src/gateway.rs", 5, "routes"),
    ("hub/src/identity_lifecycle_tool.rs", 1, "refused in a talk"),
    ("hub/src/identity_tool.rs", 2, "a member's in a talk"),
    (
        "hub/src/remote_mcp/auth.rs",
        1,
        "a token's caller, before any turn",
    ),
];

const READERS: &[&str] = &[
    "is_effective_admin(",
    "can_manage_system(",
    "can_manage_teams(",
    "effective_role_key(",
    "holder_read(",
];

fn sources(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .flat_map(|path| match path.is_dir() {
            true => sources(&path),
            false => vec![path],
        })
        .collect()
}

/// `source` without its test items, and without comments.
fn code(source: &str) -> String {
    let mut in_test = false;
    source
        .lines()
        .filter(|line| {
            let was = in_test;
            in_test = match was {
                false => *line == "#[cfg(test)]",
                true => !(*line == "}" || (line.ends_with(';') && !line.starts_with(' '))),
            };
            !was && !in_test && !line.trim_start().starts_with("//")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_role_is_read_only_where_a_talk_is_held_or_none_runs() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found: Vec<(String, usize)> = ["hub/src", "hub-core/src"]
        .iter()
        .flat_map(|dir| sources(&crates.join(dir)))
        .filter(|path| path.extension().is_some_and(|e| e == "rs"))
        .map(|path| {
            let name = path.strip_prefix(crates).unwrap().display().to_string();
            (name.replace('\\', "/"), path)
        })
        .filter(|(name, _)| !name.contains("test"))
        .map(|(name, path)| {
            let code = code(&std::fs::read_to_string(path).unwrap());
            let reads = READERS.iter().map(|r| code.matches(r).count()).sum();
            (name, reads)
        })
        .filter(|(_, reads)| *reads > 0)
        .collect();
    found.sort();
    let known: Vec<(String, usize)> = READS
        .iter()
        .map(|(file, reads, _)| (file.to_string(), *reads))
        .collect();
    assert_eq!(
        found, known,
        "a person's role is read somewhere new: ask `authz::authorize` or `authz::is_admin`, \
         which hold a talk to a member's powers, or say in READS why the read is right"
    );
}
