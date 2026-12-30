//! The requests that cost money and aren't known to have ended. One is
//! written down before it is sent and let go once its outcome is known, so
//! one whose outcome never came (a timeout, a stopped turn, a hub that went
//! down while it waited) is not sent again by accident.
//!
//! The hub keeps them in Postgres, for all its instances, or with none in
//! files of its own ([`OnDisk`]). With nowhere to write one down, nothing
//! that costs money is sent.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{eyre, Context, Result};
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// How long a request with no known outcome is remembered.
pub const REMEMBERED: Duration = Duration::from_secs(24 * 3600);

/// What came of writing a request down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Begun {
    /// It may be sent; the mark to let go of.
    Ours(Uuid),
    /// The same one was down already, sent then, and so must not be sent.
    Before(DateTime<Utc>),
}

#[async_trait]
pub trait Ledger: Send + Sync {
    /// Writes down that the request `print` is about to be sent, unless the
    /// same one is down already.
    async fn begin(&self, print: &str) -> Result<Begun>;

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
    /// The folder of those it is in that is there already.
    under: PathBuf,
    turn: Mutex<()>,
}

impl OnDisk {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self {
            under: there(&dir),
            dir,
            turn: Mutex::new(()),
        }
    }

    /// The one of a hub that keeps its data in `data`.
    pub fn of_hub(data: &Path) -> Self {
        Self {
            under: data.to_path_buf(),
            ..Self::at(data.join("media/paid-requests"))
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

    /// The folder and those it is in, up to the one that is there already,
    /// each holding the name of the one before.
    fn folders(&self) -> impl Iterator<Item = &Path> {
        self.dir
            .ancestors()
            .take_while(|dir| dir.starts_with(&self.under))
            .filter(|dir| !dir.as_os_str().is_empty())
    }

    /// The names in those folders, on the disk itself.
    fn sync(&self) -> Result<()> {
        #[cfg(unix)]
        for dir in self.folders() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    fn write_down(&self, print: &str) -> Result<Begun> {
        let _turn = self.turn.lock();
        std::fs::create_dir_all(&self.dir)?;
        self.let_go_of_old()?;
        let mark = Uuid::new_v4();
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(mark.to_string().as_bytes())?;
        file.as_file().sync_all()?;
        let path = self.dir.join(print);
        if let Err(e) = file.persist_noclobber(&path) {
            return match e.error.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    let sent = std::fs::metadata(&path)?.modified()?;
                    Ok(Begun::Before(sent.into()))
                }
                _ => Err(e.error.into()),
            };
        }
        if let Err(e) = self.sync() {
            // It won't be sent.
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok(Begun::Ours(mark))
    }
}

/// The nearest folder to `dir`, or itself, that is there now.
fn there(dir: &Path) -> PathBuf {
    let there = dir.ancestors().find(|d| d.is_dir());
    there.unwrap_or(Path::new("")).to_path_buf()
}

#[async_trait]
impl Ledger for OnDisk {
    async fn begin(&self, print: &str) -> Result<Begun> {
        self.write_down(print)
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
        // `1` and `1.0` ask for the same.
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), |n| n.to_string()),
        plain => plain.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn ours(begun: Result<Begun>) -> Uuid {
        match begun.unwrap() {
            Begun::Ours(mark) => mark,
            Begun::Before(at) => panic!("already down since {at}"),
        }
    }

    fn held(begun: Result<Begun>) -> bool {
        matches!(begun.unwrap(), Begun::Before(_))
    }

    #[tokio::test]
    async fn a_request_is_down_until_its_outcome_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let l = OnDisk::at(dir.path());
        let first = ours(l.begin("p").await);
        let Begun::Before(sent) = l.begin("p").await.unwrap() else {
            panic!("it is down");
        };
        assert!((Utc::now() - sent).num_seconds().abs() < 60, "{sent}");
        ours(l.begin("other").await);

        l.settle("p", Uuid::new_v4()).await.unwrap();
        assert!(held(l.begin("p").await), "another's end is not this one's");
        l.settle("p", first).await.unwrap();
        ours(l.begin("p").await);
    }

    #[tokio::test]
    async fn a_request_outlives_the_process_and_is_let_go_after_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("media/paid");
        ours(OnDisk::at(&at).begin("p").await);
        let restarted = OnDisk::at(&at);
        assert!(held(restarted.begin("p").await));

        // One that can't be read holds its request back all the same.
        std::fs::write(at.join("p"), "").unwrap();
        assert!(held(restarted.begin("p").await));

        let old = std::time::SystemTime::now() - REMEMBERED - Duration::from_secs(60);
        let file = std::fs::File::options()
            .write(true)
            .open(at.join("p"))
            .unwrap();
        file.set_modified(old).unwrap();
        ours(restarted.begin("p").await);
    }

    /// Every folder that gained a name is put on the disk itself, the one
    /// that was there before included; a power cut can't be tried here.
    #[test]
    fn a_new_folders_own_name_is_kept_too() {
        let data = tempfile::tempdir().unwrap();
        let ledger = OnDisk::of_hub(data.path());
        let media = data.path().join("media");
        let dir = media.join("paid-requests");
        let all = [dir.as_path(), media.as_path(), data.path()];
        assert!(ledger.folders().eq(all));
        // And again after a restart that came before they were.
        std::fs::create_dir_all(&dir).unwrap();
        assert!(OnDisk::of_hub(data.path()).folders().eq(all));
    }

    #[tokio::test]
    async fn with_nowhere_to_write_it_down_nothing_is_begun() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, "").unwrap();
        assert!(OnDisk::at(&file).begin("p").await.is_err());
    }

    #[test]
    fn a_print_turns_on_who_and_what_and_not_on_the_order_of_keys() {
        let asked = json!({ "a": 1, "b": [{ "x": 1, "y": 2 }] });
        let same: Value = serde_json::from_str(r#"{"b":[{"y":2,"x":1}],"a":1}"#).unwrap();
        let print = print_of(&["ann", "studio"], &asked);
        assert_eq!(print, print_of(&["ann", "studio"], &same));
        assert_ne!(print, print_of(&["anns", "tudio"], &asked));
        assert_ne!(print, print_of(&["ann", "studio"], &json!({ "a": 2 })));
        let one = |n: Value| print_of(&["ann"], &json!({ "speed": n }));
        assert_eq!(one(json!(1)), one(json!(1.0)));
        assert_ne!(one(json!(1)), one(json!(1.1)));
    }
}
