//! A session's turns as Desk kept them (DW-1180): one turn's whole reply,
//! read a page at a time beside its card, or a session's last cards.

use serde_json::{json, Value};
use uuid::Uuid;

use super::tools::Bound;
use super::watcher::reported;
use super::CrewHub;
use crate::boss::store::TurnDigest;

pub(crate) const NAME: &str = "crew.digest";

pub(super) const DESCRIPTION: &str =
    "A session's turn as Desk kept it: its whole reply, a page at \
a time, with its card (digest_id, as its notice gives it; read on from next_offset with offset), \
or one session's last cards, newest first (session_id, with turns).";

/// The most characters of a reply one read gives.
const PAGE: usize = 24_000;
/// The most of a session's cards one read gives.
const TURNS_MAX: u64 = 20;

pub(super) fn schema() -> Value {
    json!({ "type": "object", "properties": {
        "digest_id": { "type": "string", "description": "A turn's digest_id, as its notice gives it" },
        "offset": { "type": "integer", "minimum": 0, "description": "With digest_id: read its reply on from this character, the next_offset a read gave" },
        "session_id": { "type": "string", "description": "A session id from crew.overview" },
        "turns": { "type": "integer", "minimum": 1, "maximum": TURNS_MAX, "description": "With session_id: how many of its last cards, newest first" }
    }})
}

impl CrewHub {
    pub(super) async fn digest_tool(&self, b: &Bound, input: &Value) -> Result<Value, String> {
        let store = || {
            self.bosses()
                .map(|bosses| &bosses.store)
                .ok_or("Desk keeps no turns here.".to_string())
        };
        let unread = |e: eyre::Report| {
            tracing::warn!(error = %format!("{e:#}"), "a session's kept turns couldn't be read");
            "The turn couldn't be read just now.".to_string()
        };
        if let Some(id) = input["digest_id"].as_str() {
            let id: Uuid = id
                .parse()
                .map_err(|_| "That isn't a digest_id from a turn's notice.".to_string())?;
            let kept = store()?
                .digests(&[id])
                .await
                .map_err(unread)?
                .into_iter()
                .next()
                .ok_or("No turn is kept by that digest_id: it may be past the month Desk keeps.")?;
            self.session_seen(kept.turn.session, &b.seen)?;
            let offset = input["offset"]
                .as_u64()
                .map_or(0, |o| usize::try_from(o).unwrap_or(usize::MAX));
            return Ok(page(&kept, offset));
        }
        let session: Uuid = input["session_id"]
            .as_str()
            .ok_or("Say digest_id, or session_id with turns.")?
            .parse()
            .map_err(|_| "That isn't a session id from crew.overview.".to_string())?;
        self.session_seen(session, &b.seen)?;
        let turns = input["turns"].as_u64().map_or(1, |t| t.clamp(1, TURNS_MAX));
        let kept = store()?
            .digests_of(session, usize::try_from(turns).unwrap_or(1))
            .await
            .map_err(unread)?;
        Ok(json!({ "turns": kept.iter().map(card_of).collect::<Vec<_>>() }))
    }
}

/// The page of `d`'s reply from character `offset`, with its card.
fn page(d: &TurnDigest, offset: usize) -> Value {
    let total = d.turn.reply.chars().count();
    let text: String = d.turn.reply.chars().skip(offset).take(PAGE).collect();
    let end = offset.saturating_add(text.chars().count()).min(total);
    json!({
        "turn": card_of(d),
        "reply": reported(&text, &from(d)),
        "offset": offset,
        "next_offset": (end < total).then_some(end),
    })
}

/// `d` as a read lists it: when it ended and how, and its card, fenced as
/// the session's.
fn card_of(d: &TurnDigest) -> Value {
    let card = json!({ "facts": d.turn.facts, "card": d.digest });
    json!({
        "digest_id": d.turn.id,
        "session_id": d.turn.session,
        "ended_at": d.turn.ended_at,
        "outcome": d.turn.outcome.as_str(),
        "card_state": d.state.as_str(),
        "reply_characters": d.reply_chars,
        "card": reported(&card.to_string(), &from(d)),
    })
}

fn from(d: &TurnDigest) -> String {
    format!("session {}", d.turn.facts.label)
}
