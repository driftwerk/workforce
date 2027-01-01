//! `sessions.search` — full-text search over the calling user's session
//! transcripts, and `sessions.read` — one hit's message in full. The agent's
//! fallback when `memory.recall` returns nothing relevant: a memory may have
//! been silently dropped during a regression window, but the raw transcript
//! is still on disk.
//!
//! Hard isolation rule (security): this tool MUST NEVER surface a session
//! whose owner is not the current `CURRENT_USER_ID`. The store does not
//! enforce ownership, so the tool checks every session it reads here.
//! When `CURRENT_USER_ID` is unscoped the tool refuses to run, mirroring
//! `MemoryTool`'s DW-518 / DW-520 behaviour.
//!
//! This tool is read-only and per-user. It does not require the agent's
//! session-write permissions.
use std::sync::Arc;
use std::time::Instant;

use crate::message_origin::{apps, modes, Asked};
use async_trait::async_trait;
use chrono_tz::Tz;
use eyre::Result;
use serde::Deserialize;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_common::seal::{Scopes, SEALED_SCOPES_KEY};
use workforce_common::session::{
    recorded_origin, MessageFind, SessionSearchResult, SessionStore, TranscriptEntry,
    PERSONAL_READ_KEY,
};

/// Hard cap on result count regardless of caller-supplied `limit`. Keeps a
/// noisy query from blowing up the agent's context window.
const MAX_LIMIT: usize = 25;

/// Default result count when the caller doesn't specify.
const DEFAULT_LIMIT: usize = 10;

/// Over-fetch factor: the store search has no per-user filter, so we pull
/// more than the caller asked for and drop sessions the caller doesn't own.
/// Capped to a sane absolute (no point fetching 10k rows to filter to 25).
const OVERFETCH_FACTOR: usize = 4;
const OVERFETCH_MAX: usize = 200;

pub struct SessionsTool {
    sessions: Arc<dyn SessionStore>,
    /// Whose days are asked for.
    timezone: Tz,
}

impl SessionsTool {
    pub fn new(sessions: Arc<dyn SessionStore>) -> Self {
        Self {
            sessions,
            timezone: Tz::UTC,
        }
    }

    /// The days asked for are those of `timezone`, the person's.
    pub fn with_timezone(mut self, timezone: Tz) -> Self {
        self.timezone = timezone;
        self
    }
}

#[derive(Deserialize)]
struct SessionsInput {
    action: String,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
}

/// What a search by app, mode or date found.
#[derive(Default)]
struct Found {
    hits: Vec<SessionSearchResult>,
    /// The scopes each session they are of read.
    scopes: std::collections::HashMap<String, Scopes>,
    /// Whether it gave up looking past sessions the caller may not read.
    gave_up: bool,
    /// Those sessions.
    left_out: Vec<String>,
}

/// How many times a search by app, mode or date leaves out the sessions it
/// found that the caller may not read, and looks again.
const LOOKS: usize = 20;

/// The most messages one of those looks reads.
const MOST_LOOKED_AT: usize = 200;

/// Told when a search stopped before it had looked at every message.
const INCOMPLETE: &str = "There may be more: search again with words or fewer days.";

/// Told beside what was found, when more might be.
const UNRECORDED: &str = "Some other messages match but don't say which app they came from or how they were put in, so they are left out. Some may be the person's.";

/// Whether the caller may read a session.
enum Scope {
    /// One of theirs, with the scopes it read ([`workforce_common::seal`]),
    /// which mark the turn that reads it back ([`PERSONAL_READ_KEY`]).
    Visible {
        scopes: Scopes,
    },
    /// Never a source: an eval's turns (one question's answer must not be
    /// found by the next, nor by the person's own chats), a conversation
    /// left behind, and one that read something private where that can't
    /// be read either.
    Hidden,
    OtherUser,
    Missing,
}

#[async_trait]
impl Tool for SessionsTool {
    fn name(&self) -> &str {
        "sessions"
    }

    fn description(&self) -> &str {
        "Search your own past session transcripts. Use this as a fallback \
         when memory.recall returns nothing relevant — raw conversation \
         text may still answer the question. Search covers the full text of \
         the messages you sent through messaging and email tools as well as \
         the conversation itself. `search` returns matching excerpts scoped \
         strictly to your own sessions; `read` returns one hit's message in \
         full."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["search", "read"],
                    "description": "`search` finds excerpts; `read` returns one message from a \
                        search hit in full."
                },
                "query": {
                    "type": "string",
                    "description": "For `search`: substring to search for across your past \
                        transcripts (e.g. a hotel name, ticket id, or person). Case-insensitive. \
                        With `app`, `mode` or a date it may be left out, for the person's \
                        messages, newest first."
                },
                "session_id": {
                    "type": "string",
                    "description": "For `read`: the `session_id` of a search hit."
                },
                "message_id": {
                    "type": "string",
                    "description": "For `read`: the `message_id` of a search hit."
                },
                "app": {
                    "type": "string",
                    "enum": apps(),
                    "description": "For `search`: only messages sent from this app."
                },
                "mode": {
                    "type": "string",
                    "enum": modes(),
                    "description": "For `search`: only messages put in this way: `voice` spoken \
                        and answered aloud, `dictated` spoken, `text` typed."
                },
                "from": {
                    "type": "string",
                    "description": "For `search`: first day, YYYY-MM-DD, in the person's time zone."
                },
                "to": {
                    "type": "string",
                    "description": "For `search`: last day, YYYY-MM-DD, in the person's time zone."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 25,
                    "description": "Max excerpts to return (default 10, cap 25)."
                }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolResult> {
        let start = Instant::now();
        let parsed: SessionsInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("invalid input: {e}"),
                    start.elapsed().as_millis() as u64,
                ));
            }
        };

        match parsed.action.as_str() {
            "search" => self.handle_search(parsed, start).await,
            "read" => Ok(self.handle_read(parsed, start)),
            other => Ok(ToolResult::failure(
                format!("Unknown action '{other}'. Use: search, read"),
                start.elapsed().as_millis() as u64,
            )),
        }
    }
}

impl SessionsTool {
    async fn handle_search(&self, input: SessionsInput, start: Instant) -> Result<ToolResult> {
        let identity_id = match scoped_identity("search", start) {
            Ok(id) => id,
            Err(refusal) => return Ok(refusal),
        };

        let asked = match Asked::of(
            input.app.as_deref(),
            input.mode.as_deref(),
            input.from.as_deref(),
            input.to.as_deref(),
            self.timezone,
        ) {
            Ok(asked) => asked,
            Err(why) => {
                return Ok(ToolResult::failure(why, start.elapsed().as_millis() as u64));
            }
        };
        if !asked.is_any() {
            return Ok(self.search_asked(&identity_id, &input, asked, start));
        }

        let query = match input.query {
            Some(q) if !q.trim().is_empty() => q.trim().to_string(),
            _ => {
                return Ok(ToolResult::failure(
                    "Missing 'query' — what should be searched?",
                    start.elapsed().as_millis() as u64,
                ));
            }
        };

        let requested = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let fetch_n = requested
            .saturating_mul(OVERFETCH_FACTOR)
            .clamp(requested, OVERFETCH_MAX);

        let raw = match self.sessions.search_sessions(&query, fetch_n) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("session search failed: {e}"),
                    start.elapsed().as_millis() as u64,
                ));
            }
        };

        // Visit the entire fetched window before slicing so the suppression
        // counters reflect the real cross-user volume over `fetch_n` rather
        // than under-reporting whatever sat past the first `requested`
        // matches. The counters drive the audit log below.
        let mut suppressed_other_user = 0usize;
        let mut suppressed_missing = 0usize;
        let mut scoped = std::collections::HashMap::new();
        let owned: Vec<SessionSearchResult> = raw
            .into_iter()
            .filter(|r| match self.scope(&r.session_id, &identity_id) {
                Scope::Visible { scopes } => {
                    scoped.insert(r.session_id.clone(), scopes);
                    true
                }
                Scope::Hidden => false,
                Scope::OtherUser => {
                    suppressed_other_user += 1;
                    false
                }
                Scope::Missing => {
                    suppressed_missing += 1;
                    false
                }
            })
            .collect();
        let visible: Vec<SessionSearchResult> = owned.into_iter().take(requested).collect();

        if suppressed_other_user > 0 {
            tracing::info!(
                identity = %identity_id,
                suppressed = suppressed_other_user,
                "sessions.search filtered out matches from sessions owned by other users"
            );
        }

        let scopes: Scopes = visible
            .iter()
            .filter_map(|r| scoped.get(&r.session_id))
            .flatten()
            .cloned()
            .collect();
        let results_json = self.shown(&visible);

        Ok(ToolResult::success(
            serde_json::json!({
                "action": "search",
                "query": query,
                "count": results_json.len(),
                "results": results_json,
                "suppressed_other_user": suppressed_other_user,
                "suppressed_missing": suppressed_missing,
                PERSONAL_READ_KEY: !scopes.is_empty(),
                SEALED_SCOPES_KEY: scopes,
            }),
            start.elapsed().as_millis() as u64,
        ))
    }

    /// [`Self::handle_search`] by app, mode or date: of the caller's own
    /// sessions alone, all that is asked met before the limit is.
    fn search_asked(
        &self,
        identity_id: &str,
        input: &SessionsInput,
        asked: Asked,
        start: Instant,
    ) -> ToolResult {
        let words = input
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty());
        let find = MessageFind {
            owner: identity_id.to_string(),
            words: words.map(str::to_string),
            origins: asked.origin.asked(),
            from: asked.from,
            to: asked.to,
            limit: input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
            ..MessageFind::default()
        };
        // By words and dates alone, whoever's they are is found.
        let leaves_out = !asked.origin.is_any() || words.is_none();
        let unrecorded = leaves_out.then(|| MessageFind {
            origins: asked.origin.may_be(),
            unrecorded: true,
            limit: 1,
            ..find.clone()
        });
        let found = self.find(identity_id, find).and_then(|found| {
            let more = unrecorded.map(|find| {
                let left_out = found.left_out.clone();
                self.find(identity_id, MessageFind { left_out, ..find })
            });
            Ok((found, more.transpose()?))
        });
        let elapsed = start.elapsed().as_millis() as u64;
        let (found, more) = match found {
            Ok(found) => found,
            Err(e) => return ToolResult::failure(format!("session search failed: {e}"), elapsed),
        };
        let scopes: Scopes = found.scopes.values().flatten().cloned().collect();
        let results = self.shown(&found.hits);
        let mut output = serde_json::json!({
            "action": "search",
            "query": words,
            "count": results.len(),
            "results": results,
            PERSONAL_READ_KEY: !scopes.is_empty(),
            SEALED_SCOPES_KEY: scopes,
        });
        let more = more.unwrap_or_default();
        if !more.hits.is_empty() {
            output["unrecorded"] = UNRECORDED.into();
        }
        if found.gave_up || (more.gave_up && more.hits.is_empty()) {
            output["incomplete"] = INCOMPLETE.into();
        }
        ToolResult::success(output, elapsed)
    }

    /// What `find` finds that the caller may read ([`Self::scope`]), looking
    /// again past the sessions they may not, so those never crowd it out.
    fn find(&self, identity_id: &str, mut find: MessageFind) -> Result<Found> {
        let wanted = find.limit;
        // A turn a rollover carried is in both sessions' archives.
        find.limit = wanted * 2;
        let mut found = Found::default();
        for _ in 0..LOOKS {
            found = Found::default();
            let left_out = find.left_out.len();
            let mut seen = std::collections::HashSet::new();
            let hits = self.sessions.find_messages(&find)?;
            for hit in hits {
                if find.left_out.contains(&hit.session_id) {
                    continue;
                }
                if !found.scopes.contains_key(&hit.session_id) {
                    match self.scope(&hit.session_id, identity_id) {
                        Scope::Visible { scopes } => {
                            found.scopes.insert(hit.session_id.clone(), scopes);
                        }
                        Scope::Hidden | Scope::OtherUser | Scope::Missing => {
                            find.left_out.push(hit.session_id);
                            continue;
                        }
                    }
                }
                if seen.insert(hit.message_id.clone()) {
                    found.hits.push(hit);
                }
            }
            found.gave_up = found.hits.len() < wanted && find.left_out.len() > left_out;
            if !found.gave_up {
                break;
            }
            find.limit = (find.limit * 2).min(MOST_LOOKED_AT);
        }
        found.left_out = find.left_out;
        found.hits.truncate(wanted);
        for hit in &mut found.hits {
            hit.excerpt = self.sessions.excerpt(&hit.session_id, &hit.message_id)?;
        }
        let hits = &found.hits;
        found
            .scopes
            .retain(|id, _| hits.iter().any(|hit| &hit.session_id == id));
        Ok(found)
    }

    /// `hits` as the agent reads them, each with where it came from and
    /// where the messages of its session did.
    fn shown(&self, hits: &[SessionSearchResult]) -> Vec<serde_json::Value> {
        let mut sessions = std::collections::HashMap::new();
        hits.iter()
            .map(|r| {
                let of_session = sessions.entry(r.session_id.as_str()).or_insert_with(|| {
                    self.sessions
                        .session_origins(&r.session_id)
                        .unwrap_or_else(|e| {
                            tracing::warn!(session = %r.session_id, error = %format!("{e:#}"), "where a session's messages came from couldn't be read");
                            Vec::new()
                        })
                });
                serde_json::json!({
                    "session_id": r.session_id,
                    "label": r.label,
                    "message_id": r.message_id,
                    "role": r.role,
                    "excerpt": r.excerpt,
                    "timestamp": r.timestamp.to_rfc3339(),
                    "origin": r.origin,
                    "session_origins": of_session,
                })
            })
            .collect()
    }

    fn handle_read(&self, input: SessionsInput, start: Instant) -> ToolResult {
        let identity_id = match scoped_identity("read", start) {
            Ok(id) => id,
            Err(refusal) => return refusal,
        };
        let ids = input
            .session_id
            .zip(input.message_id)
            .map(|(s, m)| (s.trim().to_string(), m.trim().to_string()))
            .filter(|(s, m)| !s.is_empty() && !m.is_empty());
        let Some((session_id, message_id)) = ids else {
            return ToolResult::failure(
                "Missing 'session_id' or 'message_id' — pass both from a search hit",
                start.elapsed().as_millis() as u64,
            );
        };
        let (entry, scopes) = match self.scope(&session_id, &identity_id) {
            // A turn's failure is no one's words: not read back as said.
            Scope::Visible { scopes } => (
                self.sessions
                    .read_archive_message(&session_id, &message_id)
                    .map(|entry| entry.filter(|e| !e.is_failure())),
                scopes,
            ),
            Scope::Hidden | Scope::OtherUser | Scope::Missing => (Ok(None), Scopes::new()),
        };
        let elapsed = start.elapsed().as_millis() as u64;
        match entry {
            Ok(Some(entry)) => ToolResult::success(read_result(&entry, &scopes), elapsed),
            Ok(None) => ToolResult::failure(
                format!("No message '{message_id}' in session '{session_id}'"),
                elapsed,
            ),
            Err(e) => ToolResult::failure(format!("session read failed: {e}"), elapsed),
        }
    }

    /// The one scope rule both actions apply: the caller's own sessions,
    /// never an eval's or a talk's, whose words are no person's, nor one a boss left behind in a scope it no longer
    /// oversees, nor one that read something private where that may not be
    /// read ([`crate::personal_access::seal_refusal`]).
    fn scope(&self, session_id: &str, identity_id: &str) -> Scope {
        match self.sessions.get(session_id) {
            Ok(Some(s)) if crate::turn_extraction::speaks_for_no_one(&s.channel) => Scope::Hidden,
            // Had while a boss in a scope it has left: that scope's.
            Ok(Some(s)) if crate::memory_fence::left_behind(&s) => Scope::Hidden,
            Ok(Some(s))
                if s.read_personal()
                    && crate::personal_access::seal_refusal(&s.read_scopes()).is_some() =>
            {
                Scope::Hidden
            }
            Ok(Some(s)) if s.owner == identity_id => Scope::Visible {
                scopes: s.read_scopes(),
            },
            Ok(Some(_)) => Scope::OtherUser,
            _ => Scope::Missing,
        }
    }
}

/// The caller's identity, or the refusal to run unscoped. Mirrors the memory
/// tool's DW-518 / DW-520 guard so a runaway code path that forgets to wrap
/// with `CURRENT_USER_ID.scope(...)` cannot leak another user's transcripts.
fn scoped_identity(action: &str, start: Instant) -> Result<String, ToolResult> {
    crate::user_config::current_identity_id().ok_or_else(|| {
        ToolResult::failure(
            format!(
                "sessions.{action} requires a user identity in scope; refusing to run unscoped"
            ),
            start.elapsed().as_millis() as u64,
        )
    })
}

fn read_result(entry: &TranscriptEntry, scopes: &Scopes) -> serde_json::Value {
    serde_json::json!({
        "action": "read",
        "session_id": entry.session_id,
        "message_id": entry.id,
        "role": entry.role,
        "content": entry.content,
        "timestamp": entry.timestamp.to_rfc3339(),
        "origin": recorded_origin(entry),
        PERSONAL_READ_KEY: !scopes.is_empty(),
        SEALED_SCOPES_KEY: scopes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_agent::runner::CURRENT_USER_ID;
    use workforce_common::session::{InMemorySessionStore, MessageRole, Session, SessionMessage};

    fn seed_session(store: &InMemorySessionStore, owner: &str, text: &str) -> String {
        let mut s = Session::new("slack:C1:T1", owner, "allan");
        let msg = SessionMessage {
            id: format!("m-{owner}-{}", text.len()),
            role: MessageRole::User,
            content: text.to_string(),
            tool_data: None,
            timestamp: chrono::Utc::now(),
            tokens: 0,
            external_id: None,
            attachments: None,
            trust_level: None,
            actor: None,
            desk: None,
            origin: None,
        };
        s.messages.push(msg);
        let id = s.id.clone();
        store.save(&s).expect("save");
        id
    }

    #[tokio::test]
    async fn search_returns_only_callers_own_sessions() {
        let store = Arc::new(InMemorySessionStore::new());
        let _mine = seed_session(store.as_ref(), "user-A", "Uganda hotel Kampala");
        let _other = seed_session(store.as_ref(), "user-B", "Uganda hotel Kampala");

        let tool = SessionsTool::new(store.clone());
        let out = CURRENT_USER_ID
            .scope("user-A".to_string(), async {
                tool.execute(serde_json::json!({
                    "action": "search",
                    "query": "Uganda hotel",
                }))
                .await
                .expect("execute")
            })
            .await;

        assert!(out.success, "expected success, got {:?}", out);
        let count = out.output["count"].as_u64().unwrap_or(0);
        assert_eq!(count, 1, "expected exactly the caller's own session");
        let suppressed = out.output["suppressed_other_user"].as_u64().unwrap_or(0);
        assert_eq!(
            suppressed, 1,
            "expected one cross-user match to be filtered out"
        );
    }

    #[tokio::test]
    async fn search_never_finds_an_evals_turn() {
        let store = Arc::new(InMemorySessionStore::new());
        let asked = seed_session(store.as_ref(), "user-A", "Uganda hotel Kampala");
        let mut eval = store.get(&asked).unwrap().unwrap();
        eval.channel = "eval:t1".into();
        store.save(&eval).unwrap();
        let chatted = seed_session(store.as_ref(), "user-A", "Uganda hotel in Kampala");

        let tool = SessionsTool::new(store.clone());
        let out = CURRENT_USER_ID
            .scope("user-A".to_string(), async {
                tool.execute(serde_json::json!({"action": "search", "query": "Uganda hotel"}))
                    .await
                    .expect("execute")
            })
            .await;
        let found: Vec<&str> = out.output["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["session_id"].as_str())
            .collect();
        assert_eq!(found, [chatted.as_str()]);
    }

    /// A conversation that read the person's bank is found only where the
    /// bank itself may be read, and finding it says so.
    #[tokio::test]
    async fn a_conversation_that_read_the_bank_is_found_only_where_the_bank_is_read() {
        use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
        let store = Arc::new(InMemorySessionStore::new());
        let banked = seed_session(store.as_ref(), "user-A", "Tesco 12.30");
        let mut marked = store.get(&banked).unwrap().unwrap();
        marked.mark_read_personal();
        store.save(&marked).unwrap();
        let tool = SessionsTool::new(store.clone());
        let search = || async {
            tool.execute(serde_json::json!({"action": "search", "query": "Tesco"}))
                .await
                .expect("execute")
                .output
        };
        let off_desk = CURRENT_USER_ID.scope("user-A".to_string(), search()).await;
        assert_eq!(off_desk["count"], 0, "{off_desk}");
        assert_eq!(off_desk[PERSONAL_READ_KEY], false);

        let desk = DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
            owner: "user-A".into(),
            attended: true,
            relayed: false,
            relayed_by: None,
        };
        let on_desk = CURRENT_USER_ID
            .scope(
                "user-A".to_string(),
                workforce_agent::runner::with_desk(Some(desk), search()),
            )
            .await;
        assert_eq!(on_desk["count"], 1, "{on_desk}");
        assert_eq!(on_desk[PERSONAL_READ_KEY], true);
        assert_eq!(on_desk[SEALED_SCOPES_KEY], serde_json::json!(["bank"]));
    }

    /// A conversation that read only what is sealed private is found in the
    /// person's Slack DM, says it read nothing but that, and is never found
    /// in a channel.
    #[tokio::test]
    async fn a_conversation_sealed_private_is_found_only_where_private_is_read() {
        use workforce_agent::runner::{
            CURRENT_CHANNEL_ID, CURRENT_CHAT_ORIGIN, CURRENT_WORKSPACE_ID,
        };
        let store = Arc::new(InMemorySessionStore::new());
        let private = seed_session(store.as_ref(), "user-A", "cardiologist on Monday");
        let mut marked = store.get(&private).unwrap().unwrap();
        marked.mark_read_scopes(&Scopes::from([workforce_common::seal::PRIVATE.to_string()]));
        store.save(&marked).unwrap();
        let tool = SessionsTool::new(store.clone());
        let search_in = |channel: &'static str| {
            let tool = &tool;
            CURRENT_USER_ID.scope(
                "user-A".to_string(),
                CURRENT_WORKSPACE_ID.scope(
                    "T1".to_string(),
                    CURRENT_CHANNEL_ID.scope(
                        channel.to_string(),
                        CURRENT_CHAT_ORIGIN.scope(true, async move {
                            tool.execute(
                                serde_json::json!({"action": "search", "query": "cardiologist"}),
                            )
                            .await
                            .expect("execute")
                            .output
                        }),
                    ),
                ),
            )
        };
        let in_channel = search_in("C1").await;
        assert_eq!(in_channel["count"], 0, "{in_channel}");
        let in_dm = search_in("D1").await;
        assert_eq!(in_dm["count"], 1, "{in_dm}");
        assert_eq!(in_dm[PERSONAL_READ_KEY], true);
        assert_eq!(in_dm[SEALED_SCOPES_KEY], serde_json::json!(["private"]));
    }

    #[tokio::test]
    async fn search_refuses_without_scoped_identity() {
        let store = Arc::new(InMemorySessionStore::new());
        let _ = seed_session(store.as_ref(), "user-A", "Uganda");
        let tool = SessionsTool::new(store.clone());

        let out = tool
            .execute(serde_json::json!({
                "action": "search",
                "query": "Uganda",
            }))
            .await
            .expect("execute");
        assert!(!out.success);
        let msg = out.error.as_deref().unwrap_or_default();
        assert!(
            msg.contains("unscoped") || msg.contains("identity"),
            "expected an unscoped-identity failure, got {msg}"
        );
    }

    #[tokio::test]
    async fn empty_query_is_rejected() {
        let store = Arc::new(InMemorySessionStore::new());
        let tool = SessionsTool::new(store);
        let out = CURRENT_USER_ID
            .scope("user-A".to_string(), async {
                tool.execute(serde_json::json!({
                    "action": "search",
                    "query": "   ",
                }))
                .await
                .expect("execute")
            })
            .await;
        assert!(!out.success);
    }

    fn seed_delivery(store: &InMemorySessionStore, owner: &str, text: &str) -> (String, String) {
        let mut s = Session::new("slack:D1", owner, "allan");
        s.add_user_message("send Sam the lyrics", None);
        let message_id = s.add_tool_message(
            "messaging.send",
            &serde_json::json!({ "channel": "D1", "text": text }),
            &serde_json::json!({ "ok": true }),
            true,
            12,
            None,
        );
        store.save(&s).expect("save");
        (s.id, message_id)
    }

    async fn run_as(tool: &SessionsTool, user: &str, input: serde_json::Value) -> ToolResult {
        CURRENT_USER_ID
            .scope(user.to_string(), async {
                tool.execute(input).await.expect("execute")
            })
            .await
    }

    fn read(session_id: &str, message_id: &str) -> serde_json::Value {
        serde_json::json!({
            "action": "read",
            "session_id": session_id,
            "message_id": message_id,
        })
    }

    #[tokio::test]
    async fn a_long_sent_message_is_found_and_read_back_in_full() {
        let store = Arc::new(InMemorySessionStore::new());
        let lyrics = format!("{} marmalade skies", "la ".repeat(3000));
        seed_delivery(store.as_ref(), "user-A", &lyrics);
        let tool = SessionsTool::new(store.clone());

        let found = run_as(
            &tool,
            "user-A",
            serde_json::json!({"action": "search", "query": "marmalade"}),
        )
        .await;
        let hit = &found.output["results"][0];
        assert_eq!(hit["role"], "tool");

        let out = run_as(
            &tool,
            "user-A",
            read(
                hit["session_id"].as_str().unwrap(),
                hit["message_id"].as_str().unwrap(),
            ),
        )
        .await;
        assert!(out.success, "{out:?}");
        assert_eq!(out.output["role"], "tool");
        assert_eq!(
            out.output["content"],
            format!(
                "Tool 'messaging.send' completed in 12ms\n\n{}",
                lyrics.trim()
            )
        );
    }

    #[tokio::test]
    async fn read_finds_nothing_outside_the_callers_own_sessions() {
        let store = Arc::new(InMemorySessionStore::new());
        let (mine, mine_msg) = seed_delivery(store.as_ref(), "user-A", "hello");
        let (theirs, theirs_msg) = seed_delivery(store.as_ref(), "user-B", "hello");
        let (eval, eval_msg) = seed_delivery(store.as_ref(), "user-A", "hello");
        let mut eval_session = store.get(&eval).unwrap().unwrap();
        eval_session.channel = "eval:t1".into();
        store.save(&eval_session).unwrap();
        let tool = SessionsTool::new(store.clone());

        for (session_id, message_id) in [
            (theirs.as_str(), theirs_msg.as_str()),
            (eval.as_str(), eval_msg.as_str()),
            (mine.as_str(), "no-such-message"),
            ("no-such-session", mine_msg.as_str()),
        ] {
            let out = run_as(&tool, "user-A", read(session_id, message_id)).await;
            assert!(
                !out.success,
                "{session_id}/{message_id} must not be readable"
            );
            assert_eq!(
                out.error.as_deref(),
                Some(format!("No message '{message_id}' in session '{session_id}'").as_str())
            );
        }
        assert!(
            run_as(&tool, "user-A", read(&mine, &mine_msg))
                .await
                .success
        );
    }

    #[tokio::test]
    async fn read_refuses_without_scoped_identity_or_ids() {
        let store = Arc::new(InMemorySessionStore::new());
        let (session_id, message_id) = seed_delivery(store.as_ref(), "user-A", "hello");
        let tool = SessionsTool::new(store.clone());

        let unscoped = tool
            .execute(read(&session_id, &message_id))
            .await
            .expect("execute");
        assert!(!unscoped.success);
        assert!(unscoped
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("unscoped"));

        let missing = run_as(
            &tool,
            "user-A",
            serde_json::json!({"action": "read", "session_id": session_id}),
        )
        .await;
        assert!(!missing.success);
    }

    /// Spoken messages are found by that alone, past any number the caller
    /// may not read, and what isn't known is said to be left out.
    #[tokio::test]
    async fn a_search_by_mode_finds_all_the_caller_may_read_and_says_what_it_leaves_out() {
        use workforce_core::origin::{App, MessageOrigin, Mode};
        let today = chrono::Utc::now().date_naive().to_string();
        let store = Arc::new(InMemorySessionStore::new());
        let aloud = Some(MessageOrigin::new(App::Iphone, Mode::Voice));
        let keep = |channel: &str, owner: &str, text: &str, origin| {
            let mut session = store.get_or_create(channel, owner, "agent").unwrap();
            session.add_user_message(text, None);
            session.came_from(origin);
            store.save(&session).unwrap();
        };
        keep("desk", "sam", "book the ferry", aloud);
        let mut old = store.get_or_create("slack:D1", "sam", "agent").unwrap();
        old.add_user_message(
            "typed before any of this was kept",
            Some("1700000000.000100"),
        );
        store.save(&old).unwrap();
        keep("desk", "alex", "book their ferry", aloud);
        for i in 0..40 {
            let mut left = store
                .get_or_create(&format!("desk:left-{i}"), "sam", "agent")
                .unwrap();
            left.add_user_message("said where it can't be read", None);
            left.came_from(aloud);
            left.mark_read_personal();
            store.save(&left).unwrap();
        }
        let tool = SessionsTool::new(store.clone());
        let search = |input: serde_json::Value| run_as(&tool, "sam", input);
        let found = search(serde_json::json!({
            "action": "search", "mode": "voice", "limit": 1,
        }))
        .await;
        assert!(found.success, "{:?}", found.error);
        assert_eq!(found.output["count"], 1, "{}", found.output);
        let hit = &found.output["results"][0];
        assert!(hit["excerpt"].as_str().unwrap().contains("book the ferry"));
        let origin = serde_json::json!({ "app": "iphone", "mode": "voice" });
        assert_eq!(hit["origin"], origin);
        assert_eq!(hit["session_origins"], serde_json::json!([origin]));
        assert_eq!(found.output["unrecorded"], UNRECORDED);

        // By date alone, one that may be theirs isn't left out unsaid.
        let by_date = serde_json::json!({ "action": "search", "from": today });
        let found = search(by_date.clone()).await;
        assert!(found.output["unrecorded"].is_null(), "{}", found.output);
        let mut older = store.get_or_create("slack:D2", "sam", "agent").unwrap();
        older.add_user_message("sent before its id was kept", None);
        store.save(&older).unwrap();
        let found = search(by_date).await;
        assert_eq!(found.output["count"], 2, "{}", found.output);
        assert_eq!(found.output["unrecorded"], UNRECORDED);

        let refused = search(serde_json::json!({ "action": "search", "app": "fax" })).await;
        assert!(!refused.success);
    }
}
