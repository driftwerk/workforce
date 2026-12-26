//! The hub's side of [`workforce_desk::voices`]: what a speech provider says
//! of a voice id and of a refusal, and telling the person's phones when how
//! their agents sound changed.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::broadcast::Receiver;
use tokio_util::sync::CancellationToken;
use workforce_agent::llm::speech::Unspoken as Said;
use workforce_common::channels::desk::DeskSignal;
use workforce_common::secret::scrub;
use workforce_desk::model::DeskEvent;
use workforce_desk::voices::PREFIX;
use workforce_desk::{Lookup, SpeechProvider, Unspoken};

use crate::broadcast::BroadcastMessage;
use crate::desk_driver::VaultKeys;

const LOOK_UP_WITHIN: Duration = Duration::from_secs(15);
/// How often the keys are looked at: every way of changing one ends in the
/// vault, whose copy here follows the hub's other copies.
const KEYS_EVERY: Duration = Duration::from_secs(2);
/// Changes made together, as Desk hands all of its voices over, are told once.
const TOGETHER: Duration = Duration::from_millis(300);

/// Why a provider didn't speak: by its status, and by its words where one
/// status says several things.
pub(crate) fn why_unspoken(error: &eyre::Report) -> Unspoken {
    let Some(Said { status, said }) = error.downcast_ref::<Said>() else {
        return Unspoken::Unavailable;
    };
    let said = said.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|w| said.contains(w));
    if says(&["quota_exceeded", "insufficient_quota"]) {
        return Unspoken::NoCredit;
    }
    if says(&[
        "reference not found",
        "model not found",
        "voice not found",
        "voice_not_found",
    ]) {
        return Unspoken::VoiceGone;
    }
    match status {
        402 => Unspoken::NoCredit,
        404 => Unspoken::VoiceGone,
        401 | 403 => Unspoken::NoAccess,
        429 => Unspoken::Busy,
        _ => Unspoken::Unavailable,
    }
}

/// Asks `provider` for the voice `id` with `key`.
pub(crate) async fn look_up(provider: SpeechProvider, id: &str, key: &str) -> Lookup {
    let base = match provider {
        SpeechProvider::FishAudio => "https://api.fish.audio",
        SpeechProvider::ElevenLabs => "https://api.elevenlabs.io",
        SpeechProvider::OpenAi | SpeechProvider::Soniox => return Lookup::NotFound,
    };
    look_up_at(base, provider, id, key).await
}

async fn look_up_at(base: &str, provider: SpeechProvider, id: &str, key: &str) -> Lookup {
    // A redirect would take the key to wherever it points.
    let client = reqwest::Client::builder()
        .timeout(LOOK_UP_WITHIN)
        .redirect(reqwest::redirect::Policy::none())
        .build();
    let request = |client: reqwest::Client| match provider {
        SpeechProvider::FishAudio => client.get(format!("{base}/model/{id}")).bearer_auth(key),
        _ => client
            .get(format!("{base}/v1/voices/{id}"))
            .header("xi-api-key", key),
    };
    let answered = async {
        let answer = request(client?).send().await?;
        Ok::<_, reqwest::Error>((answer.status().as_u16(), answer.text().await?))
    };
    match answered.await {
        Ok((status, body)) => judge(provider, status, &scrub(&body, Some(key))),
        Err(e) => {
            tracing::warn!(provider = provider.name(), error = %e.without_url(), "a voice couldn't be looked up");
            Lookup::Failed {
                message: format!("couldn't reach {}", provider.label()),
            }
        }
    }
}

#[derive(Deserialize)]
struct FishModel {
    title: Option<String>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct ElevenVoice {
    name: Option<String>,
    description: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, Value>,
}

fn given(text: Option<String>) -> Option<String> {
    text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

/// The voice in `body`: its name, and what is said of it.
fn voice_in(provider: SpeechProvider, body: &str) -> Option<(String, Option<String>)> {
    if provider == SpeechProvider::FishAudio {
        let voice: FishModel = serde_json::from_str(body).ok()?;
        return Some((given(voice.title)?, given(voice.description)));
    }
    let voice: ElevenVoice = serde_json::from_str(body).ok()?;
    let labels = || {
        let labels: Vec<&str> = ["gender", "age", "accent", "description"]
            .iter()
            .filter_map(|label| voice.labels.get(*label)?.as_str())
            .filter(|label| !label.trim().is_empty())
            .collect();
        given(Some(labels.join(", ")))
    };
    Some((given(voice.name)?, given(voice.description).or_else(labels)))
}

/// The provider's own words in an error: `{"detail": {"message"}}`,
/// `{"detail": "…"}` or `{"message"}`.
fn words_in(body: &str) -> Option<String> {
    let said: Value = serde_json::from_str(body).ok()?;
    let detail = &said["detail"];
    [&detail["message"], detail, &said["message"]]
        .into_iter()
        .find_map(|words| given(words.as_str().map(str::to_owned)))
}

/// What an answer means. ElevenLabs may say 400 or 422 for a voice that
/// isn't there.
fn judge(provider: SpeechProvider, status: u16, body: &str) -> Lookup {
    let label = provider.label();
    match status {
        200..=299 => match voice_in(provider, body) {
            Some((name, description)) => Lookup::Found { name, description },
            None => Lookup::Failed {
                message: format!("{label} answered, but not with a voice Desk could read"),
            },
        },
        404 => Lookup::NotFound,
        400 | 422 if body.contains("not_found") || body.contains("not found") => Lookup::NotFound,
        401 | 403 => Lookup::KeyRefused {
            message: words_in(body)
                .unwrap_or_else(|| format!("{label} refused the key ({status})")),
        },
        _ => {
            let words = words_in(body).map(|words| format!(": {words}"));
            Lookup::Failed {
                message: format!(
                    "{label} couldn't look that voice up ({status}){}",
                    words.unwrap_or_default()
                ),
            }
        }
    }
}

/// The keys there are now, told apart without holding them.
fn keys_now(keys: &VaultKeys) -> [Option<u64>; SpeechProvider::ALL.len()] {
    SpeechProvider::ALL.map(|provider| {
        keys.speech_key(provider.name()).map(|key| {
            let mut hasher = DefaultHasher::new();
            key.hash(&mut hasher);
            hasher.finish()
        })
    })
}

/// Tells the person's phones of each change to what is kept of their voices
/// and to the speech keys, until `cancel`. A choice is kept through one copy
/// of the hub, which tells the others; a key is seen by each copy for itself,
/// and told to its own phones once it would speak with it.
pub(crate) async fn tell(
    mut events: Receiver<DeskEvent>,
    keys: VaultKeys,
    cancel: CancellationToken,
) {
    let mut look = tokio::time::interval(KEYS_EVERY);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut known = keys_now(&keys);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = look.tick() => {
                let now = keys_now(&keys);
                if std::mem::replace(&mut known, now) == now {
                    continue;
                }
                if let Some(push) = crate::session_push::installed() {
                    let changed = BroadcastMessage::desk_signal(DeskSignal::Voices, None);
                    let _ = push.broadcast().send(changed);
                }
            }
            event = events.recv() => {
                match event {
                    Ok(DeskEvent::State { key, .. }) if key.starts_with(PREFIX) => {}
                    Err(RecvError::Lagged(_)) => {}
                    Ok(_) => continue,
                    Err(RecvError::Closed) => return,
                }
                tokio::time::sleep(TOGETHER).await;
                while events.try_recv().is_ok() {}
                if let Some(push) = crate::session_push::installed() {
                    push.signal(DeskSignal::Voices, None).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn a_refusal_is_told_by_its_status_and_its_words() {
        for (status, said, why) in [
            (402, "no credit", Unspoken::NoCredit),
            (401, r#"{"status":"quota_exceeded"}"#, Unspoken::NoCredit),
            (429, "insufficient_quota", Unspoken::NoCredit),
            (400, "Reference not found", Unspoken::VoiceGone),
            (404, "", Unspoken::VoiceGone),
            (401, "bad key", Unspoken::NoAccess),
            (403, "", Unspoken::NoAccess),
            (429, "slow down", Unspoken::Busy),
            (400, "something else", Unspoken::Unavailable),
            (503, "", Unspoken::Unavailable),
        ] {
            let error = eyre::Report::from(Said {
                status,
                said: said.into(),
            });
            assert_eq!(why_unspoken(&error), why, "{status} {said}");
        }
        assert_eq!(
            why_unspoken(&eyre::eyre!("the request failed")),
            Unspoken::Unavailable
        );
    }

    async fn answers(status: u16, body: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn a_voice_is_named_as_its_provider_names_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/model/abc"))
            .and(header("authorization", "Bearer fish-key"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"title":" Narrator ","description":"Deep and slow","tags":[]}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/voices/xyz"))
            .and(header("xi-api-key", "eleven-key"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"name":"Alice","description":null,"labels":{"accent":"british","gender":"female"}}"#,
            ))
            .mount(&server)
            .await;
        assert_eq!(
            look_up_at(&server.uri(), SpeechProvider::FishAudio, "abc", "fish-key").await,
            Lookup::Found {
                name: "Narrator".into(),
                description: Some("Deep and slow".into())
            }
        );
        assert_eq!(
            look_up_at(
                &server.uri(),
                SpeechProvider::ElevenLabs,
                "xyz",
                "eleven-key"
            )
            .await,
            Lookup::Found {
                name: "Alice".into(),
                description: Some("female, british".into())
            }
        );
    }

    #[tokio::test]
    async fn a_look_up_never_takes_the_key_to_another_address() {
        let elsewhere = answers(200, r#"{"name":"Alice"}"#).await;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", elsewhere.uri().as_str()),
            )
            .mount(&server)
            .await;
        for provider in [SpeechProvider::FishAudio, SpeechProvider::ElevenLabs] {
            let said = look_up_at(&server.uri(), provider, "abc", "the-key").await;
            assert!(matches!(said, Lookup::Failed { .. }), "{said:?}");
        }
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_voice_that_cant_be_had_is_told_apart_without_the_key() {
        let ask = async |status, body: &str| {
            let server = answers(status, body).await;
            look_up_at(&server.uri(), SpeechProvider::ElevenLabs, "abc", "the-key").await
        };
        assert_eq!(ask(404, "").await, Lookup::NotFound);
        assert_eq!(
            ask(400, r#"{"detail":{"status":"voice_not_found"}}"#).await,
            Lookup::NotFound
        );
        let refused = ask(
            401,
            r#"{"detail":{"message":"the-key may not read voices"}}"#,
        )
        .await;
        let Lookup::KeyRefused { message } = &refused else {
            panic!("{refused:?}");
        };
        assert!(message.contains("may not read voices"), "{message}");
        assert!(!message.contains("the-key"), "{message}");
        assert!(matches!(ask(302, "").await, Lookup::Failed { .. }));
        assert!(matches!(ask(500, "").await, Lookup::Failed { .. }));
        assert!(matches!(ask(200, "[]").await, Lookup::Failed { .. }));
        assert_eq!(
            look_up_at("http://127.0.0.1:9", SpeechProvider::FishAudio, "abc", "k").await,
            Lookup::Failed {
                message: "couldn't reach Fish Audio".into()
            }
        );
    }
}
