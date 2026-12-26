//! A conversation beside the person's main one with their boss (DW-927): a
//! channel for one piece of work, or a thread of main's DM. Each is a child
//! conversation with its own turns, inbox and transcript, so none of them
//! waits on another; its Desk view is the thread on a row of main's DM.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{dm_thread_channel, DeskMark, Weight, CONTEXT_LINES};
use workforce_common::oversight::Oversight;
use workforce_common::session::{estimate_tokens, MessageRole, SessionMessage, SessionStore};
use workforce_core::text_enum;
use workforce_desk::crew::Turn;

use super::notices::quoted_own;
use super::runner::Hands;
use super::store::{
    BossStore, ChannelState, Child, Conversation, Holder, NewNotice, Notice, NoticeKind, PauseWhy,
    PersonCloses, WorkItem,
};
use super::{dm, notices, work, Bosses};
use crate::conversation_seed::{render, SeedLine, SeedScope};
use crate::desk_crew::CrewHub;

/// The feature a hub that keeps work channels offers Desk: whether a
/// person has them is their `channels` setting. Threads of the DM are
/// children whatever it says.
pub(crate) const FEATURE: &str = "boss.work_channels";

/// The feature a hub that resumes one channel at a time offers Desk.
pub(crate) const RESUME_FEATURE: &str = "boss.channel_resume";

/// What the DM of a person's main conversation keeps once their Desk said,
/// on its link, that it shows work channels: until then their boss opens
/// none, whatever their `channels` setting says, and they keep the threads
/// of their DM alone.
const SHOWN: &str = "desk_shows_channels";

/// Keeps, in the person's DM session `dm`, that their Desk shows channels.
pub(crate) fn shows(sessions: &dyn SessionStore, dm: &str) -> Result<()> {
    sessions.merge_metadata(
        dm,
        serde_json::Map::from_iter([(SHOWN.to_string(), serde_json::Value::Bool(true))]),
        &[],
    )
}

/// Whether `c`'s family keeps work channels: its person's setting is `on`,
/// it is their own main family, and their Desk shows them.
pub(crate) fn kept(sessions: &dyn SessionStore, c: &Conversation, on: bool) -> Result<bool> {
    if !on || c.key.family() != super::BossKey::MAIN {
        return Ok(false);
    }
    Ok(sessions
        .get(&c.root().to_string())?
        .is_some_and(|dm| dm.metadata.get(SHOWN) == Some(&serde_json::Value::Bool(true))))
}

/// Why no channel is opened or given work while the person's Desk doesn't
/// show channels yet, their setting on.
pub(crate) const UNSHOWN: &str =
    "The person's Desk doesn't show work channels yet: this work stays with you in main.";

/// How long a done child with no ticket closed stays in its family's list
/// before it is archived (DW-927 §12).
pub(crate) const ARCHIVE_AFTER: chrono::Duration = chrono::Duration::days(7);

/// Archives every family's done children whose time is up, as any replica's
/// sweep finds them: how many.
///
/// One whose Desk still has something in it waiting on the person stays, as
/// `hands` say, which the store alone can't.
pub(crate) async fn archive(store: &dyn BossStore, hands: &dyn Hands) -> Result<u64> {
    let done_before = store.now().await? - ARCHIVE_AFTER;
    let mut archived = 0;
    for c in store.archivable(done_before).await? {
        match hands.awaits(&c).await {
            Ok(true) => {}
            Ok(false) => archived += u64::from(store.archive_due(c.id, done_before).await?),
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether something in a done channel waits couldn't be read: it is archived later");
            }
        }
    }
    Ok(archived)
}

/// Whether a question in or about the child `c` of the boss `agent` waits
/// on an answer: one it asked the person, one the person was given of a
/// session charged to it, or one such a session asked it.
pub(crate) async fn asks_wait(
    crew: &CrewHub,
    store: &dyn BossStore,
    agent: &str,
    c: &Conversation,
) -> Result<bool> {
    // Before Desk's items: a question given to the person meanwhile is
    // looked past there only once its item is open.
    if notices::unanswered_in(crew, store, agent, c.id).await? {
        return Ok(true);
    }
    let charged: HashSet<String> = store
        .charges_of(c.id)
        .await?
        .into_iter()
        .map(|c| c.session)
        .collect();
    let open = crew.desk().store().items_not_closed(Some(agent)).await?;
    Ok(open.iter().any(|i| {
        charged.contains(&ask_key(i.id))
            || (i.waits_on_answer() && i.session.is_some_and(|s| charged.contains(&s.to_string())))
    }))
}

/// Whether a session charged to the child `c` waits on a permission
/// request, or one was told `c` that no turn has taken up. One that isn't
/// on this hub's Desk may: it is taken to for as long as an unseen question
/// is waited on, from when it was charged, or `c` was done if that is later.
pub(crate) async fn requests_wait(
    crew: &CrewHub,
    store: &dyn BossStore,
    c: &Conversation,
) -> Result<bool> {
    let now = store.now().await?;
    let done_at = c.child.as_ref().and_then(|c| c.done_at);
    let patience = notices::patience(crew, &c.key.agent);
    for charge in store.charges_of(c.id).await? {
        let Ok(session) = charge.session.parse() else {
            continue;
        };
        match crew.desk().view(session) {
            Ok(view) if view.pending.is_some() => return Ok(true),
            Ok(_) => {}
            Err(workforce_desk::DeskError::NotFound) => {
                let since = done_at.map_or(charge.since, |at| at.max(charge.since));
                if now - since < patience {
                    return Ok(true);
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    let told = store.pending_of(c.id, Some(&[NoticeKind::Request]), 1);
    Ok(!told.await?.is_empty())
}

/// Whether the person's words to the child `c`, in Desk or Slack, are not
/// picked up yet.
pub(crate) async fn words_wait(store: &dyn BossStore, c: &Conversation) -> Result<bool> {
    let words = [NoticeKind::Person, NoticeKind::PersonElsewhere];
    let told = store.pending_of(c.id, Some(&words), 1).await?;
    Ok(!told.is_empty() || store.line_waits(c.id).await?.is_some())
}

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
                .is_some_and(|c| c.state == ChannelState::Open && !c.watch)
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
        digest: None,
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
    format!("{ASK}{item}")
}

/// What an ask's charge is keyed by, before its Desk item.
const ASK: &str = "ask:";

/// Keeps that `c` asked the person the Desk item `item`, when it is a
/// child: an answer to one of main's needs nothing kept.
pub(crate) async fn asked(store: &dyn BossStore, c: &Conversation, item: Uuid) -> Result<()> {
    if c.child.is_some() {
        store.charge(&ask_key(item), c.id, c.root()).await?;
        store.unarchive(c.id).await?;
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
/// that acts on what it is about ([`acting_on`]); of a session none of its
/// channels acts on, for its family's Watch while it watches; main's own
/// when that can't be read, which is said.
pub(crate) async fn routed(store: &dyn BossStore, notice: NewNotice) -> NewNotice {
    match heard_by(store, &notice).await {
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

/// The conversation of `notice`'s family that hears of it ([`routed`]).
async fn heard_by(store: &dyn BossStore, notice: &NewNotice) -> Result<Uuid> {
    let main = notice.conversation;
    let about = notice.about.as_deref();
    let acting = acting_on(store, main, about.as_slice()).await?;
    if acting != main || !about.is_some_and(|a| a.starts_with(SESSION)) {
        return Ok(acting);
    }
    Ok(watching(store, main).await?.map_or(main, |w| w.id))
}

/// What a notice about a session is about, before its id.
const SESSION: &str = "session:";

/// `main`'s Watch while it watches: open, and not paused with its
/// family's channels off.
pub(crate) async fn watching(store: &dyn BossStore, main: Uuid) -> Result<Option<Conversation>> {
    Ok(store.children(main, false).await?.into_iter().find(|c| {
        c.child
            .as_ref()
            .is_some_and(|k| k.watch && k.state == ChannelState::Open)
            && c.pause.as_ref().is_none_or(|p| p.why != PauseWhy::Channels)
    }))
}

/// The id of the row of main's DM its Watch hangs on.
fn watch_anchor(main: Uuid) -> String {
    Uuid::new_v5(&main, b"watch").to_string()
}

/// What main's DM names its Watch's row.
pub(crate) const WATCH_TITLE: &str = "Watching the sessions outside your channels";

/// The Watch of `main`, a main conversation, made the first time: the
/// thread on its own row of main's DM, told what it is by its system
/// prompt. Idempotent, so any replica may make it, however many at once.
pub(crate) async fn keep_watch(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
) -> Result<Conversation> {
    let anchor = watch_anchor(main.id);
    let session = sessions.get_or_create(
        &dm_thread_channel(&anchor),
        &main.key.person,
        &main.key.agent,
    )?;
    let id = session.id.parse().map_err(|_| {
        eyre!(
            "the thread session {} has no id a conversation can take",
            session.id
        )
    })?;
    let watch = bosses.store.ensure_watch(id, main, &anchor).await?;
    super::conversation::mark(sessions, &watch.id.to_string(), &watch.key)?;
    dm::keep_once(sessions, main.id, &anchor_row(&anchor, &watch, WATCH_TITLE))?;
    Ok(watch)
}

/// The id of the row of main's DM the channel for `item` hangs on.
fn anchor_of(main: Uuid, item: Uuid) -> String {
    Uuid::new_v5(&main, format!("channel:{item}").as_bytes()).to_string()
}

/// The channel of `main`, a main conversation, for its top-level work
/// `item`, opened when it has none and reopened when it was closed: the
/// thread on a row of main's DM naming it, the item and its sessions
/// handed to it, its brief its first notice and main told it opened. Each
/// step is idempotent, so a replica that stops half way is finished by the
/// next caller.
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
    let mut child = child_on(bosses, sessions, main, Some(item.id), &anchor).await?;
    if child
        .child
        .as_ref()
        .is_some_and(|c| c.state != ChannelState::Open)
    {
        child = bosses
            .store
            .set_channel_state(child.id, ChannelState::Open)
            .await?
            .ok_or_else(|| eyre!("the channel {} is gone", child.id))?;
    }
    dm::keep_once(
        sessions,
        main.id,
        &anchor_row(&anchor, &child, &format!("#{}", item.title)),
    )?;
    bosses.store.hand(item.id, child.id).await?;
    let items = bosses.store.items(main.id, false).await?;
    let brief = [
        Some(work::read_whole(&items, item)),
        said(sessions, main.id, None, SeedScope::Main)?,
    ];
    begun(bosses, &child, brief).await?;
    tell_main(bosses, &child, Event::Opened, &item.id.to_string(), "").await?;
    Ok(child)
}

/// Opens a channel beside `main` for each open piece of work at the top of
/// its list that main acts on, that a session holds, or holds a part of,
/// and that never had a channel: the work a boss starts a session for gets
/// a channel of its own while the family has room, and work main took back
/// stays with it.
pub(crate) async fn spread(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
) -> Result<()> {
    let items = bosses.store.items(main.id, true).await?;
    let had: Vec<Uuid> = bosses
        .store
        .children(main.id, true)
        .await?
        .iter()
        .filter_map(|c| c.child.as_ref().and_then(|c| c.item))
        .collect();
    let taken_up = |top: &WorkItem| {
        std::iter::once(top)
            .chain(work::under(&items, top.id))
            .any(|i| matches!(i.holder, Holder::Session(_)))
    };
    for top in items
        .iter()
        .filter(|i| i.parent.is_none() && i.held_by.is_none() && !had.contains(&i.id))
        .filter(|i| taken_up(i))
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
    let child = ensured(bosses, sessions, session, main, None, anchor).await?;
    let brief = [
        on_row(sessions, main.id, anchor)?,
        said(sessions, main.id, None, SeedScope::Main)?,
    ];
    begun(bosses, &child, brief).await?;
    Ok(child)
}

/// What the row `anchor` of `main`'s DM says, which a thread on it is
/// about: a question to the person is settled with what they answer there.
fn on_row(sessions: &dyn SessionStore, main: Uuid, anchor: &str) -> Result<Option<String>> {
    Ok(sessions.get(&main.to_string())?.and_then(|dm| {
        dm.messages
            .iter()
            .find(|m| m.id == anchor)
            .map(|m| {
                format!(
                    "This thread is on this row of your DM with the person: “{}”. When it asks them something and they answer here, carry their answer out and settle it with crew.ask_person action settle.",
                    m.content.trim()
                )
            })
    }))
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
    ensured(bosses, sessions, id, main, item, anchor).await
}

/// The child of `main` in `session`, for `item` or the thread on `anchor`,
/// with its session marked as its own boss conversation.
async fn ensured(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    session: Uuid,
    main: &Conversation,
    item: Option<Uuid>,
    anchor: &str,
) -> Result<Conversation> {
    let child = bosses
        .store
        .ensure_child(session, main, item, anchor)
        .await?;
    super::conversation::mark(sessions, &session.to_string(), &child.key)?;
    Ok(child)
}

/// Tells the person's Desks, on every replica, that `c`, a child, begins a
/// turn on `batch` they didn't start there: none of it is their words.
pub(crate) async fn turning(c: &Conversation, batch: &[Notice]) {
    let (Some(anchor), Some(push)) = (c.anchor(), crate::session_push::installed()) else {
        return;
    };
    if batch.iter().any(|n| n.notice.kind == NoticeKind::Person) {
        return;
    }
    push.channel_turning(&c.key.person, &c.key.agent, &dm_thread_channel(anchor))
        .await;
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
                digest: None,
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
    Blocked => "blocked",
    Followed => "followed",
    Notes => "notes",
});

/// What a child tells main of itself: that it opened for a piece of work,
/// asked the person something only they can decide, told them of a problem
/// or of work finished, closed its work, keeps failing, says something with
/// `crew.channel tell` that main must act on, or notes for it that it need
/// not act on now, gave its work back with channels off, was written
/// to by the person meanwhile, or heard a session's turn that is blocked or
/// that the person follows. Only what main must act on wakes it;
/// the rest waits for its next round, beside the situation board
/// ([`super::board`]).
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
            Self::Notes => "notes for you",
            Self::Off => "paused with channels off",
            Self::Wrote => {
                "was written to by the person while channels are off; answer them here in main"
            }
            Self::Blocked => "has a session blocked",
            Self::Followed => "has news the person asked to hear",
        };
        let shown = match self {
            Self::Says | Self::Notes | Self::Wrote => work::clip(text, SAYS_SHOWN),
            _ => work::clip(text.lines().next().unwrap_or_default(), LINE_SHOWN),
        };
        let quoted = quoted_own(&shown, name);
        format!("{name}, beside you, {says}: {quoted}")
    }

    fn weight(self) -> Weight {
        match self {
            Self::Opened | Self::Told | Self::Notes => Weight::Routine,
            Self::Needs
            | Self::Closed
            | Self::Failing
            | Self::Says
            | Self::Off
            | Self::Wrote
            | Self::Blocked
            | Self::Followed => Weight::Important,
        }
    }

    /// Whether it waits main's settling time for others like it, so a
    /// burst of them is one round of main's.
    pub(crate) fn settles(self) -> bool {
        matches!(
            self,
            Self::Failing | Self::Closed | Self::Says | Self::Blocked | Self::Followed
        )
    }
}

/// What the dedupes of the pending `channel` notices no sweep wakes main for
/// are like, in SQL's `LIKE`: those of the routine events, a channel's
/// opening, what it told the person already and its notes, which wait for
/// main's next turn.
pub(crate) fn unwoken() -> Vec<String> {
    Event::TEXTS
        .iter()
        .filter_map(|text| Event::parse(text).ok())
        .filter(|event| event.weight() == Weight::Routine)
        .map(|event| format!("channel:%:{}:%", event.as_str()))
        .collect()
}

/// Whether `notice`, pending, owes its conversation a round: all but a
/// child's routine word to main ([`unwoken`]), which waits for the next.
pub(crate) fn wakes(notice: &NewNotice) -> bool {
    notice.kind != NoticeKind::Channel || weight(&notice.dedupe) == Weight::Important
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
/// shows, when `child` is a channel or Watch, woken for it when it is
/// important. A thread, the person's own place, tells main nothing.
pub(crate) async fn tell_main(
    bosses: &Bosses,
    child: &Conversation,
    event: Event,
    key: &str,
    text: &str,
) -> Result<()> {
    tell_main_as(bosses, child, event, key, |name| event.told(name, text)).await
}

/// [`tell_main`], main told what `told` says of `child` by its name.
pub(crate) async fn tell_main_as(
    bosses: &Bosses,
    child: &Conversation,
    event: Event,
    key: &str,
    told: impl FnOnce(&str) -> String,
) -> Result<()> {
    let store = bosses.store.as_ref();
    let Some(notice) = word_to_main(store, child, event, key, told).await? else {
        return Ok(());
    };
    if store.record(&notice).await?.is_some() && event.weight() == Weight::Important {
        bosses.bus.kick(notice.conversation).await;
    }
    Ok(())
}

/// What [`tell_main_as`] records for `child`'s main; none for a thread.
async fn word_to_main(
    store: &dyn BossStore,
    child: &Conversation,
    event: Event,
    key: &str,
    told: impl FnOnce(&str) -> String,
) -> Result<Option<NewNotice>> {
    if child.child.as_ref().is_none_or(Child::is_thread) {
        return Ok(None);
    }
    let name = named(store, child).await?;
    Ok(Some(NewNotice {
        conversation: child.root(),
        kind: NoticeKind::Channel,
        source: "hub".into(),
        about: Some(about(child.id)),
        dedupe: format!("channel:{}:{}:{key}", child.id, event.as_str()),
        text: told(&name),
        at: store.now().await?,
        digest: None,
    }))
}

/// Closes `child` of the boss `agent` to `to`, done or archived, as the
/// person said: never refused for what is in it, all of which goes to main
/// in the same step ([`BossStore::close_for_person`]). What was answered
/// there already is told apart first, as far as `crew`'s Desk can say:
/// where it can't, main is asked it too.
pub(crate) async fn closed_by_person(
    crew: Option<&CrewHub>,
    bosses: &Bosses,
    agent: &str,
    child: &Conversation,
    to: ChannelState,
) -> Result<()> {
    let store = bosses.store.as_ref();
    let settled = match crew {
        Some(crew) => notices::settled_in(crew, store, agent, child.id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(conversation = %child.id, error = %format!("{e:#}"), "the questions in a channel being closed couldn't be read: main is asked them all");
                Vec::new()
            }),
        None => Vec::new(),
    };
    let key = store.now().await?.timestamp_millis().to_string();
    let said = format!("The person marked it {}.", to.as_str());
    let how = PersonCloses {
        to,
        settled,
        told: word_to_main(store, child, Event::Closed, &key, |name| {
            Event::Closed.told(name, &said)
        })
        .await?,
    };
    store.close_for_person(child.id, &how).await?;
    // For all it was given: told, asked or left with work.
    bosses.bus.kick(child.root()).await;
    Ok(())
}

/// Marks done each open channel of `c`'s whose work is closed, its work
/// and sessions handed back to main: `c`'s own when it is one, main told;
/// else each of `c`'s, closed by main itself.
pub(crate) async fn settle(bosses: &Bosses, c: &Conversation) -> Result<()> {
    let store = bosses.store.as_ref();
    let family = match c.child {
        // As it is now: the person's words may have opened it, or they
        // closed it, since `c` was read.
        Some(_) => store.conversation(c.id).await?.into_iter().collect(),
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
        // The rest it still acts on goes back with it.
        if store.close(child.id).await?.is_some() {
            continue;
        }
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

/// `main`'s children, the archived too when `archived`, a line each: its
/// name, conversation, work and where it stands, waiting on the person
/// while one of its asks `needs` says is open. `None` when it has none.
pub(crate) async fn listed<F, Fut>(
    store: &dyn BossStore,
    main: Uuid,
    archived: bool,
    needs: F,
) -> Result<Option<String>>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let children = store.children(main, archived).await?;
    let mut lines = Vec::with_capacity(children.len());
    for c in &children {
        let tally = store.tally(c.id).await?;
        let state = c.child.as_ref().map(|c| c.state);
        let asks = match state {
            Some(ChannelState::Open) => open_asks(store, c, &needs).await?,
            _ => 0,
        };
        let stands = match (state, c.pause.as_ref()) {
            (Some(ChannelState::Archived), _) => "archived".to_string(),
            (Some(ChannelState::Done), _) => "done".into(),
            (_, Some(p)) => format!("paused ({})", p.why.as_str()),
            _ if tally.given > 0 => "working".into(),
            _ if asks > 0 => "waiting on the person".into(),
            _ if tally.pending > 0 => format!("{} new for it", tally.pending),
            _ => "idle".into(),
        };
        let asked = match asks {
            0 => String::new(),
            1 => "; 1 ask of the person open".into(),
            n => format!("; {n} asks of the person open"),
        };
        let work = match c.child.as_ref().and_then(|c| c.item) {
            Some(item) => format!(", item {}", work::handle(item)),
            None => String::new(),
        };
        lines.push(format!(
            "- {} (channel {}{work}): {stands}{asked}",
            named(store, c).await?,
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

/// How many of the asks `c` made of the person `needs` says are open.
pub(super) async fn open_asks<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    needs: &F,
) -> Result<usize>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut open = 0;
    for charge in store.charges_of(c.id).await? {
        if let Some(item) = charge.session.strip_prefix(ASK) {
            open += usize::from(needs(format!("item:{item}")).await);
        }
    }
    Ok(open)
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
pub(super) async fn named(store: &dyn BossStore, c: &Conversation) -> Result<String> {
    let Some(child) = &c.child else {
        return Ok("main".into());
    };
    Ok(match child.item {
        Some(item) => store
            .item(item)
            .await?
            .map_or_else(|| "a channel".into(), |i| format!("#{}", i.title)),
        None if child.watch => WATCH_NAME.into(),
        None => "a thread of your DM".into(),
    })
}

/// How a boss names its family's Watch.
pub(crate) const WATCH_NAME: &str = "Watch";

/// Which of its boss's turns a turn of `c` is, as what it sends names it:
/// main, a work channel by its work's title, or a thread of the DM.
pub(crate) async fn turn_of(store: &dyn BossStore, c: &Conversation) -> Result<Turn> {
    let Some(child) = &c.child else {
        return Ok(Turn::Main);
    };
    Ok(match child.item {
        Some(item) => Turn::Channel {
            title: store
                .item(item)
                .await?
                .map_or_else(|| "a piece of work".into(), |i| i.title),
        },
        None => Turn::Thread,
    })
}

/// What a channel refused for what another acts on is told to do instead.
const ASK_MAIN: &str =
    "tell main with crew.channel tell and wake: true, so it can hand it to you or tell the one acting on it.";
/// What a thread refused so is told to do instead: it tells main nothing.
const ASK_THERE: &str = "tell the person it is in hand there.";

/// What the child `c`, refused what another acts on, does instead.
fn instead(c: &Conversation) -> &'static str {
    match c.child.as_ref().is_some_and(Child::is_thread) {
        true => ASK_THERE,
        false => ASK_MAIN,
    }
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
                "Not changed: {holder} acts on “{}”; {}",
                item.title,
                instead(c)
            )))
        }
    }
}

/// Why `c` may not act on the crew session `session`: another of its
/// family is charged with it, or main is, having no charge on it. Main
/// acts on any, and Watch on any no channel is charged with.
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
    let watches = c.child.as_ref().is_some_and(|k| k.watch) && holder == c.root();
    match holder == c.id || watches {
        true => Ok(None),
        false => Ok(Some(format!(
            "Not done: {} acts on that session; {}",
            name_of(store, holder).await?,
            instead(c)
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

/// The row of main's DM the child `child` hangs on, its id `anchor`,
/// saying `text`.
fn anchor_row(anchor: &str, child: &Conversation, text: &str) -> SessionMessage {
    let text = text.to_string();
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
    if child.watch {
        return Ok(format!("{boss}\n\n{}", super::prompt::WATCH));
    }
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
    format!("You are {place}; your main conversation and the person's other channels go on at the same time. What spans other work belongs to main: tell it with crew.channel tell, waking it (wake: true) only when it must act on it now.")
}

mod moving;
mod pointer;
mod switch;
#[cfg(test)]
mod tests;
mod tool;

pub(crate) use moving::{moved, KEEP, MOVE};
pub(crate) use pointer::{point, pointed, roundup_lines, Said};
pub(crate) use switch::{switched, OFF};
pub(crate) use tool::{ChannelTool, NAME};
pub(crate) use workforce_desk::open_item::{move_card_key, move_card_of};
