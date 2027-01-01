//! Each record's open calls, read on from where the last look ended: a look
//! parses only the whole lines written since. What is kept lives in the
//! session's own sample, by record path, and goes with it.
//!
//! A record that isn't the one read before with more at its end (cut
//! shorter, written over, another file in its place) is read again from its
//! tail, as a record not read before is.

use std::borrow::Borrow;
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::memory::harvest::{self, CodexParts};
use crate::memory::record::{Part, INPUT_MAX};
use crate::memory::Redactor;
use crate::model::Engine;
use crate::sight::{self, OpenCall};
use crate::transcript::TAIL_BYTES;

/// The most open calls kept of one record, the newest: only a call that
/// never gets a result, in a turn that never ends, stays.
const OPEN_KEPT: usize = 256;
/// How much of a record before where it was read to must still be there.
const MARK: u64 = 256;

/// A call open while a record is read. One opened by this look still has
/// its input as the record wrote it, so it is never kept, returned or said:
/// [`Held::redacted`] is the only way on from here.
struct Held {
    call: OpenCall,
    new: bool,
}

impl From<OpenCall> for Held {
    fn from(call: OpenCall) -> Self {
        Self { call, new: true }
    }
}

impl Borrow<OpenCall> for Held {
    fn borrow(&self) -> &OpenCall {
        &self.call
    }
}

impl Held {
    /// A call kept from an earlier look, redacted then.
    fn kept(call: &OpenCall) -> Self {
        Self {
            call: call.clone(),
            new: false,
        }
    }

    /// The call as it may be kept, its input redacted now if it is new;
    /// empty where secrets can't be hidden.
    fn redacted(self, redactor: Option<&dyn Redactor>) -> OpenCall {
        let Self { mut call, new } = self;
        if new {
            call.input = redactor
                .map(|r| crate::crew::clip(&r.stored(&call.input).text, INPUT_MAX))
                .unwrap_or_default();
        }
        call
    }
}

/// A record as listed: its path, length and last write.
pub(super) type RecordSeen = (PathBuf, u64, SystemTime);

/// One record as far as it has been read.
#[derive(Debug, Clone)]
pub(super) struct Followed {
    path: PathBuf,
    file: (u64, u64),
    len: u64,
    written: SystemTime,
    /// Where the next look reads on from: the end of its last whole line.
    read_to: u64,
    /// A hash of the bytes just before `read_to`.
    mark: [u8; 32],
    /// Its calls with nothing back yet, oldest first, their inputs redacted.
    open: Vec<OpenCall>,
}

/// What a session's records say now.
pub(super) struct Looked {
    pub records: Vec<RecordSeen>,
    pub followed: Vec<Followed>,
    /// The newest of each record's newest open call.
    pub open_call: Option<OpenCall>,
    /// Each record's newest open call, when it is a `shell` one.
    pub claims: Vec<(String, DateTime<Utc>)>,
    /// How many lines this look parsed.
    #[cfg(test)]
    pub parsed: usize,
}

/// Reads `records`, an `engine` session's, on from `prev`. A sub-agent runs
/// in the session's process, so a call in its record from before that process
/// `began` is over, though nothing ever writes it so.
pub(super) fn look(
    records: &[PathBuf],
    engine: Engine,
    shell: &str,
    prev: &[Followed],
    redactor: Option<&dyn Redactor>,
    began: Option<DateTime<Utc>>,
) -> Looked {
    let mut seen = Vec::new();
    let mut followed = Vec::new();
    let mut parsed = 0;
    for path in records {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let Ok(written) = meta.modified() else {
            continue;
        };
        seen.push((path.clone(), meta.len(), written));
        let kept = prev.iter().find(|k| k.path == *path);
        let unchanged =
            kept.filter(|k| (k.file, k.len, k.written) == (file_of(&meta), meta.len(), written));
        match unchanged {
            Some(k) => followed.push(k.clone()),
            None => {
                if let Ok((f, lines)) = read_on(path, engine, kept, redactor) {
                    parsed += lines;
                    followed.push(f);
                }
            }
        }
    }
    let from = began.and_then(|b| b.checked_sub_signed(sight::procs::SKEW));
    let newest: Vec<&OpenCall> = followed
        .iter()
        .filter_map(|f| {
            let over = |c: &OpenCall| is_sub_agents(&f.path) && from.is_some_and(|t| c.since < t);
            f.open.last().filter(|c| !over(c))
        })
        .collect();
    let claims = newest
        .iter()
        .filter(|c| c.tool == shell)
        .map(|c| (c.id.clone(), c.since))
        .collect();
    let open_call = newest.into_iter().max_by_key(|c| c.since).cloned();
    #[cfg(not(test))]
    let _ = parsed;
    Looked {
        records: seen,
        followed,
        open_call,
        claims,
        #[cfg(test)]
        parsed,
    }
}

/// What tells a file from another put in its place.
fn file_of(meta: &Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let made = meta
            .created()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok());
        made.map_or((0, 0), |d| (d.as_secs(), u64::from(d.subsec_nanos())))
    }
}

/// A hash of the [`MARK`] bytes of `file` before `at`.
fn mark(file: &mut File, at: u64) -> io::Result<[u8; 32]> {
    let from = at.saturating_sub(MARK);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(at - from).read_to_end(&mut bytes)?;
    Ok(Sha256::digest(&bytes).into())
}

/// `path` read to the end of its whole lines, on from `kept` when it is
/// that file grown, else from its tail; and how many lines were parsed.
fn read_on(
    path: &Path,
    engine: Engine,
    kept: Option<&Followed>,
    redactor: Option<&dyn Redactor>,
) -> io::Result<(Followed, usize)> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    let len = meta.len();
    let grown = match kept.filter(|k| k.file == file_of(&meta) && len > k.len) {
        Some(k) if mark(&mut file, k.read_to)? == k.mark => Some(k),
        _ => None,
    };
    let (from, mut open) = match grown {
        Some(k) => (k.read_to, k.open.iter().map(Held::kept).collect()),
        None => (len.saturating_sub(TAIL_BYTES), Vec::new()),
    };
    // A tail starting mid-file starts mid-line.
    let mut cut = grown.is_none() && from > 0;
    let mut read_to = from;
    let mut parsed = 0;
    let side_lines = is_sub_agents(path);
    file.seek(SeekFrom::Start(from))?;
    {
        let mut lines = BufReader::new((&mut file).take(len - from));
        let mut codex = CodexParts::default();
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = lines.read_until(b'\n', &mut line)?;
            if line.last() != Some(&b'\n') {
                break;
            }
            read_to += n as u64;
            if std::mem::replace(&mut cut, false) {
                continue;
            }
            parsed += 1;
            follow_line(&mut open, engine, &line, side_lines, &mut codex);
        }
    }
    // A tail with no line's end in it is all one line, too long to be read.
    if cut {
        read_to = len;
    }
    let followed = Followed {
        path: path.to_path_buf(),
        file: file_of(&meta),
        len,
        written: meta.modified()?,
        read_to,
        mark: mark(&mut file, read_to)?,
        // Only what is still open at the end of the look is redacted.
        open: open.into_iter().map(|c| c.redacted(redactor)).collect(),
    };
    Ok((followed, parsed))
}

/// Whether `path` is a Claude Code sub-agent's own record
/// (`<transcript>/subagents/agent-*.jsonl`).
fn is_sub_agents(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|d| d == "subagents")
}

/// What one record line does to the calls open before it; a side line does
/// something only when `side_lines`.
fn follow_line(
    open: &mut Vec<Held>,
    engine: Engine,
    line: &[u8],
    side_lines: bool,
    codex: &mut CodexParts,
) {
    let text = String::from_utf8_lossy(line);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(at) = harvest::time(&v, "/timestamp") else {
        return;
    };
    let parts = match engine {
        Engine::Claude => harvest::claude_part_with(&v, side_lines),
        Engine::Codex => harvest::codex_part(&v, codex),
        Engine::Gemini
        | Engine::Copilot
        | Engine::OpenCode
        | Engine::Cursor
        | Engine::Devin
        | Engine::Custom => Vec::new(),
    };
    // Codex writes no result for a web search: what comes after it shows it
    // is over, so it isn't kept as open for the rest of the turn.
    let moved_on = parts
        .iter()
        .any(|p| matches!(p, Part::Call { .. } | Part::Result { .. }));
    if engine == Engine::Codex && moved_on {
        open.retain(|c| c.call.tool != "web_search");
    }
    sight::follow(open, at, parts);
    open.drain(..open.len().saturating_sub(OPEN_KEPT));
}

#[cfg(test)]
#[path = "open_calls_tests.rs"]
mod tests;
