//! `workforce serve` raises its open files limit before anything else: a Mac
//! app starts with 256, which a hub uses up in everyday use (DW-1283).

#![cfg(unix)]

use std::process::Command;

#[test]
fn a_hub_started_with_256_open_files_raises_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    // A config it can't read ends the hub right after its first step.
    let config = dir.path().join("workforce.toml");
    std::fs::write(&config, "not a config").unwrap();
    // CI runs the tests from an archive on another machine than built them:
    // nextest says where it put the program there.
    let workforce = std::env::var_os("NEXTEST_BIN_EXE_workforce")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_workforce").into());
    let out = Command::new("sh")
        .args(["-c", "ulimit -Sn 256; exec \"$0\" serve -c \"$1\""])
        .arg(workforce)
        .arg(&config)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.path())
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .current_dir(dir.path())
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "it read the config: {said}");
    let lines: Vec<&str> = said
        .lines()
        .filter(|line| line.contains("open files limit"))
        .collect();
    assert_eq!(lines.len(), 1, "said once: {said}");
    assert!(
        lines[0].contains("256") && lines[0].contains("10240"),
        "{said}"
    );
}
