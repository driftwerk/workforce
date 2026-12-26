//! `/api/desk/conversations/{agent}/channels` (DW-927 §8): the person's
//! channels with a boss that runs as one conversation, listed, opened,
//! given their words in main, marked done, archived or open again, and
//! stopped or resumed one at a time. Each is the asker's own: a channel of
//! another's family is no channel of theirs. How far the person has read
//! one is its thread's read point, moved as any Desk conversation's is.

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

use super::{asker, boss_of, failed, refusal, refused, theirs, Asked, Routes, S};
use crate::boss::channels::{self, Event, ARCHIVE_AFTER, FULL, OFF};
use crate::boss::resume::Resumed;
use crate::boss::store::{BossStore, ChannelState, Conversation, Holder, PauseWhy, WorkItem};
use crate::boss::{notices, slack, updates, work, Bosses};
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
    handle: Option<String>,
    anchor: String,
    title: String,
    ticket: Option<String>,
    /// Its ticket's title, where this hub's Desk has the ticket.
    ticket_title: Option<String>,
    pr: Option<String>,
    opened_at: DateTime<Utc>,
    /// When a done one is archived.
    archives_at: Option<DateTime<Utc>>,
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
}

/// What the person asks a channel to be opened for: a piece of work at the
/// top of main's list, or new work by its title.
#[derive(Deserialize)]
pub(super) struct Opening {
    item: Option<Uuid>,
    title: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Moving {
    message: String,
}

#[derive(Deserialize)]
pub(super) struct Stating {
    state: String,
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

    /// The one main conversation asked of: refused when there is none, or
    /// more than one and no scope said which.
    fn main(&self) -> Result<&Conversation, (StatusCode, &'static str)> {
        match self.mains.as_slice() {
            [main] => Ok(main),
            [] => Err((StatusCode::NOT_FOUND, "no_conversations")),
            _ => Err((StatusCode::BAD_REQUEST, "say_scope")),
        }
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
    let archived = q
        .archived
        .as_deref()
        .is_some_and(|a| a == "1" || a == "true");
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
            let items = found.bosses.store.items(main.id, true).await?;
            let mut shown = Vec::new();
            for c in found.bosses.store.children(main.id, archived).await? {
                shown.push(shown_channel(&r, &found, &items, &c, floor).await?);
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

/// Whether something keeps `c`, a done child of a main whose work is
/// `items`, from being archived: open work, or what waits on somebody.
async fn kept(
    r: &Routes,
    store: &dyn BossStore,
    items: &[WorkItem],
    c: &Conversation,
) -> eyre::Result<bool> {
    let works = |i: &WorkItem| i.held_by == Some(c.id) && i.state.is_open();
    if items.iter().any(works) || channels::words_wait(store, c).await? {
        return Ok(true);
    }
    let Some(crew) = r.crew.as_ref() else {
        return Ok(!store.open_asks(c.id, 1).await?.is_empty());
    };
    Ok(channels::asks_wait(crew, store, &c.key.agent, c).await?
        || channels::requests_wait(crew, store, c).await?)
}

/// `c`, a child of a main whose work is `items`, as Desk lists it, read
/// from `floor` on, when the person's reads are kept.
async fn shown_channel(
    r: &Routes,
    found: &Reached,
    items: &[WorkItem],
    c: &Conversation,
    floor: Option<DateTime<Utc>>,
) -> eyre::Result<ShownChannel> {
    let store = found.bosses.store.as_ref();
    let child = c.child.as_ref().ok_or_else(|| eyre::eyre!("not a child"))?;
    let item = child.item.and_then(|id| items.iter().find(|i| i.id == id));
    let tally = store.tally(c.id).await?;
    let kept = child.state == ChannelState::Done && kept(r, store, items, c).await?;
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
    let sessions = item
        .map(|top| {
            std::iter::once(top)
                .chain(work::under(items, top.id))
                .filter_map(|i| match i.holder {
                    Holder::Session(id) => Some(shown_session(r, id)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(ShownChannel {
        conversation: c.id,
        item: item.map(|i| i.id),
        handle: item.map(|i| work::handle(i.id)),
        anchor: child.anchor.clone(),
        title: match (item, child.watch) {
            (Some(i), _) => i.title.clone(),
            (None, true) => channels::WATCH_TITLE.into(),
            (None, false) => String::new(),
        },
        ticket: item.and_then(|i| i.ticket.clone()),
        ticket_title: ticket_title(r, item.and_then(|i| i.ticket.as_deref())).await,
        pr: item.and_then(|i| i.pr.clone()),
        opened_at: c.created_at,
        archives_at: c.archives_at(item, ARCHIVE_AFTER, kept),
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
        sessions,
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

pub(super) async fn open(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<Asked>,
    Json(body): Json<Opening>,
) -> Response {
    let found = match reached(&r, &h, &q, &agent).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let main = match found.main() {
        Ok(main) => main.clone(),
        Err((status, error)) => return refusal(status, error),
    };
    let Some(base) =
        boss_of(&r, &found.person, &agent, q.scope.as_deref()).map(|b| b.cadence(&r.state))
    else {
        return refusal(StatusCode::NOT_FOUND, "no_boss");
    };
    let store = found.bosses.store.as_ref();
    let on = updates::of(store, &main, base).await.channels;
    match channels::kept(found.sessions(), &main, on) {
        Ok(true) => {}
        Ok(false) if on => return refused(channels::UNSHOWN),
        Ok(false) => return refused(OFF),
        Err(e) => return failed(e),
    }
    let item = match (body.item, body.title.as_deref().map(str::trim)) {
        (Some(id), _) => match store.item(id).await {
            Ok(Some(item)) if item.conversation == main.id => item,
            Ok(_) => return refusal(StatusCode::NOT_FOUND, "no_item"),
            Err(e) => return failed(e),
        },
        (None, Some(title)) if !title.is_empty() => {
            let now = Utc::now();
            let new = WorkItem {
                title: work::clip(title, work::TITLE_MAX),
                ..work::blank(Uuid::new_v4(), main.id, now, now)
            };
            match store.add_item(&new).await {
                Ok(item) => item,
                Err(e) => return failed(e),
            }
        }
        _ => return refused("Say the work to open a channel for: its item, or a title."),
    };
    if !item.state.is_open() || item.parent.is_some() {
        return refused("A channel is for open work at the top of the list.");
    }
    match channels::room(store, &main).await {
        Ok(true) => {}
        Ok(false) if item.held_by.is_some() => {}
        Ok(false) => return refused(FULL),
        Err(e) => return failed(e),
    }
    match channels::open(&found.bosses, found.sessions(), &main, &item).await {
        Ok(c) => Json(json!({ "conversation": c.id, "item": item.id })).into_response(),
        Err(e) => failed(e),
    }
}

pub(super) async fn moved(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
    Json(body): Json<Moving>,
) -> Response {
    let (found, channel) = match mine(&r, &h, &q, &agent, id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    match channels::moved(&found.bosses, found.sessions(), &channel, &body.message).await {
        Ok(name) => Json(json!({ "moved": name })).into_response(),
        Err(e) => {
            tracing::info!(conversation = %id, error = %format!("{e:#}"), "the person's words weren't moved to their channel");
            refusal(StatusCode::NOT_FOUND, "no_message")
        }
    }
}

/// Has main asked what is unanswered in `channel`, one of the boss
/// `agent`'s the person closed.
async fn asked_of_main(
    r: &Routes,
    bosses: &Bosses,
    agent: &str,
    channel: &Conversation,
) -> eyre::Result<()> {
    match r.crew.as_ref() {
        Some(crew) => notices::hand_over(crew, bosses, agent, channel).await,
        None => Ok(()),
    }
}

pub(super) async fn stated(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
    Json(body): Json<Stating>,
) -> Response {
    let Ok(state) = ChannelState::parse(body.state.trim()) else {
        return refused("A channel is open, done or archived.");
    };
    let (found, channel) = match mine(&r, &h, &q, &agent, id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let changed = async {
        let was = channel.child.as_ref().map(|c| c.state);
        let store = found.bosses.store.as_ref();
        let now = match state {
            ChannelState::Open => store.set_channel_state(id, state).await?,
            // Never refused, and nothing left behind: its work, its own open
            // work too, and what waits on an answer there go to main.
            ChannelState::Done | ChannelState::Archived => {
                store.close(id, true).await?;
                asked_of_main(&r, &found.bosses, &agent, &channel).await?;
                if state == ChannelState::Archived {
                    store.set_channel_state(id, state).await?;
                    // What came as it was archived.
                    asked_of_main(&r, &found.bosses, &agent, &channel).await?;
                }
                store.conversation(id).await?
            }
        };
        if state != ChannelState::Open && was == Some(ChannelState::Open) {
            let said = format!("The person marked it {}.", state.as_str());
            let key = store.now().await?.timestamp_millis().to_string();
            channels::tell_main(&found.bosses, &channel, Event::Closed, &key, &said).await?;
        }
        eyre::Ok(now)
    };
    match changed.await {
        Ok(Some(c)) => Json(json!({
            "conversation": c.id,
            "channel_state": c.child.map(|c| c.state.as_str()),
        }))
        .into_response(),
        Ok(None) => refusal(StatusCode::NOT_FOUND, "no_channel"),
        Err(e) => failed(e),
    }
}

pub(super) async fn stop(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
) -> Response {
    let (found, channel) = match mine(&r, &h, &q, &agent, id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    if let Err(e) = found.bosses.store.pause(id, PauseWhy::Stop, None).await {
        return failed(e);
    }
    if let Some(boss) = boss_of(&r, &found.person, &agent, q.scope.as_deref()) {
        let nats = r.state.nats.as_ref();
        crate::gateway::steer(nats, boss.service(), &id.to_string(), TurnControl::Cancel).await;
    }
    Json(json!({ "conversation": channel.id, "stopped": true })).into_response()
}

/// Lifts channel `id`'s Stop, or its pause for failing turns, and wakes it:
/// what was lifted, if anything. A pause the person's stop of everything,
/// their plan or channels off holds it in stays.
pub(super) async fn resume(
    State(r): S,
    h: HeaderMap,
    Path((agent, id)): Path<(String, Uuid)>,
    Query(q): Query<Asked>,
) -> Response {
    let (found, channel) = match mine(&r, &h, &q, &agent, id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let limits = super::limits_of(&r);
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
