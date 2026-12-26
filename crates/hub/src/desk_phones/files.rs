//! The files a phone's messages carry, and those of its person's
//! conversations it is shown. One is given in pieces small enough for a
//! phone's request, kept where every copy of the hub has them
//! ([`workforce_desk::phone_file_store`]) until it is whole and in its
//! agent's store, as an upload from Desk is. Until a message carries it, it
//! goes with its phone, or when the phone lets go of it.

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
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_agent::artifacts::{global_store, ArtifactId};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::SessionAttachment;
use workforce_desk::attachments::{Attachment, Origin};
use workforce_desk::phone::Phone;
use workforce_desk::phone_file_store::{Came, LetGo, Piece, KEPT_DAYS};
use workforce_desk::phone_message_store::Named;
use workforce_desk::store::DeskStore;

use super::reach::{Reach, Unreached};
use super::say::{finishes, refused};
use crate::desk_attachments::{
    file_under, limits, safe_filename, serve_to, stage_upload, too_large, Described, StagedFile,
    UploadFor,
};
use crate::desk_crew::CrewHub;
use crate::gateway::GatewayState;
use crate::serve::AgentService;
use crate::session_handlers::{spool_to_disk, SpoolError};

/// What a computer that takes a phone's files, and gives it those of its
/// conversations, offers its phones.
pub(crate) const FEATURE: &str = "desk.phone_files";

/// How long an agent's store keeps a file no message carries: past when it
/// is let go of here.
const LOOSE_FOR: Duration = Duration::from_secs((KEPT_DAYS as u64 + 1) * 24 * 60 * 60);
const TIDIED_EVERY: Duration = Duration::from_secs(60 * 60);

const UNKEPT: &str = "Desk couldn't take the file just now. Try again.";
const GONE: &str = "A file of this message isn't here any more. Attach it again.";

#[derive(Debug, Deserialize)]
pub(super) struct Part {
    name: String,
    size: u64,
    at: u64,
}

fn unkept(agent: &str, e: &eyre::Report) -> Response {
    tracing::warn!(%agent, error = %format!("{e:#}"), "a phone's file for an agent wasn't kept");
    refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT)
}

/// The agent `agent`, if `phone` reaches it, and `talks` with it when it is
/// to, with the crew it is of and the phone's person.
async fn reached(
    state: &GatewayState,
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
    state: &GatewayState,
    phone: &Phone,
    agent: &str,
    file: Uuid,
    Part { name, size, at }: Part,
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
        Came::Has(_) => whole(store, agent, of, &person, name).await?,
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

/// The file `of`, all of whose pieces are here, put in `agent`'s store as
/// `name`: a file of `person`'s.
async fn whole(
    store: &DeskStore,
    agent: &str,
    of: Named,
    person: &str,
    name: String,
) -> Result<Attachment, Response> {
    let artifacts = global_store()
        .ok_or_else(|| refused(StatusCode::SERVICE_UNAVAILABLE, "no artifact store"))?;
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
    if spooled.bytes == 0 {
        spooled.cleanup();
        return Err(refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT));
    }
    let to = UploadFor {
        agent,
        session: None,
        person: Some(person),
        ttl: LOOSE_FOR,
    };
    let staged = stage_upload(artifacts.as_ref(), to, name, spooled)?;
    let file = Attachment::from(&staged.delivered(agent));
    let kept = store.phone_file_staged(agent, of, &file).await;
    if !matches!(&kept, Ok(Some(kept)) if kept.artifact_id == file.artifact_id) {
        delete(agent, &file.artifact_id);
    }
    kept.map_err(|e| unkept(agent, &e))?
        .ok_or_else(|| refused(StatusCode::CONFLICT, "The file was let go of meanwhile."))
}

/// The bytes of the file `artifact` of the person's conversation with the
/// agent `agent`, never an address elsewhere: the phone may reach no other.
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

/// Lets go of the file `file` the phone gave for the agent `agent`, unless a
/// message carries it.
pub(super) async fn remove(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path((agent, file)): Path<(String, Uuid)>,
) -> Response {
    let (crew, service, _) = match reached(&state, &phone, &agent, false).await {
        Ok(reached) => reached,
        Err(refused) => return refused,
    };
    let agent = service.agent_id.as_str();
    let dropped = crew
        .desk()
        .store()
        .phone_file_dropped(agent, (phone.id(), file));
    match dropped.await {
        Ok(dropped) => {
            dropped.iter().for_each(gone);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => unkept(agent, &e),
    }
}

/// The files `ids` of the phone's, on its message `of` to the agent of
/// `service`, and kept with `person`'s conversation from now on.
pub(super) async fn carried(
    crew: &CrewHub,
    service: &AgentService,
    person: &str,
    of: Named,
    ids: &[Uuid],
) -> Result<Vec<SessionAttachment>, Response> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let agent = service.agent_id.as_str();
    let on = crew.desk().store().phone_files_on(agent, of, ids).await;
    let files = on
        .map_err(|e| unkept(agent, &e))?
        .ok_or_else(|| refused(StatusCode::CONFLICT, GONE))?;
    let dm = service
        .sessions
        .get_or_create(DESK_CHANNEL, person, agent)
        .map_err(|e| unkept(agent, &e))?;
    let staged: Vec<StagedFile> = files.iter().filter_map(staged_as).collect();
    file_under(agent, &dm, Origin::You, &staged, None).await;
    let named = |f: &Attachment| {
        SessionAttachment::from_artifact(&f.filename, &f.media_type, &f.artifact_id)
    };
    Ok(files.iter().map(named).collect())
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

fn delete(agent: &str, artifact: &str) {
    let deleted = global_store()
        .zip(ArtifactId::parse(artifact).ok())
        .map_or(Ok(()), |(store, id)| store.delete(agent, &id));
    if let Err(e) = deleted {
        tracing::warn!(%agent, error = %format!("{e:#}"), "a phone's file wasn't deleted yet");
    }
}

fn gone(LetGo { agent, artifact }: &LetGo) {
    delete(agent, artifact);
}

/// Lets go of the phones' files that are over.
pub(super) async fn tidied(store: &DeskStore) {
    match store.phone_files_over().await {
        Ok(over) => over.iter().for_each(gone),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "phones' files that are over weren't let go of yet");
        }
    }
}

/// Lets go of the phones' files as they are over: each time a phone changes,
/// and every so often.
pub(crate) fn start(desk: workforce_desk::Desk, cancel: CancellationToken) {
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
