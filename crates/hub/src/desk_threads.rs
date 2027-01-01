//! The threads on messages of a person's DM with an agent, as Desk's
//! Threads view lists them: newest reply first, a page at a time, each with
//! its name, its latest reply and what of it the person hasn't read; on a
//! boss's main conversation, what each waits on too.
//!
//! A thread is its channel (`desk:thread:<parent>`), read through its whole
//! chain, so a thread rolled over into a successor is listed once, and the
//! answers to its parent the DM holds ([`DeskMark::answers`]): a helper
//! tells the person there, under the message its thread is on. The
//! threads are searched through the archive's full-text index, every agent
//! of the person's at once.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, SubsecRound, Utc};
use uuid::Uuid;
use workforce_common::channels::desk::{dm_thread_channel, DeskMark, ReadPoint, DESK_CHANNEL};
use workforce_common::session::{
    MessageRole, Session, SessionStore, ThreadHit, ThreadHitCursor, ThreadSearch,
};
use workforce_desk::conversations::{
    PAGE_MAX, SNIPPET_CHARS, THREAD_LINE_CHARS, THREAD_NAME_CHARS,
};
use workforce_desk::crew::clip;
use workforce_desk::model::SessionState;
use workforce_desk::needs_you::{NeedsItem, NeedsState};
use workforce_desk::rooms::{MATCH_END, MATCH_START};
use workforce_desk::{
    ConversationError, Cursor, FoundThread, FoundThreads, MatchKind, Page, Said, Snippet, Speaker,
    Thread, ThreadMark, ThreadMatch, ThreadOrigin, Threads, ThreadsPage, ThreadsSearch,
};

use crate::boss::store::{ChannelState, Child, Conversation, Holder, Tally, WorkItem};
use crate::desk_crew::CrewHub;
use crate::gateway::GatewayState;

pub(crate) mod summary;

use summary::{Due, Held};

/// Whose threads a listing reads, and where: the person's, with the agent
/// `speaker`, in its `store`, unread after `floor` on a hub that keeps read
/// points, but for the threads on `retired` rows
/// ([`crate::boss::channels::unlisted_rows`]) the person hasn't written in
/// since.
pub(crate) struct Reading<'a> {
    pub store: &'a dyn SessionStore,
    pub speaker: &'a Speaker,
    pub owner: &'a str,
    pub floor: Option<DateTime<Utc>>,
    pub retired: HashMap<String, DateTime<Utc>>,
}

/// A thread's channel and its newest session: the one a turn runs in, when
/// anything last changed in it, and its summary, if one was claimed in any
/// of its sessions.
struct Head {
    channel: String,
    session: String,
    updated_at: DateTime<Utc>,
    summary: Option<Held>,
}

/// What an agent told the person in their DM in answer to a message there,
/// by the message each answers, oldest first, as the DM shows them; and how
/// far the person has read the DM, where that is known.
#[derive(Default)]
struct Answers {
    by_row: HashMap<String, Vec<Said>>,
    read: Option<ReadPoint>,
}

impl Answers {
    /// Those in `owner`'s DM `dm` with the agent `speaker` in `store`, in
    /// one read of it.
    fn of(
        store: &dyn SessionStore,
        speaker: &Speaker,
        owner: &str,
        dm: &Session,
    ) -> eyre::Result<Self> {
        let mut by_row: HashMap<String, Vec<Said>> = HashMap::new();
        for entry in store.desk_answers(owner)? {
            let Some(row) = entry.desk.as_ref().and_then(DeskMark::answers) else {
                continue;
            };
            let shown = crate::desk_conversations::shown_text(&entry, speaker, dm)
                .map(|(said, text)| Said { text, ..said })
                .filter(Said::is_conversation);
            if let Some(said) = shown {
                by_row.entry(row.to_string()).or_default().push(said);
            }
        }
        Ok(Self { by_row, read: None })
    }

    /// The answers to `row`.
    fn to(&self, row: &str) -> &[Said] {
        self.by_row.get(row).map(Vec::as_slice).unwrap_or_default()
    }
}

/// `point`, where the person has read the thread on `channel` through, moved
/// on to the newest answer the DM holds to its parent, once it has reached
/// the thread's own newest message. A Desk shows those answers among the
/// thread's replies, but reads the thread through its own newest message,
/// which may come before them.
pub(crate) fn read_through(
    store: &dyn SessionStore,
    speaker: &Speaker,
    owner: &str,
    channel: &str,
    point: &ReadPoint,
) -> eyre::Result<Option<ReadPoint>> {
    let Some(parent) = workforce_core::desk::dm_thread_parent(channel) else {
        return Ok(None);
    };
    let own = crate::desk_conversations::page(store, speaker, owner, channel, Cursor::Newest, 1)
        .map_err(|e| eyre::eyre!("{e}"))?;
    if own
        .messages
        .last()
        .is_some_and(|m| m.at.trunc_subsecs(6) > point.at)
    {
        return Ok(None);
    }
    let Some(dm) = store.find(DESK_CHANNEL, owner)? else {
        return Ok(None);
    };
    let answers = Answers::of(store, speaker, owner, &dm)?;
    Ok(answers
        .to(parent)
        .last()
        .filter(|m| m.at > point.at)
        .map(|m| ReadPoint {
            at: m.at,
            message: Some(m.id.clone()),
        }))
}

/// The page `page` of the threads on messages of the person's DM that hold
/// a conversation between the person and the agent (DW-1302 §6.2), those
/// [`left_retired`](crate::desk_conversations::left_retired) on no page and
/// in no count: a thread of working notes or notices alone, or of nothing
/// yet, is none, whatever stands on its parent, but for one whose parent
/// the DM holds an answer to. Each says whether the agent
/// answers in it now (`running`, by its session). With them, the summaries
/// due for those of the page, newest first.
pub(crate) fn listed(
    r: &Reading<'_>,
    page: &ThreadsPage,
    running: impl Fn(&str) -> bool,
) -> Result<(Threads, Vec<Due>), ConversationError> {
    let internal = |e: eyre::Report| ConversationError::Internal(format!("{e:#}"));
    let Some(dm) = r.store.find(DESK_CHANNEL, r.owner).map_err(internal)? else {
        return Ok((Threads::default(), Vec::new()));
    };
    let mut heads = heads(r.store, r.owner)
        .map_err(internal)?
        .into_iter()
        .map(|head| {
            crate::desk_conversations::left_retired(
                r.store,
                &r.retired,
                &head.channel,
                &head.session,
                head.updated_at,
            )
            .map(|left| (!left).then_some(head))
        })
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, _>>()?;
    let mut answers = match heads.is_empty() {
        true => Answers::default(),
        false => Answers::of(r.store, r.speaker, r.owner, &dm).map_err(internal)?,
    };
    if r.floor.is_some() && !answers.by_row.is_empty() {
        answers.read = r.store.desk_read(r.owner, DESK_CHANNEL).unwrap_or_else(|e| {
            tracing::warn!(error = %format!("{e:#}"), "reading a DM's read point for its threads failed");
            None
        });
    }
    // An answer in the DM changes its thread, not the thread's session.
    for head in &mut heads {
        let answered = workforce_core::desk::dm_thread_parent(&head.channel)
            .and_then(|parent| answers.to(parent).last());
        if let Some(last) = answered {
            head.updated_at = head.updated_at.max(last.at);
        }
    }
    heads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let mut kept: HashMap<String, (String, Option<Held>)> = HashMap::new();
    let mut listed = walk(heads, page, |head| {
        let parent = workforce_core::desk::dm_thread_parent(&head.channel).unwrap_or_default();
        match crate::desk_conversations::parent_in_dm(r.store, &dm.id, r.owner, parent)
            .map_err(internal)?
        {
            true => Ok(thread(
                r,
                &head,
                parent,
                answers.to(parent),
                answers.read.as_ref(),
                running(&head.session),
            )?
            .inspect(|_| {
                kept.insert(
                    parent.to_string(),
                    (head.session.clone(), head.summary.clone()),
                );
            })),
            false => Ok(None),
        }
    })?;
    let mut due = Vec::new();
    let now = Utc::now();
    for t in &mut listed.threads {
        let shown = parent_of(r.store, &dm, &t.parent).map_err(internal)?;
        let text = shown.as_ref().map(|p| p.text.as_str());
        t.name = text.and_then(name_of);
        t.line = text
            .and_then(first_line)
            .map(|line| clip(line, THREAD_LINE_CHARS));
        let Some((session, held)) = kept.get(&t.parent) else {
            continue;
        };
        t.summary = held
            .as_ref()
            .and_then(|h| h.kept.text())
            .map(str::to_string);
        due.extend(
            shown
                .as_ref()
                .and_then(|shown| Due::of(session, &t.parent, shown, held.as_ref(), now)),
        );
    }
    Ok((listed, due))
}

/// A thread's parent as the DM shows it, and whether the agent wrote it in
/// a DM that read a person's private connector
/// ([`Session::read_personal`]).
pub(crate) struct Parent {
    text: String,
    private: bool,
}

/// The parent `parent`, a message of the DM `dm`.
fn parent_of(store: &dyn SessionStore, dm: &Session, parent: &str) -> eyre::Result<Option<Parent>> {
    Ok(
        crate::desk_surface::message_in_chain(store, &dm.id, parent)?.map(|(_, entry)| Parent {
            private: entry.role == MessageRole::Assistant && dm.read_personal(),
            text: crate::desk_surface::shown(&entry.content),
        }),
    )
}

/// The first line of `text` with words on it.
fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// The name of a thread on a parent saying `text`: its first line with
/// words on it.
fn name_of(text: &str) -> Option<String> {
    first_line(text).map(|line| clip(line, THREAD_NAME_CHARS))
}

/// The name of the thread on `parent`, a message of the DM `dm`, as the DM
/// shows it.
fn parent_named(
    store: &dyn SessionStore,
    dm: &Session,
    parent: &str,
) -> eyre::Result<Option<String>> {
    Ok(parent_of(store, dm, parent)?.and_then(|p| name_of(&p.text)))
}

/// The person's thread channels in `store`, the one changed latest first.
fn heads(store: &dyn SessionStore, owner: &str) -> eyre::Result<Vec<Head>> {
    let mut heads: HashMap<String, Head> = HashMap::new();
    for s in crate::desk_surface::dm_threads(store, owner, 10_000)? {
        let newest = Head {
            channel: s.channel.clone(),
            session: s.id.clone(),
            updated_at: s.updated_at,
            summary: Held::of(&s),
        };
        heads
            .entry(s.channel.clone())
            .and_modify(|h| {
                h.updated_at = h.updated_at.max(s.updated_at);
                h.summary = Held::either(h.summary.take(), Held::of(&s));
                if !s.is_sealed() {
                    h.session = s.id.clone();
                }
            })
            .or_insert(newest);
    }
    let mut heads: Vec<Head> = heads.into_values().collect();
    heads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(heads)
}

/// The page `page` of the threads `heads` hold, the one changed latest
/// first, each read by `thread`. A thread's last reply is never later than
/// its last change, so the walk stops once no head left can reach the page.
fn walk<E>(
    heads: Vec<Head>,
    page: &ThreadsPage,
    mut thread: impl FnMut(Head) -> Result<Option<Thread>, E>,
) -> Result<Threads, E> {
    let mut found: Vec<Thread> = Vec::new();
    for head in heads {
        if edge(&found, page.limit).is_some_and(|edge| head.updated_at.trunc_subsecs(6) < edge) {
            break;
        }
        found.extend(thread(head)?.filter(|t| page.before.as_ref().is_none_or(|c| c.holds(t))));
    }
    Ok(page.of(found))
}

/// The last reply of the thread just past a page of `limit` among `found`:
/// a thread whose last reply came before it is on no page from here.
fn edge(found: &[Thread], limit: usize) -> Option<DateTime<Utc>> {
    let mut keys: Vec<_> = found.iter().map(Thread::key).collect();
    keys.sort();
    keys.iter().rev().nth(limit).map(|(at, _)| *at)
}

/// The thread on `parent` whose channel is `head`'s, if it is listed: once
/// it holds a message of the conversation ([`Said::is_conversation`]), read
/// back a page at a time past those that hold none, so working notes after
/// an answer never hide it; or once the DM holds one of `answers` to its
/// parent, which are among its replies, read as far as the DM is (`in_dm`).
fn thread(
    r: &Reading<'_>,
    head: &Head,
    parent: &str,
    answers: &[Said],
    in_dm: Option<&ReadPoint>,
    working: bool,
) -> Result<Option<Thread>, ConversationError> {
    let read = |cursor: Cursor<'_>| {
        crate::desk_conversations::page(
            r.store,
            r.speaker,
            r.owner,
            &head.channel,
            cursor,
            PAGE_MAX,
        )
    };
    let conversation = |page: &Page| -> Vec<Said> {
        page.messages
            .iter()
            .filter(|m| m.is_conversation())
            .cloned()
            .collect()
    };
    let older = |page: &Page| {
        page.messages
            .first()
            .filter(|_| page.more)
            .map(|m| m.id.clone())
    };
    let page = read(Cursor::Newest)?;
    let (mut replies, mut before) = (conversation(&page), older(&page));
    while let Some(oldest) = before.take().filter(|_| replies.is_empty()) {
        let earlier = read(Cursor::Before(&oldest))?;
        (replies, before) = (conversation(&earlier), older(&earlier));
    }
    let replies = crate::desk_reads::with_answers(replies, answers);
    let Some(last) = replies.last() else {
        return Ok(None);
    };
    let authors = replies.iter().fold(Vec::new(), |mut authors, m| {
        if !authors.contains(&m.from) {
            authors.push(m.from);
        }
        authors
    });
    let unread = r.floor.and_then(|floor| {
        r.store
            .desk_read(r.owner, &head.channel)
            .inspect_err(|e| tracing::warn!(channel = %head.channel, error = %format!("{e:#}"), "reading a thread's read point failed"))
            .ok()
            .map(|point| {
                crate::desk_reads::thread_unread(&page, answers, point.as_ref(), in_dm, floor)
            })
    });
    Ok(Some(Thread {
        parent: parent.to_string(),
        replies: replies.len(),
        last_at: last.at,
        authors,
        working,
        name: None,
        summary: None,
        line: None,
        snippet: Some(Snippet {
            who: last.author.clone(),
            text: clip(&last.text, SNIPPET_CHARS),
            at: last.at,
        }),
        mark: None,
        origin: ThreadOrigin::Dm,
        unread,
    }))
}

/// A person's main conversations with a boss, and what stands on the rows
/// of their DM: the children hanging on them, and the work of each.
pub(crate) struct Family {
    children: Vec<Conversation>,
    items: Vec<WorkItem>,
}

impl Family {
    /// `owner`'s family with the boss `agent` on the hub `state` is, when
    /// `agent` is a boss of theirs here.
    pub(crate) async fn of(
        state: &GatewayState,
        owner: &str,
        agent: &str,
    ) -> eyre::Result<Option<Self>> {
        let Some(bosses) = state.boss.as_ref() else {
            return Ok(None);
        };
        let mains = crate::boss::state::theirs(bosses, owner, agent, None).await?;
        if mains.is_empty() {
            return Ok(None);
        }
        let mut children = Vec::new();
        let mut items = Vec::new();
        for main in &mains {
            children.extend(bosses.store.children(main.id, true).await?);
            items.extend(bosses.store.items(main.id, false).await?);
        }
        Ok(Some(Self { children, items }))
    }

    /// The child hanging on the row `parent`: one standing there before one
    /// retired from it, as a helper that took up a retired row is the row's.
    pub(crate) fn child(&self, parent: &str) -> Option<&Conversation> {
        self.children
            .iter()
            .filter(|c| c.anchor() == Some(parent))
            .min_by_key(|c| c.child.as_ref().is_some_and(Child::is_retired))
    }

    /// The work `child` is for.
    fn item_of(&self, child: &Conversation) -> Option<&WorkItem> {
        self.item(child.child.as_ref()?.item?)
    }

    /// The family's work `id`.
    fn item(&self, id: Uuid) -> Option<&WorkItem> {
        self.items.iter().find(|i| i.id == id)
    }

    /// The work the thread on `parent` is for, or was for before it was
    /// retired.
    fn work_of(&self, parent: &str) -> Option<&WorkItem> {
        let child = self.child(parent)?.child.as_ref()?;
        self.item(child.item.or(child.retired_item)?)
    }

    /// The name of the work the thread on `parent` is for, or was for before
    /// it was retired: its own, else its title.
    fn work_name(&self, parent: &str) -> Option<String> {
        self.work_of(parent)
            .map(|item| clip(&crate::boss::work::name_of(item), THREAD_NAME_CHARS))
    }

    /// Whether the thread on `parent` is named by its work's own name, which
    /// it keeps in place of a summary.
    pub(crate) fn named(&self, parent: &str) -> bool {
        self.work_of(parent).is_some_and(|item| item.name.is_some())
    }

    /// The parents of the threads whose child ([`Self::child`]), or its
    /// work, is done.
    fn finished(&self) -> Vec<String> {
        let mut rows: Vec<String> = self
            .children
            .iter()
            .filter_map(Conversation::anchor)
            .filter(|row| self.child(row).is_some_and(|c| done(c, self.item_of(c))))
            .map(str::to_string)
            .collect();
        rows.sort();
        rows.dedup();
        rows
    }

    /// `threads`, every one on a row of `owner`'s main with the boss
    /// `agent`, with what stands on each: where it lives, the name of its
    /// work, and what it waits on, a Needs you card's own thread too.
    pub(crate) async fn shown(
        &self,
        state: &GatewayState,
        owner: &str,
        agent: &str,
        threads: &mut [Thread],
    ) -> eyre::Result<()> {
        threads
            .iter_mut()
            .for_each(|t| t.origin = ThreadOrigin::Main);
        let Some(bosses) = state.boss.as_ref() else {
            return Ok(());
        };
        let crew = crate::desk_crew::for_state_ref(state);
        let needs = match &crew {
            Some(crew) => needs_of(crew, state, owner, agent).await,
            None => Vec::new(),
        };
        for t in threads {
            let Some(child) = self.child(&t.parent) else {
                t.mark = waits_on_person(&needs, &t.parent, &[]).then_some(ThreadMark::Needs);
                continue;
            };
            let item = self.item_of(child);
            let sessions = item.map_or_else(Vec::new, |item| sessions_of(&self.items, item));
            let states: Vec<SessionState> = crew
                .as_ref()
                .map(|crew| {
                    sessions
                        .iter()
                        .filter_map(|id| crew.desk().view(*id).ok().map(|v| v.state))
                        .collect()
                })
                .unwrap_or_default();
            if bosses.store.slack_thread(child.id).await?.is_some() {
                t.origin = ThreadOrigin::Slack;
            }
            if let Some(name) = self.work_name(&t.parent) {
                t.name = Some(name);
            }
            if self.named(&t.parent) {
                t.summary = None;
            }
            t.mark = mark(
                child,
                item,
                &bosses.store.tally(child.id).await?,
                &states,
                waits_on_person(&needs, &t.parent, &sessions),
            );
        }
        Ok(())
    }
}

/// What waits on `owner` from the boss `agent` in their Needs you list, as
/// `/api/desk/needs-you` lists it, where this hub keeps that list and it is
/// theirs.
async fn needs_of(
    crew: &CrewHub,
    state: &GatewayState,
    owner: &str,
    agent: &str,
) -> Vec<NeedsItem> {
    let theirs = crate::desk_floor::holds_the_hub(
        state.identity_store.as_ref(),
        crate::desk_driver::desk().is_some(),
        Some(owner),
    );
    if !theirs {
        return Vec::new();
    }
    crew.needs_listed()
        .await
        .inspect_err(
            |e| tracing::warn!(error = %e, "reading the Needs you list for a thread's mark failed"),
        )
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n.boss == agent)
        .collect()
}

/// The sessions holding `item` or any piece of it.
fn sessions_of(items: &[WorkItem], item: &WorkItem) -> Vec<Uuid> {
    std::iter::once(item)
        .chain(crate::boss::work::under(items, item.id))
        .filter_map(|i| match i.holder {
            Holder::Session(id) => Some(id),
            _ => None,
        })
        .collect()
}

/// Whether something in `needs` waits on the person about the thread on
/// `parent`: its card is that row, or it is about one of `sessions`.
fn waits_on_person(needs: &[NeedsItem], parent: &str, sessions: &[Uuid]) -> bool {
    needs.iter().any(|n| {
        n.state == NeedsState::Open
            && (n.anchor.as_deref() == Some(parent)
                || n.session.is_some_and(|s| sessions.contains(&s)))
    })
}

/// What the thread on `child`'s row waits on, most pressing first: the
/// person (`needs`), a turn of the child's given or queued or one of its
/// work's sessions at work (`sessions`, their states), the child's pause, or
/// nothing at all once its work, or the child, is done.
fn mark(
    child: &Conversation,
    item: Option<&WorkItem>,
    tally: &Tally,
    sessions: &[SessionState],
    needs: bool,
) -> Option<ThreadMark> {
    let running = tally.given > 0
        || (tally.pending > 0 && child.pause.is_none())
        || sessions.iter().any(|s| s.busy());
    [
        (needs, ThreadMark::Needs),
        (running, ThreadMark::Running),
        (child.pause.is_some(), ThreadMark::Stopped),
        (done(child, item), ThreadMark::Done),
    ]
    .into_iter()
    .find_map(|(on, mark)| on.then_some(mark))
}

/// Whether `child`'s work, `item`, or the child itself is done.
fn done(child: &Conversation, item: Option<&WorkItem>) -> bool {
    item.is_some_and(|i| !i.state.is_open())
        || child
            .child
            .as_ref()
            .is_some_and(|c| c.state != ChannelState::Open)
}

/// An agent whose threads a search reads: who it is, its store, its family
/// when it is a boss of the person's, and the rows whose threads are left
/// out as the listing leaves them ([`retired_left`]).
pub(crate) struct Searched {
    pub speaker: Speaker,
    pub store: Arc<dyn SessionStore>,
    pub family: Option<Family>,
    pub retired: Vec<String>,
}

/// Of the `retired` rows, those whose threads in `owner`'s DM in `store`
/// are left out of the listing
/// ([`left_retired`](crate::desk_conversations::left_retired)), so a
/// search finds none of them either, and those with no thread yet, which
/// the person never wrote in: the DM shows no row of either.
pub(crate) fn retired_left(
    store: &dyn SessionStore,
    owner: &str,
    retired: &HashMap<String, DateTime<Utc>>,
) -> Result<Vec<String>, ConversationError> {
    let internal = |e: eyre::Report| ConversationError::Internal(format!("{e:#}"));
    let mut left = Vec::new();
    for row in retired.keys() {
        let channel = dm_thread_channel(row);
        let Some(head) = store.find(&channel, owner).map_err(internal)? else {
            left.push(row.clone());
            continue;
        };
        if crate::desk_conversations::left_retired(
            store,
            retired,
            &channel,
            &head.id,
            head.updated_at,
        )? {
            left.push(row.clone());
        }
    }
    Ok(left)
}

/// A page of the matches of `search` in `owner`'s threads with each of
/// `agents`, grouped by thread: the threads of every agent placed by their
/// best matches, as each agent's store places its own, so a cursor runs
/// across them all.
pub(crate) fn searched(
    owner: &str,
    agents: &[Searched],
    search: &ThreadsSearch,
) -> Result<FoundThreads, ConversationError> {
    let from = search
        .cursor
        .as_deref()
        .map(str::parse::<ThreadHitCursor>)
        .transpose()
        .map_err(|_| {
            ConversationError::Invalid("cursor names no place in a search of threads".into())
        })?;
    let internal = |e: eyre::Report| ConversationError::Internal(format!("{e:#}"));
    let mut dms = Vec::with_capacity(agents.len());
    let mut found = Vec::new();
    for (n, agent) in agents.iter().enumerate() {
        let asked = ThreadSearch {
            query: search.query.clone(),
            by: search.by,
            thread: search.thread.clone(),
            before: search.before,
            after: search.after,
            left_out: match search.finished {
                true => Vec::new(),
                false => agent
                    .family
                    .as_ref()
                    .map(Family::finished)
                    .unwrap_or_default(),
            }
            .into_iter()
            .chain(agent.retired.iter().cloned())
            .collect(),
            notes: search.notes,
            threads: search.limit,
            from,
        };
        let hits = agent
            .store
            .search_desk_threads(owner, &asked)
            .map_err(|e| ConversationError::Unavailable(format!("{e:#}")))?;
        dms.push(match hits.is_empty() {
            true => None,
            false => agent.store.find(DESK_CHANNEL, owner).map_err(internal)?,
        });
        found.extend(by_thread(hits).map(|hits| (n, hits)));
    }
    found.sort_by(|(_, a), (_, b)| placed(&b[0].best, &a[0].best));
    let more = found.len() > search.limit;
    found.truncate(search.limit);
    let next = found
        .last()
        .filter(|_| more)
        .map(|(_, hits)| hits[0].best.to_string());
    let threads = found
        .into_iter()
        .map(|(n, hits)| shown_thread(owner, &search.query, &agents[n], dms[n].as_ref(), hits))
        .collect::<eyre::Result<Vec<_>>>()
        .map_err(internal)?
        .into_iter()
        .flatten()
        .collect();
    Ok(FoundThreads {
        threads,
        more,
        next,
    })
}

/// `hits`, a store's answer, by thread: each thread's come together.
fn by_thread(hits: Vec<ThreadHit>) -> impl Iterator<Item = Vec<ThreadHit>> {
    hits.into_iter()
        .fold(Vec::<Vec<ThreadHit>>::new(), |mut threads, hit| {
            match threads.last_mut() {
                Some(thread) if thread[0].parent == hit.parent => thread.push(hit),
                _ => threads.push(vec![hit]),
            }
            threads
        })
        .into_iter()
}

/// How the thread whose best match is `a` sorts against `b`'s, as a store
/// sorts them: by rank, then time, then place in the archive.
fn placed(a: &ThreadHitCursor, b: &ThreadHitCursor) -> std::cmp::Ordering {
    a.rank
        .total_cmp(&b.rank)
        .then(a.at.cmp(&b.at))
        .then(a.seq.cmp(&b.seq))
}

/// The thread `hits` are of, as a search for `query` shows it: its matches
/// as its conversation shows them, `dm` the head of the person's DM with
/// the agent, and none when it shows none of them. A match is kept only
/// while what it shows still holds what `query` asks for (a redacted
/// secret could have held it), so a search can't find what the page hides.
fn shown_thread(
    owner: &str,
    query: &str,
    agent: &Searched,
    dm: Option<&Session>,
    hits: Vec<ThreadHit>,
) -> eyre::Result<Option<FoundThread>> {
    let store = agent.store.as_ref();
    let parent = hits[0].parent.clone();
    let rank = hits[0].best.rank;
    let thread = store.find(&dm_thread_channel(&parent), owner)?;
    let mut shown = Vec::with_capacity(hits.len());
    for hit in &hits {
        let fetched;
        let head = match (hit.anchor || hit.answer, dm, thread.as_ref()) {
            (true, Some(head), _) | (false, _, Some(head)) => Some(head),
            _ => {
                fetched = store.get(&hit.entry.session_id)?;
                fetched.as_ref()
            }
        };
        shown.extend(
            head.and_then(|head| {
                crate::desk_conversations::shown_text(&hit.entry, &agent.speaker, head)
            })
            .map(|(said, text)| (hit.anchor, said, text)),
        );
    }
    if shown.is_empty() {
        return Ok(None);
    }
    let texts: Vec<String> = shown.iter().map(|(_, _, text)| text.clone()).collect();
    let marked = store.full_text_marked(query, &texts, (MATCH_START, MATCH_END))?;
    let matches: Vec<ThreadMatch> = shown
        .into_iter()
        .zip(marked)
        .filter_map(|((anchor, said, _), marked)| {
            let (excerpt, mark) = excerpted(&marked?);
            Some(ThreadMatch {
                id: said.id,
                who: said.author,
                at: said.at,
                kind: match anchor {
                    true => MatchKind::Anchor,
                    false => MatchKind::Reply,
                },
                excerpt,
                mark,
            })
        })
        .collect();
    if matches.is_empty() {
        return Ok(None);
    }
    let name = match agent.family.as_ref().and_then(|f| f.work_name(&parent)) {
        Some(name) => Some(name),
        None => dm
            .map(|dm| parent_named(store, dm, &parent))
            .transpose()?
            .flatten(),
    };
    Ok(Some(FoundThread {
        agent: agent.speaker.id.clone(),
        parent,
        name,
        rank,
        matches,
    }))
}

/// A match's text, `marked` with each word the query matched between
/// [`MATCH_START`] and [`MATCH_END`], as a search shows it: a few words
/// around its first match, plain, and with those marks.
fn excerpted(marked: &str) -> (String, String) {
    let line = marked.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<(char, bool)> = line
        .chars()
        .scan(false, |inside, c| {
            Some(match c {
                MATCH_START => {
                    *inside = true;
                    None
                }
                MATCH_END => {
                    *inside = false;
                    None
                }
                c => Some((c, *inside)),
            })
        })
        .flatten()
        .collect();
    let plain: Vec<char> = chars.iter().map(|(c, _)| *c).collect();
    let hit = chars.iter().position(|(_, matched)| *matched).unwrap_or(0);
    let (start, end) = crate::desk_conversations::excerpt_window(&plain, hit);
    let window = &chars[start..end];
    let marks = window
        .iter()
        .zip(std::iter::once(false).chain(window.iter().map(|(_, m)| *m)))
        .fold(String::new(), |mut out, (&(c, matched), was)| {
            match (was, matched) {
                (false, true) => out.push(MATCH_START),
                (true, false) => out.push(MATCH_END),
                _ => {}
            }
            out.push(c);
            out
        });
    let closed = match window.last() {
        Some((_, true)) => format!("{marks}{MATCH_END}"),
        _ => marks,
    };
    let cut = |body| crate::desk_conversations::excerpt_cut(start, end, plain.len(), body);
    (cut(plain[start..end].iter().collect()), cut(closed))
}

#[cfg(test)]
pub(crate) mod tests;
