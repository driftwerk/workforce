//! The files a phone's messages carry, and those of its person's
//! conversations it is shown. One is given in pieces small enough for a
//! phone's request, kept where every copy of the hub has them
//! ([`workforce_desk::phone_file_store`]) until it is whole and in its
//! agent's store, as an upload from Desk is. Until its agent is given it, it
//! goes with its message and its phone, or when the phone lets go of it.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::stream;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_agent::artifacts::{global_store, ArtifactId};
use workforce_common::session::{Session, SessionAttachment};
use workforce_desk::attachments::{Attachment, Origin};
use workforce_desk::phone::Phone;
use workforce_desk::phone_file_store::{Came, Piece, KEPT_DAYS};
use workforce_desk::phone_message_store::Named;
use workforce_desk::store::DeskStore;
use workforce_desk::Desk;

use super::reach::{Reach, Unreached};
use super::say::{finishes, refused};
use crate::desk_attachments::{
    file_under, limits, safe_filename, serve_to, stage_upload, too_large, Described, StagedFile,
    UploadFor,
};
use crate::desk_crew::CrewHub;
use crate::gateway::{check_action_rate_limit, GatewayState};
use crate::serve::AgentService;
use crate::session_handlers::{spool_to_disk, SpoolError};

/// What a computer that takes a phone's files, and gives it those of its
/// conversations, offers its phones.
pub(crate) const FEATURE: &str = "desk.phone_files";

/// [`FEATURE`], on a computer that has somewhere to keep files.
pub(crate) fn offered() -> Option<&'static str> {
    global_store().map(|_| FEATURE)
}

/// How long an agent's store keeps a file it wasn't given: past when it is
/// let go of here.
const LOOSE_FOR: Duration = Duration::from_secs((KEPT_DAYS as u64 + 1) * 24 * 60 * 60);
const TIDIED_EVERY: Duration = Duration::from_secs(60 * 60);

/// How often a file is said to be put together still.
const STAGING_SAID: Duration = Duration::from_secs(20);

const UNKEPT: &str = "Desk couldn't take the file just now. Try again.";
const GONE: &str = "A file of this message isn't here any more. Attach it again.";

#[derive(Debug, Deserialize)]
pub(super) struct Part {
    name: String,
    size: u64,
    at: u64,
    /// The whole file's SHA-256 in hex, with a piece that may be its last.
    sha256: Option<String>,
}

fn later() -> Response {
    refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT)
}

fn unkept(agent: &str, e: &eyre::Report) -> Response {
    tracing::warn!(%agent, error = %format!("{e:#}"), "a phone's file for an agent wasn't kept");
    later()
}

/// The agent `agent`, if `phone` reaches it, and `talks` with it when it is
/// to, with the crew it is of and the phone's person.
async fn reached(
    state: &Arc<GatewayState>,
    phone: &Phone,
    agent: &str,
    talks: bool,
) -> Result<(Arc<CrewHub>, Arc<AgentService>, String), Response> {
    let allowed = phone
        .standing()
        .await
        .map_err(IntoResponse::into_response)?;
    let crew =
        crate::desk_crew::for_state(state).ok_or_else(|| Unreached::Unseen.into_response())?;
    let reach = Reach::new(state, &crew, &allowed);
    let service = match talks {
        true => reach.talks_with(agent),
        false => reach.to(agent),
    };
    let service = service.map_err(IntoResponse::into_response)?;
    Ok((crew, service, allowed.person))
}

/// Takes the piece of the file `file` for the agent `agent` that begins `at`
/// that many of its `size` bytes: how much of it is here in `had`, from
/// where the phone goes on, and once that is all of it, the `file` itself as
/// Desk shows it. Given again, a piece changes nothing.
pub(super) async fn put(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path((agent, file)): Path<(String, Uuid)>,
    Query(part): Query<Part>,
    piece: Bytes,
) -> Response {
    finishes(async move {
        takes(&state, &phone, &agent, file, part, &piece)
            .await
            .unwrap_or_else(|refused| refused)
    })
    .await
}

async fn takes(
    state: &Arc<GatewayState>,
    phone: &Phone,
    agent: &str,
    file: Uuid,
    Part {
        name,
        size,
        at,
        sha256,
    }: Part,
    bytes: &[u8],
) -> Result<Response, Response> {
    let (crew, service, person) = reached(state, phone, agent, true).await?;
    let (store, agent) = (crew.desk().store(), service.agent_id.as_str());
    let cap = limits().max_bytes;
    if size == 0 {
        return Err(refused(StatusCode::BAD_REQUEST, "the file is empty"));
    }
    if size > cap {
        return Err(too_large(cap));
    }
    let limiter = state.action_limiter.as_ref();
    let caller = super::person_caller(&person);
    if at == 0 && check_action_rate_limit(limiter, &caller).is_err() {
        return Err(later());
    }
    let name = safe_filename(&name);
    let of = (phone.id(), file);
    let another = || {
        refused(
            StatusCode::CONFLICT,
            "That is another file than the one begun.",
        )
    };
    let (Ok(size), Ok(at)) = (i64::try_from(size), i64::try_from(at)) else {
        return Err(another());
    };
    let piece = Piece {
        name: &name,
        size,
        at,
        bytes,
    };
    let came = store.phone_file_piece(agent, of, piece).await;
    let staged = match came.map_err(|e| unkept(agent, &e))? {
        Came::Has(had) if had < size => return Ok(Json(json!({ "had": had })).into_response()),
        Came::Has(_) => {
            let desk = crew.desk();
            let whole = Whole {
                desk,
                agent,
                of,
                person: &person,
                size,
                sha256: sha256.as_deref(),
            };
            whole.kept(name).await?
        }
        Came::Staged(file) => file,
        Came::Another => return Err(another()),
        Came::Full => {
            return Err(refused(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many files wait here for a message already: send or remove some first.",
            ))
        }
    };
    Ok(Json(json!({ "had": size, "file": staged })).into_response())
}

/// The file `of`, all of whose pieces are here, for `agent`: a file of
/// `person`'s.
struct Whole<'a> {
    desk: &'a Desk,
    agent: &'a str,
    of: Named,
    person: &'a str,
    size: i64,
    sha256: Option<&'a str>,
}

impl Whole<'_> {
    /// Put in its agent's store as `name`, by one at a time: whoever else
    /// asks meanwhile is told to ask again.
    async fn kept(&self, name: String) -> Result<Attachment, Response> {
        let (store, by) = (self.desk.store(), Uuid::new_v4());
        let begins = store.phone_file_staging(self.agent, self.of, by).await;
        if !begins.map_err(|e| unkept(self.agent, &e))? {
            return Err(later());
        }
        let mut said = JoinSet::new();
        said.spawn(goes_on(
            self.desk.clone(),
            self.agent.to_string(),
            self.of,
            by,
        ));
        let staged = self.staged(name).await;
        if staged.is_err() {
            let over = store.phone_file_unstaged(self.agent, self.of, by).await;
            over.unwrap_or_else(|e| drop(unkept(self.agent, &e)));
        }
        staged
    }

    async fn staged(&self, name: String) -> Result<Attachment, Response> {
        let Self {
            desk,
            agent,
            of,
            person,
            size,
            sha256,
        } = *self;
        let store = desk.store();
        let artifacts = global_store().ok_or_else(later)?;
        let cap = limits().max_bytes;
        let pieces = stream::try_unfold(0, |at| async move {
            let piece = store.phone_file_bytes(agent, of, at).await?;
            Ok::<_, eyre::Report>(piece.map(|piece| {
                let next = at + piece.len() as i64;
                (piece, next)
            }))
        });
        let staging = artifacts.staging_dir(agent);
        let spooled = spool_to_disk(Box::pin(pieces), staging.as_deref(), &name, cap).await;
        let spooled = spooled.map_err(|e| match e {
            SpoolError::TooLarge => too_large(cap),
            SpoolError::Io(e) => unkept(agent, &e),
        })?;
        // Another copy of the hub had it whole first, and its pieces are gone.
        if i64::try_from(spooled.bytes) != Ok(size) {
            spooled.cleanup();
            return Err(later());
        }
        if let Some(sha256) = sha256 {
            let is = hash_of(spooled.path.clone()).await;
            if !is.as_ref().is_ok_and(|is| is.eq_ignore_ascii_case(sha256)) {
                spooled.cleanup();
                is.map_err(|e| unkept(agent, &e))?;
                tracing::warn!(%agent, "a phone's file came otherwise than it was sent, and is asked for again");
                let dropped = store.phone_file_dropped(agent, of).await;
                dropped.map_err(|e| unkept(agent, &e))?;
                return Err(later());
            }
        }
        let to = UploadFor {
            agent,
            session: None,
            person: Some(person),
            ttl: LOOSE_FOR,
        };
        let staged = stage_upload(artifacts.as_ref(), to, name, spooled)
            .map_err(|(status, why)| refused(status, why))?;
        let (id, file) = (staged.artifact_id.clone(), staged.delivered(agent));
        let file = Attachment::from(&file);
        // An answer that never came may have kept it: the store lets go of it
        // in time if not.
        let kept = store.phone_file_staged(agent, of, &file).await;
        let kept = kept.map_err(|e| unkept(agent, &e))?;
        if kept.as_ref().map(|kept| &kept.artifact_id) != Some(&file.artifact_id) {
            if let Err(e) = artifacts.delete(agent, &id) {
                unkept(agent, &e);
            }
        }
        kept.ok_or_else(|| refused(StatusCode::CONFLICT, "The file was let go of meanwhile."))
    }
}

/// Says for as long as it runs that `by` puts the file `of` together.
async fn goes_on(desk: Desk, agent: String, of: Named, by: Uuid) {
    loop {
        tokio::time::sleep(STAGING_SAID).await;
        if let Err(e) = desk.store().phone_file_staging(&agent, of, by).await {
            unkept(&agent, &e);
        }
    }
}

async fn hash_of(path: std::path::PathBuf) -> eyre::Result<String> {
    tokio::task::spawn_blocking(move || {
        let mut hash = Sha256::new();
        std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
        Ok(hex::encode(hash.finalize()))
    })
    .await?
}

/// The bytes of the file `artifact` of the agent `agent`'s that its phone's
/// person may read, as they may on their computer: of their conversation, or
/// made for them. Never an address elsewhere: the phone may reach no other.
pub(super) async fn get(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path((agent, artifact)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    match reached(&state, &phone, &agent, false).await {
        Ok((_, service, person)) => serve_to(
            &service,
            &super::person_caller(&person),
            &artifact,
            headers.get(header::RANGE),
            false,
        ),
        Err(refused) => refused,
    }
}

/// Lets go of the file `file` the phone gave for the agent `agent`: a 409
/// while a message that is still to be given carries it, or once the agent
/// has it.
pub(super) async fn remove(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path((agent, file)): Path<(String, Uuid)>,
) -> Response {
    let (crew, service, _) = match reached(&state, &phone, &agent, false).await {
        Ok(reached) => reached,
        Err(refused) => return refused,
    };
    let (store, agent) = (crew.desk().store(), service.agent_id.as_str());
    match store.phone_file_dropped(agent, (phone.id(), file)).await {
        Ok(true) => {
            tidies(crew.desk());
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => refused(StatusCode::CONFLICT, "A message carries that file."),
        Err(e) => unkept(agent, &e),
    }
}

/// The files a phone's message carries, whole in its agent's store, by the
/// ids the phone gave them: its agent has them once they are
/// [handed over](Self::handed_over).
#[derive(Debug, Default)]
pub(crate) struct Carried(Vec<(Uuid, Attachment)>);

impl Carried {
    /// The files `ids` of the phone's, on its message `of` to `agent`.
    pub(super) async fn on(
        store: &DeskStore,
        agent: &str,
        of: Named,
        ids: &[Uuid],
    ) -> Result<Self, Response> {
        if ids.is_empty() {
            return Ok(Self::default());
        }
        let on = store.phone_files_on(agent, of, ids).await;
        on.map_err(|e| unkept(agent, &e))?
            .map(Self)
            .ok_or_else(|| refused(StatusCode::CONFLICT, GONE))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Keeps, before the agent of `service` is given them with the message
    /// `of`, that it has them, in the conversation `dm`: as that message is
    /// to carry them. An error when one was let go of meanwhile.
    pub(crate) async fn handed_over(
        &self,
        store: &DeskStore,
        service: &AgentService,
        dm: &Session,
        of: Named,
    ) -> eyre::Result<Handed> {
        let by = Uuid::new_v4();
        if self.is_empty() {
            return Ok(Handed {
                files: Vec::new(),
                by,
            });
        }
        let agent = service.agent_id.as_str();
        let ids: Vec<Uuid> = self.0.iter().map(|(id, _)| *id).collect();
        let all = store.phone_files_given(agent, of, &ids, by).await?;
        eyre::ensure!(all, "a file of a phone's message was let go of");
        let staged: Vec<StagedFile> = self.0.iter().filter_map(|(_, f)| staged_as(f)).collect();
        file_under(agent, dm, Origin::You, &staged, None).await;
        let named = |(_, f): &(Uuid, Attachment)| {
            SessionAttachment::from_artifact(&f.filename, &f.media_type, &f.artifact_id)
        };
        let files = self.0.iter().map(named).collect();
        Ok(Handed { files, by })
    }
}

/// The files of a phone's message as it is to carry them, once they are its
/// agent's.
pub(crate) struct Handed {
    pub files: Vec<SessionAttachment>,
    /// The attempt to give them, which alone may say that it came to nothing.
    pub by: Uuid,
}

fn staged_as(file: &Attachment) -> Option<StagedFile> {
    Some(StagedFile {
        artifact_id: ArtifactId::parse(&file.artifact_id).ok()?,
        media_type: file.media_type.clone(),
        filename: file.filename.clone(),
        caption: None,
        described: Described {
            size: file.size,
            width: file.width,
            height: file.height,
        },
    })
}

/// Deletes what was let go of from its store, with all that was made of it.
/// What can't be deleted is tried again the next time.
async fn deleted(store: &DeskStore) {
    let Some(artifacts) = global_store() else {
        return;
    };
    let mut gone = match store.phone_files_gone().await {
        Ok(gone) => gone,
        Err(e) => return undeleted(&e),
    };
    while let Some(next) = gone.pop() {
        let deleted = match ArtifactId::parse(&next.artifact) {
            Ok(id) => artifacts.delete(&next.agent, &id),
            Err(_) => Ok(()),
        };
        let forgotten = match deleted {
            Ok(()) => store.phone_file_deleted(&next).await,
            Err(e) => Err(e),
        };
        match forgotten {
            Ok(thumbnail) => gone.extend(thumbnail),
            Err(e) => {
                undeleted(&e);
                if let Err(e) = store.phone_file_undeleted(&next).await {
                    undeleted(&e);
                }
            }
        }
    }
}

fn undeleted(e: &eyre::Report) {
    tracing::warn!(error = %format!("{e:#}"), "phones' files that are over weren't deleted yet");
}

/// Lets go of the phones' files that are over.
pub(super) async fn tidied(store: &DeskStore) {
    if let Err(e) = store.phone_files_over().await {
        undeleted(&e);
    }
    deleted(store).await;
}

/// [`tidied`], while whoever asks goes on.
pub(super) fn tidies(desk: &Desk) {
    let desk = desk.clone();
    tokio::spawn(async move { tidied(desk.store()).await });
}

/// Lets go of the phones' files as they are over: each time a phone changes,
/// and every so often.
pub(crate) fn start(desk: Desk, cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut phones = desk.store().phones_moved();
        while !cancel.is_cancelled() {
            tidied(desk.store()).await;
            tokio::select! {
                () = cancel.cancelled() => {}
                _ = phones.changed() => {}
                () = tokio::time::sleep(TIDIED_EVERY) => {}
            }
        }
    });
}
