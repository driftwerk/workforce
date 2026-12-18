//! The skill projects a coding round writes in its bench, kept where the
//! `wasm_skill.*` tools build them: the agent's own workspace, on the data
//! volume every replica shares. A bench is working space its worker reclaims
//! once idle, so what a round wrote there is kept after every round and put
//! back into the next fresh bench.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use eyre::{bail, eyre, Result};
use serde::Serialize;
use workforce_wasm_runtime::manifest::is_skill_name;
use workforce_wasm_runtime::store::{
    is_project_source, project_source_files, SOURCE_SNAPSHOT_MAX_BYTES,
};
use workforce_wasm_runtime::SkillManifest;

use super::{CodingSandbox, SandboxCommand};

/// Where skill projects live, in the agent's workspace and in a bench alike.
pub(crate) const SKILL_PROJECTS: &str = "wasm-skills";

/// Marks a project in the agent's workspace as one a coding round wrote, so
/// a fresh bench gets it back. Hidden, so no source scan ever takes it.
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
}

impl SkillProject {
    fn new(name: &str, outcome: Result<()>) -> Self {
        Self {
            name: name.to_string(),
            project_path: format!("{SKILL_PROJECTS}/{name}"),
            error: outcome.err().map(|e| e.to_string()),
        }
    }
}

/// Keep every skill project in the bench in `workspace`, by its skill's name.
pub(crate) async fn keep(sandbox: &dyn CodingSandbox, workspace: &Path) -> Vec<SkillProject> {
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
            Ok(files) => store(workspace.to_path_buf(), name.clone(), files).await,
            Err(e) => Err(e),
        };
        kept.push(SkillProject::new(&name, outcome));
        named.insert(name, dir);
    }
    kept
}

/// Put the projects kept from coding rounds back into a fresh bench.
pub(crate) async fn restore(sandbox: &dyn CodingSandbox, workspace: &Path) -> Vec<SkillProject> {
    let root = workspace.join(SKILL_PROJECTS);
    let read = tokio::task::spawn_blocking(move || kept_projects(&root))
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
        let outcome = put(sandbox, &name, &files).await;
        restored.push(SkillProject::new(&name, outcome));
    }
    restored
}

async fn put(sandbox: &dyn CodingSandbox, name: &str, files: &[(PathBuf, Vec<u8>)]) -> Result<()> {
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
async fn fetch(sandbox: &dyn CodingSandbox, dir: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>> {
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

async fn store(workspace: PathBuf, name: String, files: Vec<(PathBuf, Vec<u8>)>) -> Result<()> {
    tokio::task::spawn_blocking(move || mirror(&workspace, &name, &files)).await?
}

/// Make the project `name` in `workspace` hold exactly `files` as its source,
/// leaving what is not source (its build output) as it is. Each file is
/// replaced whole, so a reader on another replica never sees half of one.
fn mirror(workspace: &Path, name: &str, files: &[(PathBuf, Vec<u8>)]) -> Result<()> {
    let dir = real_dir(
        &real_dir(workspace, Path::new(SKILL_PROJECTS))?,
        Path::new(name),
    )?;
    let wanted: BTreeSet<&Path> = files.iter().map(|(path, _)| path.as_path()).collect();
    for (stale, _) in project_source_files(&dir)? {
        if !wanted.contains(stale.as_path()) {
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
    replace(&dir.join(KEPT_MARK), b"")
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

/// Every project under `root` a coding round wrote, with its source.
fn kept_projects(root: &Path) -> Result<Vec<(String, Vec<(PathBuf, Vec<u8>)>)>> {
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
        let kept = is_skill_name(&name)
            && entry.file_type()?.is_dir()
            && std::fs::symlink_metadata(dir.join(KEPT_MARK)).is_ok_and(|meta| meta.is_file());
        if !kept {
            continue;
        }
        let files = project_source_files(&dir)?
            .into_iter()
            .map(|(relative, _)| {
                let bytes = std::fs::read(dir.join(&relative))?;
                Ok((relative, bytes))
            })
            .collect::<Result<Vec<_>>>()?;
        projects.push((name, files));
    }
    projects.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(projects)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::coding_sandbox::adopt_workdir;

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

        let kept = keep(bench.as_ref(), workspace.path()).await;

        assert_eq!(
            kept,
            vec![SkillProject {
                name: "cve-watch".into(),
                project_path: "wasm-skills/cve-watch".into(),
                error: None,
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
        keep(bench.as_ref(), workspace.path()).await;
        let project = workspace.path().join("wasm-skills/watch");
        write(&project, &[("target/wasm/watch.wasm", "built")]);

        std::fs::remove_file(bench_dir.path().join("wasm-skills/watch/src/old.rs")).unwrap();
        write(bench_dir.path(), &[("wasm-skills/watch/src/lib.rs", "v2")]);
        keep(bench.as_ref(), workspace.path()).await;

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

        let kept = keep(bench.as_ref(), workspace.path()).await;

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

        let kept = keep(bench.as_ref(), workspace.path()).await;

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

        assert!(keep(bench.as_ref(), workspace.path()).await.is_empty());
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

        let kept = keep(bench.as_ref(), workspace.path()).await;

        assert!(kept[0].error.is_some());
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_fresh_bench_gets_back_only_the_projects_rounds_wrote() {
        let workspace = tempfile::tempdir().unwrap();
        let (bench_dir, bench) = bench();
        write(
            bench_dir.path(),
            &[
                ("wasm-skills/watch/Skill.toml", &manifest("watch")),
                ("wasm-skills/watch/src/lib.rs", "kept"),
            ],
        );
        keep(bench.as_ref(), workspace.path()).await;
        write(
            workspace.path(),
            &[("wasm-skills/scaffolded/Skill.toml", &manifest("scaffolded"))],
        );

        let (fresh_dir, fresh) = bench();
        let restored = restore(fresh.as_ref(), workspace.path()).await;

        assert_eq!(
            restored,
            vec![SkillProject {
                name: "watch".into(),
                project_path: "wasm-skills/watch".into(),
                error: None,
            }]
        );
        assert_eq!(
            std::fs::read_to_string(fresh_dir.path().join("wasm-skills/watch/src/lib.rs")).unwrap(),
            "kept"
        );
        assert!(!fresh_dir.path().join("wasm-skills/scaffolded").exists());
        assert!(!fresh_dir
            .path()
            .join("wasm-skills/watch")
            .join(KEPT_MARK)
            .exists());
    }

    #[test]
    fn a_found_path_that_climbs_is_not_plain() {
        assert_eq!(plain(Path::new("./a/b")), Some(PathBuf::from("a/b")));
        assert_eq!(plain(Path::new("./")), Some(PathBuf::new()));
        assert_eq!(plain(Path::new("../a")), None);
        assert_eq!(plain(Path::new("/etc")), None);
    }
}
