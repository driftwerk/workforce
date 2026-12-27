//! The threads on messages of a person's DM with an agent, as Desk's
//! Threads view lists them: newest reply first, a page at a time, each with
//! its name, its latest reply and what of it the person hasn't read; on a
//! boss's main conversation, what each waits on too.
//!
//! A thread is its channel (`desk:thread:<parent>`), read through its whole
//! chain, so a thread rolled over into a successor is listed once.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, SubsecRound, Utc};
use uuid::Uuid;
use workforce_common::channels::desk::DESK_CHANNEL;
use workforce_common::session::SessionStore;
use workforce_desk::conversations::{PAGE_MAX, SNIPPET_CHARS, THREAD_NAME_CHARS};
use workforce_desk::crew::clip;
use workforce_desk::model::SessionState;
use workforce_desk::needs_you::{NeedsItem, NeedsState};
use workforce_desk::{
    ConversationError, Cursor, Said, Snippet, Speaker, Thread, ThreadMark, ThreadOrigin, Threads,
    ThreadsPage,
};

use crate::boss::store::{ChannelState, Child, Conversation, Holder, Tally, WorkItem};
use crate::gateway::GatewayState;

/// Whose threads a listing reads, and where: the person's, with the agent
/// `speaker`, in its `store`, unread after `floor` on a hub that keeps read
/// points, but for the threads on `retired` rows
/// ([`crate::boss::channels::retired_rows`]) the person hasn't written in
/// since.
pub(crate) struct Reading<'a> {
    pub store: &'a dyn SessionStore,
    pub speaker: &'a Speaker,
    pub owner: &'a str,
    pub floor: Option<DateTime<Utc>>,
    pub retired: HashMap<String, DateTime<Utc>>,
}

/// A thread's channel and its newest session: the one a turn runs in, and
/// when anything last changed in it.
struct Head {
    channel: String,
    session: String,
    updated_at: DateTime<Utc>,
}

/// The page `page` of the threads on messages of the person's DM, those
/// [`left_retired`](crate::desk_conversations::left_retired) on no page and
/// in no count. A thread with no replies yet is listed while the agent
/// answers in it (`running`, by its session) and when `kept` says something
/// stands on its parent.
pub(crate) fn listed(
    r: &Reading<'_>,
    page: &ThreadsPage,
    kept: impl Fn(&str) -> bool,
    running: impl Fn(&str) -> bool,
) -> Result<Threads, ConversationError> {
    let internal = |e: eyre::Report| ConversationError::Internal(format!("{e:#}"));
    let Some(dm) = r.store.find(DESK_CHANNEL, r.owner).map_err(internal)? else {
        return Ok(Threads::default());
    };
    let heads = heads(r.store, r.owner)
        .map_err(internal)?
        .into_iter()
        .map(|head| {
            crate::desk_conversations::left_retired(
                r.store,
                r.speaker,
                r.owner,
                &r.retired,
                &head.channel,
                head.updated_at,
            )
            .map(|left| (!left).then_some(head))
        })
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, _>>()?;
    let mut listed = walk(heads, page, |head| {
        let parent = workforce_core::desk::dm_thread_parent(&head.channel).unwrap_or_default();
        match crate::desk_conversations::parent_in_dm(r.store, &dm.id, r.owner, parent)
            .map_err(internal)?
        {
            true => thread(r, &head, parent, kept(parent), running(&head.session)),
            false => Ok(None),
        }
    })?;
    for t in &mut listed.threads {
        t.name = crate::desk_surface::message_in_chain(r.store, &dm.id, &t.parent)
            .map_err(internal)?
            .and_then(|(_, entry)| named(&crate::desk_surface::shown(&entry.content)));
    }
    Ok(listed)
}

/// `text`'s first line with words on it, as a thread's name.
fn named(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| clip(line, THREAD_NAME_CHARS))
}

/// The person's thread channels in `store`, the one changed latest first.
fn heads(store: &dyn SessionStore, owner: &str) -> eyre::Result<Vec<Head>> {
    let mut heads: HashMap<String, Head> = HashMap::new();
    for s in crate::desk_surface::dm_threads(store, owner, 10_000)? {
        let newest = Head {
            channel: s.channel.clone(),
            session: s.id.clone(),
            updated_at: s.updated_at,
        };
        heads
            .entry(s.channel.clone())
            .and_modify(|h| {
                h.updated_at = h.updated_at.max(s.updated_at);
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

/// The thread on `parent` whose channel is `head`'s, if it is listed.
fn thread(
    r: &Reading<'_>,
    head: &Head,
    parent: &str,
    kept: bool,
    working: bool,
) -> Result<Option<Thread>, ConversationError> {
    let page = crate::desk_conversations::page(
        r.store,
        r.speaker,
        r.owner,
        &head.channel,
        Cursor::Newest,
        PAGE_MAX,
    )?;
    let replies: Vec<&Said> = page.messages.iter().filter(|m| m.is_reply()).collect();
    let last = replies.last();
    if last.is_none() && !(working || kept) {
        return Ok(None);
    }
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
            .map(|point| crate::desk_reads::unread_of(&page, point.as_ref(), floor))
    });
    Ok(Some(Thread {
        parent: parent.to_string(),
        replies: replies.len(),
        last_at: last.map_or(head.updated_at, |m| m.at),
        authors,
        working,
        name: None,
        snippet: last.map(|m| Snippet {
            who: m.author.clone(),
            text: clip(&m.text, SNIPPET_CHARS),
            at: m.at,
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
        state: &Arc<GatewayState>,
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

    /// `threads`, every one on a row of `owner`'s main, with what stands on
    /// each: where it lives, the name of its work, and what it waits on, a
    /// Needs you card's own thread too, from its boss's `needs`
    /// ([`needs_of`]) where that list is `owner`'s.
    pub(crate) async fn shown(
        &self,
        state: &GatewayState,
        owner: &str,
        needs: &[NeedsItem],
        threads: &mut [Thread],
    ) -> eyre::Result<()> {
        threads
            .iter_mut()
            .for_each(|t| t.origin = ThreadOrigin::Main);
        let Some(bosses) = state.boss.as_ref() else {
            return Ok(());
        };
        let crew = crate::desk_crew::for_state_ref(state);
        let theirs = crate::desk_floor::holds_the_hub(
            state.identity_store.as_ref(),
            crate::desk_driver::desk().is_some(),
            Some(owner),
        );
        let needs = if theirs { needs } else { &[] };
        for t in threads {
            let Some(child) = self.child(&t.parent) else {
                t.mark = waits_on_person(needs, &t.parent, &[]).then_some(ThreadMark::Needs);
                continue;
            };
            let item = child
                .child
                .as_ref()
                .and_then(|c| c.item)
                .and_then(|id| self.items.iter().find(|i| i.id == id));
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
            if let Some(item) = item {
                t.name = Some(clip(&item.title, THREAD_NAME_CHARS));
            }
            t.mark = mark(
                child,
                item,
                &bosses.store.tally(child.id).await?,
                &states,
                waits_on_person(needs, &t.parent, &sessions),
            );
        }
        Ok(())
    }
}

/// What waits on the person from the boss `agent` in the Needs you list,
/// as `/api/desk/needs-you` lists it, where this hub keeps that list.
pub(crate) async fn needs_of(state: &GatewayState, agent: &str) -> Result<Vec<NeedsItem>, String> {
    let Some(crew) = crate::desk_crew::for_state_ref(state) else {
        return Ok(Vec::new());
    };
    Ok(crew
        .needs_listed()
        .await?
        .into_iter()
        .filter(|n| n.boss == agent)
        .collect())
}

/// Of the `retired` rows ([`crate::boss::channels::retired_rows`]), those
/// whose threads are left out: all but the ones a card of `needs` stands
/// on while it waits on the person.
pub(crate) fn left_out(
    retired: HashMap<String, DateTime<Utc>>,
    needs: &[NeedsItem],
) -> HashMap<String, DateTime<Utc>> {
    retired
        .into_iter()
        .filter(|(row, _)| {
            !needs.iter().any(|n| {
                matches!(n.state, NeedsState::Open | NeedsState::Snoozed)
                    && n.anchor.as_deref() == Some(row.as_str())
            })
        })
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
    let done = item.is_some_and(|i| !i.state.is_open())
        || child
            .child
            .as_ref()
            .is_some_and(|c| c.state != ChannelState::Open);
    [
        (needs, ThreadMark::Needs),
        (running, ThreadMark::Running),
        (child.pause.is_some(), ThreadMark::Stopped),
        (done, ThreadMark::Done),
    ]
    .into_iter()
    .find_map(|(on, mark)| on.then_some(mark))
}

#[cfg(test)]
mod tests;
