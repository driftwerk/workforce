//! How many files, sockets and pipes this process may have open at once
//! (`RLIMIT_NOFILE`): raised for a long-running server, and given back as it
//! was to the programs it runs for others.
//!
//! A Mac app starts with a soft limit of 256, and many Linux systems with
//! 1,024. A hub reaches the first in everyday use, and from then on it can
//! open no file, accept no connection and start no program.
//!
//! A child inherits the limit its parent has when it starts it, so whatever
//! starts an agent, a shell or another server calls [`restore_in`] on the
//! command. A child nobody does that for runs with the raised limit, which
//! is why [`SERVER`] is a modest number: some programs do work for every
//! descriptor they might have. The shells of Desk's terminals are such
//! children: portable-pty starts them, with no hook to restore the limit in.

/// The soft limit a long-running server (a hub, Desk's PTY holder) asks for:
/// many times what a busy one holds, and no more than any macOS or Linux
/// allows (macOS's own `OPEN_MAX`).
pub const SERVER: u64 = 10_240;

/// The soft limit before and after [`raise`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Raised {
    pub from: u64,
    pub to: u64,
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::sync::OnceLock;

    use super::Raised;

    /// The limit this process started with, once it has been raised.
    static ORIGINAL: OnceLock<libc::rlimit> = OnceLock::new();

    fn current() -> io::Result<libc::rlimit> {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit writes the struct passed.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(limit)
    }

    /// Raises this process's soft limit to `target`, or to its hard limit
    /// where that is lower. A limit already that high is left as it is, and
    /// the hard limit is never touched.
    pub fn raise(target: u64) -> io::Result<Raised> {
        let original = current()?;
        let to = target.min(original.rlim_max);
        if original.rlim_cur >= to {
            return Ok(Raised {
                from: original.rlim_cur,
                to: original.rlim_cur,
            });
        }
        let raised = libc::rlimit {
            rlim_cur: to,
            rlim_max: original.rlim_max,
        };
        // SAFETY: setrlimit reads the struct passed.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The first raise knows what the process started with.
        let _ = ORIGINAL.set(original);
        Ok(Raised {
            from: original.rlim_cur,
            to: current()?.rlim_cur,
        })
    }

    /// Has `command`'s child start with the limit this process started
    /// with. Does nothing in a process that never raised its own. Call it
    /// after any other `pre_exec`, so that those run under the raised limit.
    /// For a tokio command, pass its `as_std_mut()`.
    pub fn restore_in(command: &mut std::process::Command) {
        let Some(original) = ORIGINAL.get().copied() else {
            return;
        };
        // SAFETY: setrlimit is async-signal-safe and changes only the
        // child's own limit.
        unsafe {
            command.pre_exec(move || {
                libc::setrlimit(libc::RLIMIT_NOFILE, &original);
                Ok(())
            });
        }
    }
}

#[cfg(unix)]
pub use unix::{raise, restore_in};

/// Nothing to raise: Windows has no such limit.
#[cfg(not(unix))]
pub fn raise(_target: u64) -> std::io::Result<Raised> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Nothing to give back: see [`raise`].
#[cfg(not(unix))]
pub fn restore_in(_command: &mut std::process::Command) {}
