//! A conversation beside the person's main one with their boss (DW-927): a
//! channel for one piece of work, or a thread of main's DM. Each is a child
//! conversation with its own turns, inbox and transcript, so none of them
//! waits on another; its Desk view is the thread on a row of main's DM.

use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{dm_thread_channel, DeskMark, Weight, CONTEXT_LINES};
use workforce_common::oversight::Oversight;
use workforce_common::session::{estimate_tokens, MessageRole, SessionMessage, SessionStore};
use workforce_core::text_enum;

use super::store::{
    BossStore, ChannelState, Child, Conversation, Holder, NewNotice, NoticeKind, WorkItem,
};
use super::{dm, work, Bosses};
use crate::conversation_seed::{render, SeedLine, SeedScope};

/// The feature a hub that keeps work channels offers Desk: whether a
/// person has them is their `channels` setting. Threads of the DM are
/// children whatever it says.
pub(crate) const FEATURE: &str = "boss.work_channels";

/// How many children a family keeps open at once.
pub(crate) const MAX_OPEN: usize = 30;

/// Why a family with [`MAX_OPEN`] children open opens no more.
pub(crate) const FULL: &str = "Thirty conversations are open beside your main one already: close one first (its work done, or taken back into main).";

/// Whether `main` has room for one more open child.
pub(crate) async fn room(store: &dyn BossStore, main: &Conversation) -> Result<bool> {
    let open = store
        .children(main.id, false)
        .await?
        .iter()
        .filter(|c| {
            c.child
                .as_ref()
                .is_some_and(|c| c.state == ChannelState::Open)
        })
        .count();
    Ok(open < MAX_OPEN)
}

/// Tells `main`, once, that `item` stays with it, its family being full.
async fn kept_in_main(store: &dyn BossStore, main: &Conversation, item: &WorkItem) -> Result<()> {
    let notice = NewNotice {
        conversation: main.id,
        kind: NoticeKind::Channel,
        source: "hub".into(),
        about: Some(format!("item:{}", item.id)),
        dedupe: format!("channels-full:{}", item.id),
        text: format!(
            "“{}” stays with you, not in a channel of its own: {FULL}",
            item.title
        ),
        at: store.now().await?,
    };
    store.record(&notice).await.map(|_| ())
}

/// The claim on the `n`th of the slots `root`'s children run their turns in.
pub(crate) fn slot_key(root: Uuid, n: u32) -> String {
    format!("boss-slot:{root}:{n}")
}

/// What a conversation's ask of the person, the Desk item `item`, is
/// charged as: its answer goes to the conversation that asked.
pub(crate) fn ask_key(item: Uuid) -> String {
    format!("ask:{item}")
}

/// Keeps that `c` asked the person the Desk item `item`, when it is a
/// child: an answer to one of main's needs nothing kept.
pub(crate) async fn asked(store: &dyn BossStore, c: &Conversation, item: Uuid) -> Result<()> {
    if c.child.is_some() {
        store.charge(&ask_key(item), c.id, c.root()).await?;
    }
    Ok(())
}

/// The conversation of `main`'s family that acts on the first of `abouts`
/// one of it acts on: a session or ask charged to it, or a work item it
/// holds. `main` when none is.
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
            return Ok(acting);
        }
    }
    Ok(main)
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
        said(sessions, main.id, None, SeedScope::Main)?,
    ];
    begun(bosses, &child, brief).await?;
    tell_main(bosses, &child, Event::Opened, "", "").await?;
    Ok(child)
}

/// Opens a channel beside `main` for each open piece of work at the top of
/// its list that main acts on and that a session holds, or holds a part
/// of: the work a boss starts a session for gets a channel of its own,
/// while the family has room.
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
        match room(bosses.store.as_ref(), main).await? {
            true => open(bosses, sessions, main, top).await.map(drop)?,
            false => kept_in_main(bosses.store.as_ref(), main, top).await?,
        }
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
    let brief = [None, said(sessions, main.id, None, SeedScope::Main)?];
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
    Says => "tell_main",
    Off => "off",
    Wrote => "wrote",
});

/// What a child tells main of itself: that it opened for a piece of work,
/// asked the person something only they can decide, told them of a problem
/// or of work finished, closed its work, keeps failing, says something with
/// `crew.channel tell`, gave its work back with channels off, or was
/// written to by the person meanwhile. Only what main must act on wakes it;
/// the rest waits for its next round, beside the Channels block
/// ([`index`]).
impl Event {
    /// What main is told of it, the channel being `name`, with what of
    /// `text` it shows: all it told main, else the first line.
    fn told(self, name: &str, text: &str) -> String {
        let says = match self {
            Self::Opened => {
                return format!("Opened {name}: it runs beside you as a conversation of its own.")
            }
            Self::Needs => "asked the person",
            Self::Told => "told the person",
            Self::Closed => "closed its work",
            Self::Failing => "keeps failing",
            Self::Says => "tells you",
            Self::Off => "paused with channels off",
            Self::Wrote => {
                "was written to by the person while channels are off; answer them here in main"
            }
        };
        let shown = match self {
            Self::Says | Self::Wrote => work::clip(text, SAYS_SHOWN),
            _ => work::clip(text.lines().next().unwrap_or_default(), LINE_SHOWN),
        };
        let quoted = crate::boss::notices::quoted_own(&shown, name);
        format!("{name}, beside you, {says}: {quoted}")
    }

    fn weight(self) -> Weight {
        match self {
            Self::Opened => Weight::Routine,
            Self::Needs
            | Self::Told
            | Self::Closed
            | Self::Failing
            | Self::Says
            | Self::Off
            | Self::Wrote => Weight::Important,
        }
    }
}

/// The event a `channel` notice known by `dedupe` tells of, if one.
pub(crate) fn event_of(dedupe: &str) -> Option<Event> {
    dedupe
        .strip_prefix("channel:")
        .and_then(|rest| rest.split(':').nth(1))
        .and_then(|event| Event::parse(event).ok())
}

/// How much a `channel` notice known by `dedupe` matters in main's DM: as
/// the event it tells of does; important when it tells of none.
pub(crate) fn weight(dedupe: &str) -> Weight {
    event_of(dedupe).map_or(Weight::Important, Event::weight)
}

/// Tells `child`'s main `event`, once for `key`, with what of `text` it
/// shows; main is woken for it when it is important, and else reads it in
/// its next round.
pub(crate) async fn tell_main(
    bosses: &Bosses,
    child: &Conversation,
    event: Event,
    key: &str,
    text: &str,
) -> Result<()> {
    if child.child.is_none() {
        return Ok(());
    }
    let store = bosses.store.as_ref();
    let name = name_of(store, child.id).await?;
    let notice = NewNotice {
        conversation: child.root(),
        kind: NoticeKind::Channel,
        source: "hub".into(),
        about: Some(about(child.id)),
        dedupe: format!("channel:{}:{}:{key}", child.id, event.as_str()),
        text: event.told(&name, text),
        at: store.now().await?,
    };
    if store.record(&notice).await?.is_some() && event.weight() == Weight::Important {
        bosses.bus.kick(notice.conversation).await;
    }
    Ok(())
}

/// Marks done each open channel of `c`'s whose work is closed: `c`'s own
/// when it is one, main told; else each of `c`'s, closed by main itself.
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

/// The most characters of a child's words its notice in main quotes.
const LINE_SHOWN: usize = 200;
/// The most characters of what a child tells main it is given.
const SAYS_SHOWN: usize = 2000;

/// The Channels block of a round of `main`: each of its children not
/// archived, by name, and where it stands. `None` when it has none.
pub(crate) async fn index(store: &dyn BossStore, main: &Conversation) -> Result<Option<String>> {
    if main.child.is_some() {
        return Ok(None);
    }
    listed(store, main.id, false).await
}

/// `main`'s children, the archived too when `archived`, a line each: its
/// name, conversation, work and where it stands. `None` when it has none.
pub(crate) async fn listed(
    store: &dyn BossStore,
    main: Uuid,
    archived: bool,
) -> Result<Option<String>> {
    let children = store.children(main, archived).await?;
    let mut lines = Vec::with_capacity(children.len());
    for c in &children {
        let tally = store.tally(c.id).await?;
        let stands = match (c.child.as_ref().map(|c| c.state), c.pause.as_ref()) {
            (Some(ChannelState::Archived), _) => "archived".to_string(),
            (Some(ChannelState::Done), _) => "done".into(),
            (_, Some(p)) => format!("paused ({})", p.why.as_str()),
            _ if tally.given > 0 => "working".into(),
            _ if tally.pending > 0 => format!("{} new for it", tally.pending),
            _ => "idle".into(),
        };
        let work = match c.child.as_ref().and_then(|c| c.item) {
            Some(item) => format!(", item {}", work::handle(item)),
            None => String::new(),
        };
        lines.push(format!(
            "- {} (channel {}{work}): {stands}",
            name_of(store, c.id).await?,
            c.id
        ));
    }
    Ok((!lines.is_empty()).then(|| {
        format!(
            "[Your channels, each a conversation of its own beside you, named to crew.channel by its channel id]\n{}",
            lines.join("\n")
        )
    }))
}

/// How a boss names the conversation `id` of its family: main, a channel
/// by its work's title, or a thread.
pub(crate) async fn name_of(store: &dyn BossStore, id: Uuid) -> Result<String> {
    let item = match store.conversation(id).await?.and_then(|c| c.child) {
        None => return Ok("main".into()),
        Some(child) => child.item,
    };
    Ok(match item {
        Some(item) => store
            .item(item)
            .await?
            .map_or_else(|| "a channel".into(), |i| format!("#{}", i.title)),
        None => "a thread of your DM".into(),
    })
}

/// What a child refused for what another acts on is told to do instead.
const ASK_MAIN: &str =
    "tell main with crew.channel tell, which can hand it to you or tell the one acting on it.";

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
                "Not changed: {holder} acts on “{}”; {ASK_MAIN}",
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
            "Not done: {} acts on that session; {ASK_MAIN}",
            name_of(store, holder).await?
        ))),
    }
}

/// What a notice about the child `child` is about.
pub(crate) fn about(child: Uuid) -> String {
    format!("{ABOUT}{child}")
}

/// The channel a notice's `about` names, as [`about`] wrote it.
pub(crate) fn about_channel(about: &str) -> Option<&str> {
    about.strip_prefix(ABOUT)
}

const ABOUT: &str = "conversation:";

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

/// What the person and the boss said lately in the conversation kept in
/// `session`, since `since` when given, as a block headed as `scope` says:
/// what a child is briefed with of main, and what `crew.channel read` gives.
pub(crate) fn said(
    sessions: &dyn SessionStore,
    session: Uuid,
    since: Option<DateTime<Utc>>,
    scope: SeedScope,
) -> Result<Option<String>> {
    let Some(dm) = sessions.get(&session.to_string())? else {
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
        .filter(|m| since.is_none_or(|since| m.timestamp > since))
        .collect();
    let last = &said[said.len().saturating_sub(CONTEXT_LINES)..];
    Ok(render(
        last.iter().map(|m| SeedLine {
            who: match (&m.role, scope) {
                (MessageRole::User, _) => "the person",
                (_, SeedScope::Beside) => "the boss there",
                _ => "you",
            },
            text: &m.content,
        }),
        scope,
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
    format!("You are {place}; your main conversation and the person's other channels go on at the same time. What spans other work belongs to main: tell it with crew.channel tell.")
}

mod moving;
mod pointer;
mod switch;
#[cfg(test)]
mod tests;
mod tool;

pub(crate) use moving::{card_key as move_card_key, card_of as move_card_of, moved, KEEP, MOVE};
pub(crate) use pointer::{point, pointed, roundup_lines, Said};
pub(crate) use switch::{switched, OFF};
pub(crate) use tool::{ChannelTool, NAME};
