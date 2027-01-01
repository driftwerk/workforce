//! A provider's own list of models, read live on the caller's key and kept
//! a while, so a model it releases shows up with no change here. A read
//! that fails falls back to the last list read, and says so.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use eyre::Result;
use parking_lot::Mutex;
use serde::Serialize;
use workforce_agent::security::external_content::wrap_external_content;

/// How long a list is used before it is read again.
const FRESH: Duration = Duration::from_secs(3600);
/// Lists kept at once, oldest let go first.
const MAX_KEPT: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Model {
    /// What a request names it by.
    pub id: String,
    pub name: String,
    /// The provider's description of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// What this connector says of it, in its own words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
    /// What it makes, in the connector's own words: `speech`, `music`.
    pub makes: Vec<String>,
}

impl Model {
    pub fn makes(&self, what: &str) -> bool {
        self.makes.iter().any(|m| m == what)
    }
}

/// A model's `id` as an agent is told it. One made only of what model ids
/// are made of is given as it is; any other could be read as words, and is
/// fenced as text from `provider`. A fence puts the rest of the turn under
/// the outside-content guard, so an ordinary id must do without.
pub fn told(id: &str, provider: &str) -> String {
    let plain = id.len() <= 100
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    match plain {
        true => id.to_string(),
        false => wrap_external_content(id, provider).wrapped_content,
    }
}

/// What a provider answered: its models, and what to know about how they
/// were found (a part of the list it doesn't offer, say).
#[derive(Debug, Clone, Default)]
pub struct Read {
    pub models: Vec<Model>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Listed {
    pub models: Vec<Model>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// When the provider last gave this list.
    pub read_at: DateTime<Utc>,
    /// Why this is an earlier list and not one read now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
}

struct Kept {
    at: Instant,
    listed: Listed,
}

#[derive(Default)]
pub struct Catalogue(Mutex<HashMap<u64, Kept>>);

static SHARED: LazyLock<Arc<Catalogue>> = LazyLock::new(Arc::default);

impl Catalogue {
    /// The process's lists.
    pub fn shared() -> Arc<Self> {
        Arc::clone(&SHARED)
    }

    /// The list `service` at `host` gives `key`, read with `fetch` when
    /// none is kept, it is old, or `refresh` asks. Kept under a hash of the
    /// key, so one account's list is never another's.
    pub async fn read<F, Fut>(
        &self,
        (service, host, key): (&str, &str, &str),
        refresh: bool,
        fetch: F,
    ) -> Result<Listed>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Read>>,
    {
        let mut hasher = DefaultHasher::new();
        (service, host, key).hash(&mut hasher);
        let slot = hasher.finish();
        if !refresh {
            let kept = self.0.lock();
            if let Some(k) = kept.get(&slot).filter(|k| k.at.elapsed() < FRESH) {
                return Ok(k.listed.clone());
            }
        }
        match fetch().await {
            Ok(Read { models, notes }) => {
                let listed = Listed {
                    models,
                    notes,
                    read_at: Utc::now(),
                    stale: None,
                };
                self.keep(slot, listed.clone());
                Ok(listed)
            }
            Err(e) => match self.0.lock().get(&slot) {
                Some(k) => Ok(Listed {
                    stale: Some(format!("the list couldn't be read again: {e:#}")),
                    ..k.listed.clone()
                }),
                None => Err(e),
            },
        }
    }

    fn keep(&self, slot: u64, listed: Listed) {
        let mut kept = self.0.lock();
        if kept.len() >= MAX_KEPT && !kept.contains_key(&slot) {
            let oldest = kept.iter().min_by_key(|(_, k)| k.at).map(|(s, _)| *s);
            oldest.and_then(|s| kept.remove(&s));
        }
        kept.insert(
            slot,
            Kept {
                at: Instant::now(),
                listed,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use eyre::eyre;

    use super::*;

    fn model(id: &str) -> Model {
        Model {
            id: id.into(),
            name: id.into(),
            about: None,
            note: None,
            makes: vec!["speech".into()],
        }
    }

    async fn read(c: &Catalogue, key: &str, refresh: bool, gives: Result<&str>) -> Result<Listed> {
        let gives = gives.map(|id| Read {
            models: vec![model(id)],
            notes: Vec::new(),
        });
        c.read(("x", "https://x.example", key), refresh, || async { gives })
            .await
    }

    #[tokio::test]
    async fn a_new_model_shows_on_refresh_and_a_kept_list_is_used_until_then() {
        let c = Catalogue::default();
        assert_eq!(
            read(&c, "k", false, Ok("v1")).await.unwrap().models[0].id,
            "v1"
        );
        assert_eq!(
            read(&c, "k", false, Ok("v2")).await.unwrap().models[0].id,
            "v1"
        );
        assert_eq!(
            read(&c, "k", true, Ok("v2")).await.unwrap().models[0].id,
            "v2"
        );
    }

    #[tokio::test]
    async fn accounts_never_share_a_list() {
        let c = Catalogue::default();
        read(&c, "one", false, Ok("mine")).await.unwrap();
        let other = read(&c, "two", false, Ok("theirs")).await.unwrap();
        assert_eq!(other.models[0].id, "theirs");
    }

    #[tokio::test]
    async fn a_failed_read_gives_the_last_list_and_says_so_or_fails() {
        let c = Catalogue::default();
        assert!(read(&c, "k", false, Err(eyre!("down"))).await.is_err());
        read(&c, "k", false, Ok("v1")).await.unwrap();
        let down = eyre!("down").wrap_err("nothing was read");
        let old = read(&c, "k", true, Err(down)).await.unwrap();
        assert_eq!(old.models[0].id, "v1");
        assert!(old.stale.unwrap().contains("down"));
    }
}
