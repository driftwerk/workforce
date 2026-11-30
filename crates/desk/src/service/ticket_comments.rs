//! A ticket's comments, for the person: read from its issue when it is
//! opened and stale, and posted to it as them; a ticket of their own keeps
//! its comments here.

use serde_json::json;
use uuid::Uuid;

use super::{Desk, DeskError};
use crate::board_sync::{Remote, RemoteError};
use crate::crew::{self, By, Kind, PartyKind};
use crate::ticket_comments::{self as comments, Comment, FRESH};
use crate::ticket_history::{self as history, HistoryEvent};

fn internal(e: eyre::Report) -> DeskError {
    DeskError::Internal(e)
}

/// Why a comment wasn't posted.
#[derive(Debug, thiserror::Error)]
pub enum CommentPost {
    #[error(transparent)]
    Desk(#[from] DeskError),
    /// The hub holds the call for the person's approval.
    #[error("waiting for approval")]
    Waiting,
    #[error("{0}")]
    Remote(RemoteError),
    /// It is on the issue, but Desk couldn't keep its copy: it comes back
    /// when the issue's comments are next read. Posting again would post it
    /// twice. The comment as posted, with no id here ([`Uuid::nil`]): there
    /// is no copy to name.
    #[error("posted, but not kept here")]
    NotKept(Box<Comment>),
}

/// Where a synced ticket's comment goes: through `remote`, the board's sync,
/// for the link `link`.
pub struct PostVia<'a> {
    pub remote: &'a dyn Remote,
    pub link: Uuid,
}

impl Desk {
    /// Ticket `id`'s comments, as kept.
    pub async fn ticket_comments(&self, id: Uuid) -> Result<Vec<Comment>, DeskError> {
        let t = self.ticket_of(id).await?;
        let synced = t.external.as_ref().is_some_and(|e| e.synced);
        self.0.store.comments_of(id, synced).await.map_err(internal)
    }

    /// Whether ticket `id`'s issue's comments want reading: never read, read
    /// more than [`FRESH`] ago, or the issue changed since.
    pub async fn comments_stale(&self, id: Uuid) -> Result<bool, DeskError> {
        let t = self.ticket_of(id).await?;
        // A GitHub issue's comments stay there: its view shows Desk's own.
        let Some(e) = t
            .external
            .as_ref()
            .filter(|e| e.synced && e.system != crate::board::System::Github)
        else {
            return Ok(false);
        };
        Ok(match e.details.comments_at {
            None => true,
            Some(at) => crate::crew::now() - at > FRESH || e.remote_updated_at > at,
        })
    }

    /// Reads ticket `id`'s issue's comments through `remote` and keeps them.
    pub async fn read_ticket_comments(
        &self,
        id: Uuid,
        remote: &dyn Remote,
    ) -> Result<Vec<Comment>, RemoteError> {
        let fail = |e: DeskError| RemoteError::Failed(e.to_string());
        let t = self.ticket_of(id).await.map_err(fail)?;
        let Some(e) = t
            .external
            .clone()
            .filter(|e| e.synced && e.system != crate::board::System::Github)
        else {
            return self.ticket_comments(id).await.map_err(fail);
        };
        // Before the call: a comment Desk posts from here on may postdate
        // its answer, so this read never takes it as deleted.
        let asked_at = crate::crew::now();
        let read = match e.system {
            crate::board::System::Jira => {
                comments::jira_comments(&comments::jira_pages(&jira_pages(remote, &e.key).await?))
            }
            crate::board::System::Linear | crate::board::System::Github => {
                let (tool, args) = comments::list_call(e.system, &e.key);
                let answer = crate::board_sync::call(remote, e.system, tool, args).await?;
                comments::linear_comments(&answer)
            }
        }
        .map_err(|why| {
            RemoteError::Failed(format!(
                "{}'s comments weren't read: {why}",
                e.system.title()
            ))
        })?;
        self.0
            .store
            .put_remote_comments(id, &read, asked_at)
            .await
            .map_err(|e| fail(internal(e)))?;
        // When they were read: a version race only means they're read again.
        let mut t = self.ticket_of(id).await.map_err(fail)?;
        if let Some(ext) = t.external.as_mut() {
            ext.details.comments_at = Some(crate::crew::now());
        }
        if let Err(e) = self.save_ticket(&mut t).await {
            tracing::debug!(ticket = %id, error = %e, "when its comments were read wasn't kept");
        }
        self.ticket_comments(id).await.map_err(fail)
    }

    /// Ticket `id`'s issue's history, as last read; none when it never
    /// was, or the ticket isn't synced (any more, or never was).
    pub async fn remote_history(&self, id: Uuid) -> Result<Option<Vec<HistoryEvent>>, DeskError> {
        let t = self.ticket_of(id).await?;
        if !t.external.as_ref().is_some_and(|e| e.synced) {
            return Ok(None);
        }
        Ok(self
            .0
            .store
            .history_of(id)
            .await
            .map_err(internal)?
            .map(|(events, _)| events))
    }

    /// Reads ticket `id`'s issue's history through `remote` and keeps it,
    /// when its comments are read and it wasn't in the last
    /// [`history::FRESH`]. An answer with no history (an older hub) keeps
    /// what was kept. Never needed: the caller logs a failure and shows the
    /// comments all the same.
    pub async fn read_remote_history(
        &self,
        id: Uuid,
        remote: &dyn Remote,
    ) -> Result<(), RemoteError> {
        self.read_history(id, remote, false).await
    }

    /// Board `board`'s tickets' issue histories kept before Desk kept who
    /// made each change there by id (as the person is known), read again
    /// once through `remote`, [`history::REREAD_PER_PASS`] a pass, so a
    /// description edit of theirs is told apart from another's by id, not
    /// by name. Once, from the first pass after the upgrade: a history
    /// read since is never read again for it, and the board is done once a
    /// pass finds none left. How many were read.
    pub async fn reread_unnamed_histories(&self, board: Uuid, remote: &dyn Remote) -> usize {
        let key = format!("{}{board}", history::REREAD_KEY);
        let from = match self.0.store.setting(&key).await {
            Ok(Some(v)) if v["done"] == json!(true) => return 0,
            Ok(Some(v)) => v["from"]
                .as_str()
                .and_then(|at| at.parse::<chrono::DateTime<chrono::Utc>>().ok()),
            Ok(None) => None,
            Err(e) => {
                tracing::info!(board = %board, error = format!("{e:#}"), "whether a board's histories were read again wasn't known");
                return 0;
            }
        };
        let from = match from {
            Some(at) => at,
            None => {
                let at = crate::crew::now();
                if let Err(e) = self
                    .0
                    .store
                    .put_setting(&key, &json!({ "from": at.to_rfc3339() }))
                    .await
                {
                    tracing::info!(board = %board, error = format!("{e:#}"), "a board's histories weren't marked to be read again");
                    return 0;
                }
                at
            }
        };
        let tickets = match self.0.store.board_tickets(board).await {
            Ok(t) => t,
            Err(_) => return 0,
        };
        let mut due = Vec::new();
        for t in tickets
            .iter()
            .filter(|t| t.external.as_ref().is_some_and(|e| e.synced))
        {
            if let Ok(Some((events, at))) = self.0.store.history_of(t.id).await {
                if at < from && history::unnamed(&events) {
                    due.push(t.id);
                }
            }
        }
        let mut read = 0;
        for id in due.iter().take(history::REREAD_PER_PASS) {
            match self.read_history(*id, remote, true).await {
                Ok(()) => read += 1,
                Err(e) => {
                    tracing::info!(ticket = %id, error = %e, "a ticket's history wasn't read again");
                    // Waiting on the person or failing: the next pass tries.
                    return read;
                }
            }
        }
        if due.len() <= history::REREAD_PER_PASS {
            let done = json!({ "from": from.to_rfc3339(), "done": true });
            if let Err(e) = self.0.store.put_setting(&key, &done).await {
                tracing::info!(board = %board, error = format!("{e:#}"), "a board's histories weren't marked read again");
            }
        }
        read
    }

    /// [`Self::read_remote_history`], and when `again`, whether or not it
    /// was read in the last [`history::FRESH`].
    async fn read_history(
        &self,
        id: Uuid,
        remote: &dyn Remote,
        again: bool,
    ) -> Result<(), RemoteError> {
        let fail = |e: DeskError| RemoteError::Failed(e.to_string());
        let t = self.ticket_of(id).await.map_err(fail)?;
        // GitHub's issue history isn't read: its view shows Desk's own.
        let Some(e) = t
            .external
            .clone()
            .filter(|e| e.synced && e.system != crate::board::System::Github)
        else {
            return Ok(());
        };
        let now = crate::crew::now();
        let kept = self
            .0
            .store
            .history_of(id)
            .await
            .map_err(|e| fail(internal(e)))?;
        if !again && kept.is_some_and(|(_, at)| now - at < history::FRESH) {
            return Ok(());
        }
        let writer = self.writer_of(t.board, e.system, remote).await;
        let (tool, args) = history::history_call(e.system, &e.key);
        // Quiet: never needed, so never held for an approval.
        let answer = crate::board_sync::call_quiet(remote, e.system, tool, args).await?;
        let events = match e.system {
            crate::board::System::Jira => history::jira_history(&answer, writer.as_deref()),
            crate::board::System::Linear | crate::board::System::Github => {
                history::linear_history(&answer, writer.as_deref())
            }
        };
        if let Some(events) = events {
            self.0
                .store
                .put_history(id, &events, now)
                .await
                .map_err(|e| fail(internal(e)))?;
        }
        Ok(())
    }

    /// The account board `board`'s link writes with, when it is a shared
    /// key: only then are Desk's changes told apart from the person's own.
    /// Kept on the link once the hub's identity tool names it (asked
    /// quietly), and asked again after who the person is is checked.
    async fn writer_of(
        &self,
        board: Uuid,
        system: crate::board::System,
        remote: &dyn Remote,
    ) -> Option<String> {
        let s = self.board_of(board).await.ok()?.sync?;
        let source = s.me_source.filter(|m| m.on_a_shared_key())?;
        if let Some(kept) = s.key_account {
            return Some(kept);
        }
        let link = s.link;
        let tool = crate::board_sync::identity_tool(system);
        let answer = crate::board_sync::call_quiet(remote, system, tool, json!({}))
            .await
            .ok()?;
        let writer = history::writer_of(system, &answer)?;
        let keep = writer.clone();
        let kept = self
            .change_sync(board, move |s| {
                // Only on the link, and for the person, it was asked for.
                if s.link == link && s.me_source == Some(source) && s.key_account.is_none() {
                    s.key_account = Some(keep);
                }
            })
            .await;
        if let Err(e) = kept {
            tracing::debug!(board = %board, error = %e, "the key's account wasn't kept");
        }
        Some(writer)
    }

    /// Posts `body` on ticket `id` as `by`: on a synced ticket, to its issue
    /// through `via`, as the person, and only when `by` is the person (their
    /// words go there unprefixed, so no one else's may); on a ticket of
    /// their own, kept here.
    pub async fn post_ticket_comment(
        &self,
        id: Uuid,
        body: &str,
        by: &By,
        via: Option<PostVia<'_>>,
    ) -> Result<Comment, CommentPost> {
        let body = crate::line::typable(body).trim().to_string();
        if body.is_empty() {
            return Err(DeskError::Invalid("Write the comment first.".into()).into());
        }
        if body.chars().count() > comments::BODY_MAX {
            return Err(DeskError::Invalid(format!(
                "A comment is at most {} characters.",
                comments::BODY_MAX
            ))
            .into());
        }
        let t = self.ticket_of(id).await?;
        let key = self.key_of(&t).await?;
        let remote_id = match (&t.external, via) {
            (Some(e), Some(via)) => {
                if by.party.kind != PartyKind::You {
                    return Err(DeskError::Conflict(format!(
                        "Only you post on {key}'s {} issue as yourself.",
                        e.system.title()
                    ))
                    .into());
                }
                if !e.writable_by(via.link) {
                    return Err(DeskError::Conflict(format!(
                        "{key} isn't synced from this board any more: comment on it in {}.",
                        e.system.title()
                    ))
                    .into());
                }
                let (tool, args) = comments::add_call(e.system, &e.key, &body);
                let answer = crate::board_sync::call(via.remote, e.system, tool, args)
                    .await
                    .map_err(|e| match e {
                        RemoteError::Waiting { .. } => CommentPost::Waiting,
                        e => CommentPost::Remote(e),
                    })?;
                Some(comments::posted_id(e.system, &answer).ok_or_else(|| {
                    CommentPost::Remote(RemoteError::Failed(format!(
                        "{} didn't say it took the comment",
                        e.system.title()
                    )))
                })?)
            }
            (Some(e), None) => {
                return Err(DeskError::Conflict(format!(
                    "{key} is a {} issue: its comments go there.",
                    e.system.title()
                ))
                .into())
            }
            (None, _) => None,
        };
        // Once it's on the issue: a read asked for before now may not list
        // it, and never takes it as deleted (`put_remote_comments`).
        let at = crate::crew::now();
        let author = comments::author_from(&by.party);
        let kept = self
            .0
            .store
            .add_comment(id, remote_id.as_deref(), &author, &by.party, &body, at)
            .await;
        let (cid, kept_ok) = match (kept, &remote_id) {
            (Ok(cid), _) => (cid, true),
            (Err(e), None) => return Err(internal(e).into()),
            // On the issue already: said as posted, never as failed.
            (Err(e), Some(_)) => {
                tracing::warn!(ticket = %id, error = %e, "a posted comment wasn't kept here");
                (Uuid::nil(), false)
            }
        };
        // A boss's comment whose turn's reading isn't kept is taken as from
        // before Desk said.
        if kept_ok {
            if let Err(e) = self.stamp_written(cid, by, true).await {
                tracing::warn!(ticket = %id, error = %e, "what a comment's writer had read wasn't kept");
            }
        }
        let group = self.board_of(t.board).await.ok().and_then(|b| b.group);
        self.note(
            by.event(
                Kind::TicketCommented,
                None,
                format!("commented on {key}: “{}”", crew::clip(&body, 400)),
            )
            .detail(json!({ "comment": body }))
            .about_ticket(t.id, group.as_deref()),
        );
        let comment = Comment {
            id: cid,
            remote_id,
            only_here: false,
            author,
            posted_by: Some(by.party.clone()),
            body,
            flagged: false,
            at,
            edited_at: None,
            parent: None,
        };
        match kept_ok {
            true => Ok(comment),
            false => Err(CommentPost::NotKept(Box::new(comment))),
        }
    }
}

/// `key`'s Jira comments a page at a time, until all are read or
/// [`comments::JIRA_READ_MAX`] are. A page after the first that fails or
/// lists none ends the read there: what was read is kept, and, not being
/// whole, deletes nothing.
async fn jira_pages(remote: &dyn Remote, key: &str) -> Result<Vec<serde_json::Value>, RemoteError> {
    let system = crate::board::System::Jira;
    let (tool, args) = comments::jira_page_call(key, 0);
    let mut pages = vec![crate::board_sync::call(remote, system, tool, args).await?];
    while let Some(start) = comments::jira_next_page(&pages) {
        let (tool, args) = comments::jira_page_call(key, start);
        match crate::board_sync::call(remote, system, tool, args).await {
            Ok(page) if page["comments"].is_array() => pages.push(page),
            Ok(_) => break,
            Err(e) => {
                tracing::debug!(issue = key, error = %e, "a page of comments wasn't read");
                break;
            }
        }
    }
    Ok(pages)
}
