//! Seedream: images from words, and edits of images, on the person's own
//! ModelArk accounts ([`super::model_ark`]).

use std::time::Duration;

use base64::Engine as _;
use eyre::{bail, Result};
use futures::stream::{self, StreamExt as _};
use futures::FutureExt as _;
use serde_json::{json, Value};
use tokio::time::{timeout_at, Instant};
use workforce_agent::security::external_content::wrap_external_content;

use super::media::account::{Access, Service, Trouble};
use super::media::order::Order;
use super::media::stage::{stage, Media, Staged};
use super::media::tools::{
    answered, given, kept_so_far, needed, object, stem, text, Connector, Does, Spec, LOST, REFUSED,
};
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
/// How long bringing in the images of a set may take after it, all together,
/// and how many are fetched at once.
const FETCHING: Duration = Duration::from_secs(300);
const AT_ONCE: usize = 4;
/// What a request for a set has in its body.
const SET: &str = "sequential_image_generation";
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

    let usual = usual(&model);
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
        body.insert(SET.into(), json!("auto"));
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
        usual,
        patience,
        asked: prompt,
        send: |order, input| send(order, input).boxed(),
    })
}

/// What ByteDance publishes that leaving a setting out means, by model
/// (https://docs.byteplus.com/docs/en/modelark/image-generation-api.md),
/// under the ids it gives them there
/// (https://docs.byteplus.com/docs/en/modelark/image-generation-tutorial.md):
/// `dola-seedream-5-0-pro-260628`, and `seedream-5-0-260128` for 5.0-lite.
/// Nothing for any other id.
fn usual(model: &str) -> Value {
    let id = model.strip_prefix("dola-").unwrap_or(model);
    let Some(version) = id.strip_prefix("seedream-") else {
        return Value::Null;
    };
    let version = match version.rsplit_once('-') {
        Some((version, date)) if date.len() == 6 && date.parse::<u32>().is_ok() => version,
        _ => version,
    };
    let body = match version {
        "5-5" => json!({ "size": "2K", "output_format": "png", "background": "auto" }),
        "5-0-pro" | "5-0-flash" => {
            json!({ "size": "2K", "output_format": "jpeg", "background": "opaque" })
        }
        "5-0" | "5-0-lite" => json!({ "size": "2048x2048", "output_format": "jpeg" }),
        "4-5" | "4-0" => json!({ "size": "2048x2048" }),
        _ => return Value::Null,
    };
    json!({ "body": body })
}

async fn send(order: Order, input: Value) -> Result<Value> {
    let access = &order.access;
    if order.body.contains_key(SET) {
        access.waits(order.patience + FETCHING)?;
    }
    let answer = access.make_json(order.request(), order.patience).await?;
    let mut arrived = brought_in(&order, &input, &answer).await;
    arrived.kept.sort_by_key(|(place, _)| *place);
    arrived.refused.sort();
    arrived.lost.sort();
    let Arrived {
        kept,
        refused,
        lost,
    } = arrived;
    if kept.is_empty() {
        // One that was charged for comes first: the request is then held,
        // and told of in this connector's own words.
        return Err(match (lost.first(), refused.into_iter().next()) {
            (Some((_, why)), _) => Trouble::Unclear(format!(
                "Seedream made {}, but none could be brought in: {why}",
                match lost.len() {
                    1 => "an image".to_string(),
                    n => format!("{n} images"),
                }
            )),
            (None, Some((_, why))) => Trouble::Refused {
                status: 200,
                code: None,
                message: format!("Seedream made no image: {why}"),
            },
            (None, None) => Trouble::Unclear("Seedream's answer held no image".to_string()),
        }
        .into());
    }
    let kept: Vec<Staged> = kept.into_iter().map(|(_, file)| file).collect();
    let mut out = answered(&order, &input, &kept);
    if !refused.is_empty() {
        // The provider's words.
        let fenced = |why: &str| wrap_external_content(why, SERVICE.id).wrapped_content;
        out[REFUSED] = refused
            .iter()
            .map(|(place, why)| json!({ "image": place, "why": fenced(why) }))
            .collect();
    }
    if !lost.is_empty() {
        out[LOST] = lost
            .iter()
            .map(|(place, why)| json!({ "image": place, "why": why }))
            .collect();
        out["charged"] = json!(
            "The images under `lost` were made and charged for, but couldn't be brought in. Tell \
             the person. Asking again makes the whole set again and charges for every image of \
             it, so ask them first; this same request is refused for a day."
        );
    }
    Ok(out)
}

/// The images of one answer, each by its place in it from 1, which is also
/// in its file's name.
#[derive(Default)]
struct Arrived {
    kept: Vec<(usize, Staged)>,
    /// Not made, and why, in the provider's words.
    refused: Vec<(usize, String)>,
    /// Made and charged for, and why it isn't here, in this connector's.
    lost: Vec<(usize, String)>,
}

/// Why an image isn't here.
enum Missing {
    Refused(String),
    Lost(String),
}

/// Keeps each image `answer` carries as it arrives, so that one that fails,
/// or a hub that goes down, loses no other.
async fn brought_in(order: &Order, input: &Value, answer: &Value) -> Arrived {
    let until = Instant::now() + FETCHING;
    let mut coming = Vec::new();
    for one in answer["data"].as_array().into_iter().flatten() {
        coming.push(fetched(&order.access, coming.len() + 1, one, until));
    }
    let several = coming.len() > 1;
    let stem = stem(input, &order.asked);
    let mut arrived = Arrived::default();
    let mut ids = Vec::new();
    let mut coming = stream::iter(coming).buffer_unordered(AT_ONCE);
    while let Some((place, got)) = coming.next().await {
        let name = match several {
            true => format!("{stem}-{place}"),
            false => stem.clone(),
        };
        let kept = got.and_then(|media| {
            stage(order.tool, &name, media).map_err(|e| Missing::Lost(e.to_string()))
        });
        match kept {
            Ok(file) => {
                ids.push(file.id.clone());
                arrived.kept.push((place, file));
                if several {
                    kept_so_far(&ids).await;
                }
            }
            Err(Missing::Refused(why)) => arrived.refused.push((place, why)),
            Err(Missing::Lost(why)) => arrived.lost.push((place, why)),
        }
    }
    arrived
}

/// The image `one` of an answer says is at `place` in it, had by `until`.
async fn fetched(
    access: &Access,
    place: usize,
    one: &Value,
    until: Instant,
) -> (usize, Result<Media, Missing>) {
    let got = match (one["b64_json"].as_str(), one["url"].as_str()) {
        (Some(b64), _) => decoded(b64),
        (None, Some(url)) => {
            let fetch = access.net.files.fetch(url, Kind::Image);
            timeout_at(until, fetch)
                .await
                .unwrap_or_else(|_| Err(eyre::eyre!("it couldn't be fetched in time")))
        }
        (None, None) => {
            let why = one["error"]["message"].as_str();
            let why = access.hidden(why.unwrap_or("no reason given"));
            let why = why.chars().take(400).collect();
            return (place, Err(Missing::Refused(why)));
        }
    };
    (place, got.map_err(|e| Missing::Lost(e.to_string())))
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
