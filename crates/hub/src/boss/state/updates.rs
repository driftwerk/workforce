//! `/api/desk/boss/{agent}/updates` (DW-871 §7.1): the person's update
//! settings for their conversation with a boss that runs as one, read and
//! changed by the one writer, [`crate::boss::updates::set`].
//!
//! The conversation is the one of `?scope=`: `main`, or a group's key; on
//! this hub's Desk, its boss's own when unsaid, and only for the person it
//! works for. A group's boss here keeps the person's own settings over its
//! owner's; with no conversation yet, there is nothing to keep them for.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono_tz::Tz;
use serde_json::{json, Value};
use workforce_common::oversight::{Cadence, Oversight, Runtime};

use super::{boss_of, failed, person_asking, refusal, theirs, Asked, Boss, Routes, S};
use crate::boss::store::{Conversation, SetBy};
use crate::boss::updates::{self, Kept, NotSet};
use crate::boss::Bosses;
use crate::desk_crew::CrewHub;
use crate::serve::AgentService;

/// Where the boss asked of keeps the person's settings.
enum Keeper {
    /// This hub's Desk's boss, the person's own: its config.toml.
    Desks {
        crew: Arc<CrewHub>,
        service: Arc<AgentService>,
        oversight: Box<Oversight>,
    },
    /// A group's boss here: the person's own row, over its owner's config.
    Groups(Arc<AgentService>),
}

/// The conversation asked of, by the person asking, with where its boss
/// keeps their settings.
struct Found {
    bosses: Bosses,
    person: String,
    keeper: Keeper,
    c: Option<Conversation>,
}

/// The person asking about the boss `agent`'s conversation with them, as
/// asked: refused unless it is a boss of theirs that runs as one
/// conversation, and, for a group's, they have one with it.
async fn found(r: &Routes, h: &HeaderMap, q: &Asked, agent: &str) -> Result<Found, Response> {
    let (person, bosses) = person_asking(r, h, q.token.as_deref()).await?;
    let no_boss = || refusal(StatusCode::NOT_FOUND, "no_boss");
    let boss = boss_of(r, &person, agent, q.scope.as_deref()).ok_or_else(no_boss)?;
    if boss.runtime(&r.state) != Runtime::Conversation {
        return Err(refusal(StatusCode::NOT_FOUND, "not_a_conversation"));
    }
    let (keeper, scope) = match boss {
        Boss::Desks(service, oversight) => {
            let crew = r.crew.clone().ok_or_else(no_boss)?;
            let key = crate::boss::conversation::key_of(&crew, &service, &oversight)
                .filter(|key| key.person == person)
                .ok_or_else(no_boss)?;
            let keeper = Keeper::Desks {
                crew,
                service,
                oversight,
            };
            (keeper, q.scope.clone().unwrap_or(key.scope))
        }
        Boss::Groups(service) => (
            Keeper::Groups(service),
            q.scope.clone().ok_or_else(no_boss)?,
        ),
    };
    let c = theirs(&bosses, &person, agent, Some(&scope))
        .await
        .map_err(failed)?
        .into_iter()
        .next();
    match (&keeper, c) {
        (Keeper::Groups(_), None) => Err(refusal(StatusCode::NOT_FOUND, "no_conversations")),
        (_, c) => Ok(Found {
            bosses,
            person,
            keeper,
            c,
        }),
    }
}

impl Found {
    /// Where its settings are kept, read on `r`, and its person's timezone.
    fn kept<'a>(&'a self, r: &Routes) -> (Kept<'a>, Tz) {
        match &self.keeper {
            Keeper::Desks {
                crew,
                service,
                oversight,
            } => (
                Kept::Config {
                    crew,
                    service,
                    oversight,
                    editor: Some(&self.person),
                },
                crew.desk().timezone(),
            ),
            Keeper::Groups(service) => (
                Kept::Row {
                    base: r.state.uplinks.oversight.of(service).updates.cadence,
                },
                service.config.user_timezone(),
            ),
        }
    }

    /// Its person's settings now, kept where `kept` keeps them.
    async fn cadence(&self, kept: &Kept<'_>) -> Cadence {
        match (kept, &self.c) {
            (Kept::Row { base }, Some(c)) => {
                updates::of(self.bosses.store.as_ref(), c, *base).await
            }
            (Kept::Row { base }, None) => *base,
            (Kept::Config { oversight, .. }, _) => oversight.updates.cadence,
        }
    }
}

/// What Desk shows of `f`'s settings, `cadence` when said, else as they
/// are kept now.
async fn answer(r: &Routes, f: &Found, cadence: Option<Cadence>) -> Response {
    let (kept, tz) = f.kept(r);
    let cadence = match cadence {
        Some(cadence) => cadence,
        None => f.cadence(&kept).await,
    };
    match updates::shown(f.bosses.store.as_ref(), &kept, cadence, tz, f.c.as_ref()).await {
        Ok(shown) => Json(shown).into_response(),
        Err(e) => failed(e),
    }
}

/// A change refused, `said` in the settings' own words.
fn refused(said: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "refused", "said": said })),
    )
        .into_response()
}

/// What of `body` isn't a change Desk may ask for: anything but an object
/// of a `preset` and `[oversight.updates]`'s keys.
fn unasked(body: &Value) -> Option<String> {
    let Some(keys) = body.as_object() else {
        return Some("Not changed: say the settings to change.".into());
    };
    keys.keys()
        .find(|k| *k != "preset" && !Cadence::KEYS.contains(&k.as_str()))
        .map(|k| format!("Not changed: {k} isn't one of the update settings."))
}

pub(super) async fn read(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Asked>,
) -> Response {
    match found(&r, &h, &q, &agent).await {
        Ok(f) => answer(&r, &f, None).await,
        Err(refused) => refused,
    }
}

pub(super) async fn change(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Asked>,
    Json(body): Json<Value>,
) -> Response {
    let f = match found(&r, &h, &q, &agent).await {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    if let Some(why) = unasked(&body) {
        return refused(&why);
    }
    let (kept, _) = f.kept(&r);
    match updates::set(&f.bosses, &kept, f.c.as_ref(), &body, SetBy::Desk).await {
        Ok(cadence) => answer(&r, &f, Some(cadence)).await,
        Err(NotSet::Refused(why)) => refused(&why),
        Err(NotSet::Unavailable(why)) => {
            tracing::warn!(why, "the person's update settings couldn't be changed");
            refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
    }
}
