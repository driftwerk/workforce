//! A Desk conversation read back: the DM or a room's conversation one person
//! keeps with one agent, from the session store the agent itself reads.
//!
//! The conversation is the session a `/ws` connection on its Desk channel
//! anchors on for its person (`identity_id`, else the paired device) and
//! agent: one active session per person, channel and agent, in the agent's
//! own store, so a reconnect, a Desk restart or a hub restart lands on the
//! same one. A conversation left a day goes on in a successor holding a
//! carry-over; the read walks the whole chain, so it reads as one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use workforce_common::channels::desk::{DeskMark, Mark, ReadPoint};
use workforce_common::channels::{is_desk_boss_channel, is_desk_conversation, DESK_CHANNEL};
use workforce_common::session::{
    MessageRole, RowTest, Session, SessionAttachment, SessionStore, TranscriptEntry, UnknownCursor,
};
use workforce_desk::attachments::{Attachment, MAX_PER_MESSAGE};
use workforce_desk::phone::Phone;
use workforce_desk::{
    Active, Author, Close, Closed, ConversationError, ConversationRead, Conversations, Copied,
    CopyToChat, Cursor, FoundThreads, Match, Matches, Page, PutRead, Said, Speaker, Threads,
    ThreadsPage, ThreadsSearch,
};

use crate::boss::inbox::{lane, Lane};
use crate::boss::store::NoticeKind;
use crate::desk_phones::caller_of;
use crate::desk_surface::shown;
use crate::desk_threads::summary;
use crate::gateway::{AuthFailure, CallerContext, GatewayState};

/// How many transcript entries one read of the store asks for: dialogue is
/// interleaved with tool rows, so a page of messages takes several.
const ENTRIES_PER_READ: usize = 400;

/// How many reads a page back from the newest, or from a message, may take
/// before it settles for what it has. A page forward from a message reads
/// back until it reaches that message, however far.
const MAX_READS: usize = 25;

/// The files a person's messages hold on their sessions, read once per
/// session of the conversation's chain. A person's upload is on their message
/// whether or not this hub keeps a desk, and a message saved before its mark
/// carried its files has it nowhere else.
struct HeldFiles<'a> {
    store: &'a dyn SessionStore,
    sessions: HashMap<String, HashMap<String, Vec<SessionAttachment>>>,
    /// The ids of those taken from here: only their clients have named them.
    named: HashSet<String>,
    /// The rows of a boss's DM a child of Desk's own hangs on, which the
    /// person isn't shown ([`left_out`]).
    inward: &'a HashSet<String>,
}

impl<'a> HeldFiles<'a> {
    fn of(store: &'a dyn SessionStore, inward: &'a HashSet<String>) -> Self {
        Self {
            store,
            sessions: HashMap::new(),
            named: HashSet::new(),
            inward,
        }
    }

    /// The files `entry` holds, as named by its client: [`described`] says
    /// what the store knows of them. One that names no artifact has no
    /// address to be fetched from, and what it holds inline is not for a
    /// conversation's read, so it isn't one.
    ///
    /// [`described`]: crate::desk_attachments::described
    fn on(&mut self, entry: &TranscriptEntry) -> Vec<Attachment> {
        let store = self.store;
        let session = self
            .sessions
            .entry(entry.session_id.clone())
            .or_insert_with(|| {
                store.message_files(&entry.session_id).unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "reading the files of a DM's messages failed");
                    HashMap::new()
                })
            });
        session
            .get(&entry.id)
            .into_iter()
            .flatten()
            .filter_map(crate::desk_attachments::named)
            .take(MAX_PER_MESSAGE)
            .collect()
    }
}

/// What a transcript entry shows in the conversation, if it is one of its
/// messages: said by the person or by `agent`, not tool chatter, a system
/// prompt or a note the hub left for the model; a file sent or delivered
/// without a caption is one, with no text. The text is what the live channel
/// sends: secret markers as previews, credentials redacted; its attachments
/// are the files its mark names and, for a person's, those their message
/// holds that it doesn't; the card an agent's mark carries is what it
/// mentions to act on until [`with_extras`] reads more.
/// A person's message is theirs until [`with_authors`] says otherwise.
fn said(
    entry: &TranscriptEntry,
    agent: &Speaker,
    held: Option<&mut HeldFiles<'_>>,
) -> Option<Said> {
    let (from, author) = match entry.role {
        MessageRole::User => (Author::User, Speaker::you()),
        MessageRole::Assistant => (Author::Agent, agent.clone()),
        MessageRole::System | MessageRole::Tool => return None,
    };
    let trimmed = entry.content.trim();
    if entry.tool_metadata.is_some() || crate::desk_surface::hub_note(trimmed) {
        return None;
    }
    // A closing note its turn's reply told again keeps only what the reply
    // doesn't carry: the turn's files and steps.
    let retold = entry.desk.as_ref().is_some_and(|mark| mark.retold);
    let trimmed = if retold { "" } else { trimmed };
    let mut mark = entry.desk.clone();
    let mut attachments: Vec<Attachment> = mark
        .as_mut()
        .map(|mark| std::mem::take(&mut mark.files))
        .unwrap_or_default()
        .iter()
        .map(Into::into)
        .collect();
    // A mark may carry only some of them: one whose lookup failed when it was
    // stamped is still on the message.
    if let (Author::User, Some(held)) = (from, held) {
        let room = MAX_PER_MESSAGE.saturating_sub(attachments.len());
        let others: Vec<Attachment> = held
            .on(entry)
            .into_iter()
            .filter(|file| {
                !attachments
                    .iter()
                    .any(|a| a.artifact_id == file.artifact_id)
            })
            .take(room)
            .collect();
        held.named
            .extend(others.iter().map(|file| file.artifact_id.clone()));
        attachments.extend(others);
    }
    let stepped = mark.as_ref().is_some_and(|mark| !mark.steps.is_empty());
    if trimmed.is_empty() && attachments.is_empty() && !(retold && stepped) {
        return None;
    }
    let card = mark.as_mut().and_then(|mark| mark.card.take());
    let desk = card.filter(|_| from == Author::Agent).map(Into::into);
    Some(Said {
        id: entry.id.clone(),
        from,
        author,
        text: if retold {
            String::new()
        } else {
            shown(&entry.content)
        },
        at: entry.timestamp,
        desk,
        mark,
        attachments,
        client_id: entry.external_id.clone(),
        seq: entry.seq,
    })
}

/// What `entry` of `store` shows in the conversation, if it is one of its
/// messages ([`said`]), a person's files their message holds included.
pub(crate) fn shown_as(
    store: &dyn SessionStore,
    entry: &TranscriptEntry,
    agent: &Speaker,
) -> Option<Said> {
    said(
        entry,
        agent,
        Some(&mut HeldFiles::of(store, &HashSet::new())),
    )
}

/// Whether a person's view of a boss's DM leaves out `entry`, a row of it
/// pointing only at Desk's own work (DW-1302 §6.2): one of `inward`, the
/// rows a child of Desk's own hangs on
/// ([`inward_rows`](crate::boss::channels::inward_rows)), or the boss's copy
/// of a notice of Desk's own lane ([`watch_copy`]). The person's words, the
/// boss's answers, its cards, its roundups and its lines pointing to a
/// channel stay.
fn left_out(entry: &TranscriptEntry, inward: &HashSet<String>) -> bool {
    entry.role == MessageRole::Assistant
        && entry
            .desk
            .as_ref()
            .is_some_and(|m| watch_copy(m) || (m.is_anchor() && inward.contains(&entry.id)))
}

/// Whether `mark`, a boss's row, is its copy of a notice of Desk's own lane
/// it was given ([`Lane::Watch`]): never a roundup, which is for the person,
/// nor a channel's, whose kind alone can't say whether it passes on the
/// person's words.
fn watch_copy(mark: &DeskMark) -> bool {
    mark.noticed
        && mark
            .notice
            .as_deref()
            .and_then(|kind| NoticeKind::parse(kind).ok())
            .is_some_and(|kind| {
                !matches!(kind, NoticeKind::Channel | NoticeKind::Roundup)
                    && lane(kind, None) == Lane::Watch
            })
}

/// The time a page of a conversation covers, which the files that are
/// messages of their own are placed in: from its first message when older
/// ones remain before it, else from the start; up to the message after its
/// last, else to now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Span {
    pub after: Option<DateTime<Utc>>,
    pub before: Option<DateTime<Utc>>,
}

/// `owner`'s conversation on the Desk `channel` with `agent` in `store`, as
/// [`read`] has it, and the person's files their messages hold: what a person
/// is shown. Looks those up once per session of the chain, which [`read`]
/// spares the reads that run on every listing. Also the ids of those files,
/// which only their clients have named so far (see
/// [`described`](crate::desk_attachments::described)). A boss's DM leaves out
/// what points only at Desk's own work, `inward` its rows children hang on
/// ([`left_out`]).
pub(crate) fn read_shown(
    store: &dyn SessionStore,
    agent: &Speaker,
    owner: &str,
    channel: &str,
    cursor: Cursor<'_>,
    limit: usize,
    inward: &HashSet<String>,
) -> Result<(Page, Span, HashSet<String>), ConversationError> {
    let mut held = HeldFiles::of(store, inward);
    let (page, span) = read_with(store, agent, owner, channel, cursor, limit, Some(&mut held))?;
    Ok((page, span, held.named))
}

/// `owner`'s conversation on the Desk `channel` with `agent` in `store`: at
/// most `limit` messages at `cursor`, oldest first, and the time they
/// cover. Reads only: it never creates the session or rolls it over. A
/// person's files are those their marks carry.
pub(crate) fn read(
    store: &dyn SessionStore,
    agent: &Speaker,
    owner: &str,
    channel: &str,
    cursor: Cursor<'_>,
    limit: usize,
) -> Result<(Page, Span), ConversationError> {
    read_with(store, agent, owner, channel, cursor, limit, None)
}

fn read_with(
    store: &dyn SessionStore,
    agent: &Speaker,
    owner: &str,
    channel: &str,
    cursor: Cursor<'_>,
    limit: usize,
    mut held: Option<&mut HeldFiles<'_>>,
) -> Result<(Page, Span), ConversationError> {
    let internal = |e: eyre::Report| ConversationError::Internal(format!("{e:#}"));
    if !(is_desk_conversation(channel) || is_desk_boss_channel(channel)) {
        return Err(ConversationError::Invalid(format!(
            "{channel:?} is not a Desk conversation"
        )));
    }
    let Some(head) = store.find(channel, owner).map_err(internal)? else {
        return Ok((Page::default(), Span::default()));
    };
    let unknown = |side: &str| {
        ConversationError::Invalid(format!("{side} names no message of this conversation"))
    };
    // A thread started by its parent holds the person's message as the
    // question its first turn answered; it is shown once, in the DM.
    let parent = workforce_core::desk::dm_thread_parent(channel);
    let inward = held.as_ref().map(|h| h.inward).filter(|_| parent.is_none());
    let shown_here = |e: &TranscriptEntry| {
        let the_question = e.role == MessageRole::User
            && parent.is_some_and(|p| e.external_id.as_deref() == Some(p));
        let desks_own = inward.is_some_and(|rows| left_out(e, rows));
        !(the_question || desks_own)
    };
    let (mut read_from, after, mut cursor_at) = match cursor {
        Cursor::Newest => (None, None, None),
        Cursor::Before(id) => {
            match crate::desk_surface::message_in_chain(store, &head.id, id).map_err(internal)? {
                Some((session, entry)) => {
                    (Some((session, id.to_string())), None, Some(entry.timestamp))
                }
                None => return Err(unknown("before")),
            }
        }
        Cursor::After(id) => (None, Some(id), None),
        Cursor::Around(id) => {
            return around(store, agent, owner, channel, &head, id, limit, held);
        }
    };
    // Newest first while gathering: past the limit, or reaching the message
    // a forward page starts after, ends it. A forward page keeps only the
    // oldest of what it passes on the way back, which is all it returns.
    let mut gathered: Vec<Said> = Vec::new();
    let mut exhausted = false;
    let mut reached = false;
    let reads = match after {
        Some(_) => usize::MAX,
        None => MAX_READS,
    };
    for _ in 0..reads {
        let read = store
            .read_thread_page(
                &head.id,
                read_from.as_ref().map(|(s, _)| s.as_str()),
                read_from.as_ref().map(|(_, id)| id.as_str()),
                ENTRIES_PER_READ,
            )
            .map_err(internal)?;
        let newer: Vec<&TranscriptEntry> = read
            .messages
            .iter()
            .rev()
            .take_while(|e| Some(e.id.as_str()) != after)
            .collect();
        reached = after.is_some() && newer.len() < read.messages.len();
        if reached {
            cursor_at = read
                .messages
                .iter()
                .rfind(|e| Some(e.id.as_str()) == after)
                .map(|e| e.timestamp);
        }
        gathered.extend(
            newer
                .into_iter()
                .filter(|e| shown_here(e))
                .filter_map(|e| said(e, agent, held.as_deref_mut()))
                .map(|mut said| {
                    if said.from == Author::Agent {
                        said.text = crate::spoken_text::kept_text(&head, &said.text).into_owned();
                    }
                    said
                }),
        );
        if after.is_some() && gathered.len() > limit + 1 {
            gathered.drain(..gathered.len() - (limit + 1));
        }
        let oldest = read.messages.first();
        exhausted = !read.has_more || oldest.is_none();
        if reached || exhausted || (after.is_none() && gathered.len() > limit) {
            break;
        }
        read_from = oldest.map(|e| (e.session_id.clone(), e.id.clone()));
    }
    if after.is_some() && !reached {
        return Err(unknown("after"));
    }
    gathered.reverse();
    // Each message once, where it was first said: a successor not yet
    // archived reads from its live transcript, which carries the turns its
    // rollover kept verbatim under their own ids, already read from the
    // predecessor's archive.
    let mut seen = HashSet::new();
    gathered.retain(|said| seen.insert(said.id.clone()));
    let more = match after {
        Some(_) => gathered.len() > limit,
        None => gathered.len() > limit || !exhausted,
    };
    let messages: Vec<Said> = match after {
        Some(_) => gathered.into_iter().take(limit).collect(),
        None => gathered.split_off(gathered.len().saturating_sub(limit)),
    };
    let bound = |m: Option<&Said>| m.filter(|_| more).map(|m| m.at);
    let span = match after {
        Some(_) => Span {
            after: cursor_at,
            before: bound(messages.last()),
        },
        None => Span {
            after: bound(messages.first()),
            before: cursor_at,
        },
    };
    Ok((
        Page {
            messages,
            more,
            more_after: None,
        },
        span,
    ))
}

/// A page with the message `id` in the middle: half of `limit` before it, it,
/// and the rest after; where one side runs out, the other fills the page.
/// Read as a page before it and a page after it are, so it walks the chain's
/// seams as they do. `more` says older messages remain, `more_after` newer.
#[allow(clippy::too_many_arguments)]
fn around(
    store: &dyn SessionStore,
    agent: &Speaker,
    owner: &str,
    channel: &str,
    head: &Session,
    id: &str,
    limit: usize,
    mut held: Option<&mut HeldFiles<'_>>,
) -> Result<(Page, Span), ConversationError> {
    let internal = |e: eyre::Report| ConversationError::Internal(format!("{e:#}"));
    let unknown =
        || ConversationError::Invalid("around names no message of this conversation".into());
    let entry = crate::desk_surface::message_in_chain(store, &head.id, id)
        .map_err(internal)?
        .ok_or_else(unknown)?
        .1;
    // The question a thread's parent asked is shown in the DM, not here.
    let parent = workforce_core::desk::dm_thread_parent(channel);
    if entry.role == MessageRole::User
        && parent.is_some_and(|p| entry.external_id.as_deref() == Some(p))
    {
        return Err(unknown());
    }
    // A row the person's view leaves out is no message of the page: it
    // opens where that row was, between those shown around it.
    let inward = held.as_ref().map(|h| h.inward).filter(|_| parent.is_none());
    let middle = match inward.is_some_and(|rows| left_out(&entry, rows)) {
        true => None,
        false => {
            let mut middle = said(&entry, agent, held.as_deref_mut()).ok_or_else(unknown)?;
            if middle.from == Author::Agent {
                middle.text = crate::spoken_text::kept_text(head, &middle.text).into_owned();
            }
            Some(middle)
        }
    };
    let at = entry.timestamp;
    let taken = usize::from(middle.is_some());
    let mut side = |cursor, limit| {
        read_with(
            store,
            agent,
            owner,
            channel,
            cursor,
            limit,
            held.as_deref_mut(),
        )
    };
    let (mut older, mut older_span) = side(Cursor::Before(id), limit / 2)?;
    let (newer, newer_span) = side(
        Cursor::After(id),
        limit.saturating_sub(older.messages.len() + taken),
    )?;
    let room = limit.saturating_sub(newer.messages.len() + taken);
    if !newer.more && older.more && older.messages.len() < room {
        (older, older_span) = side(Cursor::Before(id), room)?;
    }
    let span = Span {
        after: older_span.after.or_else(|| older.more.then_some(at)),
        before: newer_span.before.or_else(|| newer.more.then_some(at)),
    };
    let mut messages = older.messages;
    messages.extend(middle);
    messages.extend(newer.messages);
    let mut seen = HashSet::new();
    messages.retain(|said| seen.insert(said.id.clone()));
    Ok((
        Page {
            messages,
            more: older.more,
            more_after: Some(newer.more),
        },
        span,
    ))
}

/// How many characters of a match's text its excerpt holds, and how many of
/// them come before the words it matched.
const EXCERPT_CHARS: usize = 160;
const EXCERPT_LEAD: usize = 40;

/// The sessions of the conversation whose newest is `head`, newest first,
/// as [`SessionStore::read_thread_page`] walks them: back through each
/// predecessor until one is gone.
fn chain_of(store: &dyn SessionStore, head: &Session) -> eyre::Result<Vec<String>> {
    let mut chain = vec![head.id.clone()];
    let mut prev = head.prev_session_id().map(str::to_string);
    while let Some(id) = prev.take() {
        if chain.len() >= 50 || chain.contains(&id) {
            break;
        }
        let Some(session) = store.get(&id)? else {
            break;
        };
        prev = session.prev_session_id().map(str::to_string);
        chain.push(id);
    }
    Ok(chain)
}

/// The messages of `owner`'s DM with `agent` in `store`, its whole chain, that
/// match `query`, newest first: at most `limit`, older than the message
/// `before` when it is named. Only what the conversation shows is a match,
/// and its excerpt is cut from the text it shows. It reads on until the page
/// is full or the chain is, so `more` always has the last match to go on
/// from. What the DM leaves out ([`left_out`]), `inward` its rows children
/// of Desk's own hang on, is never a match.
pub(crate) fn search(
    store: &dyn SessionStore,
    agent: &Speaker,
    owner: &str,
    query: &str,
    before: Option<&str>,
    limit: usize,
    inward: &HashSet<String>,
) -> Result<Matches, ConversationError> {
    let internal = |e: eyre::Report| ConversationError::Internal(format!("{e:#}"));
    let Some(head) = store.find(DESK_CHANNEL, owner).map_err(internal)? else {
        return Ok(Matches::default());
    };
    // A cursor the store's search can't place, a message of another
    // conversation or one it doesn't read, is the caller's mistake.
    let refused = |e: eyre::Report| match e.downcast_ref::<UnknownCursor>() {
        Some(_) => {
            ConversationError::Invalid("before names no message of this conversation".into())
        }
        None => internal(e),
    };
    let chain = chain_of(store, &head).map_err(internal)?;
    let fetch = limit + 1;
    let mut cursor = before.map(str::to_string);
    let mut seen = HashSet::new();
    let mut matches = Vec::new();
    // Each read starts strictly older than the last one ended, so the reads
    // run out with the chain; one that doesn't move on ends them.
    loop {
        let found = store
            .search_archive(&chain, query, fetch, cursor.as_deref())
            .map_err(refused)?;
        let ended = found.len() < fetch;
        for entry in &found {
            if seen.insert(entry.id.clone()) && !left_out(entry, inward) {
                matches.extend(matched(entry, agent, &head, query));
            }
        }
        match found.last() {
            Some(last)
                if !ended
                    && matches.len() <= limit
                    && cursor.as_deref() != Some(last.id.as_str()) =>
            {
                cursor = Some(last.id.clone())
            }
            _ => break,
        }
    }
    let more = matches.len() > limit;
    matches.truncate(limit);
    Ok(Matches { matches, more })
}

/// `entry` as a match of `query`, when the conversation shows it: never a
/// boss's working note. Where what it shows differs from what was kept (a
/// secret redacted), the words must be in what it shows, so a search can't
/// find what the page hides.
fn matched(entry: &TranscriptEntry, agent: &Speaker, head: &Session, query: &str) -> Option<Match> {
    let (said, text) = shown_text(entry, agent, head)?;
    let shown = text.to_lowercase();
    let hides = text != entry.content
        && !query
            .split_whitespace()
            .all(|word| shown.contains(&word.to_lowercase()));
    (!hides).then(|| Match {
        id: said.id,
        from: said.from,
        at: said.at,
        excerpt: excerpt(&text, query),
    })
}

/// `entry` as the conversation whose head is `head` shows it, and its text
/// as shown there, when a search may find it: never a boss's working note.
pub(crate) fn shown_text(
    entry: &TranscriptEntry,
    agent: &Speaker,
    head: &Session,
) -> Option<(Said, String)> {
    if entry
        .desk
        .as_ref()
        .is_some_and(workforce_common::channels::desk::DeskMark::is_working_note)
    {
        return None;
    }
    let said = said(entry, agent, None)?;
    let text = match said.from {
        Author::Agent => crate::spoken_text::kept_text(head, &said.text).into_owned(),
        Author::User => said.text.clone(),
    };
    Some((said, text))
}

/// A few words of `text` on one line, around the first of `query`'s words it
/// holds (their letters and digits, so `deploy,` finds `deploy`), or from
/// its start; `…` marks what was cut.
pub(crate) fn excerpt(text: &str, query: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = line.to_lowercase();
    let hit = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .filter_map(|word| lower.find(&word.to_lowercase()))
        .min()
        .map(|at| lower[..at].chars().count())
        .unwrap_or(0);
    let chars: Vec<char> = line.chars().collect();
    let (start, end) = excerpt_window(&chars, hit);
    excerpt_cut(start, end, chars.len(), chars[start..end].iter().collect())
}

/// Where an excerpt of `chars`, a line, around the one at `hit` starts and
/// ends: a little before it, not mid-word where a space is near.
pub(crate) fn excerpt_window(chars: &[char], hit: usize) -> (usize, usize) {
    let hit = hit.min(chars.len());
    let lead = hit.saturating_sub(EXCERPT_LEAD);
    let start = match chars[lead..hit].iter().position(|c| *c == ' ') {
        Some(space) if lead > 0 => lead + space + 1,
        _ => lead,
    };
    (start, (start + EXCERPT_CHARS).min(chars.len()))
}

/// `body`, what a line of `len` characters holds from `start` to `end`,
/// with `…` where it was cut.
pub(crate) fn excerpt_cut(start: usize, end: usize, len: usize, body: String) -> String {
    let before = if start > 0 { "…" } else { "" };
    let after = if end < len { "…" } else { "" };
    format!("{before}{body}{after}")
}

/// [`read`]'s page alone.
pub(crate) fn page(
    store: &dyn SessionStore,
    agent: &Speaker,
    owner: &str,
    channel: &str,
    cursor: Cursor<'_>,
    limit: usize,
) -> Result<Page, ConversationError> {
    read(store, agent, owner, channel, cursor, limit).map(|(page, _)| page)
}

/// What the agent's messages on `page` mention to act on in place, as the
/// desk kept it.
pub(crate) async fn with_extras(desk: &workforce_desk::Desk, page: &mut Page) {
    let ids: Vec<String> = page
        .messages
        .iter()
        .filter(|m| m.from == Author::Agent)
        .map(|m| m.id.clone())
        .collect();
    match desk.store().extras(&ids).await {
        Ok(mut extras) => page.messages.iter_mut().for_each(|m| {
            if let Some(kept) = extras.remove(&m.id) {
                m.desk = Some(kept);
            }
        }),
        Err(e) => tracing::warn!(error = %e, "reading the extras of a DM failed"),
    }
}

/// Who said the person's messages on `page` that they didn't type, as the
/// desk kept it: the overseer's nudges and tasks, and suggestions said yes
/// to.
pub(crate) async fn with_authors(desk: &workforce_desk::Desk, page: &mut Page) {
    let ids: Vec<String> = page
        .messages
        .iter()
        .filter(|m| m.from == Author::User)
        .map(|m| m.id.clone())
        .collect();
    match desk.store().authors(&ids).await {
        Ok(mut authors) => page.messages.iter_mut().for_each(|m| {
            if let Some(author) = authors.remove(&m.id) {
                m.author = author;
            }
        }),
        Err(e) => tracing::warn!(error = %e, "reading the authors of a DM failed"),
    }
}

/// The Desk conversation routes on `state`'s agents.
pub fn router(state: Arc<GatewayState>) -> axum::Router {
    workforce_desk::conversations::router(Arc::new(HubConversations::new(state)))
}

/// [`router`] for `phone`: its person's conversations, whatever a request
/// carries.
pub(crate) fn phone_router(state: Arc<GatewayState>, phone: Phone) -> axum::Router {
    workforce_desk::conversations::router(Arc::new(HubConversations(state, Some(phone), None)))
}

/// Parents already found in a person's DM, by person, DM and message: a
/// message stays in its conversation until it is deleted (which forgets it
/// here), so a listing needn't walk the chain for it again. Only found ones are kept; a stray thread is looked for every time.
static PARENTS_FOUND: std::sync::LazyLock<std::sync::Mutex<HashSet<(String, String, String)>>> =
    std::sync::LazyLock::new(Default::default);

/// The most parents remembered before they are forgotten and found again.
const PARENTS_REMEMBERED: usize = 50_000;

/// Forgets that `message` was found in `owner`'s DM: it was deleted, so a
/// thread on it is no thread of the DM's.
pub(crate) fn forget_parent(owner: &str, message: &str) {
    if let Ok(mut seen) = PARENTS_FOUND.lock() {
        seen.retain(|(o, _, m)| !(o == owner && m == message));
    }
}

/// Whether `parent` is a message of the DM whose head is `dm`.
pub(crate) fn parent_in_dm(
    store: &dyn SessionStore,
    dm: &str,
    owner: &str,
    parent: &str,
) -> eyre::Result<bool> {
    let key = (owner.to_string(), dm.to_string(), parent.to_string());
    if PARENTS_FOUND.lock().is_ok_and(|found| found.contains(&key)) {
        return Ok(true);
    }
    let found = crate::desk_surface::message_in_chain(store, dm, parent)?.is_some();
    if found {
        if let Ok(mut seen) = PARENTS_FOUND.lock() {
            if seen.len() >= PARENTS_REMEMBERED {
                seen.clear();
            }
            seen.insert(key);
        }
    }
    Ok(found)
}

/// The rows of `owner`'s DM with the boss `agent` whose threads are left
/// out ([`crate::boss::channels::unlisted_rows`]): retired channels', and
/// those a child of Desk's own hangs on; none when they can't be read.
async fn retired_of(
    state: &GatewayState,
    sessions: &dyn SessionStore,
    owner: &str,
    agent: &str,
) -> HashMap<String, DateTime<Utc>> {
    let Some(bosses) = state.boss.as_ref() else {
        return HashMap::new();
    };
    crate::boss::channels::unlisted_rows(bosses.store.as_ref(), sessions, owner, agent)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(agent, error = %format!("{e:#}"), "reading a boss's retired threads failed");
            HashMap::new()
        })
}

/// The rows of `owner`'s DM with the boss `agent` in `store` a child of
/// Desk's own hangs on ([`crate::boss::channels::inward_rows`]) whose
/// threads the person hasn't written in since ([`left_retired`]): those
/// the DM shows no row of. None when they can't be read.
pub(crate) async fn inward_of(
    state: &GatewayState,
    store: &dyn SessionStore,
    owner: &str,
    agent: &str,
) -> HashSet<String> {
    let Some(bosses) = state.boss.as_ref() else {
        return HashSet::new();
    };
    let rows = crate::boss::channels::inward_rows(bosses.store.as_ref(), store, owner, agent)
        .await
        .map_err(|e| format!("{e:#}"))
        .and_then(|rows| {
            crate::desk_threads::retired_left(store, owner, &rows).map_err(|e| e.to_string())
        });
    match rows {
        Ok(rows) => rows.into_iter().collect(),
        Err(error) => {
            tracing::warn!(agent, %error, "reading the rows a boss's own children hang on failed");
            HashSet::new()
        }
    }
}

/// The matches of `search` in `owner`'s threads with each of `agents`, who
/// it is and its store, of the one `search` names alone when it names one:
/// a boss's finished threads left out unless asked for, and those of the
/// retired channels the listing leaves out never found.
pub(crate) async fn threads_found(
    state: &GatewayState,
    owner: &str,
    agents: Vec<(Speaker, Arc<dyn SessionStore>)>,
    search: &ThreadsSearch,
) -> Result<FoundThreads, ConversationError> {
    let mut searched = Vec::with_capacity(agents.len());
    for (speaker, store) in agents {
        let agent = speaker.id.as_str();
        if search.agent.as_deref().is_some_and(|only| only != agent) {
            continue;
        }
        let family = crate::desk_threads::Family::of(state, owner, agent)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(agent, error = %format!("{e:#}"), "reading a boss's family for a search of its threads failed");
                None
            });
        let retired = crate::desk_threads::retired_left(
            store.as_ref(),
            owner,
            &retired_of(state, store.as_ref(), owner, agent).await,
        )?;
        searched.push(crate::desk_threads::Searched {
            speaker,
            store,
            family,
            retired,
        });
    }
    crate::desk_threads::searched(owner, &searched, search)
}

/// How far the boss store's clock, which stamps a retirement, may be from
/// the hub's, which stamps a message.
const CLOCKS_APART: chrono::TimeDelta = chrono::TimeDelta::seconds(2);

/// Whether the thread on `channel`, its newest session `session` last
/// changed `updated_at`, is on one of the `retired` rows and the person
/// hasn't written in it since ([`persons`](crate::desk_surface::persons)):
/// kept, but no thread to list. The store is asked only whether its chain
/// holds such a row since the retirement
/// ([`has_user_row_since`](SessionStore::has_user_row_since)).
pub(crate) fn left_retired(
    store: &dyn SessionStore,
    retired: &HashMap<String, DateTime<Utc>>,
    channel: &str,
    session: &str,
    updated_at: DateTime<Utc>,
) -> Result<bool, ConversationError> {
    let Some(since) = workforce_core::desk::dm_thread_parent(channel)
        .and_then(|row| retired.get(row))
        .map(|at| *at - CLOCKS_APART)
    else {
        return Ok(false);
    };
    if updated_at <= since {
        return Ok(true);
    }
    let test = RowTest {
        name: "persons",
        is: crate::desk_surface::persons,
    };
    let written = store
        .has_user_row_since(session, since, test)
        .map_err(|e| ConversationError::Internal(format!("{e:#}")))?;
    Ok(!written)
}

/// Appends the person's reply in a thread to their DM, in its transcript and
/// its context, marked as the thread's and as a copy. No turn runs for it.
/// In a boss's conversation it is shown alone: the reply reaches the boss
/// from its thread.
/// Refused when the DM has no such message to be a thread of, or can't be
/// written. It is kept as come from `origin`.
fn copy_to_dm(
    store: &dyn SessionStore,
    agent_id: &str,
    owner: &str,
    copy: CopyToChat,
    origin: Option<workforce_core::origin::MessageOrigin>,
) -> Result<Copied, ConversationError> {
    let unwritable = |e: eyre::Report| ConversationError::Unavailable(format!("{e:#}"));
    if workforce_core::desk::dm_thread_parent(&workforce_core::desk::dm_thread_channel(
        &copy.thread_of,
    ))
    .is_none()
    {
        return Err(ConversationError::Invalid(
            "a thread is on a message of the conversation, named by its id".into(),
        ));
    }
    let head = store
        .find(DESK_CHANNEL, owner)
        .map_err(unwritable)?
        .ok_or_else(|| {
            ConversationError::NotFound("no such message in your conversation".into())
        })?;
    if crate::desk_surface::message_in_chain(store, &head.id, &copy.thread_of)
        .map_err(unwritable)?
        .is_none()
    {
        return Err(ConversationError::NotFound(
            "no such message in your conversation".into(),
        ));
    }
    let text = copy.text.trim().to_string();
    let message = workforce_common::session::SessionMessage {
        id: uuid::Uuid::new_v4().to_string(),
        role: MessageRole::User,
        tokens: workforce_common::session::estimate_tokens(&text),
        content: text,
        tool_data: None,
        timestamp: Utc::now(),
        external_id: None,
        attachments: None,
        trust_level: None,
        actor: None,
        desk: Some(workforce_core::desk::DeskMark {
            speaker: Some(workforce_core::desk::DeskSpeaker::Person),
            thread_of: Some(copy.thread_of),
            thread_copy: true,
            noticed: head.is_boss_conversation(),
            ..Default::default()
        }),
        origin,
    };
    let session_id = crate::desk_surface::save_on_head(
        store,
        || store.get_or_create(DESK_CHANNEL, owner, agent_id),
        &message,
    )
    .map_err(unwritable)?;
    if let Err(e) = store.append_to_archive(&session_id, &message) {
        tracing::warn!(%session_id, error = %e, "archiving a thread reply copied to the DM");
    }
    Ok(Copied { id: message.id })
}

/// Keeps the person's message that starts the thread on itself
/// (`desk.thread_starts`) in their DM, as the thread's parent: under the id
/// it was sent with (`parent`, also its client id), in the DM's transcript
/// and context, marked as starting a thread and carrying its `files`. The
/// agent answers it in the thread, whose session holds it as the question.
/// Kept once: a message the DM holds already (the same turn run again) is
/// left as it is.
pub(crate) fn start_thread(
    store: &dyn SessionStore,
    agent_id: &str,
    owner: &str,
    parent: &str,
    text: &str,
    files: Vec<workforce_core::desk::DeskFile>,
    origin: Option<workforce_core::origin::MessageOrigin>,
) -> eyre::Result<()> {
    let mark = parent_mark(files);
    keep_thread_parent(store, agent_id, owner, parent, text, mark, origin)
}

/// The mark of the person's message that starts the thread on itself,
/// carrying `files`.
pub(crate) fn parent_mark(
    files: Vec<workforce_core::desk::DeskFile>,
) -> workforce_core::desk::DeskMark {
    workforce_core::desk::DeskMark {
        speaker: Some(workforce_core::desk::DeskSpeaker::Person),
        files,
        starts_thread: true,
        ..Default::default()
    }
}

/// [`start_thread`], the parent marked `mark` and come from `origin`.
pub(crate) fn keep_thread_parent(
    store: &dyn SessionStore,
    agent_id: &str,
    owner: &str,
    parent: &str,
    text: &str,
    mark: workforce_core::desk::DeskMark,
    origin: Option<workforce_core::origin::MessageOrigin>,
) -> eyre::Result<()> {
    if let Some(head) = store.find(DESK_CHANNEL, owner)? {
        if crate::desk_surface::message_in_chain(store, &head.id, parent)?.is_some() {
            return Ok(());
        }
    }
    let text = text.trim().to_string();
    let message = workforce_common::session::SessionMessage {
        id: parent.to_string(),
        role: MessageRole::User,
        tokens: workforce_common::session::estimate_tokens(&text),
        content: text,
        tool_data: None,
        timestamp: Utc::now(),
        external_id: Some(parent.to_string()),
        attachments: None,
        trust_level: None,
        actor: None,
        desk: Some(mark),
        origin,
    };
    let session_id = crate::desk_surface::save_on_head(
        store,
        || store.get_or_create(DESK_CHANNEL, owner, agent_id),
        &message,
    )?;
    if let Err(e) = store.append_to_archive(&session_id, &message) {
        tracing::warn!(%session_id, error = %e, "archiving a message that started a thread");
    }
    Ok(())
}

/// How many of a person's sessions with one agent are looked through for
/// the Desk conversations that changed.
const ACTIVE_SEARCHED: usize = 1_000;

/// The person `caller` is, when they may use their Desk conversations and
/// cards: a paired device (or a signed-in person) is themselves; the
/// gateway's admin token is no one.
pub(crate) fn desk_person(
    state: &GatewayState,
    caller: &CallerContext,
) -> Result<String, ConversationError> {
    match caller.auth_failure {
        Some(AuthFailure::InvalidCredentials) => return Err(ConversationError::Unauthorized),
        Some(AuthFailure::StoreError) => {
            return Err(ConversationError::Unavailable(
                "the hub could not check that token".into(),
            ))
        }
        None => {}
    }
    let owner = match (caller.identity_id.as_deref(), caller.device_id.as_deref()) {
        (Some(person), _) | (None, Some(person)) => person.to_string(),
        (None, None) if caller.is_admin => {
            return Err(ConversationError::Invalid(
                "the hub's admin token is no one's: read a conversation with the token \
                 its chat uses"
                    .into(),
            ))
        }
        (None, None) => return Err(ConversationError::Unauthorized),
    };
    if !caller.has_scope(crate::jwt::SCOPE_SESSIONS) {
        return Err(ConversationError::Forbidden(
            "this token may not read conversations".into(),
        ));
    }
    if let Some(id) = caller.identity_id.as_deref() {
        if crate::standing::suspended(state.identity_store.as_ref(), id).is_some() {
            return Err(ConversationError::Forbidden(
                "this person is suspended".into(),
            ));
        }
    }
    Ok(owner)
}

/// Reads a person's Desk conversations for the person a request carries: a
/// paired device (or a signed-in person) reads their own. The gateway's
/// admin token names no person, so it reads none.
///
/// On the routes built for a phone, every request is that phone's person's.
pub(crate) struct HubConversations(
    Arc<GatewayState>,
    Option<Phone>,
    Option<Arc<summary::Summarist>>,
);

impl HubConversations {
    pub(crate) fn new(state: Arc<GatewayState>) -> Self {
        Self(state, None, None)
    }

    #[cfg(test)]
    pub(crate) fn summarised_by(self, summarist: Arc<summary::Summarist>) -> Self {
        Self(self.0, self.1, Some(summarist))
    }

    /// The person a request is from, when they may read their
    /// conversations.
    pub(crate) async fn person(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
    ) -> Result<String, ConversationError> {
        desk_person(
            &self.0,
            &caller_of(&self.0, self.1.as_ref(), headers, token).await,
        )
    }

    /// The page `page` of the threads of `owner`'s DM with `agent`, but for
    /// the retired ones ([`left_retired`]). A boss's say what each waits on,
    /// read from its family as it stands in the store every replica shares;
    /// what can't be read leaves them listed as any DM's are, none left out.
    pub(crate) async fn listed(
        &self,
        owner: &str,
        agent: &str,
        page: ThreadsPage,
    ) -> Result<Threads, ConversationError> {
        let service = self.agent(agent)?;
        let speaker = Speaker::agent(
            agent,
            &service.display_name().unwrap_or_else(|| agent.to_string()),
        );
        let family = crate::desk_threads::Family::of(&self.0, owner, agent)
            .await
            .inspect_err(|e| {
                tracing::warn!(agent, error = %format!("{e:#}"), "reading a boss's family for its threads failed");
            });
        let store = service.sessions.as_ref();
        let retired = retired_of(&self.0, store, owner, agent).await;
        let floor = store.desk_read_floor(owner).unwrap_or_else(|e| {
            tracing::warn!(agent, error = %e, "reading where a person's reads begin failed");
            None
        });
        let reading = crate::desk_threads::Reading {
            store,
            speaker: &speaker,
            owner,
            floor,
            retired,
        };
        let (mut listed, due) = crate::desk_threads::listed(&reading, &page, |session| {
            service.live_turns.running(session)
        })?;
        if let Some(summarist) = self.2.clone().or_else(summary::installed) {
            let due = match &family {
                Ok(Some(family)) => Some(summary::chosen(due, |d| family.named(&d.parent))),
                Ok(None) => Some(summary::chosen(due, |_| false)),
                Err(_) => None,
            };
            if let Some(due) = due {
                summarist.begin(&service.sessions, agent, owner, due);
            }
        }
        if let Ok(Some(family)) = &family {
            if let Err(e) = family
                .shown(&self.0, owner, agent, &mut listed.threads)
                .await
            {
                tracing::warn!(agent, error = %format!("{e:#}"), "reading what a boss's threads wait on failed");
            }
        }
        Ok(listed)
    }

    pub(crate) fn agent(
        &self,
        agent: &str,
    ) -> Result<Arc<crate::serve::AgentService>, ConversationError> {
        self.0
            .registry
            .get(agent)
            .ok_or_else(|| ConversationError::NotFound(format!("no agent named {agent:?}")))
    }
}

#[async_trait]
impl Conversations for HubConversations {
    async fn page(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        channel: &str,
        cursor: Cursor<'_>,
        limit: usize,
    ) -> Result<Page, ConversationError> {
        let owner = self.person(headers, token).await?;
        let service = self.agent(agent)?;
        if let Some(refused) =
            crate::boss_links::conversation::refused_for(&service, channel, &owner)
        {
            return Err(ConversationError::Forbidden(refused.into()));
        }
        let speaker = Speaker::agent(
            agent,
            &service.display_name().unwrap_or_else(|| agent.to_string()),
        );
        let (mut page, span, mut held) = read_shown(
            service.sessions.as_ref(),
            &speaker,
            &owner,
            channel,
            cursor,
            limit,
            &match workforce_core::desk::dm_thread_parent(channel) {
                Some(_) => HashSet::new(),
                None => inward_of(&self.0, service.sessions.as_ref(), &owner, agent).await,
            },
        )?;
        if let Some(crew) = crate::desk_crew::for_state(&self.0) {
            with_extras(crew.desk(), &mut page).await;
            with_authors(crew.desk(), &mut page).await;
            crate::desk_attachments::with_attachments(
                crew.desk(),
                &speaker,
                channel,
                &owner,
                &mut page,
                span,
                &mut held,
            )
            .await;
        }
        crate::desk_attachments::described(
            Arc::clone(&service.sessions),
            service.agent_id.as_str(),
            &owner,
            &mut page,
            &held,
        )
        .await;
        Ok(page)
    }

    async fn active(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<Active>, ConversationError> {
        let owner = self.person(headers, token).await?;
        let registry = &self.0.registry;
        let mut active = registry
            .agent_ids()
            .iter()
            .filter_map(|id| registry.get(id.as_str()).map(|service| (id, service)))
            .map(|(id, service)| active_of(service.sessions.as_ref(), id.as_str(), &owner, since))
            .collect::<eyre::Result<Vec<_>>>()
            .map_err(|e| ConversationError::Internal(format!("{e:#}")))?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        active.sort_by_key(|a| a.updated_at);
        Ok(active)
    }

    async fn close(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        close: Close,
    ) -> Result<Closed, ConversationError> {
        let owner = self.person(headers, token).await?;
        let service = self.agent(agent)?;
        if !crate::desk_surface::is_room(&close.channel) {
            return Err(ConversationError::Invalid(format!(
                "{:?} is not a Desk room's conversation",
                close.channel
            )));
        }
        crate::desk_surface::close(&service, &owner, &close.channel, &close.undelivered)
            .await
            .map(|copied| Closed { copied })
            .map_err(|e| ConversationError::Internal(format!("{e:#}")))
    }

    /// Only the caller's own DM with `agent` is searched: the person comes
    /// from the request, never from what it asks for.
    async fn search(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        query: &str,
        before: Option<&str>,
        limit: usize,
    ) -> Result<Matches, ConversationError> {
        let owner = self.person(headers, token).await?;
        let service = self.agent(agent)?;
        let speaker = Speaker::agent(
            agent,
            &service.display_name().unwrap_or_else(|| agent.to_string()),
        );
        search(
            service.sessions.as_ref(),
            &speaker,
            &owner,
            query,
            before,
            limit,
            &inward_of(&self.0, service.sessions.as_ref(), &owner, agent).await,
        )
    }

    /// The caller's own threads ([`HubConversations::listed`]).
    async fn threads(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        page: ThreadsPage,
    ) -> Result<Threads, ConversationError> {
        let owner = self.person(headers, token).await?;
        self.listed(&owner, agent, page).await
    }

    /// Every agent here, or the one `search` names, is searched for the
    /// caller's own threads alone: the person comes from the request, never
    /// from what it asks for.
    async fn search_threads(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        search: ThreadsSearch,
    ) -> Result<FoundThreads, ConversationError> {
        let owner = self.person(headers, token).await?;
        let services = match search.agent.as_deref() {
            Some(agent) => vec![self.agent(agent)?],
            None => {
                let registry = &self.0.registry;
                registry
                    .agent_ids()
                    .into_iter()
                    .filter_map(|id| registry.get(id.as_str()))
                    .collect()
            }
        };
        let agents = services
            .iter()
            .map(|service| {
                let agent = service.agent_id.as_str();
                (
                    Speaker::agent(
                        agent,
                        &service.display_name().unwrap_or_else(|| agent.to_string()),
                    ),
                    Arc::clone(&service.sessions),
                )
            })
            .collect();
        threads_found(&self.0, &owner, agents, &search).await
    }

    async fn copy_to_chat(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        copy: CopyToChat,
    ) -> Result<Copied, ConversationError> {
        let caller = caller_of(&self.0, self.1.as_ref(), headers, token).await;
        let owner = desk_person(&self.0, &caller)?;
        let service = self.agent(agent)?;
        let app = match self.1.as_ref() {
            Some(_) => workforce_core::origin::App::Iphone,
            None => {
                let device = caller.device_id.as_deref();
                crate::message_origin::app_of(&self.0, device, DESK_CHANNEL)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %format!("{e:#}"), "which app a reply was copied from couldn't be read");
                        workforce_core::origin::App::Unknown
                    })
            }
        };
        // Its thread has it with how it was put in; the copy doesn't say.
        let origin =
            workforce_core::origin::MessageOrigin::new(app, workforce_core::origin::Mode::Unknown);
        copy_to_dm(
            service.sessions.as_ref(),
            service.agent_id.as_str(),
            &owner,
            copy,
            Some(origin),
        )
    }

    /// The point is the caller's own, so no one moves another's; every
    /// other Desk of theirs is told it moved.
    async fn put_read(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        put: PutRead,
    ) -> Result<ConversationRead, ConversationError> {
        let owner = self.person(headers, token).await?;
        let service = self.agent(agent)?;
        if !is_desk_conversation(&put.channel) {
            return Err(ConversationError::Invalid(format!(
                "{:?} is not a Desk conversation",
                put.channel
            )));
        }
        let store = service.sessions.as_ref();
        let unkept = |e: eyre::Report| ConversationError::Unavailable(format!("{e:#}"));
        // Never later than now: a point from a clock running ahead would
        // count everything until then as read.
        let point = ReadPoint {
            at: put.at.min(Utc::now()),
            message: put.message,
        };
        let moved =
            moved_read(store, agent, &owner, &put.channel, point, put.mark).map_err(unkept)?;
        if moved.is_some() {
            if let Some(push) = crate::session_push::installed() {
                push.read_changed(&owner, agent, &put.channel).await;
            }
        }
        store
            .desk_read(&owner, &put.channel)
            .map_err(unkept)?
            .map(|p| ConversationRead::of(&p))
            .ok_or_else(|| ConversationError::Internal("the read point was not kept".into()))
    }

    async fn message_memories(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        message: &str,
    ) -> Result<Vec<workforce_desk::SavedMemory>, ConversationError> {
        let owner = self.person(headers, token).await?;
        let service = self.agent(agent)?;
        let speaker = crate::desk_delete::speaker(agent, &service);
        let crew = crate::desk_crew::for_state(&self.0);
        let found = crate::desk_delete::persons_message(
            &service,
            &speaker,
            &owner,
            message,
            crew.as_ref().map(|c| c.desk()),
        )
        .await?;
        let saved = crate::desk_delete::memories_of(&service, &owner, &found).await?;
        Ok(crate::desk_delete::listed(&saved))
    }

    async fn delete_message(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        message: &str,
        delete: workforce_desk::Delete,
    ) -> Result<workforce_desk::Deleted, ConversationError> {
        let owner = self.person(headers, token).await?;
        let service = self.agent(agent)?;
        let speaker = crate::desk_delete::speaker(agent, &service);
        let crew = crate::desk_crew::for_state(&self.0);
        let found = crate::desk_delete::persons_message(
            &service,
            &speaker,
            &owner,
            message,
            crew.as_ref().map(|c| c.desk()),
        )
        .await?;
        crate::desk_delete::delete(
            &service,
            service.memory_store.as_deref(),
            &speaker,
            &owner,
            &found,
            delete,
        )
        .await
    }
}

/// Moves `owner`'s point on `channel`, a conversation with `agent` in
/// `store`, to `point` as `mark` says, and past the answers a thread read to
/// its end shows from the DM ([`crate::desk_threads::read_through`]): the
/// point, when it changed.
pub(crate) fn moved_read(
    store: &dyn SessionStore,
    agent: &str,
    owner: &str,
    channel: &str,
    point: ReadPoint,
    mark: Mark,
) -> eyre::Result<Option<ReadPoint>> {
    let through = match mark {
        Mark::Set => None,
        Mark::Advance => {
            let speaker = Speaker::agent(agent, agent);
            crate::desk_threads::read_through(store, &speaker, owner, channel, &point)
                .unwrap_or_else(|e| {
                    tracing::warn!(agent, error = %format!("{e:#}"), "reading the answers a read thread shows failed");
                    None
                })
        }
    };
    store.put_desk_read(owner, channel, &through.unwrap_or(point), mark)
}

/// The Desk conversations `owner` holds with `agent` in `store` whose head
/// changed after `since`, and their DM whenever it has something unread, so
/// a Desk that starts cold gets every count. The DM says how far it is read
/// on a hub that keeps read points; a count that can't be read leaves it
/// listed as before. The person's floor is set at their first listing,
/// whether or not they have a DM yet, so a delivery that starts one later
/// is unread.
fn active_of(
    store: &dyn SessionStore,
    agent: &str,
    owner: &str,
    since: Option<DateTime<Utc>>,
) -> eyre::Result<Vec<Active>> {
    let floor = store.desk_read_floor(owner).unwrap_or_else(|e| {
        tracing::warn!(agent, error = %e, "reading where a person's DM reads begin failed");
        None
    });
    let mut active = Vec::new();
    for s in store
        .list_for_owner_on(owner, DESK_CHANNEL, ACTIVE_SEARCHED)?
        .into_iter()
        .filter(|s| is_desk_conversation(&s.channel) && !s.is_sealed())
    {
        let changed = since.is_none_or(|since| s.updated_at > since);
        let (read, unread) = match (s.channel == DESK_CHANNEL, floor) {
            (true, Some(floor)) => match crate::desk_reads::dm_unread(store, agent, owner, floor) {
                Ok((read, unread)) => (read, Some(unread)),
                Err(e) => {
                    tracing::warn!(agent, error = %e, "counting a DM's unread failed");
                    (None, None)
                }
            },
            _ => (None, None),
        };
        if changed || unread.as_ref().is_some_and(|u| u.count > 0) {
            active.push(Active {
                agent_id: agent.to_string(),
                channel: s.channel,
                updated_at: s.updated_at,
                read,
                unread,
            });
        }
    }
    Ok(active)
}

#[cfg(test)]
mod tests {
    use super::*;

    use workforce_common::session::{InMemorySessionStore, JsonlSessionStore, SessionMessage};

    fn threads_of(
        store: &dyn SessionStore,
        speaker: &Speaker,
        owner: &str,
        retired: &HashMap<String, DateTime<Utc>>,
        running: impl Fn(&str) -> bool,
    ) -> Result<Threads, ConversationError> {
        let reading = crate::desk_threads::Reading {
            store,
            speaker,
            owner,
            floor: None,
            retired: retired.clone(),
        };
        crate::desk_threads::listed(&reading, &ThreadsPage::default(), running).map(|(t, _)| t)
    }

    #[test]
    fn a_dms_threads_are_listed_with_their_replies_and_a_reply_is_copied_to_the_dm() {
        let store = InMemorySessionStore::new();
        let mut dm = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        dm.add_user_message("what shall we ship?", None);
        let parent = dm.messages[0].id.clone();
        store.save(&dm).unwrap();
        store.append_to_archive(&dm.id, &dm.messages[0]).unwrap();
        let channel = workforce_core::desk::dm_thread_channel(&parent);
        let mut thread = store.get_or_create(&channel, ME, "scout").unwrap();
        let reply = thread.add_user_message("the first one", None);
        thread.add_assistant_message("done", 1);
        thread.messages.push(SessionMessage {
            role: MessageRole::Assistant,
            desk: Some(workforce_core::desk::DeskMark {
                reacts_to: Some(reply),
                ..Default::default()
            }),
            ..SessionMessage::user("👍", None, None, None)
        });
        store.save(&thread).unwrap();
        for m in &thread.messages {
            store.append_to_archive(&thread.id, m).unwrap();
        }
        // A thread on no message of the DM is none; nor are another person's,
        // or a room.
        let stray = workforce_core::desk::dm_thread_channel(&uuid::Uuid::new_v4().to_string());
        let mut stray = store.get_or_create(&stray, ME, "scout").unwrap();
        stray.add_user_message("on nothing", None);
        store.save(&stray).unwrap();
        store
            .append_to_archive(&stray.id, &stray.messages[0])
            .unwrap();
        let mut theirs = store
            .get_or_create(&channel, "identity-2", "scout")
            .unwrap();
        theirs.add_user_message("mine", None);
        store.save(&theirs).unwrap();
        store.get_or_create("desk:planning", ME, "scout").unwrap();

        let running = |id: &str| id == thread.id;
        let listed = threads_of(&store, &scout(), ME, &HashMap::new(), running).unwrap();
        assert_eq!(listed.threads.len(), 1);
        let one = &listed.threads[0];
        assert_eq!(
            (one.parent.as_str(), one.replies, one.working),
            (parent.as_str(), 2, true),
            "a reaction is no reply"
        );
        assert_eq!(one.authors, [Author::User, Author::Agent]);
        assert!(
            !threads_of(&store, &scout(), ME, &HashMap::new(), |_| false)
                .unwrap()
                .threads[0]
                .working
        );

        let copied = copy_to_dm(
            &store,
            "scout",
            ME,
            CopyToChat {
                text: " the first one ".into(),
                thread_of: parent.clone(),
            },
            None,
        )
        .unwrap();
        let read = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 10).unwrap();
        let copy = read.messages.iter().find(|m| m.id == copied.id).unwrap();
        assert_eq!(
            (copy.text.as_str(), copy.from),
            ("the first one", Author::User)
        );
        let mark = copy.mark.clone().unwrap();
        assert_eq!(mark.thread_of.as_deref(), Some(parent.as_str()));
        assert!(mark.thread_copy);
        // It's in the DM's context too, and started no turn.
        let head = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        assert!(head.messages.iter().any(|m| m.id == copied.id));
        // The thread's own conversation is untouched.
        let own = page(&store, &scout(), ME, &channel, Cursor::Newest, 10).unwrap();
        assert_eq!(own.messages.len(), 3);

        // A parent found once is remembered, until it is deleted.
        let remembered = || {
            PARENTS_FOUND.lock().unwrap().contains(&(
                ME.to_string(),
                head.id.clone(),
                parent.clone(),
            ))
        };
        assert!(remembered());
        forget_parent(ME, &parent);
        assert!(!remembered());
        assert!(parent_in_dm(&store, &head.id, ME, &parent).unwrap());
        assert!(remembered());

        for thread_of in ["not-an-id", "7a8b4c1e-0000-4000-8000-000000000000"] {
            let refused = copy_to_dm(
                &store,
                "scout",
                ME,
                CopyToChat {
                    text: "x".into(),
                    thread_of: thread_of.into(),
                },
                None,
            );
            assert!(refused.is_err(), "{thread_of}");
        }
    }

    /// `owner`'s DM with scout holding `n` messages, each with a thread of one
    /// reply under it: the messages' ids.
    fn threaded(store: &dyn SessionStore, owner: &str, n: usize) -> Vec<String> {
        let mut dm = store.get_or_create(DESK_CHANNEL, owner, "scout").unwrap();
        (0..n).for_each(|i| {
            dm.add_user_message(&format!("row {i}"), None);
        });
        store.save(&dm).unwrap();
        dm.messages
            .iter()
            .map(|row| {
                store.append_to_archive(&dm.id, row).unwrap();
                let channel = workforce_core::desk::dm_thread_channel(&row.id);
                let mut thread = store.get_or_create(&channel, owner, "scout").unwrap();
                thread.add_assistant_message("on it", 1);
                store.save(&thread).unwrap();
                store
                    .append_to_archive(&thread.id, &thread.messages[0])
                    .unwrap();
                row.id.clone()
            })
            .collect()
    }

    fn parents(threads: &Threads) -> HashSet<String> {
        threads.threads.iter().map(|t| t.parent.clone()).collect()
    }

    /// Writes `text` in the thread on `row` of `owner`'s DM, said by the
    /// person or, when not, by scout.
    fn written(store: &dyn SessionStore, owner: &str, row: &str, text: &str, person: bool) {
        let channel = workforce_core::desk::dm_thread_channel(row);
        let mut thread = store.find(&channel, owner).unwrap().unwrap();
        match person {
            true => thread.add_user_message(text, None),
            false => thread.add_assistant_message(text, 1),
        };
        store.save(&thread).unwrap();
        store
            .append_to_archive(&thread.id, thread.messages.last().unwrap())
            .unwrap();
    }

    /// A thread on a retired row is kept but left out of the listing until
    /// the person writes in it again, whatever else changes it, and the rest
    /// are listed as they were.
    #[test]
    fn threads_on_retired_rows_are_left_out_until_the_person_writes_in_them() {
        let store = InMemorySessionStore::new();
        let rows = threaded(&store, ME, 4);
        let all = threads_of(&store, &scout(), ME, &HashMap::new(), |_| false).unwrap();
        assert_eq!(parents(&all), rows.iter().cloned().collect());

        let since = Utc::now();
        let retired: HashMap<String, DateTime<Utc>> =
            rows[1..].iter().map(|row| (row.clone(), since)).collect();
        let listed = threads_of(&store, &scout(), ME, &retired, |_| false).unwrap();
        assert_eq!(parents(&listed), HashSet::from([rows[0].clone()]));
        assert_eq!(
            listed.threads,
            all.threads
                .iter()
                .filter(|t| t.parent == rows[0])
                .cloned()
                .collect::<Vec<_>>(),
            "the rest unchanged"
        );
        for row in &rows[1..] {
            let kept = workforce_core::desk::dm_thread_channel(row);
            assert!(store.find(&kept, ME).unwrap().is_some(), "nothing deleted");
        }

        std::thread::sleep(std::time::Duration::from_millis(5));
        written(&store, ME, &rows[2], "a turn stopped", false);
        let channel = workforce_core::desk::dm_thread_channel(&rows[2]);
        let mut thread = store.find(&channel, ME).unwrap().unwrap();
        thread.messages.push(SessionMessage {
            desk: Some(workforce_core::desk::DeskMark {
                speaker: Some(workforce_core::desk::DeskSpeaker::Agent {
                    name: "Other".into(),
                }),
                ..Default::default()
            }),
            ..SessionMessage::user("handed over", None, None, None)
        });
        store.save(&thread).unwrap();
        store
            .append_to_archive(&thread.id, thread.messages.last().unwrap())
            .unwrap();
        let channel = workforce_core::desk::dm_thread_channel(&rows[3]);
        let mut thread = store.find(&channel, ME).unwrap().unwrap();
        thread
            .messages
            .push(SessionMessage::user("", None, None, None));
        store.save(&thread).unwrap();
        store
            .append_to_archive(&thread.id, thread.messages.last().unwrap())
            .unwrap();
        written(&store, ME, &rows[1], "is the release out?", true);
        written(&store, ME, &rows[1], "it is", false);
        let listed = threads_of(&store, &scout(), ME, &retired, |_| false).unwrap();
        assert_eq!(
            parents(&listed),
            HashSet::from([rows[0].clone(), rows[1].clone(), rows[3].clone()]),
            "written in since by the person, a reply whose files were dropped too, never by another agent or a stopped turn"
        );
        assert_eq!(listed.threads.len(), 3, "counted once each");
        let answered = listed.threads.iter().find(|t| t.parent == rows[1]).unwrap();
        assert_eq!(answered.replies, 3);
    }

    /// The thread on the one row of `ME`'s DM, retired at `at`, is listed.
    fn listed_retired_at(store: &dyn SessionStore, row: &str, at: DateTime<Utc>) -> bool {
        let retired = HashMap::from([(row.to_string(), at)]);
        threads_of(store, &scout(), ME, &retired, |_| false)
            .unwrap()
            .threads
            .iter()
            .any(|t| t.parent == row)
    }

    /// The person's reply in an older, sealed session of a retired thread,
    /// beneath more of the agent's rows than a page holds, keeps it listed.
    #[test]
    fn a_reply_in_a_sealed_session_beneath_a_page_keeps_a_retired_thread_listed() {
        let store = InMemorySessionStore::new();
        let row = threaded(&store, ME, 1).remove(0);
        let channel = workforce_core::desk::dm_thread_channel(&row);
        let since = Utc::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        written(&store, ME, &row, "is it out?", true);
        let mut sealed = store.find(&channel, ME).unwrap().unwrap();
        sealed.seal();
        store.save(&sealed).unwrap();
        let mut successor = store.get_or_create(&channel, ME, "scout").unwrap();
        assert_ne!(successor.id, sealed.id);
        successor.set_prev_session_id(&sealed.id);
        (0..=workforce_desk::conversations::PAGE_MAX).for_each(|i| {
            successor.add_assistant_message(&format!("step {i}"), 1);
        });
        store.save(&successor).unwrap();
        successor
            .messages
            .iter()
            .for_each(|m| store.append_to_archive(&successor.id, m).unwrap());

        assert!(listed_retired_at(&store, &row, since));
        let answered = sealed.messages.last().unwrap().timestamp;
        assert!(
            !listed_retired_at(&store, &row, answered + chrono::TimeDelta::seconds(3)),
            "retired after it"
        );
    }

    /// The person's reply a moment before the boss store stamped its
    /// retirement is read as after it, the two clocks being apart.
    #[test]
    fn a_reply_within_the_clocks_drift_of_a_retirement_keeps_its_thread_listed() {
        let store = InMemorySessionStore::new();
        let row = threaded(&store, ME, 1).remove(0);
        written(&store, ME, &row, "is it out?", true);
        let channel = workforce_core::desk::dm_thread_channel(&row);
        let said = store
            .find(&channel, ME)
            .unwrap()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .timestamp;
        assert!(listed_retired_at(
            &store,
            &row,
            said + chrono::TimeDelta::seconds(1)
        ));
        assert!(!listed_retired_at(
            &store,
            &row,
            said + CLOCKS_APART + chrono::TimeDelta::seconds(1)
        ));
    }

    /// A second listing with nothing changed reads no archive page for the
    /// retired threads, and the next still shows one the person has since
    /// written in, which nothing else written there does.
    #[test]
    fn a_retired_thread_is_not_read_again_until_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path()).unwrap();
        let rows = threaded(&store, ME, 2);
        // Retired long enough ago that every thread has changed since.
        let since = Utc::now() - chrono::TimeDelta::seconds(10);
        let retired: HashMap<String, DateTime<Utc>> =
            rows.iter().map(|row| (row.clone(), since)).collect();
        let listed = || threads_of(&store, &scout(), ME, &retired, |_| false).unwrap();
        let left = || {
            let mut left = crate::desk_threads::retired_left(&store, ME, &retired).unwrap();
            left.sort();
            left
        };
        let mut all = rows.clone();
        all.sort();

        assert!(listed().threads.is_empty());
        assert_eq!(left(), all);
        let read = store.archive_pages_read();
        assert!(read > 0, "the first listing reads them");
        assert!(listed().threads.is_empty());
        assert_eq!(left(), all);
        assert_eq!(store.archive_pages_read(), read, "nothing changed");

        written(&store, ME, &rows[0], "done", false);
        assert!(listed().threads.is_empty(), "not the person's");
        written(&store, ME, &rows[0], "is it out?", true);
        assert_eq!(parents(&listed()), HashSet::from([rows[0].clone()]));
        assert_eq!(left(), [rows[1].clone()]);
    }

    /// Two people's threads on a row of the same name, with each of two
    /// agents: what is kept of one never answers for another.
    #[test]
    fn like_named_retired_threads_never_answer_for_each_other() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let stores = dirs
            .each_ref()
            .map(|dir| JsonlSessionStore::new(dir.path()).unwrap());
        let row = uuid::Uuid::new_v4().to_string();
        let channel = workforce_core::desk::dm_thread_channel(&row);
        let people = [ME, "identity-2"];
        // Retired long enough ago that every thread has changed since.
        let since = Utc::now() - chrono::TimeDelta::seconds(10);
        let retired = HashMap::from([(row.clone(), since)]);
        for store in &stores {
            for owner in people {
                let mut thread = store.get_or_create(&channel, owner, "scout").unwrap();
                thread.add_assistant_message("on it", 1);
                store.save(&thread).unwrap();
                store
                    .append_to_archive(&thread.id, &thread.messages[0])
                    .unwrap();
            }
        }
        let left = || {
            stores.each_ref().map(|store| {
                people.map(|owner| {
                    !crate::desk_threads::retired_left(store, owner, &retired)
                        .unwrap()
                        .is_empty()
                })
            })
        };
        assert_eq!(left(), [[true, true], [true, true]]);
        let read = || stores.each_ref().map(|store| store.archive_pages_read());
        let first = read();
        assert_eq!(left(), [[true, true], [true, true]]);
        assert_eq!(read(), first, "each is kept");
        written(&stores[1], "identity-2", &row, "is it out?", true);
        assert_eq!(left(), [[true, true], [true, false]]);
        assert_eq!(left(), [[true, true], [true, false]], "and as kept");
    }

    /// Every page Desk reads of a boss's threads, `limit` at a time from the
    /// first.
    async fn paged(
        conversations: &HubConversations,
        headers: &HeaderMap,
        limit: usize,
    ) -> Vec<Threads> {
        let mut pages: Vec<Threads> = Vec::new();
        loop {
            let before = match pages.last() {
                Some(last) => match &last.next {
                    Some(next) => Some(next.parse().unwrap()),
                    None => break,
                },
                None => None,
            };
            let got = conversations
                .threads(headers, None, "scout", ThreadsPage { before, limit })
                .await
                .unwrap();
            assert_eq!(got.more, got.next.is_some(), "a next page only when more");
            pages.push(got);
        }
        pages
    }

    /// The listing Desk reads leaves out, on every page and with every page
    /// full, the work channels the person's boss retired: the newest thread,
    /// written in since by the boss alone, the oldest, one with nothing said
    /// in it and one of a main set aside. It lists one a helper took up
    /// beside its retired channel, on the person's words in its thread, as
    /// the helper's, one the person wrote in
    /// since, a retired plain thread and a thread with no child at all. What
    /// it read with, the rows, and the folder the sessions are in, gone once
    /// that is dropped.
    async fn retired_channels_are_on_no_page(
        store: Arc<dyn crate::boss::store::BossStore>,
    ) -> (HubConversations, HeaderMap, Vec<String>, tempfile::TempDir) {
        use crate::boss::store::WorkItem;
        use crate::boss::BossKey;
        let dir = tempfile::tempdir().unwrap();
        let (scout, _llm) = crate::desk_attachments::tests::agent(
            dir.path(),
            "scout",
            "Seen.",
            std::time::Duration::ZERO,
        )
        .await;
        let (state, [(alice, token), _]) = crate::desk_attachments::tests::gateway(&scout);
        let bosses = crate::boss::Bosses::local(store);
        let state = Arc::new(GatewayState {
            boss: Some(bosses.clone()),
            ..Arc::try_unwrap(state)
                .ok()
                .expect("the gateway's only handle")
        });
        let sessions = scout.sessions.as_ref();
        let rows = threaded(sessions, &alice, 8);
        let empty = {
            let mut dm = sessions.find(DESK_CHANNEL, &alice).unwrap().unwrap();
            let row = dm.add_user_message("row empty", None);
            sessions.save(&dm).unwrap();
            sessions
                .append_to_archive(&dm.id, dm.messages.last().unwrap())
                .unwrap();
            let thread = sessions
                .get_or_create(
                    &workforce_core::desk::dm_thread_channel(&row),
                    &alice,
                    "scout",
                )
                .unwrap();
            sessions.save(&thread).unwrap();
            row
        };
        let store = bosses.store.as_ref();
        let ensured = async |scope: &str| {
            store
                .ensure(
                    uuid::Uuid::new_v4(),
                    &BossKey {
                        scope: scope.to_string(),
                        ..BossKey::main("scout", alice.as_str())
                    },
                )
                .await
                .unwrap()
        };
        let main = ensured(BossKey::MAIN).await;
        let aside = ensured(
            format!(
                "{}{}old",
                BossKey::MAIN,
                crate::boss::conversation::SET_ASIDE
            )
            .as_str(),
        )
        .await;
        let now = Utc::now();
        let work = async |on: &crate::boss::store::Conversation, title: String| {
            store
                .add_item(&WorkItem {
                    title,
                    ..crate::boss::work::blank(uuid::Uuid::new_v4(), on.id, now, now)
                })
                .await
                .unwrap()
                .id
        };
        let channel = async |on: &crate::boss::store::Conversation, row: &str| {
            let item = work(on, format!("Work on {row}")).await;
            store
                .ensure_child(uuid::Uuid::new_v4(), on, Some(item), row)
                .await
                .unwrap()
        };
        for row in [&rows[0], &rows[2], &rows[5], &rows[6], &rows[7], &empty] {
            channel(&main, row.as_str()).await;
        }
        channel(&aside, rows[4].as_str()).await;
        store
            .ensure_child(uuid::Uuid::new_v4(), &main, None, &rows[3])
            .await
            .unwrap();
        for of in [main.id, aside.id] {
            assert!(!crate::boss::channels::retire(&bosses, of)
                .await
                .unwrap()
                .is_empty());
        }
        let ask = store
            .add_item(&WorkItem {
                title: "Ship the importer".into(),
                source: Some(format!("asked:thread:{}:importer", rows[6])),
                ..crate::boss::work::blank(uuid::Uuid::new_v4(), main.id, now, now)
            })
            .await
            .unwrap()
            .id;
        store
            .name_item(ask, main.id, "Importer")
            .await
            .unwrap()
            .unwrap();
        store
            .ensure_helper(uuid::Uuid::new_v4(), &main, ask, &rows[6])
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        written(sessions, &alice, &rows[2], "is it out?", true);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        written(sessions, &alice, &rows[7], "Still on it.", false);

        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let conversations = HubConversations::new(Arc::clone(&state));
        let pages = paged(&conversations, &headers, 1).await;
        let listed: Vec<&workforce_desk::Thread> = pages.iter().flat_map(|p| &p.threads).collect();
        assert_eq!(
            listed
                .iter()
                .map(|t| t.parent.clone())
                .collect::<HashSet<_>>(),
            HashSet::from([1, 2, 3, 6].map(|i| rows[i].clone()))
        );
        assert!(
            listed.windows(2).all(|w| w[0].key() > w[1].key()),
            "each listed once, newest first"
        );
        assert_eq!(listed[0].parent, rows[2], "written in since");
        assert_eq!(
            pages.iter().map(|p| p.more).collect::<Vec<_>>(),
            [true, true, true, false],
            "a page of one for each, none past the last listed counted"
        );
        for (limit, sizes) in [(2, vec![2, 2]), (3, vec![3, 1])] {
            let pages = paged(&conversations, &headers, limit).await;
            assert_eq!(
                pages.iter().map(|p| p.threads.len()).collect::<Vec<_>>(),
                sizes,
                "{limit} a page"
            );
            assert_eq!(
                pages.iter().flat_map(|p| &p.threads).collect::<Vec<_>>(),
                listed,
                "{limit} a page"
            );
        }
        let helped = listed.iter().find(|t| t.parent == rows[6]).unwrap();
        assert_eq!(
            helped.name.as_deref(),
            Some("Importer"),
            "the helper's ask's name, not its retired channel's"
        );
        let written_in = listed.iter().find(|t| t.parent == rows[2]).unwrap();
        assert!(
            written_in
                .name
                .as_deref()
                .is_some_and(|n| n.starts_with("Work on ")),
            "an unnamed item's title: {written_in:?}"
        );
        let whole = paged(
            &conversations,
            &headers,
            workforce_desk::conversations::THREADS_MAX,
        )
        .await;
        assert_eq!(whole.len(), 1);
        assert_eq!(
            whole[0].threads,
            listed.into_iter().cloned().collect::<Vec<_>>()
        );
        (conversations, headers, rows, dir)
    }

    /// [`retired_channels_are_on_no_page`] on a memory store, and every
    /// thread with something said in it listed, a page full at a time, once
    /// the store can't be read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bosss_retired_channels_are_left_out_of_its_listing() {
        let memory = Arc::new(crate::boss::store::MemoryBossStore::default());
        let (conversations, headers, rows, _dir) =
            retired_channels_are_on_no_page(memory.clone()).await;
        memory.fail_people_reads();
        let pages = paged(&conversations, &headers, 3).await;
        assert_eq!(
            pages.iter().map(|p| p.threads.len()).collect::<Vec<_>>(),
            [3, 3, 2]
        );
        assert_eq!(
            pages
                .iter()
                .flat_map(|p| p.threads.iter().map(|t| t.parent.clone()))
                .collect::<HashSet<_>>(),
            rows.into_iter().collect(),
            "none left out when the boss store can't be read"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bosss_retired_channels_are_left_out_of_its_listing_in_postgres() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::boss::store::postgres::PostgresBossStore;
        let ran = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&ran);
        workforce_postgres::test_support::with_test_pool(
            PostgresBossStore::build_pool,
            |pool| async move {
                retired_channels_are_on_no_page(Arc::new(
                    PostgresBossStore::with_pool(pool).await.expect("store"),
                ))
                .await;
                reached.store(true, Ordering::SeqCst);
            },
        )
        .await;
        assert!(
            ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok(),
            "the Postgres test body ran"
        );
    }

    /// A search of the person's threads, as its route runs it, finds every
    /// agent's or the one it names alone, never a retired channel's thread
    /// the listing leaves out nor a boss's working note, asides and
    /// finished threads asked for.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_of_threads_finds_no_retired_channel_nor_working_note_and_one_agents_alone() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use workforce_common::session_postgres::PostgresSessionStore;
        let ran = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&ran);
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let dir = tempfile::tempdir().unwrap();
                let (scout, _llm) = crate::desk_attachments::tests::agent(
                    dir.path(),
                    "scout",
                    "Seen.",
                    std::time::Duration::ZERO,
                )
                .await;
                let (state, [(alice, _), _]) = crate::desk_attachments::tests::gateway(&scout);
                let memory: Arc<dyn crate::boss::store::BossStore> =
                    Arc::new(crate::boss::store::MemoryBossStore::default());
                let bosses = crate::boss::Bosses::local(memory);
                let state = GatewayState {
                    boss: Some(bosses.clone()),
                    ..Arc::try_unwrap(state)
                        .ok()
                        .expect("the gateway's only handle")
                };
                let scouts: Arc<dyn SessionStore> =
                    PostgresSessionStore::with_pool(pool.clone(), "scout")
                        .await
                        .expect("store");
                let finchs: Arc<dyn SessionStore> =
                    PostgresSessionStore::with_shared_pool(pool, "finch");
                let threaded = |store: &dyn SessionStore,
                                agent: &str,
                                asked: &str,
                                replies: &[SessionMessage]| {
                    let dm = store.get_or_create(DESK_CHANNEL, &alice, agent).unwrap();
                    let row = SessionMessage::user(asked, None, None, None);
                    store.append_to_archive(&dm.id, &row).unwrap();
                    let thread = store
                        .get_or_create(
                            &workforce_core::desk::dm_thread_channel(&row.id),
                            &alice,
                            agent,
                        )
                        .unwrap();
                    for reply in replies {
                        store.append_to_archive(&thread.id, reply).unwrap();
                    }
                    row.id
                };
                let said = |text: &str| SessionMessage {
                    role: workforce_common::session::MessageRole::Assistant,
                    ..SessionMessage::user(text, None, None, None)
                };
                let working = SessionMessage {
                    desk: Some(workforce_core::desk::DeskMark {
                        note: true,
                        ..Default::default()
                    }),
                    ..said("quarry quarry quarry workings")
                };
                let (shipped, answer, finchs_answer) = (
                    said("the quarry shipped"),
                    said("the quarry is open"),
                    said("a quarry from finch"),
                );
                let retired = threaded(scouts.as_ref(), "scout", "the release", &[shipped]);
                let open = threaded(
                    scouts.as_ref(),
                    "scout",
                    "the importer",
                    &[working, answer.clone()],
                );
                let finch = threaded(
                    finchs.as_ref(),
                    "finch",
                    "the deploy",
                    std::slice::from_ref(&finchs_answer),
                );
                let store = bosses.store.as_ref();
                let main = store
                    .ensure(
                        uuid::Uuid::new_v4(),
                        &crate::boss::BossKey::main("scout", alice.as_str()),
                    )
                    .await
                    .unwrap();
                let now = Utc::now();
                let item = store
                    .add_item(&crate::boss::store::WorkItem {
                        title: "Release".into(),
                        ..crate::boss::work::blank(uuid::Uuid::new_v4(), main.id, now, now)
                    })
                    .await
                    .unwrap();
                store
                    .ensure_child(uuid::Uuid::new_v4(), &main, Some(item.id), &retired)
                    .await
                    .unwrap();
                assert!(!crate::boss::channels::retire(&bosses, main.id)
                    .await
                    .unwrap()
                    .is_empty());

                let agents = || {
                    vec![
                        (Speaker::agent("scout", "Scout"), Arc::clone(&scouts)),
                        (Speaker::agent("finch", "Finch"), Arc::clone(&finchs)),
                    ]
                };
                let found = async |agent: Option<&str>| {
                    let search = ThreadsSearch {
                        query: "quarry".into(),
                        agent: agent.map(str::to_string),
                        by: None,
                        thread: None,
                        before: None,
                        after: None,
                        finished: true,
                        notes: true,
                        limit: 10,
                        cursor: None,
                    };
                    let mut found: Vec<(String, String, Vec<String>)> =
                        threads_found(&state, &alice, agents(), &search)
                            .await
                            .unwrap()
                            .threads
                            .into_iter()
                            .map(|t| {
                                let said = t.matches.into_iter().map(|m| m.id).collect();
                                (t.agent, t.parent, said)
                            })
                            .collect();
                    found.sort();
                    found
                };
                let theirs = |agent: &str, parent: &str, said: &str| {
                    (
                        agent.to_string(),
                        parent.to_string(),
                        vec![said.to_string()],
                    )
                };
                let (scouts_found, finchs_found) = (
                    theirs("scout", &open, &answer.id),
                    theirs("finch", &finch, &finchs_answer.id),
                );
                assert_eq!(
                    found(None).await,
                    [finchs_found.clone(), scouts_found.clone()],
                    "every agent's, none retired, no working note"
                );
                assert_eq!(found(Some("scout")).await, [scouts_found]);
                assert_eq!(found(Some("finch")).await, [finchs_found]);
                reached.store(true, Ordering::SeqCst);
            },
        )
        .await;
        assert!(
            ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok(),
            "the Postgres test body ran"
        );
    }

    /// A boss reads the person's reply in a thread from the thread, so the
    /// copy in its conversation's DM is shown there and never read again.
    #[test]
    fn a_reply_copied_to_a_bosss_conversation_is_shown_alone() {
        let store = InMemorySessionStore::new();
        let mut dm = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        dm.add_user_message("what shall we ship?", None);
        let parent = dm.messages[0].id.clone();
        store.save(&dm).unwrap();
        let aloud = Some(crate::message_origin::of_phone(true));
        let copy = || CopyToChat {
            text: "the first one".into(),
            thread_of: parent.clone(),
        };
        let replayed = |id: &str| {
            store
                .get(&dm.id)
                .unwrap()
                .unwrap()
                .messages
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .is_replayed()
        };

        let ordinary = copy_to_dm(&store, "scout", ME, copy(), aloud).unwrap();
        assert!(replayed(&ordinary.id), "an ordinary DM's agent reads it");
        let kept = store.get(&dm.id).unwrap().unwrap();
        let kept = kept.messages.iter().find(|m| m.id == ordinary.id);
        assert_eq!(kept.and_then(|m| m.origin), aloud);

        store
            .merge_metadata(
                &dm.id,
                serde_json::Map::from_iter([(
                    workforce_common::session::BOSS_KEY.to_string(),
                    serde_json::json!({ "agent": "scout", "person": ME, "scope": "main" }),
                )]),
                &[],
            )
            .unwrap();
        let bossed = copy_to_dm(&store, "scout", ME, copy(), aloud).unwrap();
        assert!(!replayed(&bossed.id), "the boss has it from its thread");
    }

    #[test]
    fn a_message_that_starts_a_thread_is_its_parent_in_the_dm_and_shown_once() {
        let store = InMemorySessionStore::new();
        let parent = uuid::Uuid::new_v4().to_string();
        let channel = workforce_core::desk::dm_thread_channel(&parent);
        // The thread's turn holds the person's message as its question, under
        // the id it was sent with, and answers it there.
        let mut thread = store.get_or_create(&channel, ME, "scout").unwrap();
        thread.add_user_message("what shall we ship?", Some(&parent));
        store.save(&thread).unwrap();
        store
            .append_to_archive(&thread.id, &thread.messages[0])
            .unwrap();
        let file = workforce_core::desk::DeskFile {
            artifact_id: "art-1".into(),
            agent_id: "scout".into(),
            filename: "plan.md".into(),
            media_type: "text/markdown".into(),
            size: 3,
            width: None,
            height: None,
            caption: None,
        };
        for _ in 0..2 {
            start_thread(
                &store,
                "scout",
                ME,
                &parent,
                " what shall we ship? ",
                vec![file.clone()],
                None,
            )
            .unwrap();
        }

        let dm = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 10).unwrap();
        assert_eq!(
            texts(&dm),
            [("what shall we ship?", Author::User)],
            "kept once"
        );
        let top = &dm.messages[0];
        assert_eq!(
            (top.id.as_str(), top.client_id.as_deref()),
            (parent.as_str(), Some(parent.as_str()))
        );
        let mark = top.mark.clone().unwrap();
        assert!(mark.starts_thread);
        assert_eq!(mark.thread_of, None, "a message of the DM, not a copy");
        assert_eq!(top.attachments.len(), 1);
        let head = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        assert!(
            head.messages.iter().any(|m| m.id == parent),
            "in the DM's context"
        );

        // Not listed while its first turn runs, before any reply.
        let running = |id: &str| id == thread.id;
        assert!(threads_of(&store, &scout(), ME, &HashMap::new(), running)
            .unwrap()
            .threads
            .is_empty());
        let mut thread = store.get(&thread.id).unwrap().unwrap();
        thread.add_assistant_message("the importer", 1);
        store.save(&thread).unwrap();
        store
            .append_to_archive(&thread.id, thread.messages.last().unwrap())
            .unwrap();

        // The thread reads as its replies, the question shown in the DM alone.
        let own = page(&store, &scout(), ME, &channel, Cursor::Newest, 10).unwrap();
        assert_eq!(texts(&own), [("the importer", Author::Agent)]);
        let listed = threads_of(&store, &scout(), ME, &HashMap::new(), |_| false).unwrap();
        assert_eq!(listed.threads.len(), 1);
        assert_eq!(
            (listed.threads[0].parent.as_str(), listed.threads[0].replies),
            (parent.as_str(), 1)
        );
        assert_eq!(listed.threads[0].authors, [Author::Agent]);
        let working = threads_of(&store, &scout(), ME, &HashMap::new(), running).unwrap();
        assert!(working.threads[0].working);
        // Nor is a page of the thread read around it.
        let question = thread
            .messages
            .iter()
            .find(|m| m.role == MessageRole::User)
            .unwrap();
        assert!(page(
            &store,
            &scout(),
            ME,
            &channel,
            Cursor::Around(&question.id),
            10
        )
        .is_err());
    }

    const ME: &str = "identity-1";

    fn scout() -> Speaker {
        Speaker::agent("scout", "Scout")
    }

    fn texts(page: &Page) -> Vec<(&str, Author)> {
        page.messages
            .iter()
            .map(|m| (m.text.as_str(), m.from))
            .collect()
    }

    /// One exchange as a turn leaves it: the question, its tool rows, the
    /// answer.
    fn exchange(store: &dyn SessionStore, n: usize) {
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        session.add_user_message(&format!("question {n}"), None);
        session.messages.push(SessionMessage::tool(
            "notes",
            &serde_json::json!({}),
            &serde_json::json!("ok"),
            true,
            1,
            None,
        ));
        session.add_assistant_message(&format!("answer {n}"), 5);
        store.save(&session).unwrap();
    }

    #[test]
    fn the_conversation_is_what_was_said_without_tool_rows_or_hub_notes() {
        let store = InMemorySessionStore::new();
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        session.add_system_message("## Your Identity");
        session.add_user_message("what model are you on?", None);
        session.messages.push(SessionMessage::tool(
            "settings",
            &serde_json::json!({}),
            &serde_json::json!("{}"),
            true,
            62,
            None,
        ));
        session.add_assistant_message("", 0);
        session.add_user_message(
            "[System note: context was compacted. 4 messages were summarised.]",
            None,
        );
        session.add_user_message(
            &format!("{}\nearlier", workforce_agent::rollover::CARRYOVER_PREFIX),
            None,
        );
        session.add_assistant_message(
            "I'm on **gpt-6-luna**.\n\n```chart\n{\"type\":\"bar\"}\n```",
            9,
        );
        store.save(&session).unwrap();
        let page = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 200).unwrap();
        assert_eq!(
            texts(&page),
            [
                ("what model are you on?", Author::User),
                (
                    "I'm on **gpt-6-luna**.\n\n```chart\n{\"type\":\"bar\"}\n```",
                    Author::Agent
                ),
            ]
        );
        assert!(!page.more);
        assert_eq!(page.messages[0].author, Speaker::you());
        assert_eq!(page.messages[1].author, scout());
        assert_eq!(page.messages[0].id, session.messages[1].id);
        assert_eq!(page.messages[0].at, session.messages[1].timestamp);
    }

    #[test]
    fn nobody_elses_conversation_and_no_conversation_read_as_empty_and_create_nothing() {
        let store = InMemorySessionStore::new();
        exchange(&store, 0);
        assert_eq!(
            page(
                &store,
                &scout(),
                "identity-2",
                DESK_CHANNEL,
                Cursor::Newest,
                200
            )
            .unwrap(),
            Page::default()
        );
        assert!(store.find(DESK_CHANNEL, "identity-2").unwrap().is_none());
        let mut room = store.get_or_create("desk:release", ME, "scout").unwrap();
        room.add_user_message("in the room", None);
        store.save(&room).unwrap();
        let mine = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 200).unwrap();
        assert_eq!(mine.messages.len(), 2, "a room is not the DM");
    }

    #[test]
    fn pages_walk_back_through_before_until_nothing_more_remains() {
        let store = InMemorySessionStore::new();
        for n in 0..5 {
            exchange(&store, n);
        }
        let newest = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 4).unwrap();
        assert_eq!(
            texts(&newest),
            [
                ("question 3", Author::User),
                ("answer 3", Author::Agent),
                ("question 4", Author::User),
                ("answer 4", Author::Agent),
            ]
        );
        assert!(newest.more);
        let older = page(
            &store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Before(&newest.messages[0].id),
            4,
        )
        .unwrap();
        assert_eq!(older.messages[0].text, "question 1");
        assert_eq!(older.messages[3].text, "answer 2");
        assert!(older.more);
        let oldest = page(
            &store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Before(&older.messages[0].id),
            4,
        )
        .unwrap();
        assert_eq!(
            texts(&oldest),
            [("question 0", Author::User), ("answer 0", Author::Agent)]
        );
        assert!(!oldest.more);
        let refused = page(
            &store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Before("not-a-message"),
            4,
        )
        .unwrap_err();
        assert!(
            matches!(refused, ConversationError::Invalid(_)),
            "{refused}"
        );
    }

    #[test]
    fn a_secret_reads_as_it_reads_live() {
        let store = InMemorySessionStore::new();
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        session.add_assistant_message(
            "the key is AKIAIOSFODNN7EXAMPLE and the secret wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            5,
        );
        store.save(&session).unwrap();
        let text = &page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 10)
            .unwrap()
            .messages[0]
            .text;
        assert!(!text.contains("AKIAIOSFODNN7EXAMPLE"), "{text}");
    }

    /// The hub's own store: pages walk back the same whether the messages
    /// are in the archive yet or only in the session.
    /// The DM's listing says what is unread after the person's point, and
    /// once they read it, nothing; a hub whose sessions keep no points says
    /// neither, and a room's conversation never.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dm_is_listed_with_its_unread_until_its_point_passes_it() {
        use workforce_common::channels::desk::{Mark, ReadPoint};
        use workforce_common::session_postgres::PostgresSessionStore;
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool, "scout")
                    .await
                    .expect("store");
                assert!(
                    active_of(store.as_ref(), "scout", ME, None)
                        .unwrap()
                        .is_empty(),
                    "no DM yet, and the first listing sets where reads begin"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                exchange(store.as_ref(), 0);
                exchange(store.as_ref(), 1);
                let listed = active_of(store.as_ref(), "scout", ME, None).unwrap();
                let dm = listed.iter().find(|a| a.channel == DESK_CHANNEL).unwrap();
                let unread = dm.unread.clone().unwrap();
                assert_eq!(
                    (unread.count, unread.for_you, dm.read.clone()),
                    (2, 2, None)
                );
                let last = unread.last.unwrap();
                store
                    .put_desk_read(
                        ME,
                        DESK_CHANNEL,
                        &ReadPoint {
                            at: last.at,
                            message: last.message_id.clone(),
                        },
                        Mark::Advance,
                    )
                    .unwrap();
                let later = Utc::now();
                let listed = active_of(store.as_ref(), "scout", ME, Some(later)).unwrap();
                assert!(listed.is_empty(), "read, and unchanged since: not listed");
                let listed = active_of(store.as_ref(), "scout", ME, None).unwrap();
                let dm = &listed[0];
                assert_eq!(dm.unread.as_ref().unwrap().count, 0);
                assert_eq!(dm.read.as_ref().unwrap().message_id, last.message_id);
                assert_eq!(
                    serde_json::to_value(dm).unwrap()["unread"]["last"]["message_id"],
                    serde_json::json!(last.message_id)
                );
            },
        )
        .await;
        let memory = InMemorySessionStore::new();
        exchange(&memory, 0);
        let listed = active_of(&memory, "scout", ME, None).unwrap();
        assert_eq!(
            (listed[0].read.clone(), listed[0].unread.clone()),
            (None, None)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn on_postgres_pages_walk_back_from_the_archive_or_the_live_session() {
        use workforce_common::session_postgres::PostgresSessionStore;
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool, "scout")
                    .await
                    .expect("store");
                for n in 0..3 {
                    exchange(store.as_ref(), n);
                }
                let walk = |store: &dyn SessionStore| {
                    let newest =
                        page(store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 4).unwrap();
                    assert_eq!(newest.messages[0].text, "question 1");
                    assert!(newest.more);
                    let oldest = page(
                        store,
                        &scout(),
                        ME,
                        DESK_CHANNEL,
                        Cursor::Before(&newest.messages[0].id),
                        4,
                    )
                    .unwrap();
                    assert_eq!(
                        texts(&oldest),
                        [("question 0", Author::User), ("answer 0", Author::Agent)]
                    );
                    assert!(!oldest.more);
                };
                walk(store.as_ref());
                let session = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
                for message in &session.messages {
                    store.append_to_archive(&session.id, message).unwrap();
                }
                walk(store.as_ref());
            },
        )
        .await;
    }

    /// On postgres every kept row reads with its place in the archive, in
    /// the order they were kept, and what the person sent with the id their
    /// client gave it; a turn's failure reads as the agent's, marked failed
    /// and pointing at the question it failed on.
    #[tokio::test(flavor = "multi_thread")]
    async fn on_postgres_each_row_reads_with_its_client_id_and_archive_order() {
        use workforce_common::channels::desk::DeskMark;
        use workforce_common::session_postgres::PostgresSessionStore;
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool, "scout")
                    .await
                    .expect("store");
                let asked = uuid::Uuid::new_v4();
                let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
                session.add_user_message("the question", Some(&asked.to_string()));
                session.add_user_message("sent now", Some("c-2"));
                store.save(&session).unwrap();
                for message in &session.messages {
                    store.append_to_archive(&session.id, message).unwrap();
                }
                let mut failure = SessionMessage::tool(
                    "x",
                    &serde_json::json!({}),
                    &serde_json::json!(""),
                    false,
                    0,
                    None,
                );
                failure.role = MessageRole::Assistant;
                failure.tool_data = None;
                failure.content = "Agent error: no first token".into();
                failure.desk = Some(DeskMark {
                    in_reply_to: Some(asked),
                    failed: true,
                    ..DeskMark::default()
                });
                store.append_to_archive(&session.id, &failure).unwrap();

                let read = page(
                    store.as_ref(),
                    &scout(),
                    ME,
                    DESK_CHANNEL,
                    Cursor::Newest,
                    10,
                )
                .unwrap();
                let ids: Vec<Option<&str>> = read
                    .messages
                    .iter()
                    .map(|m| m.client_id.as_deref())
                    .collect();
                let asked_id = asked.to_string();
                assert_eq!(ids, [Some(asked_id.as_str()), Some("c-2"), None]);
                let seqs: Vec<i64> = read
                    .messages
                    .iter()
                    .map(|m| m.seq.expect("every kept row is numbered"))
                    .collect();
                assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
                let failed = read.messages[2].mark.clone().unwrap();
                assert!(failed.failed);
                assert_eq!(failed.in_reply_to, Some(asked));
                assert_eq!(read.messages[2].from, Author::Agent);
                let wire = serde_json::to_value(&read.messages[0]).unwrap();
                assert_eq!(wire["client_id"], asked_id.as_str());
                assert!(wire["seq"].is_i64(), "{wire}");
            },
        )
        .await;
    }

    /// A room's conversation pages forward after a message Desk already
    /// placed, across a rollover, and each message carries its place.
    /// Each page covers the time between its neighbours, so the files that
    /// are messages of their own are each read on exactly one page.
    #[test]
    fn a_page_spans_the_time_between_its_neighbours() {
        let store = InMemorySessionStore::new();
        for n in 0..5 {
            exchange(&store, n);
        }
        let read_at = |cursor| read(&store, &scout(), ME, DESK_CHANNEL, cursor, 4).unwrap();
        let (newest, span) = read_at(Cursor::Newest);
        assert_eq!(
            span,
            Span {
                after: Some(newest.messages[0].at),
                before: None
            }
        );
        let (older, span) = read_at(Cursor::Before(&newest.messages[0].id));
        assert_eq!(
            span,
            Span {
                after: Some(older.messages[0].at),
                before: Some(newest.messages[0].at)
            }
        );
        let (oldest, span) = read_at(Cursor::Before(&older.messages[0].id));
        assert_eq!(
            span.after, None,
            "the oldest page reaches back to the start"
        );
        let (forward, span) = read_at(Cursor::After(&oldest.messages[0].id));
        assert!(forward.more);
        assert_eq!(
            span,
            Span {
                after: Some(oldest.messages[0].at),
                before: Some(forward.messages[3].at)
            }
        );
    }

    /// A person's message as the hub saved one before its mark carried its
    /// files: `attachments` of the fields a session keeps, and nothing else.
    fn held(store: &dyn SessionStore, text: &str, files: &[(&str, &str)]) {
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        session.add_user_message_with_attachments(
            text,
            None,
            Some(
                files
                    .iter()
                    .map(|(name, id)| SessionAttachment {
                        data: "aW5saW5lIGJ5dGVz".into(),
                        ..SessionAttachment::from_artifact(*name, "image/png", *id)
                    })
                    .collect(),
            ),
        );
        session.add_assistant_message(&format!("seen {}", files.len()), 5);
        store.save(&session).unwrap();
    }

    fn shape(page: &Page) -> Vec<(&str, Vec<&str>)> {
        page.messages
            .iter()
            .map(|m| {
                (
                    m.text.as_str(),
                    m.attachments
                        .iter()
                        .map(|a| a.artifact_id.as_str())
                        .collect(),
                )
            })
            .collect()
    }

    /// The page a person is shown, newest first.
    fn shown_page(store: &dyn SessionStore, limit: usize) -> Page {
        read_shown(
            store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Newest,
            limit,
            &HashSet::new(),
        )
        .unwrap()
        .0
    }

    /// The read a listing runs on every poll for every agent asks nothing of
    /// a message's own files; only what a person is shown does.
    #[test]
    fn a_listing_s_read_leaves_a_message_s_own_files_alone() {
        let store = InMemorySessionStore::new();
        held(&store, "words", &[("a.png", "art_a")]);
        held(&store, "", &[("b.png", "art_b")]);
        let read = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 50).unwrap();
        assert_eq!(
            shape(&read),
            [("words", vec![]), ("seen 1", vec![]), ("seen 1", vec![])]
        );
    }

    /// The reported conversation, read from a session that has only what it
    /// always had: no mark on the person's messages, no desk store.
    fn a_person_s_files_read_back_from_what_their_messages_hold_on(store: &dyn SessionStore) {
        held(
            store,
            "two of these",
            &[("a.png", "art_a"), ("b.png", "art_b")],
        );
        held(store, "", &[("c.png", "art_c")]);
        exchange(store, 0);
        let read = shown_page(store, 50);
        assert_eq!(
            shape(&read),
            [
                ("two of these", vec!["art_a", "art_b"]),
                ("seen 2", vec![]),
                ("", vec!["art_c"]),
                ("seen 1", vec![]),
                ("question 0", vec![]),
                ("answer 0", vec![]),
            ]
        );
        let file = &read.messages[0].attachments[0];
        assert_eq!(
            (file.filename.as_str(), file.media_type.as_str(), file.size),
            ("a.png", "image/png", 0),
            "as its client named it, until the store is asked"
        );
        let body = serde_json::to_string(&read).unwrap();
        assert!(!body.contains("aW5saW5l"), "{body}");
        assert!(!body.contains("\"data\""), "{body}");
    }

    #[test]
    fn a_person_s_files_read_back_in_memory() {
        a_person_s_files_read_back_from_what_their_messages_hold_on(&InMemorySessionStore::new());
    }

    #[test]
    fn a_person_s_files_read_back_from_files() {
        let dir = tempfile::tempdir().unwrap();
        a_person_s_files_read_back_from_what_their_messages_hold_on(
            &JsonlSessionStore::new(dir.path()).unwrap(),
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_person_s_files_read_back_on_postgres_from_the_archive_too() {
        use workforce_common::session_postgres::PostgresSessionStore;
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool, "scout")
                    .await
                    .expect("store");
                a_person_s_files_read_back_from_what_their_messages_hold_on(store.as_ref());
                // Archived as a turn archives them: the archive holds no
                // attachments, so the page comes from it and its files from
                // the session's live messages.
                let session = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
                for message in &session.messages {
                    store.append_to_archive(&session.id, message).unwrap();
                }
                let read = shown_page(store.as_ref(), 50);
                assert_eq!(read.messages.len(), 6);
                assert_eq!(shape(&read)[0].1, ["art_a", "art_b"]);
                assert_eq!(shape(&read)[2], ("", vec!["art_c"]));
            },
        )
        .await;
    }

    /// A file that names no artifact has no address, and its bytes are not
    /// for this read: it isn't shown, and a message that is only that isn't
    /// either. What a message's mark carries is all it says, once.
    #[test]
    fn inline_files_are_left_out_and_a_mark_s_files_are_not_said_twice() {
        use workforce_common::channels::desk::{DeskFile, DeskMark};
        let store = InMemorySessionStore::new();
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        let inline = SessionAttachment {
            filename: "inline.png".into(),
            mime_type: "image/png".into(),
            data: "aW5saW5lIGJ5dGVz".into(),
            artifact_id: None,
        };
        session.add_user_message_with_attachments("", None, Some(vec![inline.clone()]));
        session.add_user_message_with_attachments("with text", None, Some(vec![inline]));
        session.add_user_message_with_attachments(
            "",
            None,
            Some(vec![SessionAttachment::from_artifact(
                "d.png",
                "image/png",
                "art_d",
            )]),
        );
        session.messages.last_mut().unwrap().desk = Some(DeskMark {
            files: vec![DeskFile {
                artifact_id: "art_d".into(),
                agent_id: "scout".into(),
                filename: "d.png".into(),
                media_type: "image/png".into(),
                size: 9,
                width: Some(2),
                height: Some(3),
                caption: None,
            }],
            ..DeskMark::default()
        });
        store.save(&session).unwrap();
        let read = shown_page(&store, 50);
        assert_eq!(shape(&read), [("with text", vec![]), ("", vec!["art_d"])],);
        assert_eq!(read.messages[1].attachments[0].size, 9);
    }

    /// A mark that carries some of a message's files doesn't hide the others:
    /// one a lookup failed on when it was stamped is still on the message.
    /// Each shows once, the mark's first, and a listing's read asks for no more
    /// than the mark.
    #[test]
    fn a_partly_stamped_mark_leaves_the_message_s_other_files_showing() {
        use workforce_common::channels::desk::{DeskFile, DeskMark};
        let store = InMemorySessionStore::new();
        held(&store, "words", &[("a.png", "art_a"), ("b.png", "art_b")]);
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        session.messages[0].desk = Some(DeskMark {
            files: vec![DeskFile {
                artifact_id: "art_a".into(),
                agent_id: "scout".into(),
                filename: "a.png".into(),
                media_type: "image/png".into(),
                size: 9,
                width: None,
                height: None,
                caption: None,
            }],
            ..DeskMark::default()
        });
        store.save(&session).unwrap();

        let (read, _, named) = read_shown(
            &store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Newest,
            50,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(shape(&read)[0], ("words", vec!["art_a", "art_b"]));
        assert_eq!(read.messages[0].attachments[0].size, 9);
        assert_eq!(named, HashSet::from(["art_b".to_string()]));
        let listed = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 50).unwrap();
        assert_eq!(shape(&listed)[0], ("words", vec!["art_a"]));
    }

    /// The files stay with their messages across a rollover: on the sealed
    /// session they were said in, and a carried-over copy doesn't say them
    /// again.
    #[test]
    fn a_person_s_files_survive_a_rollover_once_each() {
        let store = InMemorySessionStore::new();
        held(&store, "before", &[("a.png", "art_a")]);
        held(&store, "", &[("b.png", "art_b")]);
        let mut first = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        for message in &first.messages {
            store.append_to_archive(&first.id, message).unwrap();
        }
        workforce_agent::rollover::seal_and_mint(&store, &mut first, 0).unwrap();
        held(&store, "after", &[("c.png", "art_c")]);
        let read = shown_page(&store, 50);
        assert_eq!(
            shape(&read),
            [
                ("before", vec!["art_a"]),
                ("seen 1", vec![]),
                ("", vec!["art_b"]),
                ("seen 1", vec![]),
                ("after", vec!["art_c"]),
                ("seen 1", vec![]),
            ]
        );
    }

    /// A message that is only a file takes its place on a page like any
    /// other.
    #[test]
    fn an_image_alone_counts_against_a_page_like_any_message() {
        let store = InMemorySessionStore::new();
        held(&store, "", &[("a.png", "art_a")]);
        held(&store, "", &[("b.png", "art_b")]);
        let read = shown_page(&store, 3);
        assert_eq!(
            shape(&read),
            [("seen 1", vec![]), ("", vec!["art_b"]), ("seen 1", vec![])],
        );
        assert!(read.more);
    }

    /// A message's files ride on it as its attachments, not in its mark.
    #[test]
    fn a_message_s_files_are_its_attachments() {
        use workforce_common::channels::desk::{DeliveryKind, DeskFile, DeskMark};
        let store = InMemorySessionStore::new();
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        session.add_assistant_message("your report", 3);
        let report = DeskFile {
            artifact_id: "art_1".into(),
            agent_id: "scout".into(),
            filename: "report.pdf".into(),
            media_type: "application/pdf".into(),
            size: 9,
            width: None,
            height: None,
            caption: None,
        };
        session.messages.last_mut().unwrap().desk = Some(DeskMark {
            delivery: Some(DeliveryKind::File),
            files: vec![report.clone()],
            ..DeskMark::default()
        });
        store.save(&session).unwrap();
        session.add_assistant_message("", 0);
        session.messages.last_mut().unwrap().desk = Some(DeskMark {
            delivery: Some(DeliveryKind::File),
            files: vec![report.clone()],
            ..DeskMark::default()
        });
        session.add_assistant_message("", 0);
        store.save(&session).unwrap();
        let read = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 10).unwrap();
        assert_eq!(
            read.messages.len(),
            2,
            "an uncaptioned file is a message, an empty one isn't"
        );
        assert_eq!(
            (
                read.messages[1].text.as_str(),
                read.messages[1].attachments.len()
            ),
            ("", 1)
        );
        let said = &read.messages[0];
        assert_eq!(said.attachments, vec![(&report).into()]);
        assert_eq!(
            said.mark,
            Some(DeskMark {
                delivery: Some(DeliveryKind::File),
                ..DeskMark::default()
            })
        );
    }

    /// A Desk closed while a conversation ran on reads forward from where it
    /// was, however far back that is: nothing between is skipped.
    #[test]
    fn a_forward_page_from_far_back_starts_right_after_its_cursor() {
        let store = InMemorySessionStore::new();
        let exchanges = MAX_READS * ENTRIES_PER_READ / 3 + 50;
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        for n in 0..exchanges {
            session.add_user_message(&format!("question {n}"), None);
            session.messages.push(SessionMessage::tool(
                "notes",
                &serde_json::json!({}),
                &serde_json::json!("ok"),
                true,
                1,
                None,
            ));
            session.add_assistant_message(&format!("answer {n}"), 5);
        }
        store.save(&session).unwrap();
        let first = session.messages[2].id.clone();
        let next = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::After(&first), 2).unwrap();
        assert_eq!(
            texts(&next),
            [("question 1", Author::User), ("answer 1", Author::Agent)]
        );
        assert!(next.more);
    }

    /// A closing note marked retold in the archive, its words told again
    /// as the reply, is read back without them: kept only for the steps
    /// its turn ran, and not at all when it ran none.
    #[test]
    fn a_retold_closing_note_is_read_back_once_keeping_only_its_turn_s_steps() {
        use workforce_common::channels::desk::{DeskMark, DeskStep};
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path()).unwrap();
        let mut dm = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        dm.add_user_message("which tickets are open?", None);
        let note = |dm: &mut Session, steps: Vec<DeskStep>| {
            let id = dm.add_assistant_message("Billing and auth.", 1);
            dm.messages.last_mut().unwrap().desk = Some(DeskMark {
                note: true,
                steps,
                ..DeskMark::default()
            });
            id
        };
        let stepped = note(&mut dm, vec![DeskStep::of("linear.issue_list", true, 5)]);
        dm.add_assistant_message("Billing and auth.", 1);
        dm.messages.last_mut().unwrap().desk = Some(DeskMark {
            told: true,
            ..DeskMark::default()
        });
        let bare = note(&mut dm, Vec::new());
        store.save(&dm).unwrap();
        for m in &dm.messages {
            store.append_to_archive(&dm.id, m).unwrap();
        }
        for row in [&stepped, &bare] {
            store
                .remark_archived(&dm.id, row, &|mark| mark.retold = true)
                .unwrap();
        }

        let read = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 50).unwrap();
        let shown: Vec<(&str, &str)> = read
            .messages
            .iter()
            .map(|m| (m.id.as_str(), m.text.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (dm.messages[0].id.as_str(), "which tickets are open?"),
                (stepped.as_str(), ""),
                (dm.messages[2].id.as_str(), "Billing and auth."),
            ]
        );
        let kept = read.messages[1].mark.as_ref().unwrap();
        assert_eq!(kept.steps, [DeskStep::of("linear.issue_list", true, 5)]);
    }

    #[test]
    fn a_room_reads_forward_after_a_message_across_the_seam() {
        use workforce_common::channels::desk::{DeliveryKind, DeskMark};
        let room = "desk:planning";
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path()).unwrap();
        let said_in_room = |store: &JsonlSessionStore, text: &str, mark: Option<DeskMark>| {
            let mut session = store.get_or_create(room, ME, "scout").unwrap();
            session.add_assistant_message(text, 1);
            session.messages.last_mut().unwrap().desk = mark;
            store.save(&session).unwrap();
        };
        said_in_room(&store, "first", None);
        let old = store.find(room, ME).unwrap().unwrap();
        let successor = workforce_agent::rollover::roll_if_stale(
            &store,
            old.clone(),
            &workforce_common::session::CompactionConfig::default(),
            chrono::Utc::now() + chrono::Duration::days(3),
        )
        .unwrap();
        assert_ne!(successor.id, old.id, "the room's conversation rolled over");
        let reminder = DeskMark {
            delivery: Some(DeliveryKind::Reminder),
            ..DeskMark::default()
        };
        said_in_room(&store, "second", Some(reminder.clone()));
        said_in_room(&store, "third", None);

        let all = page(&store, &scout(), ME, room, Cursor::Newest, 200).unwrap();
        let texts: Vec<&str> = all.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, ["first", "second", "third"]);
        assert_eq!(all.messages[1].mark, Some(reminder));

        let after_first = page(
            &store,
            &scout(),
            ME,
            room,
            Cursor::After(&all.messages[0].id),
            1,
        )
        .unwrap();
        assert_eq!(after_first.messages[0].text, "second");
        assert!(after_first.more, "the third is newer still");
        let caught_up = page(
            &store,
            &scout(),
            ME,
            room,
            Cursor::After(&all.messages[2].id),
            10,
        )
        .unwrap();
        assert_eq!(caught_up, Page::default());
        assert!(matches!(
            page(&store, &scout(), ME, room, Cursor::After("nope"), 10),
            Err(ConversationError::Invalid(_))
        ));
        assert!(matches!(
            page(&store, &scout(), ME, "ios", Cursor::Newest, 10),
            Err(ConversationError::Invalid(_))
        ));
    }

    /// A dormant DM goes on in a successor; the read crosses the seam.
    /// A rollover that carries its last turns verbatim leaves them in the
    /// successor under the same ids; until the successor has an archive its
    /// read falls back to that transcript, and still each message reads once.
    #[test]
    fn turns_a_rollover_carries_verbatim_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path()).unwrap();
        exchange(&store, 0);
        let mut old = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        for message in &old.messages {
            store.append_to_archive(&old.id, message).unwrap();
        }
        let successor = workforce_agent::rollover::seal_and_mint(&store, &mut old, 3).unwrap();
        assert!(
            successor.messages.iter().any(|m| m.content == "answer 0"),
            "the successor carries the last turns verbatim"
        );
        let newest = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 200).unwrap();
        assert_eq!(
            texts(&newest),
            [("question 0", Author::User), ("answer 0", Author::Agent)]
        );
        let ids: HashSet<&str> = newest.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), newest.messages.len(), "every id once");
    }

    #[test]
    fn a_rolled_over_conversation_reads_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path()).unwrap();
        exchange(&store, 0);
        let old = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        let now = chrono::Utc::now() + chrono::Duration::days(3);
        let successor = workforce_agent::rollover::roll_if_stale(
            &store,
            old.clone(),
            &workforce_common::session::CompactionConfig::default(),
            now,
        )
        .unwrap();
        assert_ne!(successor.id, old.id, "the DM rolled over");
        exchange(&store, 1);
        let newest = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 200).unwrap();
        assert_eq!(
            texts(&newest),
            [
                ("question 0", Author::User),
                ("answer 0", Author::Agent),
                ("question 1", Author::User),
                ("answer 1", Author::Agent),
            ]
        );
        let older = page(
            &store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Before(&newest.messages[2].id),
            200,
        )
        .unwrap();
        assert_eq!(older.messages.len(), 2, "the cursor crosses the seam");
    }

    fn found(matches: &Matches) -> Vec<(&str, Author)> {
        matches
            .matches
            .iter()
            .map(|m| (m.excerpt.as_str(), m.from))
            .collect()
    }

    /// The caller's DM with this agent, five exchanges, and what a search
    /// must never find: another person's DM, the caller's room, a note the
    /// hub left the model, a tool row and a turn's failure, all naming the
    /// same words. With `archive`, every message is archived as a turn
    /// archives it.
    fn searched(store: &dyn SessionStore, archive: bool) {
        use workforce_common::channels::desk::DeskMark;
        for n in 0..5 {
            exchange(store, n);
        }
        let head = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        let mut dm = store.get(&head.id).unwrap().unwrap();
        dm.add_user_message("[System note: question 9 was compacted]", None);
        dm.messages.push(SessionMessage::tool(
            "notes",
            &serde_json::json!({"q": "question 9"}),
            &serde_json::json!("question 9"),
            true,
            1,
            None,
        ));
        dm.messages.last_mut().unwrap().content = "question 9 in a tool".into();
        dm.add_assistant_message("Agent error: question 9 failed", 0);
        dm.messages.last_mut().unwrap().desk = Some(DeskMark {
            failed: true,
            ..DeskMark::default()
        });
        dm.add_assistant_message("question 9 in a working note", 0);
        dm.messages.last_mut().unwrap().desk = Some(DeskMark {
            note: true,
            ..DeskMark::default()
        });
        dm.add_assistant_message("reply 7, told to them", 0);
        dm.messages.last_mut().unwrap().desk = Some(DeskMark {
            told: true,
            ..DeskMark::default()
        });
        store.save(&dm).unwrap();
        let mut theirs = store
            .get_or_create(DESK_CHANNEL, "identity-2", "scout")
            .unwrap();
        theirs.add_user_message("question 9 of theirs", None);
        store.save(&theirs).unwrap();
        let mut room = store.get_or_create("desk:release", ME, "scout").unwrap();
        room.add_user_message("question 9 in the room", None);
        store.save(&room).unwrap();
        if archive {
            for id in [&dm.id, &theirs.id, &room.id] {
                let session = store.get(id).unwrap().unwrap();
                for message in &session.messages {
                    store.append_to_archive(id, message).unwrap();
                }
            }
        }
    }

    fn a_search_finds_the_dm_alone_newest_first_a_page_at_a_time(store: &dyn SessionStore) {
        let look = |query: &str, before: Option<&str>, limit| {
            search(store, &scout(), ME, query, before, limit, &HashSet::new()).unwrap()
        };
        assert_eq!(
            look("question 9", None, 50),
            Matches::default(),
            "nobody else's, no room, no note, tool row or failure"
        );
        let first = look("question", None, 2);
        assert_eq!(
            found(&first),
            [("question 4", Author::User), ("question 3", Author::User)]
        );
        assert!(first.more);
        let second = look("question", Some(&first.matches[1].id), 2);
        assert_eq!(
            found(&second),
            [("question 2", Author::User), ("question 1", Author::User)]
        );
        assert!(second.more);
        let last = look("question", Some(&second.matches[1].id), 2);
        assert_eq!(found(&last), [("question 0", Author::User)]);
        assert!(!last.more);
        assert_eq!(
            found(&look("reply 7", None, 50)),
            [("reply 7, told to them", Author::Agent)],
            "a boss's words to them are found"
        );
        let answers = look("ANSW", None, 50);
        assert_eq!(answers.matches.len(), 5, "part of a word, any case");
        assert!(answers.matches.iter().all(|m| m.from == Author::Agent));
        assert!(answers.matches.windows(2).all(|w| w[0].at >= w[1].at));
        // Each match's id is a cursor of the conversation's pages.
        let around = page(
            store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Around(&first.matches[0].id),
            3,
        )
        .unwrap();
        assert_eq!(around.messages[1].text, "question 4");
        let refused = search(
            store,
            &scout(),
            ME,
            "question",
            Some("not-a-message"),
            2,
            &HashSet::new(),
        );
        assert!(matches!(refused, Err(ConversationError::Invalid(_))));
        assert_eq!(
            search(
                store,
                &scout(),
                "identity-3",
                "question",
                None,
                2,
                &HashSet::new()
            )
            .unwrap(),
            Matches::default(),
            "no DM, nothing found"
        );
    }

    #[test]
    fn a_search_finds_the_dm_alone_in_memory() {
        let store = InMemorySessionStore::new();
        searched(&store, false);
        a_search_finds_the_dm_alone_newest_first_a_page_at_a_time(&store);
    }

    #[test]
    fn a_search_finds_the_dm_alone_in_files() {
        for archive in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = JsonlSessionStore::new(dir.path()).unwrap();
            searched(&store, archive);
            a_search_finds_the_dm_alone_newest_first_a_page_at_a_time(&store);
        }
    }

    /// On postgres, from the archive's index or from a live transcript not
    /// yet archived; another agent's DM with the same person is never read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_finds_the_dm_alone_on_postgres() {
        use workforce_common::session_postgres::PostgresSessionStore;
        for archive in [true, false] {
            workforce_postgres::test_support::with_test_pool(
                PostgresSessionStore::build_pool,
                |pool| async move {
                    let store = PostgresSessionStore::with_pool(pool.clone(), "scout")
                        .await
                        .expect("store");
                    let other = PostgresSessionStore::with_shared_pool(pool, "other");
                    let mut theirs = other.get_or_create(DESK_CHANNEL, ME, "other").unwrap();
                    theirs.add_user_message("question 9 for another agent", None);
                    other.save(&theirs).unwrap();
                    for message in &theirs.messages {
                        other.append_to_archive(&theirs.id, message).unwrap();
                    }
                    searched(store.as_ref(), archive);
                    a_search_finds_the_dm_alone_newest_first_a_page_at_a_time(store.as_ref());
                },
            )
            .await;
        }
    }

    /// A search crosses a rolled-over DM's seam, and an id it found pages
    /// around it there.
    #[test]
    fn a_search_crosses_a_rollover() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path()).unwrap();
        exchange(&store, 0);
        let old = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        workforce_agent::rollover::roll_if_stale(
            &store,
            old,
            &workforce_common::session::CompactionConfig::default(),
            chrono::Utc::now() + chrono::Duration::days(3),
        )
        .unwrap();
        exchange(&store, 1);
        let found = search(&store, &scout(), ME, "question", None, 50, &HashSet::new()).unwrap();
        assert_eq!(
            found
                .matches
                .iter()
                .map(|m| m.excerpt.as_str())
                .collect::<Vec<_>>(),
            ["question 1", "question 0"],
            "the carry-over is no match"
        );
        assert!(!found.more);
    }

    #[test]
    fn an_excerpt_is_a_line_around_the_words_cut_where_it_was_cut() {
        assert_eq!(excerpt("short\n\n  text", "text"), "short text");
        let long = format!(
            "{} the café bill {}",
            "word ".repeat(40),
            "tail ".repeat(60)
        );
        assert_eq!(
            excerpt(&long, "café,"),
            excerpt(&long, "café"),
            "its letters"
        );
        let cut = excerpt(&long, "CAFÉ");
        assert!(cut.starts_with('…') && cut.ends_with('…'), "{cut}");
        assert!(cut.contains("the café bill"), "{cut}");
        assert!(cut.chars().count() <= EXCERPT_CHARS + 2, "{cut}");
        assert!(!cut.starts_with("…ord"), "not mid-word: {cut}");
        assert!(excerpt(&long, "absent").starts_with("word word"));
    }

    #[test]
    fn a_match_s_excerpt_reads_as_its_message_does() {
        let store = InMemorySessionStore::new();
        let mut session = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        session.add_assistant_message("the key is AKIAIOSFODNN7EXAMPLE for the bucket", 5);
        store.save(&session).unwrap();
        let found = search(&store, &scout(), ME, "bucket", None, 10, &HashSet::new()).unwrap();
        assert_eq!(found.matches.len(), 1);
        for probe in [
            "AKIAIOSFODNN7EXAMPLE",
            "akiaiosfodnn7",
            "key AKIAIOSFODNN7EXAMPLE",
        ] {
            assert_eq!(
                search(&store, &scout(), ME, probe, None, 10, &HashSet::new()).unwrap(),
                Matches::default(),
                "a redacted secret is not found: {probe}"
            );
        }
        assert!(
            !found.matches[0].excerpt.contains("AKIAIOSFODNN7EXAMPLE"),
            "{}",
            found.matches[0].excerpt
        );
    }

    fn around(store: &dyn SessionStore, id: &str, limit: usize) -> Page {
        page(store, &scout(), ME, DESK_CHANNEL, Cursor::Around(id), limit).unwrap()
    }

    /// The message in the middle, half the page before it and the rest
    /// after; at either end of the conversation the other side fills it.
    #[test]
    fn a_page_around_a_message_holds_it_in_the_middle() {
        let store = InMemorySessionStore::new();
        for n in 0..10 {
            exchange(&store, n);
        }
        let all = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 200).unwrap();
        let id = |text: &str| {
            all.messages
                .iter()
                .find(|m| m.text == text)
                .unwrap()
                .id
                .clone()
        };
        let texts_of =
            |page: &Page| -> Vec<String> { page.messages.iter().map(|m| m.text.clone()).collect() };

        let middle = around(&store, &id("question 5"), 6);
        assert_eq!(
            texts_of(&middle),
            [
                "answer 3",
                "question 4",
                "answer 4",
                "question 5",
                "answer 5",
                "question 6"
            ]
        );
        assert_eq!((middle.more, middle.more_after), (true, Some(true)));

        let start = around(&store, &id("question 0"), 6);
        assert_eq!(
            texts_of(&start),
            [
                "question 0",
                "answer 0",
                "question 1",
                "answer 1",
                "question 2",
                "answer 2"
            ]
        );
        assert_eq!((start.more, start.more_after), (false, Some(true)));

        let end = around(&store, &id("answer 9"), 6);
        assert_eq!(
            texts_of(&end),
            [
                "question 7",
                "answer 7",
                "question 8",
                "answer 8",
                "question 9",
                "answer 9"
            ]
        );
        assert_eq!((end.more, end.more_after), (true, Some(false)));

        let odd = around(&store, &id("question 5"), 5);
        assert_eq!(
            texts_of(&odd),
            [
                "question 4",
                "answer 4",
                "question 5",
                "answer 5",
                "question 6"
            ]
        );
        let odd = around(&store, &id("question 5"), 7);
        assert_eq!(
            texts_of(&odd),
            [
                "answer 3",
                "question 4",
                "answer 4",
                "question 5",
                "answer 5",
                "question 6",
                "answer 6"
            ]
        );
        let one = around(&store, &id("question 5"), 1);
        assert_eq!(texts_of(&one), ["question 5"]);
        assert_eq!((one.more, one.more_after), (true, Some(true)));

        let whole = around(&store, &id("answer 4"), 200);
        assert_eq!(whole.messages.len(), 20);
        assert_eq!((whole.more, whole.more_after), (false, Some(false)));

        let wire = serde_json::to_value(&middle).unwrap();
        assert_eq!(wire["more_after"], serde_json::json!(true));
        assert!(serde_json::to_value(&all)
            .unwrap()
            .get("more_after")
            .is_none());

        let refused = page(
            &store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Around("not-a-message"),
            6,
        )
        .unwrap_err();
        assert!(
            matches!(refused, ConversationError::Invalid(_)),
            "{refused}"
        );
    }

    /// Around a message either side of a rolled-over DM's seam, the page
    /// reads across it.
    #[test]
    fn a_page_around_a_message_crosses_a_rollover() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path()).unwrap();
        exchange(&store, 0);
        let old = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        workforce_agent::rollover::roll_if_stale(
            &store,
            old,
            &workforce_common::session::CompactionConfig::default(),
            chrono::Utc::now() + chrono::Duration::days(3),
        )
        .unwrap();
        exchange(&store, 1);
        let all = page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 200).unwrap();
        assert_eq!(all.messages.len(), 4);
        let before_seam = around(&store, &all.messages[1].id, 4);
        assert_eq!(
            texts(&before_seam),
            [
                ("question 0", Author::User),
                ("answer 0", Author::Agent),
                ("question 1", Author::User),
                ("answer 1", Author::Agent),
            ]
        );
        assert_eq!(
            (before_seam.more, before_seam.more_after),
            (false, Some(false))
        );
        let after_seam = around(&store, &all.messages[2].id, 2);
        assert_eq!(
            texts(&after_seam),
            [("answer 0", Author::Agent), ("question 1", Author::User)]
        );
        assert_eq!((after_seam.more, after_seam.more_after), (true, Some(true)));
    }

    /// Every search of the DM a page at a time, oldest last.
    fn searched_a_page_at_a_time(store: &dyn SessionStore, query: &str) -> Vec<Match> {
        let mut all: Vec<Match> = Vec::new();
        loop {
            let before = all.last().map(|m| m.id.clone());
            let page = search(
                store,
                &scout(),
                ME,
                query,
                before.as_deref(),
                1,
                &HashSet::new(),
            )
            .unwrap();
            assert!(
                page.matches.len() == 1 || !page.more,
                "more always has a match to go on from"
            );
            all.extend(page.matches);
            if !page.more {
                return all;
            }
            assert!(all.len() < 50, "the pages end");
        }
    }

    /// Turns a rollover carried into the successor verbatim, under their own
    /// ids, are each found once, where they were first said, and a cursor
    /// on one reads on from there.
    fn carried_turns_are_found_once(store: &dyn SessionStore) {
        for n in 0..3 {
            exchange(store, n);
        }
        let head = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        let mut old = store.get(&head.id).unwrap().unwrap();
        for message in &old.messages {
            store.append_to_archive(&old.id, message).unwrap();
        }
        let successor = workforce_agent::rollover::seal_and_mint(store, &mut old, 6).unwrap();
        let carried = successor
            .messages
            .iter()
            .find(|m| m.content == "question 2")
            .expect("the successor carries the last turns verbatim");
        exchange(store, 3);
        let all = searched_a_page_at_a_time(store, "question");
        assert_eq!(
            all.iter().map(|m| m.excerpt.as_str()).collect::<Vec<_>>(),
            ["question 3", "question 2", "question 1", "question 0"]
        );
        let older = search(
            store,
            &scout(),
            ME,
            "question",
            Some(&carried.id),
            10,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            older
                .matches
                .iter()
                .map(|m| m.excerpt.as_str())
                .collect::<Vec<_>>(),
            ["question 1", "question 0"]
        );
    }

    #[test]
    fn carried_turns_are_found_once_in_files() {
        let dir = tempfile::tempdir().unwrap();
        carried_turns_are_found_once(&JsonlSessionStore::new(dir.path()).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn carried_turns_are_found_once_on_postgres() {
        use workforce_common::session_postgres::PostgresSessionStore;
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool, "scout")
                    .await
                    .expect("store");
                carried_turns_are_found_once(store.as_ref());
            },
        )
        .await;
    }

    /// A message kept since the session's archive began, but only live, is
    /// no message the search reads: a cursor on it is the caller's mistake.
    fn a_cursor_the_archive_lacks_is_refused(store: &dyn SessionStore) {
        exchange(store, 0);
        let head = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
        let session = store.get(&head.id).unwrap().unwrap();
        for message in &session.messages {
            store.append_to_archive(&session.id, message).unwrap();
        }
        let mut session = store.get(&head.id).unwrap().unwrap();
        let late = session.add_user_message("question late", None);
        store.save(&session).unwrap();
        let refused = search(
            store,
            &scout(),
            ME,
            "question",
            Some(&late),
            10,
            &HashSet::new(),
        );
        assert!(
            matches!(refused, Err(ConversationError::Invalid(_))),
            "{refused:?}"
        );
    }

    #[test]
    fn a_cursor_the_archive_lacks_is_refused_in_files() {
        let dir = tempfile::tempdir().unwrap();
        a_cursor_the_archive_lacks_is_refused(&JsonlSessionStore::new(dir.path()).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cursor_the_archive_lacks_is_refused_on_postgres() {
        use workforce_common::session_postgres::PostgresSessionStore;
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool, "scout")
                    .await
                    .expect("store");
                a_cursor_the_archive_lacks_is_refused(store.as_ref());
            },
        )
        .await;
    }

    /// A page of one, through every match, ends with `more` false and never
    /// says more with nothing to go on from, even past hub notes.
    #[test]
    fn a_search_a_match_at_a_time_reads_to_the_end() {
        let store = InMemorySessionStore::new();
        searched(&store, false);
        let all = searched_a_page_at_a_time(&store, "question");
        assert_eq!(all.len(), 5);
    }

    /// What the person is shown of the DM leaves out the rows pointing only
    /// at Desk's own work (DW-1302 §6.2): the rows Watch and a helper on a
    /// row of its own hang on, and the boss's copies of notices of Desk's
    /// own lane, on its page and in a search of it; the person's words, the
    /// boss's answers, its copies of the person's lane's notices and of a
    /// channel's, and an old channel's row a helper took up stay. No copy of
    /// a notice, nor any row a child hangs on, is news. The agent's own
    /// read, and a thread's page, show every row.
    #[test]
    fn a_dm_leaves_out_the_rows_pointing_at_desk_s_own_work() {
        use workforce_common::channels::desk::{DeliveryKind, DeskMark};
        let store = InMemorySessionStore::new();
        let mut dm = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
        let asked = dm.add_user_message("quarry: is the export done?", None);
        let at = Utc::now();
        let row = |id: &str, text: &str, mark: DeskMark| SessionMessage {
            id: id.into(),
            role: MessageRole::Assistant,
            timestamp: at,
            desk: Some(mark),
            ..SessionMessage::user(text, None, None, None)
        };
        let anchor = |id: &str, text: &str| {
            row(
                id,
                text,
                DeskMark {
                    noticed: true,
                    channel: Some(uuid::Uuid::new_v4().to_string()),
                    ..DeskMark::default()
                },
            )
        };
        let copy = |id: &str, kind: &str| {
            row(
                id,
                &format!("quarry {kind} notice"),
                DeskMark {
                    noticed: true,
                    notice: Some(kind.into()),
                    delivery: Some(DeliveryKind::Notice),
                    ..DeskMark::default()
                },
            )
        };
        dm.messages.extend([
            anchor(
                "watch-row",
                "quarry: watching the sessions outside your helpers",
            ),
            anchor("helper-row", "quarry: the helper on the export"),
            anchor("taken-up-row", "quarry #export"),
            copy("due-copy", "due"),
            copy("channel-copy", "channel"),
            copy("preference-copy", "preference"),
            row(
                "answer",
                "quarry: the export is done.",
                DeskMark {
                    told: true,
                    ..DeskMark::default()
                },
            ),
        ]);
        store.save(&dm).unwrap();

        let inward = HashSet::from(["watch-row".to_string(), "helper-row".to_string()]);
        let ids = |page: Page| page.messages.into_iter().map(|m| m.id).collect::<Vec<_>>();
        let kept = [
            asked.as_str(),
            "taken-up-row",
            "channel-copy",
            "preference-copy",
            "answer",
        ];
        let (shown, _, _) = read_shown(
            &store,
            &scout(),
            ME,
            DESK_CHANNEL,
            Cursor::Newest,
            10,
            &inward,
        )
        .unwrap();
        assert_eq!(ids(shown), kept);
        let around = |id: &str| {
            read_shown(
                &store,
                &scout(),
                ME,
                DESK_CHANNEL,
                Cursor::Around(id),
                10,
                &inward,
            )
        };
        assert_eq!(
            ids(around("helper-row").unwrap().0),
            kept,
            "opened where the row left out was"
        );
        assert_eq!(ids(around("answer").unwrap().0), kept);
        assert_eq!(
            page(&store, &scout(), ME, DESK_CHANNEL, Cursor::Newest, 10)
                .unwrap()
                .messages
                .len(),
            8,
            "the agent reads every row"
        );

        let (_, unread) =
            crate::desk_reads::dm_unread(&store, "scout", ME, at - chrono::Duration::seconds(1))
                .unwrap();
        assert_eq!((unread.count, unread.for_you), (1, 1), "the answer alone");

        let found: HashSet<String> = search(&store, &scout(), ME, "quarry", None, 20, &inward)
            .unwrap()
            .matches
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(found, kept.map(str::to_string).into_iter().collect());

        let thread = workforce_core::desk::dm_thread_channel(&asked);
        let mut there = store.get_or_create(&thread, ME, "scout").unwrap();
        there.messages.push(copy("handed-copy", "handed"));
        store.save(&there).unwrap();
        assert_eq!(
            page(&store, &scout(), ME, &thread, Cursor::Newest, 10)
                .unwrap()
                .messages
                .len(),
            1,
            "a thread's own rows are its own"
        );
    }

    /// A plain DM's two threads, with the gateway and the headers of their
    /// person, on `scout`, whose model answers `reply`.
    async fn summarised_dm(
        reply: &str,
    ) -> (
        Arc<GatewayState>,
        HeaderMap,
        Vec<String>,
        wiremock::MockServer,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (scout, llm) = crate::desk_attachments::tests::agent(
            dir.path(),
            "scout",
            reply,
            std::time::Duration::ZERO,
        )
        .await;
        let (state, [(alice, token), _]) = crate::desk_attachments::tests::gateway(&scout);
        let rows = threaded(scout.sessions.as_ref(), &alice, 2);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        (state, headers, rows, llm, dir)
    }

    async fn summaries(
        conversations: &HubConversations,
        headers: &HeaderMap,
    ) -> Vec<Option<String>> {
        conversations
            .threads(headers, None, "scout", ThreadsPage::default())
            .await
            .unwrap()
            .threads
            .into_iter()
            .map(|t| t.summary)
            .collect()
    }

    /// The threads `llm` was asked to summarise, by what each was asked
    /// from: requests of anything else it answers are none of them.
    async fn summarising(llm: &wiremock::MockServer) -> Vec<String> {
        let system = summary::SYSTEM.split('.').next().unwrap();
        llm.received_requests()
            .await
            .unwrap()
            .into_iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|body| body.contains(system))
            .map(|body| {
                ["row 0", "row 1"]
                    .into_iter()
                    .find(|row| body.contains(row))
                    .unwrap_or("a summary of no thread listed")
                    .to_string()
            })
            .collect()
    }

    /// A listing never waits on its threads' summaries: they are written
    /// after it, and shown on a read after that.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_never_waits_on_its_threads_summaries() {
        use crate::desk_threads::tests::Writer;
        let (state, headers, _rows, _llm, _dir) = summarised_dm("Seen.").await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let writer = Writer::gated(
            summary::Written::Text("Shipping the importer".into()),
            Some(Arc::clone(&gate)),
        );
        let summarist = writer.summarist();
        let conversations = HubConversations::new(state).summarised_by(Arc::clone(&summarist));
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            summaries(&conversations, &headers),
        )
        .await
        .expect("listed while its summaries are written");
        assert_eq!(first, [None, None]);
        gate.add_permits(2);
        summarist.settled().await;
        assert_eq!(
            summaries(&conversations, &headers).await,
            [
                Some("Shipping the importer".to_string()),
                Some("Shipping the importer".to_string())
            ]
        );
    }

    /// A listing has its threads summarised on the agent's own model, once
    /// each, whatever reads it after.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_has_its_threads_summarised_once_on_the_agents_model() {
        let (state, headers, _rows, llm, _dir) = summarised_dm("Release notes review.").await;
        let summarist = Arc::new(summary::Summarist::new(
            Arc::new(crate::floor::gists::HubModel {
                state: Arc::clone(&state),
                fallback: false,
            }),
            tokio_util::sync::CancellationToken::new(),
        ));
        let conversations = HubConversations::new(state).summarised_by(Arc::clone(&summarist));
        assert_eq!(summaries(&conversations, &headers).await, [None, None]);
        summarist.settled().await;
        let mut asked = summarising(&llm).await;
        asked.sort();
        assert_eq!(asked, ["row 0", "row 1"], "one call a thread");
        for _ in 0..2 {
            assert_eq!(
                summaries(&conversations, &headers).await,
                [
                    Some("Release notes review".to_string()),
                    Some("Release notes review".to_string())
                ]
            );
            summarist.settled().await;
        }
        assert_eq!(summarising(&llm).await.len(), asked.len());
    }

    /// A boss's thread named by its work's own name is never summarised;
    /// the rest of its threads are.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bosss_thread_named_by_its_work_is_never_summarised() {
        use crate::desk_threads::tests::Writer;
        let memory = Arc::new(crate::boss::store::MemoryBossStore::default());
        let (listing, headers, rows, _dir) = retired_channels_are_on_no_page(memory).await;
        let writer = Writer::new(summary::Written::Text("Some work".into()));
        let summarist = writer.summarist();
        let conversations =
            HubConversations::new(Arc::clone(&listing.0)).summarised_by(Arc::clone(&summarist));
        paged(
            &conversations,
            &headers,
            workforce_desk::conversations::THREADS_MAX,
        )
        .await;
        summarist.settled().await;
        let asked = writer.asked.lock().clone();
        let asked_of = |row: usize| asked.iter().any(|a| a.ends_with(&format!("\nrow {row}")));
        assert!([1, 2, 3].into_iter().all(asked_of), "{asked:?}");
        assert!(!asked_of(6), "the helper's named by its ask");
        let listed = paged(
            &conversations,
            &headers,
            workforce_desk::conversations::THREADS_MAX,
        )
        .await
        .remove(0)
        .threads;
        let helped = listed.iter().find(|t| t.parent == rows[6]).unwrap();
        assert_eq!(
            (helped.name.as_deref(), helped.summary.as_deref()),
            (Some("Importer"), None)
        );
        assert!(listed
            .iter()
            .filter(|t| t.parent != rows[6])
            .all(|t| t.summary.as_deref() == Some("Some work")));
    }
}
