//! `/api/desk/phones/offers`: pairing a phone, for Desk's Settings, and
//! `/api/desk/phones/relay`: which relay phones come through, and whether it
//! is connected. Only the hub holder's
//! own Desk lets a phone in: no sign-in and no other device of theirs. Any
//! copy of the hub answers these: the one connected to the relay has the
//! phone, and the offer's row is what they share.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;
use workforce_desk::api::TokenQuery;
use workforce_desk::phone_api::{at_desk, holder};
use workforce_desk::phone_store::{
    Allow, LinkState, NoRoom, OfferNow, OfferState, RelayChoice, RelayUnread, ANOTHER_CODE,
    RELAY_CHANGED, STARTED_AGAIN,
};
use workforce_desk::{Authorize, DeskStore};
use workforce_phone_link::envelope::{Reason, RelayAddress};
use workforce_phone_link::Secret;

use super::keys::{HubKeys, Kept, Place};
use super::link::{in_force, named, Configured, NoRelay, KEYS_UNREAD, NO_KEYS};
use super::DeskPhones;

pub(super) struct Pairing {
    pub(super) phones: Arc<DeskPhones>,
    pub(super) configured: Configured,
    pub(super) auth: Arc<dyn Authorize>,
    /// How long the relay has to take an offer.
    pub(super) ready_within: Duration,
}

type S = State<Arc<Pairing>>;
type Q = Query<TokenQuery>;

pub(crate) fn router(
    phones: Arc<DeskPhones>,
    configured: Configured,
    auth: Arc<dyn Authorize>,
) -> Router {
    served(Pairing {
        phones,
        configured,
        auth,
        ready_within: Duration::from_secs(15),
    })
}

pub(super) fn served(pairing: Pairing) -> Router {
    Router::new()
        .route("/api/desk/phones/relay", get(relay).put(choose))
        .route("/api/desk/phones/offers", get(open).post(offer))
        .route("/api/desk/phones/offers/{id}", get(state))
        .route("/api/desk/phones/offers/{id}/allow", post(allow))
        .route("/api/desk/phones/offers/{id}/decline", post(decline))
        .with_state(Arc::new(pairing))
}

/// Why something wasn't done, as Settings shows it.
pub(super) struct Refused {
    status: StatusCode,
    code: &'static str,
    said: &'static str,
    /// After how long to try again, when that is known.
    retry_in: Option<u32>,
}

const NO_RELAY: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "no_relay",
    said: "This computer has no relay, so a phone can't reach it. Choose one in Settings.",
    retry_in: None,
};
const BAD_RELAY: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "bad_relay",
    said: "What is set as this computer's relay can't be one. Choose another in Settings, or \
           correct `relay` under `[desk.phones]`, as in `https://relay.example.com`.",
    retry_in: None,
};
const BAD_ADDRESS: Refused = Refused {
    status: StatusCode::BAD_REQUEST,
    code: "bad_relay",
    said: "That can't be a relay's address. It is `https://` and a host, with nothing after it, \
           as in `https://relay.example.com`.",
    retry_in: None,
};
const TOO_MANY_CODES: Refused = Refused {
    status: StatusCode::TOO_MANY_REQUESTS,
    code: "too_many_codes",
    said: "You have made as many codes as you can in an hour. Try again later.",
    retry_in: None,
};
const TOO_MANY: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "too_many_phones",
    said: "You have as many phones as you can pair. Remove one first.",
    retry_in: None,
};
const FULL: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "computer_full",
    said:
        "This computer has as many phones paired as it can have. Someone has to remove one first.",
    retry_in: None,
};
const KEYS_LOST: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "keys_lost",
    said: "This computer's keys for its phones are gone, so none of them can reach it. Restore \
           its vault to get them back, or start again: every phone is then removed and has to be \
           paired anew.",
    retry_in: None,
};
const KEYS_UNAVAILABLE: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "keys_unavailable",
    said: "This computer's keys for its phones couldn't be read just now. Nothing is lost: try \
           again in a moment.",
    retry_in: None,
};
const NOT_READY: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "relay_unreachable",
    said: "The relay couldn't be reached. Try again in a moment.",
    retry_in: None,
};
const RELAY_TOO_MANY_NEW: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "relay_too_many_new",
    said: "Too many new computers have come to the relay from this network. Try again later.",
    retry_in: None,
};
const RELAY_TOO_MANY: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "relay_too_many",
    said: "This computer has tried to connect to the relay too often. Try again in a few minutes.",
    retry_in: None,
};
const RELAY_NOT_ACCEPTED: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "relay_not_accepted",
    said: "The relay didn't accept this computer. Check that its address here is the one the \
           relay goes by.",
    retry_in: None,
};
const RELAY_FULL: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "relay_full",
    said: "The relay has no room for another code just now. Try again later.",
    retry_in: None,
};
const UNAVAILABLE: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "unavailable",
    said: "Desk couldn't read or keep what it needs for this. Try again.",
    retry_in: None,
};
const RELAY_UNREAD: Refused = Refused {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: "relay_unread",
    said: "Which relay was chosen for this computer can't be read, so no phone can reach it. \
           Choose one again in Settings.",
    retry_in: None,
};
const NO_OFFER: Refused = Refused {
    status: StatusCode::NOT_FOUND,
    code: "no_offer",
    said: "That code isn't known any more. Make a new one.",
    retry_in: None,
};
const NOT_WAITING: Refused = Refused {
    status: StatusCode::CONFLICT,
    code: "not_waiting",
    said: "No phone waits on that code any more. Make a new one.",
    retry_in: None,
};

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let body = json!({
            "error": self.said,
            "code": self.code,
            "retryInSeconds": self.retry_in,
        });
        (self.status, Json(body)).into_response()
    }
}

impl From<Refused> for Response {
    fn from(refused: Refused) -> Self {
        refused.into_response()
    }
}

impl From<NoRelay> for Refused {
    fn from(why: NoRelay) -> Self {
        match why {
            NoRelay::Unset => NO_RELAY,
            NoRelay::Malformed => BAD_RELAY,
        }
    }
}

impl From<NoRoom> for Refused {
    fn from(why: NoRoom) -> Self {
        match why {
            NoRoom::Theirs => TOO_MANY,
            NoRoom::Hubs => FULL,
        }
    }
}

/// What is wrong with the connection to the relay, from what is kept of how it
/// last ended: its name, and how someone who wants a code is told.
fn trouble(problem: &str) -> (&'static str, Refused) {
    let was = |reason| problem == named(reason);
    if problem == NO_KEYS {
        // A code is only made with keys, so they are there again.
        (NO_KEYS, NOT_READY)
    } else if problem == KEYS_UNREAD {
        (KEYS_UNREAD, KEYS_UNAVAILABLE)
    } else if was(Reason::TooManyNew) {
        ("tooManyNew", RELAY_TOO_MANY_NEW)
    } else if was(Reason::TooMany) {
        ("tooMany", RELAY_TOO_MANY)
    } else if was(Reason::Refused) {
        ("notAccepted", RELAY_NOT_ACCEPTED)
    } else {
        ("unreachable", NOT_READY)
    }
}

/// Why the relay didn't take an offer in time.
fn not_ready(link: LinkState) -> Refused {
    let why = link
        .problem
        .map_or(NOT_READY, |problem| trouble(&problem).1);
    let waits = [RELAY_TOO_MANY_NEW.code, RELAY_TOO_MANY.code].contains(&why.code);
    Refused {
        retry_in: link.retry_in.filter(|_| waits),
        ..why
    }
}

impl From<eyre::Report> for Refused {
    fn from(why: eyre::Report) -> Self {
        tracing::warn!(error = %format!("{why:#}"), "pairing a phone failed");
        match why.is::<RelayUnread>() {
            true => RELAY_UNREAD,
            false => UNAVAILABLE,
        }
    }
}

/// Vault troubles, told apart from keys that are lost.
fn unread(why: eyre::Report) -> Refused {
    tracing::warn!(error = %format!("{why:#}"), "this hub's keys for its phones couldn't be read or kept");
    KEYS_UNAVAILABLE
}

/// An offer as Settings shows it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OfferView {
    id: Uuid,
    #[serde(flatten)]
    state: OfferState,
    seconds_left: u32,
    /// Why nothing more comes of it and what to do, in words for the person.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

impl From<OfferNow> for OfferView {
    fn from(offer: OfferNow) -> Self {
        let (state, error) = match offer.state {
            OfferState::Refused { reason } => {
                let (reason, error) = why_refused(&reason);
                let reason = reason.into();
                (OfferState::Refused { reason }, Some(error))
            }
            OfferState::Ended { reason } => {
                let (reason, error) = why_ended(&reason);
                let reason = reason.into();
                (OfferState::Ended { reason }, Some(error))
            }
            state => {
                let error = match state {
                    OfferState::Expired => Some("That code ran out of time. Make a new one."),
                    OfferState::Lost => Some(
                        "The phone's connection ended before it was paired. Make a new code and \
                         scan it again.",
                    ),
                    _ => None,
                };
                (state, error)
            }
        };
        Self {
            id: offer.id,
            state,
            seconds_left: offer.seconds_left,
            error,
        }
    }
}

/// Why the relay didn't take an offer, from what it said: no name here is
/// one of [`why_ended`]'s.
fn why_refused(reason: &str) -> (&'static str, &'static str) {
    match reason == named(Reason::Full) {
        true => ("relayFull", RELAY_FULL.said),
        false => (
            "relayRefused",
            "The relay doesn't take that code any more. Make a new one.",
        ),
    }
}

/// Why an offer ended, from what is kept of it.
fn why_ended(reason: &str) -> (&'static str, &'static str) {
    let was = |other| reason == named(other);
    if reason == ANOTHER_CODE {
        (ANOTHER_CODE, "A newer code took this one's place.")
    } else if reason == STARTED_AGAIN {
        (
            STARTED_AGAIN,
            "This computer's phones were started again. Make a new code.",
        )
    } else if reason == RELAY_CHANGED {
        (
            RELAY_CHANGED,
            "This computer's relay was changed. Make a new code.",
        )
    } else if was(Reason::UpdatePhone) {
        (
            "updatePhone",
            "The app on the phone is too old for this computer. Update it, then make a new code.",
        )
    } else if was(Reason::UpdateComputer) {
        (
            "updateComputer",
            "Desk on this computer is too old for the phone. Update it, then make a new code.",
        )
    } else if was(Reason::Full) || was(Reason::TooMany) {
        (
            "computerBusy",
            "Too many phones were connecting to this computer at once. Make a new code in a \
             minute.",
        )
    } else if was(Reason::Unavailable) {
        (
            "computerUnavailable",
            "This computer couldn't answer the phone just then. Make a new code.",
        )
    } else {
        (
            "phoneLeft",
            "The phone's connection ended before it was allowed. Make a new code and scan it \
             again.",
        )
    }
}

impl Pairing {
    fn store(&self) -> &DeskStore {
        self.phones.desk.store()
    }

    async fn at_desk(&self, h: &HeaderMap, q: &TokenQuery) -> Result<String, Response> {
        at_desk(&*self.auth, h, q).await
    }

    /// This hub's keys, made now if it never had any. Lost ones are replaced
    /// only when the person starts again, which ends every phone's pairing:
    /// decided on what is there once no other copy of the hub can change it.
    pub(super) async fn keys(&self, start_again: bool) -> Result<HubKeys, Refused> {
        let vault = self.phones.state.vault.as_ref().ok_or(UNAVAILABLE)?;
        if let Kept::Keys(keys) = HubKeys::kept(vault).await.map_err(unread)? {
            return Ok(keys);
        }
        let place = Place::hold(vault).await.map_err(unread)?;
        let (replaces, lost) = match place.kept().await.map_err(unread)? {
            Kept::Keys(keys) => return Ok(keys),
            Kept::Unreadable => (true, true),
            Kept::Nothing => {
                let phones = self.store().phone_passes().await?.wanted;
                (false, !phones.is_empty())
            }
        };
        match (lost, start_again) {
            (true, false) => return Err(KEYS_LOST),
            (true, true) => self.store().phones_start_again().await?,
            (false, _) => {}
        }
        place.make(replaces).await.map_err(unread)
    }

    async fn relay(&self) -> Result<RelayAddress, Refused> {
        Ok(in_force(
            &self.store().phone_relay().await?,
            &self.configured,
        )?)
    }

    async fn offer(&self, person: &str, start_again: bool) -> Result<serde_json::Value, Refused> {
        self.relay().await?;
        let keys = self.keys(start_again).await?;
        let room = keys.room()?;
        if let Some(why) = self.store().phones_no_room(person).await? {
            return Err(why.into());
        }
        let secret = Secret::generate();
        let offer = self.store().phone_offer_put(person, &secret).await?;
        let offer = offer.ok_or(TOO_MANY_CODES)?;
        let taken = match tokio::time::timeout(self.ready_within, self.taken(offer.id)).await {
            // Read only now: a relay chosen before the offer was taken is the
            // one that took it, and one chosen since has ended it.
            Ok(Ok(seconds)) => self.relay().await.map(|relay| (seconds, relay)),
            Ok(Err(why)) => Err(why),
            Err(_) => {
                let link = self.store().phone_link().await;
                Err(link.map_or(NOT_READY, not_ready))
            }
        };
        let (seconds_left, relay) = match taken {
            Ok(taken) => taken,
            Err(why) => {
                self.store().phone_offer_decline(person, offer.id).await?;
                return Err(why);
            }
        };
        Ok(json!({
            "id": offer.id,
            "expiresAt": offer.expires_at,
            "secondsLeft": seconds_left,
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

    /// Waits until the relay lets a phone in by offer `id`: for how many more
    /// seconds it does.
    async fn taken(&self, id: Uuid) -> Result<u32, Refused> {
        let mut moved = self.store().phones_moved();
        loop {
            moved.mark_unchanged();
            let offer = self.store().phone_offer_state(id).await?.ok_or(NO_OFFER)?;
            match offer.state {
                OfferState::Opening => {}
                OfferState::Refused { reason } if reason == named(Reason::Full) => {
                    return Err(RELAY_FULL)
                }
                OfferState::Refused { .. }
                | OfferState::Ended { .. }
                | OfferState::Declined
                | OfferState::Expired => return Err(NO_OFFER),
                _ => return Ok(offer.seconds_left),
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
                _ = moved.changed() => {}
            }
        }
    }

    async fn allow(&self, person: &str, id: Uuid, may_run: bool) -> Result<(), Refused> {
        match self.store().phone_allow(person, id, may_run).await? {
            Allow::Allowed => Ok(()),
            Allow::NotWaiting => Err(NOT_WAITING),
            Allow::NoRoom(why) => Err(why.into()),
        }
    }

    /// The relay and how it was chosen, what is wrong with the connection to
    /// it, and how many phones another one would cut off.
    async fn link(&self) -> Result<serde_json::Value, Refused> {
        let choice = self.store().phone_relay().await?;
        let relay = in_force(&choice, &self.configured);
        let link = self.store().phone_link().await?;
        let (problem, affected) = match relay {
            Ok(_) => (
                link.problem.map(|problem| trouble(&problem).0),
                self.store().phones_in_all().await?,
            ),
            Err(NoRelay::Unset) => (None, 0),
            Err(NoRelay::Malformed) => (Some("badAddress"), 0),
        };
        Ok(json!({
            "choice": json!(choice)["choice"],
            "default": self.configured.as_ref().ok(),
            "relay": relay.ok(),
            "phonesAffected": affected,
            "connected": link.connected,
            "problem": problem,
            "retryInSeconds": link.retry_in,
        }))
    }
}

async fn relay(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
) -> Result<Json<serde_json::Value>, Response> {
    holder(&*s.auth, &h, &q).await?;
    Ok(Json(s.link().await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Choose {
    choice: Which,
    relay: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Which {
    Default,
    Off,
    Own,
}

impl TryFrom<Choose> for RelayChoice {
    type Error = Refused;

    fn try_from(chosen: Choose) -> Result<Self, Refused> {
        match chosen.choice {
            Which::Default => Ok(Self::Default),
            Which::Off => Ok(Self::Off),
            // One at home or on this computer is as good as any: only the
            // person's own Desk names it, and all the hub does with it is open
            // a socket at a fixed path to whoever proves the name by TLS.
            Which::Own => chosen
                .relay
                .and_then(|relay| relay.parse().ok())
                .map(|relay| Self::Own { relay })
                .ok_or(BAD_ADDRESS),
        }
    }
}

async fn choose(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(choice): Json<Choose>,
) -> Result<Json<serde_json::Value>, Response> {
    s.at_desk(&h, &q).await?;
    let choice = RelayChoice::try_from(choice)?;
    let default = s.configured.as_ref().ok();
    let kept = s.store().phone_relay_choose(&choice, default).await;
    kept.map_err(Refused::from)?;
    Ok(Json(s.link().await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewOffer {
    /// Removes every phone, when this computer's keys for them are lost.
    #[serde(default)]
    start_again: bool,
}

async fn offer(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Json(new): Json<NewOffer>,
) -> Result<Response, Response> {
    let person = s.at_desk(&h, &q).await?;
    let offer = s.offer(&person, new.start_again).await?;
    // It holds the code's secret, which is said this once.
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(offer)).into_response())
}

/// The person's codes that aren't over, for a window that lost sight of
/// them: a phone may wait on one.
async fn open(State(s): S, h: HeaderMap, Query(q): Q) -> Result<Json<serde_json::Value>, Response> {
    let person = s.at_desk(&h, &q).await?;
    let offers = s.store().phone_offers_open(&person).await;
    let offers = offers.map_err(Refused::from)?.into_iter();
    let offers: Vec<OfferView> = offers.map(Into::into).collect();
    Ok(Json(json!({ "offers": offers })))
}

async fn state(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
) -> Result<Json<OfferView>, Response> {
    let person = s.at_desk(&h, &q).await?;
    let offer = s.store().phone_offer_state(id).await;
    let theirs = offer
        .map_err(Refused::from)?
        .filter(|offer| offer.person == person);
    Ok(Json(theirs.ok_or(NO_OFFER)?.into()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MayRun {
    may_run: bool,
}

async fn allow(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
    Json(allow): Json<MayRun>,
) -> Result<StatusCode, Response> {
    let person = s.at_desk(&h, &q).await?;
    s.allow(&person, id, allow.may_run).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn decline(
    State(s): S,
    h: HeaderMap,
    Query(q): Q,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Response> {
    let person = s.at_desk(&h, &q).await?;
    let declined = s.store().phone_offer_decline(&person, id).await;
    match declined.map_err(Refused::from)? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(NOT_WAITING.into()),
    }
}
