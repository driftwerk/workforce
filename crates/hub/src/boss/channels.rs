//! A conversation beside the person's main one with their boss (DW-927): a
//! channel for one piece of work, or a thread of main's DM. Each is a child
//! conversation with its own turns, inbox and transcript, so none of them
//! waits on another; its Desk view is the thread on a row of main's DM.

use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{dm_thread_channel, DeskMark, Weight, CONTEXT_LINES};
use workforce_common::oversight::Oversight;
use workforce_common::session::{estimate_tokens, MessageRole, SessionMessage, SessionStore};
use workforce_core::text_enum;

use super::notices::quoted_own;
use super::store::{
    BossStore, ChannelState, Child, Conversation, Holder, NewNotice, NoticeKind, WorkItem,
};
use super::{dm, work, Bosses};
use crate::conversation_seed::{render, SeedLine, SeedScope};

/// Whether a boss opens a channel on its own for the work it starts a
/// session for (`boss.work_channels`): off until Desk shows channels and
/// the hub routes their sessions' notices to them, weighs and limits them.
/// Threads of the DM are children whatever it says.
pub(crate) const WORK_CHANNELS: bool = false;

/// What a conversation's ask of the person, the Desk item `item`, is
/// charged as: its answer goes to the conversation that asked.
pub(crate) fn ask_key(item: Uuid) -> String {
    format!("ask:{item}")
}

/// Keeps that `c` asked the person `question`, the Desk item `item`, when
/// it is a child, and tells main when it is a channel: an answer to one of
/// main's needs nothing kept.
pub(crate) async fn asked(
    bosses: &Bosses,
    c: &Conversation,
    item: Uuid,
    question: &str,
) -> Result<()> {
    if c.child.is_some() {
        bosses.store.charge(&ask_key(item), c.id, c.root()).await?;
        if let Err(e) = tell_main(bosses, c, Event::Needs, &item.to_string(), question).await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "main wasn't told what its channel asked the person");
        }
    }
    Ok(())
}

/// The conversation of `main`'s family that acts on the first of `abouts`
/// one of it acts on: a session or ask charged to it, or a work item it
/// holds, while it is open. `main` when none is.
pub(crate) async fn acting_on(store: &dyn BossStore, main: Uuid, abouts: &[&str]) -> Result<Uuid> {
    for &about in abouts {
        let acting = match about.split_once(':') {
            Some(("session", on)) => {
                charged(store, main, on.rsplit_once('/').map_or(on, |(_, id)| id)).await?
            }
            Some(("ask", _)) => charged(store, main, about).await?,
            Some(("item", item)) => match item.parse() {
                Ok(item) => store
                    .item(item)
                    .await?
                    .filter(|i| i.conversation == main)
                    .and_then(|i| i.held_by),
                Err(_) => None,
            },
            _ => None,
        };
        if let Some(acting) = acting {
            if open_child(store, main, acting).await? {
                return Ok(acting);
            }
        }
    }
    Ok(main)
}

/// Whether `id` is a child of `main`'s that is open: one done or archived
/// has its notices go to main.
async fn open_child(store: &dyn BossStore, main: Uuid, id: Uuid) -> Result<bool> {
    Ok(store
        .conversation(id)
        .await?
        .and_then(|c| c.child)
        .is_some_and(|c| c.parent == main && c.state == ChannelState::Open))
}

/// The conversation of `main`'s family `key` is charged to.
async fn charged(store: &dyn BossStore, main: Uuid, key: &str) -> Result<Option<Uuid>> {
    Ok(store
        .charged_to(key)
        .await?
        .filter(|c| c.root == main)
        .map(|c| c.conversation))
}

/// `notice`, for a main conversation, for the conversation of its family
/// that acts on what it is about ([`acting_on`]); main's own when that
/// can't be read, which is said.
pub(crate) async fn routed(store: &dyn BossStore, notice: NewNotice) -> NewNotice {
    match acting_on(
        store,
        notice.conversation,
        notice.about.as_deref().as_slice(),
    )
    .await
    {
        Ok(conversation) => NewNotice {
            conversation,
            ..notice
        },
        Err(e) => {
            tracing::warn!(about = ?notice.about, error = %format!("{e:#}"), "who acts on what a notice is about couldn't be read: it goes to main");
            notice
        }
    }
}

/// The id of the row of main's DM the channel for `item` hangs on.
fn anchor_of(main: Uuid, item: Uuid) -> String {
    Uuid::new_v5(&main, format!("channel:{item}").as_bytes()).to_string()
}

/// The channel of `main`, a main conversation, for its top-level work
/// `item`, opened when it has none: the thread on a row of main's DM
/// naming it, the item and its sessions handed to it, its brief its first
/// notice and main told it opened. Each step is idempotent, so a replica
/// that stops half way is finished by the next caller.
pub(crate) async fn open(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    item: &WorkItem,
) -> Result<Conversation> {
    if item.conversation != main.id || item.parent.is_some() {
        return Err(eyre!(
            "a channel is for a piece of work at the top of its main conversation's list"
        ));
    }
    let anchor = anchor_of(main.id, item.id);
    let child = child_on(bosses, sessions, main, Some(item.id), &anchor).await?;
    dm::keep_once(sessions, main.id, &anchor_row(&anchor, &child, &item.title))?;
    bosses.store.hand(item.id, child.id).await?;
    let items = bosses.store.items(main.id, false).await?;
    let brief = [
        Some(work::read_whole(&items, item)),
        earlier(sessions, main.id)?,
    ];
    begun(bosses, &child, brief).await?;
    tell_main(bosses, &child, Event::Opened, &item.id.to_string(), "").await?;
    Ok(child)
}

/// Opens a channel beside `main` for each open piece of work at the top of
/// its list that main acts on and that a session holds, or holds a part
/// of: the work a boss starts a session for gets a channel of its own.
pub(crate) async fn spread(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
) -> Result<()> {
    let items = bosses.store.items(main.id, true).await?;
    let taken_up = |top: &WorkItem| {
        std::iter::once(top)
            .chain(work::under(&items, top.id))
            .any(|i| matches!(i.holder, Holder::Session(_)))
    };
    for top in items
        .iter()
        .filter(|i| i.parent.is_none() && i.held_by.is_none() && taken_up(i))
    {
        open(bosses, sessions, main, top).await?;
    }
    Ok(())
}

/// The thread of `main`'s DM on its row `anchor`, kept in the session
/// `session`, as a conversation of its own: made and briefed the first
/// time.
pub(crate) async fn thread(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    session: Uuid,
    anchor: &str,
) -> Result<Conversation> {
    let child = bosses
        .store
        .ensure_child(session, main, None, anchor)
        .await?;
    let brief = [None, earlier(sessions, main.id)?];
    begun(bosses, &child, brief).await?;
    Ok(child)
}

/// The child of `main` for `item`, or the thread on `anchor`, in the
/// thread session of main's DM on `anchor`.
async fn child_on(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    item: Option<Uuid>,
    anchor: &str,
) -> Result<Conversation> {
    let session = sessions.get_or_create(
        &dm_thread_channel(anchor),
        &main.key.person,
        &main.key.agent,
    )?;
    let id = session.id.parse().map_err(|_| {
        eyre!(
            "the thread session {} has no id a conversation can take",
            session.id
        )
    })?;
    bosses.store.ensure_child(id, main, item, anchor).await
}

/// Gives `child` its brief, once, and wakes it.
async fn begun(bosses: &Bosses, child: &Conversation, brief: [Option<String>; 2]) -> Result<()> {
    let store = bosses.store.as_ref();
    let at = store.now().await?;
    let brief: Vec<String> = brief.into_iter().flatten().collect();
    if !brief.is_empty() {
        store
            .record(&NewNotice {
                conversation: child.id,
                kind: NoticeKind::Handed,
                source: "hub".into(),
                about: child
                    .child
                    .as_ref()
                    .and_then(|c| c.item)
                    .map(|i| format!("item:{i}")),
                dedupe: "channel:brief".into(),
                text: brief.join("\n\n"),
                at,
            })
            .await?;
    }
    bosses.bus.kick(child.id).await;
    Ok(())
}

text_enum!(Event {
    Opened => "opened",
    Needs => "needs",
    Told => "told",
    Closed => "closed",
    Failing => "failing",
});

/// The most characters of a channel's words its notice in main quotes.
const LINE_SHOWN: usize = 200;

/// What a channel tells main of itself: that it opened for a piece of
/// work, asked the person something only they can decide, told them of a
/// problem or of work finished, closed its work, or keeps failing. What
/// main must act on wakes it at once and matters in its turn; an opening is
/// routine, given it in its next turn, which the sweep starts if nothing
/// sooner does. The Channels block ([`index`]) lists every child each round.
impl Event {
    /// What main is told of it, the channel being `name`, with `line` of
    /// what it said.
    fn told(self, name: &str, line: &str) -> String {
        let says = match self {
            Self::Opened => None,
            Self::Needs => Some("asked the person"),
            Self::Told => Some("told the person"),
            Self::Closed => Some("closed its work"),
            Self::Failing => Some("keeps failing"),
        };
        match says {
            None => format!("Opened {name}: it runs beside you as a conversation of its own."),
            Some(says) => {
                let quoted = quoted_own(&work::clip(line, LINE_SHOWN), name);
                format!("{name}, beside you, {says}: {quoted}")
            }
        }
    }

    fn weight(self) -> Weight {
        match self {
            Self::Opened => Weight::Routine,
            Self::Needs | Self::Told | Self::Closed | Self::Failing => Weight::Important,
        }
    }
}

/// How much a `channel` notice known by `dedupe` matters in main's DM: as
/// the event it tells of does; important when it tells of none.
pub(crate) fn weight(dedupe: &str) -> Weight {
    dedupe
        .strip_prefix("channel:")
        .and_then(|rest| rest.split(':').nth(1))
        .and_then(|event| Event::parse(event).ok())
        .map_or(Weight::Important, Event::weight)
}

/// Tells `child`'s main `event`, once for `key`, with the first line of
/// `text`, when `child` is a channel, woken for it when it is important. A
/// thread, the person's own place, tells main nothing.
pub(crate) async fn tell_main(
    bosses: &Bosses,
    child: &Conversation,
    event: Event,
    key: &str,
    text: &str,
) -> Result<()> {
    if !child.child.as_ref().is_some_and(|c| c.item.is_some()) {
        return Ok(());
    }
    let store = bosses.store.as_ref();
    let name = named(store, child).await?;
    let line = text.lines().next().unwrap_or_default();
    let notice = NewNotice {
        conversation: child.root(),
        kind: NoticeKind::Channel,
        source: "hub".into(),
        about: Some(about(child.id)),
        dedupe: format!("channel:{}:{}:{key}", child.id, event.as_str()),
        text: event.told(&name, line),
        at: store.now().await?,
    };
    if store.record(&notice).await?.is_some() && event.weight() == Weight::Important {
        bosses.bus.kick(notice.conversation).await;
    }
    Ok(())
}

/// Marks done each open channel of `c`'s whose work is closed, its work
/// and sessions handed back to main: `c`'s own when it is one, main told;
/// else each of `c`'s, closed by main itself.
pub(crate) async fn settle(bosses: &Bosses, c: &Conversation) -> Result<()> {
    let store = bosses.store.as_ref();
    let family = match c.child {
        Some(_) => vec![c.clone()],
        None => store.children(c.id, false).await?,
    };
    for child in family {
        let Some(Child {
            item: Some(item),
            state: ChannelState::Open,
            ..
        }) = &child.child
        else {
            continue;
        };
        let Some(closed) = store.item(*item).await?.filter(|i| !i.state.is_open()) else {
            continue;
        };
        store.hand(*item, child.root()).await?;
        store
            .set_channel_state(child.id, ChannelState::Done)
            .await?;
        if c.child.is_some() {
            let said = format!("“{}” is {}.", closed.title, closed.state.as_str());
            tell_main(bosses, &child, Event::Closed, &item.to_string(), &said).await?;
        }
    }
    Ok(())
}

/// The Channels block of a round of `main`: each of its children not
/// archived, by name, and where it stands. `None` when it has none.
pub(crate) async fn index(store: &dyn BossStore, main: &Conversation) -> Result<Option<String>> {
    if main.child.is_some() {
        return Ok(None);
    }
    let children = store.children(main.id, false).await?;
    let mut lines = Vec::with_capacity(children.len());
    for c in &children {
        let tally = store.tally(c.id).await?;
        let stands = match (c.child.as_ref().map(|c| c.state), c.pause.as_ref()) {
            (Some(ChannelState::Done), _) => "done".to_string(),
            (_, Some(p)) => format!("paused ({})", p.why.as_str()),
            _ if tally.given > 0 => "working".into(),
            _ if tally.pending > 0 => format!("{} new for it", tally.pending),
            _ => "idle".into(),
        };
        lines.push(format!(
            "- {} (conversation {}): {stands}",
            named(store, c).await?,
            c.id
        ));
    }
    Ok((!lines.is_empty()).then(|| {
        format!(
            "[Your channels, each a conversation of its own beside you]\n{}",
            lines.join("\n")
        )
    }))
}

/// How a boss names the conversation `id` of its family: main, a channel
/// by its work's title, or a thread.
pub(crate) async fn name_of(store: &dyn BossStore, id: Uuid) -> Result<String> {
    match store.conversation(id).await? {
        Some(c) => named(store, &c).await,
        None => Ok("main".into()),
    }
}

/// [`name_of`] the conversation `c`.
async fn named(store: &dyn BossStore, c: &Conversation) -> Result<String> {
    let Some(child) = &c.child else {
        return Ok("main".into());
    };
    Ok(match child.item {
        Some(item) => store
            .item(item)
            .await?
            .map_or_else(|| "a channel".into(), |i| format!("#{}", i.title)),
        None => "a thread of your DM".into(),
    })
}

/// Why `c` may not act on `item`, which another conversation of its family
/// acts on: main acts on anything.
pub(crate) async fn item_held(
    store: &dyn BossStore,
    c: &Conversation,
    item: &WorkItem,
) -> Result<Option<String>> {
    match c.child.is_none() || item.held_by == c.holds() {
        true => Ok(None),
        false => {
            let holder = name_of(store, item.held_by.unwrap_or(c.root())).await?;
            Ok(Some(format!(
                "Not changed: {holder} acts on “{}”; tell it there.",
                item.title
            )))
        }
    }
}

/// Why `c` may not act on the crew session `session`: another of its
/// family is charged with it, or main is, having no charge on it. Main
/// acts on any.
pub(crate) async fn session_held(
    store: &dyn BossStore,
    c: &Conversation,
    session: &str,
) -> Result<Option<String>> {
    if c.child.is_none() {
        return Ok(None);
    }
    let holder = store
        .charged_to(session)
        .await?
        .filter(|charge| charge.root == c.root())
        .map_or(c.root(), |charge| charge.conversation);
    match holder == c.id {
        true => Ok(None),
        false => Ok(Some(format!(
            "Not done: {} acts on that session; tell it there.",
            name_of(store, holder).await?
        ))),
    }
}

/// What a notice about the child `child` is about.
pub(crate) fn about(child: Uuid) -> String {
    format!("conversation:{child}")
}

/// The row of main's DM the channel `child` hangs on, its id `anchor`.
fn anchor_row(anchor: &str, child: &Conversation, title: &str) -> SessionMessage {
    let text = format!("#{title}");
    SessionMessage {
        id: anchor.to_string(),
        role: MessageRole::Assistant,
        tokens: estimate_tokens(&text),
        content: text,
        desk: Some(DeskMark {
            noticed: true,
            channel: Some(child.id.to_string()),
            ..DeskMark::default()
        }),
        ..SessionMessage::user("", None, None, None)
    }
}

/// The last lines said between the person and the boss in the DM of
/// conversation `main`, as a child is given them to orient by.
fn earlier(sessions: &dyn SessionStore, main: Uuid) -> Result<Option<String>> {
    let Some(dm) = sessions.get(&main.to_string())? else {
        return Ok(None);
    };
    let said: Vec<&SessionMessage> = dm
        .messages
        .iter()
        .filter(|m| {
            m.desk
                .as_ref()
                .is_none_or(|d| !d.is_aside() && !d.is_shown_only())
        })
        .filter(|m| matches!(m.role, MessageRole::User | MessageRole::Assistant))
        .collect();
    let last = &said[said.len().saturating_sub(CONTEXT_LINES)..];
    Ok(render(
        last.iter().map(|m| SeedLine {
            who: match m.role {
                MessageRole::User => "the person",
                _ => "you",
            },
            text: &m.content,
        }),
        SeedScope::Main,
    ))
}

/// The system prompt of every turn of `c`, whose boss oversees as `o`: the
/// boss's own, and for a child what it is.
pub(crate) async fn system(
    store: &dyn BossStore,
    o: &Oversight,
    c: &Conversation,
) -> Result<String> {
    let boss = super::prompt::system(o);
    let Some(child) = &c.child else {
        return Ok(boss);
    };
    let title = match child.item {
        Some(item) => store.item(item).await?.map(|i| i.title),
        None => None,
    };
    Ok(format!("{boss}\n\n{}", told(title.as_deref())))
}

/// What a child is told of itself in every turn, beside the boss's own
/// prompt: the piece of work it is for, or that it is a thread.
fn told(title: Option<&str>) -> String {
    let place = match title {
        Some(title) => format!("the channel for “{title}”, a conversation of its own beside your main one with the person. Post here about this work"),
        None => "a thread of your DM with the person, a conversation of its own beside your main one. Answer here about what the thread is on".into(),
    };
    format!("You are {place}; your main conversation and the person's other channels go on at the same time.")
}

#[cfg(test)]
mod tests;
