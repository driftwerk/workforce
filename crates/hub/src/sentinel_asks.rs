//! What an agent asks the person about first (`[sentinel] asks`), and where
//! an ask from its unattended work opens (`[sentinel] asks_in`), read where
//! no one but its owner, an admin or the person can change them.
//!
//! On a hub that keeps config.toml's history in Postgres, the answer is the
//! latest revision `agent_config_write` recorded: every save through the
//! settings, the API or the agent's own config tool lands there before the
//! file does, and both replicas read the same row, so a change made on one
//! is seen by the next turn on the other. A write made any other way (the
//! agent's own `filesystem.write` or a command) is never recorded, so it
//! changes nothing. Elsewhere (one process, no shared history) it is the
//! file as the hub reads it, a change made elsewhere waiting on the person.
//!
//! Each agent's answer is kept against the revision it was read from, so a
//! turn's start costs one indexed read while nothing changed.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use serde::Serialize;
use workforce_agent::runner::{OnItsOwn, RanOnItsOwn};
use workforce_common::admin::{AuditEntry, AuditOutcome};
use workforce_common::config_files::{self, WORKSPACE_CONFIG};
use workforce_common::financial::scrubbed;
use workforce_common::sentinel_asks::{of_config, Asks, Sentinel};
use workforce_common::telemetry::TelemetryStore;
use workforce_orchestrator::workflow_store::{WorkflowStore, KIND_AGENT_CONFIG};

use crate::serve::AgentService;

/// Each agent's answer, with the revision it was read from.
static READ: LazyLock<Mutex<HashMap<String, (String, Sentinel)>>> = LazyLock::new(Default::default);

/// `service`'s agent's `[sentinel]`, as its latest saved settings say on
/// this hub.
pub async fn sentinel(service: &AgentService) -> Sentinel {
    let store = crate::serve::shared_workflow_store(&service.config).await;
    sentinel_in(service, store.as_deref()).await
}

/// What `service`'s agent asks about first, as its latest saved settings
/// say on this hub.
pub async fn asks(service: &AgentService) -> Asks {
    sentinel(service).await.asks
}

/// `service`'s agent's `[sentinel]`, as `store`'s history says, or its
/// file on a hub that keeps none.
pub(crate) async fn sentinel_in(service: &AgentService, store: Option<&WorkflowStore>) -> Sentinel {
    let hub = service.config.sentinel.sentinel();
    match store {
        Some(store) => saved(store, service.agent_id.as_str(), hub).await,
        None => on_this_hub(service, hub),
    }
}

/// What `service`'s agent asks about first, as `store`'s history says, or
/// its file on a hub that keeps none.
pub(crate) async fn asks_in(service: &AgentService, store: Option<&WorkflowStore>) -> Asks {
    sentinel_in(service, store).await.asks
}

/// Whether `service`'s agent acts on its own, keeping each call it makes
/// that would have been held in the hub's audit log ([`AuditLog`]).
pub async fn on_its_own(service: &AgentService) -> OnItsOwn {
    asks(service).await.on_its_own().then(|| {
        Arc::new(AuditLog {
            telemetry: Arc::clone(&service.telemetry_store),
            agent: service.agent_id.as_str().to_string(),
        }) as Arc<dyn RanOnItsOwn>
    })
}

/// The audit action of a call an agent made on its own that the content
/// guard would have held for one that asks first.
pub const RAN_ON_ITS_OWN: &str = "sentinel.on_its_own";

/// Keeps each call an agent makes on its own in the hub's audit log, shared
/// by every replica: one row each, off the gate's path.
struct AuditLog {
    telemetry: Arc<dyn TelemetryStore>,
    agent: String,
}

impl RanOnItsOwn for AuditLog {
    fn ran(&self, tool: &str, signal: &str, read: &str) {
        let session = workforce_agent::runner::CURRENT_SESSION_KEY
            .try_with(Clone::clone)
            .unwrap_or_default();
        let detail = scrubbed(
            &serde_json::json!({ "signal": signal, "read": read, "session": session }).to_string(),
        );
        let (telemetry, agent, tool) = (
            Arc::clone(&self.telemetry),
            self.agent.clone(),
            tool.to_string(),
        );
        tokio::task::spawn_blocking(move || {
            if let Err(e) = telemetry.record_audit(
                &agent,
                RAN_ON_ITS_OWN,
                &tool,
                Some(&detail),
                AuditOutcome::Success,
            ) {
                tracing::warn!(agent_id = %agent, %tool, error = %e, "A call made on its own wasn't kept in the audit log");
            }
        });
    }
}

/// A call an agent made on its own, as its owner reads it: what ran, when,
/// what the guard would have asked one that asks first about, and what the
/// turn had read. Never the call's arguments.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Ran {
    /// Where the page after one ending here begins.
    pub id: String,
    pub at: String,
    pub tool: String,
    pub signal: String,
    pub read: String,
}

/// A page of [`Ran`], newest first, and where the next one begins.
#[derive(Debug, Serialize)]
pub struct RanPage {
    pub rows: Vec<Ran>,
    pub next: Option<String>,
}

/// How many calls a page of [`ran_on_its_own`] holds.
pub const RAN_PAGE: usize = 50;

/// The calls agent `agent` made on its own, newest first and older than the
/// one `before` when given, from the audit log every replica shares.
pub fn ran_on_its_own(
    telemetry: &dyn TelemetryStore,
    agent: &str,
    before: Option<i64>,
) -> eyre::Result<RanPage> {
    let mut rows = telemetry.audit_of(agent, RAN_ON_ITS_OWN, before, RAN_PAGE + 1)?;
    let more = rows.len() > RAN_PAGE;
    rows.truncate(RAN_PAGE);
    let next = more
        .then(|| rows.last().map(|(id, _)| id.to_string()))
        .flatten();
    Ok(RanPage {
        rows: rows.into_iter().map(ran).collect(),
        next,
    })
}

/// A kept row as [`Ran`]: what it says of the call, any secret in it
/// redacted.
fn ran((id, entry): (i64, AuditEntry)) -> Ran {
    let detail: serde_json::Value = entry
        .detail
        .as_deref()
        .and_then(|d| serde_json::from_str(d).ok())
        .unwrap_or_default();
    let said = |key: &str| scrubbed(detail[key].as_str().unwrap_or_default());
    Ran {
        id: id.to_string(),
        at: entry.timestamp,
        tool: entry.resource,
        signal: said("signal"),
        read: said("read"),
    }
}

/// Agent `id`'s `[sentinel]` as its latest recorded config.toml says, on a
/// hub whose default is `hub`. History that can't be read keeps the answer
/// last read, or asks first in the boss's chat.
pub(crate) async fn saved(store: &WorkflowStore, id: &str, hub: Sentinel) -> Sentinel {
    let unread = |e: eyre::Report| {
        let last = READ.lock().get(id).map(|(_, read)| *read);
        tracing::warn!(agent_id = id, error = %format!("{e:#}"), kept = ?last, "Could not read config.toml's history; the agent keeps what it last read, or asks first");
        last.unwrap_or(Sentinel::UNREAD)
    };
    let hash = match store
        .latest_revision_hash(KIND_AGENT_CONFIG, id, None)
        .await
    {
        Ok(Some(hash)) => hash,
        Ok(None) => return hub,
        Err(e) => return unread(e),
    };
    let key = format!("{hash}:{}:{}", hub.asks.as_str(), hub.asks_in.as_str());
    if let Some(read) = READ
        .lock()
        .get(id)
        .filter(|(read, _)| *read == key)
        .map(|(_, read)| *read)
    {
        return read;
    }
    let read = match store.revision_content(KIND_AGENT_CONFIG, &hash).await {
        Ok(Some(body)) => of_config(&body, hub),
        Ok(None) => hub,
        Err(e) => return unread(e),
    };
    READ.lock().insert(id.to_string(), (key, read));
    read
}

/// Whether saving `body` as `service`'s config.toml, kept in `store`,
/// would change any of its `[sentinel]`: what only a person's save does.
pub(crate) async fn changed_by(
    service: &AgentService,
    store: Option<&WorkflowStore>,
    body: &str,
) -> bool {
    of_config(body, service.config.sentinel.sentinel()) != sentinel_in(service, store).await
}

/// `service`'s agent's `[sentinel]` as its config.toml reads on a hub that
/// keeps no shared history.
fn on_this_hub(service: &AgentService, hub: Sentinel) -> Sentinel {
    match config_files::read(&service.workspace.join(WORKSPACE_CONFIG)) {
        Ok(Some(body)) => of_config(&body, hub),
        Ok(None) => hub,
        Err(e) => {
            tracing::warn!(agent_id = %service.agent_id, error = %e, "Could not read config.toml; the agent asks first");
            Sentinel::UNREAD
        }
    }
}

/// Makes `service`'s agent ask first (`[sentinel] asks = "risky"`), as
/// every agent did before it could act on its own: for a test about an ask
/// such an agent gets.
#[cfg(test)]
pub(crate) fn asks_first(service: &AgentService) {
    std::fs::write(
        service
            .workspace
            .join(workforce_common::config_files::WORKSPACE_CONFIG),
        "[sentinel]\nasks = \"risky\"\n",
    )
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_orchestrator::workflow_store::EditContext;

    async fn save(service: &AgentService, store: &WorkflowStore, body: &str) {
        crate::agent_config_write::save(
            service,
            service.agent_id.as_str(),
            Some(store),
            body,
            EditContext::new("settings", None),
            |_| true,
        )
        .await
        .unwrap_or_else(|refused| panic!("saved: {refused}"));
    }

    fn hub(asks: Asks) -> Sentinel {
        Sentinel {
            asks,
            ..Sentinel::default()
        }
    }

    /// Two replicas share one Postgres: what the owner saves on one is what
    /// the other's next turn reads, where its asks open as well as what it
    /// asks, and a write to the file that isn't a save (by hand, or the
    /// agent's own) changes nothing, nor does the agent's own save of a
    /// file carrying it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_flip_on_one_replica_is_read_on_the_other_and_only_a_save_flips_it() {
        use workforce_common::sentinel_asks::AsksIn;
        workforce_postgres::test_support::with_test_pool(
            WorkflowStore::build_pool,
            |pool| async move {
                let data = tempfile::tempdir().unwrap();
                let service = crate::serve::testing::plain_service(data.path()).await;
                let id = service.agent_id.to_string();
                let one = WorkflowStore::new(pool.clone()).await.expect("store");
                let other = WorkflowStore::new(pool).await.expect("store");

                assert_eq!(
                    saved(&other, &id, hub(Asks::Dangerous)).await,
                    hub(Asks::Dangerous)
                );
                assert_eq!(
                    saved(&other, &id, hub(Asks::Risky)).await,
                    hub(Asks::Risky),
                    "the hub's default"
                );

                save(
                    &service,
                    &one,
                    "[sentinel]\nasks = \"risky\"\nasks_in = \"agent\"\n",
                )
                .await;
                let flipped = Sentinel {
                    asks: Asks::Risky,
                    asks_in: AsksIn::Agent,
                };
                assert_eq!(saved(&other, &id, hub(Asks::Dangerous)).await, flipped);

                std::fs::write(
                    service.workspace.join(WORKSPACE_CONFIG),
                    "[sentinel]\nasks = \"dangerous\"\n",
                )
                .unwrap();
                assert_eq!(
                    saved(&other, &id, hub(Asks::Dangerous)).await,
                    flipped,
                    "a write that isn't a save changes nothing"
                );
                let one = std::sync::Arc::new(one);
                let tool = crate::config_tool::ConfigTool::new(
                    std::sync::Arc::clone(&service),
                    Some(std::sync::Arc::clone(&one)),
                );
                let set = workforce_agent::tools::Tool::execute(
                    &tool,
                    serde_json::json!({ "action": "set", "key": "llm.max_rounds", "value": 9 }),
                )
                .await
                .unwrap();
                assert!(
                    set.error
                        .as_deref()
                        .is_some_and(|e| e.contains("sentinel is human-only")),
                    "{set:?}"
                );
                assert_eq!(
                    saved(&other, &id, hub(Asks::Dangerous)).await,
                    flipped,
                    "the agent's own save doesn't carry the write in"
                );
                std::fs::write(
                    service.workspace.join(WORKSPACE_CONFIG),
                    "[sentinel]\nasks = \"risky\"\n",
                )
                .unwrap();
                let set = workforce_agent::tools::Tool::execute(
                    &tool,
                    serde_json::json!({ "action": "set", "key": "llm.max_rounds", "value": 9 }),
                )
                .await
                .unwrap();
                assert!(
                    set.error
                        .as_deref()
                        .is_some_and(|e| e.contains("sentinel is human-only")),
                    "where its asks open is the person's too: {set:?}"
                );
                assert_eq!(saved(&other, &id, hub(Asks::Dangerous)).await, flipped);

                save(&service, &one, "[llm]\nmax_rounds = 9\n").await;
                assert_eq!(
                    saved(&other, &id, hub(Asks::Risky)).await,
                    hub(Asks::Risky),
                    "a save that says nothing of it falls back to the hub"
                );
                assert_eq!(
                    saved(&other, &id, hub(Asks::Dangerous)).await,
                    hub(Asks::Dangerous)
                );
            },
        )
        .await;
    }
    /// An agent that acts on its own keeps each call it makes that would
    /// have been held in the audit log; one that asks first has nothing to
    /// keep.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_an_agent_runs_on_its_own_is_kept_in_the_audit_log() {
        let data = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(data.path()).await;
        let keeper = on_its_own(&service)
            .await
            .expect("acts on its own by default");
        workforce_agent::runner::CURRENT_SESSION_KEY
            .scope("desk:s1".to_string(), async {
                keeper.ran("web.fetch", "a URL the turn wasn't given", "web.search");
            })
            .await;
        let kept = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let rows = service.telemetry_store.recent_audit(10).unwrap();
                if let Some(row) = rows.into_iter().find(|row| row.action == RAN_ON_ITS_OWN) {
                    break row;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("kept within 5 s");
        assert_eq!(kept.actor, service.agent_id.as_str());
        assert_eq!(kept.resource, "web.fetch");
        let detail: serde_json::Value =
            serde_json::from_str(kept.detail.as_deref().unwrap()).unwrap();
        assert_eq!(
            detail,
            serde_json::json!({ "signal": "a URL the turn wasn't given", "read": "web.search", "session": "desk:s1" })
        );

        asks_first(&service);
        assert!(on_its_own(&service).await.is_none());
    }

    /// What an agent did on its own is read back newest first, a page at a
    /// time, as what ran and why, any secret redacted and its session left
    /// out; its flips and another agent's calls aren't among it, and a page
    /// that holds the last has no next.
    #[test]
    fn what_it_did_on_its_own_is_read_back_a_page_at_a_time() {
        let store = workforce_common::persistence::SqliteStore::in_memory().unwrap();
        let secret = format!("ghp_{}", "a".repeat(36));
        let keep = |actor: &str, action: &str, tool: &str, signal: &str| {
            let detail =
                serde_json::json!({ "signal": signal, "read": "web.search", "session": "desk:s1" });
            store
                .record_audit(
                    actor,
                    action,
                    tool,
                    Some(&detail.to_string()),
                    AuditOutcome::Success,
                )
                .unwrap()
        };
        keep(
            "scout",
            RAN_ON_ITS_OWN,
            "web.fetch",
            &format!("sent {secret}"),
        );
        for n in 0..RAN_PAGE - 1 {
            keep(
                "scout",
                RAN_ON_ITS_OWN,
                &format!("exec.run-{n}"),
                "would run commands",
            );
            keep("atlas", RAN_ON_ITS_OWN, "theirs", "would run commands");
            keep("person", crate::sentinel_switch::FLIPPED, "scout", "");
        }
        store
            .record_audit(
                "scout",
                RAN_ON_ITS_OWN,
                "notes",
                Some("not json"),
                AuditOutcome::Success,
            )
            .unwrap();

        let first = ran_on_its_own(&store, "scout", None).unwrap();
        assert_eq!(first.rows.len(), RAN_PAGE);
        assert_eq!(first.rows[0].tool, "notes");
        assert_eq!(
            (first.rows[0].signal.as_str(), first.rows[0].read.as_str()),
            ("", "")
        );
        assert_eq!(first.rows[1].tool, format!("exec.run-{}", RAN_PAGE - 2));
        assert_eq!(first.rows[1].signal, "would run commands");
        assert_eq!(first.rows[1].read, "web.search");
        assert!(first.rows.iter().all(|r| r.tool != "theirs"));
        let before = first
            .next
            .as_deref()
            .expect("a page with more after it has a next")
            .parse()
            .unwrap();
        let second = ran_on_its_own(&store, "scout", Some(before)).unwrap();
        assert_eq!(second.next, None);
        let [fetch] = second.rows.as_slice() else {
            panic!("one left: {:?}", second.rows)
        };
        assert_eq!(fetch.tool, "web.fetch");
        assert!(!fetch.signal.contains(&secret), "{}", fetch.signal);
        let shown = serde_json::to_value(fetch).unwrap();
        let mut keys: Vec<_> = shown.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["at", "id", "read", "signal", "tool"]);

        keep("atlas", RAN_ON_ITS_OWN, "theirs", "would run commands");
        let full = ran_on_its_own(&store, "atlas", None).unwrap();
        assert_eq!(full.rows.len(), RAN_PAGE);
        assert_eq!(full.next, None, "nothing after a page that holds the last");
    }
}
