//! What an agent asks the person about first (`[sentinel] asks`), read
//! where no one but its owner, an admin or the person can change it.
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
use workforce_agent::runner::{OnItsOwn, RanOnItsOwn};
use workforce_common::admin::AuditOutcome;
use workforce_common::config_files::{self, WORKSPACE_CONFIG};
use workforce_common::sentinel_asks::{of_config, Asks};
use workforce_common::telemetry::TelemetryStore;
use workforce_orchestrator::workflow_store::{WorkflowStore, KIND_AGENT_CONFIG};

use crate::serve::AgentService;

/// What an answer read from the file rather than a revision is keyed by.
const FILE: &str = "file";

/// Each agent's answer, with the revision it was read from.
static READ: LazyLock<Mutex<HashMap<String, (String, Asks)>>> = LazyLock::new(Default::default);

/// What `service`'s agent asks about first, as its latest saved settings
/// say on this hub.
pub async fn asks(service: &AgentService) -> Asks {
    let store = crate::serve::shared_workflow_store(&service.config).await;
    asks_in(service, store.as_deref()).await
}

/// What `service`'s agent asks about first, as `store`'s history says, or
/// its file on a hub that keeps none.
pub(crate) async fn asks_in(service: &AgentService, store: Option<&WorkflowStore>) -> Asks {
    let hub = service.config.sentinel.asks;
    match store {
        Some(store) => saved(store, service.agent_id.as_str(), hub).await,
        None => {
            let asks = on_this_hub(service, hub);
            READ.lock().insert(
                service.agent_id.as_str().to_string(),
                (FILE.to_string(), asks),
            );
            asks
        }
    }
}

/// What `service`'s agent asks about first as its turns last read it, for
/// what can't wait on the store; asks first until one has.
pub fn asks_last_read(service: &AgentService) -> Asks {
    READ.lock()
        .get(service.agent_id.as_str())
        .map_or(Asks::Risky, |(_, asks)| *asks)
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
        let detail =
            serde_json::json!({ "signal": signal, "read": read, "session": session }).to_string();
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

/// What agent `id` asks about first as its latest recorded config.toml
/// says, on a hub whose default is `hub`. History that can't be read keeps
/// the answer last read, or asks first.
pub(crate) async fn saved(store: &WorkflowStore, id: &str, hub: Asks) -> Asks {
    let unread = |e: eyre::Report| {
        let last = READ.lock().get(id).map(|(_, asks)| *asks);
        tracing::warn!(agent_id = id, error = %format!("{e:#}"), kept = ?last, "Could not read config.toml's history; the agent keeps what it last read, or asks first");
        last.unwrap_or(Asks::Risky)
    };
    let hash = match store
        .latest_revision_hash(KIND_AGENT_CONFIG, id, None)
        .await
    {
        Ok(Some(hash)) => hash,
        Ok(None) => return hub,
        Err(e) => return unread(e),
    };
    let key = format!("{hash}:{}", hub.as_str());
    if let Some(asks) = READ
        .lock()
        .get(id)
        .filter(|(read, _)| *read == key)
        .map(|(_, asks)| *asks)
    {
        return asks;
    }
    let asks = match store.revision_content(KIND_AGENT_CONFIG, &hash).await {
        Ok(Some(body)) => of_config(&body, hub),
        Ok(None) => hub,
        Err(e) => return unread(e),
    };
    READ.lock().insert(id.to_string(), (key, asks));
    asks
}

/// Whether saving `body` as `service`'s config.toml, kept in `store`,
/// would change what its agent asks about first: what only a person's save
/// does.
pub(crate) async fn changed_by(
    service: &AgentService,
    store: Option<&WorkflowStore>,
    body: &str,
) -> bool {
    of_config(body, service.config.sentinel.asks) != asks_in(service, store).await
}

/// What `service`'s agent asks about first as its config.toml reads on a
/// hub that keeps no shared history.
fn on_this_hub(service: &AgentService, hub: Asks) -> Asks {
    match config_files::read(&service.workspace.join(WORKSPACE_CONFIG)) {
        Ok(Some(body)) => of_config(&body, hub),
        Ok(None) => hub,
        Err(e) => {
            tracing::warn!(agent_id = %service.agent_id, error = %e, "Could not read config.toml; the agent asks first");
            Asks::Risky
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

    /// Two replicas share one Postgres: what the owner saves on one is what
    /// the other's next turn reads, and a write to the file that isn't a
    /// save (by hand, or the agent's own) changes nothing, nor does the
    /// agent's own save of a file carrying it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_flip_on_one_replica_is_read_on_the_other_and_only_a_save_flips_it() {
        workforce_postgres::test_support::with_test_pool(
            WorkflowStore::build_pool,
            |pool| async move {
                let data = tempfile::tempdir().unwrap();
                let service = crate::serve::testing::plain_service(data.path()).await;
                let id = service.agent_id.to_string();
                let one = WorkflowStore::new(pool.clone()).await.expect("store");
                let other = WorkflowStore::new(pool).await.expect("store");

                assert_eq!(saved(&other, &id, Asks::Dangerous).await, Asks::Dangerous);
                assert_eq!(
                    saved(&other, &id, Asks::Risky).await,
                    Asks::Risky,
                    "the hub's default"
                );

                save(&service, &one, "[sentinel]\nasks = \"risky\"\n").await;
                assert_eq!(saved(&other, &id, Asks::Dangerous).await, Asks::Risky);

                std::fs::write(
                    service.workspace.join(WORKSPACE_CONFIG),
                    "[sentinel]\nasks = \"dangerous\"\n",
                )
                .unwrap();
                assert_eq!(
                    saved(&other, &id, Asks::Dangerous).await,
                    Asks::Risky,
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
                    saved(&other, &id, Asks::Dangerous).await,
                    Asks::Risky,
                    "the agent's own save doesn't carry the write in"
                );

                save(&service, &one, "[llm]\nmax_rounds = 9\n").await;
                assert_eq!(
                    saved(&other, &id, Asks::Risky).await,
                    Asks::Risky,
                    "a save that says nothing of it falls back to the hub"
                );
                assert_eq!(saved(&other, &id, Asks::Dangerous).await, Asks::Dangerous);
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

    /// What can't wait on the store reads what the agent's turns last read:
    /// asks first until one has.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_last_read_answer_asks_first_until_a_turn_reads_it() {
        let data = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(data.path()).await;
        assert_eq!(asks_last_read(&service), Asks::Risky);
        assert_eq!(asks_in(&service, None).await, Asks::Dangerous);
        assert_eq!(asks_last_read(&service), Asks::Dangerous);
        asks_first(&service);
        assert_eq!(asks_in(&service, None).await, Asks::Risky);
        assert_eq!(asks_last_read(&service), Asks::Risky);
    }
}
