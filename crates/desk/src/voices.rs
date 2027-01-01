//! How the person's agents sound, as their phones read, choose and hear it.
//!
//! Desk and the phones share one set of choices, kept as Desk state under
//! [`PREFIX`]: Desk through `/api/desk/state`, a phone through the routes
//! here, and the last change wins. A phone names an agent and a sentence; the
//! hub picks the voice and asks its provider, with a key that never leaves
//! it. What a phone may have spoken is limited, as each sentence may cost the
//! person money: so many bytes a day, counted in Postgres for every copy of
//! the hub, and so many requests at once. What a learner says to an agent from
//! a phone is heard so too (`hearing`).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use eyre::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;
use uuid::Uuid;
use workforce_phone_link::shown_name;

use crate::api::Authorize;
use crate::phone::{LetIn, Phone, PhoneRefused};
use crate::service::{Desk, DeskError};
use crate::speech::{Audio, Lookup, Speak, SpeakError, Speech, SpeechProvider, Unspoken};
use crate::state::Listed;
use crate::store::DeskStore;

mod hearing;
mod timed;

use hearing::Hearing;
pub use timed::timed;
use timed::{during, Part};

/// The state all of this is kept as.
pub const PREFIX: &str = "voice.";
const AGENTS: &str = "voice.agent.";
const HEARING: &str = "voice.hearing.";
const CUSTOM: &str = "voice.custom.";
const DEFAULT: &str = "voice.default";
/// Kept once Desk handed over the choices it had before the hub kept them.
const MOVED: &str = "voice.moved";

/// What a hub declares whose phones may have a learner heard.
pub const HEARING_FEATURE: &str = "desk.phone_hearing";

/// The place of the agents on this hub's own computer. Any other is a
/// workspace, by its origin.
const COMPUTER: &str = "computer";
/// The voice a phone makes itself.
const KOKORO: &str = "kokoro";

const SAY_CHARS: usize = 1000;
const DAY_BYTES: i64 = 200_000;
/// What a look-up counts as, beside the text that is spoken.
const LOOKUP_BYTES: usize = 200;
const PROVIDER_WITHIN: Duration = Duration::from_secs(20);
const SAMPLE: &str = "Hi. This is how I sound.";
const DESCRIPTION_CHARS: usize = 300;
const BODY_LIMIT: usize = 16 * 1024;
/// The most agents a phone may bring what is kept to, and the longest id of
/// one: any agent may be named, as the hub doesn't know another workspace's.
const AGENTS_MAX: usize = 500;
const AGENT_CHARS: usize = 128;

const SLOWEST: f64 = 0.5;
const FASTEST: f64 = 1.5;
const OWN_PACE: f64 = 1.0;
const STEPS_TO_ONE: f64 = 20.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Voice {
    provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    voice: Option<String>,
}

const fn own_pace() -> f64 {
    OWN_PACE
}

/// What was chosen for one agent; no voice is the default one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Choice {
    #[serde(deserialize_with = "Option::deserialize")]
    voice: Option<Voice>,
    #[serde(default = "own_pace")]
    speed: f64,
}

/// An agent, by where it is: agents of one id on two hubs are two agents.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct AgentAt {
    place: String,
    agent: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Chosen {
    #[serde(flatten)]
    at: AgentAt,
    #[serde(flatten)]
    choice: Choice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Custom {
    provider: String,
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

/// A custom voice's value, its provider and id being in its key.
#[derive(Serialize, Deserialize)]
struct Named {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Offered {
    id: String,
    name: String,
    takes_ids: bool,
    models: Vec<OfferedModel>,
    voices: Vec<OfferedVoice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfferedModel {
    id: String,
    name: String,
    note: String,
    own_speed_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OfferedVoice {
    id: String,
    name: String,
    description: String,
}

/// The providers, models and voices offered to choose from: Desk's own list.
static CATALOGUE: LazyLock<Vec<Offered>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("voices/catalogue.json")).expect("a readable catalogue")
});

fn offered(provider: &str) -> Option<&'static Offered> {
    CATALOGUE.iter().find(|p| p.id == provider)
}

impl Offered {
    /// A model it lists; none is the provider's own default.
    fn has_model(&self, model: Option<&str>) -> bool {
        model.is_none_or(|model| self.models.iter().any(|m| m.id == model))
    }

    fn has_voice(&self, voice: &str) -> bool {
        self.voices.iter().any(|v| v.id == voice)
    }
}

/// `speed` within its range and on the grid of Desk's slider.
fn as_speed(speed: f64) -> f64 {
    ((speed * STEPS_TO_ONE).round() / STEPS_TO_ONE).clamp(SLOWEST, FASTEST)
}

/// An id that can be put in a provider's address.
fn plausible_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The place of the workspace at `address`; none for what isn't one's.
fn place_of(address: &str) -> Option<String> {
    Url::parse(address)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .map(|url| url.origin().ascii_serialization())
}

impl AgentAt {
    /// Whether it is one, and is read back from its key as itself.
    fn is_one(&self) -> bool {
        let place = self.place == COMPUTER || place_of(&self.place).as_ref() == Some(&self.place);
        place
            && (1..=AGENT_CHARS).contains(&self.agent.chars().count())
            && !self.agent.chars().any(char::is_control)
            && Self::in_name(&self.name()).as_ref() == Some(self)
    }

    /// What its keys end in.
    fn name(&self) -> String {
        format!("{}/{}", self.place, self.agent)
    }

    fn key(&self) -> String {
        format!("{AGENTS}{}", self.name())
    }

    /// The agent `key` keeps something of, under `prefix`.
    fn of_key(prefix: &str, key: &str) -> Option<Self> {
        Self::in_name(key.strip_prefix(prefix)?).filter(Self::is_one)
    }

    fn in_name(named: &str) -> Option<Self> {
        let host = named.find("://").map_or(0, |at| at + "://".len());
        let ends = host + named[host..].find('/')?;
        Some(Self {
            place: named[..ends].into(),
            agent: named[ends + 1..].into(),
        })
    }
}

fn custom_key(provider: SpeechProvider, id: &str) -> String {
    format!("{CUSTOM}{}.{id}", provider.name())
}

/// All that is kept under [`PREFIX`]. What can't be read counts as unset.
#[derive(Debug, Default)]
struct Voices {
    moved: bool,
    default: Option<Voice>,
    agents: BTreeMap<AgentAt, Choice>,
    hearing: BTreeMap<AgentAt, Hearing>,
    custom: Vec<Custom>,
}

impl Voices {
    fn of(rows: Vec<Listed>) -> Self {
        rows.into_iter()
            .filter_map(|row| row.value.map(|value| (row.key, value)))
            .fold(Self::default(), |kept, (key, value)| kept.with(&key, value))
    }

    fn with(mut self, key: &str, value: Value) -> Self {
        if key == MOVED {
            self.moved = value == json!(true);
        } else if key == DEFAULT {
            self.default = read(value);
        } else if let Some(at) = AgentAt::of_key(AGENTS, key) {
            self.agents.extend(read(value).map(|choice| (at, choice)));
        } else if let Some(at) = AgentAt::of_key(HEARING, key) {
            self.hearing.extend(Hearing::kept(value).map(|h| (at, h)));
        } else if let Some((provider, id)) =
            key.strip_prefix(CUSTOM).and_then(|k| k.split_once('.'))
        {
            let removed = value.get("removed") == Some(&json!(true));
            let named = (!removed).then(|| read::<Named>(value)).flatten();
            self.custom.extend(named.map(|named| Custom {
                provider: provider.into(),
                id: id.into(),
                name: named.name,
                description: named.description,
            }));
        }
        self
    }

    /// Whether a phone may choose `voice` for what has `now`: one that is
    /// offered, that the person added, or that is chosen already. A provider
    /// may bill what it doesn't know as its dearest.
    fn may_choose(&self, voice: &Voice, now: Option<&Voice>) -> bool {
        let used: Vec<&Voice> = now
            .into_iter()
            .chain(self.default.as_ref())
            .filter(|used| used.provider == voice.provider)
            .collect();
        if used.contains(&voice) {
            return true;
        }
        if voice.provider == KOKORO {
            return [&voice.model, &voice.voice]
                .into_iter()
                .flatten()
                .all(|id| plausible_id(id));
        }
        let (Some(provider), Some(id)) = (offered(&voice.provider), voice.voice.as_deref()) else {
            return false;
        };
        let model = provider.has_model(voice.model.as_deref())
            || used.iter().any(|used| used.model == voice.model);
        let known = provider.has_voice(id)
            || self
                .custom
                .iter()
                .any(|c| c.provider == voice.provider && c.id == id)
            || used.iter().any(|used| used.voice == voice.voice);
        model && known
    }
}

/// `value`, if this hub can read it. Which one it can't isn't logged, as a
/// key may hold a voice's id.
fn read<T: serde::de::DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value)
        .inspect_err(|_| {
            let kind = std::any::type_name::<T>();
            tracing::debug!(kind, "a kept voice isn't one this hub reads");
        })
        .ok()
}

/// What speaks for an agent with the choice `own`: its own voice where words
/// can be said in it, else `default`; at the agent's speed.
fn voice_for<'a>(own: Option<&'a Choice>, default: &'a Voice) -> (&'a Voice, f64) {
    let voice = own
        .and_then(|own| own.voice.as_ref())
        .filter(|voice| voice.provider == KOKORO || offered(&voice.provider).is_some())
        .unwrap_or(default);
    (voice, own.map_or(OWN_PACE, |own| as_speed(own.speed)))
}

/// Why a phone isn't given what it asked for.
#[derive(Debug)]
enum Refused {
    PhonesOnly,
    Phone(PhoneRefused),
    Status(StatusCode),
    NotMoved,
    OnPhone,
    NoKey,
    Provider(Unspoken),
    DailyLimit,
    NotLearning,
    BadSound,
    TooLong,
    NothingToSay,
    UnknownVoice,
    TooMany,
    Invalid(String),
}

impl Refused {
    /// Its status, its code, and what the person is told.
    fn told(&self) -> (StatusCode, &'static str, &str) {
        const PERSONS: StatusCode = StatusCode::CONFLICT;
        const PASSES: StatusCode = StatusCode::TOO_MANY_REQUESTS;
        const BAD: StatusCode = StatusCode::BAD_REQUEST;
        match self {
            Self::PhonesOnly => (
                StatusCode::FORBIDDEN,
                "phones_only",
                "Only a phone paired with this computer asks for this.",
            ),
            Self::Phone(why) => (why.status(), why.code(), why.said()),
            Self::Status(status) => (*status, "not_allowed", "not allowed"),
            Self::NotMoved => (
                PERSONS,
                "not_moved",
                "Open Desk on your computer once to use its voices here.",
            ),
            Self::OnPhone => (PERSONS, "on_phone", "This agent's voice is on the phone."),
            Self::NoKey => (
                PERSONS,
                "no_key",
                "There is no key for this voice. Add it in Desk on your computer, under Voices.",
            ),
            Self::Provider(Unspoken::VoiceGone) => {
                (PERSONS, "voice_gone", "This voice is no longer there.")
            }
            Self::Provider(Unspoken::NoAccess) => {
                (PERSONS, "no_access", "Your key can't use this voice.")
            }
            Self::Provider(Unspoken::NoCredit) => (
                PERSONS,
                "no_credit",
                "Your account has no credit for this voice.",
            ),
            Self::Provider(Unspoken::Busy) => (PASSES, "busy", "Too much is asked for at once."),
            Self::Provider(Unspoken::Unavailable) => (
                StatusCode::BAD_GATEWAY,
                "unavailable",
                "This voice can't be had just now.",
            ),
            Self::DailyLimit => (
                PASSES,
                "daily_limit",
                "This phone has had as much spoken today as it may.",
            ),
            Self::NotLearning => (
                PERSONS,
                "not_learning",
                "No language is being learnt with this agent. Choose one in Desk on your computer.",
            ),
            Self::BadSound => (BAD, "bad_sound", "This isn't sound that can be heard."),
            Self::TooLong => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_long",
                "At most a minute is heard at once.",
            ),
            Self::NothingToSay => (BAD, "nothing_to_say", "There is nothing in it to say."),
            Self::UnknownVoice => (
                BAD,
                "voice_unknown",
                "Choose a voice from the list, or add it by its id first.",
            ),
            Self::TooMany => (
                PERSONS,
                "too_many",
                "Too many agents have a voice of their own already.",
            ),
            Self::Invalid(why) => (BAD, "invalid", why),
        }
    }
}

fn refusal((status, code, error): (StatusCode, &str, &str)) -> Response {
    (status, Json(json!({ "error": error, "code": code }))).into_response()
}

/// What a phone is told that sends more sounds at once than are held.
pub fn busy() -> Response {
    Refused::Provider(Unspoken::Busy).into_response()
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        refusal(self.told())
    }
}

impl From<JsonRejection> for Refused {
    fn from(why: JsonRejection) -> Self {
        Self::Invalid(why.body_text())
    }
}

impl From<DeskError> for Refused {
    fn from(why: DeskError) -> Self {
        match why {
            DeskError::Invalid(why) => Self::Invalid(why),
            why => eyre::Report::from(why).into(),
        }
    }
}

impl From<eyre::Report> for Refused {
    fn from(why: eyre::Report) -> Self {
        tracing::warn!(error = %format!("{why:#}"), "a phone's voices couldn't be read or kept");
        Self::Provider(Unspoken::Unavailable)
    }
}

impl From<SpeakError> for Refused {
    fn from(why: SpeakError) -> Self {
        match why {
            SpeakError::NoKey(_) => Self::NoKey,
            SpeakError::NothingToSay => Self::NothingToSay,
            SpeakError::Upstream { why, .. } => Self::Provider(why),
            SpeakError::Refused(_) => Self::Provider(Unspoken::NoAccess),
            SpeakError::Invalid(_) => Self::Provider(Unspoken::Unavailable),
        }
    }
}

/// What is counted of each phone a day (UTC): its table, its column there, and
/// the most of it.
struct Daily {
    table: &'static str,
    column: &'static str,
    most: i64,
}

const SPOKEN: Daily = Daily {
    table: "phone_speech",
    column: "bytes",
    most: DAY_BYTES,
};

impl DeskStore {
    /// Counts `bytes` against what phone `id` may have spoken today, in
    /// every copy of the hub; whether they are within it.
    async fn phone_speaks(&self, id: Uuid, bytes: usize) -> Result<bool> {
        self.phone_has(id, &SPOKEN, bytes).await
    }

    async fn phone_has(&self, id: Uuid, daily: &Daily, more: usize) -> Result<bool> {
        let Daily { table, column, .. } = daily;
        let counts = format!(
            "INSERT INTO {table} AS had (phone, day, {column}) \
             VALUES ($1, (now() AT TIME ZONE 'utc')::date, $2) \
             ON CONFLICT (phone) DO UPDATE SET \
               day = GREATEST(had.day, excluded.day), \
               {column} = excluded.{column} \
                 + CASE WHEN excluded.day > had.day THEN 0 ELSE had.{column} END \
             WHERE excluded.day > had.day OR had.{column} + excluded.{column} <= $3"
        );
        let client = self.pool().get().await?;
        let counted = client
            .execute(counts.as_str(), &[&id, &i64::try_from(more)?, &daily.most])
            .await
            .context("counting what a phone asked of a provider")?;
        Ok(counted > 0)
    }
}

async fn in_time<T>(within: Duration, asked: impl Future<Output = T>) -> Result<T, Refused> {
    tokio::time::timeout(within, asked)
        .await
        .map_err(|_| Refused::Provider(Unspoken::Unavailable))
}

/// Lets `phone` have a sentence of its agent's spoken, as it was last read
/// where it can't be in time. Nothing else may go by this.
pub async fn lets_hear(phone: &Phone) -> Result<(), PhoneRefused> {
    let let_in = during(Part::Standing, phone.let_in_to_hear()).await?;
    if let_in == LetIn::AsLastRead {
        timed::goes_by_kept();
    }
    Ok(())
}

struct VoicesApi {
    desk: Desk,
    auth: Arc<dyn Authorize>,
    speech: Arc<dyn Speech>,
}

type S = State<Arc<VoicesApi>>;
type Body<T> = Result<Json<T>, JsonRejection>;

impl VoicesApi {
    async fn let_in(&self, headers: &HeaderMap) -> Result<Option<&Phone>, Refused> {
        let phone = self.auth.phone();
        match phone {
            Some(phone) => phone.standing().await.map(drop).map_err(Refused::Phone),
            None => {
                let let_in = self.auth.authorize(headers, None).await;
                let_in.map(drop).map_err(Refused::Status)
            }
        }
        .map(|()| phone)
    }

    async fn phone(&self, headers: &HeaderMap) -> Result<&Phone, Refused> {
        self.let_in(headers).await?.ok_or(Refused::PhonesOnly)
    }

    async fn voices(&self) -> Result<Voices, Refused> {
        let rows = self.desk.store().list_state(PREFIX, true).await?;
        Ok(Voices::of(rows))
    }

    /// The voices, once Desk has handed its own over.
    async fn moved(&self) -> Result<Voices, Refused> {
        let voices = self.voices().await?;
        voices.moved.then_some(voices).ok_or(Refused::NotMoved)
    }

    async fn keep(&self, key: &str, value: &impl Serialize) -> Result<(), Refused> {
        let value = serde_json::to_value(value).map_err(eyre::Report::from)?;
        self.desk.put_state(key, value).await?;
        Ok(())
    }

    /// What a provider answers to `asked` `within` that long, if `phone` has
    /// room to ask and `counted`, which is then counted, is within its day.
    /// Dropped with the phone's request.
    async fn asked<T>(
        &self,
        phone: &Phone,
        counted: impl Future<Output = Result<bool>>,
        within: Duration,
        asked: impl Future<Output = T>,
    ) -> Result<T, Refused> {
        let _open = phone.voiced().ok_or(Refused::Provider(Unspoken::Busy))?;
        if !during(Part::Counted, counted).await? {
            return Err(Refused::DailyLimit);
        }
        tokio::select! {
            () = phone.gone() => Err(Refused::Phone(PhoneRefused::Removed)),
            answered = during(Part::Provider, in_time(within, asked)) => answered,
        }
    }

    async fn spoken(
        &self,
        phone: &Phone,
        voice: &Voice,
        speed: f64,
        text: &str,
    ) -> Result<Audio, Refused> {
        let provider = offered(&voice.provider)
            .and_then(|p| SpeechProvider::parse(&p.id))
            .ok_or(Refused::OnPhone)?;
        // ElevenLabs has no voice of its own to fall back on, and an id is
        // put in the provider's address.
        let is_one = match voice.voice.as_deref() {
            Some(id) => plausible_id(id),
            None => provider != SpeechProvider::ElevenLabs,
        };
        if !is_one {
            return Err(Refused::Provider(Unspoken::VoiceGone));
        }
        if !self.speech.has_key(provider) {
            return Err(Refused::NoKey);
        }
        let request = Speak {
            provider,
            model: voice.model.clone(),
            voice: voice.voice.clone(),
            text: text.into(),
            speed: (speed != OWN_PACE).then_some(speed as f32),
            live: true,
        };
        timed::asks(provider.name(), text.len());
        let counted = self.desk.store().phone_speaks(phone.id(), text.len());
        self.asked(phone, counted, PROVIDER_WITHIN, self.speech.speak(&request))
            .await
            .and_then(|spoken| spoken.map_err(Refused::from))
            .inspect_err(|why| {
                let (_, code, _) = why.told();
                tracing::warn!(
                    provider = provider.name(),
                    bytes = text.len(),
                    code,
                    "a phone's agent wasn't given its voice"
                );
            })
    }

    /// What the provider says of the voice `id`: asked for a phone as it may,
    /// and for Desk itself.
    async fn looked_up(
        &self,
        phone: Option<&Phone>,
        provider: &str,
        id: &str,
    ) -> Result<(SpeechProvider, Lookup), Refused> {
        let provider = offered(provider)
            .filter(|p| p.takes_ids)
            .and_then(|p| SpeechProvider::parse(&p.id))
            .ok_or_else(|| {
                Refused::Invalid("This provider's voices can't be added by id.".into())
            })?;
        if !plausible_id(id) {
            return Ok((provider, Lookup::NotFound));
        }
        if !self.speech.has_key(provider) {
            return Ok((provider, Lookup::NoKey));
        }
        let asked = self.speech.look_up(provider, id);
        let said = match phone {
            Some(phone) => {
                let counted = self.desk.store().phone_speaks(phone.id(), LOOKUP_BYTES);
                self.asked(phone, counted, PROVIDER_WITHIN, asked).await?
            }
            None => asked.await,
        };
        Ok((provider, said))
    }
}

#[derive(Serialize)]
struct Provided {
    #[serde(flatten)]
    offered: &'static Offered,
    #[serde(rename = "hasKey")]
    has_key: bool,
}

#[derive(Serialize)]
struct Hears {
    #[serde(flatten)]
    at: AgentAt,
    #[serde(flatten)]
    hearing: Hearing,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Shown {
    moved_over: bool,
    default: Option<Voice>,
    agents: Vec<Chosen>,
    hearing: Vec<Hears>,
    /// Whether there is a key to hear a learner with.
    hears: bool,
    custom: Vec<Custom>,
    providers: Vec<Provided>,
}

async fn shown(State(s): S, headers: HeaderMap) -> Result<Json<Shown>, Refused> {
    s.phone(&headers).await?;
    let voices = s.voices().await?;
    Ok(Json(Shown {
        moved_over: voices.moved,
        default: voices.default,
        agents: voices
            .agents
            .into_iter()
            .map(|(at, choice)| Chosen {
                at,
                choice: Choice {
                    speed: as_speed(choice.speed),
                    ..choice
                },
            })
            .collect(),
        hearing: voices
            .hearing
            .into_iter()
            .map(|(at, hearing)| Hears { at, hearing })
            .collect(),
        hears: s.speech.hears(),
        custom: voices.custom,
        providers: CATALOGUE
            .iter()
            .map(|offered| Provided {
                offered,
                has_key: SpeechProvider::parse(&offered.id).is_some_and(|p| s.speech.has_key(p)),
            })
            .collect(),
    }))
}

async fn choose(
    State(s): S,
    headers: HeaderMap,
    body: Body<Chosen>,
) -> Result<Json<Chosen>, Refused> {
    s.phone(&headers).await?;
    let Json(Chosen { at, choice }) = body?;
    if !at.is_one() {
        return Err(Refused::Invalid("That isn't an agent.".into()));
    }
    let voices = s.moved().await?;
    let chosen = voices.agents.get(&at);
    if chosen.is_none() && voices.agents.len() >= AGENTS_MAX {
        return Err(Refused::TooMany);
    }
    let now = chosen.and_then(|now| now.voice.as_ref());
    if let Some(voice) = &choice.voice {
        if !voices.may_choose(voice, now) {
            return Err(Refused::UnknownVoice);
        }
    }
    let choice = Choice {
        speed: as_speed(choice.speed),
        ..choice
    };
    s.keep(&at.key(), &choice).await?;
    Ok(Json(Chosen { at, choice }))
}

async fn choose_default(
    State(s): S,
    headers: HeaderMap,
    body: Body<Voice>,
) -> Result<Json<Voice>, Refused> {
    s.phone(&headers).await?;
    let Json(voice) = body?;
    if !s.moved().await?.may_choose(&voice, None) {
        return Err(Refused::UnknownVoice);
    }
    s.keep(DEFAULT, &voice).await?;
    Ok(Json(voice))
}

#[derive(Deserialize)]
struct ById {
    provider: String,
    id: String,
    #[serde(default)]
    name: String,
}

async fn look_up(
    State(s): S,
    headers: HeaderMap,
    body: Body<ById>,
) -> Result<Json<Lookup>, Refused> {
    let phone = s.let_in(&headers).await?;
    let Json(ById { provider, id, .. }) = body?;
    let (_, said) = s.looked_up(phone, &provider, id.trim()).await?;
    Ok(Json(said))
}

async fn add(State(s): S, headers: HeaderMap, body: Body<ById>) -> Result<Json<Lookup>, Refused> {
    let phone = s.phone(&headers).await?;
    let Json(ById { provider, id, name }) = body?;
    s.moved().await?;
    let id = id.trim();
    let (provider, said) = s.looked_up(Some(phone), &provider, id).await?;
    let Lookup::Found {
        name: theirs,
        description,
    } = said
    else {
        return Ok(Json(said));
    };
    let named = Named {
        name: shown_name(&name)
            .or_else(|_| shown_name(&theirs))
            .unwrap_or_else(|_| id.into()),
        description: description.map(|d| d.chars().take(DESCRIPTION_CHARS).collect()),
    };
    s.keep(&custom_key(provider, id), &named).await?;
    Ok(Json(Lookup::Found {
        name: named.name,
        description: named.description,
    }))
}

async fn remove(State(s): S, headers: HeaderMap, body: Body<ById>) -> Result<StatusCode, Refused> {
    s.phone(&headers).await?;
    let Json(ById { provider, id, .. }) = body?;
    let voices = s.moved().await?;
    let is_kept = voices
        .custom
        .iter()
        .any(|c| c.provider == provider && c.id == id);
    if let Some(provider) = SpeechProvider::parse(&provider).filter(|_| is_kept) {
        // Desk gives back any key it finds gone, so it stays, as removed.
        s.keep(&custom_key(provider, &id), &json!({ "removed": true }))
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

fn sound(audio: Audio) -> Response {
    ([(header::CONTENT_TYPE, audio.media_type)], audio.bytes).into_response()
}

#[derive(Deserialize)]
struct Sampled {
    #[serde(flatten)]
    voice: Voice,
    #[serde(default = "own_pace")]
    speed: f64,
}

/// A sentence of the hub's own, in a voice that may not be added yet.
async fn sample(State(s): S, headers: HeaderMap, body: Body<Sampled>) -> Result<Response, Refused> {
    let phone = s.phone(&headers).await?;
    let Json(Sampled { voice, speed }) = body?;
    if !offered(&voice.provider).is_some_and(|p| p.has_model(voice.model.as_deref())) {
        return Err(Refused::UnknownVoice);
    }
    s.spoken(phone, &voice, as_speed(speed), SAMPLE)
        .await
        .map(sound)
}

#[derive(Deserialize)]
struct Say {
    #[serde(flatten)]
    at: AgentAt,
    text: String,
}

async fn say(State(s): S, headers: HeaderMap, body: Body<Say>) -> Response {
    let Some(phone) = s.auth.phone() else {
        let refused = s.let_in(&headers).await.err();
        return refused.unwrap_or(Refused::PhonesOnly).into_response();
    };
    timed(phone.id(), async {
        said(&s, phone, body).await.into_response()
    })
    .await
}

async fn said(s: &VoicesApi, phone: &Phone, body: Body<Say>) -> Result<Response, Refused> {
    lets_hear(phone).await.map_err(Refused::Phone)?;
    let Json(Say { at, text }) = body?;
    if !at.is_one() {
        return Err(Refused::Invalid("That isn't an agent.".into()));
    }
    let text = text.trim();
    if text.is_empty() || text.chars().count() > SAY_CHARS {
        return Err(Refused::Invalid(format!(
            "A sentence is 1 to {SAY_CHARS} characters."
        )));
    }
    let voices = during(Part::Voices, s.moved()).await?;
    let default = voices.default.as_ref().ok_or(Refused::NotMoved)?;
    let (voice, speed) = voice_for(voices.agents.get(&at), default);
    s.spoken(phone, voice, speed, text).await.map(sound)
}

pub(crate) fn router(desk: Desk, auth: Arc<dyn Authorize>, speech: Arc<dyn Speech>) -> Router {
    Router::new()
        .route("/api/desk/voices", get(shown))
        .route("/api/desk/voices/agent", put(choose))
        .route("/api/desk/voices/default", put(choose_default))
        .route("/api/desk/voices/lookup", post(look_up))
        .route("/api/desk/voices/custom", post(add))
        .route("/api/desk/voices/custom/remove", post(remove))
        .route("/api/desk/voices/sample", post(sample))
        .route("/api/desk/voices/say", post(say))
        .route(
            "/api/desk/voices/hear",
            post(hearing::hear).layer(DefaultBodyLimit::max(hearing::BODY_LIMIT)),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(Arc::new(VoicesApi { desk, auth, speech }))
}

#[cfg(test)]
mod tests;
