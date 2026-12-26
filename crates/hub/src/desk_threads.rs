//! The threads on messages of a person's DM with an agent, as Desk's
//! Threads view lists them: newest reply first, a page at a time, each with
//! its name, its latest reply and what of it the person hasn't read; on a
//! boss's main conversation, what each waits on too.
//!
//! A thread is its channel (`desk:thread:<parent>`), read through its whole
//! chain, so a thread rolled over into a successor is listed once. The
//! threads are searched through the archive's full-text index, every agent
//! of the person's at once.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, SubsecRound, Utc};
use uuid::Uuid;
use workforce_common::channels::desk::{dm_thread_channel, DESK_CHANNEL};
use workforce_common::session::{SessionStore, ThreadHit, ThreadHitCursor, ThreadSearch};
use workforce_desk::conversations::{PAGE_MAX, SNIPPET_CHARS, THREAD_NAME_CHARS};
use workforce_desk::crew::clip;
use workforce_desk::model::SessionState;
use workforce_desk::needs_you::{NeedsItem, NeedsState};
use workforce_desk::{
    ConversationError, Cursor, FoundThread, FoundThreads, MatchKind, Said, Snippet, Speaker,
    Thread, ThreadMark, ThreadMatch, ThreadOrigin, Threads, ThreadsPage, ThreadsSearch,
};

use crate::boss::store::{ChannelState, Conversation, Holder, Tally, WorkItem};
use crate::desk_crew::CrewHub;
use crate::gateway::GatewayState;

/// Whose threads a listing reads, and where: the person's, with the agent
/// `speaker`, in its `store`, unread after `floor` on a hub that keeps read
/// points.
pub(crate) struct Reading<'a> {
    pub store: &'a dyn SessionStore,
    pub speaker: &'a Speaker,
    pub owner: &'a str,
    pub floor: Option<DateTime<Utc>>,
}

/// A thread's channel and its newest session: the one a turn runs in, and
/// when anything last changed in it.
struct Head {
    channel: String,
    session: String,
    updated_at: DateTime<Utc>,
}

/// The page `page` of the threads on messages of the person's DM. A thread
/// with no replies yet is listed while the agent answers in it (`running`,
/// by its session) and when `kept` says something stands on its parent.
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
    let mut listed = walk(heads(r.store, r.owner).map_err(internal)?, page, |head| {
        let parent = workforce_core::desk::dm_thread_parent(&head.channel).unwrap_or_default();
        match crate::desk_conversations::parent_in_dm(r.store, &dm.id, r.owner, parent)
            .map_err(internal)?
        {
            true => thread(r, &head, parent, kept(parent), running(&head.session)),
            false => Ok(None),
        }
    })?;
    for t in &mut listed.threads {
        t.name = parent_named(r.store, &dm.id, &t.parent).map_err(internal)?;
    }
    Ok(listed)
}

/// The name of the thread on `parent`, a message of the DM whose head is
/// `dm`: its first line with words on it, as the DM shows it.
fn parent_named(store: &dyn SessionStore, dm: &str, parent: &str) -> eyre::Result<Option<String>> {
    Ok(
        crate::desk_surface::message_in_chain(store, dm, parent)?.and_then(|(_, entry)| {
            crate::desk_surface::shown(&entry.content)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| clip(line, THREAD_NAME_CHARS))
        }),
    )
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

    /// The child hanging on the row `parent`.
    pub(crate) fn child(&self, parent: &str) -> Option<&Conversation> {
        self.children.iter().find(|c| c.anchor() == Some(parent))
    }

    /// The work `child` is for.
    fn item_of(&self, child: &Conversation) -> Option<&WorkItem> {
        child
            .child
            .as_ref()
            .and_then(|c| c.item)
            .and_then(|id| self.items.iter().find(|i| i.id == id))
    }

    /// The name of the work the thread on `parent` is for.
    fn work_name(&self, parent: &str) -> Option<String> {
        self.child(parent)
            .and_then(|c| self.item_of(c))
            .map(|item| clip(&item.title, THREAD_NAME_CHARS))
    }

    /// The parents of the threads whose child, or its work, is done.
    fn finished(&self) -> Vec<String> {
        self.children
            .iter()
            .filter(|c| done(c, self.item_of(c)))
            .filter_map(|c| c.anchor().map(str::to_string))
            .collect()
    }

    /// `threads`, every one on a row of `owner`'s main with the boss
    /// `agent`, with what stands on each: where it lives, the name of its
    /// work, and what it waits on.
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

/// An agent whose threads a search reads: who it is, its store, and its
/// family when it is a boss of the person's.
pub(crate) struct Searched {
    pub speaker: Speaker,
    pub store: Arc<dyn SessionStore>,
    pub family: Option<Family>,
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
    let mut found = Vec::new();
    for agent in agents {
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
            },
            notes: search.notes,
            threads: search.limit,
            from,
        };
        let hits = agent
            .store
            .search_desk_threads(owner, &asked)
            .map_err(|e| ConversationError::Unavailable(format!("{e:#}")))?;
        found.extend(by_thread(hits).map(|hits| (agent, hits)));
    }
    found.sort_by(|(_, a), (_, b)| placed(&b[0].best, &a[0].best));
    let more = found.len() > search.limit;
    found.truncate(search.limit);
    let next = found
        .last()
        .filter(|_| more)
        .map(|(_, hits)| hits[0].best.to_string());
    let wanted = Wanted::of(&search.query);
    let mut threads = Vec::with_capacity(found.len());
    for (agent, hits) in found {
        threads.extend(
            shown_thread(owner, agent, hits, &wanted)
                .map_err(|e| ConversationError::Internal(format!("{e:#}")))?,
        );
    }
    Ok(FoundThreads {
        threads,
        more,
        next,
    })
}

/// What a full-text query wants of a message's text, as a page can be
/// checked for it: each of its groups has one alternative whose words are
/// all there. What it excludes is left out, and stems are left as written.
#[derive(Debug, PartialEq, Eq)]
struct Wanted(Vec<Vec<Vec<String>>>);

/// A piece of a full-text query: `or`, an exclusion, or a word or phrase.
enum Term {
    Or,
    Not,
    Words(Vec<String>),
}

impl Wanted {
    fn of(query: &str) -> Self {
        let mut groups: Vec<Vec<Vec<String>>> = Vec::new();
        let mut join = false;
        for term in terms(query) {
            match term {
                Term::Or => join = !groups.is_empty(),
                Term::Not => join = false,
                Term::Words(words) if words.is_empty() => {}
                Term::Words(words) => {
                    match (join, groups.last_mut()) {
                        (true, Some(group)) => group.push(words),
                        _ => groups.push(vec![words]),
                    }
                    join = false;
                }
            }
        }
        Self(groups)
    }

    /// Whether `text` holds what this wants.
    fn shown_in(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.0.iter().all(|group| {
            group
                .iter()
                .any(|words| words.iter().all(|word| text.contains(word.as_str())))
        })
    }

    /// Every word this wants, as an excerpt looks for them.
    fn words(&self) -> String {
        self.0
            .iter()
            .flatten()
            .flatten()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// `query` read as a full-text query reads it: words, `"phrases"`, `or`
/// between them and `-` before what it excludes.
fn terms(query: &str) -> Vec<Term> {
    let mut terms = Vec::new();
    let mut rest = query.trim_start();
    while !rest.is_empty() {
        let body = rest.strip_prefix('-').unwrap_or(rest);
        let quoted = body.strip_prefix('"');
        let (text, after) = match quoted {
            Some(phrase) => phrase.split_once('"').unwrap_or((phrase, "")),
            None => body.split_once(char::is_whitespace).unwrap_or((body, "")),
        };
        terms.push(match (body.len() < rest.len(), quoted) {
            (true, _) => Term::Not,
            (false, None) if text.eq_ignore_ascii_case("or") => Term::Or,
            (false, _) => Term::Words(
                text.split(|c: char| !c.is_alphanumeric())
                    .filter(|word| !word.is_empty())
                    .map(str::to_lowercase)
                    .collect(),
            ),
        });
        rest = after.trim_start();
    }
    terms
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

/// The thread `hits` are of, as a search shows it: its matches as its
/// conversation shows them, and none when it shows none of them. Where what
/// a match shows differs from what was kept (a secret redacted), what the
/// query wants must be in what it shows, so a search can't find what the
/// page hides.
fn shown_thread(
    owner: &str,
    agent: &Searched,
    hits: Vec<ThreadHit>,
    wanted: &Wanted,
) -> eyre::Result<Option<FoundThread>> {
    let store = agent.store.as_ref();
    let parent = hits[0].parent.clone();
    let rank = hits[0].best.rank;
    let dm = store.find(DESK_CHANNEL, owner)?;
    let thread = store.find(&dm_thread_channel(&parent), owner)?;
    let words = wanted.words();
    let mut matches = Vec::new();
    for hit in hits {
        let head = match (hit.anchor, &dm, &thread) {
            (true, Some(head), _) | (false, _, Some(head)) => Some(head.clone()),
            _ => store.get(&hit.entry.session_id)?,
        };
        let shown = head
            .as_ref()
            .and_then(|head| {
                crate::desk_conversations::shown_text(&hit.entry, &agent.speaker, head)
            })
            .filter(|(_, text)| *text == hit.entry.content || wanted.shown_in(text));
        matches.extend(shown.map(|(said, text)| ThreadMatch {
            id: said.id,
            who: said.author,
            at: said.at,
            kind: match hit.anchor {
                true => MatchKind::Anchor,
                false => MatchKind::Reply,
            },
            excerpt: crate::desk_conversations::excerpt(&text, &words),
        }));
    }
    if matches.is_empty() {
        return Ok(None);
    }
    let name = match agent.family.as_ref().and_then(|f| f.work_name(&parent)) {
        Some(name) => Some(name),
        None => match &dm {
            Some(dm) => parent_named(store, &dm.id, &parent)?,
            None => None,
        },
    };
    Ok(Some(FoundThread {
        agent: agent.speaker.id.clone(),
        parent,
        name,
        rank,
        matches,
    }))
}

#[cfg(test)]
mod tests;
