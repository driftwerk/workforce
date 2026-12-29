//! The requests that cost money and aren't known to have ended. One is
//! written down before it is sent and let go once its outcome is known, so
//! one whose outcome never came (a timeout, a stopped turn, a hub that went
//! down while it waited) is not sent again by accident.
//!
//! The hub keeps them in Postgres, for all its instances, or with none in
//! files of its own ([`OnDisk`]). With nowhere to write one down, nothing
//! that costs money is sent.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use eyre::{eyre, Context, Result};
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

/// Sets the process's ledger, once: a later one is not taken.
pub fn install(ledger: Arc<dyn Ledger>) {
    let _ = INSTALLED.set(ledger);
}

tokio::task_local! {
    /// The ledger a test keeps its requests in.
    pub static LEDGER: Arc<dyn Ledger>;
}

pub fn ledger() -> Result<Arc<dyn Ledger>> {
    LEDGER
        .try_with(Arc::clone)
        .ok()
        .or_else(|| INSTALLED.get().cloned())
        .ok_or_else(|| eyre!("there is nowhere here to keep a record of paid requests"))
}

/// A ledger in a folder of its own, a file for each request, for a hub with
/// no database. A file's age is the request's, so one that can't be read
/// still holds its request back.
pub struct OnDisk {
    dir: PathBuf,
    turn: Mutex<()>,
}

impl OnDisk {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            turn: Mutex::new(()),
        }
    }

    fn let_go_of_old(&self) -> Result<()> {
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let age = entry.metadata().and_then(|m| m.modified());
            // A time still to come is no age at all, and so not an old one.
            if age.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > REMEMBERED)) {
                // One that stays only holds its request back for longer.
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    /// The names in the folder, on the disk itself.
    fn sync(&self) -> Result<()> {
        #[cfg(unix)]
        for dir in [Some(self.dir.as_path()), self.dir.parent()]
            .into_iter()
            .flatten()
        {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    fn write_down(&self, print: &str, again: bool) -> Result<Option<Uuid>> {
        let _turn = self.turn.lock();
        std::fs::create_dir_all(&self.dir)?;
        self.let_go_of_old()?;
        let mark = Uuid::new_v4();
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(mark.to_string().as_bytes())?;
        file.as_file().sync_all()?;
        let path = self.dir.join(print);
        if again {
            file.persist(&path)?;
        } else if let Err(e) = file.persist_noclobber(&path) {
            return match e.error.kind() {
                std::io::ErrorKind::AlreadyExists => Ok(None),
                _ => Err(e.error.into()),
            };
        }
        if let Err(e) = self.sync() {
            // It won't be sent.
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok(Some(mark))
    }
}

#[async_trait]
impl Ledger for OnDisk {
    async fn begin(&self, print: &str, again: bool) -> Result<Option<Uuid>> {
        self.write_down(print, again)
            .wrap_err("writing down a paid request")
    }

    async fn settle(&self, print: &str, mark: Uuid) -> Result<()> {
        let _turn = self.turn.lock();
        let path = self.dir.join(print);
        if std::fs::read_to_string(&path).is_ok_and(|kept| kept == mark.to_string()) {
            std::fs::remove_file(&path).wrap_err("letting go of a paid request")?;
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
        let dir = tempfile::tempdir().unwrap();
        let l = OnDisk::at(dir.path());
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

    #[tokio::test]
    async fn a_request_outlives_the_process_and_is_let_go_after_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("media/paid");
        let begun = OnDisk::at(&at).begin("p", false).await.unwrap();
        assert!(begun.is_some());
        let restarted = OnDisk::at(&at);
        assert!(restarted.begin("p", false).await.unwrap().is_none());

        // One that can't be read holds its request back all the same.
        std::fs::write(at.join("p"), "").unwrap();
        assert!(restarted.begin("p", false).await.unwrap().is_none());

        let old = std::time::SystemTime::now() - REMEMBERED - Duration::from_secs(60);
        let file = std::fs::File::options()
            .write(true)
            .open(at.join("p"))
            .unwrap();
        file.set_modified(old).unwrap();
        assert!(restarted.begin("p", false).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn with_nowhere_to_write_it_down_nothing_is_begun() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, "").unwrap();
        assert!(OnDisk::at(&file).begin("p", false).await.is_err());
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
