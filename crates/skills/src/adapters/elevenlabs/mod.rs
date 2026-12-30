//! ElevenLabs: speech, sound effects and music, on the person's own
//! accounts.
//!
//! Speech models are read from `GET /v1/models`. ElevenLabs has no list of
//! its sound-effect and music models, so those are read from its published
//! API description, where a new one appears when it is released.

use std::time::Duration;

use eyre::{bail, Result};
use futures::FutureExt;
use reqwest::header::HeaderMap;
use reqwest::Method;
use serde_json::{json, Number, Value};

use super::media::account::{Access, Service, Trouble};
use super::media::models::{Model, Read};
use super::media::order::Order;
use super::media::tools::{finish, given, needed, object, text, Connector, Does, Spec};
use super::media::{speech_fits, Kind};
use super::utils::wrap_fields_in_place;
use crate::definition::SkillDefinition;

pub static SERVICE: Service = Service {
    id: "elevenlabs",
    name: "ElevenLabs",
    hosts: &[
        ("global", "https://api.elevenlabs.io"),
        ("us", "https://api.us.elevenlabs.io"),
        ("eu", "https://api.eu.residency.elevenlabs.io"),
        ("in", "https://api.in.residency.elevenlabs.io"),
        ("sg", "https://api.sg.residency.elevenlabs.io"),
    ],
    makes: &[
        ("speech", "speech_model"),
        ("sound_effects", "sound_effects_model"),
        ("music", "music_model"),
    ],
    only_listed: false,
    sign: |request, key| request.header("xi-api-key", key),
    list: |access| list(access).boxed(),
    check: |access| check(access).boxed(),
};

pub static CONNECTOR: Connector = Connector {
    service: &SERVICE,
    about: "Speech, sound effects and music from ElevenLabs, on your own accounts",
    workspaces_tool: "elevenlabs.workspaces",
    models_tool: "elevenlabs.models",
    specs,
};

pub const READ_TOOLS: &[&str] = &[
    "elevenlabs.workspaces",
    "elevenlabs.models",
    "elevenlabs.voices",
];

/// Each makes something the account is charged for.
pub const WRITE_TOOLS: &[&str] = &[
    "elevenlabs.speech",
    "elevenlabs.sound_effect",
    "elevenlabs.music",
];

pub fn definition() -> SkillDefinition {
    super::media::tools::definition(&CONNECTOR)
}

const SPEECH_PATIENCE: Duration = Duration::from_secs(300);
/// Music is one held-open request, up to ten minutes of it.
const MUSIC_PATIENCE: Duration = Duration::from_secs(900);

/// The format of speech and sound effects where none is named.
const USUAL_FORMAT: &str = "mp3_44100_128";
const FORMAT: &str = "ElevenLabs' own name for an mp3 or wav format, e.g. mp3_44100_192 or \
                      wav_48000 (the larger ones need a larger plan). Omit for the usual mp3.";

/// Whether the key lacks a permission, which it can and still make things.
fn restricted(trouble: &Trouble) -> bool {
    matches!(trouble, Trouble::Refused { code: Some(code), status: 401 | 403, .. }
        if code == "missing_permissions" || code == "insufficient_permissions")
}

async fn list(access: &Access) -> Result<Read> {
    let mut notes = Vec::new();
    let speech = access.read(access.request(Method::GET, "/v1/models")).await;
    let mut models: Vec<Model> = match speech {
        Ok(all) => all
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(speech_model)
            .collect(),
        Err(e) if restricted(&e) => {
            notes.push(
                "This key may not read ElevenLabs' list of speech models (its models_read \
                 permission is off), so none are shown; a model id can still be given."
                    .to_string(),
            );
            Vec::new()
        }
        Err(e) => return Err(e.into()),
    };
    // This list is read only when it is due or a refresh asks, so its other
    // half is read again with it.
    match access
        .published("api-description", true, described(access))
        .await
    {
        Ok(more) => {
            models.extend(more.models);
            if more.stale.is_some() {
                notes.push(
                    "ElevenLabs' published API description couldn't be read just now, so its \
                     sound-effect and music models are the ones read last."
                        .to_string(),
                );
            }
            notes.push(
                "ElevenLabs offers no list of its sound-effect and music models: these are read \
                 now from its published API description."
                    .to_string(),
            );
        }
        Err(_) => notes.push(
            "ElevenLabs offers no list of its sound-effect and music models, and its published \
             API description couldn't be read just now; a model id can still be given."
                .to_string(),
        ),
    }
    Ok(Read { models, notes })
}

fn speech_model(m: &Value) -> Option<Model> {
    let id = m["model_id"].as_str()?;
    (m["can_do_text_to_speech"] != false).then(|| Model {
        id: id.to_string(),
        name: m["name"].as_str().unwrap_or(id).to_string(),
        about: m["description"].as_str().map(str::to_string),
        note: None,
        makes: vec!["speech".to_string()],
    })
}

/// The sound-effect and music models named in ElevenLabs' API description.
async fn described(access: &Access) -> Result<Read> {
    let spec = access.read(access.unsigned("/openapi.json")).await?;
    let schemas = &spec["components"]["schemas"];
    let models: Vec<Model> = [("SFXModelId", "sound_effects"), ("MusicModelID", "music")]
        .into_iter()
        .flat_map(|(schema, makes)| {
            let schema = &schemas[schema];
            schema["enum"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(move |id| Model {
                    id: id.to_string(),
                    name: id.to_string(),
                    about: None,
                    note: (schema["x-fern-enum"][id]["deprecated"] == true)
                        .then_some("Deprecated by ElevenLabs"),
                    makes: vec![makes.to_string()],
                })
        })
        .collect();
    if models.is_empty() {
        bail!("it no longer names them");
    }
    Ok(Read {
        models,
        notes: Vec::new(),
    })
}

async fn check(access: &Access) -> Result<String, Trouble> {
    match access
        .read(access.request(Method::GET, "/v1/user/subscription"))
        .await
    {
        Ok(plan) => Ok(match plan["tier"].as_str().filter(|t| !t.is_empty()) {
            Some(tier) => format!("ElevenLabs, {} plan", tier.replace('_', " ")),
            None => "ElevenLabs".to_string(),
        }),
        // It knew the key, and what the key may not do.
        Err(e) if restricted(&e) => Ok("ElevenLabs, restricted key".to_string()),
        Err(e) => Err(e),
    }
}

fn specs() -> Vec<Spec> {
    vec![
        Spec {
            name: "elevenlabs.voices",
            description: "Find a voice for elevenlabs.speech: the account's own voices, or the \
                          public library with `library`.",
            schema: object(
                json!({
                    "search": { "type": "string", "description": "Words to look for, e.g. 'calm british narrator'" },
                    "library": { "type": "boolean", "description": "Look in the public voice library (a paid plan is needed to use its voices)" },
                    "page": { "type": "string", "description": "`next_page` from the last answer" },
                }),
                &[],
            ),
            does: Does::Reads(|a, i| voices(a, i).boxed()),
        },
        Spec {
            name: "elevenlabs.speech",
            description: "Speak `text` in an ElevenLabs voice and deliver the audio to the chat. \
                          Charged to the account.",
            schema: object(
                json!({
                    "text": { "type": "string", "description": "What to say" },
                    "voice_id": { "type": "string", "description": "From elevenlabs.voices" },
                    "language_code": { "type": "string", "description": "e.g. en, fr" },
                    "stability": { "type": "number", "minimum": 0, "maximum": 1 },
                    "similarity_boost": { "type": "number", "minimum": 0, "maximum": 1 },
                    "style": { "type": "number", "minimum": 0, "maximum": 1 },
                    "speed": { "type": "number", "description": "1 is normal; left out, it is the voice's own" },
                    "output_format": { "type": "string", "description": FORMAT },
                }),
                &["text", "voice_id"],
            ),
            does: Does::Makes(|a, i| speech(a, i).boxed()),
        },
        Spec {
            name: "elevenlabs.sound_effect",
            description: "Make a sound effect from a description (a whoosh, rain on a tent, a \
                          sword drawn) and deliver it to the chat. Charged to the account.",
            schema: object(
                json!({
                    "text": { "type": "string", "description": "The sound" },
                    "duration_seconds": { "type": "number", "minimum": 0.5, "maximum": 30, "description": "Omit to let ElevenLabs choose" },
                    "prompt_influence": { "type": "number", "minimum": 0, "maximum": 1, "description": "How closely to follow the words" },
                    "loop": { "type": "boolean", "description": "Make it loop without a seam" },
                    "output_format": { "type": "string", "description": FORMAT },
                }),
                &["text"],
            ),
            does: Does::Makes(|a, i| sound_effect(a, i).boxed()),
        },
        Spec {
            name: "elevenlabs.music",
            description: "Compose music from a description and deliver it to the chat. Needs a \
                          paid ElevenLabs plan, and can take minutes. Name no artist, song or \
                          label: ElevenLabs refuses those. Charged to the account.",
            schema: object(
                json!({
                    "prompt": { "type": "string", "maxLength": 4100, "description": "Style, mood, instruments, structure, lyrics" },
                    "length_seconds": { "type": "number", "minimum": 3, "maximum": 600, "description": "Omit to let ElevenLabs choose" },
                    "force_instrumental": { "type": "boolean", "description": "No singing" },
                    "output_format": { "type": "string", "description": "ElevenLabs' own name for an mp3 format, e.g. mp3_48000_320. Omit for the usual one." },
                }),
                &["prompt"],
            ),
            does: Does::Makes(|a, i| music(a, i).boxed()),
        },
    ]
}

/// The format asked for, held to ones whose file can be told and played.
fn format<'a>(input: &'a Value, kinds: &[&str]) -> Result<Option<&'a str>> {
    let Some(format) = text(input, "output_format") else {
        return Ok(None);
    };
    if !kinds.iter().any(|k| format.starts_with(k)) {
        bail!(
            "output_format must be one of ElevenLabs' {} formats",
            kinds.join(" or ")
        );
    }
    Ok(Some(format))
}

/// How many bytes a second of `format` takes, from its name: `wav_48000` is
/// samples a second, two bytes each, and `mp3_44100_192` ends in kilobits.
fn bytes_a_second(format: Option<&str>) -> u64 {
    let mut parts = format.unwrap_or(USUAL_FORMAT).split('_');
    let kind = parts.next();
    let last = parts.next_back().and_then(|n| n.parse::<u64>().ok());
    match kind {
        Some("wav") => last.unwrap_or(48_000) * 2,
        _ => last.unwrap_or(320) * 125,
    }
}

/// Sends an order and keeps the file it gives, with what ElevenLabs says it
/// cost.
async fn send(order: Order, input: Value) -> Result<Value> {
    let (media, headers) = order
        .access
        .make_file(order.request(), order.patience, Kind::Audio)
        .await?;
    let mut out = finish(&order, &input, media)?;
    if let Some(credits) = cost(&headers) {
        out["credits"] = json!(credits);
    }
    Ok(out)
}

/// The credits a request took. Only a number is taken for them, as whatever
/// else the header held would reach the agent as this connector's word.
fn cost(headers: &HeaderMap) -> Option<Number> {
    let said = headers.get("character-cost")?.to_str().ok()?;
    said.trim().parse().ok()
}

// The usual values below are the `default`s of ElevenLabs' published API
// description, https://api.elevenlabs.io/openapi.json. A voice's settings
// have some there too, `speed` among them, but left out they are the ones
// stored with the voice, so none is taken for usual.

async fn speech(access: Access, input: Value) -> Result<Order> {
    let said = needed(&input, "text")?.to_string();
    let voice = needed(&input, "voice_id")?;
    if !voice.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!("voice_id is an id from elevenlabs.voices, not a name");
    }
    let path = format!("/v1/text-to-speech/{voice}");
    let format = format(&input, &["mp3_", "wav_"])?;
    let speed = input["speed"].as_f64().unwrap_or(1.0);
    speech_fits(&said, speed, bytes_a_second(format))?;
    let model = access.choose("speech", text(&input, "model")).await?;
    let mut body = given(&input, &["text", "language_code"]);
    body.insert("model_id".into(), json!(model));
    let voice = given(&input, &["stability", "similarity_boost", "style", "speed"]);
    if !voice.is_empty() {
        body.insert("voice_settings".into(), Value::Object(voice));
    }
    Ok(Order {
        access,
        tool: "elevenlabs.speech",
        model,
        path,
        query: given(&input, &["output_format"]),
        body,
        usual: json!({ "query": { "output_format": USUAL_FORMAT } }),
        patience: SPEECH_PATIENCE,
        asked: said,
        send: |order, input| send(order, input).boxed(),
    })
}

async fn sound_effect(access: Access, input: Value) -> Result<Order> {
    let sound = needed(&input, "text")?.to_string();
    format(&input, &["mp3_", "wav_"])?;
    let model = access
        .choose("sound_effects", text(&input, "model"))
        .await?;
    let mut body = given(
        &input,
        &["text", "duration_seconds", "prompt_influence", "loop"],
    );
    body.insert("model_id".into(), json!(model));
    Ok(Order {
        access,
        tool: "elevenlabs.sound_effect",
        model,
        path: "/v1/sound-generation".into(),
        query: given(&input, &["output_format"]),
        body,
        usual: json!({
            "query": { "output_format": USUAL_FORMAT },
            "body": { "prompt_influence": 0.3, "loop": false },
        }),
        patience: SPEECH_PATIENCE,
        asked: sound,
        send: |order, input| send(order, input).boxed(),
    })
}

async fn music(access: Access, input: Value) -> Result<Order> {
    let prompt = needed(&input, "prompt")?.to_string();
    format(&input, &["mp3_"])?;
    let model = access.choose("music", text(&input, "model")).await?;
    let mut body = given(&input, &["prompt", "force_instrumental"]);
    body.insert("model_id".into(), json!(model));
    if let Some(seconds) = input["length_seconds"].as_f64() {
        body.insert(
            "music_length_ms".into(),
            json!((seconds * 1000.0).round() as u64),
        );
    }
    let mut usual = json!({ "body": { "force_instrumental": false } });
    if let Some(format) = usual_music_format(&model) {
        usual["query"] = json!({ "output_format": format });
    }
    Ok(Order {
        access,
        tool: "elevenlabs.music",
        model,
        path: "/v1/music".into(),
        query: given(&input, &["output_format"]),
        body,
        usual,
        patience: MUSIC_PATIENCE,
        asked: prompt,
        send: |order, input| send(order, input).boxed(),
    })
}

/// The format ElevenLabs says it picks for music by `model` when none is
/// named; `None` for a model its description doesn't settle that for.
fn usual_music_format(model: &str) -> Option<&'static str> {
    match model {
        "music_v1" => Some("mp3_44100_128"),
        "music_v2" => Some("mp3_48000_192"),
        _ => None,
    }
}

async fn voices(access: Access, input: Value) -> Result<Value> {
    let library = input["library"] == true;
    let mut query: Vec<(&str, &str)> = vec![("page_size", "30")];
    query.extend(text(&input, "search").map(|s| ("search", s)));
    let path = match library {
        true => {
            query.extend(text(&input, "page").map(|p| ("page", p)));
            "/v1/shared-voices"
        }
        false => {
            query.extend(text(&input, "page").map(|p| ("next_page_token", p)));
            "/v2/voices"
        }
    };
    let answer = access
        .read(access.request(Method::GET, path).query(&query))
        .await?;
    let found: Vec<Value> = answer["voices"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            let mut voice = Value::Object(given(
                v,
                &[
                    "voice_id",
                    "name",
                    "category",
                    "description",
                    "language",
                    "gender",
                    "accent",
                ],
            ));
            if let Some(labels) = v["labels"].as_object() {
                let labels: Vec<&str> = labels.values().filter_map(Value::as_str).collect();
                voice["labels"] = json!(labels.join(", "));
            }
            wrap_fields_in_place(
                &mut voice,
                &["name", "description", "labels"],
                "elevenlabs.voices",
            );
            voice
        })
        .collect();
    let more = answer["has_more"] == true;
    let next = match library {
        true => {
            let page: u64 = text(&input, "page")
                .and_then(|p| p.parse().ok())
                .unwrap_or(0);
            json!((page + 1).to_string())
        }
        false => answer["next_page_token"].clone(),
    };
    let mut out = json!({ "voices": found });
    if more {
        out["next_page"] = next;
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
