//! Desk's routes as one connected phone is served them. The hub builds them
//! afresh for each phone, on what only that phone's link reaches: every
//! request there is that phone's, whatever it carries, so no header or token
//! makes a request a phone's or a phone someone else. What it asks is
//! checked against [`routes`] before any route sees it.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest as _, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use uuid::Uuid;
use workforce_common::settings::DeskPhonesConfig;
use workforce_desk::crew::Crew;
use workforce_desk::phone::{speaking, Allowed, HoldsHub, Phone, PhoneRefused};
use workforce_desk::providers::Accounts;
use workforce_desk::realtime::Realtime;
use workforce_desk::speech::Speech;
use workforce_desk::{Authorize, Desk};
use workforce_phone_link::shown_name;

use crate::desk_floor::Sources;
use crate::gateway::{resolve_caller_context, AuthFailure, CallerContext, GatewayState};

pub(crate) mod approvals;
pub mod keys;
pub(crate) mod link;
pub(crate) mod listen;
pub(crate) mod messages;
mod owned;
pub(crate) mod pairing;
pub(crate) mod reach;
pub mod routes;
mod say;
#[cfg(test)]
mod tests;
pub(crate) mod voice_key;

pub use owned::lifecycle_phones;
#[cfg(test)]
pub(crate) use owned::LifecyclePhones;
use routes::May;

/// The largest body a phone's request has. It is a message at most: Desk's
/// own limits are for files and for agents.
const BODY_MAX: usize = 256 * 1024;
/// Where a phone sends what a learner said, and the largest body it may have
/// there: a little more than the route takes, which says itself why it takes
/// no more.
const HEARS: &str = "/api/desk/voices/hear";
const SOUND_MAX: usize = 2 * 1024 * 1024;
const BODY_WITHIN: Duration = Duration::from_secs(30);

/// What a phone's routes are built on: what this hub serves Desk with.
pub struct DeskPhones {
    pub(crate) state: Arc<GatewayState>,
    pub(crate) desk: Desk,
    pub(crate) realtime: Arc<Realtime>,
    pub(crate) speech: Arc<dyn Speech>,
    pub(crate) accounts: Arc<dyn Accounts>,
    pub(crate) crew: Arc<dyn Crew>,
    pub(crate) floor: Option<Sources>,
    /// What this computer is called, as its phones show it.
    pub(crate) computer: Option<String>,
}

/// What this computer is called: what its settings say, else what its system
/// calls it, as Desk does.
pub(crate) fn computer_name(config: &DeskPhonesConfig) -> Option<String> {
    let system = [whoami::devicename, whoami::hostname];
    let system = system.into_iter().filter_map(|name| name().ok());
    let mut names = config.computer.clone().into_iter().chain(system);
    names.find_map(|name| shown_name(&name).ok())
}

/// Whether a person holds this hub, as a phone of theirs goes by it.
pub(crate) fn holds(state: &GatewayState) -> HoldsHub {
    let identities = state.identity_store.clone();
    Arc::new(move |person| crate::desk_floor::holder_read(identities.as_ref(), Some(person)))
}

impl DeskPhones {
    /// Desk's own routes, for whoever `auth` lets in.
    pub(crate) fn desk_routes(&self, auth: Arc<dyn Authorize>) -> Router {
        workforce_desk::router(
            self.desk.clone(),
            Arc::clone(&auth),
            Arc::clone(&self.realtime),
            Arc::clone(&self.speech),
            Arc::clone(&self.accounts),
            Arc::clone(&self.crew),
        )
        .merge(crate::desk_appearance::router(self.desk.clone(), auth))
    }

    /// The phone `id`, connected now, or why it isn't let in. Drop it, and
    /// every router built for it, when its link ends.
    pub async fn connect(&self, id: Uuid) -> Result<Phone, PhoneRefused> {
        Phone::connect(self.desk.clone(), id, holds(&self.state)).await
    }

    /// Every route `phone` may reach. Served over its link alone, never on a
    /// port: whoever reaches it is that phone.
    pub fn router(&self, phone: &Phone) -> Router {
        let served = self
            .desk_routes(Arc::new(phone.clone()))
            .merge(crate::desk_conversations::phone_router(
                Arc::clone(&self.state),
                phone.clone(),
            ))
            .merge(crate::desk_floor::phone_router(
                Arc::clone(&self.state),
                self.floor.clone(),
                phone.clone(),
            ))
            .merge(
                Router::new()
                    .route("/api/agents", get(crate::gateway::list_phone_agents))
                    .route("/api/desk/dm/{agent}/listen", get(listen::listen))
                    .route("/api/desk/dm/{agent}/say", post(say::say))
                    .route("/api/desk/dm/{agent}/stop", post(say::stop))
                    .route("/api/desk/voices/key", post(voice_key::key))
                    .route(
                        "/api/desk/dm/{agent}/stop/{message}",
                        post(say::stop_message),
                    )
                    .route("/ws/desk", get(crate::desk_surface::link::phone_handler))
                    .with_state((Arc::clone(&self.state), phone.clone())),
            );
        crate::desk_driver::desk_api(served)
            .layer(axum::middleware::from_fn_with_state(phone.clone(), checked))
    }
}

/// Lets a request through to its route only as [`routes`] says, by what the
/// phone may do now, without any credential it carries, and as that phone
/// speaking; and its answer back only as the phone reads it.
async fn checked(State(phone): State<Phone>, request: Request, next: Next) -> Response {
    let may = routes::may(request.method(), request.uri().path());
    let answers = answered(&phone, may, request, next);
    match may {
        May::Hears => workforce_desk::voices::timed(phone.id(), answers).await,
        _ => answers.await,
    }
}

/// The answer to `request` of `phone`'s, which is marked `may`.
async fn answered(phone: &Phone, may: May, mut request: Request, next: Next) -> Response {
    if let Err(why) = lets(phone, may).await {
        return why.into_response();
    }
    for credential in [header::AUTHORIZATION, header::COOKIE] {
        request.headers_mut().remove(credential);
    }
    let (most, _held) = match request.uri().path() {
        HEARS => match phone.sound() {
            Some(room) => (SOUND_MAX, Some(room)),
            None => return workforce_desk::voices::busy(),
        },
        _ => (BODY_MAX, None),
    };
    let (parts, body) = request.into_parts();
    let request = match received(body, most).await {
        Ok(body) => Request::from_parts(parts, body.into()),
        Err(why) => return why,
    };
    // That may have changed while its body came.
    if let Err(why) = lets(phone, may).await {
        return why.into_response();
    }
    let path = request.uri().path().to_owned();
    let answer = speaking(Some(phone.id()), next.run(request)).await;
    phone.reads(&path, answer).await
}

/// Whether `phone` may ask now for what is marked `may`.
async fn lets(phone: &Phone, may: May) -> Result<(), PhoneRefused> {
    match may {
        May::Never => Err(PhoneRefused::NotAllowed),
        May::Hears => workforce_desk::voices::lets_hear(phone).await,
        May::Always => phone.standing().await.map(drop),
        May::MayRun => match phone.standing().await?.may_run {
            true => Ok(()),
            false => Err(PhoneRefused::MayNotRun),
        },
    }
}

/// All of `body`, if it is at most `most` bytes and comes in time.
async fn received(body: Body, most: usize) -> Result<Bytes, Response> {
    let mut request = Request::new(body);
    DefaultBodyLimit::max(most).apply(&mut request);
    tokio::time::timeout(BODY_WITHIN, Bytes::from_request(request, &()))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT.into_response())?
        .map_err(IntoResponse::into_response)
}

/// Who a request is from: `phone`'s person on the routes built for it,
/// whatever the request carries, else whoever its token names.
pub(crate) async fn caller_of(
    state: &GatewayState,
    phone: Option<&Phone>,
    headers: &HeaderMap,
    token: Option<&str>,
) -> CallerContext {
    match phone {
        Some(phone) => phone_caller(phone).await,
        None => resolve_caller_context(state, headers, token).await,
    }
}

/// The caller a phone's request is: its person, never an administrator.
pub(crate) async fn phone_caller(phone: &Phone) -> CallerContext {
    caller_standing(&phone.standing().await)
}

/// `person`, as the caller a phone of theirs makes.
pub(crate) fn person_caller(person: &str) -> CallerContext {
    CallerContext {
        identity_id: Some(person.to_string()),
        scopes: vec![crate::jwt::SCOPE_SESSIONS.to_string()],
        ..Default::default()
    }
}

/// [`phone_caller`], for a phone that stands as `standing`.
pub(crate) fn caller_standing(standing: &Result<Allowed, PhoneRefused>) -> CallerContext {
    match standing {
        Ok(allowed) => person_caller(&allowed.person),
        Err(PhoneRefused::Unavailable) => CallerContext {
            auth_failure: Some(AuthFailure::StoreError),
            ..Default::default()
        },
        Err(_) => CallerContext {
            auth_failure: Some(AuthFailure::InvalidCredentials),
            ..Default::default()
        },
    }
}
