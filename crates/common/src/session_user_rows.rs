//! What a [`JsonlSessionStore`](crate::session::JsonlSessionStore) keeps of
//! [`user_rows_since`](crate::session::SessionStore::user_rows_since): one
//! session's rows after one time, for as long as the file they were read
//! from stays as it was.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use chrono::{DateTime, Utc};

use crate::session::TranscriptEntry;

/// How many answers are kept; the oldest kept goes first.
const KEPT: usize = 2048;
/// The most rows an answer may hold, and bytes of text among them, to be
/// kept: a longer one is read again each time.
const KEPT_ROWS: usize = 32;
const KEPT_BYTES: usize = 8 * 1024;

/// A session's file as it was: any append lengthens it, and any rewrite
/// replaces it with another. Read from the file system, so a write by
/// another process shows too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    /// Whether it is the archive, not the live messages.
    archive: bool,
    len: u64,
    modified: SystemTime,
    file: u64,
}

impl Stamp {
    /// The stamp of `path`; none when it can't be read, and then nothing is
    /// kept.
    pub(crate) fn of(path: &Path, archive: bool) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        let file = std::os::unix::fs::MetadataExt::ino(&meta);
        #[cfg(not(unix))]
        let file = 0;
        Some(Self {
            archive,
            len: meta.len(),
            modified: meta.modified().ok()?,
            file,
        })
    }
}

/// A session's id and the time its rows are after.
type Asked = (String, DateTime<Utc>);

#[derive(Default)]
struct Answers {
    by: HashMap<Asked, (Stamp, Vec<TranscriptEntry>)>,
    /// The keys of `by`, the oldest kept first.
    order: VecDeque<Asked>,
}

pub(crate) struct KeptRows {
    limit: usize,
    answers: Mutex<Answers>,
}

impl Default for KeptRows {
    fn default() -> Self {
        Self::holding(KEPT)
    }
}

impl KeptRows {
    /// One that keeps at most `limit` answers.
    pub(crate) fn holding(limit: usize) -> Self {
        Self {
            limit,
            answers: Mutex::default(),
        }
    }

    /// A poisoned lock holds whole answers all the same: each is put in one
    /// insert.
    fn answers(&self) -> MutexGuard<'_, Answers> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The rows kept of `session` after `since`, when its file is still as
    /// `stamp` says.
    pub(crate) fn get(
        &self,
        session: &str,
        since: DateTime<Utc>,
        stamp: &Stamp,
    ) -> Option<Vec<TranscriptEntry>> {
        self.answers()
            .by
            .get(&(session.to_string(), since))
            .filter(|(kept, _)| kept == stamp)
            .map(|(_, rows)| rows.clone())
    }

    /// Keeps `rows`, read of `session` after `since` from the file as it was
    /// at `stamp`, taken before the read.
    pub(crate) fn keep(
        &self,
        session: &str,
        since: DateTime<Utc>,
        stamp: Stamp,
        rows: &[TranscriptEntry],
    ) {
        let bytes: usize = rows.iter().map(|row| row.content.len()).sum();
        if rows.len() > KEPT_ROWS || bytes > KEPT_BYTES {
            return;
        }
        let key = (session.to_string(), since);
        let mut answers = self.answers();
        if answers
            .by
            .insert(key.clone(), (stamp, rows.to_vec()))
            .is_some()
        {
            return;
        }
        answers.order.push_back(key);
        while answers.order.len() > self.limit {
            if let Some(oldest) = answers.order.pop_front() {
                answers.by.remove(&oldest);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.answers().by.len()
    }
}
