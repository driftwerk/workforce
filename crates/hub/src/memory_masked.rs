//! Memories as every writer keeps them (DW-974): a bank or financial
//! identifier in what is remembered, or in its tags, is masked
//! ([`workforce_common::financial`]), and a run that read something private
//! keeps nothing plain here at all: what it keeps goes to sealed memory
//! ([`crate::sealed`]). Wrapped around the hub's store where it is opened,
//! so passive extraction, lessons, preferences, consolidation, flushes and
//! moves are all kept this way. Each is also kept with where the messages
//! it was made from came from ([`workforce_memory::origin`]), as the turn
//! that keeps it took them in.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use eyre::{eyre, Result};
use workforce_common::financial;
use workforce_core::types::AgentId;
use workforce_memory::origin;
use workforce_memory::store::{MemoryStore, MemoryStoreCacheStats, RecallSettings};
use workforce_memory::types::{Memory, MemoryFilter, MemoryId, MemorySearchResult, Visibility};

/// What a plain keep in a run that read something private is told.
pub(crate) const KEPT_SEALED_ONLY: &str = "Nothing is kept plain from a conversation that read something private: remember it with `memory` and it is kept sealed to the person.";

/// `store`, every write masked.
pub(crate) fn masked(store: Arc<dyn MemoryStore>) -> Arc<dyn MemoryStore> {
    Arc::new(Masked { inner: store })
}

struct Masked {
    inner: Arc<dyn MemoryStore>,
}

fn masked_tags(tags: Vec<String>) -> Vec<String> {
    tags.iter().map(|t| financial::masked_text(t)).collect()
}

#[async_trait]
impl MemoryStore for Masked {
    fn cache_stats(&self) -> MemoryStoreCacheStats {
        self.inner.cache_stats()
    }

    async fn remember(&self, mut memory: Memory) -> Result<MemoryId> {
        if workforce_agent::personal::read() {
            return Err(eyre!(KEPT_SEALED_ONLY));
        }
        memory.content = financial::masked_text(&memory.content);
        memory.tags = masked_tags(memory.tags);
        let origins = origin::tags(workforce_agent::origins::so_far());
        if let Some(tags) = origin::joined(&memory.tags, &origins) {
            memory.tags = tags;
        }
        self.inner.remember(memory).await
    }

    async fn recall(&self, query: &str, filter: MemoryFilter) -> Result<Vec<MemorySearchResult>> {
        self.inner.recall(query, filter).await
    }

    fn query_model(&self) -> Option<String> {
        self.inner.query_model()
    }

    fn recall_settings(&self) -> Option<RecallSettings> {
        self.inner.recall_settings()
    }

    async fn recall_with_vector(
        &self,
        query: &str,
        vector: Option<Vec<f32>>,
        filter: MemoryFilter,
    ) -> Result<Vec<MemorySearchResult>> {
        self.inner.recall_with_vector(query, vector, filter).await
    }

    async fn get(&self, id: &MemoryId) -> Result<Option<Memory>> {
        self.inner.get(id).await
    }

    async fn forget(&self, id: &MemoryId) -> Result<()> {
        self.inner.forget(id).await
    }

    async fn share(&self, id: &MemoryId, visibility: Visibility) -> Result<()> {
        self.inner.share(id, visibility).await
    }

    async fn count(&self, filter: MemoryFilter) -> Result<usize> {
        self.inner.count(filter).await
    }

    async fn list(&self, filter: MemoryFilter) -> Result<Vec<Memory>> {
        self.inner.list(filter).await
    }

    async fn update_tags(&self, id: &MemoryId, tags: Vec<String>) -> Result<()> {
        self.inner.update_tags(id, masked_tags(tags)).await
    }

    async fn join_tags(&self, id: &MemoryId, tags: Vec<String>) -> Result<()> {
        self.inner.join_tags(id, masked_tags(tags)).await
    }

    async fn add_tag(
        &self,
        owner: &AgentId,
        tag: &str,
        unless_prefix: &str,
    ) -> Result<Vec<MemoryId>> {
        self.inner
            .add_tag(owner, &financial::mask(tag), unless_prefix)
            .await
    }

    async fn adjust_importance(&self, id: &MemoryId, delta: f32) -> Result<f32> {
        self.inner.adjust_importance(id, delta).await
    }

    async fn identity_memories(&self, owner: &AgentId, identity: &str) -> Result<Vec<MemoryId>> {
        self.inner.identity_memories(owner, identity).await
    }

    async fn identity_counts(&self, owner: &AgentId) -> Result<BTreeMap<String, usize>> {
        self.inner.identity_counts(owner).await
    }

    async fn identities(&self, owner: &AgentId) -> Result<Vec<String>> {
        self.inner.identities(owner).await
    }

    async fn reassign_identity(&self, owner: &AgentId, from: &str, to: &str) -> Result<usize> {
        self.inner.reassign_identity(owner, from, to).await
    }

    async fn purge_identity(&self, owner: &AgentId, identity: &str) -> Result<usize> {
        self.inner.purge_identity(owner, identity).await
    }

    async fn purge_memories(&self, ids: &[MemoryId]) -> Result<usize> {
        self.inner.purge_memories(ids).await
    }

    async fn find_near_duplicate(
        &self,
        content: &str,
        filter: MemoryFilter,
        min_similarity: f32,
    ) -> Result<Option<MemorySearchResult>> {
        self.inner
            .find_near_duplicate(content, filter, min_similarity)
            .await
    }

    async fn record_recurrence(
        &self,
        id: &MemoryId,
        additional_message_ids: Vec<String>,
    ) -> Result<u32> {
        let count = self
            .inner
            .record_recurrence(id, additional_message_ids)
            .await?;
        let origins = origin::tags(workforce_agent::origins::so_far());
        if let Err(e) = origin::join(self.inner.as_ref(), id, &origins).await {
            tracing::warn!(memory_id = %id, error = %format!("{e:#}"), "where a memory said again came from wasn't kept");
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_memory::in_memory::InMemoryStore;
    use workforce_memory::types::MemoryLayer;

    fn about(content: &str, tags: Vec<String>) -> Memory {
        Memory {
            tags,
            ..Memory::new(content, MemoryLayer::Episodic, AgentId::new("robin"))
        }
    }

    #[tokio::test]
    async fn the_store_never_keeps_an_identifier() {
        let inner: Arc<dyn MemoryStore> = Arc::new(InMemoryStore::new());
        let store = masked(Arc::clone(&inner));
        let id = store
            .remember(about(
                "Acme is paid to GB82 WEST 1234 5698 7654 32",
                vec!["card 4111 1111 1111 1111".into()],
            ))
            .await
            .unwrap();
        let kept = inner.get(&id).await.unwrap().unwrap();
        assert_eq!(kept.content, "Acme is paid to •••• 5432");
        assert_eq!(kept.tags, vec!["card •••• 1111".to_string()]);

        store
            .update_tags(&id, vec!["sort code 12-34-56".into()])
            .await
            .unwrap();
        let kept = inner.get(&id).await.unwrap().unwrap();
        assert_eq!(kept.tags, vec!["sort code ••-••-••".to_string()]);
    }

    #[tokio::test]
    async fn a_read_run_keeps_nothing_plain_through_the_store() {
        let inner: Arc<dyn MemoryStore> = Arc::new(InMemoryStore::new());
        let store = masked(Arc::clone(&inner));
        let refused = workforce_agent::personal::scoped(true, async {
            store.remember(about("rent is £900", Vec::new())).await
        })
        .await;
        assert_eq!(refused.unwrap_err().to_string(), KEPT_SEALED_ONLY);
        assert_eq!(inner.count(MemoryFilter::default()).await.unwrap(), 0);
    }

    /// A memory is kept with where all the messages it was made from came
    /// from, and one said again with where it was said then too.
    #[tokio::test]
    async fn a_memory_carries_each_origin_it_was_said_from() {
        use workforce_agent::origins::{within, TurnOrigins};
        use workforce_core::origin::{App, MessageOrigin, Mode};
        let aloud = MessageOrigin::new(App::Iphone, Mode::Voice);
        let typed = MessageOrigin::new(App::Desk, Mode::Text);
        let slack = MessageOrigin::new(App::Slack, Mode::Text);
        let inner: Arc<dyn MemoryStore> = Arc::new(InMemoryStore::new());
        let store = masked(Arc::clone(&inner));

        let origins = TurnOrigins::of([aloud]);
        origins.take_in([typed]);
        let id = within(origins, store.remember(about("tea at four", Vec::new())))
            .await
            .unwrap();
        let of = |memory: Option<Memory>| origin::of(&memory.unwrap().tags);
        assert_eq!(of(inner.get(&id).await.unwrap()), [typed, aloud]);

        for _ in 0..2 {
            within(
                TurnOrigins::of([slack]),
                store.record_recurrence(&id, Vec::new()),
            )
            .await
            .unwrap();
        }
        let kept = inner.get(&id).await.unwrap().unwrap();
        assert_eq!(kept.tags.len(), 3, "each once: {:?}", kept.tags);
        assert!(origin::of(&kept.tags).contains(&slack));

        let id = store.remember(about("a job's", Vec::new())).await.unwrap();
        assert!(of(inner.get(&id).await.unwrap()).is_empty());
    }
}
