//! A conversation beside the person's main one with their boss (DW-927): a
//! helper, the Watch, or, until they were retired (DW-1231 §3.5), a channel
//! for one piece of work or a thread of main's DM. Each is a child
//! conversation with its own turns, inbox and transcript, so none of them
//! waits on another; its Desk view is the thread on a row of main's DM.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{
    dm_thread_channel, DeliveryKind, DeskMark, Weight, CONTEXT_LINES,
};
use workforce_common::oversight::Oversight;
use workforce_common::session::{estimate_tokens, MessageRole, SessionMessage, SessionStore};
use workforce_core::text_enum;
use workforce_desk::crew::Turn;

use super::inbox::{lane, lane_of, Lane};
use super::notices::quoted_own;
use super::store::{
    BossStore, ChannelState, Child, Conversation, NewNotice, Notice, NoticeKind, PauseWhy, WorkItem,
};
use super::work::asks;
use super::{notices, work, Bosses};
use crate::conversation_seed::{render, SeedLine, SeedScope};

/// The feature Desks before helpers read as a boss's threads running turns
/// of their own, and its listing of them (`/channels`) as theirs to show:
/// offered still, for those Desks, though no work channel opens any more
/// (DW-1231 §4.3).
pub(crate) const FEATURE: &str = "boss.work_channels";

/// The feature Desks before helpers read as a boss's child resumed alone
/// on its `/channels` route.
pub(crate) const RESUME_FEATURE: &str = "boss.channel_resume";

/// Whether `c` keeps a Watch beside it (DW-1302 §3.2): it is its person's
/// own main conversation, whatever their `channels` setting or their Desk.
pub(crate) fn keeps_watch(c: &Conversation) -> bool {
    c.child.is_none() && c.key.family() == super::BossKey::MAIN
}

/// What a channel or thread of main's DM is answered with, retired
/// (DW-1231 §3.5): its words reach main, and longer work gets a helper.
pub(crate) const RETIRED: &str = "channels are retired; start a helper with crew.helper";

/// What the notices a retired child left undone are left as.
const RETIRED_NOTE: &str = "its channel was retired";

/// Retires `main`'s channels and the plain threads of its DM
/// ([`BossStore::retire`]): what they acted on main's again, what was left
/// for them told to main, what they were asked and left unanswered asked of
/// main ([`settled`]), and main told once of the open work that came back,
/// what the person stopped apart and left waiting on them.
/// Any replica may call it, however often and however many at once: each
/// child is retired by one call. The children retired now.
pub(crate) async fn retire(bosses: &Bosses, main: Uuid) -> Result<Vec<Conversation>> {
    let store = bosses.store.as_ref();
    let at = store.now().await?;
    let lapsed = claims_lapsed(bosses, at);
    if !store.retire_due(main, lapsed).await? {
        return Ok(Vec::new());
    }
    let beside: Vec<Conversation> = store
        .children(main, true)
        .await?
        .into_iter()
        .filter(|c| c.child.as_ref().is_some_and(|k| !k.helper && !k.watch))
        .collect();
    let settled = settled(bosses, &beside).await;
    let items = store.items(main, false).await?;
    let told = |child: &Conversation, left: &Notice| {
        let item = child
            .child
            .as_ref()
            .and_then(|k| k.item.or(k.retired_item))
            .and_then(|id| items.iter().find(|i| i.id == id));
        left_told(child, &named_by(child, item), false, at, left)
    };
    let back = |carried: &[WorkItem], stopped: &[WorkItem]| came_back(main, carried, stopped, at);
    let retired = store
        .retire(main, RETIRED_NOTE, &settled, lapsed, &told, &back)
        .await?;
    if !retired.is_empty() {
        tracing::info!(%main, retired = retired.len(), "a main conversation's channels were retired");
        bosses.bus.kick(main).await;
    }
    Ok(retired)
}

/// Before when, at `now`, a replica's claim on a question of `bosses`' to
/// give the person lapsed ([`notices::claims_lapsed`]).
pub(crate) fn claims_lapsed(bosses: &Bosses, now: DateTime<Utc>) -> DateTime<Utc> {
    notices::claims_lapsed(crate::desk_crew::for_bosses(&bosses.store).as_deref(), now)
}

/// The seqs of the questions `children` were asked that their boss's Desk
/// here knows are answered ([`notices::settled_in`]): none where it can't
/// say, so their main is asked those.
pub(crate) async fn settled(bosses: &Bosses, children: &[Conversation]) -> Vec<i64> {
    let Some(crew) = crate::desk_crew::for_bosses(&bosses.store) else {
        return Vec::new();
    };
    let (crew, store) = (crew.as_ref(), bosses.store.as_ref());
    futures::future::join_all(children.iter().map(|c| async move {
        notices::settled_in(crew, store, &c.key.agent, c.id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the questions of a conversation being closed couldn't be read: main is asked them all");
                Vec::new()
            })
    }))
    .await
    .into_iter()
    .flatten()
    .collect()
}

/// What tells `main` of the open work its retired channels held, back with
/// it now, at `at`: `carried`, to carry on, and `stopped`, which the person
/// stopped in its channel and is left waiting on them, apart. Once for that
/// work; `None` when none came.
fn came_back(
    main: Uuid,
    carried: &[WorkItem],
    stopped: &[WorkItem],
    at: DateTime<Utc>,
) -> Option<NewNotice> {
    let mut ids: Vec<String> = carried
        .iter()
        .chain(stopped)
        .map(|i| i.id.to_string())
        .collect();
    ids.sort();
    let listed = |said: &str, items: &[WorkItem]| {
        (!items.is_empty()).then(|| {
            std::iter::once(said.to_string())
                .chain(
                    items
                        .iter()
                        .map(|i| format!("- {}: “{}”", work::handle(i.id), i.title)),
                )
                .collect::<Vec<_>>()
                .join("\n")
        })
    };
    let text: Vec<String> = [
        listed(CAME_BACK_SAID, carried),
        listed(STOPPED_SAID, stopped),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!text.is_empty()).then(|| NewNotice {
        conversation: main,
        kind: NoticeKind::Channel,
        source: "hub".into(),
        about: None,
        dedupe: format!(
            "{CAME_BACK}{}",
            Uuid::new_v5(&main, ids.join(",").as_bytes())
        ),
        text: text.join("\n\n"),
        at,
        digest: None,
    })
}

/// What [`came_back`]'s notice is kept by begins with: no [`Event`]'s, so
/// it wakes main.
const CAME_BACK: &str = "channels-retired:";

/// What [`came_back`]'s notice tells main, before the work.
const CAME_BACK_SAID: &str = "Work channels are retired, so the work they held is yours again in main, with the sessions on it. Close what is done with crew.work, and carry on the rest:";

/// What [`came_back`]'s notice tells main, before the work the person
/// stopped in its channel.
const STOPPED_SAID: &str = "The person stopped this work in its channel, so it is yours again in main but left waiting on them: don't carry it on until they say to go on.";

/// How long a done child with no ticket closed stays in its family's list
/// before it is archived (DW-927 §12).
pub(crate) const ARCHIVE_AFTER: chrono::Duration = chrono::Duration::days(7);

/// Archives every family's done children whose time is up, as any replica's
/// sweep finds them: how many.
pub(crate) async fn archive(store: &dyn BossStore) -> Result<u64> {
    store.archive_due(store.now().await? - ARCHIVE_AFTER).await
}

/// The rows of `person`'s DM with the boss `agent` whose threads no
/// listing or search of them shows, each with when from: those
/// [`retired`] gives, and those [`inward_rows`] gives, as `sessions` keep
/// their threads, the later of the two where a row is both.
pub(crate) async fn unlisted_rows(
    store: &dyn BossStore,
    sessions: &dyn SessionStore,
    person: &str,
    agent: &str,
) -> Result<HashMap<String, DateTime<Utc>>> {
    let (children, items) = family(store, person, agent).await?;
    Ok(inward(&children, &items, sessions).into_iter().fold(
        retired(&children),
        |mut rows, (row, at)| {
            rows.entry(row)
                .and_modify(|since| *since = (*since).max(at))
                .or_insert(at);
            rows
        },
    ))
}

/// The rows of `person`'s DM with the boss `agent` a child hangs on that
/// point only at Desk's own work ([`anchor_only`]), each with when from:
/// a helper's from when it was made, an old Watch's from its own last row
/// in its thread as `sessions` keep it ([`watch_said`]). Their threads are
/// left out, and the DM shows no row of them, until the person writes in
/// one since.
pub(crate) async fn inward_rows(
    store: &dyn BossStore,
    sessions: &dyn SessionStore,
    person: &str,
    agent: &str,
) -> Result<HashMap<String, DateTime<Utc>>> {
    let (children, items) = family(store, person, agent).await?;
    Ok(inward(&children, &items, sessions))
}

/// [`inward_rows`] of the family's `children`, at work on its `items`.
fn inward(
    children: &[Conversation],
    items: &[WorkItem],
    sessions: &dyn SessionStore,
) -> HashMap<String, DateTime<Utc>> {
    children
        .iter()
        .filter(|child| anchor_only(child, items))
        .filter_map(|child| {
            let since = match child.is_watch() {
                true => watch_said(sessions, child)
                    .map_or(child.created_at, |said| said.max(child.created_at)),
                false => child.created_at,
            };
            Some((child.anchor()?.to_string(), since))
        })
        .collect()
}

/// How many of an old Watch's newest rows [`watch_said`] reads.
const WATCH_SAID_PAGE: usize = 100;

/// When `watch`, a Watch made before Watch hung on no row of the DM, last
/// answered anything in the thread it kept there, of its newest
/// [`WATCH_SAID_PAGE`] rows: its answers there before then were to the
/// person's words, so only theirs after its last are new, for main to
/// answer. Its working notes, which it still writes there, and any row its
/// own turn didn't say are no answer of its; none when the thread can't be
/// read, or its newest rows hold none, which lists more of the person's
/// words, never fewer.
fn watch_said(sessions: &dyn SessionStore, watch: &Conversation) -> Option<DateTime<Utc>> {
    let own = format!("{}:", watch.id);
    sessions
        .read_archive_page(&watch.id.to_string(), None, WATCH_SAID_PAGE)
        .ok()?
        .messages
        .iter()
        .filter(|m| m.role != MessageRole::User)
        .filter(|m| {
            m.desk.as_ref().is_some_and(|d| {
                !d.is_working_note()
                    && d.delivery != Some(DeliveryKind::QuickReply)
                    && d.turn.as_deref().is_some_and(|turn| turn.starts_with(&own))
            })
        })
        .map(|m| m.timestamp)
        .max()
}

/// Every child, closed ones too, of each main conversation of `person`'s
/// with the boss `agent`, and every item of theirs: read once for all the
/// rows a read of their DM leaves out.
pub(crate) async fn family(
    store: &dyn BossStore,
    person: &str,
    agent: &str,
) -> Result<(Vec<Conversation>, Vec<WorkItem>)> {
    let (mut children, mut items) = (Vec::new(), Vec::new());
    for main in store
        .of_person(person)
        .await?
        .iter()
        .filter(|c| c.key.agent == agent && c.child.is_none())
    {
        children.extend(store.children(main.id, true).await?);
        items.extend(store.items(main.id, false).await?);
    }
    Ok((children, items))
}

/// Whether the row of main's DM `child` hangs on points only at Desk's own
/// work, so its thread holds no conversation of the person's (DW-1302
/// §6.2): Watch's, as Watch is Desk's own lane and hangs on no row of the
/// DM (§3.2), though a Watch made before then kept one there; or that of a
/// helper at work on one of main's `items` that is no request of the
/// person's words, nor under one ([`work::asks::words_key`]). A helper on
/// their words, wherever they said them, is theirs.
pub(crate) fn anchor_only(child: &Conversation, items: &[WorkItem]) -> bool {
    let item = |id: Uuid| items.iter().find(|item| item.id == id);
    child.is_watch()
        || child
            .child
            .as_ref()
            .and_then(Child::helps)
            .and_then(item)
            .is_some_and(|helped| {
                !std::iter::successors(Some(helped), |i| i.parent.and_then(item))
                    .take(items.len())
                    .any(|i| work::asks::words_key(i).is_some())
            })
}

/// The rows of the DM whose threads are work channels of the family's
/// `children` ([`family`]) retired with no helper on them since, each with
/// when it was retired: kept, but left out of the DM's threads. A row
/// another child stands on is that child's.
pub(crate) fn retired(children: &[Conversation]) -> HashMap<String, DateTime<Utc>> {
    let (retired, standing): (Vec<&Child>, Vec<&Child>) = children
        .iter()
        .filter_map(|c| c.child.as_ref())
        .partition(|k| k.is_retired_channel());
    let standing: HashSet<&str> = standing.iter().map(|k| k.anchor.as_str()).collect();
    retired
        .iter()
        .filter(|k| !standing.contains(k.anchor.as_str()))
        .filter_map(|k| Some((k.anchor.clone(), k.retired_at?)))
        .collect()
}

/// How many children a family keeps open at once.
pub(crate) const MAX_OPEN: usize = 30;

/// Why a family with [`MAX_OPEN`] children open opens no more.
pub(crate) const FULL: &str = "Thirty conversations are open beside your main one already: stop a helper you no longer need with crew.helper stop first.";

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

/// The claim on the `n`th of the slots the child `c`'s family runs its
/// turns in: its helpers' pool apart from its channels' and threads', so
/// neither starves the other.
pub(crate) fn slot_key(c: &Conversation, n: u32) -> String {
    let root = c.root();
    match c.child.as_ref().is_some_and(|k| k.helper) {
        true => format!("boss-slot:helper:{root}:{n}"),
        false => format!("boss-slot:{root}:{n}"),
    }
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
    }
    Ok(())
}

/// The conversation of `main`'s family that acts on the first of `abouts`
/// one of it acts on, and that about: a session or ask charged to it, or a
/// work item it holds, while it is open. None when main acts on them all.
async fn acting_by<'a>(
    store: &dyn BossStore,
    main: Uuid,
    abouts: &[&'a str],
) -> Result<Option<(Uuid, &'a str)>> {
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
                return Ok(Some((acting, about)));
            }
        }
    }
    Ok(None)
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
/// that acts on what it is about ([`acting_by`]), but the person's words
/// ([`lane`]) are main's when Watch acts on it, unless they answer what
/// Watch asked them; of Watch's lane when none acts on it, for its
/// family's Watch while it watches, unless main has it already; main's
/// own when that can't be read, which is said.
pub(crate) async fn routed(store: &dyn BossStore, notice: NewNotice) -> NewNotice {
    let about = notice.about.clone();
    routed_by(store, notice, about.as_deref().as_slice()).await
}

/// [`routed`], by the first of `abouts` one of the family acts on, rather
/// than by `notice`'s own about alone: the person's doing on a card, whose
/// ask comes before the session it is about.
pub(crate) async fn routed_by(
    store: &dyn BossStore,
    notice: NewNotice,
    abouts: &[&str],
) -> NewNotice {
    match heard_by(store, &notice, abouts).await {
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

/// The conversation of `notice`'s family that hears of it ([`routed_by`]).
async fn heard_by(store: &dyn BossStore, notice: &NewNotice, abouts: &[&str]) -> Result<Uuid> {
    let main = notice.conversation;
    let front = lane_of(notice) == Lane::Front;
    if let Some((acting, about)) = acting_by(store, main, abouts).await? {
        let actor = store.conversation(acting).await?;
        let theirs = !front || about.starts_with(ASK) || !actor.is_some_and(|c| c.is_watch());
        return Ok(if theirs { acting } else { main });
    }
    if front || store.noticed(main, &notice.dedupe).await?.is_some() {
        return Ok(main);
    }
    Ok(watching(store, main).await?.map_or(main, |w| w.id))
}

/// The notice recorded for `main` known by `dedupe`: in main, or in its
/// Watch once handed there ([`BossStore::hand_to_watch`]).
pub(crate) async fn noticed(
    store: &dyn BossStore,
    main: Uuid,
    dedupe: &str,
) -> Result<Option<Notice>> {
    if let Some(notice) = store.noticed(main, dedupe).await? {
        return Ok(Some(notice));
    }
    match watch_of(store, main, true).await? {
        Some(watch) => store.noticed(watch.id, dedupe).await,
        None => Ok(None),
    }
}

/// `main`'s Watch, archived too when `archived`: a family has one at most.
pub(crate) async fn watch_of(
    store: &dyn BossStore,
    main: Uuid,
    archived: bool,
) -> Result<Option<Conversation>> {
    Ok(store
        .children(main, archived)
        .await?
        .into_iter()
        .find(Conversation::is_watch))
}

/// `main`'s Watch while it watches: open, and not paused with its
/// family's channels off.
pub(crate) async fn watching(store: &dyn BossStore, main: Uuid) -> Result<Option<Conversation>> {
    Ok(watch_of(store, main, false).await?.filter(|c| {
        c.is_open_watch() && c.pause.as_ref().is_none_or(|p| p.why != PauseWhy::Channels)
    }))
}

/// The id its Watch's thread is kept by, on no row of main's DM.
fn watch_anchor(main: Uuid) -> String {
    Uuid::new_v5(&main, b"watch").to_string()
}

/// `main`'s Watch, open: made, or opened again, when it has none
/// ([`keep_watch`]).
pub(crate) async fn kept_watch(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
) -> Result<Conversation> {
    let open = watch_of(bosses.store.as_ref(), main.id, false)
        .await?
        .filter(Conversation::is_open_watch);
    match open {
        Some(watch) => Ok(watch),
        None => keep_watch(bosses, sessions, main).await,
    }
}

/// The Watch of `main`, a main conversation, made the first time: a thread
/// of its own that hangs on no row of main's DM, so no list shows it, told
/// what it is by its system prompt. Idempotent, so any replica may make
/// it, however many at once.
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
    Ok(watch)
}

/// Tells the person's Desks, on every replica, that `c`, a child Desk
/// shows, begins a turn on `batch` they didn't start there: none of it is
/// their words. Watch's thread no Desk shows.
pub(crate) async fn turning(c: &Conversation, batch: &[Notice]) {
    if !batch.iter().any(|n| n.notice.kind == NoticeKind::Person) {
        changed(c).await;
    }
}

/// Tells the person's Desks, on every replica, that what `c`, a child Desk
/// shows, stands at moved: its turn ended, so its thread's replies and mark
/// may have. Watch's thread no Desk shows.
pub(crate) async fn changed(c: &Conversation) {
    let shown = c.anchor().filter(|_| !c.is_watch());
    let (Some(anchor), Some(push)) = (shown, crate::session_push::installed()) else {
        return;
    };
    push.channel_turning(&c.key.person, &c.key.agent, &dm_thread_channel(anchor))
        .await;
}

/// `child`'s brief, kept once for `dedupe`, of the parts of `brief` there
/// are, at `at`: `None` when there are none.
pub(crate) fn briefing(
    child: &Conversation,
    dedupe: &str,
    brief: impl IntoIterator<Item = Option<String>>,
    at: DateTime<Utc>,
) -> Option<NewNotice> {
    let brief: Vec<String> = brief.into_iter().flatten().collect();
    (!brief.is_empty()).then(|| NewNotice {
        conversation: child.id,
        kind: NoticeKind::Handed,
        source: "hub".into(),
        about: child
            .child
            .as_ref()
            .and_then(|c| c.item)
            .map(|i| format!("item:{i}")),
        dedupe: dedupe.into(),
        text: brief.join("\n\n"),
        at,
        digest: None,
    })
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
    Answered => "answered",
    Notes => "notes",
    Unheard => "unheard",
});

/// What a child tells main of itself: that it opened for a piece of work,
/// asked the person something only they can decide, told them of a problem
/// or of work finished, closed its work, keeps failing, says something with
/// `crew.channel tell` that main must act on, or notes for it that it need
/// not act on now, gave its work back with channels off, was written to by
/// the person meanwhile, heard a session's turn that is blocked or that the
/// person follows, or, a helper, answered the person's request it was for
/// or ended before it acted on what main told it. Only what main must act
/// on wakes it; the rest waits for its next round, beside the situation
/// board ([`super::board`]).
impl Event {
    /// What main is told of it, the channel being `name`, with what of
    /// `text` it shows, fenced as from whoever said it: all it told main,
    /// else the first line.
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
                "was written to by the person where it can't answer them now (a retired channel, or a helper that ended); answer them here in main"
            }
            Self::Blocked => "has a session blocked",
            Self::Followed => "has news the person asked to hear",
            Self::Answered => "answered the person",
            Self::Unheard => "ended before it acted on what you told it, which is yours again",
        };
        let shown = match self {
            Self::Wrote => text.to_string(),
            Self::Says | Self::Notes | Self::Unheard => work::clip(text, SAYS_SHOWN),
            _ => work::clip(text.lines().next().unwrap_or_default(), LINE_SHOWN),
        };
        let from = match self {
            Self::Wrote => "the person",
            Self::Unheard => "you",
            _ => name,
        };
        format!("{name}, beside you, {says}: {}", quoted_own(&shown, from))
    }

    fn weight(self) -> Weight {
        match self {
            Self::Opened | Self::Told | Self::Notes | Self::Answered => Weight::Routine,
            Self::Needs
            | Self::Closed
            | Self::Failing
            | Self::Says
            | Self::Off
            | Self::Wrote
            | Self::Blocked
            | Self::Followed
            | Self::Unheard => Weight::Important,
        }
    }

    /// Whether it waits its hearer's settling time for others like it, so
    /// a burst of them is one round.
    pub(crate) fn settles(self) -> bool {
        matches!(
            self,
            Self::Failing
                | Self::Closed
                | Self::Says
                | Self::Blocked
                | Self::Followed
                | Self::Notes
                | Self::Answered
        )
    }
}

/// What the dedupes of the pending `channel` notices no sweep wakes their
/// conversation for are like, in SQL's `LIKE`: those of the routine events,
/// a channel's opening, what it told the person already, its notes and a
/// helper's answer, which wait for its next turn.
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

/// The notice key of the person's `answer` to the boss's question `item`,
/// typed in Needs you, which closed it `at`: by a digest, as a form's
/// answers outgrow what a key holds, and by when, as the same answer given
/// again once the item was open again is another.
pub(crate) fn answered_key(item: Uuid, answer: &str, at: Option<DateTime<Utc>>) -> String {
    let how = workforce_desk::needs_you::digest(&serde_json::json!(answer));
    let at = at.unwrap_or_default().timestamp_micros();
    format!("item:{item}:{ANSWERED}:{how}:{at}")
}

/// [`answered_key`], as builds that didn't say when keyed it.
pub(crate) fn answered_key_undated(key: &str) -> &str {
    match answered_at(key) {
        Some(_) => key.rsplit_once(':').map_or(key, |(undated, _)| undated),
        None => key,
    }
}

/// When, in microseconds, the answer an [`answered_key`] is of closed its
/// item: `None` for one of a build that didn't say.
pub(crate) fn answered_at(key: &str) -> Option<i64> {
    key.splitn(5, ':').nth(4)?.parse().ok()
}

/// What an [`answered_key`] has after its item: no other of what the person
/// did to an item is in their words.
const ANSWERED: &str = "answered";

/// Whether `notice` is the person's own words to their boss: said to its
/// conversation, passed on by a child of its, moved to a channel by an
/// earlier build, or their answer to its question ([`answered_key`]).
pub(crate) fn persons_words(notice: &NewNotice) -> bool {
    match notice.kind {
        NoticeKind::Person => true,
        NoticeKind::Channel => {
            let own = own_key(&notice.dedupe);
            event_of(&notice.dedupe) == Some(Event::Wrote)
                && (!own.starts_with("item:") || answered_item(own).is_some())
        }
        NoticeKind::Handed => notice.dedupe.starts_with(MOVED),
        NoticeKind::PersonElsewhere => answered_item(&notice.dedupe).is_some(),
        _ => false,
    }
}

/// The key the person's words of `dedupe` had where they said them: one a
/// child passed to main names that after the child and what it told.
pub(crate) fn own_key(dedupe: &str) -> &str {
    dedupe
        .strip_prefix("channel:")
        .and_then(|rest| rest.splitn(3, ':').nth(2))
        .unwrap_or(dedupe)
}

/// The child whose copy of the person's words in main `dedupe` is of.
pub(crate) fn child_of(dedupe: &str) -> Option<Uuid> {
    let (child, _) = dedupe.strip_prefix("channel:")?.split_once(':')?;
    child.parse().ok()
}

/// The item an [`answered_key`] answers.
pub(crate) fn answered_item(key: &str) -> Option<Uuid> {
    let (item, how) = key.strip_prefix("item:")?.split_once(':')?;
    how.starts_with(ANSWERED).then(|| item.parse().ok())?
}

/// How much a `channel` notice known by `dedupe` matters in main's DM: as
/// the event it tells of does; important when it tells of none.
pub(crate) fn weight(dedupe: &str) -> Weight {
    event_of(dedupe).map_or(Weight::Important, Event::weight)
}

/// Tells `child`'s main `event`, once for `key`, with what of `text` it
/// shows, when `child` is a channel, a helper or Watch, woken for it when
/// it is important. A thread, the person's own place, tells main nothing,
/// and Watch only what is main's lane ([`lane`]): the rest would come back
/// to it.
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
    let back = |k: &Child| k.watch && lane(NoticeKind::Channel, Some(event)) == Lane::Watch;
    if child
        .child
        .as_ref()
        .is_none_or(|k| k.is_thread() || back(k))
    {
        return Ok(());
    }
    let store = bosses.store.as_ref();
    let name = named(store, child).await?;
    let notice = to_main(child, event, key, told(&name), store.now().await?);
    if store.record(&notice).await?.is_some() && event.weight() == Weight::Important {
        bosses.bus.kick(notice.conversation).await;
    }
    Ok(())
}

/// What the notice that tells main the `event` of its child `child`, once
/// for `key`, is known by.
pub(crate) fn told_by(child: Uuid, event: Event, key: &str) -> String {
    format!("channel:{child}:{}:{key}", event.as_str())
}

/// What tells `child`'s main, once for `key`, `text` of its `event`, at `at`.
fn to_main(
    child: &Conversation,
    event: Event,
    key: &str,
    text: String,
    at: DateTime<Utc>,
) -> NewNotice {
    NewNotice {
        conversation: child.root(),
        kind: NoticeKind::Channel,
        source: "hub".into(),
        about: Some(about(child.id)),
        dedupe: told_by(child.id, event, key),
        text,
        at,
        digest: None,
    }
}

/// What tells `child`'s main, once, of each notice it left undone that is
/// news to main, as [`tell_main`] tells it, waking main: the person's words
/// it can't answer now ([`Event::Wrote`]), main's own it never acted on
/// ([`Event::Unheard`]) unless `by_main` (main ended it, so it knows), and
/// the world's news as it came, under the key it came with so main hears
/// it once. It passes on nothing of its own running: its briefs, its
/// carry-ons (main's own come for the work it takes back), its plan
/// limit's, settings' and roundups' lines (main has its own), nor a
/// question already looked past or that a replica claimed to give the
/// person.
pub(crate) async fn left_for_main(
    store: &dyn BossStore,
    child: &Conversation,
    by_main: bool,
) -> Result<impl Fn(&Notice) -> Option<NewNotice> + Send + Sync> {
    let (name, at, child) = (
        named(store, child).await?,
        store.now().await?,
        child.clone(),
    );
    Ok(move |left: &Notice| left_told(&child, &name, by_main, at, left))
}

/// What the person's words in main an earlier build moved to a channel were
/// kept there by, before the row they were moved from.
const MOVED: &str = "moved:";

/// What tells main the person's words `text`, kept by `dedupe`, which the
/// child `to`, named `name`, can't answer now: with the ask of them, which
/// main's answer must name, as they weren't written to it.
fn wrote(to: Uuid, name: &str, dedupe: &str, text: &str) -> String {
    format!(
        "{}\nThis is ask {} on your work list: name it with ask as you tell them your answer.",
        Event::Wrote.told(name, text),
        work::handle(asks::ask_id(to, dedupe))
    )
}

/// Tells `child`'s main the person's words `heard`, said as `text`, which
/// `child` can't answer now, an ask of main's first, so they are owed until
/// they are answered. A thread tells main nothing ([`tell_main`]).
pub(crate) async fn wrote_to_main(
    bosses: &Bosses,
    child: &Conversation,
    heard: &NewNotice,
    text: &str,
) -> Result<()> {
    if child.child.as_ref().is_none_or(Child::is_thread) {
        return Ok(());
    }
    let store = bosses.store.as_ref();
    // Masked as a notice of them is kept, as the ask is made of one.
    let kept = NewNotice {
        text: workforce_common::financial::masked_text(&heard.text),
        ..heard.clone()
    };
    if let Some(ask) = asks::asked(child.id, child.root(), &kept, store.now().await?) {
        store.add_item(&ask).await?;
    }
    let told = |name: &str| wrote(child.id, name, &heard.dedupe, text);
    tell_main_as(bosses, child, Event::Wrote, &heard.dedupe, told).await
}

/// What [`left_for_main`] tells `child`'s main of `left`, `child` named
/// `name`, at `at`: the person's words, moved to it from main too, as theirs.
fn left_told(
    child: &Conversation,
    name: &str,
    by_main: bool,
    at: DateTime<Utc>,
    left: &Notice,
) -> Option<NewNotice> {
    let told = |event: Event| {
        let text = event.told(name, &left.notice.text);
        to_main(child, event, &left.notice.dedupe, text, at)
    };
    match left.notice.kind {
        NoticeKind::Person => {
            let key = &left.notice.dedupe;
            let text = wrote(child.id, name, key, &left.notice.text);
            Some(to_main(child, Event::Wrote, key, text, at))
        }
        NoticeKind::PersonElsewhere => Some(told(Event::Wrote)),
        NoticeKind::Handed if left.notice.dedupe.starts_with(MOVED) => Some(told(Event::Wrote)),
        NoticeKind::Handed if super::helpers::from_main(&left.notice) => {
            (!by_main).then(|| told(Event::Unheard))
        }
        NoticeKind::Handed
        | NoticeKind::CarryOn
        | NoticeKind::Limit
        | NoticeKind::Preference
        | NoticeKind::Roundup => None,
        NoticeKind::Asked if left.waited_at.is_some() || left.wait_claimed_at.is_some() => None,
        NoticeKind::TurnEnd
        | NoticeKind::Asked
        | NoticeKind::Request
        | NoticeKind::Failed
        | NoticeKind::Delivery
        | NoticeKind::WatchEnd
        | NoticeKind::Due
        | NoticeKind::Quiet
        | NoticeKind::Plan
        | NoticeKind::Channel
        | NoticeKind::Talk
        | NoticeKind::Draft => Some(NewNotice {
            conversation: child.root(),
            ..left.notice.clone()
        }),
    }
}

/// Marks done each open channel of `c`'s whose work is closed, its work
/// and sessions handed back to main: `c`'s own when it is one, main told;
/// else each of `c`'s, closed by main itself. A helper whose turn was kept
/// hands main every request it closed ([`super::helpers::hands_back`]).
pub(crate) async fn settle(bosses: &Bosses, c: &Conversation) -> Result<()> {
    let store = bosses.store.as_ref();
    if super::helpers::is_helper(c) {
        super::helpers::hands_back(store, c).await?;
    }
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
        let helper = super::helpers::is_helper(&child);
        if helper && c.child.is_none() && store.tally(child.id).await?.given > 0 {
            continue;
        }
        store.hand(*item, child.root()).await?;
        if helper {
            super::helpers::closed(bosses, &child, &closed).await?;
            continue;
        }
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
    let item = match c.child.as_ref().and_then(|k| k.item.or(k.retired_item)) {
        Some(item) => store.item(item).await?,
        None => None,
    };
    Ok(named_by(c, item.as_ref()))
}

/// How a boss names `c`, its work, or the work it was for before it was
/// retired, being `item` when it has one.
fn named_by(c: &Conversation, item: Option<&WorkItem>) -> String {
    let Some(child) = &c.child else {
        return "main".into();
    };
    match (item, child.item.or(child.retired_item)) {
        (Some(item), _) if child.helper => super::helpers::name(item),
        (Some(item), _) => format!("#{}", work::name_of(item)),
        (None, Some(_)) if child.helper => "a helper".into(),
        (None, Some(_)) => "a channel".into(),
        (None, None) if child.watch => WATCH_NAME.into(),
        (None, None) => "a thread of your DM".into(),
    }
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
        Some(_) if child.helper => Turn::Thread,
        Some(item) => Turn::Channel {
            title: store
                .item(item)
                .await?
                .map_or_else(|| "a piece of work".into(), |i| i.title),
        },
        None => Turn::Thread,
    })
}

/// What a channel refused for what another acts on is told to do instead:
/// what it tells main is Watch's lane ([`lane`]).
const ASK_WATCH: &str =
    "tell Watch with crew.channel tell and wake: true, so it sees to it with the one acting on it.";
/// What a thread refused so is told to do instead: it tells main nothing.
const ASK_THERE: &str = "tell the person it is in hand there.";
/// What Watch refused so is told to do instead: it tells main nothing.
const LEAVE_IT: &str = "leave it to them; your board shows how it goes.";

/// What the child `c`, refused what another acts on, does instead.
fn instead(c: &Conversation) -> &'static str {
    match c.child.as_ref() {
        Some(k) if k.is_thread() => ASK_THERE,
        Some(k) if k.watch => LEAVE_IT,
        _ => ASK_WATCH,
    }
}

/// Why `c` may not act on `item`, which another conversation of its family
/// acts on: main acts on anything, and Watch on what main holds.
pub(crate) async fn item_held(
    store: &dyn BossStore,
    c: &Conversation,
    item: &WorkItem,
) -> Result<Option<String>> {
    let watches = c.child.as_ref().is_some_and(|k| k.watch) && item.held_by.is_none();
    match c.child.is_none() || item.held_by == c.holds() || watches {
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
pub(super) fn anchor_row(anchor: &str, child: &Conversation, text: &str) -> SessionMessage {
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
/// `session`, since `since` when given, but the rows `left_out`, as a block
/// headed as `scope` says: what a child is briefed with of main, and what
/// `crew.channel read` gives.
pub(crate) fn said(
    sessions: &dyn SessionStore,
    session: Uuid,
    since: Option<DateTime<Utc>>,
    scope: SeedScope,
    left_out: impl Fn(&SessionMessage) -> bool,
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
        .filter(|m| !left_out(m))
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
/// boss's own, for main that it is the person's front, hearing only them
/// when it keeps a Watch, and for a child what it is.
pub(crate) async fn system(
    store: &dyn BossStore,
    o: &Oversight,
    c: &Conversation,
) -> Result<String> {
    let boss = super::prompt::system(o);
    let Some(child) = &c.child else {
        let heard = match keeps_watch(c) {
            true => super::prompt::HEARS_THE_PERSON,
            false => super::prompt::NOTICES,
        };
        return Ok(format!("{boss}\n\n{} {heard}", super::prompt::FRONT));
    };
    if child.watch {
        return Ok(format!("{boss}\n\n{}", super::prompt::watch()));
    }
    if let Some(ask) = child.helps() {
        return Ok(format!(
            "{boss}\n\n{}",
            super::prompt::helper(&work::handle(ask))
        ));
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
    format!("You are {place}; your main conversation and the person's other threads go on at the same time. What spans other work belongs to main: tell it with crew.channel tell, waking it (wake: true) only when it must act on it now.")
}

/// A channel of `main`'s for `item`, as builds before channels were
/// retired opened one: the thread on its own row of main's DM, the item
/// and its sessions handed to it.
#[cfg(test)]
pub(crate) async fn legacy(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    item: Option<&WorkItem>,
    anchor: &str,
) -> Conversation {
    let session = sessions
        .get_or_create(
            &dm_thread_channel(anchor),
            &main.key.person,
            &main.key.agent,
        )
        .unwrap();
    let child = bosses
        .store
        .ensure_child(
            session.id.parse().unwrap(),
            main,
            item.map(|i| i.id),
            anchor,
        )
        .await
        .unwrap();
    super::conversation::mark(sessions, &session.id, &child.key).unwrap();
    let text = item.map_or_else(String::new, |i| format!("#{}", i.title));
    super::dm::keep_once(sessions, main.id, &anchor_row(anchor, &child, &text)).unwrap();
    if let Some(item) = item {
        assert!(bosses.store.hand(item.id, child.id).await.unwrap());
    }
    child
}

mod moving;
mod pointer;
mod switch;
#[cfg(test)]
pub(crate) mod tests;
mod tool;

pub(crate) use pointer::{point, pointed, roundup_lines, Said};
pub(crate) use switch::kept_up;
pub(crate) use tool::{ChannelTool, NAME};
pub(crate) use workforce_desk::open_item::move_card_of;
