//! `view_attachment` — load a file already present in the conversation into the
//! agent's view, or save it into the agent's workspace.
//!
//! The agent produced a file (a generated image, a `browser.pdf`/screenshot), or
//! a human posted one, but reading back the channel history only yields text —
//! the bytes never reach the model. This tool resolves an attachment from the
//! current thread (or channel), or a staged artifact by id, downloads it via the
//! channel surface, and stages it in the artifact store. A post-turn render step
//! in the agent runner (see [`workforce_agent::tools::image_view`]) picks up the
//! staged handle and appends it to the conversation as model-visible content,
//! routing it through the same per-type pipeline used for inbound attachments
//! (image → vision, PDF → text/document, audio → transcript, video → timestamped
//! frames + transcript, text/office → extracted text). A video can be re-opened
//! for a closer look: the call's [`FrameSelection`] rides the marker to the
//! render step. With `save_to` the file is written into the agent's own folders
//! instead, to be worked on there.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use eyre::Result;
use serde_json::{json, Value};
use tokio::sync::RwLock;
use tracing::info;

use workforce_agent::attachments::FrameSelection;
use workforce_agent::runner::{
    CURRENT_AGENT_ID, CURRENT_CHANNEL_ID, CURRENT_SESSION_ID, CURRENT_THREAD_ID,
};
use workforce_agent::tools::arguments::named;
use workforce_agent::tools::image_view::{
    stage_for_view, view_pending_note, viewed_image_entry, StagedView, VIEWED_IMAGES_KEY,
};
use workforce_agent::tools::save_to::{
    asks_to_save, with_save_properties, SaveFile, SaveFolders, SaveTarget,
};
use workforce_agent::tools::{Tool, ToolResult};
use workforce_common::channels::{ChannelFile, ChannelMessage, SurfaceRegistry};

use crate::adapters::messaging_routing::{channel_hint_from_input, platform_arg};
use crate::adapters::utils::resolve_staged_file;

const VIEW_ATTACHMENT_TOOL_NAME: &str = "view_attachment";

const NO_FILES: &str = "no files found in this conversation";

/// Read a task-local string, treating empty as absent.
fn task_local(key: &'static tokio::task::LocalKey<String>) -> Option<String> {
    key.try_with(|v| v.clone()).ok().filter(|s| !s.is_empty())
}

/// A file attachment paired with the timestamp of the message it came from,
/// used to order candidates by recency.
struct Candidate {
    ts: f64,
    file: ChannelFile,
}

/// Collect file attachments across `messages`, newest first.
fn collect_files(messages: &[ChannelMessage]) -> Vec<Candidate> {
    let mut files: Vec<Candidate> = messages
        .iter()
        .flat_map(|m| {
            let ts = m.timestamp.parse::<f64>().unwrap_or(0.0);
            m.files.iter().map(move |f| Candidate {
                ts,
                file: f.clone(),
            })
        })
        .collect();
    files.sort_by(|a, b| b.ts.total_cmp(&a.ts));
    files
}

/// Resolve `reference` against the recency-ordered candidates. `None` selects
/// the most recent; a file's own id selects it; a positive integer selects by
/// 1-based recency index; any other string matches a filename (exact then
/// substring, case-insensitive).
fn select<'a>(files: &'a [Candidate], reference: Option<&str>) -> Result<&'a ChannelFile, String> {
    let names = || {
        files
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{}: {}", i + 1, c.file.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let Some(first) = files.first() else {
        return Err(NO_FILES.to_string());
    };
    let Some(reference) = reference.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(&first.file);
    };
    if let Some(c) = files.iter().find(|c| c.file.id == reference) {
        return Ok(&c.file);
    }
    if let Ok(n) = reference.parse::<usize>() {
        if n >= 1 {
            return files
                .get(n - 1)
                .map(|c| &c.file)
                .ok_or_else(|| format!("only {} file(s) available — {}", files.len(), names()));
        }
    }
    let lower = reference.to_lowercase();
    files
        .iter()
        .find(|c| c.file.name.eq_ignore_ascii_case(reference))
        .or_else(|| {
            files
                .iter()
                .find(|c| c.file.name.to_lowercase().contains(&lower))
        })
        .map(|c| &c.file)
        .ok_or_else(|| format!("no file matching '{reference}' — available: {}", names()))
}

/// The file `input` picks from the conversation's `files`.
fn choose<'a>(files: &'a [Candidate], input: &Value) -> Result<&'a ChannelFile, NotFetched> {
    match files.is_empty() {
        true => Err(NotFetched::Nothing),
        false => select(files, input["reference"].as_str()).map_err(NotFetched::Failed),
    }
}

/// Refuse a file of `size` bytes over the limit of a save, before it is
/// downloaded.
fn admit(target: Option<&SaveTarget>, name: &str, size: Option<u64>) -> Result<(), String> {
    target.map_or(Ok(()), |target| target.admits(name, size))
}

/// A file of a conversation that has no channel surface to read it from:
/// the gateway's apps (Desk, the web UI, iOS), whose files the hub keeps.
#[derive(Debug, Clone)]
pub struct ConversationFile {
    /// Where the hub can find it again (an artifact id).
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// When it was posted.
    pub at: chrono::DateTime<chrono::Utc>,
    pub size: Option<u64>,
}

/// The files of the conversation a turn runs in, when it runs on no channel
/// surface. Implemented by the hub over the agent's own sessions and store.
#[async_trait]
pub trait ConversationFiles: Send + Sync {
    /// The files of the conversation the session `session_id` is part of.
    async fn files(&self, session_id: &str) -> Result<Vec<ConversationFile>>;
    /// The bytes of one of them.
    async fn read(&self, session_id: &str, file: &ConversationFile) -> Result<Vec<u8>>;
}

/// A file fetched for a call: what it is called and holds, and where it
/// came from.
struct Fetched {
    name: String,
    mime: String,
    body: Body,
    from: String,
}

/// What a fetched file holds: its bytes, or the artifact it is already
/// staged as, read only to be saved.
enum Body {
    Bytes(Vec<u8>),
    Staged(String),
}

/// Why no file was fetched: there was none to fetch, which is a finding, or
/// fetching failed.
enum NotFetched {
    Nothing,
    Failed(String),
}

impl From<String> for NotFetched {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl NotFetched {
    fn result(self, duration_ms: u64) -> ToolResult {
        match self {
            Self::Nothing => ToolResult::empty(NO_FILES, duration_ms),
            Self::Failed(why) => ToolResult::failure(why, duration_ms),
        }
    }
}

/// Loads a file from the current conversation into the agent's view, or
/// saves it into the agent's workspace.
pub struct ViewAttachmentTool {
    surfaces: Arc<RwLock<SurfaceRegistry>>,
    conversation: Option<Arc<dyn ConversationFiles>>,
    saves: Option<SaveFolders>,
}

impl ViewAttachmentTool {
    pub fn new(surfaces: Arc<RwLock<SurfaceRegistry>>) -> Self {
        Self {
            surfaces,
            conversation: None,
            saves: None,
        }
    }

    /// Reads the files of a conversation on no channel surface from
    /// `files`.
    pub fn with_conversation_files(mut self, files: Arc<dyn ConversationFiles>) -> Self {
        self.conversation = Some(files);
        self
    }

    /// Saves a file into `folders` when a call names `save_to`.
    pub fn with_save_folders(mut self, folders: SaveFolders) -> Self {
        self.saves = Some(folders);
        self
    }

    fn save_target(&self, input: &Value) -> Result<Option<SaveTarget>, String> {
        match &self.saves {
            Some(folders) => folders.target(input),
            None if asks_to_save(input) => {
                Err("this agent has no workspace to save a file into".to_string())
            }
            None => Ok(None),
        }
    }

    /// The file `input` names: a staged artifact by `artifact_id`, else one
    /// of the conversation's, held to `target`'s limit before it is
    /// downloaded.
    async fn fetch(
        &self,
        input: &Value,
        target: Option<&SaveTarget>,
    ) -> Result<Fetched, NotFetched> {
        let explicit_channel = named(input, "channel");
        if let Some(id) = named(input, "artifact_id") {
            return match (named(input, "reference"), explicit_channel) {
                (None, None) => from_artifact(id, target),
                _ => Err(
                    "pass `artifact_id` or a conversation's `reference`/`channel`, not both"
                        .to_string()
                        .into(),
                ),
            };
        }
        // A conversation on no channel surface (the gateway's apps) is read
        // from the files the hub keeps for its session.
        if explicit_channel.is_none() && task_local(&CURRENT_CHANNEL_ID).is_none() {
            if let (Some(files), Some(session)) =
                (self.conversation.as_ref(), task_local(&CURRENT_SESSION_ID))
            {
                return from_session(files.as_ref(), &session, input, target).await;
            }
        }
        // An explicit `channel` reads from another conversation (the bot must
        // be a member); otherwise fall back to the current channel/thread.
        let Some(channel) = explicit_channel
            .map(str::to_string)
            .or_else(|| task_local(&CURRENT_CHANNEL_ID))
        else {
            return Err(
                "view_attachment can only be used inside a conversation, or pass an \
                        explicit `channel` or an `artifact_id`"
                    .to_string()
                    .into(),
            );
        };
        let thread = match explicit_channel {
            // For a foreign channel, only the caller-supplied thread applies —
            // the current thread belongs to a different conversation.
            Some(_) => named(input, "thread_id").map(str::to_string),
            None => task_local(&CURRENT_THREAD_ID),
        };

        let surface = self
            .surfaces
            .read()
            .await
            .resolve(
                platform_arg(input),
                &channel,
                channel_hint_from_input(input),
            )
            .await
            .map_err(|e| e.to_string())?;

        // Cross-channel read guard: a foreign channel may be read only if the
        // requesting USER (not just the bot) is a member of it. No-op for the
        // current conversation.
        crate::adapters::messaging_routing::ensure_channel_read_access(surface.as_ref(), &channel)
            .await?;

        // Deeper lookback than a normal read: a re-read in a long thread may be
        // many messages back from the latest turn.
        const LOOKBACK: usize = 200;
        let messages = match &thread {
            Some(thread) => surface.read_thread(&channel, thread, LOOKBACK).await,
            None => surface.read_messages(&channel, LOOKBACK, None).await,
        }
        .map_err(|e| {
            let hint = match explicit_channel {
                Some(_) => " (is the bot a member of that channel?)",
                None => "",
            };
            format!("failed to read conversation: {e}{hint}")
        })?;

        // Nothing attached at all is a FINDING, not a failed action: the
        // conversation was read successfully and it contains no files. Answering
        // "you didn't attach anything" is then a verified claim, so this must not
        // reach the post-turn "these actions failed, claims may be wrong" notice
        // — that told readers to doubt an answer this very result had confirmed.
        //
        // A reference that matches nothing stays a failure on purpose: there the
        // model asked for a specific file among several, and retrying with a
        // different reference is real recovery. Here there is nothing to retry.
        let files = collect_files(&messages);
        let file = choose(&files, input)?;
        admit(target, &file.name, file.size)?;
        let bytes = surface
            .fetch_file(file)
            .await
            .map_err(|e| format!("failed to download file: {e}"))?;
        Ok(Fetched {
            name: file.name.clone(),
            mime: file.mime_type.clone(),
            body: Body::Bytes(bytes),
            from: format!("channel {channel}"),
        })
    }
}

/// The staged artifact `id` of the agent the turn runs for, held to the
/// turn's session and user and to `target`'s limit, and read only when its
/// record doesn't say what it is.
fn from_artifact(id: &str, target: Option<&SaveTarget>) -> Result<Fetched, NotFetched> {
    use workforce_agent::artifacts::{global_store, session_scoped_metadata, ArtifactId};
    let agent = turn_agent(id)?;
    let unreadable = |e: eyre::Report| format!("could not read artifact {id}: {e}");
    let store = global_store().ok_or_else(|| unreadable(eyre::eyre!("no artifact store")))?;
    let parsed = ArtifactId::parse(id).map_err(unreadable)?;
    let descriptor =
        session_scoped_metadata(store.as_ref(), &agent, &parsed).map_err(unreadable)?;
    if let Some(target) = target {
        let name = descriptor.as_ref().and_then(|d| d.filename.as_deref());
        let size = store.body_size(&agent, &parsed).map_err(unreadable)?;
        target.admits(name.unwrap_or(id), size)?;
    }
    let (name, mime) = match descriptor.and_then(|d| d.filename.zip(d.media_type)) {
        Some(known) => known,
        None => resolve_staged_file(&agent, id)
            .map(|staged| (staged.filename, staged.mime))
            .map_err(unreadable)?,
    };
    Ok(Fetched {
        name,
        mime,
        body: Body::Staged(id.to_string()),
        from: format!("artifact {id}"),
    })
}

/// The agent the turn runs for, which owns the artifact `id`.
fn turn_agent(id: &str) -> Result<String, String> {
    task_local(&CURRENT_AGENT_ID)
        .ok_or_else(|| format!("no agent context for this call; cannot read artifact {id}"))
}

/// The bytes of the staged artifact `id` of the agent the turn runs for.
fn read_artifact(id: &str) -> Result<Vec<u8>, String> {
    resolve_staged_file(&turn_agent(id)?, id)
        .map(|staged| staged.bytes)
        .map_err(|e| format!("could not read artifact {id}: {e}"))
}

/// A file of the session `session_id`'s conversation, which runs on no
/// channel surface.
async fn from_session(
    files: &dyn ConversationFiles,
    session_id: &str,
    input: &Value,
    target: Option<&SaveTarget>,
) -> Result<Fetched, NotFetched> {
    let listed = files
        .files(session_id)
        .await
        .map_err(|e| format!("failed to read conversation: {e}"))?;
    let mut candidates: Vec<Candidate> = listed
        .iter()
        .map(|f| Candidate {
            ts: f.at.timestamp_millis() as f64 / 1000.0,
            file: ChannelFile {
                id: f.id.clone(),
                name: f.name.clone(),
                mime_type: f.mime_type.clone(),
                url: None,
                size: f.size,
            },
        })
        .collect();
    candidates.sort_by(|a, b| b.ts.total_cmp(&a.ts));
    let chosen = choose(&candidates, input)?;
    let file = listed
        .iter()
        .find(|f| f.id == chosen.id)
        .ok_or_else(|| "that file is gone".to_string())?;
    admit(target, &file.name, file.size)?;
    let bytes = files
        .read(session_id, file)
        .await
        .map_err(|e| format!("failed to read file: {e}"))?;
    Ok(Fetched {
        name: file.name.clone(),
        mime: file.mime_type.clone(),
        body: Body::Bytes(bytes),
        from: format!("session {session_id}"),
    })
}

/// Stage `file` for the model's view, narrowed to `selection` should it be
/// a video.
fn view(file: Fetched, selection: Option<FrameSelection>) -> Result<Value, String> {
    let Fetched {
        name,
        mime,
        body,
        from,
    } = file;
    let staged = match body {
        Body::Staged(artifact_id) => StagedView {
            marker: Value::Array(vec![viewed_image_entry(&artifact_id, &mime, &name)]),
            artifact_id,
        },
        Body::Bytes(bytes) => stage_for_view(VIEW_ATTACHMENT_TOOL_NAME, bytes, &mime, &name)?,
    };
    let staged = match &selection {
        Some(selection) => staged.selecting(selection),
        None => staged,
    };
    info!(file = %name, from = %from, "Staged conversation file for viewing");
    Ok(json!({
        VIEWED_IMAGES_KEY: staged.marker,
        "note": view_pending_note(&name),
    }))
}

/// Write `file` where `target` says, in the agent's own folders.
async fn save(file: Fetched, target: SaveTarget) -> Result<Value, String> {
    let Fetched {
        name, body, from, ..
    } = file;
    let bytes = match body {
        Body::Bytes(bytes) => bytes,
        Body::Staged(id) => read_artifact(&id)?,
    };
    let size = bytes.len();
    let saved = target
        .save(vec![SaveFile {
            name: name.clone(),
            bytes,
        }])
        .await?;
    info!(file = %name, from = %from, saved = ?saved, "Saved a file into the workspace");
    Ok(json!({
        "saved_to": saved,
        "filename": name,
        "bytes": size,
        "note": format!(
            "Saved `{name}` into your workspace at {}. Work on it there; to look at it, call \
             view_attachment again without `save_to`.",
            saved.join(", ")
        ),
    }))
}

#[async_trait]
impl Tool for ViewAttachmentTool {
    fn name(&self) -> &str {
        VIEW_ATTACHMENT_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Look at a file posted in a conversation — an image, PDF, spreadsheet, text/code file, or \
         audio/video — or save it into your workspace. Use this whenever you need a file's \
         contents, because attachments are NOT visible in your text history (this includes files \
         you created, e.g. a generated image or a browser.pdf, and files shared earlier that have \
         since dropped out of your context). It downloads the file with the workspace's own \
         authentication — you do NOT need a personal OAuth token, and Slack files are reachable, \
         not 'behind auth'. Defaults to the most recent file in the current conversation; pass \
         `reference` to pick by filename, a file's id as you were told it, or 1-based recency \
         index, or `artifact_id` for a staged \
         artifact (a generate_video, compose_video, generate_image or trim_video result). Pass \
         `channel` to read a file from a DIFFERENT channel that YOU are a member of. To EDIT a \
         file or use it in your workspace (Remotion, ffmpeg, a coding session) — a generated or \
         composed video, a file someone posted — pass `save_to`: the file is saved there instead \
         of shown. Never stand other content (stills, placeholders) in for a file you were asked \
         to work on. It appears in your view on your next step; spreadsheets/CSVs are also \
         re-staged as queryable for data.query, PDFs are read as text, audio transcribed, and \
         videos shown as timestamped still frames (plus the transcript of their audio). Asked \
         about a moment or a detail of a video, open it again for a closer look instead of \
         answering from what you saw before: `from`/`to` sample a time range, `at` takes exact \
         timestamps, `frames` sets how many, `detail` enlarges a few frames so small things are \
         legible. A closer look shows frames only; for what is said, open the video without \
         these."
    }

    fn input_schema(&self) -> Value {
        with_save_properties(
            json!({
                "type": "object",
                "properties": {
                    "reference": {
                        "type": "string",
                        "description": "Which file to view: a filename, a file's id as you \
                                        were told it, or a 1-based recency index (1 = most \
                                        recent). Omit for the most recent file."
                    },
                    "artifact_id": {
                        "type": "string",
                        "description": "Artifact id (art_…) of a staged file to view or save \
                                        instead of a conversation's: a generate_video, \
                                        compose_video, generate_image or trim_video result's."
                    },
                    "channel": {
                        "type": "string",
                        "description": "Optional channel id to look in instead of the current \
                                        conversation — use this to fetch a file posted in another \
                                        channel that the requesting user is a member of (their \
                                        access is verified)."
                    },
                    "thread_id": {
                        "type": "string",
                        "description": "Optional thread timestamp to scope the search to one \
                                        thread within `channel`. Only honoured together with \
                                        `channel`."
                    },
                    "from": {
                        "type": ["string", "number"],
                        "description": "Video only: start of the time range to sample, in \
                                        seconds (`13.5`) or `m:ss` (`0:13.5`). Defaults to the \
                                        start."
                    },
                    "to": {
                        "type": ["string", "number"],
                        "description": "Video only: end of the time range to sample. Defaults \
                                        to the end."
                    },
                    "at": {
                        "type": ["array", "string", "number"],
                        "items": { "type": ["string", "number"] },
                        "description": "Video only: exact timestamps to show one frame each of, \
                                        instead of a sampled range."
                    },
                    "frames": {
                        "type": ["integer", "string"],
                        "description": "Video only: how many frames to sample from the range, \
                                        up to the configured maximum."
                    },
                    "detail": {
                        "type": ["boolean", "string"],
                        "description": "Video only: larger frames, for a few timestamps or a \
                                        short range."
                    }
                },
                "required": []
            }),
            "the file",
        )
    }

    /// A save writes into the agent's folders, held as `filesystem.write`
    /// is.
    fn reach(&self, input: &Value) -> Option<workforce_agent::tools::Reach> {
        (!asks_to_save(input)).then_some(workforce_agent::tools::Reach::Reads)
    }

    fn effect(&self, input: &Value) -> workforce_agent::tools::CallEffect {
        match (&self.saves, asks_to_save(input)) {
            (Some(folders), true) => folders.write_effect(input),
            _ => workforce_agent::tools::CallEffect::Unknown,
        }
    }

    /// An attachment is what someone else sent or made.
    fn reads_outside_content(&self) -> bool {
        true
    }

    /// "No files found" is its own word: it read nothing.
    fn says_when_it_found_nothing(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = Instant::now();
        let elapsed = || start.elapsed().as_millis() as u64;

        let selection = match FrameSelection::from_tool_input(&input) {
            Ok(selection) => selection,
            Err(msg) => return Ok(ToolResult::failure(msg, elapsed())),
        };
        let target = match (self.save_target(&input), &selection) {
            (Ok(Some(_)), Some(_)) => {
                return Ok(ToolResult::failure(
                    "`from`, `to`, `at`, `frames` and `detail` pick what to look at; a save \
                     takes the whole file, so pass `save_to` without them.",
                    elapsed(),
                ))
            }
            (Ok(target), _) => target,
            (Err(msg), _) => return Ok(ToolResult::failure(msg, elapsed())),
        };
        let file = match self.fetch(&input, target.as_ref()).await {
            Ok(file) => file,
            Err(why) => return Ok(why.result(elapsed())),
        };
        let outcome = match target {
            Some(target) => save(file, target).await,
            None => view(file, selection),
        };
        Ok(ToolResult::timed(outcome, start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(ts: &str, files: Vec<ChannelFile>) -> ChannelMessage {
        ChannelMessage {
            channel: "C1".into(),
            message_id: ts.into(),
            user: "U1".into(),
            user_name: None,
            channel_name: None,
            text: String::new(),
            timestamp: ts.into(),
            thread_id: None,
            files,
            bot_id: None,
            outside: false,
        }
    }

    fn image(name: &str) -> ChannelFile {
        ChannelFile {
            id: name.into(),
            name: name.into(),
            mime_type: "image/png".into(),
            url: Some(format!("https://files.slack.com/{name}")),
            size: Some(10),
        }
    }

    fn doc(name: &str) -> ChannelFile {
        ChannelFile {
            mime_type: "application/pdf".into(),
            ..image(name)
        }
    }

    #[test]
    fn collect_files_orders_newest_first_and_includes_non_images() {
        let messages = vec![
            msg("100.0", vec![image("old.png"), doc("notes.pdf")]),
            msg("300.0", vec![image("new.png")]),
            msg("200.0", vec![doc("mid.pdf")]),
        ];
        let files = collect_files(&messages);
        let names: Vec<&str> = files.iter().map(|c| c.file.name.as_str()).collect();
        assert_eq!(names, vec!["new.png", "mid.pdf", "old.png", "notes.pdf"]);
    }

    #[test]
    fn select_defaults_to_most_recent() {
        let messages = vec![
            msg("100.0", vec![image("old.png")]),
            msg("200.0", vec![doc("new.pdf")]),
        ];
        let files = collect_files(&messages);
        assert_eq!(select(&files, None).unwrap().name, "new.pdf");
    }

    #[test]
    fn select_by_recency_index_is_one_based() {
        let messages = vec![
            msg("100.0", vec![image("old.png")]),
            msg("200.0", vec![image("new.png")]),
        ];
        let files = collect_files(&messages);
        assert_eq!(select(&files, Some("1")).unwrap().name, "new.png");
        assert_eq!(select(&files, Some("2")).unwrap().name, "old.png");
        assert!(select(&files, Some("3")).is_err());
    }

    #[test]
    fn select_by_filename_matches_exact_then_substring() {
        let messages = vec![msg("200.0", vec![doc("report-final.pdf")])];
        let files = collect_files(&messages);
        assert_eq!(
            select(&files, Some("REPORT-FINAL.PDF")).unwrap().name,
            "report-final.pdf"
        );
        assert_eq!(
            select(&files, Some("report")).unwrap().name,
            "report-final.pdf"
        );
        assert!(select(&files, Some("missing")).is_err());
    }

    #[test]
    fn a_closer_look_the_tool_reads_also_passes_argument_validation() {
        let schema =
            ViewAttachmentTool::new(Arc::new(RwLock::new(SurfaceRegistry::new()))).input_schema();
        let check = |input: &serde_json::Value| {
            workforce_agent::tools::arguments::check_arguments(&schema, input)
                .expect("the schema compiles")
        };
        for input in [
            serde_json::json!({ "from": 10, "to": "0:16", "frames": 6 }),
            serde_json::json!({ "from": 90.5, "to": "0:01:31" }),
            serde_json::json!({ "at": [13.5, "0:14"], "detail": true }),
            serde_json::json!({ "at": "0:14", "detail": "true" }),
            serde_json::json!({ "at": 14, "frames": null }),
            serde_json::json!({ "frames": "4" }),
            serde_json::json!({ "frames": 4.0 }),
        ] {
            let report = check(&input);
            assert_eq!(report.problems, [], "{input}");
            assert!(report.unknown_keys.is_empty(), "{input}");
            assert!(FrameSelection::from_tool_input(&input).is_ok(), "{input}");
        }
        for input in [
            serde_json::json!({ "from": true }),
            serde_json::json!({ "at": [[13]] }),
            serde_json::json!({ "frames": 1.5 }),
            serde_json::json!({ "detail": 1 }),
        ] {
            assert!(!check(&input).problems.is_empty(), "{input}");
            assert!(FrameSelection::from_tool_input(&input).is_err(), "{input}");
        }
    }

    #[test]
    fn select_by_id_picks_that_file_among_files_of_one_name() {
        let messages = vec![
            msg(
                "100.0",
                vec![ChannelFile {
                    id: "F1".into(),
                    ..image("image.png")
                }],
            ),
            msg(
                "200.0",
                vec![ChannelFile {
                    id: "F2".into(),
                    ..image("image.png")
                }],
            ),
        ];
        let files = collect_files(&messages);
        assert_eq!(select(&files, Some("F1")).unwrap().id, "F1");
        assert_eq!(select(&files, Some("image.png")).unwrap().id, "F2");
    }

    #[test]
    fn select_errors_when_no_files() {
        assert!(select(&[], None).is_err());
    }

    /// A conversation's files as the hub would list them, and which were
    /// read.
    struct Kept {
        files: Vec<ConversationFile>,
        read: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl ConversationFiles for Kept {
        async fn files(&self, _session_id: &str) -> Result<Vec<ConversationFile>> {
            Ok(self.files.clone())
        }
        async fn read(&self, session_id: &str, file: &ConversationFile) -> Result<Vec<u8>> {
            self.read
                .lock()
                .unwrap()
                .push((session_id.to_string(), file.id.clone()));
            Ok(b"%PDF-1.7".to_vec())
        }
    }

    fn kept(id: &str, name: &str, minutes_ago: i64) -> ConversationFile {
        ConversationFile {
            id: id.into(),
            name: name.into(),
            mime_type: "application/pdf".into(),
            at: chrono::Utc::now() - chrono::Duration::minutes(minutes_ago),
            size: Some(8),
        }
    }

    /// On no channel surface (a Desk DM), the tool reads the session's
    /// files from the hub instead of failing for want of a channel.
    #[tokio::test]
    async fn a_conversation_on_no_channel_reads_its_files_from_the_hub() {
        let files = Arc::new(Kept {
            files: vec![kept("art_old", "q2.pdf", 30), kept("art_new", "q3.pdf", 1)],
            read: Default::default(),
        });
        let tool = ViewAttachmentTool::new(Arc::new(RwLock::new(SurfaceRegistry::new())))
            .with_conversation_files(files.clone());
        let result = CURRENT_SESSION_ID
            .scope("session-1".to_string(), async {
                tool.execute(serde_json::json!({ "reference": "q2" })).await
            })
            .await
            .unwrap();
        assert_eq!(
            files.read.lock().unwrap().as_slice(),
            [("session-1".to_string(), "art_old".to_string())]
        );
        // Staging needs the hub's store and an agent, which this test has
        // neither of.
        assert!(!result.success, "{result:?}");
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("stage"),
            "{result:?}"
        );

        let empty = ViewAttachmentTool::new(Arc::new(RwLock::new(SurfaceRegistry::new())))
            .with_conversation_files(Arc::new(Kept {
                files: Vec::new(),
                read: Default::default(),
            }));
        let result = CURRENT_SESSION_ID
            .scope("session-1".to_string(), async {
                empty.execute(serde_json::json!({})).await
            })
            .await
            .unwrap();
        assert!(
            format!("{result:?}").contains("no files found"),
            "{result:?}"
        );
    }

    /// A workspace with a folder beside it, and the tool reading `files`
    /// saving into it.
    fn saving(files: Arc<Kept>) -> (tempfile::TempDir, std::path::PathBuf, ViewAttachmentTool) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(dir.path().join("beside")).unwrap();
        let tool = ViewAttachmentTool::new(Arc::new(RwLock::new(SurfaceRegistry::new())))
            .with_conversation_files(files)
            .with_save_folders(SaveFolders::new(vec![ws.clone()], || 1024));
        (dir, ws, tool)
    }

    fn quarter_reports() -> Arc<Kept> {
        Arc::new(Kept {
            files: vec![kept("art_old", "q2.pdf", 30), kept("art_new", "q3.pdf", 1)],
            read: Default::default(),
        })
    }

    async fn in_session(tool: &ViewAttachmentTool, input: serde_json::Value) -> ToolResult {
        CURRENT_SESSION_ID
            .scope("session-1".to_string(), tool.execute(input))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_conversation_file_is_saved_into_the_workspace_instead_of_viewed() {
        let files = quarter_reports();
        let (_dir, ws, tool) = saving(Arc::clone(&files));
        assert_eq!(
            tool.effect(&json!({ "save_to": "reports/q2.pdf" })),
            workforce_agent::tools::CallEffect::Write {
                paths: vec![ws.join("reports/q2.pdf")]
            }
        );
        let closer = in_session(&tool, json!({ "save_to": "reports/", "at": 3 })).await;
        assert!(closer
            .error
            .as_deref()
            .unwrap()
            .contains("takes the whole file"));
        assert!(files.read.lock().unwrap().is_empty());

        let saved = in_session(&tool, json!({ "reference": "q2", "save_to": "reports/" })).await;
        assert!(saved.success, "{saved:?}");
        assert_eq!(saved.output["saved_to"], json!(["reports/q2.pdf"]));
        assert!(saved.output[VIEWED_IMAGES_KEY].is_null());
        assert_eq!(
            std::fs::read(ws.join("reports/q2.pdf")).unwrap(),
            b"%PDF-1.7"
        );

        let again = in_session(&tool, json!({ "reference": "q2", "save_to": "reports/" })).await;
        assert_eq!(
            again.output["saved_to"],
            json!(["reports/q2-2.pdf"]),
            "{again:?}"
        );
        std::fs::write(ws.join("reports/q2.pdf"), b"edited").unwrap();
        let kept = in_session(&tool, json!({ "save_to": "reports/q2.pdf" })).await;
        assert!(!kept.success);
        assert_eq!(std::fs::read(ws.join("reports/q2.pdf")).unwrap(), b"edited");
        let replaced = in_session(
            &tool,
            json!({ "reference": "q2", "save_to": "reports/q2.pdf", "overwrite": true }),
        )
        .await;
        assert!(replaced.success, "{replaced:?}");
        assert_eq!(
            std::fs::read(ws.join("reports/q2.pdf")).unwrap(),
            b"%PDF-1.7"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_outside_the_workspace_is_refused_before_anything_is_read() {
        let files = quarter_reports();
        let (dir, ws, tool) = saving(Arc::clone(&files));
        let beside = dir.path().canonicalize().unwrap().join("beside");
        std::os::unix::fs::symlink(&beside, ws.join("away")).unwrap();
        for save_to in [
            "../beside/q3.pdf".to_string(),
            beside.join("q3.pdf").display().to_string(),
            "away/q3.pdf".to_string(),
        ] {
            let refused = in_session(&tool, json!({ "save_to": save_to })).await;
            assert!(
                refused
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("outside the allowed directories"),
                "{save_to}: {refused:?}"
            );
        }
        assert!(files.read.lock().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(&beside).unwrap().count(), 0);

        let unsaving = ViewAttachmentTool::new(Arc::new(RwLock::new(SurfaceRegistry::new())))
            .with_conversation_files(files);
        let nowhere = in_session(&unsaving, json!({ "save_to": "q3.pdf" })).await;
        assert!(nowhere
            .error
            .as_deref()
            .unwrap()
            .contains("no workspace to save a file into"));
    }

    #[tokio::test]
    async fn a_staged_artifact_is_saved_and_viewed_by_its_id() {
        use workforce_agent::artifacts::{
            global_store, ArtifactBody, ArtifactDescriptor, ContentType,
        };
        let agent = crate::adapters::test_support::fresh_agent_id("view-artifact");
        let video = b"\0\0\0\x20ftypisom".to_vec();
        let id = global_store()
            .unwrap()
            .write(
                &agent,
                ArtifactDescriptor::from_context(
                    "compose_video",
                    ContentType::OctetStream,
                    agent.clone(),
                )
                .with_file_meta("presentation.mp4", "video/mp4"),
                ArtifactBody::Bytes(video.clone()),
            )
            .unwrap()
            .id;
        let (_dir, ws, tool) = saving(quarter_reports());
        let as_agent = |input| CURRENT_AGENT_ID.scope(agent.clone(), tool.execute(input));

        let saved = as_agent(json!({ "artifact_id": id.as_str(), "save_to": "v3/" }))
            .await
            .unwrap();
        assert!(saved.success, "{saved:?}");
        assert_eq!(saved.output["saved_to"], json!(["v3/presentation.mp4"]));
        assert_eq!(
            std::fs::read(ws.join("v3/presentation.mp4")).unwrap(),
            video
        );

        let viewed = as_agent(json!({ "artifact_id": id.as_str() }))
            .await
            .unwrap();
        assert!(viewed.success, "{viewed:?}");
        assert_eq!(
            viewed.output[VIEWED_IMAGES_KEY],
            json!([{ "artifact_id": id.as_str(), "media_type": "video/mp4", "filename": "presentation.mp4" }])
        );

        let bare = global_store()
            .unwrap()
            .write(
                &agent,
                ArtifactDescriptor::from_context(
                    "trim_video",
                    ContentType::OctetStream,
                    agent.clone(),
                ),
                ArtifactBody::Bytes(b"\0\0\0\x20ftypisom\0\0".to_vec()),
            )
            .unwrap()
            .id;
        let sniffed = as_agent(json!({ "artifact_id": bare.as_str() }))
            .await
            .unwrap();
        assert_eq!(
            sniffed.output[VIEWED_IMAGES_KEY],
            json!([{ "artifact_id": bare.as_str(), "media_type": "video/mp4", "filename": "file.mp4" }])
        );

        let elsewhere = global_store()
            .unwrap()
            .write(
                &agent,
                ArtifactDescriptor {
                    session_id: Some("another-conversation".to_string()),
                    ..ArtifactDescriptor::from_context(
                        "compose_video",
                        ContentType::OctetStream,
                        agent.clone(),
                    )
                    .with_file_meta("theirs.mp4", "video/mp4")
                },
                ArtifactBody::Bytes(video.clone()),
            )
            .unwrap()
            .id;
        for input in [
            json!({ "artifact_id": elsewhere.as_str() }),
            json!({ "artifact_id": elsewhere.as_str(), "save_to": "theirs.mp4" }),
        ] {
            let refused = CURRENT_SESSION_ID
                .scope("this-conversation".to_string(), as_agent(input))
                .await
                .unwrap();
            assert!(
                refused.error.as_deref().unwrap().contains("not found"),
                "{refused:?}"
            );
        }
        assert!(!ws.join("theirs.mp4").exists());

        let both = as_agent(json!({ "artifact_id": id.as_str(), "reference": "q2" }))
            .await
            .unwrap();
        assert!(!both.success);

        let big = global_store()
            .unwrap()
            .write(
                &agent,
                ArtifactDescriptor::from_context(
                    "compose_video",
                    ContentType::OctetStream,
                    agent.clone(),
                )
                .with_file_meta("long-cut.mp4", "video/mp4"),
                ArtifactBody::Bytes(vec![0; 2048]),
            )
            .unwrap()
            .id;
        let refused = as_agent(json!({ "artifact_id": big.as_str(), "save_to": "big.mp4" }))
            .await
            .unwrap();
        assert_eq!(
            refused.error.as_deref(),
            Some("'long-cut.mp4' is 2 KB, over the 1 KB limit for saving a file, so it wasn't saved.")
        );
        assert!(!ws.join("big.mp4").exists());
    }

    #[test]
    fn a_save_is_held_as_a_write_and_a_view_only_reads() {
        let tool = ViewAttachmentTool::new(Arc::new(RwLock::new(SurfaceRegistry::new())));
        assert_eq!(tool.reach(&json!({ "save_to": "v3/" })), None);
        assert_eq!(
            tool.effect(&json!({ "save_to": "v3/" })),
            workforce_agent::tools::CallEffect::Unknown
        );
        assert_eq!(
            tool.reach(&json!({ "reference": "1" })),
            Some(workforce_agent::tools::Reach::Reads)
        );
        let schema = tool.input_schema();
        for key in ["artifact_id", "save_to", "overwrite"] {
            assert!(schema["properties"][key].is_object(), "{key}");
        }
    }
}
