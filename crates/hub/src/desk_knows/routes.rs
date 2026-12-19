//! The routes a person's Desk shares their work with an agent here by.
//!
//! - `POST /api/me/desk-knows-tokens` `{agent_id, engine: {id, name,
//!   public_key}}` (**the paired device's own token alone**): mints a `wfk_`
//!   token for that agent, replacing the one this device held for it.
//!   Answers it once.
//! - `DELETE /api/me/desk-knows-tokens/{id}` (the device): revokes one it
//!   minted. Taken even while `[desk_knows]` is off.
//! - `DELETE /api/me/desk-knows-tokens/engines/{engine}` (the device): revokes
//!   every one this device minted for that engine, so a Desk that is taken
//!   away (a machine removed) shares no more even where it can't be reached.
//! - `POST /api/desk-knows/revoke` (**the `wfk_` token alone**): the token
//!   ends itself, for the Desk that held it to unlink the agent. Taken
//!   whatever the settings say or the person's state: it only narrows.
//! - `POST /api/desk-knows/push` `{items: [{kind, ref, session?, group?, at,
//!   body}]}` (**the `wfk_` token alone**): keeps them for the person, the
//!   agent and the device. At most [`MAX_ITEMS`] items and [`MAX_BODY`]
//!   bytes.
//! - `POST /api/desk-knows/forget` `{items?: [[kind, ref]], sessions?,
//!   kinds?, all?}` (the token): deletes what it covers of its Desk's
//!   copies, and of those a Desk before it on another device sent from the
//!   same engine, no longer linked ([`departed`]). Taken even while
//!   `[desk_knows]` is off or the agent no longer accepts, so what was
//!   shared can always be taken back.
//! - `GET /api/desk-knows/status` (the token): what is kept, by kind.
//! - `POST /api/desk-knows/handed` (the token, of the person's own
//!   computer's Desk alone): the requests the person handed its boss
//!   through this agent, for it to take ([`super::handed`]).
//! - `POST /api/desk-knows/handed/{id}/say` `{text}` (the token): Desk's
//!   word on one of them, told where the person asked it.
//!
//! Each push and forget is one `sentinel.audit` line and audit row, with
//! counts and never content.

// A refusal is the route's own answer, returned as it is.
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;
use uuid::Uuid;

use workforce_common::settings::{AgentWorkspaceConfig, DeskKnowsConfig};
use workforce_identity::remote_mcp_token::{
    self, DeskLink, RemoteMcpToken, TokenScope, DESK_KNOWS_TOKEN_PREFIX, DEVICE_SCOPE_PREFIX,
};
use workforce_identity::types::IdentityStatus;

use super::handed::Said;
use super::store::{Forget, Item, KnowsStore, Owner};
use crate::api_handlers::my_settings::enforce_action_rate_limit;
use crate::api_handlers::remote_mcp_tokens::paired_device;
use crate::boss_links::engine_key::EnginePublicKey;
use crate::gateway::GatewayState;

/// The most items one push may carry.
pub const MAX_ITEMS: usize = 256;
/// The most bytes one push may be.
pub const MAX_BODY: usize = 1024 * 1024;
/// The longest one item's text may be, in characters.
pub const MAX_TEXT: usize = 80_000;
const MAX_REF: usize = 200;
const MAX_NAME: usize = 200;
const AGENT_ID_MAX: usize = 128;
/// The kinds a Desk shares.
pub const KINDS: [&str; 5] = ["account", "decision", "need", "board", "transcript"];

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

fn config(state: &GatewayState) -> DeskKnowsConfig {
    state
        .registry
        .default_agent()
        .map(|s| s.config.desk_knows.clone())
        .unwrap_or_default()
}

fn store() -> Result<Arc<dyn KnowsStore>, Response> {
    super::installed().ok_or_else(|| {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            "This hub keeps no Desk work: it has no Postgres.",
        )
    })
}

fn disabled() -> Response {
    err(
        StatusCode::FORBIDDEN,
        "This hub's admin has turned off sharing Desk work with its agents.",
    )
}

fn declines() -> Response {
    err(
        StatusCode::FORBIDDEN,
        "That agent doesn't take Desk work here.",
    )
}

/// The agent `agent_id` names when `person` may use it and it accepts Desk
/// work (`[desk_knows] accept`, read each time): its canonical id.
fn knows_agent(state: &GatewayState, person: Uuid, agent_id: &str) -> Result<String, Response> {
    let gone = || {
        err(
            StatusCode::NOT_FOUND,
            "That agent isn't one you can use here.",
        )
    };
    if agent_id.trim().is_empty() || agent_id.chars().count() > AGENT_ID_MAX {
        return Err(gone());
    }
    let service =
        crate::remote_mcp::access::reachable(state, &person.to_string(), Some(agent_id.trim()))
            .map_err(|_| gone())?;
    let live: Vec<String> = state
        .registry
        .agent_ids()
        .iter()
        .map(|a| a.to_string())
        .collect();
    let id = crate::agent_registry::canonical_agent_id(agent_id.trim(), &live)
        .map(str::to_string)
        .ok_or_else(gone)?;
    let accepts = AgentWorkspaceConfig::load(&service.workspace)
        .ok()
        .flatten()
        .is_none_or(|c| c.accepts_desk_knows());
    if !accepts {
        return Err(declines());
    }
    Ok(id)
}

fn tokens(
    state: &GatewayState,
) -> Result<&dyn workforce_identity::remote_mcp_token::RemoteMcpTokenStore, Response> {
    state
        .remote_mcp_tokens
        .as_deref()
        .ok_or_else(|| err(StatusCode::SERVICE_UNAVAILABLE, "This hub keeps no tokens."))
}

#[derive(Deserialize)]
pub struct EngineBody {
    id: String,
    name: String,
    public_key: String,
}

#[derive(Deserialize)]
pub struct MintBody {
    agent_id: String,
    engine: EngineBody,
}

fn plain(text: &str, max: usize) -> Option<&str> {
    let t = text.trim();
    (!t.is_empty() && t.chars().count() <= max && !t.chars().any(char::is_control)).then_some(t)
}

/// Whether a fresh token for `agent` from `device`'s `engine` replaces
/// `t`: a live Desk knows token of the same device, agent and engine.
fn replaced(
    t: &RemoteMcpToken,
    device: &str,
    agent: &str,
    engine: &str,
    now: DateTime<Utc>,
) -> bool {
    t.is_live(now)
        && t.scope() == Some(TokenScope::DeskKnows)
        && t.minted_by_device() == Some(device)
        && t.desk_link
            .as_ref()
            .is_some_and(|l| l.agent_id == agent && l.engine_id == engine)
}

/// An engine's id, as its rows are kept by (`<device>/<engine>`): letters,
/// digits, `-`, `_` and `.`, not dots alone.
fn engine_id_ok(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.chars().all(|c| c == '.')
}

/// Whether a token of engine `engine` is the Desk on the person's own
/// computer: the one that says how the agent hears of their work, and
/// takes the requests they hand its boss.
fn own_computer(engine: Option<&str>) -> bool {
    engine == Some(HOME_ENGINE)
}

/// `GET /api/me/desk-knows-tokens/engines`: that this hub keeps each of
/// the person's engines' tokens and rows apart (Sees K7). A Desk links a
/// machine only with a hub that says so: an older one would replace the
/// person's computer's token with the machine's.
pub async fn engines() -> Response {
    Json(json!({ "engines": true })).into_response()
}

/// `POST /api/me/desk-knows-tokens`.
pub async fn mint(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(body): Json<MintBody>,
) -> Response {
    let cfg = config(&state);
    if !cfg.enabled {
        return disabled();
    }
    // A token that could only be refused is never minted.
    if let Err(r) = store() {
        return r;
    }
    let (device, person) = match paired_device(&state, &headers).await {
        Ok(d) => d,
        Err(r) => return r.into_response(),
    };
    if let Err(r) = enforce_action_rate_limit(&state, &person.to_string()) {
        return r.into_response();
    }
    let active = state
        .identity_store
        .as_ref()
        .and_then(|s| s.get_by_id(person).ok().flatten())
        .is_some_and(|i| i.status == IdentityStatus::Active);
    if !active {
        return err(StatusCode::FORBIDDEN, "You aren't active on this hub.");
    }
    let agent_id = match knows_agent(&state, person, &body.agent_id) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let (Some(engine_id), Some(engine_name)) = (
        plain(&body.engine.id, MAX_NAME).filter(|id| engine_id_ok(id)),
        plain(&body.engine.name, MAX_NAME),
    ) else {
        return err(StatusCode::BAD_REQUEST, "Say the engine's id and name.");
    };
    let Ok(key) = EnginePublicKey::parse(&body.engine.public_key) else {
        return err(StatusCode::BAD_REQUEST, "That isn't an engine key.");
    };
    let store = match tokens(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let now = Utc::now();
    let actor = person.to_string();
    let minted = remote_mcp_token::mint_as(TokenScope::DeskKnows);
    let record = RemoteMcpToken {
        id: Uuid::new_v4(),
        identity_id: person,
        label: format!("Desk work for {agent_id} from {engine_name}"),
        token_hash: minted.hash,
        scopes: vec![
            TokenScope::DeskKnows.key().to_string(),
            format!("{DEVICE_SCOPE_PREFIX}{}", device.id),
        ],
        created_at: now,
        expires_at: now + Duration::days(i64::from(cfg.ttl_days())),
        last_used_at: None,
        revoked_at: None,
        desk_link: Some(DeskLink {
            link_id: Uuid::new_v4(),
            agent_id: agent_id.clone(),
            group_key: String::new(),
            desk_group_key: String::new(),
            group_name: String::new(),
            engine_id: engine_id.to_string(),
            engine_name: engine_name.to_string(),
            engine_public_key: key.to_text(),
        }),
    };
    if let Err(e) = store.create_token(&record) {
        warn!(error = %e, "desk knows token store error");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "token store error");
    }
    // One live token per (device, agent, engine): the fresh one, made first
    // so a failure leaves the old one working, replaces it. A machine's
    // engine holds its own beside the Mac's (Sees K7).
    match store.list_tokens_for_identity(person) {
        Ok(held) => {
            for t in held
                .iter()
                .filter(|t| t.id != record.id && replaced(t, &device.id, &agent_id, engine_id, now))
            {
                if store.revoke_token(t.id, Some(person), now).unwrap_or(false) {
                    crate::boss_links::audit(
                        state.telemetry_store.as_ref(),
                        &actor,
                        "desk_knows.revoke",
                        t,
                        "replaced",
                    );
                }
            }
        }
        Err(e) => {
            warn!(error = %e, "desk knows token store error");
            // The fresh one is held by no one: it goes too.
            let _ = store.revoke_token(record.id, Some(person), now);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "token store error");
        }
    }
    crate::boss_links::audit(
        state.telemetry_store.as_ref(),
        &actor,
        "desk_knows.mint",
        &record,
        "new",
    );
    (
        StatusCode::CREATED,
        Json(json!({
            "id": record.id,
            "token": minted.plaintext,
            "agentId": agent_id,
            "expiresAt": record.expires_at,
        })),
    )
        .into_response()
}

/// `DELETE /api/me/desk-knows-tokens/{id}`: only one this device minted;
/// any other id is "not found", whoever holds it.
pub async fn revoke(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (device, person) = match paired_device(&state, &headers).await {
        Ok(d) => d,
        Err(r) => return r.into_response(),
    };
    let not_found = || err(StatusCode::NOT_FOUND, "No such token.");
    let Ok(id) = id.parse::<Uuid>() else {
        return not_found();
    };
    let store = match tokens(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let held = store
        .list_tokens_for_identity(person)
        .unwrap_or_default()
        .into_iter()
        .find(|t| {
            t.id == id
                && t.scope() == Some(TokenScope::DeskKnows)
                && t.minted_by_device() == Some(device.id.as_str())
        });
    let Some(t) = held else {
        return not_found();
    };
    match store.revoke_token(t.id, Some(person), Utc::now()) {
        Ok(_) => {
            crate::boss_links::audit(
                state.telemetry_store.as_ref(),
                &person.to_string(),
                "desk_knows.revoke",
                &t,
                "device",
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            warn!(error = %e, "desk knows token store error");
            err(StatusCode::INTERNAL_SERVER_ERROR, "token store error")
        }
    }
}

/// `DELETE /api/me/desk-knows-tokens/engines/{engine}`: every live Desk
/// work token this device minted for `engine`, revoked. Only this device's
/// own: a token of another device or engine is never reached.
pub async fn revoke_engine(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(engine): Path<String>,
) -> Response {
    let (device, person) = match paired_device(&state, &headers).await {
        Ok(d) => d,
        Err(r) => return r.into_response(),
    };
    if !engine_id_ok(&engine) {
        return err(StatusCode::BAD_REQUEST, "That isn't an engine's id.");
    }
    let store = match tokens(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let held = match store.list_tokens_for_identity(person) {
        Ok(h) => h,
        Err(e) => {
            warn!(error = %e, "desk knows token store error");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "token store error");
        }
    };
    let now = Utc::now();
    let mut revoked = 0u32;
    let mut failed = false;
    for t in held.iter().filter(|t| {
        t.is_live(now)
            && t.scope() == Some(TokenScope::DeskKnows)
            && t.minted_by_device() == Some(device.id.as_str())
            && t.desk_link.as_ref().is_some_and(|l| l.engine_id == engine)
    }) {
        match store.revoke_token(t.id, Some(person), now) {
            Ok(true) => {
                revoked += 1;
                crate::boss_links::audit(
                    state.telemetry_store.as_ref(),
                    &person.to_string(),
                    "desk_knows.revoke",
                    t,
                    "engine removed",
                );
            }
            Ok(false) => {}
            Err(e) => {
                warn!(error = %e, "desk knows token store error");
                failed = true;
            }
        }
    }
    if failed {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "token store error");
    }
    Json(json!({ "revoked": revoked })).into_response()
}

/// `POST /api/desk-knows/revoke`: the bearer `wfk_` token ends itself. A
/// token this hub doesn't know, or that has ended, is "unauthorized": to
/// the Desk that held it, the same as done.
pub async fn revoke_self(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let unknown = || {
        err(
            StatusCode::UNAUTHORIZED,
            "This hub doesn't know that token, or it has ended.",
        )
    };
    let Some(presented) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .filter(|t| t.starts_with(DESK_KNOWS_TOKEN_PREFIX))
    else {
        return unknown();
    };
    let store = match tokens(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let now = Utc::now();
    let token = match store.get_token_by_hash(&remote_mcp_token::hash_token(presented)) {
        Ok(Some(t)) if t.is_live(now) && t.scope() == Some(TokenScope::DeskKnows) => t,
        Ok(_) => return unknown(),
        Err(e) => {
            warn!(error = %e, "desk knows token lookup failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "This hub couldn't check that token; try again.",
            );
        }
    };
    match store.revoke_token(token.id, Some(token.identity_id), now) {
        Ok(_) => {
            crate::boss_links::audit(
                state.telemetry_store.as_ref(),
                &token.identity_id.to_string(),
                "desk_knows.revoke",
                &token,
                "unlinked",
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            warn!(error = %e, "desk knows token store error");
            err(StatusCode::INTERNAL_SERVER_ERROR, "token store error")
        }
    }
}

/// The engine a Desk on the person's own computer names itself by.
pub const HOME_ENGINE: &str = "local";

/// Whose a token's pushes are: the minting device for the Desk on the
/// person's computer (its own engine), and that device's engine beside it
/// for a machine's (`<device>/<engine>`). Each keeps its own rows, so a
/// machine's forget never takes what the Mac shared, nor the Mac's a
/// machine's (Sees K7).
pub fn source_of(device: &str, engine: &str) -> String {
    if engine == HOME_ENGINE {
        device.to_string()
    } else {
        format!("{device}/{engine}")
    }
}

/// The engine a source is of: none for the Desk on the person's computer.
fn engine_of(source: &str) -> Option<&str> {
    source.split_once('/').map(|(_, engine)| engine)
}

/// The sources of `owner`'s engine in `held` that no Desk still linked
/// sends from: each of their tokens for the agent was revoked, or minted by
/// a device no longer paired to the person. A Desk paired again as a new
/// device sends only what changed since, so what it forgets must reach the
/// copies the one before sent too. A Desk still linked keeps its own, even
/// once its token expired: it may be switched off, and it never sends again
/// what it sent.
pub(super) fn departed(
    state: &GatewayState,
    owner: &Owner,
    held: &[String],
) -> Result<Vec<String>, Response> {
    let unchecked = || {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            "This hub couldn't check your other Desks; Desk will try again.",
        )
    };
    let linked = tokens(state)?
        .list_tokens_for_identity(owner.person)
        .map_err(|e| {
            warn!(error = %e, "desk knows tokens weren't listed");
            unchecked()
        })?
        .into_iter()
        .filter(|t| t.scope() == Some(TokenScope::DeskKnows))
        .filter_map(|t| {
            let link = t.desk_link.as_ref().filter(|l| l.agent_id == owner.agent)?;
            let device = t.minted_by_device()?;
            Some(
                crate::remote_mcp::auth::device_paired(state, device, &t)
                    .map(|paired| paired.then(|| source_of(device, &link.engine_id))),
            )
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| unchecked())?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    Ok(held
        .iter()
        .filter(|s| {
            **s != owner.source
                && engine_of(s) == engine_of(&owner.source)
                && !linked.contains(*s)
        })
        .cloned()
        .collect())
}

/// A `wfk_` token that is live now: whose and for which agent.
pub struct Live {
    pub token: RemoteMcpToken,
    pub owner: Owner,
}

/// Whether the bearer is a live Desk knows token: this hub minted it, it is
/// unrevoked and unexpired, of exactly this kind with its agent, its device
/// still paired, its person active. With `serving`, also `[desk_knows]`
/// enabled and the agent still the person's and still accepting: a forget
/// is taken without them, so what was shared can always be taken back.
pub fn authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
    serving: bool,
) -> Result<Live, Response> {
    let unknown = || {
        err(
            StatusCode::UNAUTHORIZED,
            "This hub doesn't know that token, or it has ended.",
        )
    };
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .filter(|t| t.starts_with(DESK_KNOWS_TOKEN_PREFIX))
        .ok_or_else(unknown)?;
    let store = tokens(state)?;
    let now = Utc::now();
    let token = match store.get_token_by_hash(&remote_mcp_token::hash_token(presented)) {
        Ok(Some(t)) if t.is_live(now) && t.scope() == Some(TokenScope::DeskKnows) => t,
        Ok(_) => return Err(unknown()),
        Err(e) => {
            warn!(error = %e, "desk knows token lookup failed — failing closed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "This hub couldn't check that token; try again.",
            ));
        }
    };
    let (Some(link), Some(device)) = (token.desk_link.clone(), token.minted_by_device()) else {
        return Err(unknown());
    };
    let device = device.to_string();
    crate::remote_mcp::auth::device_still_paired(state, &device, &token).map_err(|_| unknown())?;
    let active = state
        .identity_store
        .as_ref()
        .and_then(|s| s.get_by_id(token.identity_id).ok().flatten())
        .is_some_and(|i| i.status == IdentityStatus::Active);
    if !active {
        return Err(err(
            StatusCode::FORBIDDEN,
            "The person this token is for isn't active here.",
        ));
    }
    if serving {
        if !config(state).enabled {
            return Err(disabled());
        }
        match knows_agent(state, token.identity_id, &link.agent_id) {
            Ok(id) if id == link.agent_id => {}
            Ok(_) => return Err(declines()),
            Err(r) => return Err(r),
        }
    }
    Ok(Live {
        owner: Owner {
            person: token.identity_id,
            source: source_of(&device, &link.engine_id),
            agent: link.agent_id,
        },
        token,
    })
}

#[derive(Deserialize)]
struct PushItem {
    kind: String,
    #[serde(rename = "ref")]
    reference: String,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    group: Option<String>,
    at: DateTime<Utc>,
    body: Value,
}

#[derive(Deserialize)]
struct PushBody {
    #[serde(default)]
    items: Vec<PushItem>,
    /// How the person wants the agent to hear of their work in their own
    /// conversations: `off | live | daily`.
    #[serde(default)]
    digest: Option<String>,
}

/// Whether any string or key in `v` holds a NUL.
fn has_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(a) => a.iter().any(has_nul),
        Value::Object(m) => m.iter().any(|(k, v)| k.contains('\0') || has_nul(v)),
        _ => false,
    }
}

/// The earliest time an item may say it is of.
fn earliest() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(946_684_800, 0).unwrap_or_default()
}

/// One pushed item, checked: a known kind, plain ids, an object body whose
/// text is a string within [`MAX_TEXT`].
fn checked(i: PushItem) -> Result<Item, String> {
    if !KINDS.contains(&i.kind.as_str()) {
        return Err(format!("{:?} isn't a kind Desk shares.", i.kind));
    }
    let reference = plain(&i.reference, MAX_REF).ok_or("Each item needs a short ref.")?;
    let session = match i.session.as_deref() {
        None => None,
        Some(s) => Some(
            plain(s, MAX_REF)
                .ok_or("A session is named by a short id.")?
                .to_string(),
        ),
    };
    let group_name = match i.group.as_deref() {
        None => None,
        Some(g) => Some(
            plain(g, MAX_NAME)
                .ok_or("A group is named in a short line.")?
                .to_string(),
        ),
    };
    let Some(obj) = i.body.as_object() else {
        return Err("Each item's body is an object.".into());
    };
    // Postgres keeps no NUL in JSON: one would fail the whole push, and
    // every retry of it.
    if has_nul(&i.body) {
        return Err("An item's body has a NUL character.".into());
    }
    let now = Utc::now();
    if i.at < earliest() || i.at > now + Duration::days(1) {
        return Err("An item's time is out of range.".into());
    }
    match obj.get("text") {
        Some(Value::String(t)) if t.chars().count() <= MAX_TEXT => {}
        Some(Value::String(_)) => {
            return Err(format!("An item's text is at most {MAX_TEXT} characters."))
        }
        _ => return Err("Each item's body has its text.".into()),
    }
    Ok(Item {
        kind: i.kind,
        reference: reference.to_string(),
        session,
        group_name,
        at: i.at,
        body: i.body,
    })
}

/// `POST /api/desk-knows/push`.
pub async fn push(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let live = match authenticate(&state, &headers, true) {
        Ok(l) => l,
        Err(r) => return r,
    };
    if body.len() > MAX_BODY {
        return err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "A push is at most 1 MiB: send fewer items.",
        );
    }
    let parsed: PushBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(_) => return err(StatusCode::BAD_REQUEST, "That isn't a push Desk makes."),
    };
    if parsed.items.len() > MAX_ITEMS {
        return err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "A push is at most 256 items.",
        );
    }
    let items = match parsed
        .items
        .into_iter()
        .map(checked)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(i) => i,
        Err(why) => return err(StatusCode::BAD_REQUEST, &why),
    };
    if let Some(d) = &parsed.digest {
        if !super::store::DIGESTS.contains(&d.as_str()) {
            return err(StatusCode::BAD_REQUEST, "A digest is off, live or daily.");
        }
    }
    // How the agent hears of it is the person's own computer's to say: a
    // machine's push never sets it (Sees K7).
    let digest = parsed
        .digest
        .as_ref()
        .filter(|_| own_computer(live.token.desk_link.as_ref().map(|l| l.engine_id.as_str())));
    let store = match store() {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Some(d) = digest {
        if let Err(e) = store.set_digest(&live.owner, d, Utc::now()).await {
            warn!(error = %format!("{e:#}"), "keeping how Desk wants its digest failed");
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "This hub couldn't keep that; Desk will try again.",
            );
        }
    }
    match store.push(&live.owner, &items, Utc::now()).await {
        Ok(kept) => {
            crate::boss_links::audit(
                state.telemetry_store.as_ref(),
                &live.owner.person.to_string(),
                "desk_knows.push",
                &live.token,
                &match (digest, kept) {
                    (Some(d), 0) => format!("digest {d}"),
                    (Some(d), _) => format!("{kept} items, digest {d}"),
                    (None, _) => format!("{kept} items"),
                },
            );
            Json(json!({ "kept": kept })).into_response()
        }
        Err(e) => {
            warn!(error = %format!("{e:#}"), "keeping what Desk shared failed");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "This hub couldn't keep that; Desk will try again.",
            )
        }
    }
}

#[derive(Deserialize, Default)]
struct ForgetBody {
    #[serde(default)]
    items: Vec<(String, String)>,
    #[serde(default)]
    sessions: Vec<String>,
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(default)]
    all: bool,
}

/// `POST /api/desk-knows/forget`.
pub async fn forget(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let live = match authenticate(&state, &headers, false) {
        Ok(l) => l,
        Err(r) => return r,
    };
    if body.len() > 4 * MAX_BODY {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "Forget fewer at once.");
    }
    let Ok(f) = serde_json::from_slice::<ForgetBody>(&body) else {
        return err(StatusCode::BAD_REQUEST, "That isn't a forget Desk makes.");
    };
    let forget = Forget {
        items: f.items,
        sessions: f.sessions,
        kinds: f.kinds,
        all: f.all,
    };
    let store = match store() {
        Ok(s) => s,
        Err(r) => return r,
    };
    let failed = |e: eyre::Report| {
        warn!(error = %format!("{e:#}"), "forgetting what Desk shared failed");
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "This hub couldn't forget that yet; Desk will try again.",
        )
    };
    let held = match store.sources(&live.owner.reader()).await {
        Ok(held) => held,
        Err(e) => return failed(e),
    };
    let owners = match departed(&state, &live.owner, &held) {
        Ok(departed) => std::iter::once(live.owner.clone()).chain(departed.into_iter().map(
            |source| Owner {
                source,
                ..live.owner.clone()
            },
        )),
        Err(r) => return r,
    };
    let forgotten: eyre::Result<u64> = async {
        let mut gone = 0;
        for owner in owners {
            gone += store.forget(&owner, &forget).await?;
        }
        Ok(gone)
    }
    .await;
    match forgotten {
        Ok(gone) => {
            crate::boss_links::audit(
                state.telemetry_store.as_ref(),
                &live.owner.person.to_string(),
                "desk_knows.forget",
                &live.token,
                &format!("{gone} items"),
            );
            Json(json!({ "forgotten": gone })).into_response()
        }
        Err(e) => failed(e),
    }
}

/// `GET /api/desk-knows/status`.
pub async fn status(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let live = match authenticate(&state, &headers, false) {
        Ok(l) => l,
        Err(r) => return r,
    };
    let store = match store() {
        Ok(s) => s,
        Err(r) => return r,
    };
    match store.status(&live.owner).await {
        Ok(s) => Json(json!({ "agentId": live.owner.agent, "held": s })).into_response(),
        Err(e) => {
            warn!(error = %format!("{e:#}"), "reading what Desk shared failed");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "This hub couldn't read that; try again.",
            )
        }
    }
}

/// What a Desk taking requests says of those it is delivering still.
#[derive(Deserialize, Default)]
struct TakeBody {
    #[serde(default)]
    delivering: Vec<Uuid>,
}

/// `POST /api/desk-knows/handed` `{delivering}`.
pub async fn take_handed(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    taking(&state, &headers, &body, store).await
}

/// [`take_handed`], over the store `store` gives.
pub(super) async fn taking(
    state: &GatewayState,
    headers: &HeaderMap,
    body: &[u8],
    store: impl FnOnce() -> Result<Arc<dyn KnowsStore>, Response>,
) -> Response {
    let live = match authenticate(state, headers, true) {
        Ok(l) => l,
        Err(r) => return r,
    };
    if !own_computer(live.token.desk_link.as_ref().map(|l| l.engine_id.as_str())) {
        return not_own_computer();
    }
    let Ok(body) = (match body.is_empty() {
        true => Ok(TakeBody::default()),
        false => serde_json::from_slice::<TakeBody>(body),
    }) else {
        return err(
            StatusCode::BAD_REQUEST,
            "Say which requests you are delivering still, by id.",
        );
    };
    let store = match store() {
        Ok(s) => s,
        Err(r) => return r,
    };
    match store
        .take_handed(&live.owner, Utc::now(), &body.delivering)
        .await
    {
        Ok(taken) => Json(json!({
            "handed": taken.iter().map(|h| json!({
                "id": h.id,
                "words": h.words,
                "session": h.session,
                "platform": h.platform,
                "askedAt": h.asked_at,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => {
            warn!(error = %format!("{e:#}"), "handing requests to Desk failed");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "This hub couldn't read them; Desk will try again.",
            )
        }
    }
}

fn not_own_computer() -> Response {
    err(
        StatusCode::FORBIDDEN,
        "Only the Desk on your own computer takes requests and answers them.",
    )
}

#[derive(Deserialize)]
struct SayBody {
    text: String,
}

/// `POST /api/desk-knows/handed/{id}/say`.
pub async fn say_handed(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    saying(&state, id, &headers, &body, store).await
}

/// [`say_handed`], over the store `store` gives.
pub(super) async fn saying(
    state: &GatewayState,
    id: Uuid,
    headers: &HeaderMap,
    body: &[u8],
    store: impl FnOnce() -> Result<Arc<dyn KnowsStore>, Response>,
) -> Response {
    let live = match authenticate(state, headers, true) {
        Ok(l) => l,
        Err(r) => return r,
    };
    if !own_computer(live.token.desk_link.as_ref().map(|l| l.engine_id.as_str())) {
        return not_own_computer();
    }
    let Some(text) = serde_json::from_slice::<SayBody>(body)
        .ok()
        .and_then(|b| plain(&b.text, super::handed::SAY_CHARS).map(str::to_string))
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "Say it in plain text, at most 1 500 characters.",
        );
    };
    let store = match store() {
        Ok(s) => s,
        Err(r) => return r,
    };
    match super::handed::say(state, store.as_ref(), &live.owner.reader(), id, &text).await {
        Ok(Said::Told) => {
            tracing::info!(target: "sentinel.audit", agent = %reader.agent, handed = %id, "Desk's word on a request was told where it was asked");
            Json(json!({ "said": true })).into_response()
        }
        Ok(Said::Unknown) => err(
            StatusCode::NOT_FOUND,
            "This hub has no such request of yours.",
        ),
        Ok(Said::Gone) => err(
            StatusCode::NOT_FOUND,
            "The agent this request went through is gone.",
        ),
        Ok(Said::Spent) => err(
            StatusCode::TOO_MANY_REQUESTS,
            "Desk has said all it may on this request.",
        ),
        Ok(Said::NotPosted) => err(
            StatusCode::BAD_GATEWAY,
            "This hub couldn't post it where the request was asked.",
        ),
        Err(e) => {
            warn!(error = %format!("{e:#}"), "taking Desk's word on a request failed");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "This hub couldn't take that; Desk will try again.",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(v: Value) -> Result<Item, String> {
        checked(serde_json::from_value(v).unwrap())
    }

    fn token(device: &str, agent: &str, engine: &str) -> RemoteMcpToken {
        let now = Utc::now();
        RemoteMcpToken {
            id: Uuid::new_v4(),
            identity_id: Uuid::new_v4(),
            label: String::new(),
            token_hash: String::new(),
            scopes: vec![
                TokenScope::DeskKnows.key().to_string(),
                format!("{DEVICE_SCOPE_PREFIX}{device}"),
            ],
            created_at: now,
            expires_at: now + Duration::days(30),
            last_used_at: None,
            revoked_at: None,
            desk_link: Some(DeskLink {
                link_id: Uuid::new_v4(),
                agent_id: agent.into(),
                group_key: String::new(),
                desk_group_key: String::new(),
                group_name: String::new(),
                engine_id: engine.into(),
                engine_name: "Desk".into(),
                engine_public_key: String::new(),
            }),
        }
    }

    #[test]
    fn a_fresh_token_replaces_only_its_own_engines_for_the_agent() {
        let now = Utc::now();
        let mac = token("d1", "allan", HOME_ENGINE);
        assert!(replaced(&mac, "d1", "allan", HOME_ENGINE, now));
        // A machine's engine keeps its own beside the Mac's.
        assert!(!replaced(&mac, "d1", "allan", "devbox", now));
        assert!(replaced(
            &token("d1", "allan", "devbox"),
            "d1",
            "allan",
            "devbox",
            now
        ));
        // Another agent's, or another device's, stays.
        assert!(!replaced(&mac, "d1", "lattice", HOME_ENGINE, now));
        assert!(!replaced(&mac, "d2", "allan", HOME_ENGINE, now));
    }

    #[test]
    fn a_machines_pushes_are_its_own_and_the_macs_stay_the_devices() {
        assert_eq!(source_of("d1", HOME_ENGINE), "d1");
        assert_eq!(source_of("d1", "devbox"), "d1/devbox");
    }

    #[test]
    fn only_the_persons_own_computer_sets_the_digest_and_an_engine_is_named_plainly() {
        assert!(own_computer(Some(HOME_ENGINE)));
        assert!(!own_computer(Some("devbox")));
        assert!(!own_computer(None));
        assert!(engine_id_ok("local"));
        assert!(engine_id_ok("devbox-2"));
        for bad in ["", ".", "..", "a/b", "a b", &"x".repeat(65)] {
            assert!(!engine_id_ok(bad), "{bad}");
        }
    }

    #[test]
    fn a_pushed_item_is_checked_before_it_is_kept() {
        let at = "2026-11-13T10:00:00Z";
        assert!(item(json!({"kind": "account", "ref": "a1", "session": "s1", "group": "Patchwork", "at": at, "body": {"text": "x"}})).is_ok());
        for bad in [
            json!({"kind": "secret", "ref": "a1", "at": at, "body": {"text": "x"}}),
            json!({"kind": "account", "ref": "", "at": at, "body": {"text": "x"}}),
            json!({"kind": "account", "ref": "a\n1", "at": at, "body": {"text": "x"}}),
            json!({"kind": "account", "ref": "a1", "at": at, "body": "x"}),
            json!({"kind": "account", "ref": "a1", "at": at, "body": {"words": "x"}}),
            json!({"kind": "transcript", "ref": "a1", "at": at, "body": {"text": "x".repeat(MAX_TEXT + 1)}}),
            json!({"kind": "account", "ref": "a1", "group": "x".repeat(MAX_NAME + 1), "at": at, "body": {"text": "x"}}),
            // Postgres keeps no NUL, anywhere in a body.
            json!({"kind": "account", "ref": "a1", "at": at, "body": {"text": "x", "deep": ["a\0b"]}}),
            json!({"kind": "account", "ref": "a1", "at": at, "body": {"text": "x", "k\0": 1}}),
            // A time far off, which no prune would ever reach.
            json!({"kind": "transcript", "ref": "a1", "at": "9999-01-01T00:00:00Z", "body": {"text": "x"}}),
            json!({"kind": "transcript", "ref": "a1", "at": "1970-01-01T00:00:00Z", "body": {"text": "x"}}),
        ] {
            assert!(item(bad.clone()).is_err(), "{bad}");
        }
    }
}
