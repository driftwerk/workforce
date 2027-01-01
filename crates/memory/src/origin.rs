//! Where the messages a memory was made from came from, kept as tags of its
//! own: one for each app and mode, so every store holds them as it stands.

use std::collections::BTreeSet;

use eyre::Result;
use workforce_core::origin::{App, MessageOrigin, Mode};

use crate::store::MemoryStore;
use crate::types::MemoryId;

/// What each of these tags starts with. They are the hub's to give: one an
/// agent or a model names is dropped ([`without`]).
pub const ORIGIN_TAG_PREFIX: &str = "messageorigin";

/// The tag of `origin`: one word of letters alone, as a store that splits
/// its tags into words would match two of several words for each other.
pub fn tag(origin: MessageOrigin) -> String {
    format!(
        "{ORIGIN_TAG_PREFIX}{}{}",
        origin.app.as_str().replace('_', ""),
        origin.mode.as_str()
    )
}

/// The tags of `origins`.
pub fn tags(origins: impl IntoIterator<Item = MessageOrigin>) -> Vec<String> {
    origins.into_iter().map(tag).collect()
}

/// Every origin there is.
pub fn every() -> impl Iterator<Item = MessageOrigin> {
    App::ALL
        .into_iter()
        .flat_map(|app| Mode::ALL.map(|mode| MessageOrigin::new(app, mode)))
}

/// The origins `tags` say, each once and in order.
pub fn of(tags: &[String]) -> Vec<MessageOrigin> {
    every()
        .filter(|origin| tags.contains(&tag(*origin)))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Whether `tag` says an origin.
pub fn is_tag(tag: &str) -> bool {
    tag.starts_with(ORIGIN_TAG_PREFIX)
}

/// `tags` but for those that say an origin: what whoever keeps a memory may
/// name themselves, and what is shown as its tags.
pub fn without(tags: Vec<String>) -> Vec<String> {
    tags.into_iter().filter(|tag| !is_tag(tag)).collect()
}

/// `tags` with those of `more` that say an origin it hasn't; none when it
/// has them all.
pub fn joined(tags: &[String], more: &[String]) -> Option<Vec<String>> {
    let new: BTreeSet<&String> = more
        .iter()
        .filter(|tag| is_tag(tag) && !tags.contains(tag))
        .collect();
    (!new.is_empty()).then(|| tags.iter().chain(new).cloned().collect())
}

/// Gives the memory `id` the origins `from` say beside its own, as one made
/// from the messages of both.
pub async fn join(store: &dyn MemoryStore, id: &MemoryId, from: &[String]) -> Result<()> {
    if !from.iter().any(|tag| is_tag(tag)) {
        return Ok(());
    }
    let Some(memory) = store.get(id).await? else {
        return Ok(());
    };
    match joined(&memory.tags, from) {
        Some(tags) => store.update_tags(id, tags).await,
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each origin has a tag of its own, of letters alone, that reads back
    /// as it.
    #[test]
    fn every_origin_has_its_own_one_word_tag() {
        let all: BTreeSet<String> = every().map(tag).collect();
        assert_eq!(all.len(), every().count());
        for origin in every() {
            let tag = tag(origin);
            assert!(tag.bytes().all(|b| b.is_ascii_lowercase()), "{tag}");
            assert_eq!(of(&[tag]), [origin]);
        }
    }

    #[test]
    fn origins_join_and_other_tags_are_left_out() {
        let aloud = tag(MessageOrigin::new(App::Iphone, Mode::Voice));
        let typed = tag(MessageOrigin::new(App::Desk, Mode::Text));
        let kept = vec!["date:2026-01-02".to_string(), aloud.clone()];
        let more = vec!["emotion:glad".to_string(), aloud.clone(), typed.clone()];
        assert_eq!(
            joined(&kept, &more),
            Some(vec!["date:2026-01-02".into(), aloud.clone(), typed])
        );
        assert_eq!(joined(&kept, &[aloud]), None);
        assert_eq!(without(kept), ["date:2026-01-02"]);
    }
}
