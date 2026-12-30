//! Fish Audio: speech, on the person's own accounts.
//!
//! Its models are read from its public list. Fish serves and bills a model
//! id it doesn't know as its default one, so only an id on the list is sent.

use std::time::Duration;

use eyre::{bail, Result};
use futures::FutureExt;
use reqwest::Method;
use serde_json::{json, Value};

use super::media::account::{Access, Service, Trouble};
use super::media::models::{Model, Read};
use super::media::order::Order;
use super::media::tools::{finish, given, needed, object, text, Connector, Does, Spec};
use super::media::{speech_fits, Kind};
use super::utils::wrap_fields_in_place;
use crate::definition::SkillDefinition;

pub static SERVICE: Service = Service {
    id: "fish_audio",
    name: "Fish Audio",
    hosts: &[("global", "https://api.fish.audio")],
    makes: &[("speech", "speech_model")],
    only_listed: true,
    sign: |request, key| request.bearer_auth(key),
    list: |access| list(access).boxed(),
    check: |access| check(access).boxed(),
};

pub static CONNECTOR: Connector = Connector {
    service: &SERVICE,
    about: "Speech from Fish Audio, on your own accounts",
    workspaces_tool: "fish_audio.workspaces",
    models_tool: "fish_audio.models",
    specs,
};

pub const READ_TOOLS: &[&str] = &[
    "fish_audio.workspaces",
    "fish_audio.models",
    "fish_audio.voices",
];

/// Makes something the account is charged for.
pub const WRITE_TOOLS: &[&str] = &["fish_audio.speech"];

pub fn definition() -> SkillDefinition {
    super::media::tools::definition(&CONNECTOR)
}

const PATIENCE: Duration = Duration::from_secs(300);

async fn list(access: &Access) -> Result<Read> {
    let answer = access.read(access.unsigned("/compat/v1/models")).await?;
    let models: Vec<Model> = answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| {
            m["architecture"]["output_modalities"]
                .as_array()
                .is_some_and(|makes| makes.iter().any(|w| w == "speech"))
        })
        .filter_map(|m| {
            // The list names them `fish-audio/s3-pro`, a request `s3-pro`.
            let id = m["id"].as_str()?;
            let id = id.strip_prefix("fish-audio/").unwrap_or(id);
            let about = m["description"].as_str();
            Some(Model {
                id: id.to_string(),
                name: m["name"].as_str().unwrap_or(id).to_string(),
                about: about.map(str::to_string),
                // Its list says so only there, in its first word.
                note: about
                    .is_some_and(|words| words.trim_start().starts_with("Deprecated"))
                    .then_some("Deprecated by Fish Audio"),
                makes: vec!["speech".to_string()],
            })
        })
        .collect();
    if models.is_empty() {
        bail!("Fish Audio's list named no speech models");
    }
    Ok(Read {
        models,
        notes: Vec::new(),
    })
}

async fn check(access: &Access) -> Result<String, Trouble> {
    let key = access
        .read(access.request(Method::GET, "/apikey/self"))
        .await?;
    // A key limited to some scopes must have the one speech needs.
    let scopes = ["effective_scopes", "scopes"]
        .iter()
        .find_map(|k| key[*k].as_array().filter(|s| !s.is_empty()));
    if scopes.is_some_and(|s| !s.iter().any(|w| w == "tts:write" || w == "*")) {
        return Err(Trouble::Refused {
            status: 403,
            code: Some("insufficient_scope".into()),
            message: "This Fish Audio key can't make speech: give it the tts:write scope".into(),
        });
    }
    Ok("Fish Audio".to_string())
}

fn specs() -> Vec<Spec> {
    vec![
        Spec {
            name: "fish_audio.voices",
            description: "Find a voice for fish_audio.speech: public ones, or the account's own \
                          with `mine`.",
            schema: object(
                json!({
                    "search": { "type": "string", "description": "Words in the voice's title" },
                    "mine": { "type": "boolean", "description": "Only this account's own voices" },
                    "language": { "type": "string", "description": "e.g. en, zh" },
                    "page": { "type": "integer", "minimum": 1 },
                }),
                &[],
            ),
            does: Does::Reads(|a, i| voices(a, i).boxed()),
        },
        Spec {
            name: "fish_audio.speech",
            description: "Speak `text` with Fish Audio and deliver the audio to the chat. \
                          Charged to the account.",
            schema: object(
                json!({
                    "text": { "type": "string", "description": "What to say" },
                    "voice_id": { "type": "string", "description": "From fish_audio.voices; omit for Fish's own voice" },
                    "format": { "type": "string", "enum": ["mp3", "wav"], "description": "Default mp3" },
                    "speed": { "type": "number", "minimum": 0.5, "maximum": 2, "description": "1 is normal" },
                    "temperature": { "type": "number", "minimum": 0, "maximum": 1, "description": "Higher is more varied" },
                }),
                &["text"],
            ),
            does: Does::Makes(|a, i| speech(a, i).boxed()),
        },
    ]
}

async fn speech(access: Access, input: Value) -> Result<Order> {
    let said = needed(&input, "text")?.to_string();
    let format = text(&input, "format").unwrap_or("mp3");
    if !["mp3", "wav"].contains(&format) {
        bail!("format is mp3 or wav");
    }
    // Fish's usual rates: 128 kilobits, or 44,100 samples of two bytes.
    let bytes_a_second = if format == "wav" { 88_200 } else { 16_000 };
    let speed = input["speed"].as_f64().unwrap_or(1.0);
    speech_fits(&said, speed, bytes_a_second)?;
    let model = access.choose("speech", text(&input, "model")).await?;
    let mut body = given(&input, &["text", "temperature"]);
    body.insert("format".into(), json!(format));
    body.insert("latency".into(), json!("normal"));
    if let Some(voice) = text(&input, "voice_id") {
        body.insert("reference_id".into(), json!(voice));
    }
    if let Some(speed) = input["speed"].as_f64() {
        body.insert("prosody".into(), json!({ "speed": speed }));
    }
    Ok(Order {
        access,
        tool: "fish_audio.speech",
        model,
        path: "/v1/tts".into(),
        query: Default::default(),
        body,
        // From Fish's published API description,
        // https://docs.fish.audio/api-reference/openapi.json. The format is always sent.
        usual: json!({ "body": { "temperature": 0.7, "prosody": { "speed": 1 } } }),
        patience: PATIENCE,
        asked: said,
        send: |order, input| send(order, input).boxed(),
    })
}

async fn send(order: Order, input: Value) -> Result<Value> {
    let request = order.request().header("model", &order.model);
    let (media, _) = order
        .access
        .make_file(request, order.patience, Kind::Audio)
        .await?;
    finish(&order, &input, media)
}

async fn voices(access: Access, input: Value) -> Result<Value> {
    let page = input["page"].as_u64().unwrap_or(1).max(1);
    let mut query = vec![
        ("page_size", "30".to_string()),
        ("page_number", page.to_string()),
    ];
    query.extend(text(&input, "search").map(|s| ("title", s.to_string())));
    query.extend(text(&input, "language").map(|l| ("language", l.to_string())));
    if input["mine"] == true {
        query.push(("self", "true".to_string()));
    }
    let answer = access
        .read(access.request(Method::GET, "/model").query(&query))
        .await?;
    let found: Vec<Value> = answer["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            let mut voice = Value::Object(given(v, &["title", "description", "languages"]));
            voice["voice_id"] = v["_id"].clone();
            wrap_fields_in_place(&mut voice, &["title", "description"], "fish_audio.voices");
            voice
        })
        .collect();
    let mut out = json!({ "voices": found });
    if answer["has_more"] == true {
        out["next_page"] = json!(page + 1);
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
