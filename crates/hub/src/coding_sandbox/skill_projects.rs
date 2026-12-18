//! The skill projects a coding round writes in its bench, kept where the
//! `wasm_skill.*` tools build them: the agent's own workspace, on the data
//! volume every replica shares. A bench is working space its worker reclaims
//! once idle, so what a round wrote there is kept after every round and put
//! back into the next fresh bench.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use eyre::{bail, eyre, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use workforce_wasm_runtime::manifest::is_skill_name;
use workforce_wasm_runtime::store::{
    is_project_source, project_source_files, SOURCE_SNAPSHOT_MAX_BYTES,
};
use workforce_wasm_runtime::SkillManifest;

use super::{CodingSandbox, SandboxCommand};

/// Where skill projects live, in the agent's workspace and in a bench alike.
pub(crate) const SKILL_PROJECTS: &str = "wasm-skills";

/// Marks a project in the agent's workspace as one a coding round wrote:
/// what it kept and for which thread ([`Mark`]). Hidden, so no source scan
/// ever takes it.
const KEPT_MARK: &str = ".kept-from-coding-session";

const MANIFEST: &str = "Skill.toml";

/// How deep under the bench a round's `Skill.toml` is looked for: a
/// project at `wasm-skills/<name>`, or one at the bench's top level.
const SEARCH_DEPTH: &str = "3";

/// A skill project as a round left it: where the agent builds it from, or
/// why it could not be kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SkillProject {
    pub name: String,
    pub project_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether the round changed its source from what was kept before.
    #[serde(skip)]
    pub changed: bool,
}

/// What a project's [`KEPT_MARK`] holds: the thread whose bench it came
/// from, the one a reset bench gets it back, and the digest of each file a
/// round kept, so an edit made in the workspace since is never written over
/// while a file the workspace added, such as the `Cargo.lock` a build
/// writes, is not taken for one.
#[derive(Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
struct Mark {
    thread: String,
    files: BTreeMap<String, String>,
}

impl Mark {
    fn new(thread: &str, files: &Source) -> Self {
        Self {
            thread: thread.to_string(),
            files: digests(files),
        }
    }

    /// Whether every file it kept is still in `current` as it was kept.
    fn holds(&self, current: &BTreeMap<String, String>) -> bool {
        self.files
            .iter()
            .all(|(path, digest)| current.get(path) == Some(digest))
    }
}

/// A project's source files, by path relative to it.
type Source = Vec<(PathBuf, Vec<u8>)>;

impl SkillProject {
    fn new(name: &str, outcome: Result<bool>) -> Self {
        Self {
            name: name.to_string(),
            project_path: format!("{SKILL_PROJECTS}/{name}"),
            changed: matches!(outcome, Ok(true)),
            error: outcome.err().map(|e| e.to_string()),
        }
    }
}

/// Keep every skill project in the bench of `thread` in `workspace`, by its
/// skill's name.
pub(crate) async fn keep(
    sandbox: &dyn CodingSandbox,
    workspace: &Path,
    thread: &str,
) -> Vec<SkillProject> {
    let found = match manifests(sandbox).await {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(target: "coding_session", error = %e, "looking for skill projects in the bench");
            return Vec::new();
        }
    };
    let mut named: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut kept = Vec::new();
    for dir in found {
        let name = match project_name(sandbox, &dir).await {
            Ok(name) => name,
            Err(e) => {
                tracing::warn!(target: "coding_session", project = %dir.display(), error = %e, "a skill project in the bench has no usable name");
                continue;
            }
        };
        if let Some(first) = named.get(&name) {
            kept.push(SkillProject::new(
                &name,
                Err(eyre!(
                    "{} names the same skill as {}, which was kept instead",
                    dir.display(),
                    first.display()
                )),
            ));
            continue;
        }
        let outcome = match fetch(sandbox, &dir).await {
            Ok(files) => {
                store(
                    workspace.to_path_buf(),
                    name.clone(),
                    thread.to_string(),
                    files,
                )
                .await
            }
            Err(e) => Err(e),
        };
        kept.push(SkillProject::new(&name, outcome));
        named.insert(name, dir);
    }
    kept
}

/// Put the projects kept from the bench of `thread` back into it, made
/// afresh after it was reclaimed.
pub(crate) async fn restore(
    sandbox: &dyn CodingSandbox,
    workspace: &Path,
    thread: &str,
) -> Vec<SkillProject> {
    let root = workspace.join(SKILL_PROJECTS);
    let thread = thread.to_string();
    let read = tokio::task::spawn_blocking(move || kept_projects(&root, &thread))
        .await
        .map_err(eyre::Report::from)
        .and_then(|projects| projects);
    let projects = match read {
        Ok(projects) => projects,
        Err(e) => {
            tracing::warn!(target: "coding_session", error = %e, "reading the kept skill projects");
            return Vec::new();
        }
    };
    let mut restored = Vec::with_capacity(projects.len());
    for (name, files) in projects {
        let outcome = put(sandbox, &name, &files).await.map(|()| false);
        restored.push(SkillProject::new(&name, outcome));
    }
    restored
}

async fn put(sandbox: &dyn CodingSandbox, name: &str, files: &Source) -> Result<()> {
    for (relative, bytes) in files {
        let path = Path::new(SKILL_PROJECTS).join(name).join(relative);
        sandbox.write_bytes(&path, bytes).await?;
    }
    Ok(())
}

/// The bench's lines of output for `args` to `find`, run at its root.
async fn find(sandbox: &dyn CodingSandbox, args: &[&str]) -> Result<Vec<String>> {
    let out = sandbox
        .exec(SandboxCommand::new("find", args.iter().copied()))
        .await?;
    if !out.success() {
        bail!("find failed ({}): {}", out.exit_code(), out.stderr.trim());
    }
    Ok(out.stdout.lines().map(str::to_string).collect())
}

/// The bench directories holding a `Skill.toml`, relative to its root: the
/// bench itself, a folder at its top, or one in its `wasm-skills/`. A skill
/// deeper in a repo the round cloned is that repo's, not the round's.
async fn manifests(sandbox: &dyn CodingSandbox) -> Result<Vec<PathBuf>> {
    let lines = find(
        sandbox,
        &[
            ".",
            "-maxdepth",
            SEARCH_DEPTH,
            "(",
            "-name",
            ".git",
            "-o",
            "-name",
            "target",
            "-o",
            "-name",
            "node_modules",
            ")",
            "-prune",
            "-o",
            "-type",
            "f",
            "-name",
            MANIFEST,
            "-print",
        ],
    )
    .await?;
    Ok(lines
        .iter()
        .filter_map(|line| plain(Path::new(line))?.parent().map(Path::to_path_buf))
        .filter(|dir| dir.components().count() < 2 || dir.starts_with(SKILL_PROJECTS))
        .collect())
}

/// `path` without its leading `./`, when it never leaves where it starts.
fn plain(path: &Path) -> Option<PathBuf> {
    path.components()
        .filter(|part| *part != Component::CurDir)
        .map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// The skill's own name from its manifest, else its directory's.
async fn project_name(sandbox: &dyn CodingSandbox, dir: &Path) -> Result<String> {
    let manifest = sandbox
        .read(&dir.join(MANIFEST), SOURCE_SNAPSHOT_MAX_BYTES as usize)
        .await?
        .and_then(|text| SkillManifest::from_toml(&text).ok())
        .map(|manifest| manifest.name);
    manifest
        .or_else(|| dir.file_name()?.to_str().map(str::to_string))
        .filter(|name| is_skill_name(name))
        .ok_or_else(|| eyre!("{} names no kebab-case skill", dir.display()))
}

/// The source files of the project at `dir` in the bench, read whole.
async fn fetch(sandbox: &dyn CodingSandbox, dir: &Path) -> Result<Source> {
    let shown = match dir.as_os_str().is_empty() {
        true => ".".to_string(),
        false => dir.display().to_string(),
    };
    let lines = find(
        sandbox,
        &[
            shown.as_str(),
            "(",
            "-name",
            ".git",
            "-o",
            "-name",
            "target",
            ")",
            "-prune",
            "-o",
            "-type",
            "f",
            "-print",
        ],
    )
    .await?;
    let sources: BTreeSet<PathBuf> = lines
        .iter()
        .filter_map(|line| plain(Path::new(line)))
        .filter_map(|path| path.strip_prefix(dir).ok().map(Path::to_path_buf))
        .filter(|relative| is_project_source(relative))
        .collect();
    let mut files = Vec::with_capacity(sources.len());
    let mut total = 0;
    for relative in sources {
        let left = SOURCE_SNAPSHOT_MAX_BYTES as usize - total;
        let bytes = sandbox
            .read_bytes(&dir.join(&relative), left)
            .await
            .map_err(|e| eyre!("keeping {}: {e}", relative.display()))?
            .ok_or_else(|| eyre!("{} went while it was kept", relative.display()))?;
        total += bytes.len();
        files.push((relative, bytes));
    }
    if !files
        .iter()
        .any(|(relative, _)| relative == Path::new(MANIFEST))
    {
        bail!("its {MANIFEST} went while it was kept");
    }
    Ok(files)
}

async fn store(workspace: PathBuf, name: String, thread: String, files: Source) -> Result<bool> {
    tokio::task::spawn_blocking(move || mirror(&workspace, &name, &thread, &files)).await?
}

/// Make the project `name` in `workspace` hold `files` as the round left
/// them, dropping a file an earlier round kept that this one no longer has,
/// and leaving whatever else the workspace holds (a build's output, its
/// `Cargo.lock`) as it is. Each file
/// is replaced whole, so a reader on another replica never sees half of one.
/// A project there that no round kept, or that was changed since one did, is
/// the agent's own work and is left as it is. Whether the round changed what
/// was kept before.
fn mirror(workspace: &Path, name: &str, thread: &str, files: &Source) -> Result<bool> {
    let root = real_dir(workspace, Path::new(SKILL_PROJECTS))?;
    let shown = format!("{SKILL_PROJECTS}/{name}");
    let previous = match std::fs::symlink_metadata(root.join(name)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e.into()),
        Ok(meta) if !meta.is_dir() => bail!("{shown} in your workspace is not a directory"),
        Ok(_) => match read_mark(&root.join(name)) {
            None => bail!(
                "{shown} in your workspace holds a project no coding round wrote, so it was left \
                 as it is: give the skill in the bench another name, or move that folder aside, \
                 and run another round"
            ),
            Some(mark) if !mark.holds(&digests(&source(&root.join(name))?)) => bail!(
                "{shown} in your workspace was changed since a coding round kept it, so it was \
                 left as it is: bring the bench copy in line with it, or move it aside, and run \
                 another round"
            ),
            Some(mark) => mark.files,
        },
    };
    let dir = real_dir(&root, Path::new(name))?;
    let wanted = digests(files);
    for (stale, _) in project_source_files(&dir)? {
        let key = stale.to_string_lossy();
        if previous.contains_key(key.as_ref()) && !wanted.contains_key(key.as_ref()) {
            std::fs::remove_file(dir.join(&stale))?;
        }
    }
    for (relative, bytes) in files {
        let parent = match relative.parent() {
            Some(parent) => real_dir(&dir, parent)?,
            None => dir.clone(),
        };
        let target = parent.join(
            relative
                .file_name()
                .ok_or_else(|| eyre!("{} names no file", relative.display()))?,
        );
        if std::fs::read(&target).ok().as_deref() != Some(bytes.as_slice()) {
            replace(&target, bytes)?;
        }
    }
    replace(
        &dir.join(KEPT_MARK),
        &serde_json::to_vec(&Mark::new(thread, files))?,
    )?;
    Ok(previous != wanted)
}

/// The mark a round left on the project at `dir`, if it carries one.
fn read_mark(dir: &Path) -> Option<Mark> {
    let path = dir.join(KEPT_MARK);
    std::fs::symlink_metadata(&path)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The source of the project at `dir` in the workspace, read whole.
fn source(dir: &Path) -> Result<Source> {
    project_source_files(dir)?
        .into_iter()
        .map(|(relative, _)| {
            let bytes = std::fs::read(dir.join(&relative))?;
            Ok((relative, bytes))
        })
        .collect()
}

/// Each file's digest, by its path in the project.
fn digests(files: &Source) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(path, bytes)| {
            (
                path.to_string_lossy().into_owned(),
                hex::encode(Sha256::digest(bytes)),
            )
        })
        .collect()
}

/// `base/relative` as a directory, made where missing, refusing any part of
/// it that is a symlink or not a directory.
fn real_dir(base: &Path, relative: &Path) -> Result<PathBuf> {
    relative
        .components()
        .try_fold(base.to_path_buf(), |at, part| {
            let Component::Normal(name) = part else {
                bail!("{} leaves its project", relative.display());
            };
            let next = at.join(name);
            match std::fs::symlink_metadata(&next) {
                Ok(meta) if meta.is_dir() => Ok(next),
                Ok(_) => bail!("{} is not a directory", next.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&next)?;
                    Ok(next)
                }
                Err(e) => Err(e.into()),
            }
        })
}

fn replace(target: &Path, bytes: &[u8]) -> Result<()> {
    let part = target.with_file_name(format!(
        ".{}.part-{}",
        target
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&part, bytes)?;
    std::fs::rename(&part, target).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        e.into()
    })
}

/// Every project under `root` a round of `thread` kept, with its source.
fn kept_projects(root: &Path, thread: &str) -> Result<Vec<(String, Source)>> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!("{} is not a directory", root.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    }
    let mut projects = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let dir = entry.path();
        let ours = is_skill_name(&name)
            && entry.file_type()?.is_dir()
            && read_mark(&dir).is_some_and(|mark| mark.thread == thread);
        if ours {
            projects.push((name, source(&dir)?));
        }
    }
    projects.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(projects)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::coding_sandbox::adopt_workdir;

    const THREAD: &str = "thread-1";

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    fn manifest(name: &str) -> String {
        format!(
            "[skill]\nname = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"d\"\n\n\
             [[tools]]\nname = \"scan\"\ndescription = \"d\"\n"
        )
    }

    fn bench() -> (tempfile::TempDir, Arc<dyn CodingSandbox>) {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = adopt_workdir(dir.path().to_path_buf(), Vec::new(), None);
        (dir, sandbox)
    }

    #[tokio::test]
    async fn a_project_the_round_wrote_is_kept_by_its_skill_name_with_only_its_source() {
        let (bench_dir, bench) = bench();
        let workspace = tempfile::tempdir().unwrap();
        write(
            bench_dir.path(),
            &[
                ("proto/Skill.toml", &manifest("cve-watch")),
                ("proto/Cargo.toml", "[package]"),
                ("proto/src/lib.rs", "pub fn scan() {}"),
                ("proto/src/feeds/osv.rs", "// osv"),
                ("proto/target/out.wasm", "binary"),
                ("proto/notes.md", "scratch"),
            ],
        );

        let kept = keep(bench.as_ref(), workspace.path(), THREAD).await;

        assert_eq!(
            kept,
            vec![SkillProject {
                name: "cve-watch".into(),
                project_path: "wasm-skills/cve-watch".into(),
                error: None,
                changed: true,
            }]
        );
        let project = workspace.path().join("wasm-skills/cve-watch");
        let mut files: Vec<String> = project_source_files(&project)
            .unwrap()
            .into_iter()
            .map(|(path, _)| path.display().to_string())
            .collect();
        files.sort();
        assert_eq!(
            files,
            ["Cargo.toml", "Skill.toml", "src/feeds/osv.rs", "src/lib.rs"]
        );
        assert!(!project.join("target").exists());
        assert!(!project.join("notes.md").exists());
    }

    #[tokio::test]
    async fn keeping_again_follows_the_round_and_leaves_the_build_output() {
        let (bench_dir, bench) = bench();
        let workspace = tempfile::tempdir().unwrap();
        write(
            bench_dir.path(),
            &[
                ("wasm-skills/watch/Skill.toml", &manifest("watch")),
                ("wasm-skills/watch/src/lib.rs", "v1"),
                ("wasm-skills/watch/src/old.rs", "gone next round"),
            ],
        );
        keep(bench.as_ref(), workspace.path(), THREAD).await;
        let project = workspace.path().join("wasm-skills/watch");
        write(&project, &[("target/wasm/watch.wasm", "built")]);
        let unchanged = keep(bench.as_ref(), workspace.path(), THREAD).await;
        assert!(!unchanged[0].changed, "a round that left it as it was");

        std::fs::remove_file(bench_dir.path().join("wasm-skills/watch/src/old.rs")).unwrap();
        write(bench_dir.path(), &[("wasm-skills/watch/src/lib.rs", "v2")]);
        assert!(keep(bench.as_ref(), workspace.path(), THREAD).await[0].changed);

        assert_eq!(
            std::fs::read_to_string(project.join("src/lib.rs")).unwrap(),
            "v2"
        );
        assert!(!project.join("src/old.rs").exists());
        assert_eq!(
            std::fs::read_to_string(project.join("target/wasm/watch.wasm")).unwrap(),
            "built"
        );
    }

    #[tokio::test]
    async fn a_lock_file_a_build_wrote_in_the_workspace_never_holds_back_the_next_round() {
        let (bench_dir, bench) = bench();
        let workspace = tempfile::tempdir().unwrap();
        write(
            bench_dir.path(),
            &[
                ("wasm-skills/watch/Skill.toml", &manifest("watch")),
                ("wasm-skills/watch/Cargo.toml", "[package]"),
                ("wasm-skills/watch/src/lib.rs", "v1"),
            ],
        );
        keep(bench.as_ref(), workspace.path(), THREAD).await;
        let project = workspace.path().join("wasm-skills/watch");
        write(&project, &[("Cargo.lock", "# built in the workspace")]);

        write(bench_dir.path(), &[("wasm-skills/watch/src/lib.rs", "v2")]);
        let kept = keep(bench.as_ref(), workspace.path(), THREAD).await;

        assert_eq!(kept[0].error, None);
        assert_eq!(
            std::fs::read_to_string(project.join("src/lib.rs")).unwrap(),
            "v2"
        );
        assert_eq!(
            std::fs::read_to_string(project.join("Cargo.lock")).unwrap(),
            "# built in the workspace"
        );
    }

    #[tokio::test]
    async fn a_name_two_projects_share_is_kept_once_and_the_other_is_named() {
        let (bench_dir, bench) = bench();
        let workspace = tempfile::tempdir().unwrap();
        write(
            bench_dir.path(),
            &[
                ("a/Skill.toml", &manifest("same")),
                ("a/src/lib.rs", "a"),
                ("b/Skill.toml", &manifest("same")),
                ("b/src/lib.rs", "b"),
            ],
        );

        let kept = keep(bench.as_ref(), workspace.path(), THREAD).await;

        assert_eq!(kept.len(), 2);
        assert_eq!(kept.iter().filter(|p| p.error.is_none()).count(), 1);
        assert!(kept[1].error.as_deref().unwrap().contains("same skill"));
    }

    #[tokio::test]
    async fn a_skill_inside_a_cloned_repo_is_left_to_that_repo() {
        let (bench_dir, bench) = bench();
        let workspace = tempfile::tempdir().unwrap();
        write(
            bench_dir.path(),
            &[
                ("some-repo/examples/demo/Skill.toml", &manifest("demo")),
                ("some-repo/examples/demo/src/lib.rs", "demo"),
                ("Skill.toml", &manifest("at-root")),
                ("src/lib.rs", "root"),
            ],
        );

        let kept = keep(bench.as_ref(), workspace.path(), THREAD).await;

        assert_eq!(
            kept.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["at-root"]
        );
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("wasm-skills/at-root/src/lib.rs"))
                .unwrap(),
            "root"
        );
    }

    #[tokio::test]
    async fn a_project_without_a_kebab_case_name_is_not_kept() {
        let (bench_dir, bench) = bench();
        let workspace = tempfile::tempdir().unwrap();
        write(bench_dir.path(), &[("Bad_Dir/Skill.toml", "not toml [")]);

        assert!(keep(bench.as_ref(), workspace.path(), THREAD)
            .await
            .is_empty());
        assert!(!workspace.path().join("wasm-skills").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_projects_folder_in_the_workspace_is_refused() {
        let (bench_dir, bench) = bench();
        let workspace = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), workspace.path().join("wasm-skills")).unwrap();
        write(bench_dir.path(), &[("w/Skill.toml", &manifest("w"))]);

        let kept = keep(bench.as_ref(), workspace.path(), THREAD).await;

        assert!(kept[0].error.is_some());
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_reset_bench_gets_back_only_the_projects_its_own_thread_kept() {
        let workspace = tempfile::tempdir().unwrap();
        let (bench_dir, first) = bench();
        write(
            bench_dir.path(),
            &[
                ("wasm-skills/watch/Skill.toml", &manifest("watch")),
                ("wasm-skills/watch/src/lib.rs", "kept"),
            ],
        );
        keep(first.as_ref(), workspace.path(), THREAD).await;
        let (other_dir, other) = bench();
        write(
            other_dir.path(),
            &[("wasm-skills/theirs/Skill.toml", &manifest("theirs"))],
        );
        keep(other.as_ref(), workspace.path(), "thread-2").await;
        write(
            workspace.path(),
            &[("wasm-skills/scaffolded/Skill.toml", &manifest("scaffolded"))],
        );

        let (fresh_dir, fresh) = bench();
        let restored = restore(fresh.as_ref(), workspace.path(), THREAD).await;

        assert_eq!(
            restored,
            vec![SkillProject {
                name: "watch".into(),
                project_path: "wasm-skills/watch".into(),
                error: None,
                changed: false,
            }]
        );
        assert_eq!(
            std::fs::read_to_string(fresh_dir.path().join("wasm-skills/watch/src/lib.rs")).unwrap(),
            "kept"
        );
        assert!(!fresh_dir.path().join("wasm-skills/theirs").exists());
        assert!(!fresh_dir.path().join("wasm-skills/scaffolded").exists());
        assert!(!fresh_dir
            .path()
            .join("wasm-skills/watch")
            .join(KEPT_MARK)
            .exists());
    }

    #[tokio::test]
    async fn the_agents_own_project_of_the_same_name_is_never_written_over() {
        let workspace = tempfile::tempdir().unwrap();
        write(
            workspace.path(),
            &[
                ("wasm-skills/watch/Skill.toml", &manifest("watch")),
                ("wasm-skills/watch/src/lib.rs", "scaffolded here"),
            ],
        );
        let (bench_dir, bench) = bench();
        write(
            bench_dir.path(),
            &[
                ("wasm-skills/watch/Skill.toml", &manifest("watch")),
                ("wasm-skills/watch/src/lib.rs", "from the bench"),
            ],
        );

        let kept = keep(bench.as_ref(), workspace.path(), THREAD).await;

        assert!(kept[0]
            .error
            .as_deref()
            .unwrap()
            .contains("no coding round wrote"));
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("wasm-skills/watch/src/lib.rs")).unwrap(),
            "scaffolded here"
        );
    }

    #[tokio::test]
    async fn an_edit_made_in_the_workspace_since_a_round_kept_it_is_never_written_over() {
        let workspace = tempfile::tempdir().unwrap();
        let (bench_dir, bench) = bench();
        write(
            bench_dir.path(),
            &[
                ("wasm-skills/watch/Skill.toml", &manifest("watch")),
                ("wasm-skills/watch/src/lib.rs", "v1"),
            ],
        );
        keep(bench.as_ref(), workspace.path(), THREAD).await;
        write(
            workspace.path(),
            &[("wasm-skills/watch/src/lib.rs", "fixed here")],
        );
        write(bench_dir.path(), &[("wasm-skills/watch/src/lib.rs", "v2")]);

        let kept = keep(bench.as_ref(), workspace.path(), THREAD).await;

        assert!(kept[0]
            .error
            .as_deref()
            .unwrap()
            .contains("changed since a coding round kept it"));
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("wasm-skills/watch/src/lib.rs")).unwrap(),
            "fixed here"
        );
    }

    #[test]
    fn a_found_path_that_climbs_is_not_plain() {
        assert_eq!(plain(Path::new("./a/b")), Some(PathBuf::from("a/b")));
        assert_eq!(plain(Path::new("./")), Some(PathBuf::new()));
        assert_eq!(plain(Path::new("../a")), None);
        assert_eq!(plain(Path::new("/etc")), None);
    }
}
