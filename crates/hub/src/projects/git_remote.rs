//! A `git` that talks to a remote, given up on once the remote has sent
//! nothing for a while.
//!
//! Git's `http.lowSpeedLimit` covers a request that has been sent and gets no
//! answer. It does not cover a connection or a TLS handshake that stalls, so
//! that part is watched here, through git's own curl trace.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use eyre::{eyre, Result};

use super::git_ops::{checked, git_timeout};
use crate::git_hardening::hardened_git;

/// How long a remote may send nothing. A server busy preparing a large pack
/// sends a few bytes every five seconds, which stays above the limit.
pub(super) const STALL: Duration = Duration::from_secs(20);

/// How long a stopped `git` has to remove its lock files before it is killed.
const GRACE: Duration = Duration::from_secs(2);

/// Run a `git` command that may talk to a remote. It fails once the remote
/// has sent nothing for `stall` (whole seconds, one at least).
pub(super) async fn run_git_remote(
    cwd: Option<&Path>,
    args: &[&str],
    token: Option<&str>,
    stall: Duration,
) -> Result<Output> {
    let trace = tempfile::NamedTempFile::new()?;
    let mut connection = Connection::new(trace.reopen()?);
    let mut cmd = hardened_git();
    cmd.args(args)
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
        .env("GIT_HTTP_LOW_SPEED_TIME", stall.as_secs().max(1).to_string())
        .env("GIT_TRACE_CURL", trace.path())
        .env("GIT_TRACE_CURL_NO_DATA", "1")
        // A refused login fails; it does not ask.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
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
        if started.elapsed() >= git_timeout() {
            break format!(
                "git {} timed out after {}s",
                args[0],
                git_timeout().as_secs()
            );
        }
    };
    group.signal(libc::SIGTERM);
    if tokio::time::timeout(GRACE, &mut output).await.is_ok() {
        group.0 = None;
    }
    Err(eyre!(why))
}

/// Git's process group: `git` and the helper that holds the connection, which
/// would outlive it. Killed when dropped, unless `git` has ended.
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
        self.signal(libc::SIGKILL);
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
