//! Fish Audio speech synthesis — `POST {base}/v1/tts`.
//!
//! Auth is a Bearer token; the speech model generation (`s1`, `s2-pro`) is
//! selected with a `model` header. The optional `reference_id` picks a voice
//! from the Fish Audio library; omitted, the model's default voice speaks.

use eyre::{eyre, Result};
use reqwest::Client;
use serde_json::json;
use workforce_common::secret::{scrub, KeySlot};
use workforce_common::settings::LlmSpeechConfig;

use super::{Markup, SpeechOutput, SpeechProvider, SpeechRequest, Unspoken};

const DEFAULT_BASE_URL: &str = "https://api.fish.audio";
/// The model Fish Audio serves at no charge ($0.00 per million bytes on its
/// pricing page); every other model is billed, and `s1` retires on
/// 2026-12-31.
pub const FREE_MODEL: &str = "s2.1-pro-free";

/// The model a config that names none speaks with: the free one, so nothing
/// is billed unless the person picks a billed model. The header is always
/// sent: Fish serves a request with no (or an unknown) model on the billed
/// `s2.1-pro`.
const DEFAULT_MODEL: &str = FREE_MODEL;

/// What a refusal from Fish Audio is told as. A 402 is Fish saying the model
/// asked for needs credit on the account, which the bare status doesn't.
fn refusal(status: reqwest::StatusCode, model: &str, body: &str, key: &str) -> String {
    let body = scrub(body, Some(key));
    if status == reqwest::StatusCode::PAYMENT_REQUIRED && model != FREE_MODEL {
        return format!(
            "fish audio wants payment for the {model} model (402): add credit at fish.audio, \
             or speak with the free model, {FREE_MODEL}. {body}"
        );
    }
    format!("fish audio speech returned {status}: {body}")
}

pub struct FishAudioSpeech {
    client: Client,
    api_key: KeySlot,
    base_url: String,
    model: String,
    reference_id: Option<String>,
    /// `"mp3"` or `"wav"`; anything else falls back to mp3.
    format: String,
    speed: Option<f32>,
}

impl FishAudioSpeech {
    pub fn from_config(cfg: &LlmSpeechConfig, api_key: KeySlot) -> Self {
        Self {
            client: crate::llm::image::http_client(120),
            api_key,
            base_url: cfg
                .url
                .clone()
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
                .trim_end_matches('/')
                .to_string(),
            model: cfg
                .model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or(DEFAULT_MODEL)
                .to_string(),
            reference_id: cfg.voice.clone().filter(|v| !v.trim().is_empty()),
            format: if cfg.format == "wav" { "wav" } else { "mp3" }.to_string(),
            speed: cfg.speed,
        }
    }

    /// The `/v1/tts` request for `req`. Fish's `prosody.speed` takes
    /// 0.5–2.0, so a speed outside it is clamped and one that isn't above
    /// zero is left to Fish. By Fish's reference the free model refuses any
    /// speed but its own, so in a conversation, whose voice would then be
    /// lost, it is asked for none.
    fn body(&self, req: &SpeechRequest<'_>) -> serde_json::Value {
        let mut body = json!({
            "text": req.text,
            "format": self.format,
            "latency": if req.live { "balanced" } else { "normal" },
        });
        if self.format == "mp3" {
            body["mp3_bitrate"] = json!(128);
        }
        if let Some(reference_id) = req.voice.as_deref().or(self.reference_id.as_deref()) {
            body["reference_id"] = json!(reference_id);
        }
        if let Some(speed) = req
            .speed
            .or(self.speed)
            .filter(|s| *s > 0.0 && !(req.live && self.model == FREE_MODEL))
        {
            body["prosody"] = json!({ "speed": speed.clamp(0.5, 2.0) });
        }
        body
    }
}

#[async_trait::async_trait]
impl SpeechProvider for FishAudioSpeech {
    async fn synthesize(&self, req: &SpeechRequest<'_>) -> Result<SpeechOutput> {
        let api_key = self.api_key.get()?;
        let body = self.body(req);

        let url = format!("{}/v1/tts", self.base_url);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&api_key)
            .header("model", &self.model)
            .json(&body)
            .send()
            .await
            .map_err(|e| eyre!("fish audio speech request failed: {e}"))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(Unspoken {
                status: status.as_u16(),
                said: refusal(status, &self.model, &body, &api_key),
            }
            .into());
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|e| eyre!("fish audio speech body read failed: {e}"))?
            .to_vec();
        Ok(SpeechOutput {
            bytes,
            media_type: if self.format == "wav" {
                "audio/wav"
            } else {
                "audio/mpeg"
            },
        })
    }

    fn voice_label(&self) -> String {
        match &self.reference_id {
            Some(id) => format!("{}/{}", self.model, id),
            None => format!("{}/default-voice", self.model),
        }
    }

    fn provider_id(&self) -> &'static str {
        "fish_audio"
    }

    fn markup(&self) -> Markup {
        Markup::of("fish_audio", Some(&self.model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_applied_and_reference_optional() {
        let cfg = LlmSpeechConfig {
            provider: "fish_audio".into(),
            ..Default::default()
        };
        let p = FishAudioSpeech::from_config(&cfg, KeySlot::fixed("k"));
        assert_eq!(p.base_url, DEFAULT_BASE_URL);
        assert_eq!(p.model, DEFAULT_MODEL);
        assert!(p.reference_id.is_none());
        assert_eq!(p.voice_label(), "s2.1-pro-free/default-voice");
    }

    #[test]
    fn a_402_on_a_billed_model_says_it_wants_payment_and_names_the_free_model() {
        let paid = refusal(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            "s1",
            "no payment key-123",
            "key-123",
        );
        assert!(paid.contains("wants payment for the s1 model"), "{paid}");
        assert!(paid.contains(FREE_MODEL), "{paid}");
        assert!(!paid.contains("key-123"), "the key is scrubbed: {paid}");
        let free = refusal(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            FREE_MODEL,
            "nope",
            "k",
        );
        assert!(free.starts_with("fish audio speech returned 402"), "{free}");
        let other = refusal(reqwest::StatusCode::BAD_REQUEST, "s1", "bad", "k");
        assert_eq!(other, "fish audio speech returned 400 Bad Request: bad");
    }

    #[test]
    fn a_blank_model_is_the_free_default_never_an_empty_header() {
        for model in [Some(""), Some("  "), None] {
            let cfg = LlmSpeechConfig {
                provider: "fish_audio".into(),
                model: model.map(str::to_string),
                ..Default::default()
            };
            let p = FishAudioSpeech::from_config(&cfg, KeySlot::fixed("k"));
            assert_eq!(p.model, FREE_MODEL, "{model:?}");
            assert_eq!(p.markup(), Markup::FishS2, "the free model is an S2 voice");
        }
        let cfg = LlmSpeechConfig {
            provider: "fish_audio".into(),
            model: Some(" s2.1-pro ".into()),
            ..Default::default()
        };
        let p = FishAudioSpeech::from_config(&cfg, KeySlot::fixed("k"));
        assert_eq!(
            p.model, "s2.1-pro",
            "a billed model is only used when named"
        );
    }

    #[test]
    fn blank_voice_treated_as_unset() {
        let cfg = LlmSpeechConfig {
            provider: "fish_audio".into(),
            voice: Some("  ".into()),
            ..Default::default()
        };
        assert!(FishAudioSpeech::from_config(&cfg, KeySlot::fixed("k"))
            .reference_id
            .is_none());
    }

    #[tokio::test]
    async fn empty_key_fails_fast_with_remedy_not_a_network_call() {
        let cfg = LlmSpeechConfig {
            provider: "fish_audio".into(),
            ..Default::default()
        };
        let p = FishAudioSpeech::from_config(&cfg, KeySlot::fixed(""));
        let err = p
            .synthesize(&SpeechRequest {
                text: "olá",
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err.is::<workforce_common::secret::NoKey>(), "{err}");
    }

    fn fish(speed: Option<f32>, url: Option<String>) -> FishAudioSpeech {
        FishAudioSpeech::from_config(
            &LlmSpeechConfig {
                provider: "fish_audio".into(),
                speed,
                url,
                ..Default::default()
            },
            KeySlot::fixed("k"),
        )
    }

    fn said(speed: Option<f32>) -> SpeechRequest<'static> {
        SpeechRequest {
            text: "olá",
            speed,
            ..Default::default()
        }
    }

    #[test]
    fn a_speed_is_sent_as_prosody_speed_within_fishs_range() {
        let p = fish(None, None);
        for (asked, sent) in [(0.75, 0.75), (1.5, 1.5), (0.2, 0.5), (3.0, 2.0)] {
            assert_eq!(
                p.body(&said(Some(asked)))["prosody"],
                json!({ "speed": sent }),
                "{asked}"
            );
        }
        for unset in [None, Some(0.0), Some(-1.0)] {
            assert!(p.body(&said(unset)).get("prosody").is_none(), "{unset:?}");
        }
    }

    #[test]
    fn the_requests_speed_comes_before_the_configured_one() {
        let p = fish(Some(1.25), None);
        assert_eq!(p.body(&said(Some(0.75)))["prosody"]["speed"], json!(0.75));
        assert_eq!(p.body(&said(None))["prosody"]["speed"], json!(1.25));
    }

    #[test]
    fn the_free_model_is_asked_for_no_speed_in_a_conversation() {
        let on = |model: &str| {
            let cfg = LlmSpeechConfig {
                provider: "fish_audio".into(),
                model: Some(model.into()),
                speed: Some(1.25),
                ..Default::default()
            };
            FishAudioSpeech::from_config(&cfg, KeySlot::fixed("k"))
        };
        for asked in [None, Some(0.75)] {
            let live = SpeechRequest {
                live: true,
                ..said(asked)
            };
            assert!(
                on(FREE_MODEL).body(&live).get("prosody").is_none(),
                "{asked:?}"
            );
            assert!(on("s2.1-pro").body(&live).get("prosody").is_some());
            assert!(on(FREE_MODEL).body(&said(asked)).get("prosody").is_some());
        }
    }

    #[test]
    fn only_a_conversation_is_asked_for_sooner() {
        let p = fish(None, None);
        assert_eq!(p.body(&said(None))["latency"], "normal");
        let live = SpeechRequest {
            live: true,
            ..said(None)
        };
        assert_eq!(p.body(&live)["latency"], "balanced");
    }

    #[tokio::test]
    async fn a_refusal_says_its_status_and_not_the_key() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(402).set_body_string("no credit for key-123"))
            .mount(&server)
            .await;
        let cfg = LlmSpeechConfig {
            provider: "fish_audio".into(),
            model: Some("s2.1-pro".into()),
            url: Some(server.uri()),
            ..Default::default()
        };
        let refused = FishAudioSpeech::from_config(&cfg, KeySlot::fixed("key-123"))
            .synthesize(&said(None))
            .await
            .unwrap_err();
        let unspoken = refused.downcast_ref::<Unspoken>().unwrap();
        assert_eq!(unspoken.status, 402);
        assert!(unspoken.said.contains("wants payment"), "{unspoken}");
        assert!(!unspoken.said.contains("key-123"), "{unspoken}");
    }

    #[tokio::test]
    async fn a_spoken_reply_reaches_fish_at_its_speed() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts"))
            .and(body_partial_json(
                json!({ "text": "olá", "prosody": { "speed": 0.75 } }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"mp3".to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        let spoken = fish(None, Some(server.uri()))
            .synthesize(&said(Some(0.75)))
            .await
            .unwrap();
        assert_eq!(spoken.bytes, b"mp3");
    }
}
