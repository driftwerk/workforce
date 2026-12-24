//! The notices a person's engine sends up its uplink for a boss here that
//! runs as one conversation (DW-868 §9.3, H12): each read as untrusted,
//! bound to the link its socket proved whatever the frame says, kept once in
//! its conversation's inbox, and acked only once kept.
//!
//! What an engine may send is its own business, decided there by its
//! grant's Sees; what it can't do here is name another link, another
//! person, or the person's own words: only the six kinds an engine reports
//! are taken, and every text is fenced again as the engine's. Besides
//! them, a card the engine made for the person on the boss's call is put
//! before them in the conversation ([`super::card`]), and never given to
//! the boss.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::desk::DeskCard;
use workforce_desk::boss_outbox::CARD;

use super::ensure;
use crate::boss::deliver::{Carded, Delivered};
use crate::boss::store::{Conversation, NewNotice, NoticeKind};
use crate::boss_links::auth::LiveLink;
use crate::gateway::GatewayState;

/// The most characters a notice's text may hold.
pub const TEXT_MAX: usize = 32_000;

/// The most ids one `notice_ack` lists of each kind.
pub const ACK_MOST: usize = 256;

/// The kinds of notice an engine reports.
const KINDS: [NoticeKind; 6] = [
    NoticeKind::TurnEnd,
    NoticeKind::Asked,
    NoticeKind::Failed,
    NoticeKind::Delivery,
    NoticeKind::PersonElsewhere,
    NoticeKind::Request,
];

/// A `notice` frame as this hub reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    Taken(Sent),
    /// One this hub will never take, and why: never sent again.
    Refused(Uuid, &'static str),
    /// One with no id to answer to.
    Unread,
}

/// A notice an engine sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub id: Uuid,
    pub brought: Brought,
    pub at: DateTime<Utc>,
    pub text: String,
}

/// What a `notice` frame brings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Brought {
    /// A notice for the boss, about the session of the engine's it names.
    Notice {
        kind: NoticeKind,
        session: Option<Uuid>,
    },
    /// A card for the person, by its id on the engine.
    Card(String),
}

/// The most characters a card's id on its engine may hold.
const CARD_ID_MAX: usize = 64;

/// `frame`, a `notice` frame, read at `now`: a time ahead of it is taken as
/// now.
pub fn read(frame: &Value, now: DateTime<Utc>) -> Read {
    let Some(id) = frame["id"].as_str().and_then(|i| i.parse::<Uuid>().ok()) else {
        return Read::Unread;
    };
    let brought = match brought(frame) {
        Ok(b) => b,
        Err(why) => return Read::Refused(id, why),
    };
    let Some(at) = frame["at"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
    else {
        return Read::Refused(id, "its time isn't one this hub can read");
    };
    let Some(text) = frame["text"].as_str().filter(|t| !t.trim().is_empty()) else {
        return Read::Refused(id, "it says nothing");
    };
    if text.chars().count() > TEXT_MAX {
        return Read::Refused(id, "it is longer than a notice may be");
    }
    Read::Taken(Sent {
        id,
        brought,
        at: at.with_timezone(&Utc).min(now),
        text: text
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect(),
    })
}

/// What `frame` brings, by its kind and what it is about, or why it is
/// none this hub takes.
fn brought(frame: &Value) -> Result<Brought, &'static str> {
    let about = &frame["about"];
    if frame["kind"] == CARD {
        return about
            .as_str()
            .and_then(|a| a.strip_prefix("card:"))
            .filter(|c| {
                (1..=CARD_ID_MAX).contains(&c.len())
                    && c.chars().all(|ch| ch.is_ascii_alphanumeric())
            })
            .map(|c| Brought::Card(c.to_string()))
            .ok_or("what it is about isn't one of the engine's cards");
    }
    let kind = frame["kind"]
        .as_str()
        .and_then(|k| NoticeKind::parse(k).ok())
        .filter(|k| KINDS.contains(k))
        .ok_or("not a kind of notice this hub takes from an engine")?;
    let session = match about {
        Value::Null => None,
        about => Some(
            about
                .as_str()
                .and_then(|a| a.strip_prefix("session:"))
                .and_then(|s| s.parse::<Uuid>().ok())
                .ok_or("what it is about isn't one of the engine's sessions")?,
        ),
    };
    Ok(Brought::Notice { kind, session })
}

/// The notice of `kind` about `session` that `sent` brings, from the link
/// `live`, as its conversation `conversation` keeps it: about the session
/// as the boss names it (`<engine>/<id>`), its text fenced as the
/// engine's, every secret in it hidden.
pub fn notice(
    conversation: Uuid,
    live: &LiveLink,
    sent: &Sent,
    kind: NoticeKind,
    session: Option<Uuid>,
) -> NewNotice {
    let engine = &live.link.engine_name;
    NewNotice {
        conversation,
        kind,
        source: format!("link:{}", live.link.link_id),
        about: session.map(|s| format!("session:{engine}/{s}")),
        dedupe: format!("link:{}:{}", live.link.link_id, sent.id),
        text: crate::desk_crew::reported(
            &crate::redact::hide_secrets(&sent.text),
            &format!("{engine}, an engine of {}", live.link.group_name),
        ),
        at: sent.at,
        digest: None,
    }
}

/// One `notice` frame waiting to be kept, on the link it came on.
pub struct Arrived {
    pub live: LiveLink,
    pub read: Read,
}

/// Keeps what arrives on one socket in the order it came, and answers each
/// link with what it kept and what it refused through `ack`, until the
/// socket ends or an ack can't be sent. What can't be kept now goes unacked,
/// for its engine to send again.
pub async fn take(
    state: Arc<GatewayState>,
    mut arrived: tokio::sync::mpsc::Receiver<Arrived>,
    ack: impl Fn(Value) -> bool,
) {
    while let Some(first) = arrived.recv().await {
        let mut batch = vec![first];
        while batch.len() < ACK_MOST {
            match arrived.try_recv() {
                Ok(next) => batch.push(next),
                Err(_) => break,
            }
        }
        let mut acks: BTreeMap<Uuid, (Vec<Uuid>, Vec<Value>)> = BTreeMap::new();
        for a in batch {
            let link = a.live.link.link_id;
            match a.read {
                Read::Taken(sent) => {
                    if kept(&state, &a.live, &sent).await {
                        acks.entry(link).or_default().0.push(sent.id);
                    }
                }
                Read::Refused(id, why) => {
                    tracing::info!(%link, notice = %id, why, "a notice from an engine was refused");
                    acks.entry(link)
                        .or_default()
                        .1
                        .push(json!({ "id": id, "why": why }));
                }
                Read::Unread => {}
            }
        }
        for (link, (ids, refused)) in acks {
            if !ack(json!({"type": "notice_ack", "linkId": link, "ids": ids, "refused": refused})) {
                return;
            }
        }
    }
}

/// Keeps `sent` from the link `live` in its boss's conversation, waking it
/// when it is new, or puts the card it brings before the person there:
/// whether it is kept now, new or already.
async fn kept(state: &GatewayState, live: &LiveLink, sent: &Sent) -> bool {
    let link = live.link.link_id;
    let Some(bosses) = state.boss.as_ref() else {
        return false;
    };
    if !super::takes_notices(state, &live.link.agent_id) {
        return false;
    }
    let c = match ensure(state, bosses, live.person.id, &live.link).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(%link, error = %format!("{e:#}"), "a boss's conversation couldn't be opened for an engine's notice: it is sent again");
            return false;
        }
    };
    let (kind, session) = match &sent.brought {
        Brought::Notice { kind, session } => (*kind, *session),
        Brought::Card(id) => return shown(state, bosses, live, &c, id, sent).await,
    };
    let notice = crate::boss::channels::routed(
        bosses.store.as_ref(),
        notice(c.id, live, sent, kind, session),
    )
    .await;
    match bosses.store.record(&notice).await {
        Ok(new) => {
            if new.is_some() {
                bosses.bus.kick(notice.conversation).await;
            }
            true
        }
        Err(e) => {
            tracing::warn!(%link, error = %format!("{e:#}"), "an engine's notice wasn't kept: it is sent again");
            false
        }
    }
}

/// Puts the card `id` that `sent` brings, which the engine of `live` made
/// for the person of `c`, before them as the update settings they gave its
/// boss let it, or keeps it for their roundup: whether it is in hand, so
/// its engine needn't send it again.
async fn shown(
    state: &GatewayState,
    bosses: &crate::boss::Bosses,
    live: &LiveLink,
    c: &Conversation,
    id: &str,
    sent: &Sent,
) -> bool {
    let link = live.link.link_id;
    let Some(service) = state.registry.get(&live.link.agent_id) else {
        return false;
    };
    let card = DeskCard {
        id: id.to_string(),
        text: crate::redact::hide_secrets(&sent.text),
    };
    let carded = Carded::Card { card: card.clone() };
    let cadence = crate::boss::updates::of(
        bosses.store.as_ref(),
        c,
        state.uplinks.oversight.of(&service).updates.cadence,
    )
    .await;
    let delivered = crate::boss::deliver::deliver_card(
        bosses.store.as_ref(),
        c,
        &cadence,
        service.config.user_timezone(),
        &carded,
        || super::card(&service, c, card),
    )
    .await;
    match delivered {
        Ok(d) => {
            if d != Delivered::Now {
                tracing::info!(%link, card = id, "the person's settings hold an engine's card for their roundup");
            }
            true
        }
        Err(e) => {
            tracing::warn!(%link, card = id, error = %format!("{e:#}"), "an engine's card wasn't put before the person: it is sent again");
            false
        }
    }
}
