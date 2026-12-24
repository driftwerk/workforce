//! `/api/desk/phones/offers`: pairing a phone, for Desk's Settings, and
//! whether the relay phones come through is connected. The hub holder's own,
//! at their computer. Any copy of the hub answers these: the one connected to
//! the relay has the phone, and the offer's row is what they share.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use workforce_desk::api::TokenQuery;
use workforce_desk::phone_api::holder;
use workforce_desk::phone_store::OfferState;
use workforce_desk::{Authorize, DeskStore};
use workforce_phone_link::envelope::RelayAddress;
use workforce_phone_link::Secret;

use super::keys::{HubKeys, Kept};
use super::DeskPhones;

/// How many phones one person pairs: a hub's passes are everyone's on it.
const PHONES_EACH: u64 = 8;
/// How many passes the relay keeps for one hub.
const PASSES: usize = 64;

pub(super) struct Pairing {
    pub(super) phones: Arc<DeskPhones>,
    pub(super) relay: Option<RelayAddress>,
    pub(super) auth: Arc<dyn Authorize>,
    /// How long the relay has to take an offer.
    pub(super) ready_within: Duration,
}

type S = State<Arc<Pairing>>;
type Q = Query<TokenQuery>;

pub(crate) fn router(
    phones: Arc<DeskPhones>,
    relay: Option<RelayAddress>,
    auth: Arc<dyn Authorize>,
) -> Router {
    served(Pairing {
        phones,
        relay,
        auth,
        ready_within: Duration::from_secs(15),
    })
}

pub(super) fn served(pairing: Pairing) -> Router {
    Router::new()
        .route("/api/desk/phones/relay", get(relay))
        .route("/api/desk/phones/offers", post(offer))
        .route("/api/desk/phones/offers/{id}", get(state))
        .route("/api/desk/phones/offers/{id}/allow", post(allow))
        .route("/api/desk/phones/offers/{id}/decline", post(decline))
        .with_state(Arc::new(pairing))
}

/// Why something wasn't done, as Settings shows it.
struct Refused {
    status: StatusCode,
    code: &'static str,
    said: &'static str,
}

const NO_RELAY: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "no_relay",
    said: "This computer has no relay set, so a phone can't reach it. Set `relay` under \
           `[desk.phones]` in its settings.",
};
const TOO_MANY: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "too_many_phones",
    said: "You have as many phones as you can pair. Remove one first.",
};
const FULL: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "full",
    said:
        "This computer has as many phones paired as it can have. Someone has to remove one first.",
};
const KEYS_LOST: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "keys_lost",
    said: "This computer's keys for its phones are gone, so none of them can reach it. Restore \
           its vault to get them back, or start again: every phone is then removed and has to be \
           paired anew.",
};
const NOT_READY: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "relay_unreachable",
    said: "The relay couldn't be reached. Try again in a moment.",
};
const RELAY_REFUSED: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "relay_refused",
    said: "The relay has no room for another code just now. Try again later.",
};
const UNAVAILABLE: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "unavailable",
    said: "Desk couldn't read or keep what it needs for this. Try again.",
};
const NO_OFFER: Refused = Refused {
    status: StatusCode::NOT_FOUND,
    code: "no_offer",
    said: "That code isn't known any more. Make a new one.",
};
const NOT_WAITING: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "not_waiting",
    said: "No phone waits on that code any more. Make a new one.",
};

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let body = json!({ "error": self.said, "code": self.code });
        (self.status, Json(body)).into_response()
    }
}

impl From<eyre::Report> for Refused {
    fn from(why: eyre::Report) -> Self {
        tracing::warn!(error = %format!("{why:#}"), "pairing a phone failed");
        UNAVAILABLE
    }
}

macro_rules! holder {
    ($s:expr, $h:expr, $q:expr) => {
        match holder(&*$s.auth, &$h, &$q).await {
            Ok(person) => person,
            Err(r) => return r,
        }
    };
}

impl Pairing {
    fn store(&self) -> &DeskStore {
        self.phones.desk.store()
    }

    /// This hub's keys, made now if it never had any. Lost ones are replaced
    /// only when the person starts again, which ends every phone's pairing.
    async fn keys(&self, start_again: bool) -> Result<HubKeys, Refused> {
        let vault = self.phones.state.vault.as_deref().ok_or(UNAVAILABLE)?;
        let lost = match HubKeys::kept(vault)? {
            Kept::Keys(keys) => return Ok(keys),
            Kept::Unreadable => true,
            Kept::Nothing => !self.store().phone_passes().await?.wanted.is_empty(),
        };
        match (lost, start_again) {
            (true, false) => return Err(KEYS_LOST),
            (true, true) => self.store().phones_start_again().await?,
            (false, _) => {}
        }
        Ok(HubKeys::make(vault, lost).await?)
    }

    async fn offer(&self, person: &str, start_again: bool) -> Result<serde_json::Value, Refused> {
        let relay = self.relay.as_ref().ok_or(NO_RELAY)?;
        let keys = self.keys(start_again).await?;
        let room = keys.room()?;
        self.has_room(person).await?;
        let secret = Secret::generate();
        let offer = self.store().phone_offer_put(person, &secret).await?;
        let taken = tokio::time::timeout(self.ready_within, self.taken(offer.id))
            .await
            .unwrap_or(Err(NOT_READY));
        if let Err(why) = taken {
            self.store().phone_offer_decline(person, offer.id).await?;
            return Err(why);
        }
        Ok(json!({
            "id": offer.id,
            "expiresAt": offer.expires_at,
            "code": {
                // Only a label: nothing trusts it.
                "computer": self.phones.computer,
                "relay": relay,
                "room": room,
                "key": keys.link.public(),
                "offer": offer.id,
                "secret": secret,
            },
        }))
    }

    async fn has_room(&self, person: &str) -> Result<(), Refused> {
        if self.store().phones_held(person).await? >= PHONES_EACH {
            return Err(TOO_MANY);
        }
        match self.store().phone_passes().await?.wanted.len() < PASSES {
            true => Ok(()),
            false => Err(FULL),
        }
    }

    /// Waits until the relay lets a phone in by offer `id`.
    async fn taken(&self, id: Uuid) -> Result<(), Refused> {
        let mut moved = self.store().phones_moved();
        loop {
            moved.mark_unchanged();
            match self.store().phone_offer_state(id).await? {
                Some((_, OfferState::Opening)) => {}
                Some((_, OfferState::Refused { .. })) => return Err(RELAY_REFUSED),
                Some((_, OfferState::Ended | OfferState::Declined | OfferState::Expired))
                | None => return Err(NO_OFFER),
                Some(_) => return Ok(()),
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
                _ = moved.changed() => {}
            }
        }
    }

    async fn allow(&self, person: &str, id: Uuid, may_run: bool) -> Result<(), Refused> {
        self.has_room(person).await?;
        match self.store().phone_allow(person, id, may_run).await? {
            true => Ok(()),
            false => Err(NOT_WAITING),
        }
    }
}

async fn relay(State(s): S, h: HeaderMap, Query(q): Q) -> Response {
    holder!(s, h, q);
    match s.store().phone_link().await {
        Ok(link) => Json(json!({
            "relay": s.relay,
            "connected": link.connected,
            "problem": link.problem,
        }))
        .into_response(),
        Err(why) => Refused::from(why).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewOffer {
    /// Removes every phone, when this computer's keys for them are lost.
    #[serde(default)]
    start_again: bool,
}

async fn offer(State(s): S, h: HeaderMap, Query(q): Q, Json(new): Json<NewOffer>) -> Response {
    let person = holder!(s, h, q);
    match s.offer(&person, new.start_again).await {
        // It holds the code's secret, which is said this once.
        Ok(offer) => ([(header::CACHE_CONTROL, "no-store")], Json(offer)).into_response(),
        Err(why) => why.into_response(),
    }
}

async fn state(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    let person = holder!(s, h, q);
    match s.store().phone_offer_state(id).await {
        Ok(Some((whose, state))) if whose == person => Json(state).into_response(),
        Ok(_) => NO_OFFER.into_response(),
        Err(why) => Refused::from(why).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Allow {
    may_run: bool,
}

async fn allow(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(allow): Json<Allow>,
) -> Response {
    let person = holder!(s, h, q);
    match s.allow(&person, id, allow.may_run).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(why) => why.into_response(),
    }
}

async fn decline(State(s): S, h: HeaderMap, Query(q): Q, Path(id): Path<Uuid>) -> Response {
    let person = holder!(s, h, q);
    match s.store().phone_offer_decline(&person, id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => NOT_WAITING.into_response(),
        Err(why) => Refused::from(why).into_response(),
    }
}
