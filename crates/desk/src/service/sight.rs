//! Desk's sight of its working sessions: one `ps` read a pass for all of
//! them, a `stat` of each record, the record's tail only when it grew, and
//! what its open call and background shells print, read on from where the
//! last pass left off. Each session keeps its last [`Sample`], which the
//! overview, the boss and the stall checks read without any I/O of their
//! own.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use super::memory::Why;
use super::open_calls::{self, Followed, Looked, RecordSeen};
use super::Desk;
use crate::given::Givers;
use crate::memory::Redactor;
use crate::model::{Engine, SessionRecord, SessionState, WaitsView};
use crate::procs::{self, Stat};
use crate::sight::logs::{self, Logs};
use crate::sight::procs::{self as sight_procs, Evidence, Said};
use crate::sight::transcript::{self, Budget, Call, Hit, Messages, Ranges};
use crate::sight::{self, Glance, Growth, Kind, OpenCall, Reading};

/// The most lines of output a sample keeps from each place it reads.
const OUTPUT_LINES: usize = 20;
/// How much of the screen is read for them.
const SCREEN_CHARS: usize = 4000;
/// How many of the newest task output files made since the folder was first
/// listed are kept as the ones an open call may write to.
const BORN_KEPT: usize = 64;
/// The most of a task output file read in one pass.
const TASK_TAIL: u64 = 64 * 1024;
/// How much of a task output file's end is read for whether its command
/// ended.
const END_TAIL: u64 = 512;
/// The tool whose calls write their output to a task output file.
const SHELL_TOOL: &str = sight_procs::SHELL_TOOL;
/// The most rows a process tree shows.
const TREE_ROWS: usize = 40;
/// The most of a process's arguments shown.
const ARGS_MAX: usize = 300;
/// How long one search or step lookup may read for.
const SCAN_FOR: Duration = Duration::from_secs(3);
/// How far before a session's turn its logs are read from, and the most of
/// them read.
const LOGS_BEFORE: chrono::Duration = chrono::Duration::minutes(10);
const LOGS_MOST: chrono::Duration = chrono::Duration::hours(6);

/// Why a session's transcript isn't shown.
pub const AGENT_TURN: &str = "That's an agent's own turn: read it with crew.history (agent_id).";
pub const KEPT_OUT: &str = "The person keeps this session's conversation out of Desk.";
pub const NO_REDACTOR: &str =
    "Desk can't hide secrets on this computer, so it shows no transcript.";
pub const REPLACED: &str =
    "The transcript was replaced since that page: start again without before.";
pub const STEP_UNSEEN: &str = "That call isn't in the newest 32 MB of its transcript.";
pub const NO_SUCH_RECORD: &str = "It has no record by that name: use one of its records.";
const UNREAD: &str = "Its transcript couldn't be read.";
const UNCHECKED: &str = "Desk couldn't check whether this session's conversation may be read.";
/// Why a session's logs aren't shown.
pub const NO_LOGS: &str = "This hub keeps no Desk logs.";
pub const LOGS_NO_REDACTOR: &str = "Desk can't hide secrets on this computer, so it shows no logs.";

/// How Desk samples what runs in its sessions.
#[derive(Debug, Clone)]
pub struct SightOptions {
    /// Where Claude Code keeps its sessions' task output
    /// (`/tmp/claude-<uid>`).
    pub task_root: PathBuf,
    /// How often the background pass samples.
    pub every: Duration,
    /// How old a sample may be before a read samples again.
    pub fresh: Duration,
    /// How far apart two samples are before a tree may read as still.
    pub settled: Duration,
    /// How long a sleep loop runs idle before it reads as a wait.
    pub poll: Duration,
    /// How long a wait lasts before the overview says it.
    pub shown_after: Duration,
    /// Desk's own logs folder, where this hub is Desk's.
    pub logs: Option<PathBuf>,
    /// How long looks in a row must miss a background shell the CLI
    /// reported running before it is taken to have ended.
    pub shell_unseen: Duration,
}

impl Default for SightOptions {
    fn default() -> Self {
        // SAFETY: getuid only reads the calling process's user id.
        let uid = unsafe { libc::getuid() };
        Self {
            task_root: PathBuf::from(format!("/tmp/claude-{uid}")),
            every: Duration::from_secs(30),
            fresh: Duration::from_secs(90),
            settled: Duration::from_secs(10 * 60),
            poll: Duration::from_secs(10 * 60),
            shown_after: Duration::from_secs(2 * 60),
            logs: None,
            shell_unseen: Duration::from_secs(2 * 60),
        }
    }
}

/// The sampler's own state: one pass at a time, and how many process
/// listings it has read.
#[derive(Default)]
pub(super) struct SightRun {
    pass: tokio::sync::Mutex<()>,
    reads: AtomicU64,
    readers: Readers,
}

/// How many conversations are read at once, in all and for one phone (or
/// for who reads without one), and how long a read waits for its turn.
const READ_AT_ONCE: usize = 6;
const READ_AT_ONCE_EACH: usize = 2;
const READ_WAITS: Duration = Duration::from_secs(5);

struct Readers {
    all: Arc<Semaphore>,
    each: parking_lot::Mutex<HashMap<Option<Uuid>, Arc<Semaphore>>>,
}

impl Default for Readers {
    fn default() -> Self {
        Self {
            all: Arc::new(Semaphore::new(READ_AT_ONCE)),
            each: Default::default(),
        }
    }
}

impl Readers {
    /// A turn to read for `phone`, held for as long as what it gives is.
    async fn turn(&self, phone: Option<Uuid>) -> Option<[OwnedSemaphorePermit; 2]> {
        let own = {
            let mut each = self.each.lock();
            each.retain(|_, turns| Arc::strong_count(turns) > 1);
            Arc::clone(
                each.entry(phone)
                    .or_insert_with(|| Arc::new(Semaphore::new(READ_AT_ONCE_EACH))),
            )
        };
        let turn = async {
            let own = own.acquire_owned().await.ok()?;
            let all = Arc::clone(&self.all).acquire_owned().await.ok()?;
            Some([own, all])
        };
        tokio::time::timeout(READ_WAITS, turn).await.ok()?
    }
}

/// What Desk last saw of one session.
#[derive(Debug, Clone)]
pub struct Sample {
    pub at: DateTime<Utc>,
    /// When the first of its samples was taken.
    pub first_at: DateTime<Utc>,
    /// Whether this computer's processes could be listed.
    pub listed: bool,
    /// The process its work runs under.
    pub root: u32,
    /// Its work's processes, root first.
    pub tree: Vec<Stat>,
    runs: HashMap<u32, (u64, u64)>,
    /// Which of its processes used the CPU since the sample before.
    pub cpu_growing: HashSet<u32>,
    /// When what runs under its root last used the CPU.
    pub active_at: DateTime<Utc>,
    records: Vec<RecordSeen>,
    /// How far each of them has been read for its open calls.
    followed: Vec<Followed>,
    /// When one of its records last grew.
    pub grew_at: DateTime<Utc>,
    /// How many records it has.
    pub record_count: usize,
    /// Its open call; its input left out where the person keeps the
    /// session out of Desk.
    pub open_call: Option<OpenCall>,
    /// Every open Bash call in its records, a sub-agent's too, by id and
    /// when it began: each claims its own output file ([`call_file`]).
    claims: Vec<Claim>,
    folder: Option<Arc<TaskFolder>>,
    call_output: Option<Output>,
    shells: Vec<Output>,
    /// Its background shells found running in a process of their own
    /// ([`sight_procs::placed`]).
    pub found: BTreeSet<String>,
    /// What its open call's and background shells' own output says each
    /// waits on.
    said: Vec<Said>,
    /// Its newest lines on screen, then from its open call's and its
    /// background shells' output, redacted, oldest first; none where the
    /// person keeps the session out of Desk.
    pub output: Vec<String>,
    /// When its open call's or background shells' output last grew.
    pub output_at: DateTime<Utc>,
    pub reading: Reading,
    /// The wait the overview says, once it has lasted
    /// [`SightOptions::shown_after`].
    pub waits: Option<WaitsView>,
}

/// The wait the overview says of `reading` at `at`, once it has lasted
/// `after`.
fn waits_of(reading: &Reading, at: DateTime<Utc>, after: Duration) -> Option<WaitsView> {
    let lasted = (at - reading.since).to_std().unwrap_or_default();
    (reading.kind.holds_up() && lasted >= after).then(|| WaitsView {
        words: reading.words.clone(),
        since: reading.since,
    })
}

/// A session's processes, as the boss reads them.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "seen", rename_all = "snake_case")]
pub enum Processes {
    /// Nothing of it runs on this computer.
    NotRunning,
    /// This computer's processes can't be listed.
    Unlisted,
    Tree(ProcessTree),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProcessTree {
    pub root: u32,
    pub reading: Reading,
    pub rows: Vec<ProcessRow>,
    /// How many processes were left out.
    pub more: usize,
    pub as_of: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProcessRow {
    pub pid: u32,
    pub ppid: u32,
    pub depth: usize,
    pub program: String,
    /// Its arguments, redacted; none where secrets can't be hidden.
    pub args: Option<String>,
    pub state: String,
    pub ran: String,
    pub cpu: String,
    pub cpu_growing: bool,
    pub rss: String,
}

/// What the pass reads for one session, taken under the state's lock.
struct Due {
    id: Uuid,
    record: SessionRecord,
    root: u32,
    baseline: Option<HashSet<u32>>,
    /// The ids of its background shells.
    shells: Vec<String>,
    prev: Option<Sample>,
}

/// A task output file, by the id of the call or background shell that
/// writes it.
type Output = (String, Tracked);

/// A task output file as last read.
#[derive(Debug, Clone, PartialEq)]
struct Tracked {
    path: PathBuf,
    /// When it was born, where its system keeps that: when the command
    /// writing it started.
    born: Option<DateTime<Utc>>,
    /// Its length then.
    len: u64,
    /// How far its whole lines were read.
    read_to: u64,
    /// Its newest lines, redacted, oldest first.
    lines: Vec<String>,
    /// Whether its last line says its command ended.
    ended: bool,
    /// Whether its command is over, as last sampled: its last line says it
    /// ended and no shell of the process list was placed for it. A command
    /// that prints such a line, or shows another's file, isn't over while
    /// its own shell lives ([`mark_over`]).
    over: bool,
}

impl Tracked {
    fn from(path: PathBuf, born: Option<SystemTime>, read_to: u64) -> Self {
        Self {
            path,
            born: born.map(to_utc),
            len: read_to,
            read_to,
            lines: Vec::new(),
            ended: false,
            over: false,
        }
    }
}

/// Whether `line` is what Claude Code writes last in a task output file
/// once its command ended: "[exited with code 0]", "[killed]".
fn says_ended(line: &str) -> bool {
    static ENDED: OnceLock<Regex> = OnceLock::new();
    ENDED
        .get_or_init(|| {
            Regex::new(r"^\[(exited with code -?\d+|killed)\]$").expect("a valid pattern")
        })
        .is_match(line.trim())
}

/// A session's task output folder as last listed: when it was first
/// listed, its last write, every name in it, and the newest output files in
/// it, with when each was made.
#[derive(Debug)]
struct TaskFolder {
    path: PathBuf,
    first: SystemTime,
    changed: SystemTime,
    names: HashSet<OsString>,
    born: Vec<(PathBuf, SystemTime)>,
}

/// An open Bash call's id and when it began.
type Claim = (String, DateTime<Utc>);

/// What one session's files said this pass.
struct Files {
    records: Vec<RecordSeen>,
    followed: Vec<Followed>,
    open_call: Option<OpenCall>,
    claims: Vec<Claim>,
    folder: Option<Arc<TaskFolder>>,
    call_output: Option<Output>,
    shells: Vec<Output>,
    /// The lines that appeared in each output this pass, by its id.
    new: Vec<(String, Vec<String>)>,
}

impl Files {
    /// What `prev` read, read again with nothing new.
    fn kept(prev: Option<&Sample>) -> Self {
        Self {
            records: prev.map(|p| p.records.clone()).unwrap_or_default(),
            followed: prev.map(|p| p.followed.clone()).unwrap_or_default(),
            open_call: prev.and_then(|p| p.open_call.clone()),
            claims: prev.map(|p| p.claims.clone()).unwrap_or_default(),
            folder: prev.and_then(|p| p.folder.clone()),
            call_output: prev.and_then(|p| p.call_output.clone()),
            shells: prev.map(|p| p.shells.clone()).unwrap_or_default(),
            new: Vec::new(),
        }
    }
}

/// Each task output file read and its length.
fn lengths<'a>(call: Option<&'a Output>, shells: &'a [Output]) -> Vec<(&'a Path, u64)> {
    call.into_iter()
        .chain(shells)
        .map(|(_, t)| (t.path.as_path(), t.len))
        .collect()
}

fn to_utc(t: SystemTime) -> DateTime<Utc> {
    DateTime::<Utc>::from(t)
}

/// Each line of `text` redacted, the last `OUTPUT_LINES` that aren't empty;
/// none without a redactor.
fn redacted_lines(text: &str, redactor: Option<&dyn Redactor>) -> Vec<String> {
    let Some(r) = redactor else {
        return Vec::new();
    };
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(OUTPUT_LINES)..]
        .iter()
        .map(|l| r.stored(l).text.into_owned())
        .collect()
}

/// Claude Code's task output folder for a session whose transcript is
/// `transcript`: under `root`, its project folder's name, then its CLI id.
/// Only when it is a real folder inside `root`.
fn tasks_folder(root: &Path, transcript: &Path, cli: &str) -> Option<PathBuf> {
    let project = transcript.parent()?.file_name()?;
    let root = root.canonicalize().ok()?;
    let folder = root.join(project).join(cli).join("tasks");
    let real = folder.canonicalize().ok()?;
    let plain = std::fs::symlink_metadata(&folder)
        .ok()?
        .file_type()
        .is_dir();
    (plain && real.starts_with(&root)).then_some(real)
}

/// `path`'s own metadata when it is a plain file, never a link.
fn plain(path: &Path) -> Option<std::fs::Metadata> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
}

/// When the file `meta` describes was made, where its system says.
fn made(meta: &std::fs::Metadata) -> Option<SystemTime> {
    meta.created().or_else(|_| meta.modified()).ok()
}

/// `folder` listed again only when it changed since `prev`; only the names
/// it did not hold before are looked at.
fn listed(folder: &Path, prev: Option<&Arc<TaskFolder>>) -> Option<Arc<TaskFolder>> {
    let changed = std::fs::metadata(folder).ok()?.modified().ok()?;
    let prev = prev.filter(|f| f.path == folder);
    if let Some(same) = prev.filter(|f| f.changed == changed) {
        return Some(same.clone());
    }
    let names: HashSet<OsString> = std::fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|e| e.file_name())
        .collect();
    let new: Vec<(PathBuf, SystemTime)> = names
        .iter()
        .filter(|n| prev.is_none_or(|f| !f.names.contains(*n)))
        .map(|n| folder.join(n))
        .filter(|p| p.extension().is_some_and(|x| x == "output"))
        .filter_map(|p| {
            let made = made(&plain(&p)?)?;
            Some((p, made))
        })
        .collect();
    let mut born: Vec<(PathBuf, SystemTime)> = prev
        .map(|f| f.born.clone())
        .unwrap_or_default()
        .into_iter()
        .chain(new)
        .collect();
    born.sort_by_key(|(_, made)| *made);
    born.drain(..born.len().saturating_sub(BORN_KEPT));
    let folder = TaskFolder {
        path: folder.to_path_buf(),
        first: prev.map_or_else(SystemTime::now, |f| f.first),
        changed,
        names,
        born,
    };
    Some(Arc::new(folder))
}

/// `t` read on to the end of its whole lines: it as read, and its lines
/// new since, redacted. A file cut shorter is read from its start; one
/// gone is kept as it was.
fn read_on(t: Tracked, redactor: Option<&dyn Redactor>) -> (Tracked, Vec<String>) {
    let Some(len) = plain(&t.path).map(|m| m.len()) else {
        return (t, Vec::new());
    };
    let from = match len < t.read_to {
        true => 0,
        false => t.read_to,
    };
    let start = from.max(len.saturating_sub(TASK_TAIL));
    let mut raw = Vec::new();
    let read = std::fs::File::open(&t.path).and_then(|mut f| {
        f.seek(SeekFrom::Start(start))?;
        f.take(len - start).read_to_end(&mut raw)
    });
    let whole = raw.iter().rposition(|b| matches!(b, b'\n' | b'\r'));
    let (read_to, text) = match (read, whole) {
        (Ok(_), Some(end)) => (
            start + end as u64 + 1,
            String::from_utf8_lossy(&raw[..=end]).replace('\r', "\n"),
        ),
        (Ok(_), None) if start > from => (len, String::new()),
        _ => (from, String::new()),
    };
    let text = match start > from {
        true => text.split_once('\n').map_or("", |(_, rest)| rest),
        false => text.as_str(),
    };
    let ended = match text.lines().rev().find(|l| !l.trim().is_empty()) {
        Some(last) => says_ended(last),
        None => t.ended,
    };
    let new = redacted_lines(text, redactor);
    let lines = t.lines.iter().chain(&new).cloned().collect::<Vec<_>>();
    let lines = lines[lines.len().saturating_sub(OUTPUT_LINES)..].to_vec();
    let t = Tracked {
        len,
        read_to,
        lines,
        ended,
        ..t
    };
    (t, new)
}

/// Whether `id` names a file of its own in a task folder.
fn plain_name(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// `path` in `folder` as first read: from its start when it was made since
/// the folder was first listed, from its end when it was there before.
fn first_read(folder: &TaskFolder, path: &Path) -> Option<Tracked> {
    let meta = plain(path)?;
    let from = match made(&meta)? >= folder.first {
        true => 0,
        false => meta.len(),
    };
    Some(Tracked::from(path.to_path_buf(), meta.created().ok(), from))
}

/// Whether the output file at `path` says its command ended, by its last
/// line in its last [`END_TAIL`] bytes.
fn has_ended(path: &Path) -> bool {
    let mut raw = Vec::new();
    let read = std::fs::File::open(path).and_then(|mut f| {
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(END_TAIL)))?;
        f.read_to_end(&mut raw)
    });
    read.is_ok()
        && String::from_utf8_lossy(&raw)
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .is_some_and(says_ended)
}

/// Marks each of `outputs` over whose last line says its command ended
/// while no shell is `placed` for it; one whose shell lives isn't, and one
/// never placed in a shell goes by its line alone.
fn mark_over<'a>(
    outputs: impl IntoIterator<Item = &'a mut Output>,
    placed: &HashMap<String, &Stat>,
) {
    for (id, t) in outputs {
        t.over = t.ended && !placed.contains_key(id.as_str());
    }
}

/// The output file open call `c` writes to: the one it was read from
/// before (`held`) while that isn't over, its own not ending while it is
/// open (one that has was another call's, taken while `c` waited on the
/// person), else [`call_file`]'s.
fn call_output_of(
    c: &OpenCall,
    claims: &[Claim],
    folder: &TaskFolder,
    shells: &[PathBuf],
    held: Option<Tracked>,
) -> Option<Tracked> {
    held.filter(|t| !t.over)
        .or_else(|| call_file(c, claims, folder, shells))
}

/// The output file `call` writes to in `folder`: of the files made since
/// each open Bash call (`claims`, by id and when it began) began that are
/// no background shell's (`shells`) and whose command hasn't ended (one
/// that has is a closed call's), each call has the one made nearest
/// when it began, the nearest first and none given to two. A sub-agent's
/// call asked while `call` waits on the person keeps its own file, and
/// `call` has none until its own is made.
fn call_file(
    call: &OpenCall,
    claims: &[Claim],
    folder: &TaskFolder,
    shells: &[PathBuf],
) -> Option<Tracked> {
    let calls = std::iter::once((call.id.as_str(), call.since)).chain(
        claims
            .iter()
            .filter(|(id, _)| *id != call.id)
            .map(|(id, since)| (id.as_str(), *since)),
    );
    let earliest = calls.clone().map(|(_, since)| since).min()?;
    let free: Vec<&(PathBuf, SystemTime)> = folder
        .born
        .iter()
        .filter(|(p, made)| {
            earliest
                .checked_sub_signed(sight_procs::SKEW)
                .is_none_or(|from| to_utc(*made) >= from)
                && !shells.contains(p)
        })
        .filter(|(p, _)| !has_ended(p))
        .collect();
    let mut pairs: Vec<(chrono::Duration, &str, &PathBuf)> = calls
        .flat_map(|(id, since)| {
            free.iter()
                .map(move |(p, made)| (to_utc(*made) - since, id, p))
                .filter(|(gap, ..)| *gap >= -sight_procs::SKEW)
        })
        .collect();
    pairs.sort_by_key(|&(gap, id, _)| (gap.abs(), id));
    let mut taken: (Vec<&str>, Vec<&PathBuf>) = Default::default();
    for (_, id, path) in pairs {
        if taken.0.contains(&id) || taken.1.contains(&path) {
            continue;
        }
        if id == call.id {
            return first_read(folder, path);
        }
        taken.0.push(id);
        taken.1.push(path);
    }
    None
}

/// What a session's files say since `prev`: each record's length and last
/// write, its open call ([`open_calls`], read on from `prev`), and what its
/// open call and background shells (`shells`, by id) printed since.
fn read_files(
    records: &[PathBuf],
    engine: Engine,
    tasks: Option<PathBuf>,
    shells: &[String],
    prev: Option<&Sample>,
    redactor: Option<&dyn Redactor>,
    began: Option<DateTime<Utc>>,
) -> Files {
    let Looked {
        records: seen,
        followed,
        open_call,
        claims,
        ..
    } = open_calls::look(
        records,
        engine,
        SHELL_TOOL,
        prev.map_or(&[][..], |p| &p.followed[..]),
        redactor,
        began,
    );
    let Some(folder) = tasks.and_then(|t| listed(&t, prev.and_then(|p| p.folder.as_ref()))) else {
        return Files {
            records: seen,
            followed,
            open_call,
            claims,
            ..Files::kept(None)
        };
    };
    let shells: Vec<(&String, PathBuf)> = shells
        .iter()
        .filter(|id| plain_name(id))
        .map(|id| (id, folder.path.join(format!("{id}.output"))))
        .collect();
    let shell_paths: Vec<PathBuf> = shells.iter().map(|(_, p)| p.clone()).collect();
    let held = |id: &str| {
        prev.into_iter()
            .flat_map(|p| p.call_output.iter().chain(&p.shells))
            .find(|(held, _)| held == id)
            .map(|(_, t)| t.clone())
    };
    // A file read before is read on from where it was, whatever it was
    // read for: its old lines are never new again.
    let known = |t: Tracked| {
        prev.into_iter()
            .flat_map(|p| p.call_output.iter().chain(&p.shells))
            .find(|(_, k)| k.path == t.path)
            .map_or(t, |(_, k)| k.clone())
    };
    let call_output = open_call
        .as_ref()
        .filter(|c| c.tool == SHELL_TOOL)
        .and_then(|c| {
            let t = call_output_of(c, &claims, &folder, &shell_paths, held(&c.id))?;
            let t = known(t);
            Some((c.id.clone(), t))
        });
    let shells: Vec<Output> = shells
        .into_iter()
        .filter_map(|(id, path)| {
            let t = held(id).or_else(|| first_read(&folder, &path).map(known))?;
            Some((id.clone(), t))
        })
        .collect();
    let read = |(id, t): Output| {
        let (t, new) = read_on(t, redactor);
        ((id.clone(), t), (id, new))
    };
    let (call_output, call_new) = call_output.map(read).unzip();
    let (shells, shells_new): (Vec<Output>, Vec<_>) = shells.into_iter().map(read).unzip();
    Files {
        records: seen,
        followed,
        open_call,
        claims,
        folder: Some(folder),
        call_output,
        shells,
        new: call_new.into_iter().chain(shells_new).collect(),
    }
}

/// How long a process ran, `secs` as `ps` said it: unknown when that is
/// more than a time can say.
fn ran_for(secs: u64) -> String {
    i64::try_from(secs)
        .ok()
        .and_then(chrono::Duration::try_seconds)
        .map_or_else(|| "unknown".to_string(), sight::lasted)
}

/// `secs` as `ps` says CPU time: "0:03", "2:05:03".
fn clock(secs: u64) -> String {
    match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        h => format!("{h}:{:02}:{:02}", secs / 60 % 60, secs % 60),
    }
}

/// A process tree's rows: the reading's own chain from the root first,
/// then the longest running, at most [`TREE_ROWS`].
fn rows_of(s: &Sample, redactor: Option<&dyn Redactor>) -> (Vec<ProcessRow>, usize) {
    let by_pid: HashMap<u32, &Stat> = s.tree.iter().map(|p| (p.proc.pid, p)).collect();
    let up = |pid: u32| {
        std::iter::successors(by_pid.get(&pid).copied(), |p| {
            by_pid.get(&p.proc.ppid).copied()
        })
        .take(64)
    };
    let mut chain: Vec<&Stat> = s
        .reading
        .pid
        .map(|pid| up(pid).collect())
        .unwrap_or_default();
    chain.reverse();
    let chained: HashSet<u32> = chain.iter().map(|p| p.proc.pid).collect();
    let mut rest: Vec<&Stat> = s
        .tree
        .iter()
        .filter(|p| !chained.contains(&p.proc.pid))
        .collect();
    rest.sort_by_key(|p| std::cmp::Reverse(p.elapsed_secs));
    let all: Vec<&Stat> = chain.into_iter().chain(rest).collect();
    let more = all.len().saturating_sub(TREE_ROWS);
    let rows = all
        .into_iter()
        .take(TREE_ROWS)
        .map(|p| ProcessRow {
            pid: p.proc.pid,
            ppid: p.proc.ppid,
            depth: up(p.proc.pid).count().saturating_sub(1),
            program: p.proc.program().unwrap_or_default(),
            args: redactor.map(|r| crate::crew::clip(&r.stored(&p.proc.args).text, ARGS_MAX)),
            state: format!("{}{}", p.state, if p.foreground { "+" } else { "" }),
            ran: ran_for(p.elapsed_secs),
            cpu: clock(p.cpu_secs),
            cpu_growing: s.cpu_growing.contains(&p.proc.pid),
            rss: format!("{} MB", p.rss_kb / 1024),
        })
        .collect();
    (rows, more)
}

impl Desk {
    /// The sampler's options.
    pub fn sight_options(&self) -> &SightOptions {
        &self.0.opts.sight
    }

    /// [`SightOptions::shell_unseen`].
    pub(super) fn shell_unseen(&self) -> chrono::Duration {
        chrono::Duration::from_std(self.0.opts.sight.shell_unseen).unwrap_or_default()
    }

    /// How many process listings the sampler has read.
    pub fn sight_reads(&self) -> u64 {
        self.0.sight.reads.load(Ordering::Relaxed)
    }

    /// What Desk last saw of `id`, when it sampled it.
    pub fn sample(&self, id: Uuid) -> Option<Sample> {
        self.0.state.lock().sight.get(&id).cloned()
    }

    /// What Desk saw of `id`, sampled again first when the last sample is
    /// older than [`SightOptions::fresh`] and a pass would sample it.
    pub async fn sample_fresh(&self, id: Uuid) -> Option<Sample> {
        let stale = || {
            self.sample(id).is_none_or(|s| {
                (Utc::now() - s.at).to_std().unwrap_or_default() >= self.0.opts.sight.fresh
            })
        };
        if stale() && self.sight_samples(id) {
            let _pass = self.0.sight.pass.lock().await;
            if stale() {
                self.sight_pass_held().await;
            }
        }
        self.sample(id)
    }

    /// The process a session's work runs under on this computer: its own
    /// process, an adopted one's, or the shell of the Desk terminal it was
    /// typed in. None when Desk knows of none.
    pub fn process_root(&self, id: Uuid) -> Option<u32> {
        let st = self.0.state.lock();
        let r = st.records.get(&id)?;
        Self::root_in(&st, r)
    }

    fn root_in(st: &super::State, r: &SessionRecord) -> Option<u32> {
        match st.live.get(&r.id) {
            Some(l) => Self::root_of(l, r.engine).or_else(|| l.terminal.and(l.pty.pid())),
            None => r.external_pid.and_then(|p| u32::try_from(p).ok()),
        }
    }

    /// Whether a pass samples `r`: working, or waiting on its own
    /// background work, and running here.
    fn sampled_by_pass(st: &super::State, r: &SessionRecord) -> bool {
        let background = st
            .live
            .get(&r.id)
            .is_some_and(|l| l.background.view().is_some());
        let working = matches!(
            r.state,
            SessionState::Starting | SessionState::Working | SessionState::Blocked
        );
        (background || working) && Self::root_in(st, r).is_some()
    }

    /// Whether a pass samples `id` now.
    fn sight_samples(&self, id: Uuid) -> bool {
        let st = self.0.state.lock();
        st.records
            .get(&id)
            .is_some_and(|r| Self::sampled_by_pass(&st, r))
    }

    /// The sessions a pass samples.
    fn sight_due(&self) -> Vec<Due> {
        let st = self.0.state.lock();
        st.records
            .values()
            .filter(|r| Self::sampled_by_pass(&st, r))
            .filter_map(|r| {
                let live = st.live.get(&r.id);
                Some(Due {
                    id: r.id,
                    record: r.clone(),
                    root: Self::root_in(&st, r)?,
                    baseline: live.and_then(|l| l.baseline.clone()),
                    shells: live
                        .map(|l| l.background.shells().map(str::to_string).collect())
                        .unwrap_or_default(),
                    prev: st.sight.get(&r.id).cloned(),
                })
            })
            .collect()
    }

    /// Samples every session working or waiting on background work, with
    /// one process listing for all of them and for their background look.
    /// Reads nothing when there are none.
    pub async fn sight_pass(&self) {
        let _pass = self.0.sight.pass.lock().await;
        self.sight_pass_held().await;
    }

    /// [`Self::sight_pass`], its lock held.
    async fn sight_pass_held(&self) {
        let due = self.sight_due();
        let live: Vec<Uuid> = self.0.state.lock().live.keys().copied().collect();
        let background = self.background_due(&live);
        if due.is_empty() && background.is_empty() {
            self.sight_keep(HashMap::new());
            return;
        }
        let listed = Utc::now();
        let table = procs::stats().await;
        self.0.sight.reads.fetch_add(1, Ordering::Relaxed);
        if let Some(table) = &table {
            self.background_looked(background, table);
        }
        let mut samples = HashMap::new();
        for d in due {
            let sample = self
                .sampled(d.prev.as_ref(), &d, table.as_deref().map(|t| (t, listed)))
                .await;
            samples.insert(d.id, sample);
        }
        self.shells_ended(&samples);
        self.sight_keep(samples);
    }

    /// Ends each background shell whose own output says it ended.
    fn shells_ended(&self, samples: &HashMap<Uuid, Sample>) {
        samples.iter().for_each(|(id, s)| {
            let ended: Vec<&str> = s
                .shells
                .iter()
                .filter(|(_, t)| t.over)
                .map(|(shell, _)| shell.as_str())
                .collect();
            if !ended.is_empty() {
                self.change_unseen(*id, |st| {
                    if let Some(l) = st.live.get_mut(id) {
                        let now = Utc::now();
                        l.background = ended
                            .iter()
                            .fold(std::mem::take(&mut l.background), |b, shell| {
                                b.ended(shell, now)
                            });
                    }
                });
            }
        });
    }

    /// Keeps `samples`, drops those of sessions no longer sampled, and
    /// tells every Desk watching of a wait the overview now says or no
    /// longer does.
    fn sight_keep(&self, samples: HashMap<Uuid, Sample>) {
        let changed: Vec<Uuid> = {
            let mut st = self.0.state.lock();
            let old = std::mem::replace(&mut st.sight, samples);
            let ids: HashSet<Uuid> = old.keys().chain(st.sight.keys()).copied().collect();
            ids.into_iter()
                .filter(|id| {
                    old.get(id).and_then(|s| s.waits.as_ref())
                        != st.sight.get(id).and_then(|s| s.waits.as_ref())
                })
                .collect()
        };
        changed.into_iter().for_each(|id| self.publish(id));
    }

    /// One session's sample now, from `table` (its listing begun when it
    /// says) and its files, after `prev`.
    async fn sampled(
        &self,
        prev: Option<&Sample>,
        d: &Due,
        table: Option<(&[Stat], DateTime<Utc>)>,
    ) -> Sample {
        let now = Utc::now();
        let redactor = self.0.ledger.redactor.clone();
        let tree: Vec<Stat> = table
            .map(|(all, _)| {
                sight_procs::work(all, d.root, d.record.engine, d.baseline.as_ref())
                    .into_iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        // When its own process, first in its tree, started.
        let began = table.zip(tree.first()).and_then(|((_, listed), root)| {
            let ran = i64::try_from(root.elapsed_secs).ok()?;
            listed.checked_sub_signed(chrono::Duration::try_seconds(ran)?)
        });
        let mut files = {
            let desk = self.clone();
            let record = d.record.clone();
            let shells = d.shells.clone();
            let before = prev.cloned();
            let task_root = self.0.opts.sight.task_root.clone();
            let redactor = redactor.clone();
            tokio::task::spawn_blocking(move || {
                let records = desk.records_of(&record);
                let tasks = match (record.engine, records.first(), &record.cli_session_id) {
                    (Engine::Claude, Some(t), Some(cli)) => tasks_folder(&task_root, t, cli),
                    _ => None,
                };
                read_files(
                    &records,
                    record.engine,
                    tasks,
                    &shells,
                    before.as_ref(),
                    redactor.as_deref(),
                    began,
                )
            })
            .await
            .unwrap_or_else(|_| Files::kept(prev))
        };
        let paths: Vec<PathBuf> = files.records.iter().map(|(p, ..)| p.clone()).collect();
        let kept_out = self.kept_out(&d.record, &paths, false).await.is_err();
        let refs: Vec<&Stat> = tree.iter().collect();
        let growing: HashSet<u32> = prev
            .map(|p| {
                refs.iter()
                    .filter(|s| sight_procs::active(&p.runs, std::slice::from_ref(*s)))
                    .map(|s| s.proc.pid)
                    .collect()
            })
            .unwrap_or_default();
        let active_at = match prev {
            Some(p) if !sight_procs::work_active(&p.runs, &refs) => p.active_at,
            _ => now,
        };
        let last_write = files.records.iter().map(|(_, _, t)| to_utc(*t)).max();
        let grew_at = match prev {
            Some(p) if p.records == files.records => p.grew_at,
            Some(_) => now,
            None => last_write.unwrap_or(now),
        };
        let born: Vec<(&str, DateTime<Utc>)> = files
            .shells
            .iter()
            .filter_map(|(id, t)| Some((id.as_str(), t.born?)))
            .collect();
        let listed = table.map_or(now, |(_, at)| at);
        let call_born = files.call_output.as_ref().and_then(|(_, t)| t.born);
        let ended: Vec<&str> = files
            .shells
            .iter()
            .filter(|(_, t)| t.ended)
            .map(|(id, _)| id.as_str())
            .collect();
        let placed = sight_procs::placed(
            &refs,
            files.open_call.as_ref(),
            call_born,
            &born,
            &ended,
            listed,
        );
        mark_over(
            files.call_output.iter_mut().chain(&mut files.shells),
            &placed,
        );
        let busy = |id: &str| {
            prev.zip(placed.get(id)).is_some_and(|(p, head)| {
                sight_procs::active(&p.runs, &sight_procs::subtree(&refs, head))
            })
        };
        let said: Vec<Said> = files
            .new
            .iter()
            .filter_map(|(id, new)| {
                let held = prev.and_then(|p| p.said.iter().find(|s| s.call == *id));
                sight_procs::said_after(held.cloned(), id, new, now, busy(id))
            })
            .collect();
        let reading = sight_procs::classify(&Evidence {
            tree: &refs,
            open_call: files.open_call.as_ref(),
            said: &said,
            placed: &placed,
            active_at,
            now,
            poll: chrono::Duration::from_std(self.0.opts.sight.poll).unwrap_or_default(),
        });
        fn same(r: &Reading) -> (&Kind, &str, Option<u32>, Option<&str>) {
            (&r.kind, &r.words, r.pid, r.call.as_deref())
        }
        let reading = match prev {
            Some(p) if same(&p.reading) == same(&reading) => Reading {
                since: p.reading.since.min(reading.since),
                ..reading
            },
            _ => reading,
        };
        let output = match kept_out {
            true => Vec::new(),
            false => {
                let screen = self
                    .terminal_text(d.id, SCREEN_CHARS)
                    .map(|t| redacted_lines(&t, redactor.as_deref()))
                    .unwrap_or_default();
                let call = files.call_output.iter().flat_map(|(_, t)| &t.lines);
                let shells = files.shells.iter().flat_map(|(_, t)| &t.lines);
                screen
                    .into_iter()
                    .chain(call.chain(shells).cloned())
                    .collect()
            }
        };
        let output_at = match prev {
            Some(p)
                if lengths(p.call_output.as_ref(), &p.shells)
                    == lengths(files.call_output.as_ref(), &files.shells) =>
            {
                p.output_at
            }
            _ => now,
        };
        let found = files
            .shells
            .iter()
            .map(|(id, _)| id)
            .filter(|id| placed.contains_key(*id))
            .cloned()
            .collect();
        let open_call = files.open_call.map(|c| match kept_out {
            true => OpenCall {
                input: String::new(),
                ..c
            },
            false => c,
        });
        Sample {
            at: now,
            first_at: prev.map_or(now, |p| p.first_at),
            listed: table.is_some(),
            root: d.root,
            waits: waits_of(&reading, now, self.0.opts.sight.shown_after),
            runs: sight_procs::runs(&refs),
            cpu_growing: growing,
            active_at,
            record_count: files.records.len(),
            records: files.records,
            followed: files.followed,
            grew_at,
            open_call,
            claims: files.claims,
            folder: files.folder,
            call_output: files.call_output,
            shells: files.shells,
            found,
            said,
            output,
            output_at,
            reading,
            tree,
        }
    }

    /// What runs under `id` now, its reading first: sampled again when the
    /// last sample is stale.
    pub async fn process_tree(&self, id: Uuid) -> Processes {
        if self.process_root(id).is_none() {
            return Processes::NotRunning;
        }
        let Some(s) = self.sample_fresh(id).await else {
            return Processes::NotRunning;
        };
        if !s.listed {
            return Processes::Unlisted;
        }
        let Some(root) = s.tree.first().map(|p| p.proc.pid) else {
            return Processes::NotRunning;
        };
        let redactor = self.0.ledger.redactor.clone();
        let (rows, more) = rows_of(&s, redactor.as_deref());
        Processes::Tree(ProcessTree {
            root,
            reading: s.reading.clone(),
            rows,
            more,
            as_of: s.at,
        })
    }

    /// What Desk sees inside `v` from its last sample, reading nothing:
    /// its folder and stall are for the caller to add.
    pub fn glance(&self, v: &crate::model::SessionView) -> Glance {
        let s = self.sample(v.id);
        let s = s.as_ref();
        let now = Utc::now();
        let o = &self.0.opts.sight;
        let lasted =
            |from: DateTime<Utc>, to: DateTime<Utc>| (to - from).to_std().unwrap_or_default();
        Glance {
            reading: s.map_or_else(|| Reading::quiet(now), |s| s.reading.clone()),
            open_call: s.and_then(|s| s.open_call.clone()),
            transcript: s.filter(|s| s.record_count > 0).map(|s| Growth {
                grew_at: s.grew_at,
                records: s.record_count,
            }),
            cpu_active_at: s.filter(|s| s.listed).map(|s| s.active_at),
            output_at: s.filter(|s| !s.output.is_empty()).map(|s| s.output_at),
            output: s.and_then(|s| s.output.last().cloned()),
            background: v.waiting_on(),
            settled: s.is_some_and(|s| lasted(s.first_at, s.at) >= o.settled),
            since: v.updated_at,
            as_of: s.map(|s| s.at),
            aged: s.is_some_and(|s| lasted(s.at, now) >= o.fresh),
            workspace: None,
            stall: None,
        }
    }

    /// `text` with its secrets hidden; none where they can't be.
    pub fn redact(&self, text: &str) -> Option<String> {
        self.0
            .ledger
            .redactor
            .as_ref()
            .map(|r| r.stored(text).text.into_owned())
    }

    /// A session's sampled wait, for [`Self::view_of`].
    pub(super) fn waits_in(st: &super::State, id: Uuid) -> Option<WaitsView> {
        st.sight.get(&id).and_then(|s| s.waits.clone())
    }
}

/// What the boss asks of a session's transcript: a page (before the cursor
/// a page gave), a search, one call's output, or a sub-agent's record.
#[derive(Debug, Clone, Default)]
pub struct TranscriptAsk {
    pub query: Option<String>,
    pub before: Option<String>,
    pub step: Option<String>,
    pub record: Option<String>,
}

/// One of a session's records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordInfo {
    pub name: String,
    pub bytes: u64,
    pub last_write: Option<DateTime<Utc>>,
}

/// What a transcript read gives.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Transcript {
    pub records: Vec<RecordInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exchanges: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hits: Option<Vec<Hit>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<Call>,
    pub before: Option<String>,
    pub open_call: Option<OpenCall>,
}

/// A record file, read by range.
struct FileRanges {
    file: std::cell::RefCell<std::fs::File>,
    len: u64,
}

impl Ranges for FileRanges {
    fn size(&self) -> u64 {
        self.len
    }

    fn read_at(&self, at: u64, len: u64) -> std::io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = self.file.borrow_mut();
        file.seek(SeekFrom::Start(at))?;
        let mut buf = Vec::new();
        (&mut *file).take(len).read_to_end(&mut buf)?;
        Ok(buf)
    }
}

/// What tells one file from another that took its place: its device and
/// inode, else a hash of its start.
fn file_id(file: &mut std::fs::File) -> std::io::Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok(format!("{}-{}", meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        use sha2::Digest;
        use std::io::{Read, Seek, SeekFrom};
        let mut head = Vec::new();
        file.seek(SeekFrom::Start(0))?;
        (&mut *file).take(4096).read_to_end(&mut head)?;
        Ok(hex::encode(&sha2::Sha256::digest(&head)[..12]))
    }
}

/// `path`, when it is a plain file inside `root` (canonical) and no link.
fn own_record(root: &Path, path: &Path) -> Option<PathBuf> {
    let plain = std::fs::symlink_metadata(path).ok()?.file_type().is_file();
    let real = path.canonicalize().ok()?;
    (plain && real.starts_with(root)).then_some(real)
}

/// A session's record's name: `main` for its own, a sub-agent's file stem.
fn record_name(i: usize, path: &Path) -> String {
    match i {
        0 => "main".into(),
        _ => path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

/// Why a session's conversation can't be read, as the person is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unshown {
    #[error("There's no such session.")]
    NoSession,
    #[error("That's an agent's own work: read it in the agent's conversation.")]
    AgentTurn,
    #[error("{}'s conversations can't be read here yet.", .0.title())]
    NoTranscript(Engine),
    #[error("Desk can't hide secrets on this computer, so it shows no conversations.")]
    NoRedactor,
    #[error("The conversation changed since that page: read it from its newest again.")]
    Replaced,
    #[error("Its engine no longer has this conversation.")]
    Gone,
    #[error("Desk is reading other conversations: try again in a moment.")]
    Busy,
    #[error("The conversation couldn't be read.")]
    Unread,
}

/// As a boss is told.
impl From<Unshown> for String {
    fn from(why: Unshown) -> Self {
        match why {
            Unshown::AgentTurn => AGENT_TURN.into(),
            Unshown::NoTranscript(engine) => {
                format!("{} keeps no transcript Desk can read.", engine.title())
            }
            Unshown::NoRedactor => NO_REDACTOR.into(),
            Unshown::Replaced => REPLACED.into(),
            Unshown::Gone | Unshown::Unread => UNREAD.into(),
            Unshown::NoSession | Unshown::Busy => why.to_string(),
        }
    }
}

/// A session's own transcript.
struct Own {
    r: SessionRecord,
    records: Vec<PathBuf>,
    /// The folder its engine keeps transcripts in.
    root: Option<PathBuf>,
    redactor: Arc<dyn Redactor>,
}

/// A record opened to be read back from `end`, and what tells it from a
/// file that took its place.
struct Opened {
    id: String,
    end: u64,
    ranges: FileRanges,
}

impl Own {
    /// Its record at `path`, to be read back from `before`, else its end.
    fn open(&self, path: &Path, before: Option<&str>) -> Result<Opened, Unshown> {
        let unread = |e: std::io::Error| unread(self.r.id, &e);
        std::fs::symlink_metadata(path).map_err(unread)?;
        let path = self
            .root
            .as_deref()
            .and_then(|root| own_record(root, path))
            .ok_or_else(|| {
                tracing::warn!(session = %self.r.id, "a session's transcript isn't a plain file in its engine's folder");
                Unshown::Unread
            })?;
        let mut file = std::fs::File::open(path).map_err(unread)?;
        let id = file_id(&mut file).map_err(unread)?;
        let len = file.metadata().map_err(unread)?.len();
        let end = match before {
            None => len,
            Some(c) => transcript::read_cursor(c)
                .filter(|(of, at)| *of == id && *at <= len)
                .map(|(_, at)| at)
                .ok_or(Unshown::Replaced)?,
        };
        Ok(Opened {
            id,
            end,
            ranges: FileRanges {
                file: std::cell::RefCell::new(file),
                len,
            },
        })
    }
}

/// Why session `id`'s transcript wasn't read, its error's kind alone logged.
fn unread(id: Uuid, e: &std::io::Error) -> Unshown {
    if e.kind() == std::io::ErrorKind::NotFound {
        return Unshown::Gone;
    }
    tracing::warn!(session = %id, kind = ?e.kind(), "a session's transcript couldn't be read");
    Unshown::Unread
}

fn scan_budget() -> Budget {
    Budget {
        bytes: transcript::SCAN_BYTES,
        until: Some(std::time::Instant::now() + SCAN_FOR),
    }
}

/// What `ask` reads of `record`, an `engine` one.
fn read_transcript(
    record: &Opened,
    engine: Engine,
    ask: &TranscriptAsk,
    redactor: &dyn Redactor,
) -> Result<Transcript, String> {
    let (r, end, budget) = (&record.ranges, record.end, scan_budget());
    let unread = |_| UNREAD.to_string();
    let cursor = |at: Option<u64>| at.map(|at| transcript::cursor(&record.id, at));
    let empty = Transcript {
        records: Vec::new(),
        exchanges: Vec::new(),
        hits: None,
        step: None,
        before: None,
        open_call: None,
    };
    match (&ask.step, &ask.query) {
        (Some(step), _) => transcript::step(r, engine, end, redactor, step, budget)
            .map_err(unread)?
            .map(|call| Transcript {
                step: Some(call),
                ..empty
            })
            .ok_or_else(|| STEP_UNSEEN.to_string()),
        (None, Some(query)) => {
            let found =
                transcript::search(r, engine, end, redactor, query, budget).map_err(unread)?;
            Ok(Transcript {
                hits: Some(found.hits),
                before: cursor(found.before),
                ..empty
            })
        }
        (None, None) => {
            let page = transcript::page(r, engine, end, redactor, budget).map_err(unread)?;
            Ok(Transcript {
                exchanges: page.exchanges,
                before: cursor(page.before),
                ..empty
            })
        }
    }
}

async fn blocking<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, Unshown> + Send + 'static,
) -> Result<T, Unshown> {
    tokio::task::spawn_blocking(read)
        .await
        .unwrap_or(Err(Unshown::Unread))
}

impl Desk {
    /// A page of `id`'s own transcript, newest first, a search of it, or
    /// one call's output, as `ask` says: read only where the person lets
    /// Desk read it and secrets can be hidden. Why not, in a sentence.
    pub async fn transcript_page(
        &self,
        id: Uuid,
        ask: TranscriptAsk,
    ) -> Result<Transcript, String> {
        let own = self.own_transcript(id).await?;
        let records = &own.records;
        self.readable(&own.r, records).await?;
        let path = match ask.record.as_deref() {
            None | Some("main") => records[0].clone(),
            Some(name) => records
                .iter()
                .enumerate()
                .skip(1)
                .find(|(i, p)| record_name(*i, p) == name)
                .map(|(_, p)| p.clone())
                .ok_or_else(|| NO_SUCH_RECORD.to_string())?,
        };
        let open_call = self.sample(id).and_then(|s| s.open_call);
        tokio::task::spawn_blocking(move || {
            let record = own.open(&path, ask.before.as_deref())?;
            let infos = own
                .records
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let meta = std::fs::metadata(p).ok();
                    RecordInfo {
                        name: record_name(i, p),
                        bytes: meta.as_ref().map_or(0, std::fs::Metadata::len),
                        last_write: meta.and_then(|m| m.modified().ok()).map(to_utc),
                    }
                })
                .collect();
            read_transcript(&record, own.r.engine, &ask, own.redactor.as_ref()).map(|t| {
                Transcript {
                    records: infos,
                    open_call,
                    ..t
                }
            })
        })
        .await
        .unwrap_or_else(|_| Err(UNREAD.into()))
    }

    /// A page of what was said in session `id`, live or closed, for the
    /// person themselves: before the cursor `before`, else the newest. What
    /// Desk may remember of it doesn't matter here, and nothing is kept of
    /// the read. One that has said nothing yet is empty.
    pub async fn session_messages(
        &self,
        id: Uuid,
        before: Option<String>,
        limit: usize,
    ) -> Result<Messages, Unshown> {
        if self.0.state.lock().forgotten.contains(&id) {
            return Err(Unshown::NoSession);
        }
        let own = match self.own_transcript(id).await {
            Err(Unshown::NoTranscript(Engine::Claude | Engine::Codex)) => {
                return match before.is_none() && self.said_nothing(id).await {
                    true => Ok(Messages::default()),
                    false => Err(Unshown::Gone),
                }
            }
            own => own?,
        };
        let turn = self
            .0
            .sight
            .readers
            .turn(crate::phone::speaker())
            .await
            .ok_or(Unshown::Busy)?;
        // Who gave its prompts is read once its end is known, so no line is
        // read that Desk hadn't kept the giver of.
        let (own, record, turn) = blocking(move || {
            let record = own.open(&own.records[0], before.as_deref())?;
            Ok((own, record, turn))
        })
        .await?;
        let givers = self.0.store.givers(id).await.map_err(|e| {
            tracing::warn!(session = %id, error = format!("{e:#}"), "couldn't read who gave a session's prompts");
            Unshown::Unread
        })?;
        blocking(move || {
            let _turn = turn;
            let (r, engine) = (&record.ranges, own.r.engine);
            let budget = scan_budget();
            let (first, budget) = match givers.starter {
                Some(_) => {
                    let half = budget.half();
                    let first = transcript::first_prompt(r, engine, half);
                    (first.map_err(|e| unread(id, &e))?, half)
                }
                None => (None, budget),
            };
            transcript::messages(
                r,
                engine,
                &record.id,
                record.end,
                limit,
                &Givers { first, ..givers },
                own.redactor.as_ref(),
                budget,
            )
            .map_err(|e| unread(id, &e))
        })
        .await
    }

    /// Whether `id`, which has no transcript, never had one to lose: it was
    /// never asked anything, or its first prompt is still on its way.
    async fn said_nothing(&self, id: Uuid) -> bool {
        let live = self.0.state.lock().live.contains_key(&id);
        self.session_record(id)
            .await
            .is_some_and(|r| r.last_reply.is_none() && (live || r.last_prompt.is_none()))
    }

    /// `id`'s own transcript, where secrets can be hidden.
    async fn own_transcript(&self, id: Uuid) -> Result<Own, Unshown> {
        let r = self.session_record(id).await.ok_or(Unshown::NoSession)?;
        if self.0.opts.hub_internal.holds(Path::new(&r.cwd))
            || crate::ledger::agent_turn(&r.cwd, &r.name)
        {
            return Err(Unshown::AgentTurn);
        }
        let records = self.records_blocking(&r).await;
        if records.is_empty() {
            return Err(Unshown::NoTranscript(r.engine));
        }
        let redactor = self.0.ledger.redactor.clone().ok_or(Unshown::NoRedactor)?;
        let root = self
            .0
            .env
            .get("HOME")
            .and_then(|h| super::lifecycle::transcript_root(Path::new(h), r.engine))
            .and_then(|root| root.canonicalize().ok());
        Ok(Own {
            r,
            records,
            root,
            redactor,
        })
    }

    /// `r`'s records, read off the runtime.
    async fn records_blocking(&self, r: &SessionRecord) -> Vec<PathBuf> {
        let desk = self.clone();
        let r = r.clone();
        tokio::task::spawn_blocking(move || desk.records_of(&r))
            .await
            .unwrap_or_default()
    }

    /// Whether the person lets Desk read `r`'s conversation, its records
    /// `records`; why not, in a sentence.
    async fn readable(&self, r: &SessionRecord, records: &[PathBuf]) -> Result<(), String> {
        self.kept_out(r, records, false)
            .await
            .map_err(|why| match why {
                Why::Skip(_) => KEPT_OUT.to_string(),
                Why::Hold(_) => UNCHECKED.to_string(),
            })
    }

    /// `id`'s own lines in Desk's logs around its turn, with `query` in
    /// them when asked, read only where the person lets Desk read its
    /// conversation; why not, in a sentence.
    pub async fn session_logs(&self, id: Uuid, query: Option<String>) -> Result<Logs, String> {
        let Some(dir) = self.0.opts.sight.logs.clone() else {
            return Err(NO_LOGS.into());
        };
        let Some(redactor) = self.0.ledger.redactor.clone() else {
            return Err(LOGS_NO_REDACTOR.into());
        };
        let r = self
            .session_record(id)
            .await
            .ok_or_else(|| "There's no such session.".to_string())?;
        let records = self.records_blocking(&r).await;
        self.readable(&r, &records).await?;
        let now = Utc::now();
        let start = self.state_since(id).unwrap_or(r.updated_at);
        let from = (start - LOGS_BEFORE).max(now - LOGS_MOST);
        tokio::task::spawn_blocking(move || {
            let own = r.id.to_string();
            let names: Vec<&str> = std::iter::once(own.as_str())
                .chain(r.cli_session_id.as_deref())
                .collect();
            let ask = logs::Ask {
                names: &names,
                from,
                to: now,
                query: query.as_deref(),
            };
            let lines = logs::FILES
                .iter()
                .filter_map(|f| {
                    let path = dir.join(f);
                    let plain = std::fs::symlink_metadata(&path).ok()?.file_type().is_file();
                    let text = plain
                        .then(|| crate::transcript::tail_of(&path, logs::TAIL).ok())
                        .flatten()?;
                    Some(logs::lines_of(f, &text, &ask, Some(redactor.as_ref())))
                })
                .flatten()
                .collect();
            logs::picked(lines, &ask)
        })
        .await
        .map_err(|_| "Desk's logs couldn't be read.".to_string())
    }
}

#[cfg(test)]
pub(super) fn redactor_for_tests() -> std::sync::Arc<dyn Redactor> {
    struct Hides;
    impl Redactor for Hides {
        fn stored<'a>(&self, text: &'a str) -> crate::memory::Redacted<'a> {
            match text.contains("SECRET-") {
                true => crate::memory::Redacted {
                    text: std::borrow::Cow::Owned(
                        text.split_whitespace()
                            .map(|w| match w.contains("SECRET-") {
                                true => "[secret]",
                                false => w,
                            })
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    count: 1,
                },
                false => crate::memory::Redacted {
                    text: std::borrow::Cow::Borrowed(text),
                    count: 0,
                },
            }
        }
    }
    std::sync::Arc::new(Hides)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `path` as a file not yet read.
    fn unread(path: &Path) -> Tracked {
        Tracked::from(path.to_path_buf(), Some(SystemTime::now()), 0)
    }

    #[tokio::test]
    async fn a_phone_reads_a_few_conversations_at_once_and_leaves_turns_for_others() {
        use futures::FutureExt;
        let readers = Readers::default();
        let turn = |phone| readers.turn(Some(phone)).now_or_never().flatten();
        let (mine, theirs) = (Uuid::new_v4(), Uuid::new_v4());
        let mut held: Vec<_> = (0..READ_AT_ONCE_EACH)
            .map(|_| turn(mine).unwrap())
            .collect();
        assert!(turn(mine).is_none(), "it waits");
        assert!(turn(theirs).is_some());
        held.pop();
        held.push(turn(mine).unwrap());

        while held.len() < READ_AT_ONCE {
            held.push(turn(Uuid::new_v4()).unwrap());
        }
        assert!(turn(theirs).is_none(), "the hub is full");
        held.clear();
        assert!(turn(theirs).is_some());
    }

    #[test]
    fn output_lines_are_redacted_and_none_are_kept_without_a_redactor() {
        let r = redactor_for_tests();
        let text = "one\n\n  \nkey SECRET-abc here\nthree";
        assert_eq!(
            redacted_lines(text, Some(r.as_ref())),
            ["one", "key [secret] here", "three"]
        );
        assert!(redacted_lines(text, None).is_empty());
        let many: String = (0..30).map(|n| format!("line {n}\n")).collect();
        let kept = redacted_lines(&many, Some(r.as_ref()));
        assert_eq!(kept.len(), OUTPUT_LINES);
        assert_eq!(kept.last().map(String::as_str), Some("line 29"));
    }

    #[test]
    fn cpu_time_is_said_as_ps_says_it() {
        assert_eq!(clock(3), "0:03");
        assert_eq!(clock(125), "2:05");
        assert_eq!(clock(7503), "2:05:03");
    }

    #[test]
    fn a_task_folder_is_only_a_real_one_inside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("claude-1");
        let tasks = root.join("-h-p").join("cli-1").join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let transcript = Path::new("/h/.claude/projects/-h-p/cli-1.jsonl");
        assert_eq!(
            tasks_folder(&root, transcript, "cli-1"),
            Some(tasks.canonicalize().unwrap())
        );
        assert_eq!(tasks_folder(&root, transcript, "cli-2"), None);
        let outside = dir.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(root.join("-h-q").join("cli-1")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("-h-q").join("cli-1").join("tasks"))
            .unwrap();
        let linked = Path::new("/h/.claude/projects/-h-q/cli-1.jsonl");
        assert_eq!(tasks_folder(&root, linked, "cli-1"), None);
    }

    #[test]
    fn a_task_folder_is_listed_again_only_when_it_changed_and_never_follows_links() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("b-old.output");
        std::fs::write(&old, "all 3 build slots are busy\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        let transcript = dir.path().join("agent.jsonl");
        std::fs::write(&transcript, "waiting for a review\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&transcript, dir.path().join("a-agent.output")).unwrap();
        let first = listed(dir.path(), None).unwrap();
        let born: Vec<&PathBuf> = first.born.iter().map(|(p, _)| p).collect();
        assert_eq!(
            born,
            [&old],
            "a sub-agent's linked transcript is never read"
        );
        let again = listed(dir.path(), Some(&first)).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(
            first_read(&first, &old).unwrap().read_to,
            27,
            "what was there before Desk looked is read from its end"
        );
        std::thread::sleep(Duration::from_millis(20));
        let new = dir.path().join("b-new.output");
        std::fs::write(&new, "all 3 build slots are busy\n").unwrap();
        let next = listed(dir.path(), Some(&first)).unwrap();
        assert_eq!(next.first, first.first);
        assert_eq!(first_read(&next, &new).unwrap().read_to, 0, "made since");
        assert_eq!(next.born.len(), 2);
        assert!(next.names.len() == 5 && next.born.iter().any(|(p, _)| *p == new));
    }

    fn append_to(path: &Path, text: &str) {
        let mut f = std::fs::File::options().append(true).open(path).unwrap();
        std::io::Write::write_all(&mut f, text.as_bytes()).unwrap();
    }

    #[test]
    fn a_task_file_is_read_on_from_where_it_was_left_in_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b1.output");
        std::fs::write(&path, "one\nkey SECRET-abc\npart").unwrap();
        let r = redactor_for_tests();
        let (t, new) = read_on(unread(&path), Some(r.as_ref()));
        assert_eq!(new, ["one", "key [secret]"]);
        assert_eq!((t.read_to, t.len), (19, 23));
        append_to(&path, "ial\rwaiting for one\n");
        let (t, new) = read_on(t, Some(r.as_ref()));
        assert_eq!(new, ["partial", "waiting for one"]);
        assert_eq!(
            t.lines,
            ["one", "key [secret]", "partial", "waiting for one"]
        );
        let (t, new) = read_on(t, Some(r.as_ref()));
        assert!(new.is_empty(), "nothing new since");
        std::fs::write(&path, "again\n").unwrap();
        let (t, new) = read_on(t, Some(r.as_ref()));
        assert_eq!((new, t.read_to), (vec!["again".to_string()], 6));
        assert!(!t.ended);
        append_to(&path, "done\n\n[exited with code 0]\n");
        let (t, _) = read_on(t, Some(r.as_ref()));
        assert!(t.ended, "Claude Code's last line says its command ended");
        let (t, new) = read_on(t, Some(r.as_ref()));
        assert!(t.ended && new.is_empty(), "and it stays ended");
        let (bare, lines) = read_on(unread(&path), None);
        assert!(lines.is_empty(), "nothing is read without a redactor");
        assert!(bare.ended, "but its end is");
        std::fs::write(&path, "[killed]\n").unwrap();
        assert!(read_on(unread(&path), None).0.ended);
        std::fs::write(&path, "echo [exited with code 0] means done\n").unwrap();
        assert!(!read_on(unread(&path), None).0.ended);
        let big = dir.path().join("b2.output");
        let text = format!("{}\nlast\n", "x".repeat(TASK_TAIL as usize));
        std::fs::write(&big, text).unwrap();
        let (_, new) = read_on(unread(&big), Some(r.as_ref()));
        assert_eq!(new, ["last"], "a line cut by the tail is left out");
    }

    #[test]
    fn an_open_calls_file_is_the_first_made_since_it_started_and_no_shells() {
        let dir = tempfile::tempdir().unwrap();
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let file = |name: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, "printed before\n").unwrap();
            p
        };
        let (before, shell, own, later) = (file("b0"), file("b1"), file("b2"), file("b3"));
        let folder = TaskFolder {
            path: dir.path().to_path_buf(),
            first: at(0),
            changed: at(0),
            names: HashSet::new(),
            born: vec![
                (before, at(990)),
                (shell.clone(), at(1001)),
                (own.clone(), at(1002)),
                (later.clone(), at(1005)),
            ],
        };
        let call = OpenCall {
            id: "toolu_1".into(),
            tool: "Bash".into(),
            input: String::new(),
            since: to_utc(at(1000)),
        };
        let made_since = call_file(&call, &[], &folder, std::slice::from_ref(&shell)).unwrap();
        assert_eq!(
            (made_since.path.as_path(), made_since.read_to),
            (own.as_path(), 0)
        );
        let listed_later = TaskFolder {
            first: SystemTime::now() + Duration::from_secs(3600),
            ..folder
        };
        let old = call_file(&call, &[], &listed_later, &[shell]).unwrap();
        assert_eq!(old.read_to, 15, "a file there before is read from its end");
        let late = OpenCall {
            since: to_utc(at(1100)),
            ..call
        };
        assert!(call_file(&late, &[], &listed_later, &[]).is_none());
    }

    #[test]
    fn a_call_waiting_on_approval_has_its_own_file_not_a_sub_agents_made_since() {
        let dir = tempfile::tempdir().unwrap();
        let at = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let file = |name: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, "").unwrap();
            p
        };
        let (sub, own) = (file("s1.output"), file("f1.output"));
        let call = OpenCall {
            id: "toolu_main".into(),
            tool: "Bash".into(),
            input: String::new(),
            since: to_utc(at(1000)),
        };
        // The sub-agent's call is asked at T1, its file made with it.
        let claims = [
            ("toolu_main".to_string(), call.since),
            ("toolu_sub".to_string(), to_utc(at(1010))),
        ];
        let folder = |born: Vec<(PathBuf, SystemTime)>| TaskFolder {
            path: dir.path().to_path_buf(),
            first: at(0),
            changed: at(0),
            names: HashSet::new(),
            born,
        };
        let before_its_own = folder(vec![(sub.clone(), at(1010))]);
        assert!(
            call_file(&call, &claims, &before_its_own, &[]).is_none(),
            "none until its own is made"
        );
        assert_eq!(
            call_file(&call, &[], &before_its_own, &[]).map(|t| t.path),
            Some(sub.clone()),
            "with no call to claim it, the first made since"
        );
        let both = folder(vec![(sub, at(1010)), (own.clone(), at(1030))]);
        assert_eq!(
            call_file(&call, &claims, &both, &[]).map(|t| t.path),
            Some(own),
            "its own, made at T2"
        );
    }

    #[test]
    fn the_main_calls_and_a_sub_agents_each_have_their_own_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let at = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let record = |path: &str, side: bool, id: &str, since: u64| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let line = serde_json::json!({"type": "assistant", "isSidechain": side,
                "timestamp": to_utc(at(since)).to_rfc3339(), "message": {
                "stop_reason": "tool_use",
                "content": [{"type": "tool_use", "id": id, "name": "Bash",
                    "input": {"command": "make test"}}]}});
            std::fs::write(&path, format!("{line}\n")).unwrap();
            path
        };
        let records = [
            record("cli-1.jsonl", false, "toolu_main", 1000),
            record("cli-1/subagents/agent-1.jsonl", true, "toolu_sub", 1010),
        ];
        let output = |name: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, "").unwrap();
            p
        };
        let (main, sub) = (output("m1.output"), output("s1.output"));
        let folder = TaskFolder {
            path: dir.path().to_path_buf(),
            first: at(0),
            changed: at(0),
            names: HashSet::new(),
            born: vec![(main.clone(), at(1001)), (sub.clone(), at(1011))],
        };
        let looked = open_calls::look(&records, Engine::Claude, SHELL_TOOL, &[], None, None);
        let file_of = |id: &str| {
            let (id, since) = looked.claims.iter().find(|(held, _)| held == id)?;
            let call = OpenCall {
                id: id.clone(),
                tool: SHELL_TOOL.into(),
                input: String::new(),
                since: *since,
            };
            call_file(&call, &looked.claims, &folder, &[]).map(|t| t.path)
        };
        assert_eq!(file_of("toolu_main"), Some(main));
        assert_eq!(file_of("toolu_sub"), Some(sub));
    }

    #[test]
    fn a_call_that_waited_reads_its_own_file_not_one_a_closed_sub_agent_call_left() {
        let dir = tempfile::tempdir().unwrap();
        let at = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let path = |name: &str| dir.path().join(name);
        let (sub, own) = (path("s1.output"), path("f1.output"));
        let call = OpenCall {
            id: "toolu_main".into(),
            tool: "Bash".into(),
            input: String::new(),
            since: to_utc(at(1000)),
        };
        let folder = |born: Vec<(PathBuf, SystemTime)>| TaskFolder {
            path: dir.path().to_path_buf(),
            first: at(0),
            changed: at(0),
            names: HashSet::new(),
            born,
        };
        let main_only = [("toolu_main".to_string(), call.since)];
        // T0: it waits on the person. T1: a sub-agent's quick call opens.
        std::fs::write(&sub, "ok\n").unwrap();
        let sub_open = folder(vec![(sub.clone(), at(1010))]);
        let both = [
            main_only[0].clone(),
            ("toolu_sub".to_string(), to_utc(at(1010))),
        ];
        assert!(call_output_of(&call, &both, &sub_open, &[], None).is_none());
        // It closes, its file ended: never taken, nor kept where it was.
        std::fs::write(&sub, "ok\n[exited with code 0]\n").unwrap();
        assert!(call_output_of(&call, &main_only, &sub_open, &[], None).is_none());
        let taken = read_on(first_read(&sub_open, &sub).unwrap(), None).0;
        let mut taken = [(call.id.clone(), taken)];
        mark_over(taken.iter_mut(), &HashMap::new());
        let [(_, taken)] = taken;
        assert!(taken.over, "its shell gone with it");
        assert!(
            call_output_of(&call, &main_only, &sub_open, &[], Some(taken)).is_none(),
            "one held that is over is let go"
        );
        // T2: approved, its own shell starts and its file is made.
        let wait = "rbuild: all 3 build slots are busy; waiting for one";
        std::fs::write(&own, format!("{wait}\n")).unwrap();
        let made = folder(vec![(sub, at(1010)), (own.clone(), at(1030))]);
        let t = call_output_of(&call, &main_only, &made, &[], None).unwrap();
        assert_eq!(t.path, own, "its own file");
        let (_, new) = read_on(t, Some(redactor_for_tests().as_ref()));
        let said = sight_procs::said_after(None, &call.id, &new, to_utc(at(1031)), false);
        assert!(
            said.is_some_and(|s| s.words.contains("build slot")),
            "its wait is read"
        );
        let shell = |pid, ran| Stat {
            proc: procs::Proc {
                pid,
                ppid: 1,
                args: "/bin/zsh -c source /h/.claude/shell-snapshots/snapshot-zsh-1.sh && eval 'x'"
                    .into(),
            },
            state: 'S',
            foreground: false,
            elapsed_secs: ran,
            cpu_secs: 0,
            rss_kb: 1000,
        };
        let (s, f) = (shell(110, 25), shell(120, 5));
        let placed = sight_procs::placed(
            &[&s, &f],
            Some(&call),
            Some(to_utc(at(1030))),
            &[],
            &[],
            to_utc(at(1035)),
        );
        assert_eq!(
            placed.get("toolu_main").map(|p| p.proc.pid),
            Some(120),
            "its own shell"
        );
    }

    /// A tool shell `pid`, run `ran` seconds.
    fn tool_shell(pid: u32, ran: u64) -> Stat {
        Stat {
            proc: procs::Proc {
                pid,
                ppid: 1,
                args: "/bin/zsh -c source /h/.claude/shell-snapshots/snapshot-zsh-1.sh && eval 'x'"
                    .into(),
            },
            state: 'S',
            foreground: false,
            elapsed_secs: ran,
            cpu_secs: 0,
            rss_kb: 1000,
        }
    }

    #[test]
    fn a_call_that_prints_an_end_and_works_on_keeps_its_file_until_its_shell_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let at = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let own = dir.path().join("f1.output");
        let call = OpenCall {
            id: "toolu_main".into(),
            tool: "Bash".into(),
            input: String::new(),
            since: to_utc(at(1000)),
        };
        let claims = [("toolu_main".to_string(), call.since)];
        let folder = TaskFolder {
            path: dir.path().to_path_buf(),
            first: at(0),
            changed: at(0),
            names: HashSet::new(),
            born: vec![(own.clone(), at(1000))],
        };
        let shell = tool_shell(120, 30);
        let lives = HashMap::from([("toolu_main".to_string(), &shell)]);
        let redactor = redactor_for_tests();
        let pass = |held: Option<Tracked>, placed: &HashMap<String, &Stat>| {
            let t = call_output_of(&call, &claims, &folder, &[], held)?;
            let (t, new) = read_on(t, Some(redactor.as_ref()));
            let mut out = [("toolu_main".to_string(), t)];
            mark_over(out.iter_mut(), placed);
            let [(_, t)] = out;
            Some((t, new))
        };
        std::fs::write(&own, "working\n").unwrap();
        let (t, _) = pass(None, &lives).unwrap();
        // Its command prints an end, as `echo` or `tail` of another's file
        // would, and works on.
        std::fs::write(&own, "working\n[exited with code 0]\n").unwrap();
        let (t, _) = pass(Some(t), &lives).unwrap();
        assert!(t.ended && !t.over, "its shell lives: not over");
        std::fs::write(&own, "working\n[exited with code 0]\nstill going\n").unwrap();
        let (t, new) = pass(Some(t), &lives).unwrap();
        assert_eq!(t.path, own, "its file kept");
        assert_eq!(new, ["still going"], "none of its old lines new again");
        // It truly ends: its line last and its shell gone.
        std::fs::write(
            &own,
            "working\n[exited with code 0]\nstill going\n[exited with code 0]\n",
        )
        .unwrap();
        let (t, _) = pass(Some(t), &lives).unwrap();
        assert!(!t.over);
        let (t, _) = pass(Some(t), &HashMap::new()).unwrap();
        assert!(t.over, "over once its shell is gone");
        assert!(pass(Some(t), &HashMap::new()).is_none(), "and let go");
    }

    #[test]
    fn a_background_shell_that_prints_an_end_is_over_only_once_its_process_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b1.output");
        std::fs::write(&path, "cat other.output\n[exited with code 0]\n").unwrap();
        let (t, _) = read_on(unread(&path), None);
        assert!(t.ended);
        let shell = tool_shell(110, 30);
        let mut shells = vec![("b1".to_string(), t)];
        mark_over(&mut shells, &HashMap::from([("b1".to_string(), &shell)]));
        assert!(!shells[0].1.over, "still counted while its process lives");
        mark_over(&mut shells, &HashMap::new());
        assert!(shells[0].1.over, "a real end, its process gone");
        let mut never_placed = vec![("b2".to_string(), read_on(unread(&path), None).0)];
        mark_over(&mut never_placed, &HashMap::new());
        assert!(never_placed[0].1.over, "one never placed goes by its line");
    }

    #[test]
    fn a_run_more_than_a_time_can_say_is_unknown() {
        assert_eq!(ran_for(u64::MAX), "unknown");
        assert_eq!(ran_for(u64::MAX / 2), "unknown");
        assert_eq!(ran_for(90), sight::lasted(chrono::Duration::seconds(90)));
    }

    #[test]
    fn a_trees_rows_put_its_readings_chain_first() {
        let stat = |pid, ppid, args: &str, ran| Stat {
            proc: procs::Proc {
                pid,
                ppid,
                args: args.into(),
            },
            state: 'S',
            foreground: false,
            elapsed_secs: ran,
            cpu_secs: 3,
            rss_kb: 217_088,
        };
        let now = Utc::now();
        let tree = vec![
            stat(1, 0, "claude", 9000),
            stat(2, 1, "zsh -c x", 50),
            stat(3, 2, "cargo test SECRET-abc", 40),
            stat(4, 1, "zsh -c y", 8000),
        ];
        let s = Sample {
            at: now,
            first_at: now,
            listed: true,
            root: 1,
            runs: HashMap::new(),
            cpu_growing: HashSet::from([3]),
            active_at: now,
            records: vec![],
            followed: vec![],
            grew_at: now,
            record_count: 0,
            open_call: None,
            claims: vec![],
            folder: None,
            call_output: None,
            shells: vec![],
            found: BTreeSet::new(),
            said: vec![],
            output: vec![],
            output_at: now,
            reading: Reading {
                pid: Some(3),
                ..Reading::quiet(now)
            },
            waits: None,
            tree,
        };
        let r = redactor_for_tests();
        let (rows, more) = rows_of(&s, Some(r.as_ref()));
        assert_eq!(more, 0);
        assert_eq!(rows.iter().map(|r| r.pid).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(rows[2].depth, 2);
        assert_eq!(rows[2].args.as_deref(), Some("cargo test [secret]"));
        assert!(rows[2].cpu_growing);
        assert_eq!(rows[2].rss, "212 MB");
        assert_eq!(rows[0].ran, "2 h 30 min");
        let (bare, _) = rows_of(&s, None);
        assert!(bare.iter().all(|r| r.args.is_none()));
    }
}
