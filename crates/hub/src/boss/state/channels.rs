//! `/api/desk/conversations/{agent}/channels` (DW-927 §8): the children of
//! the person's conversation with a boss that runs as one, its helpers and
//! Watch, listed, and stopped or resumed one at a time. Work channels are
//! retired (DW-1231 §3.5): none is listed, and opening, moving words to,
//! marking, stopping or resuming one is answered 410 Gone, so an older Desk
//! shows none and says why. Asked with `retired=1`, which only a Desk
//! knowing the retire sends, the listing is instead the retired channels,
//! read-only, each by its work's title and with its unread, so their
//! threads stay named and counted. Each is the asker's own: a child of
//! another's family is none of theirs. How far the person has read one is its
//! thread's read point, moved as any Desk conversation's is.

use std::collections::HashSet;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;
use workforce_common::channels::desk::dm_thread_channel;
use workforce_common::session::{MessageRole, SessionStore};
use workforce_desk::{ConversationRead, ConversationUnread};
use workforce_nats::chat::TurnControl;

use super::{asker, boss_of, failed, refusal, theirs, Asked, Routes, S};
use crate::boss::channels::{self, ARCHIVE_AFTER};
use crate::boss::resume::Resumed;
use crate::boss::store::{Charge, Child, Conversation, Holder, PauseWhy, WorkItem};
use crate::boss::{board, slack, work, Bosses};
use crate::serve::AgentService;

/// A session at work on a channel's work, as its list shows it.
#[derive(Debug, Serialize)]
struct ShownSession {
    id: Uuid,
    name: String,
    state: String,
}

/// A channel, or a thread of the DM, as Desk lists it.
#[derive(Debug, Serialize)]
struct ShownChannel {
    conversation: Uuid,
    item: Option<Uuid>,
    /// The person's message a helper answers, by its ask: a helper is a
    /// thread under it, never a piece of work, so its `item` is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    helps: Option<Uuid>,
    handle: Option<String>,
    anchor: String,
    title: String,
    /// The short name a helper's thread is shown by: its ask's, else the
    /// start of the ask's title (DW-1231 §2.2).
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    ticket: Option<String>,
    /// Its ticket's title, where this hub's Desk has the ticket.
    ticket_title: Option<String>,
    /// The pull request of its work: a helper's ask's, else the first under
    /// the ask, else the first of the open work it holds.
    pr: Option<String>,
    opened_at: DateTime<Utc>,
    /// When a done one is archived.
    archives_at: Option<DateTime<Utc>>,
    /// When a work channel was retired: one listed only when asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    retired_at: Option<DateTime<Utc>>,
    /// Its Slack thread, when it has one.
    slack: Option<String>,
    channel_state: &'static str,
    paused: Option<&'static str>,
    /// Why it is paused and what ends it, in words.
    paused_said: Option<String>,
    /// Whether the person's Resume lifts its pause, or reads it again now.
    resumable: bool,
    running: bool,
    /// Its notices wait for one of its family's slots.
    queued: bool,
    /// The sessions at its work, each once: a helper's are those it started
    /// and those holding the open work of its ask or that it holds.
    sessions: Vec<ShownSession>,
    replies: usize,
    last_at: Option<DateTime<Utc>>,
    /// The questions its sessions asked that wait on the person.
    needs: usize,
    done_evidence: Option<String>,
    /// How far the person has read it, and what is unread after that, on a
    /// hub that keeps read points.
    read: Option<ConversationRead>,
    unread: Option<ConversationUnread>,
}

/// A main conversation's channels.
#[derive(Debug, Serialize)]
struct OfMain {
    scope: String,
    conversation: Uuid,
    channels: Vec<ShownChannel>,
}

#[derive(Deserialize)]
pub(super) struct Listing {
    #[serde(flatten)]
    asked: Asked,
    /// `1` lists the archived ones too.
    archived: Option<String>,
    /// `1` lists the retired work channels instead.
    retired: Option<String>,
}

/// Whether a listing's flag `asked` is on.
fn on(asked: Option<&str>) -> bool {
    asked.is_some_and(|a| a == "1" || a == "true")
}

impl Listing {
    /// Whether `child` is listed: the retired work channels when they are
    /// asked for, else the helpers and the Watch.
    fn lists(&self, child: &Child) -> bool {
        match on(self.retired.as_deref()) {
            true => child.is_retired() && child.retired_item.is_some(),
            false => child.hears_the_person(),
        }
    }

    /// Whether the archived children are read: retiring archives a channel.
    fn archived(&self) -> bool {
        on(self.archived.as_deref()) || on(self.retired.as_deref())
    }
}

/// What a change to a work channel is answered with in words.
const RETIRED: &str = "work channels are retired";

/// What a change to a work channel is answered with, now they are retired.
fn gone() -> Response {
    (
        StatusCode::GONE,
        Json(json!({ "error": "channels_retired", "said": RETIRED })),
    )
        .into_response()
}

/// The person asking, their store, the boss, and their main conversations
/// with it as asked.
struct Reached {
    person: String,
    bosses: Bosses,
    service: std::sync::Arc<AgentService>,
    mains: Vec<Conversation>,
}

async fn reached(r: &Routes, h: &HeaderMap, q: &Asked, agent: &str) -> Result<Reached, Response> {
    let (person, bosses, _) = asker(r, h, q, agent).await?;
    let boss = boss_of(r, &person, agent, q.scope.as_deref())
        .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "no_boss"))?;
    let mains = theirs(&bosses, &person, agent, q.scope.as_deref())
        .await
        .map_err(failed)?;
    Ok(Reached {
        person,
        bosses,
        service: std::sync::Arc::clone(boss.service()),
        mains,
    })
}

impl Reached {
    fn sessions(&self) -> &dyn SessionStore {
        self.service.sessions.as_ref()
    }

    /// The asker's channel `id`, of one of their main conversations asked
    /// of.
    async fn channel(&self, id: Uuid) -> Result<Conversation, Response> {
        let gone = || refusal(StatusCode::NOT_FOUND, "no_channel");
        let c = self
            .bosses
            .store
            .conversation(id)
            .await
            .map_err(failed)?
            .ok_or_else(gone)?;
        match c.child.is_some()
            && c.key.person == self.person
            && self.mains.iter().any(|m| m.id == c.root())
        {
            true => Ok(c),
            false => Err(gone()),
        }
    }
}

pub(super) async fn list(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Listing>,
) -> Response {
    let found = match reached(&r, &h, &q.asked, &agent).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let archived = q.archived();
    let floor = found
        .sessions()
        .desk_read_floor(&found.person)
        .unwrap_or_else(|e| {
            tracing::warn!(agent, error = %e, "reading where a person's reads begin failed");
            None
        });
    let read = async {
        let mut mains = Vec::with_capacity(found.mains.len());
        for main in &found.mains {
            let items = found.bosses.store.items(main.id, false).await?;
            let mut shown = Vec::new();
            for c in found
                .bosses
                .store
                .children(main.id, archived)
                .await?
                .iter()
                .filter(|c| c.child.as_ref().is_some_and(|child| q.lists(child)))
            {
                shown.push(shown_channel(&r, &found, &items, c, floor).await?);
            }
            mains.push(OfMain {
                scope: main.key.scope.clone(),
                conversation: main.id,
                channels: shown,
            });
        }
        eyre::Ok(mains)
    };
    match read.await {
        Ok(mains) => Json(json!({ "agent": agent, "conversations": mains })).into_response(),
        Err(e) => failed(e),
    }
}

/// `c`, a child of a main whose work, open and closed, is `items`, as Desk
/// lists it, read from `floor` on, when the person's reads are kept.
async fn shown_channel(
    r: &Routes,
    found: &Reached,
    items: &[WorkItem],
    c: &Conversation,
    floor: Option<DateTime<Utc>>,
) -> eyre::Result<ShownChannel> {
    let store = found.bosses.store.as_ref();
    let child = c.child.as_ref().ok_or_else(|| eyre::eyre!("not a child"))?;
    let item = child
        .item
        .filter(|_| !child.helper)
        .and_then(|id| items.iter().find(|i| i.id == id && i.state.is_open()));
    let ask = child
        .helps()
        .and_then(|id| items.iter().find(|i| i.id == id));
    let doing: Vec<&WorkItem> = match (item, ask) {
        (Some(top), _) => std::iter::once(top)
            .chain(work::under(items, top.id))
            .collect(),
        (None, Some(ask)) => helper_work(items, c.id, ask),
        (None, None) => Vec::new(),
    };
    let charged = match ask {
        Some(_) => store.charges_of(c.id).await?,
        None => Vec::new(),
    };
    let tally = store.tally(c.id).await?;
    let (read, unread) = floor.map_or((None, None), |floor| {
        crate::desk_reads::unread_on(
            found.sessions(),
            &c.key.agent,
            &c.key.person,
            &dm_thread_channel(&child.anchor),
            floor,
        )
        .map_or_else(
            |e| {
                tracing::warn!(conversation = %c.id, error = %e, "counting a channel's unread failed");
                (None, None)
            },
            |(read, unread)| (read, Some(unread)),
        )
    });
    let said: Vec<_> = found
        .sessions()
        .get(&c.id.to_string())?
        .map(|s| s.messages)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| matches!(m.role, MessageRole::User | MessageRole::Assistant))
        .filter(|m| m.desk.as_ref().is_none_or(|d| !d.is_aside()))
        .collect();
    Ok(ShownChannel {
        conversation: c.id,
        item: item.map(|i| i.id),
        helps: child.helps(),
        handle: item.map(|i| work::handle(i.id)),
        anchor: child.anchor.clone(),
        title: match (item, child.watch) {
            (Some(i), _) => i.title.clone(),
            (None, true) => channels::WATCH_TITLE.into(),
            (None, false) => child
                .retired_item
                .and_then(|id| items.iter().find(|i| i.id == id))
                .map(|i| i.title.clone())
                .unwrap_or_default(),
        },
        name: ask.map(work::name_of),
        ticket: item.and_then(|i| i.ticket.clone()),
        ticket_title: ticket_title(r, item.and_then(|i| i.ticket.as_deref())).await,
        pr: doing.iter().find_map(|i| i.pr.clone()),
        opened_at: c.created_at,
        archives_at: c.archives_at(item, ARCHIVE_AFTER),
        retired_at: child.retired_at,
        slack: slack::permalink(&found.service, store, c)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "reading a channel's Slack thread failed");
                None
            }),
        channel_state: child.state.as_str(),
        paused: c.pause.as_ref().map(|p| p.why.as_str()),
        paused_said: c.pause.as_ref().map(|p| {
            super::pause_words(p, c.failures, |at| {
                crate::desk_crew::at_time(at, Utc::now(), timezone(r))
            })
        }),
        resumable: c.pause.as_ref().is_some_and(|p| p.why.resumable()),
        running: tally.given > 0,
        queued: tally.given == 0 && tally.pending > 0 && c.pause.is_none(),
        sessions: sessions_at(r, &doing, &charged),
        replies: said.len(),
        last_at: said.last().map(|m| m.timestamp),
        needs: store.open_asks(c.id, NEEDS_COUNTED).await?.len(),
        done_evidence: item
            .filter(|i| !i.state.is_open())
            .and_then(|i| i.evidence.clone()),
        read,
        unread,
    })
}

/// The work of `items` helper `helper` is at for its ask `ask`, each once:
/// the ask, everything under it, then the open work the helper holds, so
/// what it closed for an earlier ask is left out.
fn helper_work<'a>(items: &'a [WorkItem], helper: Uuid, ask: &'a WorkItem) -> Vec<&'a WorkItem> {
    let mut seen = HashSet::new();
    std::iter::once(ask)
        .chain(work::under(items, ask.id))
        .chain(
            items
                .iter()
                .filter(|i| i.held_by == Some(helper) && i.state.is_open()),
        )
        .filter(|i| seen.insert(i.id))
        .collect()
}

/// The sessions holding the open work of `doing`, then those `charged`,
/// each once.
fn sessions_at(r: &Routes, doing: &[&WorkItem], charged: &[Charge]) -> Vec<ShownSession> {
    let mut seen = HashSet::new();
    doing
        .iter()
        .filter(|i| i.state.is_open())
        .filter_map(|i| match i.holder {
            Holder::Session(id) => Some(id),
            _ => None,
        })
        .chain(charged.iter().filter_map(|c| board::session_of(&c.session)))
        .filter(|id| seen.insert(*id))
        .map(|id| shown_session(r, id))
        .collect()
}

/// The person's timezone, as this hub's Desk keeps it.
fn timezone(r: &Routes) -> chrono_tz::Tz {
    r.crew
        .as_ref()
        .map_or(chrono_tz::UTC, |crew| crew.desk().timezone())
}

/// The title of the ticket `ticket` names, where this hub's Desk has it.
async fn ticket_title(r: &Routes, ticket: Option<&str>) -> Option<String> {
    let (crew, key) = r.crew.as_ref().zip(ticket)?;
    crew.desk().ticket_title(key).await.ok()
}

/// The most of a channel's questions waiting on the person its list counts.
const NEEDS_COUNTED: usize = 99;

/// The session `id` as a channel's list names it: by its label and state on
/// this hub's Desk, else by its id alone.
fn shown_session(r: &Routes, id: Uuid) -> ShownSession {
    let view = r.crew.as_ref().and_then(|crew| crew.desk().view(id).ok());
    ShownSession {
        id,
        name: view
            .as_ref()
            .map_or_else(|| id.to_string(), |v| v.label().to_string()),
        state: view.map_or_else(|| "unknown".into(), |v| v.state.as_str().to_string()),
    }
}

/// Opening a work channel, refused once the asker is known.
pub(super) async fn open(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Asked>,
) -> Response {
    match reached(&r, &h, &q, &agent).await {
        Ok(_) => gone(),
        Err(refused) => refused,
    }
}

/// Moving words to, or marking, the asker's work channel `id`, refused
/// once it is known to be theirs.
pub(super) async fn changed(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
) -> Response {
    match mine(&r, &h, &q, &agent, id).await {
        Ok(_) => gone(),
        Err(refused) => refused,
    }
}

/// Stops the asker's helper or Watch `id`.
pub(super) async fn stop(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
) -> Response {
    match heard(&r, &h, &q, &agent, id).await {
        Ok(found) => stopped(&r, &q, &agent, found).await,
        Err(refused) => refused,
    }
}

/// Stops the asker's helper `id` (DW-1231 §2.3): the thread's Stop.
pub(super) async fn stop_helper(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
) -> Response {
    match helper(&r, &h, &q, &agent, id).await {
        Ok(found) => stopped(&r, &q, &agent, found).await,
        Err(refused) => refused,
    }
}

/// Pauses `child`, found for the asker, with their Stop, and cancels its
/// turn wherever it runs.
async fn stopped(
    r: &Routes,
    q: &Asked,
    agent: &str,
    (found, child): (Reached, Conversation),
) -> Response {
    if let Err(e) = found
        .bosses
        .store
        .pause(child.id, PauseWhy::Stop, None)
        .await
    {
        return failed(e);
    }
    if let Some(boss) = boss_of(r, &found.person, agent, q.scope.as_deref()) {
        let nats = r.state.nats.as_ref();
        crate::gateway::steer(
            nats,
            boss.service(),
            &child.id.to_string(),
            TurnControl::Cancel,
        )
        .await;
    }
    Json(json!({ "conversation": child.id, "stopped": true })).into_response()
}

/// Resumes the asker's helper or Watch `id` ([`resumed`]).
pub(super) async fn resume(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
) -> Response {
    match heard(&r, &h, &q, &agent, id).await {
        Ok(found) => resumed(&r, found).await,
        Err(refused) => refused,
    }
}

/// Resumes the asker's helper `id` ([`resumed`]): the thread's Resume.
pub(super) async fn resume_helper(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
) -> Response {
    match helper(&r, &h, &q, &agent, id).await {
        Ok(found) => resumed(&r, found).await,
        Err(refused) => refused,
    }
}

/// Lifts `channel`'s Stop, or its pause for failing turns, found for the
/// asker, and wakes it: what was lifted, if anything. A pause the person's
/// stop of everything or their plan holds it in stays.
async fn resumed(r: &Routes, (found, channel): (Reached, Conversation)) -> Response {
    let limits = super::limits_of(r);
    match crate::boss::resume::resume(&found.bosses, limits.as_deref(), &channel).await {
        Ok(resumed) => {
            let (lifted, said) = match resumed {
                Resumed::Lifted(why) => (Some(why.as_str()), None),
                Resumed::Stays(said) => (None, Some(said)),
                Resumed::Running => (None, None),
            };
            Json(json!({
                "conversation": channel.id,
                "resumed": lifted,
                "said": said,
            }))
            .into_response()
        }
        Err(e) => failed(e),
    }
}

/// The asker's main conversations as asked, and their channel `id`.
async fn mine(
    r: &Routes,
    h: &HeaderMap,
    q: &Asked,
    agent: &str,
    id: Uuid,
) -> Result<(Reached, Conversation), Response> {
    let found = reached(r, h, q, agent).await?;
    let channel = found.channel(id).await?;
    Ok((found, channel))
}

/// The asker's main conversations as asked, and their helper or Watch
/// `id`: a work channel is answered 410 Gone.
async fn heard(
    r: &Routes,
    h: &HeaderMap,
    q: &Asked,
    agent: &str,
    id: Uuid,
) -> Result<(Reached, Conversation), Response> {
    let (found, child) = mine(r, h, q, agent, id).await?;
    match child.child.as_ref().is_some_and(Child::hears_the_person) {
        true => Ok((found, child)),
        false => Err(gone()),
    }
}

/// The asker's main conversations as asked, and their helper `id`.
async fn helper(
    r: &Routes,
    h: &HeaderMap,
    q: &Asked,
    agent: &str,
    id: Uuid,
) -> Result<(Reached, Conversation), Response> {
    let (found, child) = mine(r, h, q, agent, id).await?;
    match crate::boss::helpers::is_helper(&child) {
        true => Ok((found, child)),
        false => Err(refusal(StatusCode::NOT_FOUND, "no_helper")),
    }
}
