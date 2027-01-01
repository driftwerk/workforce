//! What a [`JsonlSessionStore`](crate::session::JsonlSessionStore) keeps of
//! [`has_user_row_since`](crate::session::SessionStore::has_user_row_since):
//! its answer for one session, for as long as the file it was read from
//! stays as it was.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use chrono::{DateTime, Utc};

/// How many answers are kept, each a few hundred bytes; the oldest kept goes
/// first.
const KEPT: usize = 16 * 1024;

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

/// A session's id, the time its rows are after, and the test's name.
type Asked = (String, DateTime<Utc>, &'static str);

#[derive(Default)]
struct Answers {
    by: HashMap<Asked, (Stamp, bool)>,
    /// The keys of `by`, the oldest kept first.
    order: VecDeque<Asked>,
}

pub(crate) struct KeptAnswers {
    limit: usize,
    answers: Mutex<Answers>,
}

impl Default for KeptAnswers {
    fn default() -> Self {
        Self::holding(KEPT)
    }
}

impl KeptAnswers {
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

    /// The answer kept for `asked`, when its file is still as `stamp` says.
    pub(crate) fn get(&self, asked: &Asked, stamp: &Stamp) -> Option<bool> {
        self.answers()
            .by
            .get(asked)
            .filter(|(kept, _)| kept == stamp)
            .map(|(_, answer)| *answer)
    }

    /// Keeps `answer` to `asked`, read from the file as it was at `stamp`,
    /// taken before the read.
    pub(crate) fn keep(&self, asked: Asked, stamp: Stamp, answer: bool) {
        let mut answers = self.answers();
        if answers.by.insert(asked.clone(), (stamp, answer)).is_some() {
            return;
        }
        answers.order.push_back(asked);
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
