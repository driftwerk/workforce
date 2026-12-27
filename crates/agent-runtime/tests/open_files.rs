//! A process that raised its open files limit gives the original one to the
//! programs it runs. A limit is the whole process's, so this test has a
//! binary to itself.

#![cfg(unix)]

use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use workforce_agent::tools::exec_runner::GroupChild;
use workforce_common::open_files::{raise, Raised};

/// Sets this process's soft limit, as whatever started it would have.
fn start_with(soft: u64) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit read and write the struct passed.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        limit.rlim_cur = soft;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
    }
}

/// The soft limit a child started the way agents and shells are sees.
async fn child_sees() -> String {
    let mut command = Command::new("sh");
    command.args(["-c", "ulimit -Sn"]).stdout(Stdio::piped());
    let mut child = GroupChild::spawn(&mut command).unwrap();
    let mut seen = String::new();
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_to_string(&mut seen).await.unwrap();
    child.wait().await.unwrap();
    seen.trim().to_string()
}

#[tokio::test]
async fn a_raised_limit_is_this_processs_alone() {
    start_with(256);
    assert_eq!(
        raise(1024).unwrap(),
        Raised {
            from: 256,
            to: 1024
        }
    );

    // More than the old limit allowed, all open at once.
    let held: Vec<_> = (0..400)
        .map(|_| std::fs::File::open("/dev/null").expect("under the raised limit"))
        .collect();
    assert_eq!(child_sees().await, "256");
    drop(held);

    // Already high enough: left alone, and children still get the first.
    assert_eq!(
        raise(512).unwrap(),
        Raised {
            from: 1024,
            to: 1024
        }
    );
    assert_eq!(child_sees().await, "256");
}
