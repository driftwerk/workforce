//! A fresh git worktree for a session, under the repo's own `.worktrees/`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use eyre::{Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// How long git may take to answer what only reads the repository's own
/// small files: far past a cold or busy disk's, so past it git hangs.
const LOOKS_WITHIN: Duration = Duration::from_secs(60);

/// How long git may take over a repository's files: making a worktree,
/// removing one, reading what changed in it. Mostly the disk's time, but a
/// repository with Git LFS or a partial clone downloads what it checks out:
/// 1 GB at 15 Mbit/s is 9 minutes. Past that it is taken to hang, and the
/// start waiting on it, with every start behind that one, is let go.
const FILES_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 15 } else { 10 * 60 });

/// How long git, told to stop, has to clear up after itself before it is
/// killed.
const STOPS_WITHIN: Duration = Duration::from_secs(5);

/// Git hadn't ended in its time, and was stopped: what it was asked isn't
/// known, so it is never read as a no.
#[derive(Debug, thiserror::Error)]
#[error("git {asked} took over {}s, so Desk stopped it", .within.as_secs())]
struct Overran {
    asked: String,
    within: Duration,
}

/// Git's process group, all that git started with it: asked to stop when
/// git's asker is gone, so git removes what it half made though no one waits
/// for it (the hub's own stop, too); left alone once git has ended.
struct Group(Option<i32>);

impl Group {
    fn signal(&self, signal: i32) {
        if let Some(pid) = self.0 {
            // SAFETY: killpg only signals the group git was started in.
            unsafe {
                libc::killpg(pid, signal);
            }
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.signal(libc::SIGTERM);
    }
}

/// What git says of the repository at `dir`, read from its own small files
/// ([`LOOKS_WITHIN`]).
async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_within(dir, args, &[], LOOKS_WITHIN).await
}

/// [`git`], none where git says no; an error only when it didn't answer in
/// time.
async fn asked(dir: &Path, args: &[&str]) -> Result<Option<String>> {
    match git(dir, args).await {
        Ok(said) => Ok(Some(said)),
        Err(e) if e.is::<Overran>() => Err(e),
        Err(_) => Ok(None),
    }
}

/// Runs git with `env` set for it, for at most `within`: past that, it and
/// all it started are stopped, first asked to (git then removes what it
/// half made), and the error is [`Overran`].
async fn git_within(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    within: Duration,
) -> Result<String> {
    // git's own words, untranslated: [`unmade`] reads them.
    let mut child = Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("running git")?;
    let mut group = Group(child.id().and_then(|pid| i32::try_from(pid).ok()));
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let ran = tokio::time::timeout(within, async {
        tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        )
    })
    .await;
    let Ok(ran) = ran else {
        group.signal(libc::SIGTERM);
        let _ = tokio::time::timeout(STOPS_WITHIN, child.wait()).await;
        // Whatever of it didn't stop when asked.
        group.signal(libc::SIGKILL);
        group.0 = None;
        if tokio::time::timeout(STOPS_WITHIN, child.wait())
            .await
            .is_err()
        {
            tracing::warn!(git = %args.join(" "), "git was killed, but hasn't ended");
        }
        return Err(Overran {
            asked: args.join(" "),
            within,
        }
        .into());
    };
    let (status, ..) = ran.context("running git")?;
    group.0 = None;
    if !status.success() {
        eyre::bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&err).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// The worktree folders being looked for or made now, each by its branch's
/// first name for it.
static MAKING: LazyLock<parking_lot::Mutex<Making>> = LazyLock::new(Default::default);

type Making = HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>;

/// Held while the worktree at `path` is looked for and made: another start
/// on its branch waits, and never takes a half-made one, which may yet be
/// removed, for its own.
async fn making(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut making = MAKING.lock();
        making.retain(|_, lock| lock.strong_count() > 0);
        let held = making.get(path).and_then(Weak::upgrade);
        match held {
            Some(lock) => lock,
            None => {
                let lock: Arc<tokio::sync::Mutex<()>> = Arc::default();
                making.insert(path.to_path_buf(), Arc::downgrade(&lock));
                lock
            }
        }
    };
    lock.lock_owned().await
}

pub fn slug(branch: &str) -> String {
    let s: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    s.split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// What answers a start whose worktree belongs to something else.
pub const TAKEN: &str = "worktree_taken";

/// Why [`create`] has no worktree to give.
#[derive(Debug, thiserror::Error)]
pub enum Unmade {
    /// Its folder, or its branch, is held by something else: no retry
    /// changes that until someone moves it.
    #[error("{0}")]
    Taken(String),
    #[error(transparent)]
    Failed(#[from] eyre::Report),
}

/// What [`create`] does when `branch`'s worktree folder is held by
/// something else and the branch has no worktree of its own beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnTaken {
    /// It is [`Unmade::Taken`].
    Refuse,
    /// What holds it is left as it is: the worktree is made in the first
    /// of `<slug>-2`, `<slug>-3`, … that is free.
    Beside,
}

impl From<bool> for OnTaken {
    fn from(beside: bool) -> Self {
        match beside {
            true => Self::Beside,
            false => Self::Refuse,
        }
    }
}

/// What [`Place::make`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Make {
    /// It is there already.
    There,
    Add,
    /// Added over git's entry for a folder gone.
    Over,
}

/// Where [`create`] finds or makes `branch`'s worktree.
#[derive(Debug)]
pub struct Place {
    root: PathBuf,
    branch: String,
    pub path: PathBuf,
    make: Make,
}

impl Place {
    fn at(root: &Path, branch: &str, path: PathBuf, standing: Standing) -> Result<Self, String> {
        let make = match standing {
            Standing::Own => Make::There,
            Standing::Free => Make::Add,
            Standing::Stale => Make::Over,
            Standing::Taken(why) => return Err(why),
        };
        Ok(Self {
            root: root.to_path_buf(),
            branch: branch.to_string(),
            path,
            make,
        })
    }

    /// The worktree, made when it isn't there.
    pub async fn make(self) -> Result<PathBuf, Unmade> {
        if self.make != Make::There {
            add(
                &self.root,
                &self.path,
                &self.branch,
                None,
                self.make == Make::Over,
            )
            .await
            .map_err(unmade)?;
        }
        Ok(self.path)
    }
}

/// `branch`'s worktree, `<repo>/.worktrees/<slug>`: the one there already
/// when it is that branch's, as git lists it (its uncommitted work kept),
/// or the branch's own beside it (`<slug>-N`, as [`OnTaken::Beside`] makes
/// it); else made (new from HEAD, or the existing branch), over git's entry
/// for a folder deleted by hand. A folder there that isn't, a locked entry,
/// or the branch checked out elsewhere, is as `on_taken` says. Beside, a
/// folder taken between finding it and making it is found afresh once.
pub async fn create(cwd: &Path, branch: &str, on_taken: OnTaken) -> Result<PathBuf, Unmade> {
    let (root, path) = located(cwd, branch).await?;
    let _making = making(&path).await;
    let found = || place_at(&root, path.clone(), branch, on_taken);
    match (found().await?.make().await, on_taken) {
        (Err(Unmade::Taken(_)), OnTaken::Beside) => found().await?.make().await,
        (made, _) => made,
    }
}

/// Where [`create`] finds or makes `branch`'s worktree, nothing made yet.
pub async fn place(cwd: &Path, branch: &str, on_taken: OnTaken) -> Result<Place, Unmade> {
    let (root, path) = located(cwd, branch).await?;
    place_at(&root, path, branch, on_taken).await
}

/// [`place`], `path` being `branch`'s own folder in the repository at `root`.
async fn place_at(
    root: &Path,
    path: PathBuf,
    branch: &str,
    on_taken: OnTaken,
) -> Result<Place, Unmade> {
    let list: Vec<Listed> = worktrees(root)
        .await?
        .into_iter()
        .map(|w| Listed {
            gone: !w.path.exists(),
            path: canonical(&w.path),
            ..w
        })
        .collect();
    let on_branch = |p: &Path| {
        list.iter()
            .any(|w| !w.gone && w.branch.as_deref() == Some(branch) && w.path == canonical(p))
    };
    let at = |path: PathBuf| {
        let standing = standing(&list, &canonical(&path), path.exists(), branch);
        Place::at(root, branch, path, standing)
    };
    let why = match at(path) {
        Ok(place) => return Ok(place),
        Err(why) => why,
    };
    let name = slug(branch);
    let beside: Vec<PathBuf> = (2..=FRESH_TRIES)
        .map(|n| root.join(".worktrees").join(format!("{name}-{n}")))
        .collect();
    // A branch git keeps checked out elsewhere has no other folder.
    let held = list
        .iter()
        .any(|w| w.branch.as_deref() == Some(branch) && (!w.gone || w.locked));
    match (beside.iter().find(|p| on_branch(p)), on_taken) {
        (Some(own), _) => at(own.clone()).map_err(Unmade::Taken),
        (None, OnTaken::Refuse) => Err(Unmade::Taken(why)),
        (None, OnTaken::Beside) if held => Err(Unmade::Taken(why)),
        (None, OnTaken::Beside) => beside.into_iter().find_map(|p| at(p).ok()).ok_or_else(|| {
            Unmade::Taken(format!(
                "{why}; nor is any of {name}-2 to {name}-{FRESH_TRIES} beside it free"
            ))
        }),
    }
}

/// `root`'s worktrees as git lists them: NUL-separated where git can
/// (2.36 and later), else by line.
async fn worktrees(root: &Path) -> Result<Vec<Listed>> {
    match git(root, &["worktree", "list", "--porcelain", "-z"]).await {
        Ok(out) => Ok(listed(&out, '\0')),
        Err(e) if e.is::<Overran>() => Err(e),
        Err(_) => git(root, &["worktree", "list", "--porcelain"])
            .await
            .map(|out| listed(&out, '\n')),
    }
}

/// A worktree as `git worktree list --porcelain` says it: its folder, its
/// branch (none when detached), whether it is locked, and whether that is as
/// git hasn't finished making it; and whether its folder is gone, as
/// [`create`] finds it.
#[derive(Debug, PartialEq)]
struct Listed {
    path: PathBuf,
    branch: Option<String>,
    locked: bool,
    half_made: bool,
    gone: bool,
}

/// The worktrees of a porcelain listing whose fields end in `sep`, each
/// worktree's fields closed by an empty one.
fn listed(porcelain: &str, sep: char) -> Vec<Listed> {
    porcelain
        .split(sep)
        .collect::<Vec<_>>()
        .split(|f| f.is_empty())
        .filter_map(|fields| {
            let path = fields.iter().find_map(|f| f.strip_prefix("worktree "))?;
            let branch = fields
                .iter()
                .find_map(|f| f.strip_prefix("branch "))
                .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
            Some(Listed {
                path: PathBuf::from(path),
                branch,
                locked: fields
                    .iter()
                    .any(|f| *f == "locked" || f.starts_with("locked ")),
                // What git locks one with until it has checked it out.
                half_made: fields.contains(&"locked initializing"),
                gone: false,
            })
        })
        .collect()
}

/// `path` with its links resolved, or as it is when it can't be.
pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A failed `git worktree add`: [`Unmade::Taken`] when what is in its way
/// came about since the worktrees were read.
fn unmade(e: eyre::Report) -> Unmade {
    let said = e.to_string();
    match [
        "already exists",
        "is already checked out",
        "is already used by worktree",
    ]
    .iter()
    .any(|s| said.contains(s))
    {
        true => Unmade::Taken(said),
        false => Unmade::Failed(e),
    }
}

/// What `path`, `branch`'s worktree folder, is now.
#[derive(Debug, PartialEq)]
enum Standing {
    Free,
    /// Its entry, or `branch`'s elsewhere, is of a folder gone and not
    /// locked: made again over it.
    Stale,
    Own,
    Taken(String),
}

/// Why the worktree at `path`, which git hasn't finished making, isn't used.
fn half_made(path: &Path) -> String {
    let shown = path.display();
    format!(
        "{shown} is only half made: git is still making it, or was cut off. If nothing is making it, remove it (git worktree remove --force --force {shown})"
    )
}

fn standing(list: &[Listed], path: &Path, there: bool, branch: &str) -> Standing {
    let at = list.iter().find(|w| w.path == path);
    let elsewhere = list
        .iter()
        .find(|w| w.path != path && w.branch.as_deref() == Some(branch));
    let shown = path.display();
    match (there, at, elsewhere) {
        // Never worked in, nor removed here: another git may be at it still.
        (true, Some(w), _) if w.half_made => Standing::Taken(half_made(path)),
        (true, Some(w), _) if w.branch.as_deref() == Some(branch) => Standing::Own,
        (true, Some(Listed { branch: Some(other), .. }), _) => Standing::Taken(format!(
            "{shown} is there already on {other}, not {branch}: move it away, or check out {branch} in it"
        )),
        (true, Some(_), _) => Standing::Taken(format!(
            "{shown} is there already with no branch checked out, not {branch}: move it away, or check out {branch} in it"
        )),
        (true, None, _) => Standing::Taken(format!(
            "{shown} is there already and isn't a worktree of its repository: move it away"
        )),
        (false, Some(w), _) if w.locked => Standing::Taken(format!(
            "{shown} is gone, but git keeps it as a locked worktree: unlock it (git worktree unlock) or remove it"
        )),
        (false, _, Some(w)) if w.gone && w.locked => Standing::Taken(format!(
            "{branch} is checked out in {}, which is gone, but git keeps it as a locked worktree: unlock it (git worktree unlock) or remove it",
            w.path.display()
        )),
        (false, _, Some(w)) if w.gone => Standing::Stale,
        (false, _, Some(w)) => Standing::Taken(format!(
            "{branch} is checked out already in {}: Desk works on it only in {shown}",
            w.path.display()
        )),
        (false, Some(_), None) => Standing::Stale,
        (false, None, None) => Standing::Free,
    }
}

/// Creates `<repo>/.worktrees/<slug>` on a new `branch` from `start` (a
/// commit), as a handoff to a new worktree does: from the source's HEAD,
/// whatever the main checkout's is. Refused when `branch` exists.
pub async fn create_at(cwd: &Path, branch: &str, start: &str) -> Result<PathBuf> {
    create_from(cwd, branch, start).await
}

/// Where a folder's repository stands: its branch, its HEAD, and what is
/// uncommitted (`git status --porcelain`). Nothing when it isn't one; an
/// error when git didn't answer in time.
pub async fn state_of(cwd: &Path) -> Result<(Option<String>, Option<String>, Vec<String>)> {
    let branch = asked(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
    let head = asked(cwd, &["rev-parse", "--short=12", "HEAD"]).await?;
    let dirty = match head {
        Some(_) => match git_within(cwd, &["status", "--porcelain"], &[], FILES_WITHIN).await {
            Ok(said) => said.lines().map(str::to_string).collect(),
            Err(e) if e.is::<Overran>() => return Err(e),
            Err(_) => Vec::new(),
        },
        None => Vec::new(),
    };
    Ok((branch.filter(|b| b != "HEAD"), head, dirty))
}

/// `branch`'s worktree folder in `cwd`'s repository: its root, and
/// `<root>/.worktrees/<slug>`.
pub(crate) async fn located(cwd: &Path, branch: &str) -> Result<(PathBuf, PathBuf)> {
    let name = slug(branch);
    if name.is_empty() {
        eyre::bail!("branch name {branch:?} has no usable characters");
    }
    git(cwd, &["check-ref-format", "--branch", branch]).await?;
    let root = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"]).await?);
    let path = root.join(".worktrees").join(&name);
    Ok((root, path))
}

/// Adds the worktree `path` on `branch`: the existing branch, or a new one
/// from `start` (HEAD when none); `force` over git's entry for it, its
/// folder gone. A new one asked of an existing branch is refused.
async fn add(
    root: &Path,
    path: &Path,
    branch: &str,
    start: Option<&str>,
    force: bool,
) -> Result<()> {
    let exists = commit_of(root, &format!("refs/heads/{branch}"))
        .await?
        .is_some();
    if exists && start.is_some() {
        eyre::bail!("a branch called {branch} already exists");
    }
    let begins = match exists {
        true => None,
        false => commit_of(root, start.unwrap_or("HEAD")).await?,
    };
    let path_arg = path.to_string_lossy();
    let args: Vec<&str> = ["worktree", "add"]
        .into_iter()
        .chain(force.then_some("--force"))
        .chain((!exists).then_some(["-b", branch]).into_iter().flatten())
        .chain([path_arg.as_ref()])
        .chain(exists.then_some(branch))
        .chain(start)
        .collect();
    let new = begins.as_deref().map(|commit| (branch, commit));
    add_by(root, path, &args, new, FILES_WITHIN).await
}

/// The commit `named` is at in the repository at `root`; none when it has
/// nothing of that name.
async fn commit_of(root: &Path, named: &str) -> Result<Option<String>> {
    let commit = format!("{named}^{{commit}}");
    asked(root, &["rev-parse", "--verify", "--quiet", &commit]).await
}

/// The folder made for a worktree, until git has made it one: removed when
/// dropped, though only while it is empty, so one cut off before git took the
/// folder for its own leaves none.
struct Bare<'a>(Option<&'a Path>);

impl Drop for Bare<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.0 {
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// Adds the worktree `path` by `args` (a `git worktree add`), which makes
/// the branch and commit `new`, when it makes one, for at most `within`:
/// stopped then, nothing it made is left. Its folder is made here first, and
/// only when there is none, so what is removed is never another's.
async fn add_by(
    root: &Path,
    path: &Path,
    args: &[&str],
    new: Option<(&str, &str)>,
    within: Duration,
) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    }
    match std::fs::create_dir(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            eyre::bail!("{} already exists", path.display())
        }
        made => made.with_context(|| format!("making {}", path.display()))?,
    }
    let mut bare = Bare(Some(path));
    let added = git_within(root, args, &[], within).await;
    match &added {
        Ok(_) => bare.0 = None,
        Err(e) if e.is::<Overran>() => unmake(root, path, new).await,
        // Git removed what it made of it: at most its empty folder is left.
        Err(_) => {}
    }
    added.map(drop)
}

/// Removes what a `git worktree add` of `path`, stopped part way, left: its
/// folder, git's entry for it, and the branch and commit `new` it made,
/// unless that branch has moved on or is checked out.
async fn unmake(root: &Path, path: &Path, new: Option<(&str, &str)>) {
    let folder = path.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(folder) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    })
    .await;
    if !matches!(removed, Ok(Ok(()))) {
        tracing::warn!(path = %path.display(), ?removed, "a half-made worktree's folder stays");
        return;
    }
    // Forced twice: git keeps one it hasn't finished locked. Refused, when
    // git removed its entry itself as it stopped.
    let at = path.to_string_lossy();
    if let Err(e) = git(root, &["worktree", "remove", "--force", "--force", &at]).await {
        tracing::debug!(path = %path.display(), error = %e, "git has no entry of a half-made worktree to remove");
    }
    let Some((branch, commit)) = new else {
        return;
    };
    let now = commit_of(root, &format!("refs/heads/{branch}")).await;
    if matches!(&now, Ok(Some(now)) if now == commit) {
        if let Err(e) = git(root, &["branch", "-D", branch]).await {
            tracing::warn!(%branch, error = %e, "the branch of a half-made worktree stays");
        }
    }
}

async fn create_from(cwd: &Path, branch: &str, start: &str) -> Result<PathBuf> {
    let (root, path) = located(cwd, branch).await?;
    let _making = making(&path).await;
    if path.exists() {
        eyre::bail!("{} already exists", path.display());
    }
    add(&root, &path, branch, Some(start), false).await?;
    Ok(path)
}

/// Creates `<repo>/.worktrees/<slug>` for `name`, detached at `commit`, in
/// the main checkout of `cwd`'s repository, never inside a linked
/// worktree: what a review reads its pull request's head in. A `commit`
/// the repository hasn't got is fetched from `origin`'s `from` into
/// `refs/remotes/origin/`, so it is seen as pushed; never waiting on a
/// password or a host key, and for at most [`FETCH_WITHIN`]. One already
/// there, detached at `commit`, is found again; anything else there is
/// refused. `true` beside its path: this call made it.
pub async fn detached(cwd: &Path, name: &str, commit: &str, from: &str) -> Result<(PathBuf, bool)> {
    let slugged = slug(name);
    if slugged.is_empty() {
        eyre::bail!("worktree name {name:?} has no usable characters");
    }
    let root = main_checkout(cwd).await?;
    let path = root.join(".worktrees").join(&slugged);
    let _making = making(&path).await;
    if path.exists() {
        let half = |w: &Listed| w.half_made && canonical(&w.path) == canonical(&path);
        if worktrees(&root).await?.iter().any(half) {
            eyre::bail!(half_made(&path));
        }
        let at = git(&path, &["rev-parse", "--show-toplevel", "HEAD"]).await?;
        let here = std::fs::canonicalize(&path).context("reading the worktree")?;
        let on = git(&path, &["branch", "--show-current"]).await?;
        return match at.lines().collect::<Vec<_>>()[..] {
            [top, head] if Path::new(top) == here && head == commit && on.is_empty() => {
                Ok((path, false))
            }
            _ => eyre::bail!(
                "{} already exists, not detached at {commit}",
                path.display()
            ),
        };
    }
    let head = format!("{commit}^{{commit}}");
    if asked(&root, &["cat-file", "-e", &head]).await?.is_none() {
        let into = format!(
            "+{from}:refs/remotes/origin/{}",
            from.trim_start_matches("refs/")
        );
        let own_ssh = asked(&root, &["config", "core.sshCommand"])
            .await?
            .is_some()
            || std::env::var_os("GIT_SSH_COMMAND").is_some();
        let unasked: &[(&str, &str)] = match own_ssh {
            true => &[("GIT_TERMINAL_PROMPT", "0")],
            false => &[
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_SSH_COMMAND", "ssh -o BatchMode=yes"),
            ],
        };
        let args = [
            "-c",
            "credential.interactive=never",
            "fetch",
            "-q",
            "origin",
            &into,
        ];
        git_within(&root, &args, unasked, FETCH_WITHIN)
            .await
            .map_err(|e| match e.is::<Overran>() {
                true => eyre::eyre!("fetching it took over {}s", FETCH_WITHIN.as_secs()),
                false => e,
            })
            .with_context(|| format!("{commit} isn't here and couldn't be fetched"))?;
    }
    let at = path.to_string_lossy();
    let args: [&str; 5] = ["worktree", "add", "--detach", &at, commit];
    add_by(&root, &path, &args, None, FILES_WITHIN).await?;
    Ok((path, true))
}

/// How long [`detached`] waits on fetching a head it hasn't got.
pub const FETCH_WITHIN: Duration = Duration::from_secs(60);

/// Removes the worktree [`detached`] made at `path` for `commit`: refused,
/// and kept, while it holds changes of its own or is no longer at it.
pub async fn remove(path: &Path, commit: &str) -> Result<()> {
    let head = git(path, &["rev-parse", "HEAD"]).await?;
    if head != commit {
        eyre::bail!("{} moved on from {commit} to {head}", path.display());
    }
    let root = main_checkout(path).await?;
    let at = path.to_string_lossy();
    let args: [&str; 3] = ["worktree", "remove", &at];
    git_within(&root, &args, &[], FILES_WITHIN).await.map(drop)
}

/// The main checkout of `cwd`'s repository, from a linked worktree too.
async fn main_checkout(cwd: &Path) -> Result<PathBuf> {
    let common =
        std::fs::canonicalize(cwd.join(git(cwd, &["rev-parse", "--git-common-dir"]).await?))
            .context("finding the repository")?;
    match (common.file_name(), common.parent()) {
        (Some(n), Some(parent)) if n == ".git" => Ok(parent.to_path_buf()),
        _ => Ok(PathBuf::from(
            git(cwd, &["rev-parse", "--show-toplevel"]).await?,
        )),
    }
}

/// The most names [`create_fresh`] tries.
pub const FRESH_TRIES: usize = 50;

/// Creates a separate copy of `cwd`'s repository on a new branch named from
/// `base`: the first of `base`, `base-2`, `base-3`, … that is neither a
/// branch nor a copy yet, from HEAD. Returns its path and branch. A folder
/// outside any repository says so plainly.
pub async fn create_fresh(cwd: &Path, base: &str) -> Result<(PathBuf, String)> {
    if !in_repo(cwd).await? {
        eyre::bail!(
            "{} isn't in a git repository, so Desk can't make a separate copy of it",
            cwd.display()
        );
    }
    let base = base.trim().trim_end_matches('/');
    if slug(base).is_empty() {
        eyre::bail!("branch name {base:?} has no usable characters");
    }
    let root = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"]).await?);
    for n in 1..=FRESH_TRIES {
        let branch = match n {
            1 => base.to_string(),
            n => format!("{base}-{n}"),
        };
        let taken = root.join(".worktrees").join(slug(&branch)).exists()
            || commit_of(&root, &format!("refs/heads/{branch}"))
                .await?
                .is_some();
        if taken {
            continue;
        }
        let path = create_from(cwd, &branch, "HEAD").await?;
        return Ok((path, branch));
    }
    eyre::bail!("every name from {base} to {base}-{FRESH_TRIES} is taken")
}

/// Whether `cwd` is in a git repository: only one can have a worktree. An
/// error when git didn't say in time.
pub async fn in_repo(cwd: &Path) -> Result<bool> {
    let root = asked(cwd, &["rev-parse", "--show-toplevel"]).await?;
    Ok(root.is_some())
}

/// The project a session's folder belongs to: the repo for one of Desk's
/// own worktrees (`<repo>/.worktrees/<slug>`, as [`create`] makes them),
/// else the folder itself.
pub fn project_of(cwd: &str) -> &str {
    match cwd.rfind("/.worktrees/") {
        Some(at)
            if at > 0
                && !cwd[at + "/.worktrees/".len()..]
                    .trim_matches('/')
                    .contains('/') =>
        {
            &cwd[..at]
        }
        _ => cwd,
    }
}

/// The project a folder belongs to, by git: the root of its repository,
/// a linked worktree's main repository (through its `.git` file's `gitdir`
/// and that folder's `commondir`); else [`project_of`]. Reads a few small
/// files, never runs git.
pub fn git_project(cwd: &str) -> String {
    let mut at = Some(std::path::Path::new(cwd));
    while let Some(dir) = at {
        let dot = dir.join(".git");
        if dot.is_dir() {
            return dir.to_string_lossy().into_owned();
        }
        if dot.is_file() {
            return main_repo(dir, &dot).unwrap_or_else(|| dir.to_string_lossy().into_owned());
        }
        at = dir.parent();
    }
    project_of(cwd).to_string()
}

/// A linked worktree's main repository, from its `.git` file.
fn main_repo(dir: &std::path::Path, dot: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(dot).ok()?;
    let gitdir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let gitdir = dir.join(gitdir);
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = std::fs::canonicalize(gitdir.join(common.trim())).ok()?;
    let root = match common.file_name().is_some_and(|n| n == ".git") {
        true => common.parent()?.to_path_buf(),
        false => common,
    };
    Some(root.to_string_lossy().into_owned())
}

/// A repository at `dir` with one commit on `main`, for tests.
#[cfg(test)]
pub(crate) async fn test_repo(dir: &Path) {
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec![
            "-c",
            "user.email=d@e",
            "-c",
            "user.name=d",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    ] {
        git(dir, &args).await.unwrap();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_linked_worktree_is_its_main_repositorys_project() {
        let dir = tempfile::tempdir().unwrap();
        let main = std::fs::canonicalize(dir.path()).unwrap().join("atlas");
        std::fs::create_dir_all(main.join(".git/worktrees/fix-1")).unwrap();
        std::fs::create_dir_all(main.join("src/deep")).unwrap();
        std::fs::write(main.join(".git/worktrees/fix-1/commondir"), "../..\n").unwrap();
        let tree = dir.path().join("elsewhere/fix-1");
        std::fs::create_dir_all(tree.join("crates")).unwrap();
        std::fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/fix-1").display()),
        )
        .unwrap();
        let main_s = main.to_string_lossy().into_owned();
        assert_eq!(
            git_project(&main.join("src/deep").to_string_lossy()),
            main_s
        );
        assert_eq!(git_project(&tree.join("crates").to_string_lossy()), main_s);
        assert_eq!(
            git_project("/nowhere/at/all"),
            "/nowhere/at/all",
            "not in a repository"
        );
    }

    #[test]
    fn slugs_are_path_safe() {
        assert_eq!(slug("desk/Auth Fix"), "desk-auth-fix");
        assert_eq!(slug("--x--"), "x");
    }

    #[tokio::test]
    async fn creates_a_worktree_on_a_new_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        let wt = create(repo, "desk/auth-fix", OnTaken::Refuse)
            .await
            .unwrap();
        assert!(wt.ends_with(".worktrees/desk-auth-fix"));
        assert_eq!(
            git(&wt, &["branch", "--show-current"]).await.unwrap(),
            "desk/auth-fix"
        );
        assert!(create(repo, "bad..name", OnTaken::Refuse).await.is_err());
    }

    /// A review's worktree is detached at the commit it reads, in the
    /// main checkout even from a linked worktree, found again there at that
    /// commit, and refused at another.
    #[tokio::test]
    async fn a_detached_worktree_is_made_at_its_commit_in_the_main_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]).await.unwrap();
        for m in ["one", "two"] {
            git(
                &repo,
                &[
                    "-c",
                    "user.email=d@e",
                    "-c",
                    "user.name=d",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    m,
                ],
            )
            .await
            .unwrap();
        }
        let first = git(&repo, &["rev-parse", "HEAD~1"]).await.unwrap();
        let second = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        let ticket = create(&repo, "des-2", OnTaken::Refuse).await.unwrap();

        let (made, fresh) = detached(&ticket, "review 7 abc", &first, PULL)
            .await
            .unwrap();
        assert!(fresh, "made by this call");
        assert_eq!(made, repo.join(".worktrees/review-7-abc"));
        assert_eq!(git(&made, &["rev-parse", "HEAD"]).await.unwrap(), first);
        assert_eq!(
            git(&made, &["branch", "--show-current"]).await.unwrap(),
            "",
            "detached"
        );
        assert_eq!(
            detached(&repo, "review 7 abc", &first, PULL).await.unwrap(),
            (made.clone(), false),
            "found again, not made"
        );
        assert!(detached(&repo, "review 7 abc", &second, PULL)
            .await
            .is_err());
        assert!(
            detached(&repo, "des 2", &second, PULL).await.is_err(),
            "a ticket's own worktree, on its branch at that commit"
        );
        std::fs::create_dir_all(repo.join(".worktrees/plain")).unwrap();
        assert!(
            detached(&repo, "plain", &second, PULL).await.is_err(),
            "a folder that isn't its worktree"
        );
        assert!(detached(&repo, "review 8", &"0".repeat(40), PULL)
            .await
            .is_err());

        std::fs::write(made.join("notes.md"), "x").unwrap();
        assert!(remove(&made, &first).await.is_err(), "it holds changes");
        std::fs::remove_file(made.join("notes.md")).unwrap();
        git(&made, &["checkout", "-q", "--detach", &second])
            .await
            .unwrap();
        assert!(
            remove(&made, &first).await.is_err(),
            "no longer at the head it was made for"
        );
        assert!(made.exists());
        remove(&made, &second).await.unwrap();
        assert!(!made.exists());
    }

    const PULL: &str = "refs/pull/7/head";

    /// A head pushed from elsewhere is fetched from `origin` before its
    /// worktree is made, and kept under `refs/remotes/origin/`.
    #[tokio::test]
    async fn a_head_the_repository_hasnt_got_is_fetched_from_origin() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (origin, repo, other) = (
            base.join("origin.git"),
            base.join("web"),
            base.join("other"),
        );
        git(&base, &["init", "-q", "--bare", &origin.to_string_lossy()])
            .await
            .unwrap();
        let commit = |at: PathBuf, m: &'static str| async move {
            git(
                &at,
                &[
                    "-c",
                    "user.email=d@e",
                    "-c",
                    "user.name=d",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    m,
                ],
            )
            .await
            .unwrap();
        };
        for at in [&repo, &other] {
            git(
                &base,
                &[
                    "clone",
                    "-q",
                    &origin.to_string_lossy(),
                    &at.to_string_lossy(),
                ],
            )
            .await
            .unwrap();
        }
        commit(repo.clone(), "one").await;
        git(&repo, &["push", "-q", "origin", "HEAD:main"])
            .await
            .unwrap();
        git(&other, &["pull", "-q", "origin", "main"])
            .await
            .unwrap();
        commit(other.clone(), "from elsewhere").await;
        git(&other, &["push", "-q", "origin", &format!("HEAD:{PULL}")])
            .await
            .unwrap();
        let head = git(&other, &["rev-parse", "HEAD"]).await.unwrap();

        let (made, _) = detached(&repo, "review 7", &head, PULL).await.unwrap();
        assert_eq!(git(&made, &["rev-parse", "HEAD"]).await.unwrap(), head);
        assert_eq!(
            git(&repo, &["rev-parse", "refs/remotes/origin/pull/7/head"])
                .await
                .unwrap(),
            head,
            "seen as pushed"
        );
        assert!(
            detached(&repo, "review 8", &"1".repeat(40), "refs/pull/8/head")
                .await
                .is_err(),
            "a head origin hasn't got either"
        );
    }

    fn taken(e: Unmade) -> String {
        match e {
            Unmade::Taken(why) => why,
            Unmade::Failed(e) => panic!("failed, not taken: {e:#}"),
        }
    }

    /// Has what git checks out at `repo` from now on hang, its one file's
    /// filter writing to the file returned for as long as it runs, and
    /// taking no notice of being asked to stop.
    pub(crate) async fn checkouts_hang(repo: &Path, beats: &Path) {
        std::fs::write(repo.join(".gitattributes"), "*.dat filter=hangs\n").unwrap();
        std::fs::write(repo.join("big.dat"), "much\n").unwrap();
        git(repo, &["add", "."]).await.unwrap();
        let commit = [
            "-c",
            "user.email=d@e",
            "-c",
            "user.name=d",
            "commit",
            "-qm",
            "big",
        ];
        git(repo, &commit).await.unwrap();
        let hangs = format!(
            "trap '' TERM; while :; do echo . >> '{}'; sleep 0.1; done",
            beats.display()
        );
        git(repo, &["config", "filter.hangs.smudge", &hangs])
            .await
            .unwrap();
    }

    /// Nothing has written to `beats` for a while, though something did.
    pub(crate) async fn stopped(beats: &Path) {
        let size = || std::fs::metadata(beats).unwrap().len();
        let was = size();
        assert!(was > 0);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(size(), was, "what git started still runs");
    }

    /// Git hanging as it makes a worktree is stopped in its time, with what
    /// it started, and leaves no folder, no entry and no branch; another
    /// start on the branch waits meanwhile, and never takes the half-made
    /// one. Made again, it is whole.
    #[tokio::test]
    async fn a_worktree_git_hangs_on_is_stopped_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (repo, beats) = (base.join("web"), base.join("beats"));
        std::fs::create_dir(&repo).unwrap();
        test_repo(&repo).await;
        checkouts_hang(&repo, &beats).await;

        let (on, started) = (repo.clone(), std::time::Instant::now());
        let first = tokio::spawn(async move { create(&on, "man-1", OnTaken::Refuse).await });
        while !beats.exists() {
            assert!(!first.is_finished() && started.elapsed() < FILES_WITHIN);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let on = repo.clone();
        let next = tokio::spawn(async move { create(&on, "man-1", OnTaken::Refuse).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!next.is_finished(), "it waits for the one being made");
        // The next is made whole, once the first is given up on.
        git(&repo, &["config", "filter.hangs.smudge", "cat"])
            .await
            .unwrap();
        let why = first.await.unwrap().unwrap_err().to_string();
        assert!(why.contains("took over 15s"), "{why}");
        let made = next.await.unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(made.join("big.dat")).unwrap(),
            "much\n"
        );
        stopped(&beats).await;

        // With none after it, nothing of one given up on is left.
        let hangs = format!(
            "while :; do echo . >> '{}'; sleep 0.1; done",
            beats.display()
        );
        git(&repo, &["config", "filter.hangs.smudge", &hangs])
            .await
            .unwrap();
        create(&repo, "man-2", OnTaken::Refuse).await.unwrap_err();
        stopped(&beats).await;
        assert!(!repo.join(".worktrees/man-2").exists());
        let listed = git(&repo, &["worktree", "list", "--porcelain"])
            .await
            .unwrap();
        assert!(!listed.contains("man-2"), "{listed}");
        assert_eq!(commit_of(&repo, "refs/heads/man-2").await.unwrap(), None);
    }

    /// Git making a worktree no one waits for any more stops, and removes
    /// what it made.
    #[tokio::test]
    async fn a_worktree_whose_asker_leaves_part_way_isnt_left_half_made() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (repo, beats) = (base.join("web"), base.join("beats"));
        std::fs::create_dir(&repo).unwrap();
        test_repo(&repo).await;
        checkouts_hang(&repo, &beats).await;
        let hangs = format!(
            "while :; do echo . >> '{}'; sleep 0.1; done",
            beats.display()
        );
        git(&repo, &["config", "filter.hangs.smudge", &hangs])
            .await
            .unwrap();
        let on = repo.clone();
        let asked = tokio::spawn(async move { create(&on, "man-1", OnTaken::Refuse).await });
        let waited = std::time::Instant::now();
        while !beats.exists() {
            assert!(!asked.is_finished() && waited.elapsed() < FILES_WITHIN);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        asked.abort();
        assert!(asked.await.unwrap_err().is_cancelled());
        let (made, waited) = (repo.join(".worktrees/man-1"), std::time::Instant::now());
        while made.exists() {
            assert!(waited.elapsed() < FILES_WITHIN, "it stays");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stopped(&beats).await;
    }

    /// One cut off as git starts, before git has made anything of its folder,
    /// leaves no folder either: it would be taken for someone else's.
    #[tokio::test]
    async fn a_worktree_cut_off_as_git_starts_leaves_no_folder() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        test_repo(&repo).await;
        let path = repo.join(".worktrees/man-1");
        let at = path.to_string_lossy();
        let args: [&str; 5] = ["worktree", "add", "-b", "man-1", &at];
        let adding = add_by(&repo, &path, &args, None, FILES_WITHIN);
        // Begun, and dropped at once.
        tokio::time::timeout(Duration::ZERO, adding)
            .await
            .unwrap_err();
        assert!(repo.join(".worktrees").exists(), "it had begun");
        let waited = std::time::Instant::now();
        while path.exists() {
            assert!(waited.elapsed() < FILES_WITHIN, "it stays");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// One git was cut off making, as git's own lock on it says, is never
    /// worked in as if it were whole, nor removed: a git may be at it still.
    #[tokio::test]
    async fn a_half_made_worktree_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        test_repo(&repo).await;
        let head = commit_of(&repo, "HEAD").await.unwrap().unwrap();
        let made = create(&repo, "man-1", OnTaken::Refuse).await.unwrap();
        let (review, _) = detached(&repo, "review 7", &head, PULL).await.unwrap();
        for half in [&made, &review] {
            let at = half.to_string_lossy();
            let lock: [&str; 5] = ["worktree", "lock", "--reason", "initializing", &at];
            git(&repo, &lock).await.unwrap();
        }
        for on_taken in [OnTaken::Refuse, OnTaken::Beside] {
            let why = taken(create(&repo, "man-1", on_taken).await.unwrap_err());
            assert!(why.contains("only half made"), "{why}");
        }
        let why = detached(&repo, "review 7", &head, PULL).await.unwrap_err();
        assert!(why.to_string().contains("only half made"), "{why}");
        assert!(made.exists() && review.exists());
    }

    /// What git leaves when it is killed before it clears up, its entry
    /// locked, goes too; a branch that moved on since stays.
    #[tokio::test]
    async fn a_half_made_worktree_goes_though_git_keeps_it_locked() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        test_repo(&repo).await;
        let begun = commit_of(&repo, "HEAD").await.unwrap().unwrap();
        for moved in [false, true] {
            let made = create(&repo, "man-1", OnTaken::Refuse).await.unwrap();
            git(&repo, &["worktree", "lock", &made.to_string_lossy()])
                .await
                .unwrap();
            if moved {
                let commit = [
                    "-c",
                    "user.email=d@e",
                    "-c",
                    "user.name=d",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "work",
                ];
                git(&made, &commit).await.unwrap();
            }
            std::fs::remove_file(made.join(".git")).unwrap();
            unmake(&repo, &made, Some(("man-1", begun.as_str()))).await;
            assert!(!made.exists());
            let listed = git(&repo, &["worktree", "list", "--porcelain"])
                .await
                .unwrap();
            assert!(!listed.contains("man-1"), "{listed}");
            let branch = commit_of(&repo, "refs/heads/man-1").await.unwrap();
            assert_eq!(branch.is_some(), moved);
        }
    }

    /// A branch's own worktree is started in again as it was left: its
    /// uncommitted work is kept.
    #[tokio::test]
    async fn a_branchs_own_worktree_is_reused_with_its_work() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        let first = create(repo, "man-515", OnTaken::Refuse).await.unwrap();
        std::fs::write(first.join("half-done.rs"), "fn wip() {}").unwrap();
        let again = create(repo, "man-515", OnTaken::Refuse).await.unwrap();
        assert_eq!(again, first);
        assert_eq!(
            std::fs::read_to_string(again.join("half-done.rs")).unwrap(),
            "fn wip() {}"
        );
        assert_eq!(
            git(&again, &["branch", "--show-current"]).await.unwrap(),
            "man-515"
        );
    }

    /// What isn't the branch's own worktree is never started in: a plain
    /// folder at its place, a worktree there on another branch or on none,
    /// and the branch checked out elsewhere.
    #[tokio::test]
    async fn a_folder_that_isnt_the_branchs_worktree_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        let root = PathBuf::from(git(repo, &["rev-parse", "--show-toplevel"]).await.unwrap());
        std::fs::create_dir_all(root.join(".worktrees/man-1")).unwrap();
        let plain = taken(create(repo, "man-1", OnTaken::Refuse).await.unwrap_err());
        assert!(plain.contains("isn't a worktree"), "{plain}");

        let other = root.join(".worktrees/man-2");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                "someone-else",
                &other.to_string_lossy(),
            ],
        )
        .await
        .unwrap();
        let on_other = taken(create(repo, "man-2", OnTaken::Refuse).await.unwrap_err());
        assert!(
            on_other.contains("on someone-else, not man-2"),
            "{on_other}"
        );

        let detached = root.join(".worktrees/man-3");
        git(
            &root,
            &["worktree", "add", "--detach", &detached.to_string_lossy()],
        )
        .await
        .unwrap();
        let none = taken(create(repo, "man-3", OnTaken::Refuse).await.unwrap_err());
        assert!(none.contains("no branch checked out"), "{none}");

        let elsewhere = root.join("elsewhere");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                "man-4",
                &elsewhere.to_string_lossy(),
            ],
        )
        .await
        .unwrap();
        let checked_out = taken(create(repo, "man-4", OnTaken::Refuse).await.unwrap_err());
        assert!(
            checked_out.contains("man-4 is checked out already in"),
            "{checked_out}"
        );
        assert!(!root.join(".worktrees/man-4").exists());
    }

    /// Beside what holds its folder (a plain folder, another branch's
    /// worktree with its work), a branch's worktree is made in the first
    /// free `<slug>-N`, and found there again, refusing or not; what held
    /// it is left as it was.
    #[tokio::test]
    async fn beside_a_taken_folder_the_first_free_one_is_made_and_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        let root = PathBuf::from(git(repo, &["rev-parse", "--show-toplevel"]).await.unwrap());
        for plain in ["man-1", "man-1-2"] {
            std::fs::create_dir_all(root.join(".worktrees").join(plain)).unwrap();
        }
        let made = create(repo, "man-1", OnTaken::Beside).await.unwrap();
        assert!(made.ends_with(".worktrees/man-1-3"), "{}", made.display());
        assert_eq!(
            git(&made, &["branch", "--show-current"]).await.unwrap(),
            "man-1"
        );

        let other = root.join(".worktrees/man-2");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                "someone-else",
                &other.to_string_lossy(),
            ],
        )
        .await
        .unwrap();
        std::fs::write(other.join("theirs.rs"), "fn theirs() {}").unwrap();
        let beside = create(repo, "man-2", OnTaken::Beside).await.unwrap();
        assert!(
            beside.ends_with(".worktrees/man-2-2"),
            "{}",
            beside.display()
        );
        std::fs::write(beside.join("half-done.rs"), "fn wip() {}").unwrap();
        let again = create(repo, "man-2", OnTaken::Beside).await.unwrap();
        assert_eq!(again, beside);
        assert_eq!(
            std::fs::read_to_string(again.join("half-done.rs")).unwrap(),
            "fn wip() {}"
        );
        assert_eq!(
            std::fs::read_to_string(other.join("theirs.rs")).unwrap(),
            "fn theirs() {}"
        );
        assert_eq!(
            git(&other, &["branch", "--show-current"]).await.unwrap(),
            "someone-else"
        );
        assert_eq!(
            create(repo, "man-2", OnTaken::Refuse).await.unwrap(),
            beside,
            "its own worktree is found again whatever its boss acts at"
        );
    }

    /// A branch checked out outside `.worktrees/`, or in a locked worktree
    /// whose folder is gone, is still taken beside: git keeps one checkout
    /// of a branch, and no other folder changes that.
    #[tokio::test]
    async fn beside_a_branch_checked_out_outside_desks_worktrees_is_still_taken() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        let elsewhere = repo.join("elsewhere");
        git(
            repo,
            &[
                "worktree",
                "add",
                "-b",
                "man-4",
                &elsewhere.to_string_lossy(),
            ],
        )
        .await
        .unwrap();
        let why = taken(create(repo, "man-4", OnTaken::Beside).await.unwrap_err());
        assert!(why.contains("man-4 is checked out already in"), "{why}");
        let root = PathBuf::from(git(repo, &["rev-parse", "--show-toplevel"]).await.unwrap());
        assert!(!root.join(".worktrees/man-4").exists());
        assert!(!root.join(".worktrees/man-4-2").exists());
    }

    /// A branch checked out under `.worktrees/` in a folder Desk didn't
    /// name is not taken as its own; with every folder beside its own taken,
    /// a start beside says so.
    #[tokio::test]
    async fn only_desks_own_names_are_found_and_beside_runs_out() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        let root = PathBuf::from(git(repo, &["rev-parse", "--show-toplevel"]).await.unwrap());
        let scratch = root.join(".worktrees/scratch");
        git(
            &root,
            &["worktree", "add", "-b", "man-5", &scratch.to_string_lossy()],
        )
        .await
        .unwrap();
        let why = taken(create(repo, "man-5", OnTaken::Refuse).await.unwrap_err());
        assert!(why.contains("man-5 is checked out already in"), "{why}");

        let all = std::iter::once("man-6".to_string())
            .chain((2..=FRESH_TRIES).map(|n| format!("man-6-{n}")));
        for plain in all {
            std::fs::create_dir_all(root.join(".worktrees").join(plain)).unwrap();
        }
        let why = taken(create(repo, "man-6", OnTaken::Beside).await.unwrap_err());
        assert!(
            why.contains("isn't a worktree")
                && why.contains(&format!("man-6-2 to man-6-{FRESH_TRIES} beside it")),
            "{why}"
        );
    }

    /// A worktree whose folder was deleted but that git still lists is made
    /// again on its branch.
    #[tokio::test]
    async fn a_deleted_worktree_still_registered_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        let first = create(repo, "man-9", OnTaken::Refuse).await.unwrap();
        std::fs::remove_dir_all(&first).unwrap();
        let again = create(repo, "man-9", OnTaken::Refuse).await.unwrap();
        assert_eq!(again, first);
        assert_eq!(
            git(&again, &["branch", "--show-current"]).await.unwrap(),
            "man-9"
        );
    }

    /// A worktree git keeps locked, its folder gone, is never made over.
    #[tokio::test]
    async fn a_locked_worktree_whose_folder_is_gone_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        let first = create(repo, "man-8", OnTaken::Refuse).await.unwrap();
        git(repo, &["worktree", "lock", &first.to_string_lossy()])
            .await
            .unwrap();
        std::fs::remove_dir_all(&first).unwrap();
        let locked = taken(create(repo, "man-8", OnTaken::Refuse).await.unwrap_err());
        assert!(locked.contains("locked worktree"), "{locked}");
        assert!(!first.exists());
    }

    /// A branch checked out in a worktree elsewhere whose folder is gone,
    /// not locked, is made again in its own place; locked, it is taken.
    #[tokio::test]
    async fn a_branch_in_a_gone_worktree_elsewhere_is_made_again_here() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        for (branch, locked) in [("man-6", false), ("man-7", true)] {
            let elsewhere = repo.join(format!("elsewhere-{branch}"));
            let at = elsewhere.to_string_lossy().into_owned();
            git(repo, &["worktree", "add", "-b", branch, &at])
                .await
                .unwrap();
            if locked {
                git(repo, &["worktree", "lock", &at]).await.unwrap();
            }
            std::fs::remove_dir_all(&elsewhere).unwrap();
            match locked {
                false => {
                    let made = create(repo, branch, OnTaken::Refuse).await.unwrap();
                    assert!(made.ends_with(format!(".worktrees/{branch}")));
                    assert_eq!(
                        git(&made, &["branch", "--show-current"]).await.unwrap(),
                        branch
                    );
                }
                true => {
                    let why = taken(create(repo, branch, OnTaken::Refuse).await.unwrap_err());
                    assert!(
                        why.contains("which is gone") && why.contains("locked"),
                        "{why}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_worktree_list_says_each_folder_its_branch_and_its_lock() {
        let fields = [
            "worktree /dev/atlas",
            "HEAD 1111",
            "branch refs/heads/main",
            "",
            "worktree /dev/atlas/.worktrees/man-5",
            "HEAD 2222",
            "detached",
            "",
            "worktree /gone/man-6",
            "HEAD 3333",
            "branch refs/heads/man-6",
            "prunable gitdir file points to non-existent location",
            "",
            "worktree /dev/atlas/.worktrees/man-7",
            "HEAD 4444",
            "branch refs/heads/man-7",
            "locked on a stick",
            "",
        ];
        let by_line = listed(fields.join("\n").trim_end(), '\n');
        let by_nul = listed(&fields.join("\0"), '\0');
        assert_eq!(by_line, by_nul);
        let list = by_nul;
        assert_eq!(
            list,
            vec![
                Listed {
                    path: "/dev/atlas".into(),
                    branch: Some("main".into()),
                    locked: false,
                    half_made: false,
                    gone: false,
                },
                Listed {
                    path: "/dev/atlas/.worktrees/man-5".into(),
                    branch: None,
                    locked: false,
                    half_made: false,
                    gone: false,
                },
                Listed {
                    path: "/gone/man-6".into(),
                    branch: Some("man-6".into()),
                    locked: false,
                    half_made: false,
                    gone: false,
                },
                Listed {
                    path: "/dev/atlas/.worktrees/man-7".into(),
                    branch: Some("man-7".into()),
                    locked: true,
                    half_made: false,
                    gone: false,
                },
            ]
        );
        let at = Path::new("/dev/atlas/.worktrees/man-6");
        assert!(matches!(
            standing(&list, at, false, "man-6"),
            Standing::Taken(why) if why.contains("checked out already in /gone/man-6")
        ));
        assert_eq!(standing(&list, at, false, "man-9"), Standing::Free);
        let own = Path::new("/dev/atlas/.worktrees/man-5");
        assert!(matches!(
            standing(&list, own, true, "man-5"),
            Standing::Taken(why) if why.contains("no branch checked out")
        ));
        assert_eq!(standing(&list, own, false, "man-5"), Standing::Stale);
        let locked = Path::new("/dev/atlas/.worktrees/man-7");
        assert!(matches!(
            standing(&list, locked, false, "man-7"),
            Standing::Taken(why) if why.contains("locked")
        ));
        assert_eq!(standing(&list, locked, true, "man-7"), Standing::Own);
    }

    /// What git finds in a worktree's way after the list was read is
    /// taken; anything else failed.
    #[test]
    fn a_worktree_git_finds_in_the_way_is_taken() {
        for said in [
            "git worktree add: fatal: '/r/.worktrees/x' already exists",
            "git worktree add: fatal: 'x' is already checked out at '/r/y'",
            "git worktree add: fatal: 'x' is already used by worktree at '/r/y'",
        ] {
            assert!(matches!(unmade(eyre::eyre!("{said}")), Unmade::Taken(w) if w == said));
        }
        assert!(matches!(
            unmade(eyre::eyre!("git worktree add: fatal: not a git repository")),
            Unmade::Failed(_)
        ));
    }

    #[test]
    fn a_desk_worktree_is_its_repos_project() {
        assert_eq!(
            super::project_of("/dev/acme-web/.worktrees/login-race"),
            "/dev/acme-web"
        );
        assert_eq!(
            super::project_of("/dev/acme-web/.worktrees/login-race/"),
            "/dev/acme-web"
        );
        assert_eq!(
            super::project_of("/dev/acme-web/.worktrees/x/crates"),
            "/dev/acme-web/.worktrees/x/crates"
        );
        assert_eq!(super::project_of("/dev/atlas"), "/dev/atlas");
    }

    /// A separate copy is a new branch every time: a name taken by a branch
    /// or a copy goes on to the next, and a folder outside any repository
    /// says so.
    #[tokio::test]
    async fn a_fresh_copy_takes_the_first_name_no_branch_or_copy_has() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        test_repo(repo).await;
        // Someone's own branch of that name, with no copy.
        git(repo, &["branch", "desk/fix-login"]).await.unwrap();
        let (first, branch) = create_fresh(repo, "desk/fix-login").await.unwrap();
        assert_eq!(branch, "desk/fix-login-2");
        assert!(first.ends_with(".worktrees/desk-fix-login-2"));
        let (_, again) = create_fresh(repo, "desk/fix-login").await.unwrap();
        assert_eq!(again, "desk/fix-login-3");
        let elsewhere = tempfile::tempdir().unwrap();
        let refused = create_fresh(elsewhere.path(), "desk/x").await.unwrap_err();
        assert!(
            refused.to_string().contains("isn't in a git repository"),
            "{refused}"
        );
    }
}
