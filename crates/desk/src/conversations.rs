//! A person's Desk conversations with the hub's agents, as Desk reads them
//! back: which changed since it last looked (`GET /api/desk/conversations`),
//! one conversation's messages either side of a cursor or around a message
//! (`GET /api/desk/conversations/{agent}`), the DM's messages that match words
//! (`GET /api/desk/conversations/{agent}/search`), the matches in every
//! thread of theirs, or of theirs with one agent
//! (`GET /api/desk/threads/search`, `agent=`), and closing a room's
//! conversation once the room is gone
//! (`POST /api/desk/conversations/{agent}/close`), and deleting one of the
//! person's own messages in their DM
//! (`DELETE /api/desk/conversations/{agent}/messages/{id}`), with what the
//! agent remembered from it
//! (`GET /api/desk/conversations/{agent}/messages/{id}/memories`) to forget
//! too. The hub reads them from
//! the sessions each Desk channel keeps for that person and agent, and only
//! the person they belong to may read them, so the hub decides who is
//! asking from the request itself.

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use workforce_common::session::SaidBy;
use workforce_core::desk::{DeliveryKind, DeskMark, Mark, ReadPoint, DESK_CHANNEL};

/// The most messages one page holds, and how many a page holds unasked.
pub const PAGE_MAX: usize = 200;

/// The most matches one page of a search holds.
pub const MATCHES_MAX: usize = 100;

/// How many matches a page of a search holds unasked.
pub const MATCHES_DEFAULT: usize = 50;

/// The longest search, in characters and in words.
pub const QUERY_MAX_CHARS: usize = 256;
pub const QUERY_MAX_WORDS: usize = 16;

/// Who said a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Author {
    User,
    Agent,
}

/// Whose a message is, as Desk shows it: the person's own (typed, or a
/// suggestion they said yes to), the overseer's (a nudge or task it sent
/// this agent), or the agent's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpeakerKind {
    You,
    Overseer,
    Agent,
}

/// Who said a message: `{"kind": "you"|"overseer"|"agent", "id", "name"}`.
/// The person is always `{"kind": "you", "id": "you", "name": "You"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Speaker {
    pub kind: SpeakerKind,
    pub id: String,
    pub name: String,
}

impl Speaker {
    pub fn you() -> Self {
        Self {
            kind: SpeakerKind::You,
            id: "you".into(),
            name: "You".into(),
        }
    }

    pub fn overseer(id: &str, name: &str) -> Self {
        Self {
            kind: SpeakerKind::Overseer,
            id: id.into(),
            name: name.into(),
        }
    }

    pub fn agent(id: &str, name: &str) -> Self {
        Self {
            kind: SpeakerKind::Agent,
            id: id.into(),
            name: name.into(),
        }
    }
}

/// One message of the conversation. `text` is what the live `desk` channel
/// delivers as a finished reply's `content`: its rich blocks are fenced
/// inside it, and secrets read as they read live.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Said {
    pub id: String,
    /// `user` or `agent`, as the transcript has it; [`Said::author`] says
    /// who.
    pub from: Author,
    /// Who said it: a `user` message the overseer sent on is the overseer's.
    pub author: Speaker,
    pub text: String,
    pub at: DateTime<Utc>,
    /// What an overseer's message mentions to act on in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desk: Option<crate::crew::Extras>,
    /// The message's place in a Desk conversation: its room and thread, who
    /// said it, and why it was delivered outside a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<DeskMark>,
    /// The files it carries. An agent's file its turn didn't answer with
    /// is a message of its own: no text, its files, and an id that is no
    /// transcript message's (`file:<artifact_id>`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::attachments::Attachment>,
    /// The client's own id for the message: what Desk sent it under, which
    /// tells it the message it showed is this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Where the message is in the conversation's archive: higher was kept
    /// later. A file that is a message of its own has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
}

impl Said {
    /// Whether it is a message of the conversation between the person and
    /// the agent, which a thread lists and counts: the person's own words,
    /// or the agent's delivered to them; never a boss's aside, a copy it
    /// shows of what it was given ([`DeskMark::is_shown_only`]), a notice
    /// delivered to the conversation or what a failed turn said in place of
    /// an answer.
    pub fn is_conversation(&self) -> bool {
        self.mark.as_ref().is_none_or(|m| {
            !(m.is_aside()
                || (self.from == Author::Agent && m.is_shown_only())
                || m.failed
                || m.delivery == Some(DeliveryKind::Notice))
        })
    }
}

/// Where a page of a conversation sits. A cursor names a message of the
/// transcript: a file that is a message of its own (`file:…`) is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cursor<'a> {
    /// The newest messages.
    Newest,
    /// The messages just before this one; `more` says older ones remain.
    Before(&'a str),
    /// The messages just after this one; `more` says newer ones remain.
    After(&'a str),
    /// This message in the middle: half the page before it, it, and the
    /// rest after; `more` says older ones remain, `more_after` newer ones.
    Around(&'a str),
}

/// A conversation of the caller's that changed since they last looked, or
/// has something unread. A DM says how far it is read, and what is unread
/// after that, on a hub that keeps read points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Active {
    pub agent_id: String,
    pub channel: String,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<ConversationRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<ConversationUnread>,
}

/// How far a person has read a conversation: through the message at `at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationRead {
    pub at: DateTime<Utc>,
    pub message_id: Option<String>,
}

impl ConversationRead {
    pub fn of(point: &ReadPoint) -> Self {
        Self {
            at: point.at,
            message_id: point.message.clone(),
        }
    }
}

/// What is unread in a DM after its point: the agent's messages, of them
/// those for you (a notice is only new), the earliest, and the agent's
/// newest message, which marking it read moves to. `capped` when the count
/// stopped before reaching the point.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ConversationUnread {
    pub count: i64,
    pub for_you: i64,
    pub first: Option<String>,
    pub last: Option<ConversationRead>,
    pub capped: bool,
}

/// A read written to a conversation's point.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PutRead {
    #[serde(default = "dm")]
    pub channel: String,
    pub at: DateTime<Utc>,
    #[serde(default)]
    pub message: Option<String>,
    pub mark: Mark,
}

fn dm() -> String {
    DESK_CHANNEL.to_string()
}

/// A room's conversation to close: the room is gone, and the ids of its
/// messages Desk had not placed in it before it went.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Close {
    pub channel: String,
    #[serde(default)]
    pub undelivered: Vec<String>,
}

/// What closing did: how many undelivered messages went to the DM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Closed {
    pub copied: usize,
}

/// Something the agent remembered from a message: `{id, text}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedMemory {
    pub id: String,
    pub text: String,
}

/// What deleting a message asks to forget with it: memories the agent saved
/// from it, by id. Any other id is left alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Delete {
    #[serde(default)]
    pub forget: Vec<String>,
}

/// What a delete did: the message is gone, and these memories with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Deleted {
    pub deleted: bool,
    pub forgot: Vec<String>,
}

/// One thread on a message of the DM: its parent's id, how many replies it
/// holds, the agent's answers to that message in the DM among them, when
/// the last came, who has replied, and whether the agent is answering in it
/// now; its name, its latest reply, where it lives, what it waits on and
/// what of it the person hasn't read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Thread {
    pub parent: String,
    pub replies: usize,
    pub last_at: DateTime<Utc>,
    pub authors: Vec<Author>,
    pub working: bool,
    pub name: Option<String>,
    /// A few words saying what it is about, once written.
    pub summary: Option<String>,
    /// Its parent's whole first line.
    pub line: Option<String>,
    pub snippet: Option<Snippet>,
    pub mark: Option<ThreadMark>,
    pub origin: ThreadOrigin,
    /// On a hub that keeps read points.
    pub unread: Option<ConversationUnread>,
}

impl Thread {
    /// Where it sorts: by its last reply, kept to the microsecond as a read
    /// point is, then by its parent.
    pub fn key(&self) -> (DateTime<Utc>, &str) {
        (self.last_at.trunc_subsecs(6), &self.parent)
    }
}

/// A thread's latest reply: who said it, its start and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snippet {
    pub who: Speaker,
    pub text: String,
    pub at: DateTime<Utc>,
}

/// The most characters of a reply a thread's snippet holds.
pub const SNIPPET_CHARS: usize = 160;

/// The most characters a thread's name holds when it is read from its
/// parent or its work's title.
pub const THREAD_NAME_CHARS: usize = 48;

/// The most characters of its parent's first line a thread holds whole.
pub const THREAD_LINE_CHARS: usize = 500;

/// What a thread waits on, most pressing first: the person, a turn or a
/// session at work, a stop, or nothing, its work done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadMark {
    Needs,
    Running,
    Stopped,
    Done,
}

/// Where a thread lives: on a boss's main conversation, mirrored to Slack
/// from it, or on a DM with any other agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadOrigin {
    Main,
    Slack,
    Dm,
}

/// A page of the DM's threads, the one with the newest reply first; `next`
/// is where the page after it starts, when more remain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Threads {
    pub threads: Vec<Thread>,
    pub more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// The most threads one page of the listing holds, and how many a page
/// holds unasked, as it did before it paged.
pub const THREADS_MAX: usize = 200;

/// Where a page of threads starts: just past the thread with this last
/// reply and parent, or every thread whose last reply came before `at`
/// when no parent is named. Written as `<at>/<parent>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadsCursor {
    pub at: DateTime<Utc>,
    pub parent: Option<String>,
}

impl ThreadsCursor {
    /// The cursor of the page after one that ends with `thread`.
    pub fn after(thread: &Thread) -> Self {
        let (at, parent) = thread.key();
        Self {
            at,
            parent: Some(parent.to_string()),
        }
    }

    /// Whether `thread` is on a page from here.
    pub fn holds(&self, thread: &Thread) -> bool {
        let (at, parent) = thread.key();
        at < self.at || (at == self.at && self.parent.as_deref().is_some_and(|p| parent < p))
    }
}

impl std::str::FromStr for ThreadsCursor {
    type Err = ConversationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (at, parent) = s
            .split_once('/')
            .map_or((s, None), |(at, parent)| (at, Some(parent.to_string())));
        DateTime::parse_from_rfc3339(at)
            .map(|at| Self {
                at: at.to_utc().trunc_subsecs(6),
                parent: parent.filter(|p| !p.is_empty()),
            })
            .map_err(|_| {
                ConversationError::Invalid(format!(
                    "{s:?} is no thread to page from: say a time, or the next a page gave"
                ))
            })
    }
}

impl std::fmt::Display for ThreadsCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let at = self.at.to_rfc3339_opts(SecondsFormat::Micros, true);
        match &self.parent {
            Some(parent) => write!(f, "{at}/{parent}"),
            None => f.write_str(&at),
        }
    }
}

/// Which page of the threads is asked for: at most `limit`, from `before`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadsPage {
    pub before: Option<ThreadsCursor>,
    pub limit: usize,
}

impl Default for ThreadsPage {
    fn default() -> Self {
        Self {
            before: None,
            limit: THREADS_MAX,
        }
    }
}

impl ThreadsPage {
    /// The page of `threads`, every thread of the DM in any order, this
    /// asks for: newest reply first, and where the next starts.
    pub fn of(&self, mut threads: Vec<Thread>) -> Threads {
        threads.retain(|t| self.before.as_ref().is_none_or(|c| c.holds(t)));
        threads.sort_by(|a, b| b.key().cmp(&a.key()));
        let more = threads.len() > self.limit;
        threads.truncate(self.limit);
        Threads {
            next: threads
                .last()
                .filter(|_| more)
                .map(|t| ThreadsCursor::after(t).to_string()),
            threads,
            more,
        }
    }
}

/// How many threads a page of a search of threads holds unasked, and the
/// most it holds.
pub const FOUND_THREADS_DEFAULT: usize = 50;
pub const FOUND_THREADS_MAX: usize = 100;

/// What a search of the person's threads asks for: messages matching
/// `query` (full-text, as a web search reads it) in any thread of theirs
/// with any agent, or with `agent` alone when it names one (`agent=`), and
/// in the messages their threads are on; said by `by`,
/// in the thread on the message `thread`, before `before` and after
/// `after`, in finished threads too with `finished`, asides too with
/// `notes`; at most `limit` threads, from `cursor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadsSearch {
    pub query: String,
    pub agent: Option<String>,
    pub by: Option<SaidBy>,
    pub thread: Option<String>,
    pub before: Option<DateTime<Utc>>,
    pub after: Option<DateTime<Utc>>,
    pub finished: bool,
    pub notes: bool,
    pub limit: usize,
    pub cursor: Option<String>,
}

/// Whether a match is the message a thread is on, or one of its replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchKind {
    Anchor,
    Reply,
}

/// A message of a thread that matches a search: its id, who said it, when,
/// what it is to the thread, and a few words of it around the match, plain
/// and as `mark`, each word the search matched (by its stem too) between
/// [`MATCH_START`](crate::rooms::MATCH_START) and
/// [`MATCH_END`](crate::rooms::MATCH_END), as a room search's snippet is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadMatch {
    pub id: String,
    pub who: Speaker,
    pub at: DateTime<Utc>,
    pub kind: MatchKind,
    pub excerpt: String,
    pub mark: String,
}

/// A thread a search found: its agent, its parent, its name, how its best
/// match ranks (`ts_rank` on English vectors, as a search of rooms ranks
/// its own) and its matches, the best first.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FoundThread {
    pub agent: String,
    pub parent: String,
    pub name: Option<String>,
    pub rank: f32,
    pub matches: Vec<ThreadMatch>,
}

/// A page of a search of threads, the thread with the best match first;
/// `next` is where the page after it starts, when more remain.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct FoundThreads {
    pub threads: Vec<FoundThread>,
    pub more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// A reply in a thread, also sent to the DM: its text, and the id of the DM
/// message the thread is on.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CopyToChat {
    pub text: String,
    pub thread_of: String,
}

/// The copy of a reply in the DM: the id it has there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Copied {
    pub id: String,
}

/// A page of the conversation, oldest first; `more` when messages remain
/// beyond it in the direction it was read. A page around a message reads
/// both ways: `more` when older ones remain, `more_after` when newer ones do.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Page {
    pub messages: Vec<Said>,
    pub more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more_after: Option<bool>,
}

/// A message of the DM that matches a search: its id, which a page's cursor
/// takes, who said it, when, and a few words of it around the match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Match {
    pub id: String,
    pub from: Author,
    pub at: DateTime<Utc>,
    pub excerpt: String,
}

/// A page of a search, newest first; `more` when older matches remain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Matches {
    pub matches: Vec<Match>,
    pub more: bool,
}

/// Why a conversation could not be read. A message never carries what the
/// conversation says.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConversationError {
    #[error("not signed in")]
    Unauthorized,
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    /// Not now: the agent is answering in the conversation.
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Internal(String),
}

impl ConversationError {
    /// The status it is answered with.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for ConversationError {
    fn into_response(self) -> Response {
        if let Self::Internal(e) = &self {
            tracing::error!(error = format!("{e:#}"), "desk conversation read failed");
        }
        (self.status(), Json(json!({ "error": self.to_string() }))).into_response()
    }
}

/// The hub's side: whose conversations a request asks for, and what they
/// hold.
#[async_trait]
pub trait Conversations: Send + Sync {
    /// At most `limit` messages of the caller's conversation with `agent` on
    /// the Desk `channel`, at `cursor`.
    async fn page(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        channel: &str,
        cursor: Cursor<'_>,
        limit: usize,
    ) -> Result<Page, ConversationError>;

    /// The caller's Desk conversations, with any agent, that changed after
    /// `since` (all of them without it), least recently changed first.
    async fn active(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<Active>, ConversationError>;

    /// Close the caller's room conversation with `agent`: later deliveries
    /// go to the DM, and so do the undelivered messages. Closing twice
    /// changes nothing more.
    async fn close(
        &self,
        headers: &HeaderMap,
        token: Option<&str>,
        agent: &str,
        close: Close,
    ) -> Result<Closed, ConversationError>;

    /// Moves the caller's point in their conversation with `agent`, and
    /// answers it as it stands.
    async fn put_read(
        &self,
        _headers: &HeaderMap,
        _token: Option<&str>,
        _agent: &str,
        _put: PutRead,
    ) -> Result<ConversationRead, ConversationError> {
        Err(ConversationError::Unavailable(
            "Desk keeps no read points here yet".into(),
        ))
    }

    /// What the agent remembered from the caller's own message `message` in
    /// their DM with `agent`: `message` is its id in the conversation, or
    /// the client's own id for it.
    async fn message_memories(
        &self,
        _headers: &HeaderMap,
        _token: Option<&str>,
        _agent: &str,
        _message: &str,
    ) -> Result<Vec<SavedMemory>, ConversationError> {
        Err(ConversationError::Unavailable(
            "messages can't be deleted here yet".into(),
        ))
    }

    /// Deletes the caller's own message `message` in their DM with `agent`,
    /// and forgets those of `delete.forget` the agent saved from it.
    async fn delete_message(
        &self,
        _headers: &HeaderMap,
        _token: Option<&str>,
        _agent: &str,
        _message: &str,
        _delete: Delete,
    ) -> Result<Deleted, ConversationError> {
        Err(ConversationError::Unavailable(
            "messages can't be deleted here yet".into(),
        ))
    }

    /// The page `page` of the threads on messages of the caller's DM with
    /// `agent`.
    async fn threads(
        &self,
        _headers: &HeaderMap,
        _token: Option<&str>,
        _agent: &str,
        _page: ThreadsPage,
    ) -> Result<Threads, ConversationError> {
        Err(ConversationError::Unavailable(
            "this hub does not keep threads in a DM".into(),
        ))
    }

    /// Appends the caller's reply in a thread of their DM with `agent` to the
    /// DM itself, marked as the thread's, and starts no turn there.
    async fn copy_to_chat(
        &self,
        _headers: &HeaderMap,
        _token: Option<&str>,
        _agent: &str,
        _copy: CopyToChat,
    ) -> Result<Copied, ConversationError> {
        Err(ConversationError::Unavailable(
            "this hub does not keep threads in a DM".into(),
        ))
    }

    /// At most `limit` of the messages of the caller's DM with `agent`, its
    /// whole history, that match `query`, newest first: those older than the
    /// match `before`, when it is named.
    async fn search(
        &self,
        _headers: &HeaderMap,
        _token: Option<&str>,
        _agent: &str,
        _query: &str,
        _before: Option<&str>,
        _limit: usize,
    ) -> Result<Matches, ConversationError> {
        Err(ConversationError::Unavailable(
            "this hub does not search conversations".into(),
        ))
    }

    /// A page of the matches of `search` in the caller's threads with every
    /// agent here, grouped by thread.
    async fn search_threads(
        &self,
        _headers: &HeaderMap,
        _token: Option<&str>,
        _search: ThreadsSearch,
    ) -> Result<FoundThreads, ConversationError> {
        Err(ConversationError::Unavailable(
            "this hub does not search threads".into(),
        ))
    }
}

#[derive(Deserialize)]
struct PageQuery {
    token: Option<String>,
    channel: Option<String>,
    before: Option<String>,
    after: Option<String>,
    around: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct SearchQuery {
    token: Option<String>,
    q: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ActiveQuery {
    token: Option<String>,
    since: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

fn present(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.trim().is_empty())
}

async fn conversation(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<PageQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(PAGE_MAX).clamp(1, PAGE_MAX);
    let cursor = match (present(&q.before), present(&q.after), present(&q.around)) {
        (None, None, None) => Cursor::Newest,
        (Some(before), None, None) => Cursor::Before(before),
        (None, Some(after), None) => Cursor::After(after),
        (None, None, Some(around)) => Cursor::Around(around),
        _ => {
            return ConversationError::Invalid(
                "a page is before a message, after one or around one".into(),
            )
            .into_response()
        }
    };
    let channel = present(&q.channel).unwrap_or(DESK_CHANNEL);
    c.page(&headers, q.token.as_deref(), &agent, channel, cursor, limit)
        .await
        .map(Json)
        .into_response()
}

async fn search(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<SearchQuery>,
) -> Response {
    let query = match searched(&q.q) {
        Ok(query) => query,
        Err(e) => return e.into_response(),
    };
    let limit = q.limit.unwrap_or(MATCHES_DEFAULT).clamp(1, MATCHES_MAX);
    c.search(
        &headers,
        q.token.as_deref(),
        &agent,
        query,
        present(&q.before),
        limit,
    )
    .await
    .map(Json)
    .into_response()
}

/// The words a search asks for: some, and not too many.
fn searched(q: &Option<String>) -> Result<&str, ConversationError> {
    let query = present(q)
        .map(str::trim)
        .ok_or_else(|| ConversationError::Invalid("a search needs words to look for".into()))?;
    match query.chars().count() > QUERY_MAX_CHARS
        || query.split_whitespace().count() > QUERY_MAX_WORDS
    {
        true => Err(ConversationError::Invalid(format!(
            "a search is at most {QUERY_MAX_CHARS} characters and {QUERY_MAX_WORDS} words"
        ))),
        false => Ok(query),
    }
}

#[derive(Deserialize)]
struct ThreadsSearchQuery {
    token: Option<String>,
    q: Option<String>,
    agent: Option<String>,
    from: Option<String>,
    #[serde(rename = "in")]
    thread: Option<String>,
    before: Option<DateTime<Utc>>,
    after: Option<DateTime<Utc>>,
    finished: Option<bool>,
    notes: Option<bool>,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn search_threads(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Query(q): Query<ThreadsSearchQuery>,
) -> Response {
    let query = match searched(&q.q) {
        Ok(query) => query.to_string(),
        Err(e) => return e.into_response(),
    };
    let by = match present(&q.from) {
        None => None,
        Some("you") => Some(SaidBy::Person),
        Some("agent") => Some(SaidBy::Agent),
        Some(other) => {
            return ConversationError::Invalid(format!(
                "{other:?} is no one to search by: say you or agent"
            ))
            .into_response()
        }
    };
    let search = ThreadsSearch {
        query,
        agent: present(&q.agent).map(str::to_string),
        by,
        thread: present(&q.thread).map(str::to_string),
        before: q.before,
        after: q.after,
        finished: q.finished.unwrap_or(true),
        notes: q.notes.unwrap_or(false),
        limit: q
            .limit
            .unwrap_or(FOUND_THREADS_DEFAULT)
            .clamp(1, FOUND_THREADS_MAX),
        cursor: present(&q.cursor).map(str::to_string),
    };
    c.search_threads(&headers, q.token.as_deref(), search)
        .await
        .map(Json)
        .into_response()
}

async fn active(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Query(q): Query<ActiveQuery>,
) -> Response {
    c.active(&headers, q.token.as_deref(), q.since)
        .await
        .map(|conversations| Json(json!({ "conversations": conversations })))
        .into_response()
}

async fn close(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Close>,
) -> Response {
    c.close(&headers, q.token.as_deref(), &agent, body)
        .await
        .map(Json)
        .into_response()
}

async fn put_read(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<PutRead>,
) -> Response {
    c.put_read(&headers, q.token.as_deref(), &agent, body)
        .await
        .map(|read| Json(json!({ "read": read })))
        .into_response()
}

async fn message_memories(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Path((agent, message)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
) -> Response {
    c.message_memories(&headers, q.token.as_deref(), &agent, &message)
        .await
        .map(|memories| Json(json!({ "memories": memories })))
        .into_response()
}

/// The body is optional: without one, nothing is forgotten.
async fn delete_message(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Path((agent, message)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    let delete = match body.iter().all(u8::is_ascii_whitespace) {
        true => Delete::default(),
        false => match serde_json::from_slice::<Delete>(&body) {
            Ok(delete) => delete,
            Err(e) => {
                return ConversationError::Invalid(format!("the body is not a delete: {e}"))
                    .into_response()
            }
        },
    };
    c.delete_message(&headers, q.token.as_deref(), &agent, &message, delete)
        .await
        .map(Json)
        .into_response()
}

#[derive(Deserialize)]
struct ThreadsQuery {
    token: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
}

async fn threads(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<ThreadsQuery>,
) -> Response {
    let before = match present(&q.before).map(str::parse).transpose() {
        Ok(before) => before,
        Err(e) => return IntoResponse::into_response(e),
    };
    let page = ThreadsPage {
        before,
        limit: q.limit.unwrap_or(THREADS_MAX).clamp(1, THREADS_MAX),
    };
    c.threads(&headers, q.token.as_deref(), &agent, page)
        .await
        .map(Json)
        .into_response()
}

async fn copy_to_chat(
    State(c): State<Arc<dyn Conversations>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    let copy = match serde_json::from_slice::<CopyToChat>(&body) {
        Ok(copy) => copy,
        Err(e) => {
            return ConversationError::Invalid(format!("the body is not a reply to copy: {e}"))
                .into_response()
        }
    };
    if copy.text.trim().is_empty() {
        return ConversationError::Invalid("a reply needs words to copy".into()).into_response();
    }
    c.copy_to_chat(&headers, q.token.as_deref(), &agent, copy)
        .await
        .map(Json)
        .into_response()
}

/// The Desk conversation routes on `conversations`.
pub fn router(conversations: Arc<dyn Conversations>) -> Router {
    Router::new()
        .route("/api/desk/conversations", get(active))
        .route("/api/desk/conversations/{agent}", get(conversation))
        .route("/api/desk/conversations/{agent}/search", get(search))
        .route("/api/desk/conversations/{agent}/threads", get(threads))
        .route("/api/desk/threads/search", get(search_threads))
        .route(
            "/api/desk/conversations/{agent}/messages",
            post(copy_to_chat),
        )
        .route("/api/desk/conversations/{agent}/close", post(close))
        .route(
            "/api/desk/conversations/{agent}/read",
            axum::routing::put(put_read),
        )
        .route(
            "/api/desk/conversations/{agent}/messages/{message}",
            axum::routing::delete(delete_message),
        )
        .route(
            "/api/desk/conversations/{agent}/messages/{message}/memories",
            get(message_memories),
        )
        .with_state(conversations)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    /// What a route asked the hub for.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Ask {
        Page(String, String, String, usize),
        Active(Option<DateTime<Utc>>),
        Close(String, Close),
        Search(String, String, Option<String>, usize),
        Memories(String, String),
        Delete(String, String, Delete),
        Threads(String, Option<String>, usize),
        SearchThreads(ThreadsSearch),
        Copy(String, String, String),
    }

    /// Answers fixed values, and remembers what it was asked.
    #[derive(Default)]
    struct Asked(Mutex<Vec<Ask>>);

    impl Asked {
        fn check(&self, headers: &HeaderMap, token: Option<&str>) -> Result<(), ConversationError> {
            let bearer = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "));
            match bearer.or(token) {
                Some("device-token") => Ok(()),
                _ => Err(ConversationError::Unauthorized),
            }
        }

        fn last(&self) -> Ask {
            self.0.lock().unwrap().last().cloned().unwrap()
        }
    }

    #[async_trait]
    impl Conversations for Asked {
        async fn page(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            agent: &str,
            channel: &str,
            cursor: Cursor<'_>,
            limit: usize,
        ) -> Result<Page, ConversationError> {
            self.check(headers, token)?;
            if agent == "nobody" {
                return Err(ConversationError::NotFound("no agent named nobody".into()));
            }
            self.0.lock().unwrap().push(Ask::Page(
                agent.into(),
                channel.into(),
                format!("{cursor:?}"),
                limit,
            ));
            Ok(Page {
                messages: vec![Said {
                    id: "m1".into(),
                    from: Author::Agent,
                    author: Speaker::agent("scout", "Scout"),
                    text: "Hello".into(),
                    at: "2026-10-28T09:00:00Z".parse().unwrap(),
                    desk: None,
                    mark: None,
                    attachments: Vec::new(),
                    client_id: None,
                    seq: None,
                }],
                more: true,
                more_after: None,
            })
        }

        async fn active(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            since: Option<DateTime<Utc>>,
        ) -> Result<Vec<Active>, ConversationError> {
            self.check(headers, token)?;
            self.0.lock().unwrap().push(Ask::Active(since));
            Ok(vec![Active {
                read: None,
                unread: None,
                agent_id: "scout".into(),
                channel: "desk".into(),
                updated_at: "2026-10-28T09:00:00Z".parse().unwrap(),
            }])
        }

        async fn close(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            agent: &str,
            close: Close,
        ) -> Result<Closed, ConversationError> {
            self.check(headers, token)?;
            let copied = close.undelivered.len();
            self.0.lock().unwrap().push(Ask::Close(agent.into(), close));
            Ok(Closed { copied })
        }

        async fn message_memories(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            agent: &str,
            message: &str,
        ) -> Result<Vec<SavedMemory>, ConversationError> {
            self.check(headers, token)?;
            self.0
                .lock()
                .unwrap()
                .push(Ask::Memories(agent.into(), message.into()));
            Ok(vec![SavedMemory {
                id: "mem-1".into(),
                text: "Likes pineapple".into(),
            }])
        }

        async fn threads(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            agent: &str,
            page: ThreadsPage,
        ) -> Result<Threads, ConversationError> {
            self.check(headers, token)?;
            self.0.lock().unwrap().push(Ask::Threads(
                agent.into(),
                page.before.map(|c| c.to_string()),
                page.limit,
            ));
            Ok(Threads {
                threads: vec![Thread {
                    parent: "m1".into(),
                    replies: 3,
                    last_at: "2026-10-28T09:00:00Z".parse().unwrap(),
                    authors: vec![Author::User, Author::Agent],
                    working: true,
                    name: Some("Larkspur PRs".into()),
                    summary: Some("Larkspur PR checks".into()),
                    line: Some("How are the Larkspur PRs doing?".into()),
                    snippet: Some(Snippet {
                        who: Speaker::agent("scout", "Scout"),
                        text: "Both are green.".into(),
                        at: "2026-10-28T09:00:00Z".parse().unwrap(),
                    }),
                    mark: Some(ThreadMark::Running),
                    origin: ThreadOrigin::Main,
                    unread: None,
                }],
                more: true,
                next: Some("2026-10-28T09:00:00.000000Z/m1".into()),
            })
        }

        async fn search_threads(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            search: ThreadsSearch,
        ) -> Result<FoundThreads, ConversationError> {
            self.check(headers, token)?;
            self.0.lock().unwrap().push(Ask::SearchThreads(search));
            Ok(FoundThreads {
                threads: vec![FoundThread {
                    agent: "scout".into(),
                    parent: "m1".into(),
                    name: Some("Larkspur PRs".into()),
                    rank: 0.5,
                    matches: vec![ThreadMatch {
                        id: "r1".into(),
                        who: Speaker::agent("scout", "Scout"),
                        at: "2026-10-28T09:00:00Z".parse().unwrap(),
                        kind: MatchKind::Reply,
                        excerpt: "…the rate limits held".into(),
                        mark: "…the \u{E000}rate\u{E001} \u{E000}limits\u{E001} held".into(),
                    }],
                }],
                more: true,
                next: Some("3f800000.1761642000000000.7".into()),
            })
        }

        async fn copy_to_chat(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            agent: &str,
            copy: CopyToChat,
        ) -> Result<Copied, ConversationError> {
            self.check(headers, token)?;
            self.0
                .lock()
                .unwrap()
                .push(Ask::Copy(agent.into(), copy.text, copy.thread_of));
            Ok(Copied { id: "c1".into() })
        }

        async fn delete_message(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            agent: &str,
            message: &str,
            delete: Delete,
        ) -> Result<Deleted, ConversationError> {
            self.check(headers, token)?;
            if message == "busy" {
                return Err(ConversationError::Conflict("Scout is answering".into()));
            }
            let forgot = delete.forget.clone();
            self.0
                .lock()
                .unwrap()
                .push(Ask::Delete(agent.into(), message.into(), delete));
            Ok(Deleted {
                deleted: true,
                forgot,
            })
        }

        async fn search(
            &self,
            headers: &HeaderMap,
            token: Option<&str>,
            agent: &str,
            query: &str,
            before: Option<&str>,
            limit: usize,
        ) -> Result<Matches, ConversationError> {
            self.check(headers, token)?;
            self.0.lock().unwrap().push(Ask::Search(
                agent.into(),
                query.into(),
                before.map(str::to_string),
                limit,
            ));
            Ok(Matches {
                matches: vec![Match {
                    id: "m1".into(),
                    from: Author::User,
                    at: "2026-10-28T09:00:00Z".parse().unwrap(),
                    excerpt: "…the release notes…".into(),
                }],
                more: true,
            })
        }
    }

    async fn call(
        asked: Arc<Asked>,
        request: axum::http::request::Builder,
        body: Body,
    ) -> (StatusCode, Value) {
        let response = router(asked)
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn get(asked: Arc<Asked>, uri: &str, auth: Option<&str>) -> (StatusCode, Value) {
        let request = Request::get(uri);
        let request = match auth {
            Some(auth) => request.header("authorization", auth),
            None => request,
        };
        call(asked, request, Body::empty()).await
    }

    #[tokio::test]
    async fn a_page_is_the_messages_oldest_first_and_whether_more_remain() {
        let asked = Arc::new(Asked::default());
        let (status, body) = get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout?limit=50&before=m9",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "messages": [{
                    "id": "m1", "from": "agent",
                    "author": {"kind": "agent", "id": "scout", "name": "Scout"},
                    "text": "Hello",
                    "at": "2026-10-28T09:00:00Z",
                }],
                "more": true,
            })
        );
        assert_eq!(
            asked.last(),
            Ask::Page("scout".into(), "desk".into(), "Before(\"m9\")".into(), 50)
        );
    }

    #[tokio::test]
    async fn a_page_names_its_channel_and_reads_forward_after_a_message() {
        let asked = Arc::new(Asked::default());
        let (status, _) = get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout?channel=desk:room-1&after=m2",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            asked.last(),
            Ask::Page(
                "scout".into(),
                "desk:room-1".into(),
                "After(\"m2\")".into(),
                PAGE_MAX
            )
        );
        let (status, body) = get(
            asked,
            "/api/desk/conversations/scout?after=m2&before=m1",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    #[tokio::test]
    async fn the_limit_is_held_to_a_page_and_a_blank_cursor_is_none() {
        let asked = Arc::new(Asked::default());
        for (query, limit) in [("", PAGE_MAX), ("?limit=0", 1), ("?limit=9000", PAGE_MAX)] {
            let uri = format!("/api/desk/conversations/scout{query}");
            let (status, _) = get(Arc::clone(&asked), &uri, Some("Bearer device-token")).await;
            assert_eq!(status, StatusCode::OK);
            let Ask::Page(_, _, _, got) = asked.last() else {
                panic!("a page")
            };
            assert_eq!(got, limit, "{query}");
        }
        get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout?before=&token=device-token",
            None,
        )
        .await;
        assert_eq!(
            asked.last(),
            Ask::Page("scout".into(), "desk".into(), "Newest".into(), PAGE_MAX)
        );
    }

    #[tokio::test]
    async fn a_page_around_a_message_names_it_alone() {
        let asked = Arc::new(Asked::default());
        let (status, _) = get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout?around=m5&limit=20",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            asked.last(),
            Ask::Page("scout".into(), "desk".into(), "Around(\"m5\")".into(), 20)
        );
        for both in ["around=m5&before=m1", "around=m5&after=m1"] {
            let uri = format!("/api/desk/conversations/scout?{both}");
            let (status, body) = get(Arc::clone(&asked), &uri, Some("Bearer device-token")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{both}: {body}");
        }
    }

    #[tokio::test]
    async fn a_search_answers_its_matches_newest_first_and_whether_more_remain() {
        let asked = Arc::new(Asked::default());
        let (status, body) = get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout/search?q=release%20notes&before=m9",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "matches": [{
                    "id": "m1", "from": "user", "at": "2026-10-28T09:00:00Z",
                    "excerpt": "…the release notes…",
                }],
                "more": true,
            })
        );
        assert_eq!(
            asked.last(),
            Ask::Search(
                "scout".into(),
                "release notes".into(),
                Some("m9".into()),
                MATCHES_DEFAULT
            )
        );
        for (query, limit) in [("&limit=0", 1), ("&limit=9000", MATCHES_MAX)] {
            let uri = format!("/api/desk/conversations/scout/search?q=x{query}");
            let (status, _) = get(Arc::clone(&asked), &uri, Some("Bearer device-token")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                asked.last(),
                Ask::Search("scout".into(), "x".into(), None, limit)
            );
        }
        let words = vec!["w"; QUERY_MAX_WORDS].join("%20");
        let (status, _) = get(
            Arc::clone(&asked),
            &format!("/api/desk/conversations/scout/search?q={words}"),
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "as many words as a search holds");
        let too_long = [format!("{words}%20w"), "x".repeat(QUERY_MAX_CHARS + 1)];
        for q in too_long {
            let uri = format!("/api/desk/conversations/scout/search?q={q}");
            let (status, _) = get(Arc::clone(&asked), &uri, Some("Bearer device-token")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{q}");
        }
        for blank in ["", "?q=", "?q=%20%20"] {
            let uri = format!("/api/desk/conversations/scout/search{blank}");
            let (status, _) = get(Arc::clone(&asked), &uri, Some("Bearer device-token")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{blank:?}");
        }
        let (status, _) = get(asked, "/api/desk/conversations/scout/search?q=x", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn threads_are_listed_and_a_reply_is_copied_to_the_chat() {
        let asked = Arc::new(Asked::default());
        let (status, body) = get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout/threads",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "threads": [{
                    "parent": "m1", "replies": 3, "last_at": "2026-10-28T09:00:00Z",
                    "authors": ["user", "agent"], "working": true,
                    "name": "Larkspur PRs", "summary": "Larkspur PR checks",
                    "line": "How are the Larkspur PRs doing?",
                    "snippet": {
                        "who": {"kind": "agent", "id": "scout", "name": "Scout"},
                        "text": "Both are green.", "at": "2026-10-28T09:00:00Z",
                    },
                    "mark": "running", "origin": "main", "unread": null,
                }],
                "more": true,
                "next": "2026-10-28T09:00:00.000000Z/m1",
            })
        );
        assert_eq!(
            asked.last(),
            Ask::Threads("scout".into(), None, THREADS_MAX)
        );
        for (query, before, limit) in [
            ("?limit=50", None, 50),
            ("?limit=0", None, 1),
            ("?limit=9000", None, THREADS_MAX),
            (
                "?before=2026-10-28T09:00:00Z",
                Some("2026-10-28T09:00:00.000000Z"),
                THREADS_MAX,
            ),
            (
                "?before=2026-10-28T09:00:00.000001Z/m1&limit=50",
                Some("2026-10-28T09:00:00.000001Z/m1"),
                50,
            ),
            ("?before=", None, THREADS_MAX),
        ] {
            let (status, _) = get(
                Arc::clone(&asked),
                &format!("/api/desk/conversations/scout/threads{query}"),
                Some("Bearer device-token"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(
                asked.last(),
                Ask::Threads("scout".into(), before.map(str::to_string), limit),
                "{query}"
            );
        }
        let (status, _) = get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout/threads?before=yesterday",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout/threads",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let post = |body: &'static str| {
            let request = Request::post("/api/desk/conversations/scout/messages".to_string())
                .header("authorization", "Bearer device-token")
                .header("content-type", "application/json");
            call(Arc::clone(&asked), request, Body::from(body))
        };
        let (status, body) = post(r#"{"text": "yes, that one", "thread_of": "m1"}"#).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"id": "c1"})));
        assert_eq!(
            asked.last(),
            Ask::Copy("scout".into(), "yes, that one".into(), "m1".into())
        );
        for bad in [
            "{nope",
            r#"{"text": "  ", "thread_of": "m1"}"#,
            r#"{"text": "x"}"#,
        ] {
            let (status, _) = post(bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
    }

    #[tokio::test]
    async fn a_search_of_threads_answers_them_grouped_and_reads_what_it_asks() {
        let asked = Arc::new(Asked::default());
        let auth = Some("Bearer device-token");
        let (status, body) = get(
            Arc::clone(&asked),
            "/api/desk/threads/search?q=rate%20limit",
            auth,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "threads": [{
                    "agent": "scout", "parent": "m1", "name": "Larkspur PRs", "rank": 0.5,
                    "matches": [{
                        "id": "r1",
                        "who": {"kind": "agent", "id": "scout", "name": "Scout"},
                        "at": "2026-10-28T09:00:00Z", "kind": "reply",
                        "excerpt": "…the rate limits held",
                        "mark": "…the \u{E000}rate\u{E001} \u{E000}limits\u{E001} held",
                    }],
                }],
                "more": true,
                "next": "3f800000.1761642000000000.7",
            })
        );
        let plain = ThreadsSearch {
            query: "rate limit".into(),
            agent: None,
            by: None,
            thread: None,
            before: None,
            after: None,
            finished: true,
            notes: false,
            limit: FOUND_THREADS_DEFAULT,
            cursor: None,
        };
        assert_eq!(asked.last(), Ask::SearchThreads(plain.clone()));
        let (status, _) = get(
            Arc::clone(&asked),
            "/api/desk/threads/search?q=deploy&agent=finch&from=you&in=m1\
             &before=2026-10-28T09:00:00Z&after=2026-10-01T00:00:00Z&finished=false\
             &notes=true&limit=500&cursor=c1",
            auth,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            asked.last(),
            Ask::SearchThreads(ThreadsSearch {
                query: "deploy".into(),
                agent: Some("finch".into()),
                by: Some(SaidBy::Person),
                thread: Some("m1".into()),
                before: Some("2026-10-28T09:00:00Z".parse().unwrap()),
                after: Some("2026-10-01T00:00:00Z".parse().unwrap()),
                finished: false,
                notes: true,
                limit: FOUND_THREADS_MAX,
                cursor: Some("c1".into()),
            })
        );
        let (_, _) = get(
            Arc::clone(&asked),
            "/api/desk/threads/search?q=x&from=agent&limit=0",
            auth,
        )
        .await;
        assert_eq!(
            asked.last(),
            Ask::SearchThreads(ThreadsSearch {
                query: "x".into(),
                by: Some(SaidBy::Agent),
                limit: 1,
                ..plain
            })
        );
        for bad in [
            "/api/desk/threads/search",
            "/api/desk/threads/search?q=%20",
            "/api/desk/threads/search?q=x&from=everyone",
        ] {
            let (status, _) = get(Arc::clone(&asked), bad, auth).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (status, _) = get(asked, "/api/desk/threads/search?q=x", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn what_changed_since_lists_conversations() {
        let asked = Arc::new(Asked::default());
        let (status, body) = get(
            Arc::clone(&asked),
            "/api/desk/conversations?since=2026-10-28T08:00:00Z",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"conversations": [
                {"agent_id": "scout", "channel": "desk", "updated_at": "2026-10-28T09:00:00Z"}
            ]})
        );
        assert_eq!(
            asked.last(),
            Ask::Active(Some("2026-10-28T08:00:00Z".parse().unwrap()))
        );
    }

    #[tokio::test]
    async fn closing_names_the_room_and_what_it_never_showed() {
        let asked = Arc::new(Asked::default());
        let (status, body) = call(
            Arc::clone(&asked),
            Request::post("/api/desk/conversations/scout/close")
                .header("authorization", "Bearer device-token")
                .header("content-type", "application/json"),
            Body::from(r#"{"channel": "desk:room-1", "undelivered": ["m1", "m2"]}"#),
        )
        .await;
        assert_eq!((status, body), (StatusCode::OK, json!({"copied": 2})));
        assert_eq!(
            asked.last(),
            Ask::Close(
                "scout".into(),
                Close {
                    channel: "desk:room-1".into(),
                    undelivered: vec!["m1".into(), "m2".into()],
                }
            )
        );
    }

    #[tokio::test]
    async fn a_message_s_memories_are_listed_and_it_is_deleted_with_those_asked() {
        let asked = Arc::new(Asked::default());
        let (status, body) = get(
            Arc::clone(&asked),
            "/api/desk/conversations/scout/messages/m1/memories",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"memories": [{"id": "mem-1", "text": "Likes pineapple"}]})
        );
        assert_eq!(asked.last(), Ask::Memories("scout".into(), "m1".into()));

        let delete = |uri: &str, body: &'static str| {
            let request = Request::delete(uri.to_string())
                .header("authorization", "Bearer device-token")
                .header("content-type", "application/json");
            call(Arc::clone(&asked), request, Body::from(body))
        };
        let (status, body) = delete(
            "/api/desk/conversations/scout/messages/m1",
            r#"{"forget": ["mem-1"]}"#,
        )
        .await;
        assert_eq!(
            (status, body),
            (
                StatusCode::OK,
                json!({"deleted": true, "forgot": ["mem-1"]})
            )
        );
        assert_eq!(
            asked.last(),
            Ask::Delete(
                "scout".into(),
                "m1".into(),
                Delete {
                    forget: vec!["mem-1".into()]
                }
            )
        );
        let (status, body) = delete("/api/desk/conversations/scout/messages/m2", "").await;
        assert_eq!(
            (status, body),
            (StatusCode::OK, json!({"deleted": true, "forgot": []}))
        );
        let (status, _) = delete("/api/desk/conversations/scout/messages/m2", "{nope").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) = delete("/api/desk/conversations/scout/messages/busy", "").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "Scout is answering");
    }

    #[tokio::test]
    async fn the_hubs_refusals_are_answered_as_they_are() {
        let asked = Arc::new(Asked::default());
        let (status, _) = get(Arc::clone(&asked), "/api/desk/conversations/scout", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = get(
            asked,
            "/api/desk/conversations/nobody",
            Some("Bearer device-token"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "no agent named nobody");
    }

    fn listed(parent: &str, at: &str) -> Thread {
        Thread {
            parent: parent.into(),
            replies: 1,
            last_at: at.parse().unwrap(),
            authors: vec![Author::Agent],
            working: false,
            name: None,
            summary: None,
            line: None,
            snippet: None,
            mark: None,
            origin: ThreadOrigin::Dm,
            unread: None,
        }
    }

    #[test]
    fn a_threads_cursor_reads_as_it_is_written() {
        for written in [
            "2026-10-28T09:00:00.000001Z/m1",
            "2026-10-28T09:00:00.000000Z",
            "2026-10-28T09:00:00.000000Z/desk/with/slashes",
        ] {
            let cursor: ThreadsCursor = written.parse().unwrap();
            assert_eq!(cursor.to_string(), written);
        }
        let nanos: ThreadsCursor = "2026-10-28T09:00:00.123456789Z/m1".parse().unwrap();
        assert_eq!(nanos.to_string(), "2026-10-28T09:00:00.123456Z/m1");
        let bare: ThreadsCursor = "2026-10-28T09:00:00Z/".parse().unwrap();
        assert_eq!(bare.parent, None);
        for bad in ["", "yesterday", "m1/2026-10-28T09:00:00Z"] {
            assert!(bad.parse::<ThreadsCursor>().is_err(), "{bad}");
        }
    }

    /// Threads whose last replies came at the same microsecond are paged by
    /// their parents: each is on one page, once, however the pages fall.
    #[test]
    fn pages_of_threads_hold_each_once_newest_first_ties_included() {
        let at = |s: u32| format!("2026-10-28T09:00:{s:02}.000000500Z");
        let all: Vec<Thread> = (0..30)
            .map(|i| listed(&format!("m{i:02}"), &at(i % 4)))
            .collect();
        for limit in [1, 4, 7, 30, 31] {
            let mut seen = Vec::new();
            let mut page = ThreadsPage {
                before: None,
                limit,
            };
            loop {
                let got = page.of(all.clone());
                assert!(got.threads.len() <= limit);
                seen.extend(got.threads.iter().map(|t| t.parent.clone()));
                match got.next {
                    Some(next) => {
                        assert!(got.more);
                        page.before = Some(next.parse().unwrap());
                    }
                    None => {
                        assert!(!got.more);
                        break;
                    }
                }
            }
            let mut expected: Vec<&Thread> = all.iter().collect();
            expected.sort_by(|a, b| b.key().cmp(&a.key()));
            assert_eq!(
                seen,
                expected
                    .iter()
                    .map(|t| t.parent.clone())
                    .collect::<Vec<_>>(),
                "limit {limit}"
            );
        }
        let before: ThreadsCursor = "2026-10-28T09:00:02Z".parse().unwrap();
        let older = ThreadsPage {
            before: Some(before),
            limit: THREADS_MAX,
        }
        .of(all.clone());
        assert!(older
            .threads
            .iter()
            .all(|t| t.last_at < "2026-10-28T09:00:02Z".parse::<DateTime<Utc>>().unwrap()));
        assert_eq!(older.threads.len(), 16);
    }

    #[test]
    fn a_conversation_message_is_words_said_never_an_aside_a_copy_a_notice_or_a_failure() {
        let said = |mark: Option<DeskMark>| Said {
            id: "r1".into(),
            from: Author::Agent,
            author: Speaker::agent("scout", "Scout"),
            text: "a line".into(),
            at: "2026-10-28T09:00:00Z".parse().unwrap(),
            desk: None,
            mark,
            attachments: Vec::new(),
            client_id: None,
            seq: None,
        };
        let marked = |f: fn(&mut DeskMark)| {
            let mut mark = DeskMark::default();
            f(&mut mark);
            said(Some(mark))
        };
        assert!(said(None).is_conversation());
        assert!(marked(|m| m.told = true).is_conversation());
        assert!(marked(|m| m.delivery = Some(DeliveryKind::Job)).is_conversation());
        let theirs = Said {
            from: Author::User,
            author: Speaker::you(),
            ..marked(|m| m.noticed = true)
        };
        assert!(
            theirs.is_conversation(),
            "the person's own words, shown as a boss was given them"
        );
        for not_one in [
            marked(|m| m.note = true),
            marked(|m| m.notice = Some("turn_end".into())),
            marked(|m| m.reacts_to = Some("r0".into())),
            marked(|m| m.noticed = true),
            marked(|m| {
                m.noticed = true;
                m.channel = Some("helper-1".into());
            }),
            marked(|m| m.failed = true),
            marked(|m| m.delivery = Some(DeliveryKind::Notice)),
        ] {
            assert!(!not_one.is_conversation(), "{:?}", not_one.mark);
        }
    }
}
