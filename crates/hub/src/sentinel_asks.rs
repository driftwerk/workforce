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
use std::sync::LazyLock;

use parking_lot::Mutex;
use workforce_common::config_files::{self, WORKSPACE_CONFIG};
use workforce_common::sentinel_asks::{of_config, Asks};
use workforce_orchestrator::workflow_store::{WorkflowStore, KIND_AGENT_CONFIG};

use crate::serve::AgentService;

/// Each agent's answer, with the revision it was read from.
static READ: LazyLock<Mutex<HashMap<String, (String, Asks)>>> = LazyLock::new(Default::default);

/// What `service`'s agent asks about first, as its latest saved settings
/// say on this hub.
pub async fn asks(service: &AgentService) -> Asks {
    let hub = service.config.sentinel.asks;
    match crate::serve::shared_workflow_store(&service.config).await {
        Some(store) => saved(&store, service.agent_id.as_str(), hub).await,
        None => on_this_hub(service, hub),
    }
}

/// Whether `service`'s agent acts on its own.
pub async fn on_its_own(service: &AgentService) -> bool {
    asks(service).await.on_its_own()
}

/// What agent `id` asks about first as its latest recorded config.toml
/// says, on a hub whose default is `hub`. History that can't be read asks
/// first.
pub(crate) async fn saved(store: &WorkflowStore, id: &str, hub: Asks) -> Asks {
    let hash = match store
        .latest_revision_hash(KIND_AGENT_CONFIG, id, None)
        .await
    {
        Ok(Some(hash)) => hash,
        Ok(None) => return hub,
        Err(e) => {
            tracing::warn!(agent_id = id, error = %format!("{e:#}"), "Could not read config.toml's history; the agent asks first");
            return Asks::Risky;
        }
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
        Err(e) => {
            tracing::warn!(agent_id = id, error = %format!("{e:#}"), "Could not read config.toml's latest revision; the agent asks first");
            return Asks::Risky;
        }
    };
    READ.lock().insert(id.to_string(), (key, asks));
    asks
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
    /// save (by hand, or the agent's own) changes nothing.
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
}
