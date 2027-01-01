//! `workforce serve` and `workforce pty-holder` raise their open files limit
//! before anything else: a Mac app starts with 256, which a hub uses up in
//! everyday use (DW-1283), and a holder with every terminal it keeps
//! (DW-1342).

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

/// What `workforce <args>`, started with a soft limit of 256 and failing
/// right after its first step, says of its open files limit, and all it
/// said.
fn said_of_its_limit(dir: &Path, args: &[&str]) -> (Vec<String>, String) {
    // CI runs the tests from an archive on another machine than built them:
    // nextest says where it put the program there.
    let workforce = std::env::var_os("NEXTEST_BIN_EXE_workforce")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_workforce").into());
    let out = Command::new("sh")
        .args(["-c", "ulimit -Sn 256; exec \"$@\"", "sh"])
        .arg(workforce)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .current_dir(dir)
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "it went past its first step: {said}");
    let lines = said
        .lines()
        .filter(|line| line.contains("open files limit"))
        .map(str::to_string)
        .collect();
    (lines, said)
}

fn assert_raised(lines: &[String], said: &str) {
    assert_eq!(lines.len(), 1, "said once: {said}");
    assert!(
        lines[0].contains("256") && lines[0].contains("10240"),
        "{said}"
    );
}

#[test]
fn a_hub_started_with_256_open_files_raises_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    // A config it can't read ends the hub right after its first step.
    let config = dir.path().join("workforce.toml");
    std::fs::write(&config, "not a config").unwrap();
    let (lines, said) = said_of_its_limit(dir.path(), &["serve", "-c", config.to_str().unwrap()]);
    assert_raised(&lines, &said);
}

#[test]
fn a_pty_holder_started_with_256_open_files_raises_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    // With no token it ends right after its first step.
    let socket = dir.path().join("pty.sock");
    let (lines, said) = said_of_its_limit(
        dir.path(),
        &["pty-holder", "--socket", socket.to_str().unwrap()],
    );
    assert!(said.contains("WORKFORCE_PTY_HOLDER_TOKEN"), "{said}");
    assert_raised(&lines, &said);
    assert!(lines[0].contains("PTY holder"), "{said}");
}
