//! Seedream: images from words, and edits of images, on the person's own
//! ModelArk accounts ([`super::model_ark`]).

use std::time::Duration;

use base64::Engine as _;
use eyre::{bail, Result};
use futures::FutureExt;
use serde_json::{json, Value};
use workforce_agent::security::external_content::wrap_external_content;

use super::media::account::{Access, Service, Trouble};
use super::media::order::Order;
use super::media::stage::Media;
use super::media::tools::{finish_all, given, needed, object, text, Connector, Does, Spec};
use super::media::Kind;
use super::model_ark::{self, Family};
use crate::definition::SkillDefinition;

const FAMILY: Family = Family {
    name: "Seedream",
    word: "seedream",
    domain: "ImageGeneration",
    makes: "images",
};

pub static SERVICE: Service = Service {
    id: "seedream",
    name: "Seedream",
    hosts: model_ark::HOSTS,
    makes: &[("images", "image_model")],
    only_listed: false,
    sign: |request, key| request.bearer_auth(key),
    list: |access| model_ark::list(access, &FAMILY).boxed(),
    check: |access| model_ark::check(access).boxed(),
};

pub static CONNECTOR: Connector = Connector {
    service: &SERVICE,
    about: "Images and image edits from ByteDance's Seedream, on your own accounts",
    workspaces_tool: "seedream.workspaces",
    models_tool: "seedream.models",
    specs,
};

pub const READ_TOOLS: &[&str] = &["seedream.workspaces", "seedream.models"];

/// Makes something the account is charged for.
pub const WRITE_TOOLS: &[&str] = &["seedream.image"];

pub fn definition() -> SkillDefinition {
    super::media::tools::definition(&CONNECTOR)
}

/// How long one image may take. A Codex coding round waits ten minutes for a
/// call, which leaves room for it and for the person's approval before it.
const PATIENCE: Duration = Duration::from_secs(300);
/// A set is one held-open request too, and all its images are made in it.
const SET_PATIENCE: Duration = Duration::from_secs(600);
/// The most images any model takes to work from, and makes at once.
const MAX_INPUTS: usize = 14;
const MAX_SET: u64 = 15;

fn specs() -> Vec<Spec> {
    vec![Spec {
        name: "seedream.image",
        description: "Make an image from `prompt` with Seedream, or edit or combine the images \
                      in `images`, and deliver it to the chat. Each image is charged to the \
                      account. For an edit, say in `prompt` what to change and what to keep.",
        schema: object(
            json!({
                "prompt": { "type": "string", "description": "What to make or change. Say the shape here (e.g. 'wide 16:9') unless `size` gives pixels." },
                "images": {
                    "type": "array", "items": { "type": "string" }, "maxItems": MAX_INPUTS,
                    "description": "Artifact ids (art_…) of images to edit or work from. The newer models take up to 10.",
                },
                "size": { "type": "string", "description": "A size the model has (1K, 1.5K, 2K, 3K or 4K) or pixels like 2048x1152. Omit for its usual size." },
                "format": { "type": "string", "enum": ["png", "jpeg"], "description": "Omit for the model's usual one; Seedream 4.5 and older only make jpeg." },
                "background": { "type": "string", "enum": ["auto", "transparent", "opaque"], "description": "transparent needs png and a 5.0-pro or newer model" },
                "set": { "type": "integer", "minimum": 1, "default": 1, "maximum": MAX_SET, "description": "Up to this many related images from one request, each charged. Only 5.0-lite, 4.5 and 4.0 can." },
                "watermark": { "type": "boolean", "default": false, "description": "Mark the image as AI-generated in its corner. Default false." },
            }),
            &["prompt"],
        ),
        does: Does::Makes(|a, i| image(a, i).boxed()),
    }]
}

async fn image(access: Access, input: Value) -> Result<Order> {
    let prompt = needed(&input, "prompt")?.to_string();
    let ids: Vec<String> = match &input["images"] {
        Value::Null => Vec::new(),
        Value::Array(all) => all
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| eyre::eyre!("images is a list of artifact ids"))?,
        _ => bail!("images is a list of artifact ids"),
    };
    if ids.len() > MAX_INPUTS {
        bail!("Seedream works from at most {MAX_INPUTS} images");
    }
    let images = model_ark::images(&ids)?;
    let model = access.choose("images", text(&input, "model")).await?;

    let mut body = given(&input, &["size", "background"]);
    body.insert("model".into(), json!(model));
    body.insert("prompt".into(), json!(prompt));
    let set = input["set"].as_u64().filter(|n| *n > 1);
    // One image comes in the answer itself. A set could outgrow it, and all
    // be lost, so each of its images is fetched from its own address.
    let format = if set.is_some() { "url" } else { "b64_json" };
    body.insert("response_format".into(), json!(format));
    body.insert("watermark".into(), json!(input["watermark"] == true));
    if let Some(format) = text(&input, "format") {
        body.insert("output_format".into(), json!(format));
    }
    match images.len() {
        0 => {}
        1 => {
            body.insert("image".into(), json!(images[0]));
        }
        _ => {
            body.insert("image".into(), json!(images));
        }
    }
    if let Some(set) = set {
        body.insert("sequential_image_generation".into(), json!("auto"));
        body.insert(
            "sequential_image_generation_options".into(),
            json!({ "max_images": set.min(MAX_SET) }),
        );
    }
    let patience = if set.is_some() {
        SET_PATIENCE
    } else {
        PATIENCE
    };
    Ok(Order {
        access,
        tool: "seedream.image",
        model,
        path: "/images/generations".into(),
        query: Default::default(),
        body,
        // How many and the watermark are always as asked in the body.
        usual: Value::Null,
        patience,
        asked: prompt,
        send: |order, input| send(order, input).boxed(),
    })
}

async fn send(order: Order, input: Value) -> Result<Value> {
    let access = &order.access;
    let answer = access.make_json(order.request(), order.patience).await?;
    let (made, failed) = files(access, &answer).await?;
    let mut out = finish_all(&order, &input, made)?;
    if !failed.is_empty() {
        // The provider's words, some of them.
        let fenced = |why: &String| wrap_external_content(why, SERVICE.id).wrapped_content;
        out["not_made"] = json!(failed.iter().map(fenced).collect::<Vec<_>>());
    }
    Ok(out)
}

/// The images `answer` carries, and why each other one of a set isn't here.
async fn files(access: &Access, answer: &Value) -> Result<(Vec<Media>, Vec<String>)> {
    let mut made = Vec::new();
    let mut missing = Vec::new();
    // One that was made, and charged for, and can't be used.
    let mut lost = false;
    for one in answer["data"].as_array().into_iter().flatten() {
        let got = match (one["b64_json"].as_str(), one["url"].as_str()) {
            (Some(b64), _) => Some(decoded(b64)),
            (None, Some(url)) => Some(access.net.files.fetch(url, Kind::Image).await),
            (None, None) => None,
        };
        match got {
            Some(Ok(media)) => made.push(media),
            Some(Err(why)) => {
                lost = true;
                missing.push(format!("made, but {why}"));
            }
            None => {
                let why = one["error"]["message"].as_str();
                let why = access.hidden(why.unwrap_or("no reason given"));
                missing.push(why.chars().take(400).collect());
            }
        }
    }
    if !made.is_empty() {
        return Ok((made, missing));
    }
    Err(match missing.first() {
        Some(why) if !lost => Trouble::Refused {
            status: 200,
            code: None,
            message: format!("Seedream made no image: {why}"),
        },
        Some(why) => Trouble::Unclear(format!("Seedream: {why}")),
        None => Trouble::Unclear("Seedream's answer held no image".to_string()),
    }
    .into())
}

fn decoded(b64: &str) -> Result<Media> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| eyre::eyre!("an image couldn't be read"))?;
    if bytes.len() > Kind::Image.max_bytes() {
        bail!("an image is too large to keep");
    }
    let mime = Kind::Image.check(&bytes)?;
    Ok(Media { bytes, mime })
}

#[cfg(test)]
mod tests;
