//! Choosing an account's default models: what a settings page shows, and
//! what it may keep.

use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use serde::Serialize;

use super::account::Access;
use super::models::Model;

/// The models to choose from for one thing an account makes.
#[derive(Debug, Clone, Serialize)]
pub struct Choice {
    pub makes: &'static str,
    /// The default kept now. It may no longer be among `models`.
    pub chosen: Option<String>,
    pub models: Vec<Model>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Choices {
    pub choices: Vec<Choice>,
    pub notes: Vec<String>,
    /// When the provider last gave this list.
    pub read_at: DateTime<Utc>,
    /// Why this is an earlier list and not one read now.
    pub stale: Option<String>,
}

pub async fn choices(access: &Access, refresh: bool) -> Result<Choices> {
    let listed = access.models(refresh).await?;
    let choices = access
        .service
        .makes
        .iter()
        .map(|(makes, _)| Choice {
            makes,
            chosen: access.default_model(makes).map(str::to_string),
            models: listed
                .models
                .iter()
                .filter(|m| m.makes(makes))
                .cloned()
                .collect(),
        })
        .collect();
    Ok(Choices {
        choices,
        notes: listed.notes,
        read_at: listed.read_at,
        stale: listed.stale,
    })
}

/// Whether `id` can be kept as the default for what `makes` names: it is on
/// the provider's list now. Where the provider shows this key no list, any
/// id is taken, unless it would bill an unknown one as another.
pub async fn keepable(access: &Access, makes: &str, id: &str) -> Result<()> {
    let name = access.service.name;
    let well_formed = !id.is_empty()
        && id.len() <= 200
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'));
    if !well_formed {
        return Err(eyre!("That isn't a model id"));
    }
    let has = |models: &[Model]| models.iter().any(|m| m.id == id && m.makes(makes));
    let mut listed = access.models(false).await?;
    if !has(&listed.models) {
        // Released since the list was read, perhaps.
        listed = access.models(true).await?;
    }
    let none = !listed.models.iter().any(|m| m.makes(makes));
    match has(&listed.models) || (none && !access.service.only_listed) {
        true => Ok(()),
        false => Err(eyre!("{name} has no {makes} model '{id}' now")),
    }
}
