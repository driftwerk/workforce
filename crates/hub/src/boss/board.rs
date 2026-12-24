//! The situation board (DW-1180): each piece of work and each session main's
//! family acts on, a line each, the most pressing first. Main's rounds are
//! given it whenever it changed, in place of a list of its channels, so it
//! knows where everything stands without reading any session's words.

use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_common::session::BOARD_HEAD;

use super::channels::Event;
use super::channels::{named, open_asks};
use super::digest::{escalation, headline_of, Heed};
use super::store::{
    BossStore, ChannelState, Child, Conversation, Holder, ItemState, Outcome, TurnDigest, WorkItem,
};
use super::work::{self, clip};

/// The most lines a board shows, and the most of their characters.
pub(crate) const BOARD_ROWS: usize = 40;
pub(crate) const BOARD_CHARS: usize = 6_000;
/// The most characters of a turn's headline a line shows.
const HEADLINE_SHOWN: usize = 100;
/// Said once main's family holds nothing a board shows.
pub(crate) const BOARD_GONE: &str = "[The situation now] Nothing is open.";

/// How long work closed, and a session's last turn, stay on the board.
fn shown_for() -> Duration {
    Duration::hours(24)
}

/// Where a line's work stands, the most pressing first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stands {
    NeedsYou,
    Failing,
    Blocked,
    Working,
    Waiting,
    Idle,
    Done,
}

impl Stands {
    fn as_str(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs you",
            Self::Failing => "failing",
            Self::Blocked => "blocked",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Done => "done",
        }
    }

    /// Where a session stands whose last turn is `d`.
    fn of(d: &TurnDigest) -> Self {
        match escalation(d, Heed::default()) {
            Some(Event::Needs) => Self::NeedsYou,
            Some(Event::Failing) => Self::Failing,
            Some(Event::Blocked) => Self::Blocked,
            _ if d.turn.outcome == Outcome::Asked => Self::Waiting,
            _ => Self::Idle,
        }
    }
}

/// One line of the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoardRow {
    /// A channel's or a piece of work's title, or a session's label.
    pub name: String,
    /// What tools take it by: a channel id, an item handle or a session id.
    pub handle: String,
    pub state: Stands,
    /// The headline of the last turn of a session on it.
    pub headline: Option<String>,
    /// When it last changed.
    pub since: DateTime<Utc>,
    /// Its asks of the person still open.
    pub asks: usize,
    /// The last turn of a session on it.
    pub turn: Option<TurnDigest>,
}

/// The board of `rows` at `now`, the most pressing first, then the most
/// recent; held to [`BOARD_ROWS`] lines and [`BOARD_CHARS`] characters, the
/// rest counted. `None` when there are none.
pub(crate) fn render(rows: &[BoardRow], now: DateTime<Utc>) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let mut sorted = rows.to_vec();
    sorted.sort_by(|a, b| a.state.cmp(&b.state).then(b.since.cmp(&a.since)));
    let head = format!(
        "{BOARD_HEAD}: your work and sessions, the most pressing first, each named to tools by what is in brackets]"
    );
    let lines: Vec<String> = sorted.iter().map(|r| line(r, now)).collect();
    let shown: Vec<&String> = lines
        .iter()
        .scan(head.chars().count(), |chars, l| {
            *chars += l.chars().count() + 1;
            (*chars <= BOARD_CHARS).then_some(l)
        })
        .take(BOARD_ROWS)
        .collect();
    let more = lines.len() - shown.len();
    let rest = (more > 0).then(|| format!("{more} more: crew.work list"));
    Some(
        std::iter::once(head)
            .chain(shown.into_iter().cloned())
            .chain(rest)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn line(r: &BoardRow, now: DateTime<Utc>) -> String {
    let asks = match r.asks {
        0 => String::new(),
        1 => " · 1 ask".into(),
        n => format!(" · {n} asks"),
    };
    let headline = r
        .headline
        .as_deref()
        .map(|h| format!(" · {}", clip(h, HEADLINE_SHOWN)))
        .unwrap_or_default();
    format!(
        "- {} [{}] · {}{asks}{headline} · {}",
        r.name,
        r.handle,
        r.state.as_str(),
        age(now - r.since)
    )
}

fn age(ago: Duration) -> String {
    match (ago.num_minutes(), ago.num_hours(), ago.num_days()) {
        (m, ..) if m < 1 => "just now".into(),
        (m, h, _) if h < 1 => format!("{m}m ago"),
        (_, h, d) if d < 1 => format!("{h}h ago"),
        (.., d) => format!("{d}d ago"),
    }
}

/// The board of `c`'s family at `now`, when `c` is a main conversation,
/// its asks of the person open while `needs` says so.
pub(crate) async fn of<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    needs: F,
    now: DateTime<Utc>,
) -> Result<Option<String>>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = bool>,
{
    if c.child.is_some() {
        return Ok(None);
    }
    Ok(render(&rows(store, c, needs, now).await?, now))
}

/// The lines of `main`'s family at `now`: each channel open or closed
/// lately, each session its Watch heard of lately that no channel holds,
/// and each piece of work at the top of its list main acts on itself.
pub(crate) async fn rows<F, Fut>(
    store: &dyn BossStore,
    main: &Conversation,
    needs: F,
    now: DateTime<Utc>,
) -> Result<Vec<BoardRow>>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = bool>,
{
    let lately = now - shown_for();
    let children = store.children(main.id, false).await?;
    let items = store.items(main.id, false).await?;
    let mut rows = Vec::new();
    for c in &children {
        let Some(child) = c.child.as_ref() else {
            continue;
        };
        let recent = child.state == ChannelState::Open
            || (child.state == ChannelState::Done && child.done_at.is_some_and(|at| at > lately));
        match (child.item, child.watch) {
            (Some(item), _) if recent => {
                let work = items.iter().find(|i| i.id == item);
                rows.push(channel(store, c, child, work, &needs).await?);
            }
            (None, true) => rows.extend(watched(store, main, c, lately).await?),
            _ => {}
        }
    }
    for item in items
        .iter()
        .filter(|i| i.parent.is_none() && i.held_by.is_none())
        .filter(|i| i.state.is_open() || i.done_at.is_some_and(|at| at > lately))
    {
        rows.push(own(store, item).await?);
    }
    Ok(rows)
}

/// The newest of the last turns of `sessions`.
async fn last_turn(store: &dyn BossStore, sessions: &[Uuid]) -> Result<Option<TurnDigest>> {
    Ok(match sessions.is_empty() {
        true => None,
        false => store
            .latest_digests(sessions)
            .await?
            .into_iter()
            .max_by_key(|d| d.turn.ended_at),
    })
}

/// A session id as a charge names it, on a machine with its machine first.
fn session_of(charged: &str) -> Option<Uuid> {
    charged.rsplit('/').next()?.parse().ok()
}

/// The line of the channel `c`, standing as `child`, on `work`.
async fn channel<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    child: &Child,
    work: Option<&WorkItem>,
    needs: &F,
) -> Result<BoardRow>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = bool>,
{
    let sessions: Vec<Uuid> = store
        .charges_of(c.id)
        .await?
        .iter()
        .filter_map(|charge| session_of(&charge.session))
        .collect();
    let turn = last_turn(store, &sessions).await?;
    let asks = open_asks(store, c, needs).await?;
    let tally = store.tally(c.id).await?;
    let paused = c
        .pause
        .as_ref()
        .map(|p| format!("paused ({})", p.why.as_str()));
    let state = match (child.state, &paused) {
        (ChannelState::Done | ChannelState::Archived, _) => Stands::Done,
        (_, Some(_)) => Stands::Blocked,
        _ => [
            (asks > 0).then_some(Stands::NeedsYou),
            turn.as_ref().map(Stands::of),
            (tally.given > 0 || tally.pending > 0).then_some(Stands::Working),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(Stands::Idle),
    };
    Ok(BoardRow {
        name: named(store, c).await?,
        handle: c.id.to_string(),
        state,
        headline: paused.or_else(|| turn.as_ref().map(|d| headline_of(d).to_string())),
        since: since(work.map(|w| w.updated_at), turn.as_ref())
            .unwrap_or_else(|| child.done_at.unwrap_or(c.created_at)),
        asks,
        turn,
    })
}

/// The lines of the sessions `watch`, `main`'s Watch, heard of since
/// `lately` that no channel of its family holds.
async fn watched(
    store: &dyn BossStore,
    main: &Conversation,
    watch: &Conversation,
    lately: DateTime<Utc>,
) -> Result<Vec<BoardRow>> {
    let mut rows = Vec::new();
    for d in store.heard_digests(watch.id, lately).await? {
        let held = store
            .charged_to(&d.turn.session.to_string())
            .await?
            .is_some_and(|c| c.root == main.id && c.conversation != main.id);
        if !held {
            rows.push(BoardRow {
                name: d.turn.facts.label.clone(),
                handle: d.turn.session.to_string(),
                state: Stands::of(&d),
                headline: Some(headline_of(&d).to_string()),
                since: d.turn.ended_at,
                asks: 0,
                turn: Some(d),
            });
        }
    }
    Ok(rows)
}

/// The line of `item`, work main acts on itself.
async fn own(store: &dyn BossStore, item: &WorkItem) -> Result<BoardRow> {
    let turn = match item.holder {
        Holder::Session(session) => last_turn(store, &[session]).await?,
        _ => None,
    };
    let state = match item.state {
        ItemState::Done | ItemState::Dropped => Stands::Done,
        open => {
            let held = match open {
                ItemState::Doing => Stands::Working,
                ItemState::Waiting => Stands::Waiting,
                _ => Stands::Idle,
            };
            turn.as_ref().map(Stands::of).map_or(held, |t| t.min(held))
        }
    };
    Ok(BoardRow {
        name: item.title.clone(),
        handle: work::handle(item.id),
        state,
        headline: turn.as_ref().map(|d| headline_of(d).to_string()),
        since: since(Some(item.updated_at), turn.as_ref()).unwrap_or(item.updated_at),
        asks: 0,
        turn,
    })
}

/// The later of `changed` and when `turn` ended.
fn since(changed: Option<DateTime<Utc>>, turn: Option<&TurnDigest>) -> Option<DateTime<Utc>> {
    changed
        .into_iter()
        .chain(turn.map(|d| d.turn.ended_at))
        .max()
}

#[cfg(test)]
mod tests;
