//! The key a person's agents speak with, for their own phone to ask the
//! provider itself: Fish Audio's voice key, and no other key.
//!
//! It is the one route that hands a phone a key. It is served over a paired
//! phone's link alone, to a phone read at that moment to be let in, and only
//! where the phone's person is the hub's one administrator: the key is the
//! hub's, so where several run it, whose it is can't be told. The phone says
//! what it has as a hash, so a key crosses only when it is new to it. Each
//! handover is audited, never with the key, and none is logged.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use eyre::ContextCompat as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use workforce_desk::phone::Phone;
use workforce_desk::SpeechProvider;
use workforce_identity::store::IdentityFilter;
use workforce_identity::types::{IdentityRole, IdentityStatus};
use zeroize::Zeroizing;

use crate::desk_driver::speech_key_path;
use crate::gateway::GatewayState;
use crate::rate_limit::IdentityActionLimiter;

/// What a hub declares whose phones may have the voice key.
pub const FEATURE: &str = "desk.phone_voice_key";

const PROVIDER: SpeechProvider = SpeechProvider::FishAudio;

/// How often one phone asks, at most, a minute.
static ASKS: LazyLock<IdentityActionLimiter> =
    LazyLock::new(|| IdentityActionLimiter::new(20, Duration::from_secs(60)));

#[derive(Deserialize)]
pub(super) struct Asks {
    /// The SHA-256 of the key the phone has, in hex, if it has one.
    #[serde(default)]
    has: Option<String>,
}

/// What the phone is told of the key. That there is none is said only where
/// that was read: a phone forgets its key for it.
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Told<'a> {
    Key { provider: &'a str, key: &'a str },
    Same,
    None,
}

fn refused(status: StatusCode, code: &str, error: &str) -> Response {
    (status, Json(json!({ "error": error, "code": code }))).into_response()
}

fn unread(why: &eyre::Report) -> Response {
    tracing::warn!(error = %format!("{why:#}"), "a phone wasn't told of its voice key: it couldn't be read, or its audit row written");
    refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "key_unread",
        "Desk couldn't read the key just now. Try again.",
    )
}

/// Whether this hub has one active administrator. A phone is let in only
/// while its person is one, so that is who it is. They are counted, as a list
/// may leave out those it can't read.
fn is_run_by_one(state: &GatewayState) -> eyre::Result<bool> {
    let people = state.identity_store.as_ref();
    let administrators = IdentityFilter {
        role: Some(IdentityRole::SystemAdmin),
        status: Some(IdentityStatus::Active),
        ..IdentityFilter::default()
    };
    let count = people
        .wrap_err("the hub keeps no people")?
        .count_filtered(&administrators)?;
    Ok(count == 1)
}

/// The voice key as the vault's own store has it; None only when there is
/// none.
fn kept(state: &GatewayState) -> eyre::Result<Option<Zeroizing<String>>> {
    let vault = state.vault.as_ref().wrap_err("the hub keeps no vault")?;
    let key = vault.stored(&speech_key_path(PROVIDER.name()))?;
    let key = key.map(|key| Zeroizing::new(key.trim().to_string()));
    Ok(key.filter(|key| !key.is_empty()))
}

/// `POST /api/desk/voices/key`.
pub(super) async fn key(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    asks: Result<Json<Asks>, JsonRejection>,
) -> Response {
    let mut answer = answers(state, &phone, asks).await;
    answer
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    answer
}

async fn answers(
    state: Arc<GatewayState>,
    phone: &Phone,
    asks: Result<Json<Asks>, JsonRejection>,
) -> Response {
    let person = match phone.standing().await {
        Ok(allowed) => allowed.person,
        Err(why) => return why.into_response(),
    };
    let Ok(Json(Asks { has })) = asks else {
        return refused(StatusCode::BAD_REQUEST, "invalid", "That can't be read.");
    };
    if ASKS.check_and_record(&phone.id().to_string()).is_err() {
        return refused(
            StatusCode::TOO_MANY_REQUESTS,
            "busy",
            "This phone asked too often just now.",
        );
    }
    let reads = Arc::clone(&state);
    let read = tokio::task::spawn_blocking(move || {
        Ok::<_, eyre::Report>(match is_run_by_one(&reads)? {
            true => Some(kept(&reads)?),
            false => None,
        })
    });
    let key =
        match read.await.map_err(eyre::Report::from) {
            Ok(Ok(Some(key))) => key,
            Ok(Ok(None)) => return refused(
                StatusCode::FORBIDDEN,
                "key_not_yours",
                "This phone's person isn't the only one who runs this hub, so its key stays there.",
            ),
            Ok(Err(why)) | Err(why) => return unread(&why),
        };
    let Some(key) = key else {
        return Json(Told::None).into_response();
    };
    let hash = hex::encode(Sha256::digest(key.as_bytes()));
    if has.is_some_and(|has| has.eq_ignore_ascii_case(&hash)) {
        return Json(Told::Same).into_response();
    }
    // It may have been removed while that was read, or its person be an
    // administrator no more.
    if let Err(why) = phone.standing().await {
        return why.into_response();
    }
    let id = phone.id();
    let audited = tokio::task::spawn_blocking(move || audit(&state, &person, id));
    match audited.await.map_err(eyre::Report::from) {
        Ok(Ok(())) => {}
        Ok(Err(why)) | Err(why) => return unread(&why),
    }
    let provider = PROVIDER.name();
    Json(Told::Key {
        provider,
        key: &key,
    })
    .into_response()
}

/// One `sentinel.audit` line and one `audit_log` row for the key handed over
/// to `phone`, never with its value. Without the row it isn't handed over.
fn audit(state: &GatewayState, person: &str, phone: Uuid) -> eyre::Result<()> {
    let said = "Your Fish Audio voice key was handed over to your phone";
    let detail = json!({
        "summary": said,
        "identity_id": person,
        "phone": phone,
        "connector": PROVIDER.name(),
    });
    let telemetry = state.telemetry_store.as_ref();
    telemetry
        .wrap_err("the hub keeps no audit log")?
        .record_audit(
            &format!("user:{person}"),
            "desk.phone_voice_key",
            &format!("desk_phone_voice_key:{}", PROVIDER.name()),
            Some(&detail.to_string()),
            workforce_common::admin::AuditOutcome::Success,
        )?;
    tracing::info!(
        target: "sentinel.audit",
        identity_id = %person,
        phone = %phone,
        "desk.phone_voice_key: {said}"
    );
    Ok(())
}
