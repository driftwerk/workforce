//! The requests that cost money and aren't known to have ended. One is
//! written down before it is sent and let go once its outcome is known, so
//! one whose outcome never came (a timeout, a stopped turn, a hub that went
//! down while it waited) is not sent again by accident.
//!
//! The hub keeps them in Postgres, for all its instances; with none
//! installed they are kept in the process.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use eyre::Result;
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// How long a request with no known outcome is remembered.
pub const REMEMBERED: Duration = Duration::from_secs(24 * 3600);

#[async_trait]
pub trait Ledger: Send + Sync {
    /// Writes down that the request `print` is about to be sent, and gives
    /// the mark to let go of; `None` when the same one is already down, and
    /// so must not be sent. `again` sends it all the same.
    async fn begin(&self, print: &str, again: bool) -> Result<Option<Uuid>>;

    /// Lets go of the request `mark` stands for: its outcome is known.
    async fn settle(&self, print: &str, mark: Uuid) -> Result<()>;
}

static INSTALLED: OnceLock<Arc<dyn Ledger>> = OnceLock::new();
static IN_PROCESS: LazyLock<Arc<dyn Ledger>> =
    LazyLock::new(|| Arc::new(InProcess::default()) as Arc<dyn Ledger>);

/// Sets the process's ledger, once.
pub fn install(ledger: Arc<dyn Ledger>) {
    let _ = INSTALLED.set(ledger);
}

pub fn ledger() -> Arc<dyn Ledger> {
    INSTALLED.get().unwrap_or(&IN_PROCESS).clone()
}

#[derive(Default)]
struct InProcess(Mutex<HashMap<String, (Uuid, Instant)>>);

#[async_trait]
impl Ledger for InProcess {
    async fn begin(&self, print: &str, again: bool) -> Result<Option<Uuid>> {
        let mut sent = self.0.lock();
        sent.retain(|_, (_, at)| at.elapsed() < REMEMBERED);
        if sent.contains_key(print) && !again {
            return Ok(None);
        }
        let mark = Uuid::new_v4();
        sent.insert(print.to_string(), (mark, Instant::now()));
        Ok(Some(mark))
    }

    async fn settle(&self, print: &str, mark: Uuid) -> Result<()> {
        let mut sent = self.0.lock();
        if sent.get(print).is_some_and(|(m, _)| *m == mark) {
            sent.remove(print);
        }
        Ok(())
    }
}

/// What tells a request from every other: a digest of who asks, on which
/// account, and all they ask, the same on every instance. It says nothing
/// of them itself.
pub fn print_of(parts: &[&str], asked: &Value) -> String {
    let mut hasher = Sha256::new();
    for part in parts.iter().copied().chain([canonical(asked).as_str()]) {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `value` as text that doesn't turn on the order its keys came in.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{k:?}:{}", canonical(&map[k])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(all) => {
            let parts: Vec<String> = all.iter().map(canonical).collect();
            format!("[{}]", parts.join(","))
        }
        plain => plain.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn a_request_is_down_until_its_outcome_is_known() {
        let l = InProcess::default();
        let first = l.begin("p", false).await.unwrap().unwrap();
        assert!(l.begin("p", false).await.unwrap().is_none());
        assert!(l.begin("other", false).await.unwrap().is_some());

        let again = l.begin("p", true).await.unwrap().unwrap();
        l.settle("p", first).await.unwrap();
        assert!(
            l.begin("p", false).await.unwrap().is_none(),
            "the first's end is not the second's"
        );
        l.settle("p", again).await.unwrap();
        assert!(l.begin("p", false).await.unwrap().is_some());
    }

    #[test]
    fn a_print_turns_on_who_and_what_and_not_on_the_order_of_keys() {
        let asked = json!({ "a": 1, "b": [{ "x": 1, "y": 2 }] });
        let same: Value = serde_json::from_str(r#"{"b":[{"y":2,"x":1}],"a":1}"#).unwrap();
        let print = print_of(&["ann", "studio"], &asked);
        assert_eq!(print, print_of(&["ann", "studio"], &same));
        assert_ne!(print, print_of(&["anns", "tudio"], &asked));
        assert_ne!(print, print_of(&["ann", "studio"], &json!({ "a": 2 })));
    }
}
