//! ByteDance's ModelArk, where Seedream and Seedance are served: one API and
//! one kind of key, in a few regions that don't share keys.

use base64::Engine as _;
use eyre::{bail, Result};
use reqwest::Method;
use serde_json::Value;

use super::media::account::{Access, Trouble};
use super::media::models::{Model, Read};
use super::media::stage::current_agent;
use super::media::Kind;
use super::utils::resolve_staged_file;

/// BytePlus' two regions, and Volcano Engine in China.
pub const HOSTS: &[(&str, &str)] = &[
    ("asia", "https://ark.ap-southeast.bytepluses.com/api/v3"),
    ("eu", "https://ark.eu-west.bytepluses.com/api/v3"),
    ("china", "https://ark.cn-beijing.volces.com/api/v3"),
];

/// The largest image it takes, and all of a request's together: a request is
/// at most 64 MB, and base64 makes a file a third larger.
const MAX_IMAGE: usize = 30 * 1024 * 1024;
const MAX_IMAGES: usize = 45 * 1024 * 1024;

/// A family of its models: `seedream`, which its list says work in
/// `ImageGeneration`.
pub struct Family {
    pub name: &'static str,
    pub word: &'static str,
    pub domain: &'static str,
    pub makes: &'static str,
}

/// The models of `family` the account's list shows now.
pub async fn list(access: &Access, family: &Family) -> Result<Read> {
    let answer = access.read(access.request(Method::GET, "/models")).await?;
    let Some(all) = answer["data"].as_array() else {
        bail!("{}'s list of models couldn't be read", access.service.name);
    };
    let models: Vec<Model> = all.iter().filter_map(|m| model(m, family)).collect();
    let mut notes = vec![format!(
        "A model also has to be activated in the ModelArk console before {} serves it.",
        family.name
    )];
    if models.is_empty() {
        notes.push(format!(
            "This account's region lists no {} models.",
            family.name
        ));
    }
    Ok(Read { models, notes })
}

fn model(m: &Value, family: &Family) -> Option<Model> {
    let word = |key: &str| m[key].as_str().filter(|s| !s.is_empty());
    let id = word("id")?;
    let named = [Some(id), word("name")]
        .into_iter()
        .flatten()
        .any(|s| s.to_ascii_lowercase().contains(family.word));
    // The list may leave a model's domain out.
    if !named || word("domain").is_some_and(|d| d != family.domain) {
        return None;
    }
    Some(Model {
        id: id.to_string(),
        name: word("name").unwrap_or(id).to_string(),
        about: (word("status") == Some("Retiring"))
            .then(|| "Being retired: it works now and will stop".to_string()),
        makes: vec![family.makes.to_string()],
    })
}

/// Whether the key works, by reading the list, which is free.
pub async fn check(access: &Access) -> Result<String, Trouble> {
    access.read(access.request(Method::GET, "/models")).await?;
    Ok("ByteDance ModelArk".to_string())
}

/// The artifact ids `images`, a tool's input, lists.
pub fn ids(images: &Value) -> Result<Vec<String>> {
    match images {
        Value::Null => Some(Vec::new()),
        Value::Array(all) => all
            .iter()
            .map(|v| v.as_str().or(v["artifact_id"].as_str()).map(str::to_string))
            .collect(),
        _ => None,
    }
    .ok_or_else(|| eyre::eyre!("images is a list of artifact ids"))
}

/// The images `ids` name, as the `data:` addresses a request carries them
/// in: each one the caller's to read, and an image by its own bytes.
pub fn images(ids: &[String]) -> Result<Vec<String>> {
    let agent = current_agent()?;
    let mut total = 0;
    ids.iter()
        .map(|id| {
            let file = resolve_staged_file(&agent, id)?;
            let mime = Kind::Image
                .check(&file.bytes)
                .map_err(|_| eyre::eyre!("{id} is not an image"))?;
            total += file.bytes.len();
            if file.bytes.len() > MAX_IMAGE || total > MAX_IMAGES {
                bail!("the images are too large: 30 MB each and 45 MB together at most");
            }
            let bytes = base64::engine::general_purpose::STANDARD.encode(&file.bytes);
            Ok(format!("data:{mime};base64,{bytes}"))
        })
        .collect()
}
