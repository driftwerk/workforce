//! `/api/desk/boss/{agent}/updates` (DW-871 §7.1): the person's update
//! settings for their conversation with a boss that runs as one, read and
//! changed by the one writer, [`crate::boss::updates::set`].
//!
//! The conversation is the one of `?scope=`: `main`, or a group's key; on
//! this hub's Desk, its boss's own when unsaid. A group's boss here keeps
//! the person's own settings over its owner's; with no conversation yet,
//! there is nothing to keep them for.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono_tz::Tz;
use serde_json::Value;
use workforce_common::oversight::{Cadence, Runtime};

use super::{boss_of, failed, person_asking, refusal, theirs, Asked, Boss, Routes, S};
use crate::boss::store::{Conversation, SetBy};
use crate::boss::updates::{self, Kept};
use crate::boss::{BossKey, Bosses};

/// The conversation asked of, with the boss that runs it.
struct Found {
    bosses: Bosses,
    boss: Boss,
    c: Option<Conversation>,
}

/// The person asking about the boss `agent`'s conversation with them, as
/// asked: refused unless it is a boss of theirs that runs as one
/// conversation, and, for a group's, they have one with it.
async fn found(r: &Routes, h: &HeaderMap, q: &Asked, agent: &str) -> Result<Found, Response> {
    let (person, bosses) = person_asking(r, h, q.token.as_deref()).await?;
    let boss = boss_of(r, &person, agent, q.scope.as_deref())
        .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "no_boss"))?;
    if boss.runtime(&r.state) != Runtime::Conversation {
        return Err(refusal(StatusCode::NOT_FOUND, "not_a_conversation"));
    }
    let scope = match (&boss, q.scope.as_deref()) {
        (_, Some(scope)) => scope.to_string(),
        (Boss::Desks(_, o), None) => BossKey::of(agent, person.as_str(), &o.scope).scope,
        (Boss::Groups(_), None) => return Err(refusal(StatusCode::NOT_FOUND, "no_boss")),
    };
    let c = theirs(&bosses, &person, agent, Some(&scope))
        .await
        .map_err(failed)?
        .into_iter()
        .next();
    match (&boss, c) {
        (Boss::Groups(_), None) => Err(refusal(StatusCode::NOT_FOUND, "no_conversations")),
        (_, c) => Ok(Found { bosses, boss, c }),
    }
}

impl Found {
    /// Where its settings are kept, and its person's timezone.
    fn kept<'a>(&'a self, r: &'a Routes) -> Option<(Kept<'a>, Tz)> {
        match &self.boss {
            Boss::Desks(service, oversight) => {
                let crew = r.crew.as_deref()?;
                Some((
                    Kept::Config {
                        crew,
                        service,
                        oversight,
                    },
                    crew.desk().timezone(),
                ))
            }
            Boss::Groups(service) => Some((
                Kept::Row {
                    base: r.state.uplinks.oversight.of(service).updates.cadence,
                },
                service.config.user_timezone(),
            )),
        }
    }

    /// Its person's settings now.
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
    let Some((kept, tz)) = f.kept(r) else {
        return refusal(StatusCode::NOT_FOUND, "no_boss");
    };
    let cadence = match cadence {
        Some(cadence) => cadence,
        None => f.cadence(&kept).await,
    };
    match updates::shown(f.bosses.store.as_ref(), &kept, cadence, tz, f.c.as_ref()).await {
        Ok(shown) => Json(shown).into_response(),
        Err(e) => failed(e),
    }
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
    let Some((kept, _)) = f.kept(&r) else {
        return refusal(StatusCode::NOT_FOUND, "no_boss");
    };
    match updates::set(&f.bosses, &kept, f.c.as_ref(), &body, SetBy::Desk).await {
        Ok(cadence) => answer(&r, &f, Some(cadence)).await,
        Err(why) => refusal(StatusCode::BAD_REQUEST, &why),
    }
}
