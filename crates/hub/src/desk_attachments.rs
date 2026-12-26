//! Files in conversations on the gateway's apps, Desk first: what agents
//! deliver into them and what people upload to them.
//!
//! - **Download**: `GET /api/agents/{id}/attachments/{artifact}` serves a
//!   file of a conversation the caller may see, by artifact id, with Range
//!   for seeking. The artifact must belong to a session the caller is
//!   allowed to read (its owner, or the hub's admin), or have been made by a
//!   run for the caller.
//! - **Upload**: `POST /api/agents/{id}/attachments?channel=desk` stages one
//!   file (multipart, or the raw body with `?filename=`) for the caller's
//!   conversation with that agent, its type sniffed from its bytes and its
//!   size capped by `[desk] attachment_max_mb`. The id it answers with goes
//!   on the person's next chat message as `attachments[].artifact_id`.
//! - **History**: in a Desk DM or room session (and with `[desk]` on), each
//!   delivered or uploaded file is kept by artifact in the desk store; when
//!   a turn ends its files go on its answer and the person's on the message
//!   that carried them (see [`bind_turn`]), and a DM's history reads them
//!   back (see [`with_attachments`]). Such a file is kept for
//!   `[desk] attachment_retention_days`.
//! - **On the message**: whether or not the desk is on, the files a live
//!   Desk turn delivered ride in its answer's Desk mark, and a file
//!   delivered outside a turn is a message of its own carrying it, so a
//!   Desk that missed them live drains them with the conversation. So do
//!   the person's, in the mark of the message that carried them (see
//!   [`carried`]); a message saved before that, or a file its mark couldn't
//!   carry, is held only in its own `attachments` while it is in the
//!   session's live messages (see [`described`]).

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{FromRequest, Multipart, Path as UrlPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use tracing::{debug, info, warn};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use workforce_agent::artifacts::{
    global_store, ArtifactDescriptor, ArtifactId, ArtifactStore, ContentType, ATTACHMENT_TTL,
};
use workforce_agent::attachments::SESSION_UPLOAD_PRODUCER;
use workforce_agent::tools::chart::CHART_SPEC_MEDIA_TYPE;
use workforce_agent::tools::image_gen::GeneratedImageRef;
use workforce_common::channels::desk::DeskFile;
use workforce_common::channels::{is_conversational, is_desk_conversation, DESK_CHANNEL};
use workforce_common::session::{MessageRole, Session, SessionAttachment, SessionStore};
use workforce_desk::attachments::Origin;
use workforce_gateway_client::protocol::Attachment;

use crate::gateway::{resolve_caller_context, AgentViewer, CallerContext, GatewayState};
use crate::session_handlers::{
    lookup_owned_session, spool_to_disk, SessionAccess, SpoolError, SpooledUpload,
};

/// The producer a file an agent sends into a Desk conversation is staged as.
const DELIVERY_PRODUCER: &str = "desk.delivery";

/// What a conversation's files may be and how long they are kept.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// The largest upload, in bytes.
    pub max_bytes: u64,
    /// How long a file in a Desk conversation is kept.
    pub retention: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self::from(&workforce_common::settings::DeskConfig::default())
    }
}

impl From<&workforce_common::settings::DeskConfig> for Limits {
    fn from(desk: &workforce_common::settings::DeskConfig) -> Self {
        Self {
            max_bytes: desk.attachment_max_mb.max(1).saturating_mul(1024 * 1024),
            retention: Duration::from_secs(
                desk.attachment_retention_days
                    .max(1)
                    .saturating_mul(24 * 3600),
            ),
        }
    }
}

static LIMITS: parking_lot::RwLock<Option<Limits>> = parking_lot::RwLock::new(None);

/// Takes the limits from `[desk]`; until it is called the defaults hold.
pub fn configure(desk: &workforce_common::settings::DeskConfig) {
    *LIMITS.write() = Some(Limits::from(desk));
}

pub(crate) fn limits() -> Limits {
    LIMITS.read().unwrap_or_default()
}

// ── What a file is ───────────────────────────────────────────────────────

/// Width and height of a PNG, GIF, JPEG or WebP from its first bytes.
pub(crate) fn image_size(head: &[u8]) -> Option<(u32, u32)> {
    let be16 = |b: &[u8], i: usize| -> Option<u32> {
        Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32)
    };
    let le16 = |b: &[u8], i: usize| -> Option<u32> {
        Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32)
    };
    let le24 = |b: &[u8], i: usize| -> Option<u32> {
        Some(u32::from_le_bytes([
            *b.get(i)?,
            *b.get(i + 1)?,
            *b.get(i + 2)?,
            0,
        ]))
    };
    let be32 = |b: &[u8], i: usize| -> Option<u32> {
        Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
    };
    let size = match head {
        [0x89, b'P', b'N', b'G', ..] if head.get(12..16) == Some(b"IHDR") => {
            (be32(head, 16)?, be32(head, 20)?)
        }
        [b'G', b'I', b'F', b'8', ..] => (le16(head, 6)?, le16(head, 8)?),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => {
            match head.get(12..16)? {
                b"VP8 " => (le16(head, 26)? & 0x3fff, le16(head, 28)? & 0x3fff),
                b"VP8L" => {
                    let bits = u32::from_le_bytes(head.get(21..25)?.try_into().ok()?);
                    ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
                }
                b"VP8X" => (le24(head, 24)? + 1, le24(head, 27)? + 1),
                _ => return None,
            }
        }
        [0xFF, 0xD8, ..] => {
            let mut i = 2;
            loop {
                while *head.get(i)? != 0xFF {
                    i += 1;
                }
                while *head.get(i)? == 0xFF {
                    i += 1;
                }
                let marker = *head.get(i)?;
                i += 1;
                if matches!(marker, 0xD8 | 0x01 | 0xD0..=0xD7) {
                    continue;
                }
                let length = be16(head, i)? as usize;
                if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                    break (be16(head, i + 5)?, be16(head, i + 3)?);
                }
                if length < 2 {
                    return None;
                }
                i += length;
            }
        }
        _ => return None,
    };
    (size.0 > 0 && size.1 > 0).then_some(size)
}

/// Whether `head` reads as text: UTF-8 (a character cut off at its end
/// allowed) with no NUL.
fn looks_like_text(head: &[u8]) -> bool {
    if head.is_empty() || head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() && head.len() - e.valid_up_to() < 4,
    }
}

/// The media type of an upload from its first bytes, its name only
/// refining what the bytes leave open (which zip, which text). What the
/// client said it was is never asked.
pub(crate) fn sniff_upload(head: &[u8], filename: &str) -> String {
    let named = mime_guess::from_path(filename)
        .first()
        .map(|m| m.essence_str().to_string());
    let named_as = |accept: &dyn Fn(&str) -> bool, otherwise: &str| -> String {
        named
            .clone()
            .filter(|n| accept(n))
            .unwrap_or_else(|| otherwise.to_string())
    };
    match workforce_skills::adapters::utils::sniff_mime(head) {
        Some("application/zip") => named_as(
            &|n| {
                n.starts_with("application/vnd.openxmlformats")
                    || n.starts_with("application/vnd.oasis")
                    || n == "application/epub+zip"
            },
            "application/zip",
        ),
        Some(sniffed) => sniffed.to_string(),
        None if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) => named_as(
            &|n| n.starts_with("application/vnd.ms-") || n == "application/msword",
            "application/octet-stream",
        ),
        None if looks_like_text(head) => named_as(
            &|n| {
                n.starts_with("text/")
                    || workforce_common::session::is_text_like_mime(n)
                    || n == "image/svg+xml"
            },
            "text/plain",
        ),
        None => "application/octet-stream".to_string(),
    }
}

/// What is cheap to know about a staged file.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Described {
    pub size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// How much of an image is read for its size: a JPEG's frame header may
/// sit behind a large EXIF block.
const IMAGE_HEAD: usize = 1024 * 1024;

impl Described {
    /// What `bytes` of `media_type` are: their size, and an image's pixels.
    fn of(bytes: &[u8], media_type: &str) -> Self {
        Self::sized(bytes.len() as u64, media_type, || {
            Some(bytes[..bytes.len().min(IMAGE_HEAD)].to_vec())
        })
    }

    /// `size` bytes of `media_type`, an image's pixels read from `head`.
    fn sized(size: u64, media_type: &str, head: impl FnOnce() -> Option<Vec<u8>>) -> Self {
        let (width, height) = media_type
            .starts_with("image/")
            .then(head)
            .flatten()
            .as_deref()
            .and_then(image_size)
            .map_or((None, None), |(w, h)| (Some(w), Some(h)));
        Self {
            size,
            width,
            height,
        }
    }
}

/// The size of the file `id` in `agent`'s store, and an image's pixels. A
/// store that keeps no files says its size, and pixels aren't worth the
/// download: a reader lays an image out without them until it has it.
pub(crate) fn describe(
    store: &dyn ArtifactStore,
    agent: &str,
    id: &ArtifactId,
    media_type: &str,
) -> Described {
    let Some(path) = store.body_file_path(agent, id).ok().flatten() else {
        let size = store.body_size(agent, id).unwrap_or_else(|e| {
            warn!(error = %e, artifact_id = %id.as_str(), "asking a file's size of its store failed");
            None
        });
        return Described {
            size: size.unwrap_or(0),
            ..Described::default()
        };
    };
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    Described::sized(size, media_type, || read_head(&path, IMAGE_HEAD))
}

fn read_head(path: &Path, max: usize) -> Option<Vec<u8>> {
    let mut head = Vec::with_capacity(max.min(64 * 1024));
    std::fs::File::open(path)
        .ok()?
        .take(max as u64)
        .read_to_end(&mut head)
        .ok()?;
    Some(head)
}

/// The width of a PDF thumbnail's longer side.
const THUMBNAIL_PX: &str = "480";

/// The longest a PDF's first page may take to render.
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(30);

/// How many PDFs render at once.
static THUMBNAILS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// The first page of a PDF as a PNG, by the `pdftoppm` the hub already
/// renders PDFs with, a few at a time and killed if it takes too long;
/// `None` when it is not installed or the PDF won't render.
async fn pdf_thumbnail(pdf: &Path) -> Option<Vec<u8>> {
    let _turn = THUMBNAILS.acquire().await.ok()?;
    let dir = tempfile::TempDir::new().ok()?;
    let mut render = tokio::process::Command::new("pdftoppm")
        .args(["-png", "-singlefile", "-f", "1", "-l", "1", "-scale-to"])
        .arg(THUMBNAIL_PX)
        .arg(pdf)
        .arg(dir.path().join("thumb"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let status = tokio::time::timeout(THUMBNAIL_TIMEOUT, render.wait())
        .await
        .inspect_err(|_| debug!("a PDF's first page took too long to render"))
        .ok()?
        .ok()?;
    if !status.success() {
        return None;
    }
    tokio::fs::read(dir.path().join("thumb.png")).await.ok()
}

// ── Kept in the desk store ───────────────────────────────────────────────

#[cfg(feature = "postgres")]
mod kept {
    use super::*;
    use chrono::{DateTime, Utc};
    use workforce_desk::attachments::Kept;
    use workforce_desk::{Desk, Page, Said, Speaker};

    /// `file`, delivered to or uploaded into `session`, a Desk DM or room
    /// session of `agent`'s: kept by artifact, on `message` when it is
    /// known, and its length and thumbnail worked out after.
    pub(crate) async fn keep(
        desk: &Desk,
        agent: &str,
        session: &Session,
        origin: Origin,
        file: &StagedFile,
        message: Option<&str>,
    ) {
        let (artifact_id, media_type) = (&file.artifact_id, file.media_type.as_str());
        let kept = Kept {
            artifact_id: artifact_id.as_str().to_string(),
            agent_id: agent.to_string(),
            channel: session.channel.clone(),
            owner: session.owner.clone(),
            session_id: session.id.clone(),
            origin,
            message_id: message.map(str::to_string),
            media_type: media_type.to_string(),
            filename: file.filename.clone(),
            size: file.described.size,
            width: file.described.width,
            height: file.described.height,
            duration: None,
            thumbnail_id: None,
            caption: file.caption.as_deref().map(crate::desk_surface::shown),
            at: Utc::now(),
        };
        if let Err(e) = desk.store().put_attachment(&kept).await {
            warn!(error = %e, artifact_id = artifact_id.as_str(), "keeping a conversation's file failed");
            return;
        }
        if media_type.starts_with("video/")
            || media_type.starts_with("audio/")
            || media_type == "application/pdf"
        {
            let (desk, agent, id, media_type, session_id) = (
                desk.clone(),
                agent.to_string(),
                artifact_id.clone(),
                media_type.to_string(),
                session.id.clone(),
            );
            tokio::spawn(async move { learn(&desk, &agent, &id, &media_type, &session_id).await });
        }
    }

    /// What takes a subprocess to know about a kept file: a recording's
    /// length and a video's size, a PDF's first page.
    async fn learn(desk: &Desk, agent: &str, id: &ArtifactId, media_type: &str, session_id: &str) {
        let Some(store) = global_store() else { return };
        let Some(path) = store.body_file_path(agent, id).ok().flatten() else {
            return;
        };
        if media_type == "application/pdf" {
            let Some(png) = pdf_thumbnail(&path).await else {
                return;
            };
            let descriptor = ArtifactDescriptor {
                session_id: Some(session_id.to_string()),
                ttl_seconds: limits().retention.as_secs(),
                ..ArtifactDescriptor::from_context(
                    "desk.thumbnail",
                    ContentType::OctetStream,
                    agent,
                )
                .with_file_meta("thumbnail.png", "image/png")
            };
            let thumb = match store.write(
                agent,
                descriptor,
                workforce_agent::artifacts::ArtifactBody::Bytes(png),
            ) {
                Ok(handle) => handle.id,
                Err(e) => {
                    warn!(error = %e, "staging a PDF's thumbnail failed");
                    return;
                }
            };
            if let Err(e) = desk
                .store()
                .describe_attachment(id.as_str(), None, None, None, Some(thumb.as_str()))
                .await
            {
                warn!(error = %e, "keeping a PDF's thumbnail failed");
            }
            return;
        }
        let probe = match workforce_agent::ffmpeg::probe_media(&path).await {
            Ok(probe) => probe,
            Err(e) => {
                debug!(error = %e, "a recording's length is unknown");
                return;
            }
        };
        let (w, h) = probe.display_size();
        let shown = |v: u32| (probe.has_video && v > 0).then_some(v);
        let duration = (probe.duration > 0.0).then_some(probe.duration);
        if let Err(e) = desk
            .store()
            .describe_attachment(id.as_str(), shown(w), shown(h), duration, None)
            .await
        {
            warn!(error = %e, "keeping a recording's length failed");
        }
    }

    /// A turn of `service`'s in `session_id` that began at `since` has
    /// ended: in a Desk DM or room, the files it delivered go on its
    /// answer (the one saved under `reply_id` when the turn was promised
    /// one, else its last) and the person's on the messages that carried
    /// them. An answerless turn leaves its files as messages of their own.
    pub(crate) async fn bind_turn(
        desk: &Desk,
        service: &crate::serve::AgentService,
        session_id: &str,
        since: DateTime<Utc>,
        reply_id: Option<&str>,
    ) {
        let Ok(Some(ran)) = service.sessions.get(session_id) else {
            return;
        };
        if !is_desk_conversation(&ran.channel) {
            return;
        }
        // A turn that rolled the conversation over answered in its
        // successor.
        let mut sessions = vec![ran.id.clone()];
        let last = if ran.is_sealed() {
            match service.sessions.find(&ran.channel, &ran.owner) {
                Ok(Some(next)) => {
                    sessions.push(next.id.clone());
                    next
                }
                _ => ran,
            }
        } else {
            ran
        };
        let since_turn = |m: &&workforce_common::session::SessionMessage| m.timestamp >= since;
        let answer = last
            .messages
            .iter()
            .filter(since_turn)
            .rfind(|m| match reply_id {
                Some(id) => m.id == id,
                None => {
                    m.role == MessageRole::Assistant
                        && m.tool_data.is_none()
                        && !m.content.trim().is_empty()
                }
            })
            .map(|m| m.id.clone());
        let carried: Vec<(String, Vec<String>)> = last
            .messages
            .iter()
            .filter(since_turn)
            .filter(|m| m.role == MessageRole::User)
            .filter_map(|m| {
                let ids: Vec<String> = m
                    .attachments
                    .iter()
                    .flatten()
                    .filter_map(|a| a.artifact_id.clone())
                    .collect();
                (!ids.is_empty()).then(|| (m.id.clone(), ids))
            })
            .collect();
        if let Err(e) = desk
            .store()
            .bind_turn(
                service.agent_id.as_str(),
                &last.owner,
                &sessions,
                since,
                answer.as_deref(),
                &carried,
            )
            .await
        {
            warn!(error = %e, session_id, "putting a turn's files on its messages failed");
        }
    }

    /// The files of the messages on `page` of `owner`'s conversation on
    /// `channel` with `agent`, and the agent's files in the time it `span`s
    /// that are messages of their own, in time order.
    pub(crate) async fn with_attachments(
        desk: &Desk,
        agent: &Speaker,
        channel: &str,
        owner: &str,
        page: &mut Page,
        span: crate::desk_conversations::Span,
        held: &mut HashSet<String>,
    ) {
        let ids: Vec<String> = page.messages.iter().map(|m| m.id.clone()).collect();
        match desk.store().attachments_on(&ids).await {
            Ok(mut on) => page.messages.iter_mut().for_each(|m| {
                if let Some(files) = on.remove(&m.id) {
                    // What is kept says more than what the message holds,
                    // and a file only the message holds stays on it.
                    let kept: Vec<_> = files.iter().map(Kept::shown).collect();
                    kept.iter().for_each(|k| {
                        held.remove(&k.artifact_id);
                    });
                    m.attachments
                        .retain(|a| !kept.iter().any(|k| k.artifact_id == a.artifact_id));
                    m.attachments.splice(0..0, kept);
                }
            }),
            Err(e) => warn!(error = %e, "reading the files of a DM failed"),
        }
        let loose = match desk
            .store()
            .loose_attachments(&agent.id, channel, owner, span.after, span.before)
            .await
        {
            Ok(loose) => loose,
            Err(e) => {
                warn!(error = %e, "reading a DM's own files failed");
                return;
            }
        };
        if loose.is_empty() {
            return;
        }
        page.messages.extend(loose.iter().map(|k| Said {
            id: format!("file:{}", k.artifact_id),
            from: workforce_desk::Author::Agent,
            author: agent.clone(),
            text: k.caption.clone().unwrap_or_default(),
            at: k.at,
            desk: None,
            mark: None,
            attachments: vec![k.shown()],
            client_id: None,
            seq: None,
        }));
        // Stable: a file said at the same moment as a message follows it.
        page.messages.sort_by_key(|m| m.at);
    }
}

#[cfg(feature = "postgres")]
pub(crate) use kept::{bind_turn, keep, with_attachments};

/// The files the desk keeps for session `session_id` are `owner`'s, on
/// `channel`: its conversation moved to them.
pub(crate) async fn move_session_files(
    session_id: &str,
    owner: &str,
    channel: &str,
) -> eyre::Result<()> {
    #[cfg(feature = "postgres")]
    if let Some(desk) = crate::desk_driver::desk() {
        desk.store()
            .move_attachments(session_id, owner, channel)
            .await?;
    }
    #[cfg(not(feature = "postgres"))]
    let _ = (session_id, owner, channel);
    Ok(())
}

/// Forget the files the desk keeps for session `session_id`: it is gone.
pub(crate) async fn forget_session_files(session_id: &str) -> eyre::Result<()> {
    #[cfg(feature = "postgres")]
    if let Some(desk) = crate::desk_driver::desk() {
        desk.store().forget_attachments(session_id).await?;
    }
    #[cfg(not(feature = "postgres"))]
    let _ = session_id;
    Ok(())
}

/// Session `session_id` is gone, or emptied: the files the desk kept for it
/// go too, so no later conversation on its channel shows them.
pub(crate) async fn session_ended(session_id: &str) {
    if let Err(e) = forget_session_files(session_id).await {
        warn!(error = %e, session_id, "forgetting a gone session's files failed");
    }
}

/// The files `owner` uploaded that their message `id` to `service`'s agent
/// carries, in the conversation of the sessions `chain`, and no other of
/// their messages there does.
pub(crate) async fn only_on(
    service: &crate::serve::AgentService,
    owner: &str,
    chain: &[String],
    id: &str,
) -> Vec<ArtifactId> {
    let mut on: HashSet<String> = HashSet::new();
    let mut elsewhere = HashSet::new();
    for session in chain {
        let messages = match service.sessions.get(session) {
            Ok(session) => session.map(|s| s.messages).unwrap_or_default(),
            Err(e) => {
                warn!(error = %e, session, "reading which files a message carries failed");
                return Vec::new();
            }
        };
        for m in messages {
            let files = m.attachments.into_iter().flatten();
            let files = files.filter_map(|file| file.artifact_id);
            match m.id == id {
                true => on.extend(files),
                false => elsewhere.extend(files),
            }
        }
    }
    #[cfg(feature = "postgres")]
    if let Some(desk) = crate::desk_driver::desk() {
        match desk.store().attachments_on(&[id.to_string()]).await {
            Ok(kept) => on.extend(kept.into_values().flatten().map(|file| file.artifact_id)),
            Err(e) => warn!(error = %e, "reading which files a message carries failed"),
        }
    }
    let agent = service.agent_id.as_str();
    let uploaded = |id: &ArtifactId| {
        let file = global_store().and_then(|store| store.metadata(agent, id).ok().flatten());
        file.is_some_and(|file| {
            file.producer == SESSION_UPLOAD_PRODUCER && file.user_id.as_deref() == Some(owner)
        })
    };
    on.difference(&elsewhere)
        .filter_map(|id| ArtifactId::parse(id).ok())
        .filter(uploaded)
        .collect()
}

/// Lets go of `files` of `agent`'s, which no message carries.
pub(crate) async fn forget_files(agent: &str, files: &[ArtifactId]) {
    let Some(store) = global_store().filter(|_| !files.is_empty()) else {
        return;
    };
    for id in files {
        if let Err(e) = store.delete(agent, id) {
            warn!(error = %e, artifact_id = id.as_str(), "letting go of a file failed");
        }
    }
    #[cfg(feature = "postgres")]
    if let Some(desk) = crate::desk_driver::desk() {
        let ids: Vec<String> = files.iter().map(|id| id.as_str().to_string()).collect();
        if let Err(e) = desk.store().forget_files(&ids).await {
            warn!(error = %e, "forgetting files that are gone failed");
        }
    }
}

/// The owners of the sessions one call asks about. On Postgres a session is
/// read whole, its messages too, so each is read once however many files are
/// filed under it.
struct Owners<F> {
    look_up: F,
    known: HashMap<String, Option<String>>,
}

impl<F: FnMut(&str) -> Option<String>> Owners<F> {
    fn new(look_up: F) -> Self {
        Self {
            look_up,
            known: HashMap::new(),
        }
    }

    fn of(&mut self, session: &str) -> Option<&str> {
        let look_up = &mut self.look_up;
        self.known
            .entry(session.to_string())
            .or_insert_with(|| look_up(session))
            .as_deref()
    }
}

/// The owners of `sessions`'s sessions. One that can't be read has none, so
/// nothing filed under it reads as `owner`'s.
fn owners_in(sessions: &dyn SessionStore) -> Owners<impl FnMut(&str) -> Option<String> + '_> {
    Owners::new(move |session: &str| match sessions.get(session) {
        Ok(found) => found.map(|session| session.owner),
        Err(e) => {
            warn!(error = %e, session, "reading the owner of a file's session failed");
            None
        }
    })
}

/// Whether `owner` may read the file `descriptor` describes, as the download
/// route has it: it was made for them, or it is filed under a session of
/// theirs. A message names whatever id its client gave, so this comes before
/// anything is said of what that id is.
fn readable_by<F: FnMut(&str) -> Option<String>>(
    owners: &mut Owners<F>,
    descriptor: &ArtifactDescriptor,
    owner: &str,
) -> bool {
    descriptor.user_id.as_deref() == Some(owner)
        || descriptor
            .session_id
            .as_deref()
            .and_then(|session| owners.of(session))
            == Some(owner)
}

/// The file `a` as its message's client named it, and all that is said of a
/// file `owner` may not read or that has expired, so the two read alike: no
/// size, no pixels. `None` when it can't be shown at all.
pub(crate) fn named(a: &SessionAttachment) -> Option<workforce_desk::attachments::Attachment> {
    let file = workforce_desk::attachments::Attachment {
        artifact_id: a.artifact_id.clone()?,
        media_type: a.mime_type.clone(),
        filename: safe_filename(&a.filename),
        size: 0,
        width: None,
        height: None,
        duration: None,
        thumbnail_url: None,
        hub: None,
        agent: None,
    };
    file.invalid().is_none().then_some(file)
}

/// The person's files on `page` of their conversation with `agent` that only
/// their message's client has named (`held`, from
/// [`read_shown`](crate::desk_conversations::read_shown)), told from `agent`'s
/// store. A mark's files and kept ones already say what was known of them
/// when they were made, whatever that was, so they are not asked about again.
/// Off the runtime: this reads the store once per file and an image's head.
pub(crate) async fn described(
    sessions: Arc<dyn SessionStore>,
    agent: &str,
    owner: &str,
    page: &mut workforce_desk::Page,
    held: &HashSet<String>,
) {
    let Some(store) = global_store() else {
        return;
    };
    let at: Vec<(usize, usize)> = page
        .messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.from == workforce_desk::Author::User)
        .flat_map(|(i, m)| {
            m.attachments
                .iter()
                .enumerate()
                .filter(|(_, file)| held.contains(&file.artifact_id))
                .map(move |(j, _)| (i, j))
        })
        .collect();
    if at.is_empty() {
        return;
    }
    let mut files: Vec<_> = at
        .iter()
        .map(|&(i, j)| page.messages[i].attachments[j].clone())
        .collect();
    let (agent, owner) = (agent.to_string(), owner.to_string());
    let told = tokio::task::spawn_blocking(move || {
        describe_files(
            store.as_ref(),
            sessions.as_ref(),
            &agent,
            &owner,
            &mut files,
        );
        files
    })
    .await;
    match told {
        Ok(files) => {
            for ((i, j), file) in at.into_iter().zip(files) {
                page.messages[i].attachments[j] = file;
            }
        }
        Err(e) => warn!(error = %e, "telling a DM's files failed"),
    }
}

/// `files` as `agent`'s store tells them: its type and name, which it read
/// from their bytes, its size and an image's pixels. Those `owner` may not
/// read, or that are gone, stay as they are.
fn describe_files(
    store: &dyn ArtifactStore,
    sessions: &dyn SessionStore,
    agent: &str,
    owner: &str,
    files: &mut [workforce_desk::attachments::Attachment],
) {
    let mut owners = owners_in(sessions);
    for file in files {
        let Ok(id) = ArtifactId::parse(&file.artifact_id) else {
            continue;
        };
        let descriptor = match store.metadata(agent, &id) {
            Ok(Some(descriptor)) => descriptor,
            Ok(None) => continue,
            Err(e) => {
                warn!(error = %e, artifact_id = %id.as_str(), "reading what a DM's file is failed");
                continue;
            }
        };
        if !readable_by(&mut owners, &descriptor, owner) {
            continue;
        }
        if let Some(media_type) = descriptor.media_type {
            file.media_type = media_type;
        }
        if let Some(filename) = descriptor.filename {
            file.filename = safe_filename(&filename);
        }
        let known = describe(store, agent, &id, &file.media_type);
        file.size = known.size;
        file.width = known.width;
        file.height = known.height;
    }
}

/// `files` a channel gave inline, each kept in `agent`'s store as `owner`'s
/// download so it rides by reference, named, typed and kept as long as a
/// Desk upload is:
/// one that can't be kept stays inline. Off the runtime, as storing is.
#[cfg(feature = "postgres")]
pub(crate) async fn by_reference(
    agent: &str,
    owner: &str,
    files: Vec<SessionAttachment>,
) -> Vec<SessionAttachment> {
    let Some(store) = global_store() else {
        return files;
    };
    let files = Arc::new(files);
    let kept: Vec<Option<SessionAttachment>> = {
        let (files, agent, owner) = (Arc::clone(&files), agent.to_string(), owner.to_string());
        tokio::task::spawn_blocking(move || {
            files
                .iter()
                .map(|a| kept_under(store.as_ref(), &agent, &owner, a))
                .collect()
        })
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, "keeping a channel's files by reference failed: they stay inline");
            Vec::new()
        })
    };
    Arc::unwrap_or_clone(files)
        .into_iter()
        .zip(kept.into_iter().chain(std::iter::repeat(None)))
        .map(|(a, kept)| kept.unwrap_or(a))
        .collect()
}

/// `a`, a file a channel gave inline, as kept in `agent`'s store as
/// `owner`'s download, when it can be. One the channel staged by reference
/// already is kept as long as a Desk upload is, and stays as it is.
#[cfg(feature = "postgres")]
fn kept_under(
    store: &dyn ArtifactStore,
    agent: &str,
    owner: &str,
    a: &SessionAttachment,
) -> Option<SessionAttachment> {
    if let Some(id) = &a.artifact_id {
        let retained =
            ArtifactId::parse(id).and_then(|id| store.retain(agent, &id, limits().retention, None));
        if let Err(e) = retained {
            warn!(error = %e, file = %a.filename, "a channel's staged file wasn't kept as long as a Desk upload");
        }
        return None;
    }
    if a.data.is_empty() {
        return None;
    }
    let bytes = match workforce_common::session::is_text_like_mime(&a.mime_type) {
        true => a.data.as_bytes().to_vec(),
        false => BASE64.decode(&a.data).ok()?,
    };
    let filename = safe_filename(&a.filename);
    let media_type = sniff_upload(&bytes[..bytes.len().min(IMAGE_HEAD)], &filename);
    let mut descriptor = workforce_agent::attachments::channel_download(
        agent,
        Some(owner),
        filename.clone(),
        media_type.clone(),
    );
    descriptor.ttl_seconds = limits().retention.as_secs();
    store
        .write(
            agent,
            descriptor,
            workforce_agent::artifacts::ArtifactBody::Bytes(bytes),
        )
        .inspect_err(|e| {
            warn!(error = %e, file = %a.filename, "keeping a channel's file by reference failed: it stays inline");
        })
        .ok()
        .map(|handle| SessionAttachment::from_artifact(filename, media_type, handle.id.as_str()))
}

/// The files `attachments`, on a message `owner` is sending to `agent`, as
/// its mark carries them, so they stay with the message when the session's
/// live messages are compacted and rolled over. Only those of `agent`'s store
/// that `owner` may read: it is what the message's client said, and the mark
/// is what its conversation shows. Off the runtime: this reads the store once
/// per file and an image's head, on the way into a turn.
pub(crate) async fn carried(
    sessions: Arc<dyn SessionStore>,
    agent: &str,
    owner: &str,
    attachments: Option<&[SessionAttachment]>,
) -> Vec<DeskFile> {
    let Some(store) = global_store() else {
        return Vec::new();
    };
    // By reference only: what a file holds inline has no address to carry.
    let named: Vec<SessionAttachment> = attachments
        .unwrap_or_default()
        .iter()
        .take(workforce_desk::attachments::MAX_PER_MESSAGE)
        .filter_map(|a| {
            let id = a.artifact_id.as_deref()?;
            Some(SessionAttachment::from_artifact(
                &a.filename,
                &a.mime_type,
                id,
            ))
        })
        .collect();
    if named.is_empty() {
        return Vec::new();
    }
    let (agent, owner) = (agent.to_string(), owner.to_string());
    tokio::task::spawn_blocking(move || {
        carried_files(store.as_ref(), sessions.as_ref(), &agent, &owner, &named)
    })
    .await
    .unwrap_or_else(|e| {
        warn!(error = %e, "stamping a message's files on its mark failed");
        Vec::new()
    })
}

fn carried_files(
    store: &dyn ArtifactStore,
    sessions: &dyn SessionStore,
    agent: &str,
    owner: &str,
    attachments: &[SessionAttachment],
) -> Vec<DeskFile> {
    let mut owners = owners_in(sessions);
    attachments
        .iter()
        .filter_map(|a| {
            let named = a.artifact_id.as_deref()?;
            let Ok(id) = ArtifactId::parse(named) else {
                debug!(artifact_id = named, "a message names no artifact: its mark leaves it out");
                return None;
            };
            let descriptor = match store.metadata(agent, &id) {
                Ok(Some(descriptor)) => descriptor,
                Ok(None) => {
                    debug!(artifact_id = named, "a message's file has gone: its mark leaves it out");
                    return None;
                }
                Err(e) => {
                    warn!(error = %e, artifact_id = named, "looking up a message's file failed: its mark leaves it out");
                    return None;
                }
            };
            if !readable_by(&mut owners, &descriptor, owner) {
                debug!(artifact_id = named, "a message's file isn't its person's: its mark leaves it out");
                return None;
            }
            Some(
                StagedFile::in_store(
                    store,
                    agent,
                    &id,
                    descriptor.media_type.as_deref().unwrap_or(&a.mime_type),
                    descriptor.filename.as_deref().unwrap_or(&a.filename),
                    None,
                )
                .delivered(agent),
            )
        })
        .collect()
}

/// A Desk conversation files go into: a DM, room or thread session of the
/// agent whose turn delivered them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskConversation {
    /// The agent whose store holds the files.
    pub agent_id: String,
    /// The conversation's session.
    pub session_id: String,
    /// The message they ride on, when it is saved already (a delivery's);
    /// a live turn's go on its answer when it ends.
    pub message: Option<String>,
}

/// A file a turn staged for delivery.
#[derive(Debug, Clone)]
pub struct StagedFile {
    pub artifact_id: ArtifactId,
    pub media_type: String,
    pub filename: String,
    /// The line its producer gave it.
    pub caption: Option<String>,
    pub described: Described,
}

impl StagedFile {
    /// The file `artifact_id` of `agent`'s store, described from the store.
    pub(crate) fn of(
        agent: &str,
        artifact_id: &ArtifactId,
        media_type: &str,
        filename: &str,
        caption: Option<&str>,
    ) -> Self {
        Self::described_as(
            global_store()
                .map(|store| describe(store.as_ref(), agent, artifact_id, media_type))
                .unwrap_or_default(),
            artifact_id,
            media_type,
            filename,
            caption,
        )
    }

    /// [`of`](Self::of), from a store in hand: off the runtime, a turn's own
    /// store isn't there to be found.
    fn in_store(
        store: &dyn ArtifactStore,
        agent: &str,
        artifact_id: &ArtifactId,
        media_type: &str,
        filename: &str,
        caption: Option<&str>,
    ) -> Self {
        Self::described_as(
            describe(store, agent, artifact_id, media_type),
            artifact_id,
            media_type,
            filename,
            caption,
        )
    }

    fn described_as(
        described: Described,
        artifact_id: &ArtifactId,
        media_type: &str,
        filename: &str,
        caption: Option<&str>,
    ) -> Self {
        Self {
            artifact_id: artifact_id.clone(),
            media_type: media_type.to_string(),
            filename: safe_filename(filename),
            caption: caption.map(str::to_string),
            described,
        }
    }

    /// `bytes` staged in `agent`'s store as a file it delivers, its type
    /// read from its bytes and its name made safe.
    pub(crate) fn stage(
        agent: &str,
        filename: &str,
        bytes: Vec<u8>,
        caption: Option<&str>,
    ) -> eyre::Result<Self> {
        let store = global_store().ok_or_else(|| eyre::eyre!("no artifact store"))?;
        let filename = safe_filename(filename);
        let media_type = sniff_upload(&bytes[..bytes.len().min(IMAGE_HEAD)], &filename);
        let described = Described::of(&bytes, &media_type);
        let descriptor = ArtifactDescriptor {
            ttl_seconds: limits().retention.as_secs(),
            ..ArtifactDescriptor::from_context(DELIVERY_PRODUCER, ContentType::OctetStream, agent)
                .with_file_meta(&filename, &media_type)
        };
        let handle = store.write(
            agent,
            descriptor,
            workforce_agent::artifacts::ArtifactBody::Bytes(bytes),
        )?;
        Ok(Self {
            artifact_id: handle.id,
            media_type,
            filename,
            caption: caption.map(str::to_string),
            described,
        })
    }

    /// The file as a Desk conversation's message carries it.
    pub(crate) fn delivered(&self, agent: &str) -> DeskFile {
        DeskFile {
            artifact_id: self.artifact_id.as_str().to_string(),
            agent_id: agent.to_string(),
            filename: self.filename.clone(),
            media_type: self.media_type.clone(),
            size: self.described.size,
            width: self.described.width,
            height: self.described.height,
            caption: self.caption.clone(),
        }
    }
}

/// The file a reader of `session` is shown for `file`: what it was drawn
/// from, in its place, when `session` is a Desk conversation whose reader
/// said it draws that itself (a chart's spec, for a reader that declared
/// `chart_specs`); otherwise the file itself.
pub(crate) fn shown_to(session: Option<&Session>, file: &GeneratedImageRef) -> GeneratedImageRef {
    let draws = |media_type: &str| {
        media_type == CHART_SPEC_MEDIA_TYPE
            && session
                .is_some_and(|s| is_desk_conversation(&s.channel) && s.rendered_rich().chart_specs)
    };
    match file.spec.as_deref() {
        Some(spec) if draws(&spec.media_type) => GeneratedImageRef {
            caption: file.caption.clone(),
            spec: None,
            ..spec.clone()
        },
        _ => file.clone(),
    }
}

/// The files a live Desk turn's, or a boss conversation's, `invocations`
/// delivered, as its answer in `session` carries them.
pub(crate) fn delivered_in(
    session: &Session,
    invocations: &[workforce_agent::runner::ToolInvocation],
) -> Vec<DeskFile> {
    let agent = session.agent_id.as_str();
    workforce_agent::runner::generated_files(invocations)
        .map(|file| shown_to(Some(session), &file))
        .map(|file| {
            StagedFile::of(
                agent,
                &file.artifact_id,
                &file.media_type,
                &crate::image_sink::delivered_name(file.filename.as_deref(), &file.media_type),
                file.caption.as_deref(),
            )
            .delivered(agent)
        })
        .collect()
}

/// `file` as a `/ws` client is sent it: its reference and size, and an
/// image's bytes inline, which a client that declared no `accept` shows.
fn sent(file: &DeskFile) -> Attachment {
    let inline = file.media_type.starts_with("image/");
    let data = global_store()
        .filter(|_| inline)
        .and_then(|store| ArtifactId::parse(&file.artifact_id).ok().map(|id| (store, id)))
        .and_then(|(store, id)| match store.read(&file.agent_id, &id) {
            Ok(body) => body.into_bytes().ok(),
            Err(e) => {
                debug!(error = %e, artifact_id = %file.artifact_id, "an image's bytes are not here");
                None
            }
        })
        .map(|bytes| BASE64.encode(bytes))
        .unwrap_or_default();
    Attachment {
        filename: file.filename.clone(),
        mime_type: file.media_type.clone(),
        data,
        artifact_id: Some(file.artifact_id.clone()),
        size: Some(file.size),
        width: file.width,
        height: file.height,
        duration: None,
    }
}

/// The `image` frame `files`, delivered into `session_id` with `caption`,
/// are shown to its connections in. Each connection is sent those of the
/// types it declared it shows (see `MediaAccept::shape`).
pub(crate) fn frame(
    session_id: &str,
    files: &[DeskFile],
    caption: Option<String>,
) -> crate::broadcast::BroadcastMessage {
    crate::broadcast::BroadcastMessage::image(
        session_id,
        files.first().map(|f| f.agent_id.clone()),
        caption,
        files.iter().map(sent).collect(),
    )
}

/// **The seam** between a turn's staged files and Desk: `files` go into the
/// conversation `to`. They are kept for its history (on the turn's answer
/// once the turn ends, see [`bind_turn`], or as messages of their own) and
/// kept in the store for the retention (filed under the conversation if
/// they name no session, so its reader may download them). History needs
/// the desk on this hub; retention does not. Whether `to` is a Desk
/// conversation; anything else is left alone. The live frames are the
/// caller's: a live Desk turn's go down its own stream, a delivery's are
/// pushed with it, and any other turn's are broadcast to the session's
/// clients, each sent what it declared it shows (see [`frame`]).
pub(crate) async fn into_desk_conversation(
    sessions: &dyn SessionStore,
    to: &DeskConversation,
    files: &[StagedFile],
) -> bool {
    let Ok(Some(session)) = sessions.get(&to.session_id) else {
        return false;
    };
    if !is_desk_conversation(&session.channel) {
        return false;
    }
    file_under(
        &to.agent_id,
        &session,
        Origin::Agent,
        files,
        to.message.as_deref(),
    )
    .await;
    true
}

/// Keeps `files` of `agent`'s store, put in the Desk conversation `session`
/// by `origin`, on `message` when it is known.
pub(crate) async fn file_under(
    agent: &str,
    session: &Session,
    origin: Origin,
    files: &[StagedFile],
    message: Option<&str>,
) {
    // Kept for as long as the conversation shows it, and filed under it so
    // its reader may download it, whether or not this hub keeps Desk's
    // history: a room on another hub may point at it.
    if let Some(store) = global_store() {
        let retention = limits().retention;
        for file in files {
            match store.retain(agent, &file.artifact_id, retention, Some(&session.id)) {
                Ok(true) => {}
                Ok(false) => debug!(
                    artifact_id = file.artifact_id.as_str(),
                    "the store keeps this file no longer than it was staged for"
                ),
                Err(e) => warn!(
                    error = %e,
                    artifact_id = file.artifact_id.as_str(),
                    "keeping a conversation's file longer failed"
                ),
            }
        }
    }
    #[cfg(feature = "postgres")]
    if let Some(desk) = crate::desk_driver::desk() {
        for file in files {
            keep(desk, agent, session, origin, file, message).await;
        }
    }
    #[cfg(not(feature = "postgres"))]
    let _ = (origin, message);
}

// ── Routes ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct TokenQuery {
    pub token: Option<String>,
}

fn refused(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// `GET /api/agents/{id}/attachments/{artifact}`: the bytes of a file of a
/// conversation the caller may read.
pub async fn download(
    State(state): State<Arc<GatewayState>>,
    UrlPath((agent, artifact)): UrlPath<(String, String)>,
    Query(q): Query<TokenQuery>,
    headers: HeaderMap,
) -> Response {
    let caller = resolve_caller_context(&state, &headers, q.token.as_deref()).await;
    if !caller.is_authenticated() {
        return refused(StatusCode::UNAUTHORIZED, "not signed in");
    }
    if !caller.has_scope(crate::jwt::SCOPE_SESSIONS) {
        return refused(StatusCode::FORBIDDEN, "scope 'sessions' required");
    }
    if let Some(id) = caller.identity_id.as_deref() {
        if crate::standing::suspended(state.identity_store.as_ref(), id).is_some() {
            return refused(StatusCode::FORBIDDEN, "this person is suspended");
        }
    }
    let Some(service) = state.registry.get(&agent) else {
        return refused(StatusCode::NOT_FOUND, "no such file");
    };
    let range = headers.get(header::RANGE);
    serve_to(&service, &caller, &artifact, range, true)
}

/// The file `artifact` of a conversation of `service`'s that `caller` may
/// read, or the `range` of it asked for: by a link to where its store has
/// it, when that has one and `linked` lets it.
pub(crate) fn serve_to(
    service: &crate::serve::AgentService,
    caller: &CallerContext,
    artifact: &str,
    range: Option<&HeaderValue>,
    linked: bool,
) -> Response {
    let not_found = || refused(StatusCode::NOT_FOUND, "no such file");
    let Ok(id) = ArtifactId::parse(artifact) else {
        return not_found();
    };
    let Some(store) = global_store() else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "no artifact store");
    };
    let descriptor = match store.metadata(service.agent_id.as_str(), &id) {
        Ok(Some(d)) => d,
        Ok(None) => return not_found(),
        Err(e) => {
            warn!(error = %e, "reading a file's metadata failed");
            return refused(StatusCode::INTERNAL_SERVER_ERROR, "could not read the file");
        }
    };
    // Only a file of a conversation is served: whoever may read the
    // conversation may read its files, and the person a run made it for
    // theirs, wherever the run filed it (a workflow files its outputs under
    // its instance, a job under its own session).
    let made_for_caller = descriptor
        .user_id
        .as_deref()
        .is_some_and(|user| caller.owns(user));
    if !made_for_caller {
        let Some(session_id) = descriptor.session_id.as_deref() else {
            return not_found();
        };
        if let Err(refusal) = lookup_owned_session(
            service.sessions.as_ref(),
            caller,
            session_id,
            SessionAccess::Read,
        ) {
            return match refusal.0 {
                StatusCode::FORBIDDEN => refusal.into_response(),
                _ => not_found(),
            };
        }
    }
    serve(
        store.as_ref(),
        service.agent_id.as_str(),
        &id,
        &descriptor,
        range,
        linked,
    )
}

/// The part of a `len`-byte body a `Range` header asks for: `Ok(None)` for
/// all of it (no header, or one this doesn't serve in part), `Err` when it
/// asks for nothing the body has.
fn range_of(range: Option<&HeaderValue>, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = range
        .and_then(|r| r.to_str().ok())
        .and_then(|r| r.trim().strip_prefix("bytes="))
    else {
        return Ok(None);
    };
    // Several ranges are served whole.
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((start, end)) = spec.trim().split_once('-') else {
        return Ok(None);
    };
    let (start, end) = (start.trim(), end.trim());
    let (first, last) = match (start.parse::<u64>().ok(), end.parse::<u64>().ok()) {
        (Some(s), Some(e)) if s <= e => (s, e.min(len.saturating_sub(1))),
        (Some(_), Some(_)) => return Ok(None),
        (Some(s), None) if end.is_empty() => (s, len.saturating_sub(1)),
        (None, Some(n)) if start.is_empty() => {
            if n == 0 {
                return Err(());
            }
            (len.saturating_sub(n), len.saturating_sub(1))
        }
        _ => return Ok(None),
    };
    if len == 0 || first >= len {
        return Err(());
    }
    Ok(Some((first, last)))
}

/// Serves the file `id`: by a short-lived signed link where the store has
/// them (it serves ranges itself) and `linked` lets it, else from disk or memory, a `Range` in
/// part.
fn serve(
    store: &dyn ArtifactStore,
    agent: &str,
    id: &ArtifactId,
    descriptor: &ArtifactDescriptor,
    range: Option<&HeaderValue>,
    linked: bool,
) -> Response {
    let link = match linked {
        true => store.presigned_get(agent, id, Duration::from_secs(300)),
        false => Ok(None),
    };
    match link {
        Ok(Some(url)) => return axum::response::Redirect::temporary(&url).into_response(),
        Ok(None) => {}
        Err(e) => {
            warn!(error = %e, "signing a file's link failed");
            return refused(StatusCode::INTERNAL_SERVER_ERROR, "could not read the file");
        }
    }
    enum Body {
        File(std::path::PathBuf),
        Bytes(Vec<u8>),
    }
    let body = match store.body_file_path(agent, id) {
        Ok(Some(path)) => Body::File(path),
        _ => match store.read(agent, id).and_then(|b| b.into_bytes()) {
            Ok(bytes) => Body::Bytes(bytes),
            Err(_) => return refused(StatusCode::NOT_FOUND, "no such file"),
        },
    };
    let len = match &body {
        Body::File(path) => match std::fs::metadata(path) {
            Ok(m) => m.len(),
            Err(_) => return refused(StatusCode::NOT_FOUND, "no such file"),
        },
        Body::Bytes(bytes) => bytes.len() as u64,
    };
    let part = match range_of(range, len) {
        Ok(part) => part,
        Err(()) => {
            let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{len}")) {
                r.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return r;
        }
    };
    let (first, last) = part.unwrap_or((0, len.saturating_sub(1)));
    let count = if len == 0 { 0 } else { last - first + 1 };
    let mut response = match body {
        Body::File(path) => {
            use std::io::Seek;
            use tokio::io::AsyncReadExt;
            let mut file = match std::fs::File::open(&path) {
                Ok(f) => f,
                Err(_) => return refused(StatusCode::NOT_FOUND, "no such file"),
            };
            if first > 0 && file.seek(std::io::SeekFrom::Start(first)).is_err() {
                return refused(StatusCode::INTERNAL_SERVER_ERROR, "could not read the file");
            }
            let reader = tokio::fs::File::from_std(file).take(count);
            Response::new(axum::body::Body::from_stream(
                tokio_util::io::ReaderStream::new(reader),
            ))
        }
        Body::Bytes(bytes) => {
            let end = (first + count) as usize;
            Response::new(axum::body::Body::from(
                bytes[first as usize..end.min(bytes.len())].to_vec(),
            ))
        }
    };
    let media_type = descriptor
        .media_type
        .clone()
        .unwrap_or_else(|| descriptor.mime.as_str().to_string());
    let filename = descriptor
        .filename
        .clone()
        .unwrap_or_else(|| format!("{}.{}", id.as_str(), descriptor.mime.extension()));
    let headers = response.headers_mut();
    let mut set = |name: header::HeaderName, value: String| {
        if let Ok(v) = HeaderValue::from_str(&value) {
            headers.insert(name, v);
        }
    };
    set(header::CONTENT_TYPE, media_type);
    set(
        header::CONTENT_DISPOSITION,
        workforce_agent::artifacts::disposition::content_disposition_attachment(&filename),
    );
    set(header::CONTENT_LENGTH, count.to_string());
    set(header::ACCEPT_RANGES, "bytes".into());
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff".into());
    // Never a page of this origin, whatever the file is.
    set(header::CONTENT_SECURITY_POLICY, "sandbox".into());
    set(header::CACHE_CONTROL, "private, max-age=3600".into());
    if part.is_some() {
        set(header::CONTENT_RANGE, format!("bytes {first}-{last}/{len}"));
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    response
}

#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    pub token: Option<String>,
    /// The conversation's channel: `desk` (a DM, the default) or
    /// `desk:<slug>` (a room), or another app's.
    pub channel: Option<String>,
    /// The session the upload is for, as the `/ws` `connected` frame named
    /// it; the conversation's current one when not given.
    pub session_id: Option<String>,
    /// The file's name, for a raw body.
    pub filename: Option<String>,
}

/// A name safe to keep: no directories, nothing blank, not too long.
pub(crate) fn safe_filename(name: &str) -> String {
    let base: String = name
        .trim()
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(255)
        .collect();
    match base.trim() {
        "" | "." | ".." => "upload".into(),
        base => base.to_string(),
    }
}

/// Whose upload a file is, and how long the store keeps it.
pub(crate) struct UploadFor<'a> {
    pub agent: &'a str,
    /// The conversation's session, once it is in one.
    pub session: Option<&'a str>,
    pub person: Option<&'a str>,
    pub ttl: Duration,
}

/// A person's file `spooled` as `filename`, staged in the store of the agent
/// it is for, its type read from its bytes; or what they are refused with.
pub(crate) fn stage_upload(
    store: &dyn ArtifactStore,
    to: UploadFor<'_>,
    filename: String,
    spooled: SpooledUpload,
) -> Result<StagedFile, Response> {
    if spooled.bytes == 0 {
        spooled.cleanup();
        return Err(refused(StatusCode::BAD_REQUEST, "the file is empty"));
    }
    let head = read_head(&spooled.path, IMAGE_HEAD).unwrap_or_default();
    let media_type = sniff_upload(&head, &filename);
    let descriptor = ArtifactDescriptor {
        session_id: to.session.map(str::to_string),
        user_id: to.person.map(str::to_string),
        ttl_seconds: to.ttl.as_secs(),
        ..ArtifactDescriptor::from_context(
            SESSION_UPLOAD_PRODUCER,
            ContentType::OctetStream,
            to.agent,
        )
        .with_file_meta(filename.clone(), media_type.clone())
    };
    let handle = store
        .write_from_path(to.agent, descriptor, &spooled.path)
        .map_err(|e| {
            spooled.cleanup();
            warn!(error = %e, "storing an upload failed");
            refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not store the file",
            )
        })?;
    Ok(StagedFile {
        artifact_id: handle.id,
        described: Described::sized(spooled.bytes, &media_type, || Some(head)),
        media_type,
        filename,
        caption: None,
    })
}

/// What a file larger than `cap` bytes is refused with.
pub(crate) fn too_large(cap: u64) -> Response {
    refused(
        StatusCode::PAYLOAD_TOO_LARGE,
        &format!("a file may be at most {} MB", cap / (1024 * 1024)),
    )
}

/// `POST /api/agents/{id}/attachments`: stages one file for the caller's
/// conversation with an agent the roster shows them.
pub async fn upload(
    State(state): State<Arc<GatewayState>>,
    UrlPath(agent): UrlPath<String>,
    Query(q): Query<UploadQuery>,
    request: axum::extract::Request,
) -> Response {
    let headers = request.headers().clone();
    let caller = resolve_caller_context(&state, &headers, q.token.as_deref()).await;
    let owner =
        match (caller.identity_id.as_deref(), caller.device_id.as_deref()) {
            (Some(person), _) | (None, Some(person)) => person.to_string(),
            (None, None) if caller.is_admin => return refused(
                StatusCode::BAD_REQUEST,
                "the hub's admin token is no one's: upload with the token the conversation uses",
            ),
            (None, None) => return refused(StatusCode::UNAUTHORIZED, "not signed in"),
        };
    if !caller.has_scope(crate::jwt::SCOPE_SESSIONS) {
        return refused(StatusCode::FORBIDDEN, "scope 'sessions' required");
    }
    if let Some(id) = caller.identity_id.as_deref() {
        if crate::standing::suspended(state.identity_store.as_ref(), id).is_some() {
            return refused(StatusCode::FORBIDDEN, "this person is suspended");
        }
    }
    if let Err(retry) =
        crate::gateway::check_action_rate_limit(state.action_limiter.as_ref(), &caller)
    {
        return crate::gateway::too_many_requests_err(retry).into_response();
    }
    let channel = q
        .channel
        .clone()
        .unwrap_or_else(|| DESK_CHANNEL.to_string());
    if !is_conversational(&channel) {
        return refused(
            StatusCode::BAD_REQUEST,
            "channel names no conversation: desk, desk:<slug>, ios, web or terminal",
        );
    }
    let Some(service) = state
        .registry
        .get(&agent)
        .filter(|_| AgentViewer::new(&state, caller.clone()).can_see(&agent))
    else {
        return refused(StatusCode::NOT_FOUND, "no such agent");
    };
    let agent_id = service.agent_id.as_str().to_string();
    let session = match q.session_id.as_deref().filter(|s| !s.is_empty()) {
        Some(sid) => match service.sessions.get(sid) {
            Ok(Some(s)) if s.owner == owner && s.channel == channel => s,
            Ok(_) => return refused(StatusCode::NOT_FOUND, "no such session"),
            Err(e) => {
                warn!(error = %e, "reading a session failed");
                return refused(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not read the session",
                );
            }
        },
        None => match crate::gateway::anchor_session(&service, &channel, &owner, &agent_id) {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "opening a conversation failed");
                return refused(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not open the conversation",
                );
            }
        },
    };
    let Some(store) = global_store() else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "no artifact store");
    };
    let staging = store.staging_dir(&agent_id);
    let cap = limits().max_bytes;
    let multipart = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("multipart/form-data"));
    let spooled = if multipart {
        let mut form = match Multipart::from_request(request, &()).await {
            Ok(form) => form,
            Err(e) => return refused(StatusCode::BAD_REQUEST, &e.body_text()),
        };
        loop {
            match form.next_field().await {
                Ok(Some(field)) => {
                    let Some(name) = field.file_name().map(str::to_string) else {
                        continue;
                    };
                    let name = safe_filename(&name);
                    break spool_to_disk(Box::pin(field), staging.as_deref(), &name, cap)
                        .await
                        .map(|s| (name, s));
                }
                Ok(None) => return refused(StatusCode::BAD_REQUEST, "the form holds no file"),
                Err(e) => return refused(StatusCode::BAD_REQUEST, &e.body_text()),
            }
        }
    } else {
        let Some(name) = q.filename.as_deref().filter(|n| !n.trim().is_empty()) else {
            return refused(StatusCode::BAD_REQUEST, "name the file with ?filename=");
        };
        let name = safe_filename(name);
        spool_to_disk(
            request.into_body().into_data_stream(),
            staging.as_deref(),
            &name,
            cap,
        )
        .await
        .map(|s| (name, s))
    };
    let (filename, spooled) = match spooled {
        Ok(s) => s,
        Err(SpoolError::TooLarge) => return too_large(cap),
        Err(SpoolError::Io(e)) => {
            warn!(error = %e, "receiving an upload failed");
            return refused(StatusCode::BAD_REQUEST, "the upload did not arrive whole");
        }
    };
    let desk_conversation = is_desk_conversation(&channel);
    let to = UploadFor {
        agent: &agent_id,
        session: Some(&session.id),
        person: caller.identity_id.as_deref(),
        ttl: match desk_conversation {
            true => limits().retention,
            false => ATTACHMENT_TTL,
        },
    };
    let file = match stage_upload(store.as_ref(), to, filename, spooled) {
        Ok(file) => file,
        Err(refused) => return refused,
    };
    #[cfg(feature = "postgres")]
    if desk_conversation {
        if let Some(desk) = crate::desk_driver::desk() {
            keep(desk, &agent_id, &session, Origin::You, &file, None).await;
        }
    }
    info!(
        agent = %agent_id,
        session_id = %session.id,
        artifact_id = file.artifact_id.as_str(),
        bytes = file.described.size,
        media_type = %file.media_type,
        "file uploaded to a conversation"
    );
    let mut body = json!({
        "artifact_id": file.artifact_id.as_str(),
        "media_type": file.media_type,
        "filename": file.filename,
        "size": file.described.size,
        "thumbnail_url": null,
        "session_id": session.id,
    });
    if let (Some(w), Some(h)) = (file.described.width, file.described.height) {
        body["width"] = json!(w);
        body["height"] = json!(h);
    }
    (StatusCode::CREATED, Json(body)).into_response()
}

// ── view_attachment on the gateway's apps ────────────────────────────────

/// The files of a conversation on the gateway's apps, for `view_attachment`:
/// what the person attached to their messages (across a rolled-over
/// conversation's sessions, and a boss's DM's threads), and in a Desk
/// conversation every file kept for it. Bytes come from `agent`'s own store.
pub(crate) struct SessionFiles {
    agent_id: String,
    sessions: Arc<dyn SessionStore>,
}

impl SessionFiles {
    pub(crate) fn new(agent_id: impl Into<String>, sessions: Arc<dyn SessionStore>) -> Self {
        Self {
            agent_id: agent_id.into(),
            sessions,
        }
    }

    /// The sessions of the conversation `session_id` is part of, newest
    /// first.
    fn chain(&self, session_id: &str) -> eyre::Result<Vec<Session>> {
        let mut chain = Vec::new();
        let mut next = Some(session_id.to_string());
        while let Some(id) = next.take() {
            if chain.len() >= 20 {
                break;
            }
            let Some(session) = self.sessions.get(&id)? else {
                break;
            };
            next = session.prev_session_id().map(str::to_string);
            chain.push(session);
        }
        Ok(chain)
    }

    /// The sessions whose files the conversation `session_id` is part of
    /// holds, newest first: its own, and for a boss's one conversation on
    /// its DM the DM's threads, whose words it takes in too.
    fn held(&self, session_id: &str) -> eyre::Result<Vec<Session>> {
        let chain = self.chain(session_id)?;
        let threads = match chain.first().filter(|dm| conversing(dm)) {
            Some(dm) => {
                let kept_since = chrono::TimeDelta::from_std(limits().retention)
                    .ok()
                    .map(|kept| chrono::Utc::now() - kept);
                crate::desk_surface::dm_threads(self.sessions.as_ref(), &dm.owner, THREADS_HELD)
                    .unwrap_or_else(|e| {
                        warn!(error = %format!("{e:#}"), "a boss conversation's threads couldn't be listed for their files");
                        Vec::new()
                    })
                    .into_iter()
                    .filter(|s| s.agent_id == self.agent_id)
                    .filter(|s| kept_since.is_none_or(|since| s.updated_at > since))
                    .filter_map(|s| {
                        self.sessions
                            .get(&s.id)
                            .inspect_err(|e| warn!(thread = %s.id, error = %format!("{e:#}"), "a boss conversation's thread couldn't be read for its files"))
                            .ok()
                            .flatten()
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        Ok(chain.into_iter().chain(threads).collect())
    }

    /// The session `held` of those the conversation `session_id` holds
    /// ([`SessionFiles::held`]), read alone.
    fn one_held(&self, session_id: &str, held: &str) -> eyre::Result<Option<Session>> {
        let chain = self.chain(session_id)?;
        if let Some(own) = chain.iter().find(|s| s.id == held) {
            return Ok(Some(own.clone()));
        }
        let Some(dm) = chain.first().filter(|dm| conversing(dm)) else {
            return Ok(None);
        };
        Ok(self.sessions.get(held)?.filter(|s| {
            s.owner == dm.owner
                && s.agent_id == self.agent_id
                && workforce_core::desk::dm_thread_parent(&s.channel).is_some()
        }))
    }

    /// Whether `id` names a file `sender` attached to a message in
    /// `session`, as a turn would read it: a message names an id its client
    /// gave, which is no read of whatever that id is.
    fn attached(&self, id: &str, sender: &str, session: &str) -> bool {
        ArtifactId::parse(id)
            .ok()
            .zip(global_store())
            .and_then(|(id, store)| store.metadata(&self.agent_id, &id).ok().flatten())
            .is_some_and(|descriptor| {
                workforce_agent::attachments::attached_by(&descriptor, Some(sender), Some(session))
                    .is_ok()
            })
    }

    /// How many bytes the stored file `id` is, when its store says.
    fn stored_size(&self, id: &str) -> Option<u64> {
        ArtifactId::parse(id)
            .ok()
            .zip(global_store())
            .and_then(|(id, store)| store.body_size(&self.agent_id, &id).ok().flatten())
    }
}

/// How many bytes a file carried in its message is: its text, or what its
/// base64 decodes to.
fn inline_size(attachment: &SessionAttachment) -> u64 {
    let data = attachment.data.as_bytes();
    match workforce_common::session::is_text_like_mime(&attachment.mime_type) {
        true => data.len() as u64,
        false => {
            let padding = data.iter().rev().take_while(|b| **b == b'=').count();
            (data.len() / 4 * 3).saturating_sub(padding) as u64
        }
    }
}

const INLINE: &str = "inline:";

/// The threads of a boss's DM whose files its conversation holds, at most:
/// those last written to within the time a Desk conversation's files are
/// kept, each read whole to list its files. An older thread's files are its
/// own alone.
const THREADS_HELD: usize = 50;

/// Whether `dm` is a boss's one conversation on its Desk DM.
fn conversing(dm: &Session) -> bool {
    dm.channel == DESK_CHANNEL && dm.is_boss_conversation()
}

#[async_trait]
impl workforce_skills::adapters::image_view::ConversationFiles for SessionFiles {
    async fn files(
        &self,
        session_id: &str,
    ) -> eyre::Result<Vec<workforce_skills::adapters::image_view::ConversationFile>> {
        use workforce_skills::adapters::image_view::ConversationFile;
        let held = self.held(session_id)?;
        let Some(current) = held.first() else {
            return Ok(Vec::new());
        };
        let mut files: Vec<ConversationFile> = Vec::new();
        for session in &held {
            for message in session
                .messages
                .iter()
                .filter(|m| m.role == MessageRole::User)
            {
                let sender = message.actor.as_deref().unwrap_or(&session.owner);
                for (i, a) in message.attachments.iter().flatten().enumerate() {
                    let (id, size) = match &a.artifact_id {
                        Some(id) if self.attached(id, sender, &session.id) => {
                            (id.clone(), self.stored_size(id))
                        }
                        Some(_) => continue,
                        None if !a.data.is_empty() => (
                            format!("{INLINE}{}:{}:{i}", session.id, message.id),
                            Some(inline_size(a)),
                        ),
                        None => continue,
                    };
                    files.push(ConversationFile {
                        id,
                        name: a.filename.clone(),
                        mime_type: a.mime_type.clone(),
                        at: message.timestamp,
                        size,
                    });
                }
            }
        }
        #[cfg(feature = "postgres")]
        if is_desk_conversation(&current.channel) {
            if let Some(desk) = crate::desk_driver::desk() {
                let kept = desk
                    .store()
                    .conversation_files(&self.agent_id, &current.channel, &current.owner, 200)
                    .await?;
                for k in kept {
                    if !files.iter().any(|f| f.id == k.artifact_id) {
                        files.push(ConversationFile {
                            id: k.artifact_id,
                            name: k.filename,
                            mime_type: k.media_type,
                            at: k.at,
                            size: Some(k.size),
                        });
                    }
                }
            }
        }
        #[cfg(not(feature = "postgres"))]
        let _ = current;
        Ok(files)
    }

    async fn read(
        &self,
        session_id: &str,
        file: &workforce_skills::adapters::image_view::ConversationFile,
    ) -> eyre::Result<Vec<u8>> {
        if let Some(rest) = file.id.strip_prefix(INLINE) {
            let mut parts = rest.splitn(3, ':');
            let (Some(sid), Some(mid), Some(i)) = (parts.next(), parts.next(), parts.next()) else {
                eyre::bail!("no such file");
            };
            let i: usize = i.parse()?;
            let attachment = self
                .one_held(session_id, sid)?
                .iter()
                .flat_map(|s| s.messages.iter())
                .find(|m| m.id == mid)
                .and_then(|m| m.attachments.as_ref()?.get(i).cloned())
                .ok_or_else(|| eyre::eyre!("no such file"))?;
            return Ok(
                match workforce_common::session::is_text_like_mime(&attachment.mime_type) {
                    true => attachment.data.into_bytes(),
                    false => {
                        use base64::Engine as _;
                        base64::engine::general_purpose::STANDARD.decode(attachment.data)?
                    }
                },
            );
        }
        let store = global_store().ok_or_else(|| eyre::eyre!("no artifact store"))?;
        let id = ArtifactId::parse(&file.id)?;
        Ok(store.read(&self.agent_id, &id)?.into_bytes()?)
    }
}

#[cfg(test)]
#[path = "desk_attachments_tests.rs"]
pub(crate) mod tests;
