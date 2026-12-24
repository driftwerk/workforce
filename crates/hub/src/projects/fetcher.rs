//! Git operations for a single project repo: clone, pull, status.
//!
//! Working clone (with checkout). For bare clones used as a worktree
//! source, see `work_session::ensure_bare_base`. Both modules share the
//! GitHub URL + credential-helper plumbing in `git_ops`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eyre::{eyre, Result};
use serde::Serialize;
use tracing::{info, warn};

use workforce_common::redact::redact_secrets;
use workforce_projects::RepoSource;

use super::git_ops::{git_timeout, github_credential_helper, github_https_url, run_git};
use super::git_remote::{run_git_remote, STALL};

/// Outcome of `pull` for a single repo.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum PullOutcome {
    UpToDate,
    Updated { from: String, to: String },
    Cloned,
}

/// Snapshot of an on-disk repo's git state. Returned by the `projects.show`
/// tool; missing fields mean the directory wasn't a clone yet.
#[derive(Debug, Clone, Serialize, Default)]
pub struct RepoStatus {
    pub cloned: bool,
    pub current_branch: Option<String>,
    pub head_commit: Option<String>,
    pub dirty: bool,
}

/// One try of a fetch. A healthy fetch of a checkout takes seconds.
const FETCH_LIMIT: Duration = Duration::from_secs(120);

/// How a fetcher meets a remote that fails.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Patience {
    /// How often a step is tried.
    pub tries: u32,
    /// How long before the next try; twice that before the one after.
    pub wait: Duration,
    /// How long connecting may take.
    pub stall: Duration,
    /// How long one try of a fetch may take.
    pub fetch: Duration,
    /// How long a clone, or a reset that fetches file contents, may take,
    /// all its tries together.
    pub long: Duration,
    /// Whether this is the try at the end of an index pass, for the log.
    pub at_end: bool,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            tries: 3,
            wait: Duration::from_secs(2),
            stall: STALL,
            fetch: FETCH_LIMIT.min(git_timeout()),
            long: git_timeout(),
            at_end: false,
        }
    }
}

/// What is said of a failure that trying again will not change: a refused
/// login, or a repository or branch that is not there.
const WONT_PASS: [&str; 12] = [
    "authentication failed",
    "could not read username",
    "could not read password",
    "repository not found",
    "' not found",
    "returned error: 401",
    "returned error: 403",
    "returned error: 404",
    "couldn't find remote ref",
    "not found in upstream",
    "unknown revision",
    "access denied",
];

/// Whether a failed step may succeed if tried again.
pub(crate) fn may_pass(error: &str) -> bool {
    let error = error.to_lowercase();
    // GitHub refuses with a 403 when asked too often, which does pass.
    error.contains("rate limit") || !WONT_PASS.iter().any(|said| error.contains(said))
}

pub struct Fetcher {
    /// GitHub PAT used at clone time and embedded in the per-clone credential
    /// helper. `None` means anonymous (public repos only).
    token: Option<String>,
    /// Blobless partial clone (`--single-branch --filter=blob:none`): keeps
    /// full commit/tree history — so incremental `git diff --name-status`
    /// still works — but fetches file contents on demand, which keeps the
    /// initial clone fast on large repos. Only the knowledge indexer sets it;
    /// the /cc base clones stay full because they are re-materialised with
    /// `git clone --local`, which does not carry a partial clone's promisor.
    blobless: bool,
    patience: Patience,
}

impl Fetcher {
    /// Full clone. Used by the /cc flow, whose base clones are `git clone
    /// --local` sources.
    pub fn new(token: Option<String>) -> Self {
        Self {
            token,
            blobless: false,
            patience: Patience::default(),
        }
    }

    pub(crate) fn with_patience(mut self, patience: Patience) -> Self {
        self.patience = patience;
        self
    }

    /// Run the step `args`, which may talk to `source`'s remote, trying it
    /// again while it may yet succeed. `made` is what a failed try may leave
    /// behind and the next must not find.
    async fn remote(
        &self,
        source: &RepoSource,
        cwd: Option<&Path>,
        args: &[&str],
        made: Option<&Path>,
    ) -> Result<()> {
        let Patience {
            tries,
            wait,
            stall,
            fetch,
            long,
            at_end,
        } = self.patience;
        let repo = source.canonical_slug();
        // The command alone: a clone's arguments hold the token.
        let step = args[0];
        // A clone or a reset may rightly take long, and has one allowance
        // for all its tries; a fetch has one for each.
        let shared = step != "fetch";
        let first = Instant::now();
        let mut attempt = 1;
        loop {
            let started = Instant::now();
            let limit = match shared {
                true => long.saturating_sub(first.elapsed()),
                false => fetch,
            };
            let ran = run_git_remote(cwd, args, self.token.as_deref(), stall, limit).await;
            let duration_ms = started.elapsed().as_millis() as u64;
            let error = match ran {
                Ok(_) => {
                    info!(%repo, step, attempt, at_end, duration_ms, "git step done");
                    return Ok(());
                }
                Err(error) => error,
            };
            // The remote chooses some of these words: keep them to one line.
            let said = redact_secrets(&error.to_string()).replace(['\r', '\n'], " | ");
            warn!(%repo, step, attempt, at_end, duration_ms, error = %said, "git step failed");
            if let Some(made) = made {
                let _ = tokio::fs::remove_dir_all(made).await;
            }
            let spent = shared && first.elapsed() + wait * attempt >= long;
            if attempt >= tries || spent || !may_pass(&error.to_string()) {
                return Err(error);
            }
            tokio::time::sleep(wait * attempt).await;
            attempt += 1;
        }
    }

    /// Blobless partial clone for the indexer's private checkouts (see the
    /// [`blobless`](Self::blobless) field).
    pub fn new_blobless(token: Option<String>) -> Self {
        Self {
            token,
            blobless: true,
            patience: Patience::default(),
        }
    }

    /// Clone `source` into `dest` (which must not yet exist). After the
    /// clone the remote is rewritten to drop the token, and a local
    /// credential helper is installed so subsequent `pull`s still
    /// authenticate.
    pub async fn clone_repo(&self, source: &RepoSource, dest: &Path, branch: &str) -> Result<()> {
        if dest.exists() {
            return Err(eyre!(
                "clone destination already exists: {}",
                dest.display()
            ));
        }
        let RepoSource::Github { owner, repo: name } = source;
        let urls = github_https_url(owner, name, self.token.as_deref());
        self.clone_from(source, urls, dest, branch).await
    }

    /// How old an unfinished clone is when it can only be a leftover: the
    /// tries of one in progress share `long`.
    fn leftover_age(&self) -> Duration {
        self.patience.long.max(git_timeout()) * 2
    }

    /// [`clone_repo`](Self::clone_repo) from the first of `urls`, leaving the
    /// second as the remote. The clone is made beside `dest` and moved there
    /// whole, so that a failure removes nothing another clone put there.
    async fn clone_from(
        &self,
        source: &RepoSource,
        (token_url, public_url): (String, String),
        dest: &Path,
        branch: &str,
    ) -> Result<()> {
        let parent = dest
            .parent()
            .ok_or_else(|| eyre!("clone destination has no parent: {}", dest.display()))?;
        tokio::fs::create_dir_all(parent).await?;
        sweep(parent, self.leftover_age()).await;
        let made = parent.join(format!("{CLONING}{}", uuid::Uuid::new_v4().simple()));
        let _leftover = Leftover(made.clone());

        let made_str = made.to_string_lossy();
        let argv = clone_args(branch, self.blobless, &token_url, &made_str);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        self.remote(source, None, &argv, Some(&made)).await?;

        run_git(
            Some(&made),
            &["remote", "set-url", "origin", &public_url],
            self.token.as_deref(),
        )
        .await?;

        // Disable implicit `git gc` on this clone. Each /cc session
        // materialises a child clone via `git clone --local`, which
        // hardlinks objects from this base. An auto-gc here can prune
        // unreachable objects that those child clones still reference,
        // producing silent corruption that surfaces hours later as
        // "object not found" mid-/cc-turn. Disabling gc.auto is cheap
        // (these clones never grow unbounded — pulls reset --hard) and
        // removes the foot-gun outright.
        run_git(
            Some(&made),
            &["config", "--local", "gc.auto", "0"],
            self.token.as_deref(),
        )
        .await?;

        self.install_credential_helper(&made).await?;
        tokio::fs::rename(&made, dest)
            .await
            .map_err(|e| eyre!("could not move the clone to {}: {e}", dest.display()))?;

        Ok(())
    }

    /// (Re)install the credential helper from the configured token, single-valued
    /// via `--replace-all` so the reuse path (`pull_repo`) self-heals a rotated
    /// token instead of authenticating a `fetch` with the one baked at clone
    /// time. No-op for anonymous (token-less) fetchers.
    async fn install_credential_helper(&self, dest: &Path) -> Result<()> {
        if let Some(t) = &self.token {
            run_git(
                Some(dest),
                &[
                    "config",
                    "--local",
                    "--replace-all",
                    "credential.helper",
                    &github_credential_helper(t),
                ],
                self.token.as_deref(),
            )
            .await?;
        }
        Ok(())
    }

    /// Fast-forward `dest` to `origin/{branch}`. If the directory doesn't
    /// exist yet, perform an initial clone instead — callers asking to pull
    /// generally just want "make this match upstream". Returns `Cloned` when
    /// the dir was missing, `UpToDate` when nothing changed, otherwise
    /// `Updated { from, to }` with short SHAs.
    pub async fn pull_repo(
        &self,
        source: &RepoSource,
        dest: &Path,
        branch: &str,
    ) -> Result<PullOutcome> {
        if !dest.exists() {
            self.clone_repo(source, dest, branch).await?;
            return Ok(PullOutcome::Cloned);
        }
        // Reinstall the credential helper before fetching so a rotated token
        // self-heals on the reuse path — the clone-time helper would otherwise
        // keep authenticating with the stale token until the base is wiped.
        self.install_credential_helper(dest).await?;
        // A leftover too young to remove when `dest` was cloned is not met by
        // another clone, so look again here.
        if let Some(parent) = dest.parent() {
            sweep(parent, self.leftover_age()).await;
        }
        let before = head_sha(dest).await?;
        self.remote(source, Some(dest), &["fetch", "origin"], None)
            .await?;
        // A blobless checkout fetches file contents here.
        let upstream = format!("origin/{branch}");
        self.remote(source, Some(dest), &["reset", "--hard", &upstream], None)
            .await?;
        let after = head_sha(dest).await?;
        if before == after {
            Ok(PullOutcome::UpToDate)
        } else {
            Ok(PullOutcome::Updated {
                from: short(&before),
                to: short(&after),
            })
        }
    }
}

/// How the name of a directory a clone is being made in begins.
const CLONING: &str = ".cloning-";

/// Remove what a hub that was killed in mid-clone left in `parent`: the
/// unfinished clones at least `age` old.
async fn sweep(parent: &Path, age: Duration) {
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry.file_name().to_string_lossy().starts_with(CLONING) {
            continue;
        }
        let changed = entry.metadata().await.and_then(|m| m.modified()).ok();
        if changed
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|e| e >= age)
        {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

/// A directory removed, if still there, when this is dropped: a clone that
/// was not finished, whose config holds the token.
struct Leftover(PathBuf);

impl Drop for Leftover {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Local-only git status — no network IO. Used by `projects.show`; default
/// fields signal an uncloned / non-git directory.
pub async fn read_status(dest: &Path) -> Result<RepoStatus> {
    if !dest.join(".git").exists() {
        return Ok(RepoStatus::default());
    }
    let current_branch = run_git_capture(dest, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .ok();
    let head_commit = run_git_capture(dest, &["rev-parse", "HEAD"]).await.ok();
    let porcelain = run_git_capture(dest, &["status", "--porcelain"]).await?;
    Ok(RepoStatus {
        cloned: true,
        current_branch,
        head_commit,
        dirty: !porcelain.is_empty(),
    })
}

async fn head_sha(dest: &Path) -> Result<String> {
    run_git_capture(dest, &["rev-parse", "HEAD"]).await
}

async fn run_git_capture(cwd: &Path, args: &[&str]) -> Result<String> {
    run_git(Some(cwd), args, None)
        .await
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn short(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// Build `git clone` arguments. Blobless mode adds `--single-branch
/// --filter=blob:none` (fast clone of a large repo, full history kept for
/// incremental diffs); full mode is the previous behaviour, preserved for the
/// /cc base clones that get `git clone --local`d.
fn clone_args(branch: &str, blobless: bool, url: &str, dest: &str) -> Vec<String> {
    let mut args = vec![
        "clone".to_string(),
        "--branch".to_string(),
        branch.to_string(),
    ];
    if blobless {
        args.push("--single-branch".to_string());
        args.push("--filter=blob:none".to_string());
    }
    args.push(url.to_string());
    args.push(dest.to_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_testing::Lines;
    use crate::projects::test_remote::{Fault, Remote};
    use std::io::Read;
    use tempfile::TempDir;
    use tokio::process::Command;

    /// Build a self-contained git source we can clone from. Uses a local
    /// `git init --bare` + an initial commit pushed via a working clone,
    /// so the tests don't touch the network.
    async fn local_git_source(tmp: &Path) -> PathBuf {
        let bare = tmp.join("origin.git");
        tokio::fs::create_dir(&bare).await.unwrap();
        Command::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .current_dir(&bare)
            .output()
            .await
            .unwrap();

        let seed = tmp.join("seed");
        Command::new("git")
            .args(["clone", &bare.to_string_lossy(), &seed.to_string_lossy()])
            .output()
            .await
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();
        tokio::fs::write(seed.join("README"), "hello")
            .await
            .unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();
        Command::new("git")
            .args(["push", "origin", "main"])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();

        bare
    }

    /// Test fetcher that targets a local bare repo, bypassing the github.com
    /// URL builder.
    async fn clone_local(source: &Path, dest: &Path, branch: &str) -> Result<()> {
        if let Some(p) = dest.parent() {
            tokio::fs::create_dir_all(p).await?;
        }
        run_git(
            None,
            &[
                "clone",
                "--branch",
                branch,
                &source.to_string_lossy(),
                &dest.to_string_lossy(),
            ],
            None,
        )
        .await
        .map(|_| ())
    }

    fn sample_source() -> RepoSource {
        RepoSource::Github {
            owner: "acme".into(),
            repo: "widgets".into(),
        }
    }

    fn hasty(tries: u32) -> Patience {
        Patience {
            tries,
            wait: Duration::from_millis(10),
            stall: Duration::from_secs(2),
            fetch: Duration::from_secs(20),
            long: Duration::from_secs(30),
            at_end: false,
        }
    }

    async fn pull_from(remote: Fault, tries: u32) -> (Result<PullOutcome>, usize) {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("clones/widgets");
        let remote = Remote::behind(tmp.path(), &dest, remote).await;
        let fetcher = Fetcher::new(None).with_patience(hasty(tries));
        let pulled = fetcher.pull_repo(&sample_source(), &dest, "main").await;
        (pulled, remote.fetches())
    }

    #[tokio::test]
    async fn a_fetch_that_fails_is_tried_up_to_twice_more() {
        let failing = |times| Fault::Status { times, status: 500 };
        let (pulled, fetches) = pull_from(failing(2), 3).await;
        assert!(
            matches!(pulled, Ok(PullOutcome::Updated { .. })),
            "{pulled:?}"
        );
        assert_eq!(fetches, 3);
        let (pulled, fetches) = pull_from(failing(100), 3).await;
        let _ = pulled.unwrap_err();
        assert_eq!(fetches, 3);
    }

    #[tokio::test]
    async fn a_refused_login_or_a_missing_repository_is_not_tried_again() {
        for status in [401, 403, 404] {
            let (pulled, fetches) = pull_from(Fault::Status { times: 100, status }, 3).await;
            let _ = pulled.unwrap_err();
            assert_eq!(fetches, 1, "{status}");
        }
    }

    #[tokio::test]
    async fn a_busy_upload_pack_that_sends_only_keepalives_is_waited_for() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("clones/widgets");
        // Long enough, and with the real stall, for the low-speed rule this
        // replaced to have cut it off.
        let busy = Duration::from_secs(90);
        Remote::behind(tmp.path(), &dest, Fault::SlowPack(busy)).await;
        let fetcher = Fetcher::new(None).with_patience(Patience {
            stall: STALL,
            fetch: Duration::from_secs(150),
            ..hasty(1)
        });
        let started = Instant::now();
        let pulled = fetcher.pull_repo(&sample_source(), &dest, "main").await;
        assert!(
            matches!(pulled, Ok(PullOutcome::Updated { .. })),
            "{pulled:?}"
        );
        assert!(started.elapsed() >= busy, "the pack was slow to come");
    }

    #[tokio::test]
    async fn what_a_killed_hub_left_of_a_clone_is_removed_once_old() {
        let tmp = TempDir::new().unwrap();
        let left = tmp.path().join(format!("{CLONING}dead"));
        let kept = tmp.path().join("widgets");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        sweep(tmp.path(), Duration::from_secs(3600)).await;
        assert!(left.exists(), "it may still be being made");
        sweep(tmp.path(), Duration::ZERO).await;
        assert!(!left.exists() && kept.exists());
    }

    #[tokio::test]
    async fn a_pull_removes_an_old_leftover_beside_its_checkout() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("clones/widgets");
        let healthy = Fault::Status {
            times: 0,
            status: 500,
        };
        Remote::behind(tmp.path(), &dest, healthy).await;
        let left = dest.with_file_name(format!("{CLONING}dead"));
        std::fs::create_dir(&left).unwrap();
        std::fs::File::open(&left)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        Fetcher::new(None)
            .pull_repo(&sample_source(), &dest, "main")
            .await
            .unwrap();
        assert!(!left.exists());
    }

    #[test]
    fn a_403_for_asking_too_often_is_tried_again() {
        assert!(may_pass(
            "remote: You have exceeded a secondary rate limit. \
             fatal: The requested URL returned error: 403"
        ));
        assert!(!may_pass("The requested URL returned error: 403"));
    }

    /// The address of a remote that takes connections and says nothing, and
    /// a receiver told when one of them is closed by the other end.
    fn silent_remote() -> (std::net::SocketAddr, std::sync::mpsc::Receiver<()>) {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = silent.local_addr().unwrap();
        let (closed, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for connection in silent.incoming() {
                let (mut connection, closed) = (connection.unwrap(), closed.clone());
                std::thread::spawn(move || {
                    let mut bytes = [0; 1024];
                    while connection.read(&mut bytes).is_ok_and(|n| n > 0) {}
                    let _ = closed.send(());
                });
            }
        });
        (address, told)
    }

    #[tokio::test]
    async fn a_clone_has_one_allowance_for_all_its_tries() {
        let (address, _closed) = silent_remote();
        let url = format!("http://{address}/repo.git");
        let tmp = TempDir::new().unwrap();
        let fetcher = Fetcher::new(None).with_patience(Patience {
            long: Duration::from_secs(4),
            // Connecting is not what ends a try here.
            stall: STALL,
            ..hasty(3)
        });
        let started = Instant::now();
        let source = sample_source();
        let dest = tmp.path().join("widgets");
        let cloning = fetcher.clone_from(&source, (url.clone(), url), &dest, "main");
        let cloned = tokio::time::timeout(Duration::from_secs(30), cloning)
            .await
            .expect("the allowance ends the clone");
        let _ = cloned.unwrap_err();
        let took = started.elapsed();
        assert!(took >= Duration::from_secs(4), "{took:?}");
        // Three allowances of their own would be 12s.
        assert!(took < Duration::from_secs(10), "{took:?}");
    }

    #[tokio::test]
    async fn a_cancelled_clone_stops_git_and_leaves_nothing() {
        let (address, closed) = silent_remote();
        let url = format!("http://{address}/repo.git");
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("clones/widgets");
        // Nothing but the cancellation is to end it.
        let fetcher = Fetcher::new(None).with_patience(Patience {
            stall: STALL,
            ..hasty(1)
        });
        let source = sample_source();
        let cloning = fetcher.clone_from(&source, (url.clone(), url), &dest, "main");
        tokio::time::timeout(Duration::from_secs(2), cloning)
            .await
            .expect_err("still cloning when cancelled");
        closed
            .recv_timeout(Duration::from_secs(5))
            .expect("git let go of its connection");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let left = std::fs::read_dir(dest.parent().unwrap()).unwrap().count();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn a_clone_that_fails_leaves_what_another_put_there() {
        let (lines, _guard, _others) = Lines::capture();
        let tmp = TempDir::new().unwrap();
        let failing = Fault::Status {
            times: 100,
            status: 500,
        };
        let remote = Remote::behind(tmp.path(), &tmp.path().join("other"), failing).await;
        let dest = tmp.path().join("clones/widgets");
        let with_token = remote.url.replace("://", "://x-access-token:ghp_SECRET@");
        let fetcher = Fetcher::new(None).with_patience(Patience {
            wait: Duration::from_millis(500),
            ..hasty(2)
        });
        let source = sample_source();
        let cloning = fetcher.clone_from(&source, (with_token, remote.url.clone()), &dest, "main");
        let another = async {
            while remote.fetches() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::write(dest.join("theirs"), "kept").unwrap();
        };
        let (cloned, ()) = tokio::join!(cloning, another);
        let _ = cloned.unwrap_err();
        assert!(dest.join("theirs").exists());
        let beside = std::fs::read_dir(dest.parent().unwrap()).unwrap().count();
        assert_eq!(beside, 1, "nothing left of the failed clone");
        let log = lines.text();
        assert!(log.contains("step=\"clone\""), "{log}");
        assert!(!log.contains("ghp_SECRET"), "{log}");
    }

    /// A remote that takes connections and says nothing: over `http`, after
    /// the request; over `https`, in the TLS handshake. Given up on after
    /// `bound`.
    async fn given_up_on_a_silent_remote(scheme: &str, fetch: u64, bound: Duration) {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("clones/widgets");
        let (address, _closed) = silent_remote();
        let url = format!("{scheme}://{address}/repo.git");
        Remote::behind(
            tmp.path(),
            &dest,
            Fault::Status {
                times: 0,
                status: 500,
            },
        )
        .await;
        run_git(Some(&dest), &["remote", "set-url", "origin", &url], None)
            .await
            .unwrap();

        let fetcher = Fetcher::new(None).with_patience(Patience {
            fetch: Duration::from_secs(fetch),
            ..hasty(1)
        });
        let source = sample_source();
        let started = Instant::now();
        let pulled = tokio::time::timeout(
            Duration::from_secs(30),
            fetcher.pull_repo(&source, &dest, "main"),
        )
        .await
        .expect("a silent remote is given up on");
        let _ = pulled.unwrap_err();
        let took = started.elapsed();
        assert!(took >= bound, "{took:?}");
        assert!(took < bound + Duration::from_secs(8), "{took:?}");
    }

    #[tokio::test]
    async fn a_remote_that_answers_nothing_is_given_up_on_at_the_time_limit() {
        given_up_on_a_silent_remote("http", 5, Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn a_remote_that_stalls_the_handshake_is_given_up_on_sooner() {
        given_up_on_a_silent_remote("https", 20, Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn each_try_is_logged_with_its_repository_and_without_the_token() {
        let (lines, _guard, _others) = Lines::capture();
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("clones/widgets");
        let failing = Fault::Status {
            times: 100,
            status: 500,
        };
        Remote::behind(tmp.path(), &dest, failing).await;
        let fetcher = Fetcher::new(Some("ghp_SECRET".into())).with_patience(hasty(2));
        let _ = fetcher
            .pull_repo(&sample_source(), &dest, "main")
            .await
            .unwrap_err();
        let log = lines.text();
        // The remote said a token of its own, which git repeats.
        assert!(log.contains("remote: [REDACTED GITHUB_PAT]"), "{log}");
        assert!(!log.contains("ghp_AB"), "{log}");
        for said in [
            "attempt=1",
            "attempt=2",
            "repo=acme/widgets",
            "duration_ms=",
        ] {
            assert!(log.contains(said), "{said}: {log}");
        }
        assert!(!log.contains("ghp_SECRET"), "{log}");
    }

    #[tokio::test]
    async fn read_status_on_missing_dir_returns_uncloned() {
        let tmp = TempDir::new().unwrap();
        let s = read_status(&tmp.path().join("missing")).await.unwrap();
        assert!(!s.cloned);
    }

    #[tokio::test]
    async fn pull_reports_up_to_date_then_updated_after_remote_advances() {
        let tmp = TempDir::new().unwrap();
        let bare = local_git_source(tmp.path()).await;
        let dest = tmp.path().join("clones/rails");
        clone_local(&bare, &dest, "main").await.unwrap();

        let f = Fetcher::new(None);

        // Pull against unchanged origin: up-to-date.
        let outcome = f.pull_repo(&sample_source(), &dest, "main").await.unwrap();
        assert!(matches!(outcome, PullOutcome::UpToDate));

        // Push a new commit through a second seed clone.
        let seed = tmp.path().join("seed2");
        Command::new("git")
            .args(["clone", &bare.to_string_lossy(), &seed.to_string_lossy()])
            .output()
            .await
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();
        tokio::fs::write(seed.join("README"), "hello v2")
            .await
            .unwrap();
        Command::new("git")
            .args(["commit", "-am", "v2"])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();
        Command::new("git")
            .args(["push", "origin", "main"])
            .current_dir(&seed)
            .output()
            .await
            .unwrap();

        let outcome = f.pull_repo(&sample_source(), &dest, "main").await.unwrap();
        assert!(matches!(outcome, PullOutcome::Updated { .. }));
    }

    #[tokio::test]
    async fn read_status_reports_branch_and_clean_state() {
        let tmp = TempDir::new().unwrap();
        let bare = local_git_source(tmp.path()).await;
        let dest = tmp.path().join("clones/rails");
        clone_local(&bare, &dest, "main").await.unwrap();

        let s = read_status(&dest).await.unwrap();
        assert!(s.cloned);
        assert_eq!(s.current_branch.as_deref(), Some("main"));
        assert!(!s.dirty);
        assert!(s.head_commit.is_some());
    }

    #[tokio::test]
    async fn read_status_flags_dirty_when_working_tree_modified() {
        let tmp = TempDir::new().unwrap();
        let bare = local_git_source(tmp.path()).await;
        let dest = tmp.path().join("clones/rails");
        clone_local(&bare, &dest, "main").await.unwrap();

        tokio::fs::write(dest.join("README"), "modified locally")
            .await
            .unwrap();
        let s = read_status(&dest).await.unwrap();
        assert!(s.dirty);
    }

    #[tokio::test]
    async fn install_credential_helper_is_single_valued_and_refreshes() {
        // Only touches `git config` — no network, no clone.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("r");
        tokio::fs::create_dir(&repo).await.unwrap();
        Command::new("git")
            .args(["init"])
            .current_dir(&repo)
            .output()
            .await
            .unwrap();

        Fetcher::new(Some("ghp_STALE".into()))
            .install_credential_helper(&repo)
            .await
            .unwrap();
        Fetcher::new(Some("ghp_FRESH".into()))
            .install_credential_helper(&repo)
            .await
            .unwrap();

        let out = run_git(
            Some(&repo),
            &["config", "--local", "--get-all", "credential.helper"],
            None,
        )
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.lines().count(),
            1,
            "credential.helper must stay single-valued across reuse, got: {stdout:?}"
        );
        assert!(stdout.contains("ghp_FRESH"), "fresh token must win");
        assert!(!stdout.contains("ghp_STALE"), "stale token must be gone");
    }

    #[test]
    fn clone_args_blobless_adds_partial_clone_flags() {
        let args = clone_args("main", true, "URL", "DEST");
        assert!(args.contains(&"--single-branch".to_string()));
        assert!(args.contains(&"--filter=blob:none".to_string()));
        assert_eq!(args.first().map(String::as_str), Some("clone"));
        assert_eq!(args.last().map(String::as_str), Some("DEST"));
    }

    #[test]
    fn clone_args_full_is_unchanged_and_has_no_partial_flags() {
        let args = clone_args("main", false, "URL", "DEST");
        assert_eq!(args, vec!["clone", "--branch", "main", "URL", "DEST"]);
    }
}
