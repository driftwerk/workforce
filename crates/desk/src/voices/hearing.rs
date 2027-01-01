//! What someone learning a language says to an agent from a phone, heard by
//! OpenAI as what it is, with a key that never leaves the hub.
//!
//! Which agents, and the language, are chosen in Desk and kept beside the
//! voices. The seconds heard are counted as speech is, apart from it. The
//! sound and the words are never kept or logged.

use std::fmt;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequest as _, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use eyre::Result;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{read, refusal, AgentAt, Daily, Refused, VoicesApi, S};
use crate::speech::{Hear, Language, Unspoken};
use crate::store::DeskStore;

const RATE: u32 = 16_000;
/// Of 16-bit samples of one channel.
pub(super) const BYTES_A_MS: usize = RATE as usize * 2 / 1000;
const SHORTEST: usize = 100 * BYTES_A_MS;
pub(super) const LONGEST: usize = 60_000 * BYTES_A_MS;
/// The longest sound, with room for what else a WAV holds.
pub(super) const BODY_LIMIT: usize = LONGEST + 64 * 1024;

pub(super) const HEARD: Daily = Daily {
    table: "phone_hearing",
    column: "ms",
    most: 2 * 60 * 60 * 1000,
};

/// What an agent is heard in, as chosen in Desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Hearing {
    /// More than English.
    #[serde(default)]
    more: bool,
    #[serde(default, deserialize_with = "one_known")]
    learning: Option<Language>,
}

/// A language this hub knows; any other is none.
fn one_known<'de, D: Deserializer<'de>>(kept: D) -> Result<Option<Language>, D::Error> {
    Value::deserialize(kept).map(|language| serde_json::from_value(language).ok())
}

impl Hearing {
    /// What `value` keeps, if it can be read. A language is learnt only with
    /// an agent heard in more than English, as in Desk.
    pub(super) fn kept(value: Value) -> Option<Self> {
        let Self { more, learning } = read(value)?;
        Some(Self {
            more,
            learning: learning.filter(|_| more),
        })
    }
}

/// 16 kHz sound of one channel in 16-bit samples, no shorter or longer than
/// may be heard.
#[derive(PartialEq, Eq)]
pub(super) struct Sound<'a>(&'a [u8]);

/// Its length alone: what was said is never shown.
impl fmt::Debug for Sound<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sound({} ms)", self.ms())
    }
}

impl<'a> Sound<'a> {
    pub(super) fn in_wav(wav: &'a [u8]) -> Result<Self, Refused> {
        let samples = samples_in(wav).ok_or(Refused::BadSound)?;
        if samples.len() > LONGEST {
            return Err(Refused::TooLong);
        }
        if samples.len() < SHORTEST {
            return Err(Refused::BadSound);
        }
        Ok(Self(samples))
    }

    pub(super) fn ms(&self) -> usize {
        self.0.len().div_ceil(BYTES_A_MS)
    }

    /// How long its words are waited for: a little over what they take.
    pub(super) fn answered_within(&self) -> Duration {
        let seconds = Duration::from_millis(self.ms() as u64).as_secs();
        Duration::from_secs(4 + seconds / 5).min(Duration::from_secs(15))
    }

    /// It as a WAV, with nothing of the one it came in but the samples.
    pub(super) fn wav(&self) -> Vec<u8> {
        let size = self.0.len() as u32;
        let header: [&[u8]; 13] = [
            b"RIFF",
            &(36 + size).to_le_bytes(),
            b"WAVE",
            b"fmt ",
            &16u32.to_le_bytes(),
            &PCM.to_le_bytes(),
            &1u16.to_le_bytes(),
            &RATE.to_le_bytes(),
            &(RATE * 2).to_le_bytes(),
            &2u16.to_le_bytes(),
            &16u16.to_le_bytes(),
            b"data",
            &size.to_le_bytes(),
        ];
        [header.concat().as_slice(), self.0].concat()
    }
}

/// The format tag of plain samples.
const PCM: u16 = 1;

/// Whether the `fmt ` chunk `format` says 16 kHz, one channel, 16 bits.
fn is_ours(format: &[u8]) -> bool {
    format.first_chunk::<16>().is_some_and(|format| {
        format[..2] == PCM.to_le_bytes()
            && format[2..4] == 1u16.to_le_bytes()
            && format[4..8] == RATE.to_le_bytes()
            && format[14..] == 16u16.to_le_bytes()
    })
}

/// The samples in `wav`, if it is one of ours. No size it gives is trusted
/// past its end, and what else it holds is left out.
fn samples_in(wav: &[u8]) -> Option<&[u8]> {
    let mut rest = wav.strip_prefix(b"RIFF")?.get(4..)?.strip_prefix(b"WAVE")?;
    let mut ours = false;
    loop {
        let (name, after) = rest.split_first_chunk::<4>()?;
        let (size, after) = after.split_first_chunk::<4>()?;
        let size = usize::try_from(u32::from_le_bytes(*size)).ok()?;
        let chunk = &after[..size.min(after.len())];
        match name {
            b"fmt " => ours = is_ours(chunk),
            b"data" => return ours.then(|| &chunk[..chunk.len() - chunk.len() % 2]),
            _ => {}
        }
        rest = after.get(size.checked_add(size % 2)?..)?;
    }
}

impl DeskStore {
    /// Counts `ms` against how long phone `id` may be heard today, in every
    /// copy of the hub; whether they are within it.
    pub(super) async fn phone_hears(&self, id: Uuid, ms: usize) -> Result<bool> {
        self.phone_has(id, &HEARD, ms).await
    }
}

/// Why a learner isn't heard: told as any refusal is, in words of its own
/// where the others are about a voice.
pub(super) struct Unheard(Refused);

impl Unheard {
    fn told(&self) -> (StatusCode, &'static str, &str) {
        let (status, code, said) = self.0.told();
        let said = match &self.0 {
            Refused::NoKey => {
                "There is no OpenAI key. Add it in Desk on your computer, under Voices."
            }
            Refused::Provider(Unspoken::NoAccess) => "Your OpenAI key can't be used to hear you.",
            Refused::Provider(Unspoken::NoCredit) => {
                "Your OpenAI account has no credit to hear you with."
            }
            Refused::Provider(Unspoken::Unavailable) => "OpenAI can't hear you just now.",
            Refused::DailyLimit => "This phone has been heard for as long today as it may.",
            _ => said,
        };
        (status, code, said)
    }
}

impl IntoResponse for Unheard {
    fn into_response(self) -> Response {
        refusal(self.told())
    }
}

#[derive(Serialize)]
pub(super) struct Heard {
    text: String,
}

pub(super) async fn hear(
    State(s): S,
    headers: HeaderMap,
    at: Result<Query<AgentAt>, QueryRejection>,
    request: Request,
) -> Result<Json<Heard>, Unheard> {
    heard(&s, &headers, at, request)
        .await
        .map(|text| Json(Heard { text }))
        .map_err(Unheard)
}

/// The sound is read only once the one who asks is known to be a phone, and
/// its agent's to hear.
async fn heard(
    s: &VoicesApi,
    headers: &HeaderMap,
    at: Result<Query<AgentAt>, QueryRejection>,
    request: Request,
) -> Result<String, Refused> {
    let phone = s.phone(headers).await?;
    let Query(at) = at.map_err(|why| Refused::Invalid(why.body_text()))?;
    if !at.is_one() {
        return Err(Refused::Invalid("That isn't an agent.".into()));
    }
    let kept = s.voices().await?.hearing.remove(&at);
    let learning = kept
        .and_then(|kept| kept.learning)
        .ok_or(Refused::NotLearning)?;
    let body = Bytes::from_request(request, &())
        .await
        .map_err(|why| match why.status() {
            StatusCode::PAYLOAD_TOO_LARGE => Refused::TooLong,
            _ => Refused::BadSound,
        })?;
    let sound = Sound::in_wav(&body)?;
    if !s.speech.hears() {
        return Err(Refused::NoKey);
    }
    let counted = s.desk.store().phone_hears(phone.id(), sound.ms());
    // Made only once there is room to ask.
    let asked = async {
        let wav = sound.wav();
        s.speech.hear(Hear { wav, learning }).await
    };
    let began = Instant::now();
    let heard = s
        .asked(phone, counted, sound.answered_within(), asked)
        .await
        .and_then(|heard| heard.map_err(Refused::from));
    let (sound_ms, took_ms) = (sound.ms(), began.elapsed().as_millis() as u64);
    match &heard {
        Ok(_) => tracing::info!(sound_ms, took_ms, "a learner was heard from a phone"),
        Err(why) => {
            let (_, code, _) = why.told();
            tracing::warn!(
                sound_ms,
                took_ms,
                code,
                "a learner wasn't heard from a phone"
            );
        }
    }
    heard
}
