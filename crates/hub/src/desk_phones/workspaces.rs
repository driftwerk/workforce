//! A phone asking for the workspaces its person's Desk is connected to, and
//! to be let in to them. This hub only carries it: Desk's native side, which
//! holds the workspaces and asks the person, takes each ask with a long poll
//! and posts its answer, as it does the crew's relay
//! ([`crate::desk_crew::relay`]). Which phone asks is said here, from its
//! link, never by the ask.
//!
//! A phone sends the hash of a secret it keeps for each workspace, so
//! nothing carried here lets anyone in.
//!
//! The asks wait in this process: a phone is linked to the one hub Desk runs
//! on its person's computer.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_desk::phone::{Phone, PhoneRefused};
use workforce_desk::phone_store::Known;
use workforce_desk::Desk;

use super::DeskPhones;
use crate::desk_crew::relay::{not_native, NativeSeen, TokenQuery};
use crate::desk_issues::NATIVE_LATELY;
use crate::desk_pickup::{Limits, Pickup, Ticketed, Unsent};

/// How long Desk's poll waits for an ask.
const POLL_FOR: Duration = Duration::from_secs(25);
/// How long an ask waits for its answer: longer than Desk holds one that
/// waits on the person.
const ANSWERED_WITHIN: Duration = Duration::from_secs(30);
/// How long Desk has been open and never asked for the phones' asks when it
/// is too old to.
const ASKS_WITHIN: Duration = Duration::from_secs(60);
/// The most workspaces one ask names.
const MOST_WORKSPACES: usize = 20;
/// The longest id or address of a workspace.
const MOST_TEXT: usize = 300;
/// The largest answer Desk posts.
const MOST_ANSWER: usize = 64 * 1024;

/// What a phone asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Ask {
    /// The workspaces Desk is connected to.
    List,
    /// To be let in to these, once the person says yes on the computer.
    Connect { id: Uuid, workspaces: Vec<Wanted> },
    /// How the request `id` stands, once it is past the step `seen`.
    Standing {
        id: Uuid,
        #[serde(default)]
        seen: u64,
    },
    /// The request `id` given up.
    Cancel { id: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Wanted {
    id: String,
    address: String,
    /// The hash of the secret the phone joins it with.
    secret_hash: String,
}

impl Ask {
    fn is_well_formed(&self) -> bool {
        let Self::Connect { workspaces, .. } = self else {
            return true;
        };
        (1..=MOST_WORKSPACES).contains(&workspaces.len())
            && workspaces.iter().all(|wanted| {
                let texts = [&wanted.id, &wanted.address];
                texts.iter().all(|t| (1..=MOST_TEXT).contains(&t.len()))
                    && wanted.secret_hash.len() == 64
                    && wanted.secret_hash.bytes().all(|b| b.is_ascii_hexdigit())
            })
    }
}

/// The phone asking, as its link says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Asking {
    id: Uuid,
    name: String,
    /// Which phone it is wherever it is paired again: [`key_of`].
    key: String,
}

/// One ask as Desk takes it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Call {
    id: Uuid,
    left_ms: u64,
    phone: Asking,
    ask: Ask,
}

impl Ticketed for Call {
    fn ticket(&self) -> Uuid {
        self.id
    }

    fn left(&mut self, left: Duration) {
        self.left_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
    }
}

pub(crate) type Asks = Pickup<Call, Value>;

pub(crate) fn asks() -> Asks {
    Pickup::new(Limits {
        most_queued: 16,
        most_waiting: 32,
        most_taken: 8,
        poll_for: POLL_FOR,
    })
}

/// A phone's link key, as Desk knows the phone by it: its hash.
fn key_of(link_key: &workforce_phone_link::PublicKey) -> String {
    blake3::hash(link_key.as_bytes()).to_hex().to_string()
}

fn refused(status: StatusCode, error: &str, message: &str) -> Response {
    (status, Json(json!({ "error": error, "message": message }))).into_response()
}

/// Whether Desk is open, and has been for `a_while`.
fn is_open(native: &NativeSeen, a_while: Duration) -> bool {
    native.within(NATIVE_LATELY) && native.since(a_while)
}

/// `POST /api/desk/phone/workspaces`, on a phone's own link.
pub(super) async fn ask(
    State((phones, native, desk, phone)): State<(Arc<Asks>, Arc<NativeSeen>, Desk, Phone)>,
    Json(ask): Json<Ask>,
) -> Response {
    if !ask.is_well_formed() {
        return refused(
            StatusCode::BAD_REQUEST,
            "unreadable",
            "That request can't be read.",
        );
    }
    let asking = match desk.store().phone(phone.id()).await {
        Ok(Some(Known::Paired(known))) => Asking {
            id: known.id,
            name: known.name,
            key: key_of(&known.link_key),
        },
        Ok(_) => return PhoneRefused::Removed.into_response(),
        Err(e) => {
            tracing::warn!(phone = %phone.id(), error = %format!("{e:#}"), "a phone asking for workspaces couldn't be read");
            return PhoneRefused::Unavailable.into_response();
        }
    };
    let call = Call {
        id: Uuid::new_v4(),
        left_ms: 0,
        phone: asking,
        ask,
    };
    match phones.send(call, ANSWERED_WITHIN).await {
        Ok(answer) => Json(answer).into_response(),
        Err(Unsent::NotPolling) if !phones.polled_ever() && is_open(&native, ASKS_WITHIN) => {
            refused(
                StatusCode::CONFLICT,
                "desk_old",
                "Desk on your computer is too old to do this.",
            )
        }
        Err(Unsent::NotPolling | Unsent::NotTaken) => refused(
            StatusCode::CONFLICT,
            "desk_closed",
            "Open Desk on your computer.",
        ),
        Err(Unsent::Full) => refused(
            StatusCode::TOO_MANY_REQUESTS,
            "busy",
            "Too many asks wait on Desk already. Try again in a moment.",
        ),
        Err(Unsent::Taken) => refused(
            StatusCode::GATEWAY_TIMEOUT,
            "no_answer",
            "Desk on your computer didn't answer in time.",
        ),
    }
}

/// The routes only Desk's native side asks, with the hub's own token.
pub(crate) fn native_routes(phones: Arc<DeskPhones>) -> Router {
    Router::new()
        .route("/api/desk/phone/workspaces/relay", get(take))
        .route("/api/desk/phone/workspaces/relay/{id}", post(answer))
        .with_state(phones)
}

/// What a poll is answered: the asks waiting, and the phones paired now, by
/// [`key_of`], none said when they can't be read.
#[derive(Serialize)]
struct Taken {
    calls: Vec<Call>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phones: Option<Vec<String>>,
}

async fn take(
    State(phones): State<Arc<DeskPhones>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Some(refused) = not_native(&phones.state, &headers, q.token.as_deref()) {
        return refused;
    }
    let calls = phones.workspaces.take(POLL_FOR).await;
    let paired = phones.desk.store().phone_link_keys().await;
    let paired = paired
        .inspect_err(|e| tracing::warn!(error = %format!("{e:#}"), "the phones paired now couldn't be read for Desk"))
        .ok();
    Json(Taken {
        calls,
        phones: paired.map(|keys| keys.iter().map(key_of).collect()),
    })
    .into_response()
}

async fn answer(
    State(phones): State<Arc<DeskPhones>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Response {
    if let Some(refused) = not_native(&phones.state, &headers, q.token.as_deref()) {
        return refused;
    }
    let answer = Some(&body)
        .filter(|body| body.len() <= MOST_ANSWER)
        .and_then(|body| serde_json::from_slice::<Value>(body).ok())
        .filter(Value::is_object);
    let Some(answer) = answer else {
        return refused(
            StatusCode::BAD_REQUEST,
            "unreadable",
            "That isn't an answer.",
        );
    };
    match phones.workspaces.answer(id, answer) {
        true => StatusCode::NO_CONTENT.into_response(),
        false => refused(StatusCode::GONE, "gone", "No ask waits for that answer."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(secret_hash: &str) -> Wanted {
        Wanted {
            id: "acme-example".into(),
            address: "https://acme.example".into(),
            secret_hash: secret_hash.into(),
        }
    }

    #[test]
    fn whether_desk_is_open() {
        let native = NativeSeen::default();
        assert!(!is_open(&native, Duration::ZERO));
        native.mark();
        assert!(!is_open(&native, ASKS_WITHIN));
        assert!(is_open(&native, Duration::ZERO));
    }

    #[test]
    fn what_a_phone_may_ask() {
        let hash = "0a".repeat(32);
        let connect = |workspaces| Ask::Connect {
            id: Uuid::nil(),
            workspaces,
        };
        assert!(Ask::List.is_well_formed());
        assert!(connect(vec![wanted(&hash); MOST_WORKSPACES]).is_well_formed());
        for refused in [
            vec![],
            vec![wanted(&hash); MOST_WORKSPACES + 1],
            vec![wanted("0a")],
            vec![wanted(&"zz".repeat(32))],
            vec![Wanted {
                address: "a".repeat(MOST_TEXT + 1),
                ..wanted(&hash)
            }],
        ] {
            assert!(!connect(refused).is_well_formed());
        }
        let more = json!({ "do": "list", "phone": "another" });
        assert!(serde_json::from_value::<Ask>(more).is_err());
    }
}
