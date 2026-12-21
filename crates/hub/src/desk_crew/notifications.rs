//! `crew.notifications`: what the agents popped up for the person and the
//! reminders that fired for them, newest first, as their Desk's History
//! shows it, so "what was that notification?" has an answer: each with the
//! agent that sent it, when, what it said, where it opens and what became
//! of it. Only the agents the boss's scope holds.

use serde_json::{json, Value};
use uuid::Uuid;

use super::tools::Bound;
use super::watcher::reported;
use super::{name_of, CrewHub};
use crate::notices::{Before, Filter, Notice, NoticeStore};

pub const NAME: &str = "crew.notifications";

pub const DESCRIPTION: &str = "The person's notifications and reminders, newest first, as their \
Desk's History shows them: what each agent popped up for them, and each reminder that fired, with \
the agent that sent it, when, its title and body, where it opens, and what became of it (unseen, \
seen, opened, dismissed, or held back and why). Read it when they ask what a notification or \
reminder was, or who sent it. agent_id gives one agent's only; older_than (the oldest id a page \
gave) reads on.";

/// The default and the most one call gives.
const SHOWN: usize = 20;
const MOST: usize = 50;

pub fn schema() -> Value {
    json!({ "type": "object", "properties": {
        "agent_id": { "type": "string", "description": "One agent's only; every agent you oversee when not said" },
        "older_than": { "type": "string", "description": "The id of the oldest one a page gave, to read on from it" },
        "limit": { "type": "integer", "minimum": 1, "maximum": MOST, "description": "At most this many; 20 when not said" }
    }})
}

fn unread(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "reading the person's notifications failed");
    "The notifications could not be read just now.".to_string()
}

impl CrewHub {
    pub(super) async fn notifications_tool(
        &self,
        b: &Bound,
        input: &Value,
    ) -> Result<Value, String> {
        let agent = input["agent_id"]
            .as_str()
            .map(|id| self.agent_seen(id, &b.seen).map(|_| id.to_string()))
            .transpose()?;
        let among = agent.is_none().then(|| {
            self.services()
                .iter()
                .map(|service| service.agent_id.to_string())
                .filter(|id| self.agent_in(id, &b.seen))
                .collect()
        });
        let store = crate::notices::installed().ok_or("This hub keeps no notifications.")?;
        let Some(owner) = self.person(Some(&b.service)) else {
            return Ok(json!({ "notifications": [] }));
        };
        let before = match input["older_than"].as_str() {
            Some(id) => Some(before(store.as_ref(), &owner, id).await?),
            None => None,
        };
        let limit = input["limit"]
            .as_u64()
            .map_or(SHOWN, |l| (l as usize).clamp(1, MOST));
        let page = store
            .list(
                &owner,
                &Filter {
                    agent,
                    among,
                    before,
                    limit,
                    ..Filter::default()
                },
            )
            .await
            .map_err(unread)?;
        let older = page.last().filter(|_| page.len() == limit).map(|n| n.id);
        let rows: Vec<Value> = page.iter().map(|n| self.notice_row(n)).collect();
        Ok(json!({
            "notifications": reported(&Value::from(rows).to_string(), "the person's notifications and reminders"),
            "older_than": older,
        }))
    }

    /// `n` as the boss reads it: the agent by its name beside its id.
    fn notice_row(&self, n: &Notice) -> Value {
        let agent = self
            .state
            .registry
            .get(&n.agent_id)
            .map_or_else(|| n.agent_id.clone(), |service| name_of(&service));
        json!({
            "id": n.id,
            "kind": n.kind,
            "agent_id": n.agent_id,
            "agent": agent,
            "title": n.title,
            "body": n.body,
            "open": n.open,
            "importance": n.importance,
            "held": n.held,
            "state": n.state,
            "acted_at": n.acted_at.map(|t| t.to_rfc3339()),
            "acted_on": n.acted_on,
            "sent_at": n.created_at.to_rfc3339(),
        })
    }
}

/// Where a page past `owner`'s notification `id` starts.
async fn before(store: &dyn NoticeStore, owner: &str, id: &str) -> Result<Before, String> {
    let gone = || format!("older_than {id:?} is none of theirs: give an id a page gave.");
    let id = Uuid::parse_str(id.trim()).map_err(|_| gone())?;
    store
        .states(owner, &[id])
        .await
        .map_err(unread)?
        .first()
        .map(|n| Before {
            at: n.created_at,
            id: n.id,
        })
        .ok_or_else(gone)
}
