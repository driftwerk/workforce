//! `notify`: pop up a notification for the person the agent works for, now.
//! The sibling of `reminder`, which waits for a time: it reaches only the
//! person whose turn it is, never anyone else, and the person's own mute,
//! quiet hours and hourly limits hold it.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;
use eyre::Result;
use serde::Deserialize;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_core::desk::{Importance, NoticeOpen};

use crate::notices::send::{send, Reach, Sending, Sent};
use crate::notices::{Filter, Held, Notice, NoticeStore, BODY_MAX, TITLE_MAX};
use crate::scheduler::Scheduler;

/// How many of its notifications `list` shows the agent.
const LISTED: usize = 20;

const DESCRIPTION: &str = "Pop up a notification for the person you are working for, right now, \
     like a reminder but immediate. Use it when they asked you to tell them something, or for \
     something they would want to know the moment it happens. It reaches only them. It is not \
     for chat: your answers go in the conversation. To tell them later use `reminder`; to keep \
     watching something first, use a `scheduler` job that ends with `notify` (see the playbook \
     \"notify me when\"). Not the monitor's `notify` action, which posts what a monitor saw.";

pub struct NotifyTool {
    scheduler: Arc<Scheduler>,
    store: Arc<dyn NoticeStore>,
}

impl NotifyTool {
    pub fn new(scheduler: Arc<Scheduler>, store: Arc<dyn NoticeStore>) -> Self {
        Self { scheduler, store }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Act {
    Send,
    List,
}

#[derive(Debug, Deserialize)]
struct NotifyInput {
    #[serde(default = "send_act")]
    action: Act,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    open: Option<NoticeOpen>,
    #[serde(default)]
    importance: Importance,
    #[serde(default)]
    key: Option<String>,
}

const fn send_act() -> Act {
    Act::Send
}

/// Why `input` can't be sent, if it can't.
fn refused(input: &NotifyInput) -> Option<String> {
    let title = input.title.trim();
    if title.is_empty() {
        Some("Missing 'title': what should the notification say?".into())
    } else if title.chars().count() > TITLE_MAX {
        Some(format!("'title' is at most {TITLE_MAX} characters"))
    } else if input.body.trim().chars().count() > BODY_MAX {
        Some(format!("'body' is at most {BODY_MAX} characters"))
    } else {
        input
            .open
            .as_ref()
            .and_then(NoticeOpen::refused)
            .map(str::to_string)
    }
}

/// What the agent is told became of a notification: a status and a plain
/// sentence of what to do next.
fn told(sent: &Sent) -> serde_json::Value {
    let (status, id, said) = match sent {
        Sent::Delivered(id, reached) if reached.desk => {
            ("delivered", id, "Sent: it popped up for them now.")
        }
        Sent::Delivered(id, _) => (
            "delivered",
            id,
            "Sent: they have no Desk conversation with you here, so it reached them another way \
             (Slack or their voice device).",
        ),
        Sent::Held(id, Held::Quiet) => (
            "held",
            id,
            "It's their quiet hours: it waits silently in their notification history. You may \
             tell them you've left it for them.",
        ),
        Sent::Held(id, Held::Muted) => (
            "muted",
            id,
            "They have muted your notifications: nothing popped up. Say it in the conversation \
             instead.",
        ),
        Sent::Held(id, Held::Limited) => (
            "limited",
            id,
            "You are over your hourly limit of notifications: nothing popped up. Stop notifying, \
             and say it once in the conversation instead.",
        ),
        Sent::Duplicate(id) => (
            "duplicate",
            id,
            "You sent this already (same key): nothing more to do.",
        ),
    };
    serde_json::json!({ "status": status, "id": id, "message": said })
}

/// A notification as `list` shows it to the agent that sent it.
fn listed(notice: &Notice) -> serde_json::Value {
    serde_json::json!({
        "id": notice.id,
        "title": notice.title,
        "importance": notice.importance,
        "state": notice.state,
        "held": notice.held,
        "sent_at": notice.created_at.to_rfc3339(),
    })
}

#[async_trait]
impl Tool for NotifyTool {
    fn name(&self) -> &str {
        "notify"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["send", "list"],
                    "description": "send (default) pops it up now; list shows what you sent them lately"
                },
                "title": {
                    "type": "string",
                    "maxLength": TITLE_MAX,
                    "description": "What it says, plain text (for send)"
                },
                "body": {
                    "type": "string",
                    "maxLength": BODY_MAX,
                    "description": "More detail, plain text, optional"
                },
                "open": {
                    "type": "object",
                    "description": "Where Open goes; this conversation when unsaid. One of: {\"url\": \"https://…\"}, {\"session\": \"<Desk session id>\"}, {\"room\": \"<Desk room id>\"}",
                    "properties": {
                        "url": { "type": "string" },
                        "session": { "type": "string" },
                        "room": { "type": "string" }
                    }
                },
                "importance": {
                    "type": "string",
                    "enum": ["normal", "important"],
                    "description": "important looks it, has a tighter hourly limit, and may pass their quiet hours"
                },
                "key": {
                    "type": "string",
                    "description": "The same key within 24 hours notifies once: use it when you might send this twice"
                }
            }
        })
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolResult> {
        let start = Instant::now();
        let ms = || start.elapsed().as_millis() as u64;
        let input: NotifyInput = match serde_json::from_value(input) {
            Ok(input) => input,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("Invalid notify input: {e}"),
                    ms(),
                ))
            }
        };
        let Some(owner) = crate::user_config::current_identity_id() else {
            return Ok(ToolResult::failure(
                "Nobody to notify: notify only works in a conversation with the person, or a \
                 job they set up.",
                ms(),
            ));
        };
        let service = self.scheduler.service();
        match input.action {
            Act::List => {
                let sent = self
                    .store
                    .list(
                        &owner,
                        &Filter {
                            agent: Some(service.agent_id.as_str().to_string()),
                            limit: LISTED,
                            ..Filter::default()
                        },
                    )
                    .await?;
                Ok(ToolResult::success(
                    serde_json::json!({ "notifications": sent.iter().map(listed).collect::<Vec<_>>() }),
                    ms(),
                ))
            }
            Act::Send => {
                if let Some(refusal) = refused(&input) {
                    return Ok(ToolResult::failure(refusal, ms()));
                }
                let sent = send(
                    self.store.as_ref(),
                    Reach {
                        service: &service,
                        voice: self.scheduler.voice_announcer().map(Arc::as_ref),
                    },
                    &owner,
                    Sending {
                        title: input.title,
                        body: input.body,
                        open: input.open,
                        importance: input.importance,
                        key: input.key,
                    },
                    Utc::now(),
                )
                .await;
                Ok(match sent {
                    Ok(sent) => ToolResult::success(told(&sent), ms()),
                    Err(e) => ToolResult::failure(
                        format!("{e:#}. Sending it again with the same key is safe."),
                        ms(),
                    ),
                })
            }
        }
    }
}

#[cfg(test)]
#[path = "notify_tool_tests.rs"]
mod tests;
