//! `save_to`: a file a tool fetched or made, written into the agent's own
//! folders so it can be worked on there (in Remotion, ffmpeg, a coding
//! session) rather than only seen or sent.
//!
//! The folders are the ones a file is sent from by path: the workspace, its
//! projects and its share of the hot work root. A save is resolved on its
//! real location inside them and written through [`config_guard`], so `..`,
//! a link leading out, another person's folder and the agent's configuration
//! are refused, and a file already there is replaced only when asked: one
//! saved into a folder beside it is numbered instead.

use std::path::{Path, PathBuf};
use std::time::Instant;

use async_trait::async_trait;
use eyre::Result;
use serde_json::{json, Value};
use workforce_common::text::format_size;

use super::arguments::named;
use super::config_guard::{self, WriteError};
use super::image_gen::{GENERATED_IMAGES_KEY, STAGED_IMAGES_KEY};
use super::paths::{refusal, resolve_in_roots, CanonicalRoots};
use super::{Tool, ToolResult};
use crate::artifacts::{
    extension_for_mime, global_store, resolve_bytes_input, session_scoped_size, ArtifactId,
    BytesRequest,
};

pub const SAVE_TO_KEY: &str = "save_to";
const OVERWRITE_KEY: &str = "overwrite";
const SAVED_TO_KEY: &str = "saved_to";

/// `schema` with the `save_to` and `overwrite` properties, `what` naming
/// what is saved.
pub fn with_save_properties(mut schema: Value, what: &str) -> Value {
    schema["properties"][SAVE_TO_KEY] = json!({
        "type": "string",
        "description": format!(
            "Save {what} into your workspace at this path, to edit or reuse it there \
             (Remotion, ffmpeg, a coding session): relative to your workspace, or absolute \
             inside it or a coding session's folder. A path ending in `/` or naming a folder \
             keeps the file's own name, numbered (`video-2.mp4`) past a file already there; \
             missing folders are created. Several files saved at one file's path are numbered \
             (`shot-1.png`, `shot-2.png`)."
        )
    });
    schema["properties"][OVERWRITE_KEY] = json!({
        "type": ["boolean", "string"],
        "description": "Replace a file already at `save_to`. Default false: a file already \
                        there is left as it is, and the save is refused or, into a folder, \
                        numbered."
    });
    schema
}

/// Whether `input` asks for a save.
pub fn asks_to_save(input: &Value) -> bool {
    named(input, SAVE_TO_KEY).is_some()
}

fn overwrite(input: &Value) -> Result<bool, String> {
    match &input[OVERWRITE_KEY] {
        Value::Null => Ok(false),
        v => v
            .as_bool()
            .or_else(|| v.as_str()?.trim().parse().ok())
            .ok_or_else(|| format!("`overwrite` must be true or false, not {v}.")),
    }
}

/// The folders a tool saves files into, the workspace first, and the
/// largest file saved, read when one is.
#[derive(Clone)]
pub struct SaveFolders {
    roots: Vec<PathBuf>,
    max_bytes: fn() -> u64,
}

impl SaveFolders {
    pub fn new(roots: Vec<PathBuf>, max_bytes: fn() -> u64) -> Self {
        Self { roots, max_bytes }
    }

    /// What a save `input` asks for does to this computer: a write of the
    /// path it names.
    pub fn write_effect(&self, input: &Value) -> workforce_core::computer::Effect {
        workforce_core::computer::Effect::Write {
            paths: super::computer::paths_in(input, SAVE_TO_KEY, &self.roots),
        }
    }

    /// Where `input` asks its files saved, resolved and held inside the
    /// folders in the turn (a blocking thread does not carry its person),
    /// or `None` when it asks for no save. A file already there, unless it
    /// is to be overwritten, is refused now, before anything is fetched or
    /// made.
    pub fn target(&self, input: &Value) -> Result<Option<SaveTarget>, String> {
        let Some(raw) = named(input, SAVE_TO_KEY) else {
            return Ok(None);
        };
        let overwrite = overwrite(input)?;
        let real = resolve_in_roots(raw, &self.roots)?;
        let roots = CanonicalRoots::new(&self.roots);
        config_guard::check(&roots, &real).map_err(|e| e.to_string())?;
        let target = SaveTarget {
            folder: raw.ends_with(std::path::is_separator) || real.is_dir(),
            real,
            overwrite,
            roots,
            max_bytes: (self.max_bytes)(),
        };
        match target.folder || target.overwrite {
            true => Ok(Some(target)),
            false => target.vacant(&target.real).map(|()| Some(target)),
        }
    }
}

/// A file to save: the name it keeps in a folder, and its bytes.
pub struct SaveFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Where a call's files are saved: a file, or a folder they keep their
/// names in.
pub struct SaveTarget {
    real: PathBuf,
    folder: bool,
    overwrite: bool,
    roots: CanonicalRoots,
    max_bytes: u64,
}

impl SaveTarget {
    /// Refuse a file of `size` bytes named `name` over the limit, before it
    /// is fetched when its size is known.
    pub fn admits(&self, name: &str, size: Option<u64>) -> Result<(), String> {
        match size.filter(|size| *size > self.max_bytes) {
            Some(size) => Err(format!(
                "'{name}' is {}, over the {} limit for saving a file, so it wasn't saved.",
                format_size(size),
                format_size(self.max_bytes)
            )),
            None => Ok(()),
        }
    }

    /// Write `files`, creating missing folders: where each was saved, as the
    /// agent names it. Nothing is written when one is over the limit or,
    /// saving at a file's path and not asked to overwrite, already there; a
    /// write that fails says which were saved before it.
    pub async fn save(self, files: Vec<SaveFile>) -> Result<Vec<String>, String> {
        tokio::task::spawn_blocking(move || self.write_all(files))
            .await
            .map_err(|e| format!("could not save: {e}"))?
    }

    fn write_all(&self, files: Vec<SaveFile>) -> Result<Vec<String>, String> {
        files
            .iter()
            .try_for_each(|file| self.admits(&file.name, Some(file.bytes.len() as u64)))?;
        match (self.folder, self.overwrite) {
            (true, false) => {
                self.make_folder(&self.real)?;
                each_saved(&files, |_, file| {
                    self.create_free(&own_name(&file.name), &file.bytes)
                })
            }
            (true, true) => {
                let names = distinct_names(&files);
                each_saved(&files, |i, file| {
                    self.put(&self.held(self.real.join(&names[i]))?, &file.bytes)
                })
            }
            (false, overwrite) => {
                let destinations = self.file_destinations(&files)?;
                if !overwrite {
                    destinations.iter().try_for_each(|dest| self.vacant(dest))?;
                }
                each_saved(&files, |i, file| self.put(&destinations[i], &file.bytes))
            }
        }
    }

    /// Where each of `files` goes saved at the file named: there, numbered
    /// when there are several.
    fn file_destinations(&self, files: &[SaveFile]) -> Result<Vec<PathBuf>, String> {
        let name = own_name(&self.real);
        (1..=files.len())
            .map(|n| match files.len() > 1 {
                true => numbered_name(&name, n),
                false => name.clone(),
            })
            .map(|name| self.held(self.real.with_file_name(name)))
            .collect()
    }

    /// `path` as it really is, refused unless it stays in the folders.
    fn held(&self, path: PathBuf) -> Result<PathBuf, String> {
        self.roots
            .resolve(&path)
            .ok_or_else(|| refusal(&self.shown(&path), &path))
    }

    /// Create `name` in the folder, or the first of `name-2`, `name-3`, …
    /// not already there: a file already there is never replaced, even one
    /// that turns up while this looks.
    fn create_free(&self, name: &str, bytes: &[u8]) -> Result<String, String> {
        candidates(name)
            .map(|candidate| {
                let dest = self.held(self.real.join(&candidate))?;
                match config_guard::create_new(&self.roots, &dest, bytes) {
                    Ok(()) => Ok(Some(self.shown(&dest))),
                    Err(WriteError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        Ok(None)
                    }
                    Err(e) => Err(self.failed(&dest, e)),
                }
            })
            .find_map(Result::transpose)
            .unwrap_or_else(|| {
                Err(format!(
                    "every name for '{name}' in '{}' is taken, so it wasn't saved.",
                    self.shown(&self.real)
                ))
            })
    }

    fn vacant(&self, dest: &Path) -> Result<(), String> {
        match std::fs::symlink_metadata(dest) {
            Ok(_) => Err(format!(
                "'{}' already exists, so it was left as it is. Pass `overwrite: true` to \
                 replace it, or save to another path.",
                self.shown(dest)
            )),
            Err(_) => Ok(()),
        }
    }

    fn make_folder(&self, dir: &Path) -> Result<(), String> {
        config_guard::create_dirs(&self.roots, dir).map_err(|e| self.failed(dir, e))
    }

    /// Write `bytes` at `dest`, creating its folders: replacing a file there
    /// only when asked to overwrite.
    fn put(&self, dest: &Path, bytes: &[u8]) -> Result<String, String> {
        if let Some(parent) = dest.parent() {
            self.make_folder(parent)?;
        }
        match self.overwrite {
            true => config_guard::write(&self.roots, dest, bytes),
            false => config_guard::create_new(&self.roots, dest, bytes),
        }
        .map_err(|e| self.failed(dest, e))?;
        Ok(self.shown(dest))
    }

    fn failed(&self, dest: &Path, e: WriteError) -> String {
        match e {
            WriteError::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                self.vacant(dest).err().unwrap_or_else(|| e.to_string())
            }
            WriteError::Config | WriteError::Talk => e.to_string(),
            WriteError::Io(e) => format!("could not save '{}': {e}", self.shown(dest)),
        }
    }

    /// `path` as the agent names it: inside the workspace, relative to it.
    fn shown(&self, path: &Path) -> String {
        self.roots
            .workspace()
            .and_then(|workspace| path.strip_prefix(workspace).ok())
            .unwrap_or(path)
            .display()
            .to_string()
    }
}

/// `save` applied to each of `files` in turn: where each was saved, or why
/// one wasn't and which were saved before it.
fn each_saved(
    files: &[SaveFile],
    save: impl Fn(usize, &SaveFile) -> Result<String, String>,
) -> Result<Vec<String>, String> {
    files
        .iter()
        .enumerate()
        .try_fold(Vec::new(), |mut saved, (i, file)| {
            let path = save(i, file).map_err(|e| match saved.is_empty() {
                true => e,
                false => format!("{e} Saved before it: {}.", saved.join(", ")),
            })?;
            saved.push(path);
            Ok(saved)
        })
}

/// The names `files` keep in a folder: their own, numbered past one an
/// earlier file of the call took.
fn distinct_names(files: &[SaveFile]) -> Vec<String> {
    files.iter().fold(Vec::new(), |mut names, file| {
        let own = own_name(&file.name);
        let name = candidates(&own)
            .find(|candidate| !names.contains(candidate))
            .unwrap_or_else(|| own.clone());
        names.push(name);
        names
    })
}

/// How many numbered names a file saved into a folder tries.
const MAX_NUMBERED: usize = 1000;

/// `name`, then `name-2`, `name-3`, …: the names a file saved into a folder
/// tries in turn.
fn candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::once(name.to_string()).chain((2..=MAX_NUMBERED).map(|n| numbered_name(name, n)))
}

/// The last part of `path`, never a way up or out.
fn own_name(path: impl AsRef<Path>) -> String {
    path.as_ref()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string())
}

/// `name` with `n` before its extension: `shot.png` → `shot-2.png`.
fn numbered_name(name: &str, n: usize) -> String {
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .map_or(name.into(), |s| s.to_string_lossy());
    match path.extension() {
        Some(ext) => format!("{stem}-{n}.{}", ext.to_string_lossy()),
        None => format!("{stem}-{n}"),
    }
}

const SAVES_OUTPUT_NOTE: &str = "To edit or reuse what this makes in your workspace (Remotion, \
     ffmpeg, a coding session), pass `save_to`: it is saved there as well as delivered. Never \
     stand other content in for it.";

/// A tool that makes files (`generate_video`, `generate_image`,
/// `compose_video`), also saving what it made into the agent's folders when
/// the call names `save_to`. The save is checked before anything is made,
/// and one that fails after leaves what was made staged and delivered.
pub struct SavesOutput<T> {
    inner: T,
    folders: SaveFolders,
    agent_id: String,
    description: String,
}

impl<T: Tool> SavesOutput<T> {
    pub fn new(inner: T, folders: SaveFolders, agent_id: impl Into<String>) -> Self {
        let description = format!("{} {SAVES_OUTPUT_NOTE}", inner.description());
        Self {
            inner,
            folders,
            agent_id: agent_id.into(),
            description,
        }
    }

    /// The files `output` says were made, read back from the store unless
    /// one is over `target`'s limit.
    fn made(&self, output: &Value, target: &SaveTarget) -> Result<Vec<SaveFile>, String> {
        let store = global_store().ok_or("artifact store is not configured")?;
        [GENERATED_IMAGES_KEY, STAGED_IMAGES_KEY]
            .iter()
            .filter_map(|key| output[*key].as_array())
            .flatten()
            .map(|entry| {
                let id = entry["artifact_id"]
                    .as_str()
                    .ok_or("a made file has no id")?;
                let media_type = entry["media_type"].as_str().unwrap_or_default();
                let name = entry["filename"].as_str().map_or_else(
                    || {
                        let kind = media_type.split('/').next().filter(|k| !k.is_empty());
                        format!(
                            "{}.{}",
                            kind.unwrap_or("file"),
                            extension_for_mime(media_type)
                        )
                    },
                    str::to_string,
                );
                let unreadable = |e: eyre::Report| format!("could not read artifact {id}: {e}");
                let size = ArtifactId::parse(id)
                    .and_then(|parsed| session_scoped_size(store.as_ref(), &self.agent_id, &parsed))
                    .map_err(unreadable)?;
                target.admits(&name, size)?;
                let request = BytesRequest {
                    artifact_id: Some(id),
                    ..Default::default()
                };
                resolve_bytes_input(store.as_ref(), &self.agent_id, request)
                    .map(|resolved| SaveFile {
                        name,
                        bytes: resolved.bytes,
                    })
                    .map_err(unreadable)
            })
            .collect()
    }

    async fn save(&self, target: SaveTarget, output: &Value) -> Result<Vec<String>, String> {
        let made = self.made(output, &target)?;
        target.save(made).await
    }
}

#[async_trait]
impl<T: Tool> Tool for SavesOutput<T> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        with_save_properties(self.inner.input_schema(), "what this makes")
    }

    crate::delegate_call_facts_but_where!(inner);

    /// A save writes into the agent's folders, held as `filesystem.write`
    /// is.
    fn reach(&self, input: &Value) -> Option<super::Reach> {
        match asks_to_save(input) {
            true => None,
            false => self.inner.reach(input),
        }
    }

    fn effect(&self, input: &Value) -> workforce_core::computer::Effect {
        match asks_to_save(input) {
            true => self.folders.write_effect(input),
            false => self.inner.effect(input),
        }
    }

    fn soft_deadline(&self) -> Option<std::time::Duration> {
        self.inner.soft_deadline()
    }

    fn approval_summary(&self, input: &Value) -> Option<String> {
        self.inner.approval_summary(input)
    }

    fn approval_requirement(&self) -> Option<String> {
        self.inner.approval_requirement()
    }

    fn approval_requirement_for(&self, input: &Value) -> Option<String> {
        self.inner.approval_requirement_for(input)
    }

    fn approval_requirement_kind(&self, input: &Value) -> crate::tools::Requirement {
        self.inner.approval_requirement_kind(input)
    }

    fn approval_notice(&self) -> Option<String> {
        self.inner.approval_notice()
    }

    async fn collect(
        &self,
        input: Value,
        plan: Value,
        checkpoint: Option<String>,
    ) -> Result<ToolResult> {
        self.inner.collect(input, plan, checkpoint).await
    }

    async fn abandon(&self, plan: Value, checkpoint: Option<String>) {
        self.inner.abandon(plan, checkpoint).await
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let started = Instant::now();
        let target = match self.folders.target(&input) {
            Ok(target) => target,
            Err(e) => return Ok(ToolResult::failure(e, started.elapsed().as_millis() as u64)),
        };
        let mut result = self.inner.execute(input).await?;
        let Some(target) = target.filter(|_| result.success) else {
            return Ok(result);
        };
        let (key, value) = match self.save(target, &result.output).await {
            Ok(saved) => (SAVED_TO_KEY, json!(saved)),
            Err(e) => (
                "save_error",
                json!(format!(
                    "Not saved: {e} What was made is still staged: save it with \
                     view_attachment's `artifact_id` and `save_to`."
                )),
            ),
        };
        if let Some(output) = result.output.as_object_mut() {
            output.insert(key.to_string(), value);
        }
        Ok(result)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A workspace with a folder beside it, and the folders saving into it
    /// with a 1 KB limit.
    fn workspace() -> (tempfile::TempDir, PathBuf, PathBuf, SaveFolders) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (ws, beside) = (base.join("ws"), base.join("beside"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(ws.join("SOUL.md"), "soul").unwrap();
        let folders = SaveFolders::new(vec![ws.clone()], || 1024);
        (dir, ws, beside, folders)
    }

    fn file(name: &str, bytes: &[u8]) -> SaveFile {
        SaveFile {
            name: name.to_string(),
            bytes: bytes.to_vec(),
        }
    }

    async fn save(
        folders: &SaveFolders,
        input: Value,
        files: Vec<SaveFile>,
    ) -> Result<Vec<String>, String> {
        folders
            .target(&input)?
            .expect("asks to save")
            .save(files)
            .await
    }

    #[tokio::test]
    async fn a_file_is_saved_with_its_folders_made() {
        let (_dir, ws, _, folders) = workspace();
        let saved = save(
            &folders,
            json!({ "save_to": "v3/cut/presentation.mp4" }),
            vec![file("ignored.mp4", b"mp4")],
        )
        .await
        .unwrap();
        assert_eq!(saved, ["v3/cut/presentation.mp4"]);
        assert_eq!(
            std::fs::read(ws.join("v3/cut/presentation.mp4")).unwrap(),
            b"mp4"
        );

        let absolute = ws.join("v3/again.mp4").display().to_string();
        save(
            &folders,
            json!({ "save_to": absolute }),
            vec![file("a", b"x")],
        )
        .await
        .unwrap();
        assert!(ws.join("v3/again.mp4").is_file());
    }

    #[tokio::test]
    async fn a_folder_keeps_the_file_s_own_name_numbered_past_one_already_there() {
        let (_dir, ws, _, folders) = workspace();
        std::fs::create_dir(ws.join("v3")).unwrap();
        let one = save(
            &folders,
            json!({ "save_to": "v3" }),
            vec![file("../presentation.mp4", b"a")],
        )
        .await
        .unwrap();
        assert_eq!(one, ["v3/presentation.mp4"]);
        let many = save(
            &folders,
            json!({ "save_to": "stills/" }),
            vec![file("image.png", b"1"), file("image.png", b"2")],
        )
        .await
        .unwrap();
        assert_eq!(many, ["stills/image.png", "stills/image-2.png"]);
        let more = save(
            &folders,
            json!({ "save_to": "stills" }),
            vec![file("image.png", b"3")],
        )
        .await
        .unwrap();
        assert_eq!(more, ["stills/image-3.png"]);
        let replaced = save(
            &folders,
            json!({ "save_to": "stills/", "overwrite": true }),
            vec![file("image.png", b"4"), file("image.png", b"5")],
        )
        .await
        .unwrap();
        assert_eq!(replaced, ["stills/image.png", "stills/image-2.png"]);
        assert_eq!(std::fs::read(ws.join("stills/image-2.png")).unwrap(), b"5");
        assert_eq!(std::fs::read(ws.join("stills/image-3.png")).unwrap(), b"3");
        let named = save(
            &folders,
            json!({ "save_to": "shots/shot.png" }),
            vec![file("a.png", b"1"), file("b.png", b"2")],
        )
        .await
        .unwrap();
        assert_eq!(named, ["shots/shot-1.png", "shots/shot-2.png"]);
        assert_eq!(std::fs::read(ws.join("shots/shot-2.png")).unwrap(), b"2");
    }

    #[tokio::test]
    async fn a_path_outside_the_workspace_is_refused() {
        let (_dir, ws, beside, folders) = workspace();
        std::os::unix::fs::symlink(&beside, ws.join("away")).unwrap();
        std::os::unix::fs::symlink(beside.join("new.mp4"), ws.join("dangling.mp4")).unwrap();
        for raw in [
            "../beside/out.mp4".to_string(),
            beside.join("out.mp4").display().to_string(),
            "away/out.mp4".to_string(),
            "away/".to_string(),
        ] {
            let error = folders
                .target(&json!({ "save_to": raw }))
                .err()
                .unwrap_or_else(|| panic!("{raw} was let through"));
            assert!(
                error.contains("outside the allowed directories"),
                "{raw}: {error}"
            );
        }
        for overwrite in [false, true] {
            let saved = match folders
                .target(&json!({ "save_to": "dangling.mp4", "overwrite": overwrite }))
            {
                Ok(target) => target.unwrap().save(vec![file("a", b"x")]).await,
                Err(e) => Err(e),
            };
            assert!(saved.is_err(), "overwrite {overwrite}");
        }
        assert_eq!(std::fs::read_dir(&beside).unwrap().count(), 0);
        let soul = folders.target(&json!({ "save_to": "SOUL.md", "overwrite": true }));
        assert!(soul.is_err());
        assert_eq!(std::fs::read_to_string(ws.join("SOUL.md")).unwrap(), "soul");
    }

    #[tokio::test]
    async fn a_file_already_there_is_kept_unless_asked_to_overwrite() {
        let (_dir, ws, _, folders) = workspace();
        std::fs::create_dir(ws.join("v3")).unwrap();
        std::fs::write(ws.join("v3/clip.mp4"), b"original").unwrap();
        let refused = folders
            .target(&json!({ "save_to": "v3/clip.mp4" }))
            .err()
            .unwrap();
        assert!(
            refused.contains("'v3/clip.mp4' already exists"),
            "{refused}"
        );
        let into_folder = save(
            &folders,
            json!({ "save_to": "v3/", "overwrite": "false" }),
            vec![file("clip.mp4", b"new")],
        )
        .await
        .unwrap();
        assert_eq!(into_folder, ["v3/clip-2.mp4"]);
        assert_eq!(std::fs::read(ws.join("v3/clip.mp4")).unwrap(), b"original");
        assert_eq!(std::fs::read(ws.join("v3/clip-2.mp4")).unwrap(), b"new");

        save(
            &folders,
            json!({ "save_to": "v3/clip.mp4", "overwrite": true }),
            vec![file("clip.mp4", b"new")],
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(ws.join("v3/clip.mp4")).unwrap(), b"new");
        assert!(folders
            .target(&json!({ "save_to": "v3/x.mp4", "overwrite": "maybe" }))
            .is_err());
    }

    #[tokio::test]
    async fn a_file_over_the_limit_is_not_saved() {
        let (_dir, ws, _, folders) = workspace();
        let error = save(
            &folders,
            json!({ "save_to": "big.mp4" }),
            vec![file("big.mp4", &[0; 2048])],
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "'big.mp4' is 2 KB, over the 1 KB limit for saving a file, so it wasn't saved."
        );
        assert!(!ws.join("big.mp4").exists());
        assert!(folders
            .target(&json!({ "save_to": " " }))
            .unwrap()
            .is_none());
    }

    /// A video provider that makes `bytes`.
    struct Makes(Vec<u8>);

    #[async_trait]
    impl crate::llm::video::VideoProvider for Makes {
        async fn generate(
            &self,
            _: &crate::llm::video::VideoRequest,
        ) -> eyre::Result<crate::llm::video::GeneratedVideo> {
            Ok(crate::llm::video::GeneratedVideo {
                data: self.0.clone(),
                media_type: "video/mp4".to_string(),
            })
        }
    }

    #[tokio::test]
    async fn a_generated_video_is_saved_as_well_as_delivered() {
        let (_dir, ws, _, folders) = workspace();
        crate::artifacts::store::install_test_global_store();
        let agent = "saves-generated-video";
        let generating = |folders: SaveFolders| {
            SavesOutput::new(
                super::super::video_gen::VideoGenerationTool::new(
                    std::sync::Arc::new(Makes(b"\0\0\0\x20ftypisom".to_vec())),
                    agent,
                    crate::llm::video::AspectRatio::Landscape,
                    None,
                ),
                folders,
                agent,
            )
        };
        let tool = generating(folders);
        assert!(tool.input_schema()["properties"]["save_to"].is_object());
        assert_eq!(
            tool.reach(&json!({ "prompt": "p" })),
            Some(super::super::Reach::Stays)
        );
        assert_eq!(
            tool.reach(&json!({ "prompt": "p", "save_to": "v3/" })),
            None
        );
        assert_eq!(
            tool.effect(&json!({ "prompt": "p", "save_to": "v3/cut.mp4" })),
            workforce_core::computer::Effect::Write {
                paths: vec![ws.join("v3/cut.mp4")]
            }
        );
        assert!(tool.description().contains("pass `save_to`"));

        for (prompt, saved) in [
            ("a tower bridge flyover", "v3/video.mp4"),
            ("the same, at dusk", "v3/video-2.mp4"),
        ] {
            let made = tool
                .execute(json!({ "prompt": prompt, "save_to": "v3/" }))
                .await
                .unwrap();
            assert!(made.success, "{:?}", made.error);
            assert_eq!(made.output[SAVED_TO_KEY], json!([saved]));
            assert!(made.output[GENERATED_IMAGES_KEY][0]["artifact_id"].is_string());
            assert_eq!(
                std::fs::read(ws.join(saved)).unwrap(),
                b"\0\0\0\x20ftypisom"
            );
        }

        let again = tool
            .execute(json!({ "prompt": "again", "save_to": "v3/video.mp4" }))
            .await
            .unwrap();
        assert!(!again.success);
        assert!(again.error.unwrap().contains("already exists"));

        let late = generating(SaveFolders::new(vec![ws.clone()], || 4))
            .execute(json!({ "prompt": "too long a clip", "save_to": "v3/" }))
            .await
            .unwrap();
        assert!(late.success);
        assert!(late.output[SAVED_TO_KEY].is_null());
        assert!(late.output["save_error"]
            .as_str()
            .unwrap()
            .contains("over the 4 B limit"));
        assert!(late.output["save_error"]
            .as_str()
            .unwrap()
            .contains("still staged"));
        assert!(!ws.join("v3/video-3.mp4").exists());
    }
}
