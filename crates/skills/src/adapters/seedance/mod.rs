//! Seedance: video from words and from images, on the person's own ModelArk
//! accounts ([`super::model_ark`]). A video takes minutes, so it is a job
//! ([`super::media::jobs`]) which the hub follows to its end.

use chrono::DateTime;
use eyre::{bail, Result};
use futures::future::BoxFuture;
use futures::FutureExt;
use reqwest::Method;
use serde_json::{json, Value};

use super::media::account::{Access, Account, Service, Trouble};
use super::media::jobs::{self, Look, Planned, Watcher, PATIENCE};
use super::media::tools::{given, needed, object, text, Connector, Does, Spec};
use super::media::Kind;
use super::model_ark::{self, Family};
use crate::definition::SkillDefinition;

const FAMILY: Family = Family {
    name: "Seedance",
    word: "seedance",
    domain: "VideoGeneration",
    makes: "video",
};

pub static SERVICE: Service = Service {
    id: "seedance",
    name: "Seedance",
    hosts: model_ark::HOSTS,
    makes: &[("video", "video_model")],
    only_listed: false,
    sign: |request, key| request.bearer_auth(key),
    list: |access| model_ark::list(access, &FAMILY).boxed(),
    check: |access| model_ark::check(access).boxed(),
};

pub static CONNECTOR: Connector = Connector {
    service: &SERVICE,
    about: "Video from words and images from ByteDance's Seedance, on your own accounts",
    workspaces_tool: "seedance.workspaces",
    models_tool: "seedance.models",
    specs,
};

pub const READ_TOOLS: &[&str] = &["seedance.workspaces", "seedance.models", "seedance.status"];

/// Makes something the account is charged for.
pub const WRITE_TOOLS: &[&str] = &["seedance.video"];

pub fn definition() -> SkillDefinition {
    super::media::tools::definition(&CONNECTOR)
}

const TASKS: &str = "/contents/generations/tasks";
/// The most images any model takes to work from.
const MAX_REFERENCES: usize = 30;
/// The lengths any model makes, and the one made when none is asked for.
const SECONDS: std::ops::RangeInclusive<u64> = 2..=30;
const USUAL_SECONDS: u64 = 5;

fn specs() -> Vec<Spec> {
    let image = |what: &str| json!({ "type": "string", "description": what });
    vec![
        Spec {
            name: "seedance.video",
            description: "Start a video with Seedance: from `prompt` alone, from the image it \
                          opens with (`first_frame`, and `last_frame` to end on), or with \
                          `images` of people, places or things to show in it. It takes minutes \
                          and arrives in the chat by itself. Charged to the account by length \
                          and resolution.",
            schema: object(
                json!({
                    "prompt": { "type": "string", "description": "What happens in the video, its look, camera and sound. Put spoken words in double quotes." },
                    "first_frame": image("Artifact id (art_…) of the image it opens with. Its shape is kept."),
                    "last_frame": image("Artifact id of the image it ends on; needs first_frame"),
                    "images": {
                        "type": "array", "items": { "type": "string" }, "maxItems": MAX_REFERENCES,
                        "description": "Artifact ids of images to work from, instead of first_frame. How many depends on the model.",
                    },
                    "seconds": { "type": "integer", "minimum": SECONDS.start(), "maximum": SECONDS.end(), "description": "How long. Default 5. 2.5 and newer make 4 to 30, 2.0 makes 4 to 15." },
                    "resolution": { "type": "string", "enum": ["480p", "720p", "1080p", "4k"], "description": "Omit for the model's usual one. Higher costs more, and not every model has each." },
                    "ratio": { "type": "string", "enum": ["16:9", "4:3", "1:1", "3:4", "9:16", "21:9"], "description": "Its shape. Omit to let the model fit it; leave out with first_frame." },
                    "audio": { "type": "boolean", "description": "false for a silent video, on 2.0 and newer. Omit for the model's usual." },
                    "seed": { "type": "integer", "description": "Repeat it to get a similar result" },
                    "watermark": { "type": "boolean", "description": "Mark the video as AI-generated in its corner. Default false." },
                }),
                &["prompt"],
            ),
            does: Does::Starts(|a, i| plan(a, i).boxed()),
        },
        Spec {
            name: "seedance.status",
            description: "Where a video you started stands, by the `job` id seedance.video gave, \
                          and its artifact id once it is made. Only needed for one started with \
                          `deliver`: false, or when the person asks.",
            schema: object(
                json!({
                    "job": { "type": "string", "description": "The job's id" },
                    "wait_secs": { "type": "integer", "minimum": 0, "maximum": 60, "description": "Wait up to this long for it to end. Default 0." },
                }),
                &["job"],
            ),
            does: Does::ReadsHere(|i| jobs::status(i).boxed()),
        },
    ]
}

async fn plan(access: Access, input: Value) -> Result<Planned> {
    let prompt = needed(&input, "prompt")?.to_string();
    let content = content(&input, &prompt)?;
    // Left out, some models choose the length themselves, and so the price.
    let seconds = match &input["seconds"] {
        Value::Null => USUAL_SECONDS,
        asked => match asked.as_u64().filter(|n| SECONDS.contains(n)) {
            Some(n) => n,
            None => bail!(
                "seconds is a whole number from {} to {}",
                SECONDS.start(),
                SECONDS.end()
            ),
        },
    };
    let model = access.choose("video", text(&input, "model")).await?;
    let usual = usual(&model);
    let mut body = given(&input, &["resolution", "ratio", "seed"]);
    body.insert("model".into(), json!(model));
    body.insert("content".into(), Value::Array(content));
    body.insert("duration".into(), json!(seconds));
    body.insert("watermark".into(), json!(input["watermark"] == true));
    if let Some(audio) = input["audio"].as_bool() {
        body.insert("generate_audio".into(), json!(audio));
    }
    Ok(Planned {
        access,
        model,
        body: Value::Object(body),
        usual,
        asked: prompt,
        send: |access, body| submit(access, body).boxed(),
    })
}

/// What ByteDance publishes that leaving a setting out means, by model
/// (https://docs.byteplus.com/docs/en/modelark/create-video-generation-task-api.md),
/// under the ids it gives them there: `dreamina-seedance-2-0-fast-260128`,
/// `seedance-1-0-pro-250528`. Nothing for any other id.
fn usual(model: &str) -> Value {
    let id = model.strip_prefix("dreamina-").unwrap_or(model);
    let version = id
        .strip_prefix("seedance-")
        .and_then(|id| id.rsplit_once('-'))
        .filter(|(_, date)| date.len() == 6 && date.bytes().all(|b| b.is_ascii_digit()))
        .map(|(version, _)| version);
    let body = match version {
        Some("2-6" | "2-6-flash" | "2-5" | "2-5-flash" | "2-0" | "2-0-fast" | "2-0-mini") => {
            json!({ "resolution": "720p", "generate_audio": true, "seed": -1 })
        }
        // No usual resolution is published for these, and no sound.
        Some("1-0-pro" | "1-0-pro-fast") => json!({ "seed": -1 }),
        _ => return Value::Null,
    };
    json!({ "body": body })
}

/// The words, and the images each in its place.
fn content(input: &Value, prompt: &str) -> Result<Vec<Value>> {
    let (first, last) = (text(input, "first_frame"), text(input, "last_frame"));
    let references = model_ark::ids(&input["images"])?;
    if last.is_some() && first.is_none() {
        bail!("last_frame needs a first_frame to start from");
    }
    if first.is_some() && !references.is_empty() {
        bail!("use first_frame or images, not both: say in `prompt` how each image is used");
    }
    if references.len() > MAX_REFERENCES {
        bail!("Seedance works from at most {MAX_REFERENCES} images");
    }
    let (ids, roles): (Vec<String>, Vec<&str>) = first
        .map(|id| (id.to_string(), "first_frame"))
        .into_iter()
        .chain(last.map(|id| (id.to_string(), "last_frame")))
        .chain(references.into_iter().map(|id| (id, "reference_image")))
        .unzip();
    let images = model_ark::images(&ids)?;
    let shown = images.into_iter().zip(roles).map(
        |(url, role)| json!({ "type": "image_url", "image_url": { "url": url }, "role": role }),
    );
    Ok(std::iter::once(json!({ "type": "text", "text": prompt }))
        .chain(shown)
        .collect())
}

async fn submit(access: Access, body: Value) -> Result<String, Trouble> {
    let request = access.request(Method::POST, TASKS).json(&body);
    let answer = access.make_json(request, PATIENCE).await?;
    answer["id"]
        .as_str()
        .filter(|id| is_id(id))
        .map(str::to_string)
        .ok_or_else(|| Trouble::Unclear("Seedance's answer named no job".to_string()))
}

/// Whether `id` can stand in an address.
fn is_id(id: &str) -> bool {
    (1..=200).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Follows the jobs started on `account` in `region`, as the current person.
pub fn watcher(account: &Account, region: &str) -> Result<Watcher> {
    let access = account.access()?.in_region(region)?;
    Ok(Watcher::new(access, Kind::Video, look))
}

fn look<'a>(access: &'a Access, id: &'a str) -> BoxFuture<'a, Result<Look, Trouble>> {
    async move {
        if !is_id(id) {
            return Err(Trouble::Unreached("the job has no usable id".to_string()));
        }
        let task = access
            .read(access.request(Method::GET, &format!("{TASKS}/{id}")))
            .await?;
        let why = |otherwise: &str| {
            let said = task["error"]["message"].as_str().unwrap_or(otherwise);
            access.hidden(said).chars().take(400).collect::<String>()
        };
        Ok(match task["status"].as_str().unwrap_or_default() {
            "succeeded" => {
                let url = task["content"]["video_url"].as_str();
                let at = task["updated_at"].as_i64();
                Look::Made {
                    url: url.filter(|url| !url.is_empty()).map(str::to_string),
                    at: at.and_then(|at| DateTime::from_timestamp(at, 0)),
                }
            }
            "failed" => Look::Ended(why("no reason given")),
            "cancelled" => Look::Ended(why("it was cancelled")),
            "expired" => Look::Ended(why("it waited too long to be made")),
            _ => Look::Waiting,
        })
    }
    .boxed()
}

#[cfg(test)]
mod tests;
