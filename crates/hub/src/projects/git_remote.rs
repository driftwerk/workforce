//! A `git` that talks to a remote, given up on if connecting stalls or the
//! whole command passes its time limit.
//!
//! A connection or a TLS handshake that stalls is watched for here, through
//! git's own curl trace. Once a request is sent only the time limit applies:
//! a busy remote may send no more than a few bytes every five seconds for a
//! long while, which a rule on the rate or on silence would cut off.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use eyre::{eyre, Result};

use super::git_ops::checked;
use crate::git_hardening::hardened_git;

/// How long connecting to a remote may take, its TLS handshake included.
pub(super) const STALL: Duration = Duration::from_secs(20);

/// How long a stopped `git` has to remove its lock files before it is killed.
const GRACE: Duration = Duration::from_secs(2);

/// Run a `git` command that may talk to a remote. It fails if connecting
/// takes `stall`, or the command takes `limit`.
pub(super) async fn run_git_remote(
    cwd: Option<&Path>,
    args: &[&str],
    token: Option<&str>,
    stall: Duration,
    limit: Duration,
) -> Result<Output> {
    let trace = tempfile::NamedTempFile::new()?;
    let mut connection = Connection::new(trace.reopen()?);
    let mut cmd = hardened_git();
    cmd.args(args)
        .env("GIT_TRACE_CURL", trace.path())
        .env("GIT_TRACE_CURL_NO_DATA", "1")
        // A refused login fails; it does not ask.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let could_not_run = |e: std::io::Error| eyre!("git {} could not run: {e}", args[0]);
    let child = cmd.spawn().map_err(could_not_run)?;
    // Declared before the future, so that it is dropped after it.
    let mut group = Group(child.id());
    let output = child.wait_with_output();
    tokio::pin!(output);

    let started = Instant::now();
    let mut connecting_since = None;
    let poll = (stall / 4).min(Duration::from_millis(500));
    let why = loop {
        tokio::select! {
            done = &mut output => {
                group.0 = None;
                return checked(args, done.map_err(could_not_run)?, token);
            }
            () = tokio::time::sleep(poll) => {}
        }
        if connection.pending() {
            if connecting_since.get_or_insert_with(Instant::now).elapsed() >= stall {
                break format!(
                    "git {} received nothing for {}s while connecting",
                    args[0],
                    stall.as_secs()
                );
            }
        } else {
            connecting_since = None;
        }
        if started.elapsed() >= limit {
            break format!(
                "git {} passed its time limit of {}s",
                args[0],
                limit.as_secs()
            );
        }
    };
    group.signal(libc::SIGTERM);
    if tokio::time::timeout(GRACE, &mut output).await.is_err() {
        group.signal(libc::SIGKILL);
        let _ = tokio::time::timeout(GRACE, &mut output).await;
        remove_killed_resets_lock(cwd, args[0]);
    }
    group.0 = None;
    Err(eyre!(why))
}

/// A killed `reset` leaves its lock, which would fail every later pull. The
/// lock is its own: it ran until now, so was not refused for another's.
fn remove_killed_resets_lock(cwd: Option<&Path>, command: &str) {
    if let (Some(cwd), "reset") = (cwd, command) {
        let _ = std::fs::remove_file(cwd.join(".git/index.lock"));
    }
}

/// Git's process group: `git` and the helper that holds the connection, which
/// would outlive it. Told to stop when dropped, unless `git` has ended: as
/// when the caller is cancelled. Not killed, so that `git` removes its lock
/// files and a clone it had not finished.
struct Group(Option<u32>);

impl Group {
    fn signal(&self, signal: i32) {
        #[cfg(unix)]
        if let Some(id) = self.0.and_then(|id| libc::pid_t::try_from(id).ok()) {
            // SAFETY: signals a process group; no memory is involved.
            unsafe {
                libc::killpg(id, signal);
            }
        }
        #[cfg(not(unix))]
        let _ = signal;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.signal(libc::SIGTERM);
    }
}

/// Whether a connection is being made, read from a curl trace as it grows.
struct Connection {
    trace: File,
    partial: Vec<u8>,
    pending: bool,
}

impl Connection {
    fn new(trace: File) -> Self {
        Self {
            trace,
            partial: Vec::new(),
            pending: false,
        }
    }

    /// True from a connection being tried until a request is sent on it,
    /// which is after the TLS handshake.
    fn pending(&mut self) -> bool {
        // A trace that cannot be read leaves what was last known.
        let _ = self.trace.read_to_end(&mut self.partial);
        while let Some(end) = self.partial.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            if line.contains("== Info:") && line.contains("Trying ") {
                self.pending = true;
            } else if line.contains("=> Send header") {
                self.pending = false;
            }
        }
        self.pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The function alone: the kill that leads here needs a `git` that
    // SIGTERM does not end, which a test cannot arrange.
    #[test]
    fn only_a_killed_reset_has_its_lock_removed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lock = tmp.path().join(".git/index.lock");
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        std::fs::write(&lock, "").unwrap();
        remove_killed_resets_lock(Some(tmp.path()), "fetch");
        assert!(lock.exists());
        remove_killed_resets_lock(Some(tmp.path()), "reset");
        assert!(!lock.exists());
    }
}
