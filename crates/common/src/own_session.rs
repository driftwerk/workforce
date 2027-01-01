//! A command that only answers (`claude --version`, `claude auth status`),
//! run in a session of its own, so that ending it ends what it started too:
//! the program may be a wrapper script, whose children outlive it.
//!
//! The session is killed as a process group, and only while its leader, the
//! command itself, is still unreaped. Until then the leader's number is its
//! own, so the group killed is the one made here and no other.

use std::io;
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// How often it is looked whether the command has ended.
const LOOK_EVERY: Duration = Duration::from_millis(10);
/// How long what is left in its pipes is read once its session was killed.
const DRAIN_FOR: Duration = Duration::from_millis(500);

/// The session the command leads, killed once: when the command has ended,
/// when its time is up, or when the run is dropped.
struct Session(Option<libc::pid_t>);

impl Session {
    fn kill(&mut self) {
        if let Some(leader) = self.0.take() {
            // SAFETY: killpg only sends a signal. The group is the one the
            // command made with `setsid`, its leader not yet reaped.
            unsafe {
                libc::killpg(leader, libc::SIGKILL);
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Runs `cmd` for at most `wait`, writing `input` to its standard input
/// (which is empty without one), and returns what it printed and how it
/// ended; `None` when it didn't end in time. Whichever way this finishes,
/// and when it is dropped, everything still in the command's session is
/// killed. What leaves that session (with a `setsid` of its own) is not.
pub async fn output(
    mut cmd: Command,
    input: Option<&[u8]>,
    wait: Duration,
) -> io::Result<Option<Output>> {
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    // SAFETY: setsid is async-signal-safe, run in the child alone.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    crate::open_files::restore_in(cmd.as_std_mut());
    let mut child = cmd.spawn()?;
    let leader = child
        .id()
        .and_then(|id| libc::pid_t::try_from(id).ok())
        .filter(|id| *id > 1)
        .ok_or_else(|| io::Error::other("a program that started has no process id"))?;
    // Declared after the child, so dropped before it: the session is killed
    // before anything can reap its leader.
    let mut session = Session(Some(leader));

    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let in_time = {
        let pipes = async {
            let feed = async {
                if let (Some(mut to), Some(input)) = (stdin, input) {
                    // One that ends without reading it says so by how it ends.
                    let _ = to.write_all(input).await;
                }
            };
            let said = async {
                if let Some(from) = stdout.as_mut() {
                    let _ = from.read_to_end(&mut out).await;
                }
            };
            let erred = async {
                if let Some(from) = stderr.as_mut() {
                    let _ = from.read_to_end(&mut err).await;
                }
            };
            tokio::join!(feed, said, erred);
        };
        tokio::pin!(pipes);
        let mut drained = false;
        // The command's own end is waited for, not its pipes': what it
        // started may hold those open long after it.
        let ended = tokio::time::timeout(wait, async {
            let exited = exited(leader);
            tokio::pin!(exited);
            loop {
                tokio::select! {
                    unreaped = &mut exited => return unreaped,
                    () = &mut pipes, if !drained => drained = true,
                }
            }
        })
        .await;
        match ended {
            // It couldn't be waited for: its number may be another's now.
            Ok(false) => session.0 = None,
            Ok(true) | Err(_) => session.kill(),
        }
        if ended.is_ok() && !drained {
            let _ = tokio::time::timeout(DRAIN_FOR, &mut pipes).await;
        }
        ended.is_ok()
    };
    let status = child.wait().await?;
    Ok(in_time.then_some(Output {
        status,
        stdout: out,
        stderr: err,
    }))
}

/// Waits until `leader`, a child of this process, has ended, leaving it
/// unreaped. False when it can't be waited for.
async fn exited(leader: libc::pid_t) -> bool {
    loop {
        match has_exited(leader) {
            Some(false) => tokio::time::sleep(LOOK_EVERY).await,
            Some(true) => return true,
            None => return false,
        }
    }
}

/// Whether the child `leader` has ended, without reaping it; `None` when it
/// can't be told. Not `async`: on macOS a `siginfo_t` holds pointers, which
/// a future held across an await could not be sent between threads with.
fn has_exited(leader: libc::pid_t) -> Option<bool> {
    let id = libc::id_t::try_from(leader).ok()?;
    loop {
        // SAFETY: all zeroes is a valid siginfo_t.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid writes one siginfo_t into `info`.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if waited == 0 {
            // SAFETY: waitid filled it in, or left it zeroed: still running.
            return Some(unsafe { info.si_pid() } != 0);
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Something a wrapper starts that hangs: it says it started, and would
    /// say it lived on three seconds later. It ends itself then, so a run
    /// that fails to end it leaves nothing behind.
    const HANGS: &str = "(: > started; sleep 3; : > lived)";
    /// Long enough for [`HANGS`] to have said it lived, had it not been ended.
    const PAST_IT: Duration = Duration::from_millis(3500);
    /// Waits until [`HANGS`] has started.
    const ONCE_STARTED: &str = "while [ ! -e started ]; do sleep 0.05; done";

    /// A wrapper script in `dir` that runs `body` there.
    fn wrapper(dir: &Path, body: &str) -> Command {
        let path = dir.join("claude");
        crate::executable::write(
            &path,
            format!("#!/bin/sh\ncd '{}' || exit 1\n{body}\n", dir.display()),
        )
        .unwrap();
        Command::new(path)
    }

    /// [`output`], failing the test rather than hanging it.
    async fn run(cmd: Command, input: Option<&[u8]>, wait: Duration) -> Option<Output> {
        tokio::time::timeout(Duration::from_secs(10), output(cmd, input, wait))
            .await
            .expect("the run hung")
            .unwrap()
    }

    /// That what the wrapper in `dir` started was ended.
    async fn assert_ended(dir: &Path) {
        tokio::time::sleep(PAST_IT).await;
        assert!(dir.join("started").exists(), "it never started");
        assert!(
            !dir.join("lived").exists(),
            "what the wrapper started ran on"
        );
    }

    #[tokio::test]
    async fn a_run_out_of_time_ends_what_its_wrapper_started() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = wrapper(dir.path(), &format!("{HANGS} &\nwait"));
        let said = run(cmd, None, Duration::from_secs(2)).await;
        assert_ended(dir.path()).await;
        assert!(said.is_none(), "{said:?}");
    }

    #[tokio::test]
    async fn a_dropped_run_ends_what_its_wrapper_started() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = wrapper(dir.path(), &format!("{HANGS} &\nwait"));
        let dropped = tokio::time::timeout(
            Duration::from_secs(2),
            output(cmd, None, Duration::from_secs(30)),
        )
        .await;
        assert_ended(dir.path()).await;
        assert!(dropped.is_err(), "{dropped:?}");
    }

    #[tokio::test]
    async fn an_answer_is_read_and_what_still_holds_its_pipes_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = wrapper(
            dir.path(),
            &format!("echo out; echo err >&2\n{HANGS} &\n{ONCE_STARTED}\nexit 3"),
        );
        let said = run(cmd, None, Duration::from_secs(5)).await;
        assert_ended(dir.path()).await;
        let said = said.expect("the wrapper ended in time");
        assert_eq!(said.status.code(), Some(3));
        assert_eq!(said.stdout, b"out\n");
        assert_eq!(said.stderr, b"err\n");
    }

    #[tokio::test]
    async fn what_let_go_of_the_pipes_is_ended_too() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = wrapper(
            dir.path(),
            &format!("{HANGS} >/dev/null 2>&1 &\n{ONCE_STARTED}\necho out"),
        );
        let said = run(cmd, None, Duration::from_secs(5)).await;
        assert_ended(dir.path()).await;
        assert_eq!(said.expect("the wrapper ended in time").stdout, b"out\n");
    }

    #[tokio::test]
    async fn input_is_written_to_it_and_closed() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = wrapper(dir.path(), "read -r line; cat; echo \"got $line\"");
        let said = run(cmd, Some(b"tok\n"), Duration::from_secs(5)).await;
        assert_eq!(said.expect("it ended in time").stdout, b"got tok\n");
    }
}
