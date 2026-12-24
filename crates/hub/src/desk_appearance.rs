//! `/api/desk/appearance`: the theme Desk is drawn in, for the person's
//! phones.
//!
//! Themes are Desk's, on the person's computer: it hands over the one they
//! chose, with its Night and Day, when it starts and at each change. The hub
//! keeps the last with the person's settings, in Postgres, so any replica
//! gives it, and says on every link when it changed. Only colours are kept,
//! each checked, and nothing else a theme says: the hub works none out, as
//! Desk derives the rest from these and so does the phone.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use workforce_common::channels::desk::DeskSignal;
use workforce_desk::{Authorize, Desk};

/// The person's setting it is kept as.
const SETTING: &str = "appearance";
const BODY_LIMIT: usize = 32 * 1024;
/// Most colours a theme sets itself, over those Desk derives.
const OVERRIDES_MAX: usize = 128;
const TOKEN_CHARS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Appearance {
    /// The theme the person chose; none while Desk follows the system,
    /// between `night` and `day`. Always said, if only as null.
    #[serde(deserialize_with = "Option::deserialize")]
    chosen: Option<Look>,
    night: Look,
    day: Look,
}

/// A theme's own colours, by Desk's names for them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Look {
    background: String,
    signal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default)]
    overrides: BTreeMap<String, String>,
}

/// Whether `s` is `#RRGGBB`, or `#RRGGBBAA` where it may carry alpha.
fn is_colour(s: &str, alpha: bool) -> bool {
    s.strip_prefix('#').is_some_and(|hex| {
        (hex.len() == 6 || (alpha && hex.len() == 8)) && hex.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn is_token(name: &str) -> bool {
    name.len() <= TOKEN_CHARS
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl Look {
    fn check(&self) -> Result<(), &'static str> {
        let base = [
            Some(&self.background),
            Some(&self.signal),
            self.text.as_ref(),
        ];
        if !base.into_iter().flatten().all(|c| is_colour(c, false)) {
            return Err("background, signal and text must be colours like #112233");
        }
        if self.overrides.len() > OVERRIDES_MAX {
            return Err("a theme overrides at most 128 colours");
        }
        if !self.overrides.keys().all(|name| is_token(name)) {
            return Err("an override must have the name of one of Desk's colours");
        }
        if !self.overrides.values().all(|c| is_colour(c, true)) {
            return Err("an override must be a colour like #112233 or #11223344");
        }
        Ok(())
    }
}

impl Appearance {
    fn check(&self) -> Result<(), &'static str> {
        [self.chosen.as_ref(), Some(&self.night), Some(&self.day)]
            .into_iter()
            .flatten()
            .try_for_each(Look::check)
    }
}

type S = State<(Desk, Arc<dyn Authorize>)>;

pub(crate) fn router(desk: Desk, auth: Arc<dyn Authorize>) -> Router {
    Router::new()
        .route("/api/desk/appearance", get(read).put(hand_over))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state((desk, auth))
}

/// What Desk last handed over; null before it has.
async fn read(State((desk, auth)): S, headers: HeaderMap) -> Response {
    if let Err(status) = auth.authorize(&headers, None).await {
        return status.into_response();
    }
    match kept(&desk).await {
        Ok(appearance) => Json(json!({ "appearance": appearance })).into_response(),
        Err(e) => unavailable(&e),
    }
}

/// Takes it from the person's own Desk alone: never a phone, an agent, a
/// session or anyone's sign-in.
async fn hand_over(
    State((desk, auth)): S,
    headers: HeaderMap,
    Json(appearance): Json<Appearance>,
) -> Response {
    if let Err(status) = auth.authorize_desk(&headers).await {
        return status.into_response();
    }
    if let Err(why) = appearance.check() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": why }))).into_response();
    }
    match keep(&desk, &appearance).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => unavailable(&e),
    }
}

async fn kept(desk: &Desk) -> eyre::Result<Option<Appearance>> {
    let setting = desk.store().setting(SETTING).await?;
    Ok(setting.and_then(|value| {
        serde_json::from_value(value)
            .inspect_err(
                |e| tracing::warn!(error = %e, "the kept appearance isn't one this hub reads"),
            )
            .ok()
    }))
}

async fn keep(desk: &Desk, appearance: &Appearance) -> eyre::Result<()> {
    if kept(desk).await?.as_ref() == Some(appearance) {
        return Ok(());
    }
    desk.store()
        .put_setting(SETTING, &serde_json::to_value(appearance)?)
        .await?;
    if let Some(push) = crate::session_push::installed() {
        push.signal(DeskSignal::Appearance, None).await;
    }
    Ok(())
}

fn unavailable(e: &eyre::Report) -> Response {
    tracing::warn!(error = %format!("{e:#}"), "Desk's appearance couldn't be read or kept");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "unavailable" })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(background: &str) -> Look {
        Look {
            background: background.into(),
            signal: "#C6F24E".into(),
            text: None,
            overrides: BTreeMap::from([("shadow".into(), "#00000059".into())]),
        }
    }

    #[test]
    fn only_colours_of_a_theme_are_taken_and_each_is_checked() {
        let fine = Appearance {
            chosen: None,
            night: look("#111210"),
            day: look("#f7f7f2"),
        };
        assert_eq!(fine.check(), Ok(()));
        let long = "a".repeat(TOKEN_CHARS + 1);
        let bad = [
            Look {
                background: "red".into(),
                ..look("#111210")
            },
            look("#11121080"),
            look("#11é21"),
            Look {
                signal: "url(//x.example)".into(),
                ..look("#111210")
            },
            Look {
                text: Some("#12".into()),
                ..look("#111210")
            },
            Look {
                overrides: BTreeMap::from([("muted".into(), "var(--x)".into())]),
                ..look("#111210")
            },
            Look {
                overrides: (0..=OVERRIDES_MAX)
                    .map(|i| (format!("c{i}"), "#111210".into()))
                    .collect(),
                ..look("#111210")
            },
        ]
        .into_iter()
        .chain(
            ["", "__proto__", "a:b", "Muted", long.as_str()].map(|name| Look {
                overrides: BTreeMap::from([(name.to_string(), "#111210".into())]),
                ..look("#111210")
            }),
        );
        for bad in bad {
            for refused in [
                Appearance {
                    chosen: Some(bad.clone()),
                    ..fine.clone()
                },
                Appearance {
                    night: bad.clone(),
                    ..fine.clone()
                },
                Appearance {
                    day: bad.clone(),
                    ..fine.clone()
                },
            ] {
                assert!(refused.check().is_err(), "{refused:?}");
            }
        }
    }
}
