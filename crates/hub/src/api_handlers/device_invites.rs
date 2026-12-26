//! A person's computer connecting their phone, with nothing to type and no
//! sign-in on the phone.
//!
//! Desk, once its person said yes there, invites whoever holds a secret, by
//! the secret's hash. The phone made that secret and joins here itself, so
//! no token of either passes through the other. The phone is then the same
//! person's device, for as long as the computer that let it in is one
//! ([`workforce_pairing::LetIn`]).
//!
//! - `POST /api/pair/device/vouch`: the computer invites.
//! - `POST /api/pair/device/join`: the phone joins with its secret.
//! - `POST /api/pair/device/vouch/end`: the computer ends what it let in.
//!
//! The computer's two take its token in `Authorization` with [`NATIVE`],
//! which Desk's native side sends.
//!
//! Off unless `[pairing] desk_connects_phones = true`: turn it on once every
//! copy of the hub is updated. `who_can_connect` holds as on every other way
//! to connect a device.

use std::sync::Arc;

use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};
use workforce_identity::store::IdentityStore;
use workforce_identity::types::{Identity, IdentityStatus};
use workforce_pairing::types::{WhoCanConnect, DEFAULT_DEVICE_KIND};
use workforce_pairing::{
    ApprovedDevice, DevicePairingService, JoinRefused, JoiningPerson, TokenMatch,
};

use super::device_pairing::ADMINS_ONLY;
use crate::device_link::{self, DeviceApproval};
use crate::gateway::GatewayState;

/// Sent by Desk's native side alone.
pub const NATIVE: &str = "x-desk-native";

/// The longest name a phone gives itself.
const NAME_MAX: usize = 64;

/// Why a request was refused: a code for the device, and words for its
/// person.
struct Refused {
    status: StatusCode,
    code: &'static str,
    said: &'static str,
}

const fn refused(status: StatusCode, code: &'static str, said: &'static str) -> Refused {
    Refused { status, code, said }
}

const SIGNED_OUT: Refused = refused(
    StatusCode::UNAUTHORIZED,
    "signed_out",
    "Desk on this computer has to sign in to this workspace again.",
);
const NOT_DESK: Refused = refused(
    StatusCode::FORBIDDEN,
    "not_desk",
    "Only Desk on a person's own computer can connect their phone.",
);
const ONLY_ADMINS: Refused = refused(StatusCode::FORBIDDEN, "admins_only", ADMINS_ONLY);
const SUSPENDED: Refused = refused(
    StatusCode::FORBIDDEN,
    "suspended",
    "Your account is suspended, so it can't connect a device.",
);
const NOT_INVITED: Refused = refused(
    StatusCode::FORBIDDEN,
    "not_invited",
    "This phone isn't invited, or its invitation ran out. Ask your computer again.",
);
const USED: Refused = refused(
    StatusCode::CONFLICT,
    "used",
    "That invitation was used already or ran out. Make a new one.",
);
const NOT_YOURS: Refused = refused(
    StatusCode::CONFLICT,
    "not_yours",
    "This phone is already connected to another account here. Disconnect it first.",
);
const TOO_MANY: Refused = refused(
    StatusCode::CONFLICT,
    "too_many",
    "Your computers have connected as many phones as they can here.",
);
const NOT_HERE: Refused = refused(
    StatusCode::NOT_FOUND,
    "not_here",
    "This workspace asks each phone to sign in itself.",
);
const UNREADABLE: Refused = refused(
    StatusCode::BAD_REQUEST,
    "unreadable",
    "That request can't be read.",
);
const UNAVAILABLE: Refused = refused(
    StatusCode::SERVICE_UNAVAILABLE,
    "unavailable",
    "This workspace couldn't check that just now. Try again in a moment.",
);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let body = json!({ "error": self.code, "message": self.said });
        (self.status, Json(body)).into_response()
    }
}

impl From<Refused> for Response {
    fn from(refused: Refused) -> Self {
        refused.into_response()
    }
}

/// A store that couldn't answer, which is never taken for "no one".
fn unavailable(e: eyre::Report) -> Refused {
    warn!(error = %e, "Connecting a phone couldn't be checked");
    UNAVAILABLE
}

/// What letting a phone in needs of this hub.
struct Parts<'a> {
    pairing: &'a DevicePairingService,
    identities: &'a dyn IdentityStore,
}

fn parts(state: &GatewayState) -> Result<Parts<'_>, Refused> {
    Ok(Parts {
        pairing: state.device_pairing.as_deref().ok_or(NOT_HERE)?,
        identities: state.identity_store.as_deref().ok_or(NOT_HERE)?,
    })
}

/// [`parts`], where this hub lets phones in this way.
fn parts_if_on(state: &GatewayState) -> Result<Parts<'_>, Refused> {
    let parts = parts(state)?;
    let is_on = parts.pairing.config().desk_connects_phones;
    is_on.then_some(parts).ok_or(NOT_HERE)
}

impl Parts<'_> {
    /// The person whose computer `device_id` is.
    fn owner(&self, device_id: &str) -> Result<Option<Identity>, Refused> {
        device_link::desktop_holder(self.identities, device_id).map_err(unavailable)
    }

    /// Whether `person` may have their phone connected this way.
    fn may_let_in(&self, person: &Identity) -> Result<(), Refused> {
        let config = self.pairing.config();
        let admin = crate::authz::is_effective_admin(person.role, person.status);
        if person.status == IdentityStatus::Suspended {
            return Err(SUSPENDED);
        }
        if config.who_can_connect == WhoCanConnect::Admins && !admin {
            return Err(ONLY_ADMINS);
        }
        Ok(())
    }

    /// The computer asking, and its person: by its own current token, and
    /// never one that was let in by another itself.
    async fn computer(&self, headers: &HeaderMap) -> Result<(ApprovedDevice, Identity), Refused> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(SIGNED_OUT)?;
        let (device, slot) = self
            .pairing
            .validate_token_with_match_async(token.to_string())
            .await
            .map_err(unavailable)?
            .ok_or(SIGNED_OUT)?;
        let native = headers.get(NATIVE).is_some_and(|v| v == "1");
        if !native || !matches!(slot, TokenMatch::Current) || device.let_in.is_some() {
            return Err(NOT_DESK);
        }
        let owner = self.owner(&device.id)?.ok_or(NOT_DESK)?;
        Ok((device, owner))
    }
}

/// `text` when it is 32 bytes in lower-case hex, as a hash and a secret are.
fn hex(text: String) -> Result<String, Refused> {
    let digits = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let well_formed = text.len() == 64 && text.bytes().all(digits);
    well_formed.then_some(text).ok_or(UNREADABLE)
}

/// `text` when it can be a device's lasting id, as Desk makes them.
fn client_id_of(text: String) -> Result<String, Refused> {
    let well_formed = (16..=64).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    well_formed.then_some(text).ok_or(UNREADABLE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vouch {
    /// The hash of the secret the phone holds.
    secret_hash: String,
    /// What names this phone at this workspace, and nowhere else.
    r#for: String,
    /// What the computer pairs again as: one approved before computers had
    /// one is known by it from now on.
    client_id: Option<String>,
}

/// `POST /api/pair/device/vouch`.
pub async fn vouch(
    headers: HeaderMap,
    State(state): State<Arc<GatewayState>>,
    Json(asked): Json<Vouch>,
) -> Result<Response, Response> {
    let parts = parts_if_on(&state)?;
    let (computer, person) = parts.computer(&headers).await?;
    parts.may_let_in(&person)?;
    let (secret_hash, key) = (hex(asked.secret_hash)?, hex(asked.r#for)?);
    let client_id = asked.client_id.map(client_id_of).transpose()?;
    let id = person.id.to_string();
    crate::gateway::pairing_limit(&state, |limits| limits.invite(&id))
        .await
        .map_err(crate::gateway::rate_limited_response)?;
    if let Some(client_id) = client_id.filter(|_| computer.client_id.is_none()) {
        parts
            .pairing
            .name_client_async(computer.id.clone(), client_id)
            .await
            .map_err(unavailable)?;
    }
    let until = parts
        .pairing
        .invite_async(computer.id.clone(), id.clone(), key, secret_hash)
        .await
        .map_err(unavailable)?
        .ok_or(USED)?;
    info!(identity_id = %id, device_id = %computer.id, "A computer invited its person's phone");
    let left = (until - chrono::Utc::now()).num_seconds().max(0);
    Ok((StatusCode::CREATED, Json(json!({ "expires_in": left }))).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct End {
    r#for: String,
}

/// `POST /api/pair/device/vouch/end`: whatever the settings say now, so what
/// was let in can always be ended.
pub async fn end(
    headers: HeaderMap,
    State(state): State<Arc<GatewayState>>,
    Json(asked): Json<End>,
) -> Result<Response, Response> {
    let parts = parts(&state)?;
    let (computer, person) = parts.computer(&headers).await?;
    let ended = parts
        .pairing
        .revoke_let_in_as_async(device_link::devices_of(&person), hex(asked.r#for)?)
        .await
        .map_err(unavailable)?;
    info!(identity_id = %person.id, device_id = %computer.id, ended, "A computer ended the phone it let in");
    Ok(Json(json!({ "ended": ended })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Join {
    secret: String,
    /// The phone's own lasting id at this workspace.
    client_id: uuid::Uuid,
    device_name: String,
}

/// `POST /api/pair/device/join`: the secret alone says who is let in.
pub async fn join(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    State(state): State<Arc<GatewayState>>,
    Json(asked): Json<Join>,
) -> Result<Response, Response> {
    let client = state.trusted_proxies.limit_key(Some(peer), &headers);
    crate::gateway::pairing_limit(&state, |limits| limits.ask(client))
        .await
        .map_err(crate::gateway::rate_limited_response)?;
    let (approval, person) = joined(&state, asked)
        .await
        .inspect_err(|why| info!(reason = why.code, "A phone was not let in"))?;
    let body = json!({
        "token": approval.token,
        "expires_at": approval.device.expires_at.map(|at| at.to_rfc3339()),
        "identity": device_link::identity_summary(&person),
        "name": crate::gateway::workspace_name(&state, &headers),
    });
    let mut answer = Json(body).into_response();
    answer
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(answer)
}

async fn joined(state: &GatewayState, asked: Join) -> Result<(DeviceApproval, Identity), Refused> {
    let parts = parts_if_on(state)?;
    let secret = hex(asked.secret)?;
    let name = asked.device_name.trim();
    if name.is_empty() || name.chars().count() > NAME_MAX || name.chars().any(char::is_control) {
        return Err(UNREADABLE);
    }
    let invited_by = parts
        .pairing
        .invited_by_async(&secret)
        .await
        .map_err(unavailable)?
        .ok_or(NOT_INVITED)?;
    let person = parts.owner(&invited_by)?.ok_or(NOT_INVITED)?;
    parts.may_let_in(&person)?;

    let devices = device_link::devices_of(&person);
    let phones = devices
        .iter()
        .filter(|id| device_link::held_as(&person, DEFAULT_DEVICE_KIND, id))
        .cloned()
        .collect();
    let (device, token) = parts
        .pairing
        .join_async(
            &secret,
            asked.client_id.to_string(),
            name.to_string(),
            crate::jwt::device_scopes(),
            JoiningPerson {
                id: person.id.to_string(),
                devices,
                phones,
            },
        )
        .await
        .map_err(unavailable)?
        .map_err(|why| match why {
            JoinRefused::NotInvited => NOT_INVITED,
            JoinRefused::NotYours => NOT_YOURS,
            JoinRefused::TooMany => TOO_MANY,
        })?;
    device_link::link_or_revoke(
        parts.pairing,
        parts.identities,
        person.id,
        &device.id,
        DEFAULT_DEVICE_KIND,
    )
    .await
    .map_err(unavailable)?;

    let approval = DeviceApproval {
        device,
        token,
        device_kind: DEFAULT_DEVICE_KIND.to_string(),
        link: Some((person.id.to_string(), "identity")),
    };
    device_link::audit_device_pair("desk", Some(&format!("device:{invited_by}")), &approval);
    Ok((approval, person))
}
