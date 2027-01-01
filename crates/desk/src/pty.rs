//! A CLI running in a pseudo-terminal. Every byte it writes is parsed into
//! the hub's model of its screen ([`crate::vt::Term`]) and sent on to every
//! attached viewer, under one lock, so a viewer that attaches (or falls
//! behind) is sent the screen as it is and then every byte after it.
//!
//! One viewer at a time is the terminal's *active* viewer: its keystrokes,
//! its size and its answers to the program's queries are the ones that
//! count; every other viewer mirrors it, read-only, at its size. While no
//! viewer is active the hub answers the program's queries itself.
//!
//! The process is either the hub's own child ([`Pty::spawn`]) or one a PTY
//! holder keeps across hub restarts ([`crate::holder`]); viewers can't tell.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use eyre::{Context, Result};
use parking_lot::{Condvar, Mutex};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};
use workforce_common::open_files;

use crate::vt::Term;

pub const DEFAULT_COLS: u16 = 120;
pub const DEFAULT_ROWS: u16 = 40;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Spawn {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

/// Its environment's names only: a session's may hold its account's token.
impl std::fmt::Debug for Spawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spawn")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// How the process ended: its exit code, or `None` when it could not be read.
pub type Exit = Option<u32>;

/// Screen rows of history kept for `bytes` of configured scrollback: about
/// 2 KB a row, from 100 to 10 000 rows.
pub fn history_rows(bytes: usize) -> usize {
    (bytes / 2048).clamp(100, 10_000)
}

/// What goes out to viewers, in order.
#[derive(Debug, Clone)]
pub enum Frame {
    /// Terminal output, or a snapshot of the screen.
    Bytes(Bytes),
    /// The terminal's size changed (or is this, on attach).
    Size { cols: u16, rows: u16 },
    /// Which viewer is active, if any.
    Active(Option<u64>),
    /// The process ended.
    Exit,
}

/// Where keystrokes, sizes and kills go: the hub's own child, or a holder's.
pub(crate) trait Io: Send + Sync {
    fn write(&self, input: &[u8]) -> Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> Result<()>;
    fn kill(&self);
    /// The holder's id for its terminal; none for the hub's own child.
    fn held_as(&self) -> Option<uuid::Uuid> {
        None
    }
    /// Whether it still holds its side of the terminal.
    #[cfg(test)]
    fn holds_tty(&self) -> bool {
        false
    }
}

struct Core {
    term: Term,
    /// What its colour queries are answered from, kept across a reset.
    palette: Option<crate::vt::Palette>,
    /// No one is ever shown it: it answers every query its program waits on
    /// ([`Pty::spawn_unseen`]), kept across a reset.
    unseen: bool,
    active: Option<u64>,
    /// Attached viewers that may become active, oldest first, with the size
    /// each last asked for.
    viewers: Vec<(u64, Option<(u16, u16)>)>,
    next_viewer: u64,
    exited: bool,
}

impl Core {
    /// Takes viewer `id` in as one that may become active: it does at once
    /// while no one is.
    fn join(&mut self, id: u64, tx: &broadcast::Sender<Frame>) {
        self.viewers.push((id, None));
        if self.active.is_none() && !self.exited {
            self.active = Some(id);
            let _ = tx.send(Frame::Active(Some(id)));
        }
    }

    fn has(&self, id: u64) -> bool {
        self.viewers.iter().any(|(v, _)| *v == id)
    }

    /// Makes `id` the active viewer; the size it asked for, to apply.
    fn activate(&mut self, id: u64, tx: &broadcast::Sender<Frame>) -> Option<(u16, u16)> {
        if self.active != Some(id) {
            self.active = Some(id);
            let _ = tx.send(Frame::Active(Some(id)));
        }
        self.viewers
            .iter()
            .find(|(v, _)| *v == id)
            .and_then(|(_, size)| *size)
            .filter(|&size| size != self.term.size())
    }
}

/// The screen model and the viewers' channel, shared with whatever reads
/// the process's output.
pub(crate) struct Screen {
    core: Mutex<Core>,
    tx: broadcast::Sender<Frame>,
    /// Output is dropped unread, never parsed or sent on: a terminal that
    /// may be echoing a secret typed into it ([`Pty::blind`]).
    blind: std::sync::atomic::AtomicBool,
    /// The hub's own child has been waited for: its pid may be another's.
    reaped: Mutex<Option<std::time::Instant>>,
    /// While blind, the start of a query the last output ended in, to be
    /// answered once the rest of it comes: never more than a query's own
    /// bytes, none of the program's text.
    blind_tail: Mutex<Vec<u8>>,
    /// No one is ever shown it ([`Pty::spawn_unseen`]): blind, it answers
    /// the kitty keyboard query too.
    unseen: bool,
}

/// The term a screen draws with.
fn term(
    cols: u16,
    rows: u16,
    history: usize,
    palette: Option<crate::vt::Palette>,
    unseen: bool,
) -> Term {
    let term = Term::with_palette(cols, rows, history, palette);
    match unseen {
        true => term.answering_kitty(),
        false => term,
    }
}

impl Screen {
    pub(crate) fn new(
        cols: u16,
        rows: u16,
        history: usize,
        palette: Option<crate::vt::Palette>,
    ) -> Arc<Self> {
        Self::with(cols, rows, history, palette, false)
    }

    /// [`Self::new`]; `unseen`, one no one is ever shown ([`Pty::spawn_unseen`]).
    fn with(
        cols: u16,
        rows: u16,
        history: usize,
        palette: Option<crate::vt::Palette>,
        unseen: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            core: Mutex::new(Core {
                term: term(cols, rows, history, palette.clone(), unseen),
                palette,
                unseen,
                active: None,
                viewers: Vec::new(),
                next_viewer: 1,
                exited: false,
            }),
            tx: broadcast::channel(1024).0,
            blind: Default::default(),
            reaped: Default::default(),
            blind_tail: Default::default(),
            unseen,
        })
    }

    /// Takes in output. Returns the replies the hub owes the program's
    /// queries when no viewer is active to answer them.
    pub(crate) fn push(&self, chunk: &[u8]) -> Option<Vec<u8>> {
        if self.blind.load(std::sync::atomic::Ordering::SeqCst) {
            // Unread, but a program waiting on the terminal's answer to a
            // cursor or device query isn't left hanging: fixed answers,
            // nothing of the output taken in.
            // A viewer never sees blind output, so it can't answer: the
            // hub always does.
            let replies = blind_replies(&mut self.blind_tail.lock(), chunk, self.unseen);
            return (!replies.is_empty()).then_some(replies);
        }
        let mut core = self.core.lock();
        let replies = core.term.feed(chunk);
        let _ = self.tx.send(Frame::Bytes(Bytes::copy_from_slice(chunk)));
        (core.active.is_none() && !replies.is_empty()).then_some(replies)
    }

    /// Starts over from a snapshot of the screen (a holder's, after the
    /// hub reconnected or fell behind it); viewers are resynced.
    pub(crate) fn reset(&self, cols: u16, rows: u16, history: usize, snapshot: &[u8]) {
        let mut core = self.core.lock();
        let mut term = term(cols, rows, history, core.palette.clone(), core.unseen);
        term.feed(snapshot);
        core.term = term;
        let _ = self.tx.send(Frame::Size { cols, rows });
        let _ = self
            .tx
            .send(Frame::Bytes(Bytes::from(core.term.snapshot(false))));
    }

    /// A snapshot and every frame after it, taken together.
    pub(crate) fn snapshot_and_subscribe(
        &self,
        history: bool,
    ) -> (u16, u16, Vec<u8>, broadcast::Receiver<Frame>) {
        let core = self.core.lock();
        let (cols, rows) = core.term.size();
        (cols, rows, core.term.snapshot(history), self.tx.subscribe())
    }

    fn resized(&self, cols: u16, rows: u16) {
        let mut core = self.core.lock();
        core.term.resize(cols, rows);
        let _ = self.tx.send(Frame::Size { cols, rows });
    }

    pub(crate) fn exited(&self) {
        let mut core = self.core.lock();
        core.exited = true;
        let _ = self.tx.send(Frame::Exit);
    }

    pub(crate) fn snapshot(&self, history: bool) -> (u16, u16, Vec<u8>) {
        let core = self.core.lock();
        let (cols, rows) = core.term.size();
        (cols, rows, core.term.snapshot(history))
    }

    fn cwd(&self) -> Option<String> {
        self.core.lock().term.cwd().map(str::to_string)
    }

    fn text(&self) -> String {
        self.core.lock().term.text()
    }

    fn visible(&self) -> String {
        self.core.lock().term.visible()
    }

    fn primary_text(&self) -> Option<String> {
        let core = self.core.lock();
        (!core.term.alternate()).then(|| core.term.text())
    }
}

/// The queries a blind screen answers, and how: the cursor position
/// (`ESC[6n`, always the top left), the device attributes (`ESC[c`,
/// `ESC[0c`, as [`Term`] answers them), the foreground and background
/// colours (OSC 10 and 11, ended by BEL or ST: white on black) and the kitty
/// keyboard flags (`ESC[?u`: none; only on an unseen terminal, as a seen
/// one leaves it to xterm.js). Nothing else is answered.
const BLIND_ASKED: [(&[u8], &[u8]); 9] = [
    (b"\x1b[6n", b"\x1b[1;1R"),
    (b"\x1b[c", b"\x1b[?1;2c"),
    (b"\x1b[0c", b"\x1b[?1;2c"),
    (KITTY_ASKED, b"\x1b[?0u"),
    (b"\x1b]10;?\x07", BLIND_FOREGROUND),
    (b"\x1b]10;?\x1b\\", BLIND_FOREGROUND),
    (b"\x1b]11;?\x07", BLIND_BACKGROUND),
    (b"\x1b]11;?\x1b\\", BLIND_BACKGROUND),
    // Both at once, as xterm reads `10;?;?`.
    (
        b"\x1b]10;?;?\x07",
        b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\\x1b]11;rgb:0000/0000/0000\x1b\\",
    ),
];
/// The kitty keyboard query, exactly: `ESC[?0u` (an answer) never is one.
const KITTY_ASKED: &[u8] = b"\x1b[?u";
const BLIND_FOREGROUND: &[u8] = b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\";
const BLIND_BACKGROUND: &[u8] = b"\x1b]11;rgb:0000/0000/0000\x1b\\";

/// What a blind screen answers in `chunk` ([`BLIND_ASKED`]), in the order
/// asked. A query cut off at its end is kept in `tail` (only ever a query's
/// own first bytes) and answered once the next chunk completes it. The kitty
/// query is answered only with `kitty`.
fn blind_replies(tail: &mut Vec<u8>, chunk: &[u8], kitty: bool) -> Vec<u8> {
    let asked = |q: &&[u8]| kitty || *q != KITTY_ASKED;
    let joined;
    let bytes = match tail.is_empty() {
        true => chunk,
        false => {
            joined = [std::mem::take(tail).as_slice(), chunk].concat();
            &joined[..]
        }
    };
    let mut replies = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        match BLIND_ASKED
            .iter()
            .find(|(q, _)| asked(q) && rest.starts_with(q))
        {
            Some((q, reply)) => {
                replies.extend_from_slice(reply);
                at += q.len();
            }
            None if rest[0] == 0x1b
                && BLIND_ASKED
                    .iter()
                    .any(|(q, _)| asked(q) && q.len() > rest.len() && q.starts_with(rest)) =>
            {
                *tail = rest.to_vec();
                break;
            }
            None => at += 1,
        }
    }
    replies
}

/// One terminal.
pub struct Pty {
    screen: Arc<Screen>,
    io: Box<dyn Io>,
    pid: Option<u32>,
    /// When the person last typed in it (ms since the epoch; 0 never):
    /// Desk's line holds a paste while they do.
    typed: AtomicI64,
    /// A lone Esc not yet known to be a key or the start of an escape
    /// sequence split across two inputs (ms; 0 none).
    esc_at: AtomicI64,
    /// The person's draft Desk put in its prompt, until a turn starts or
    /// its screen no longer shows it.
    draft: Mutex<Option<Draft>>,
    /// When its last turn started, whoever prompted it (ms; 0 none).
    turned: AtomicI64,
}

/// How long after a lone Esc the rest of an escape sequence split from it
/// may come (ms): anything else, or nothing in time, makes the Esc a key.
const ESC_TAIL_MS: i64 = 50;

/// Whether a whole viewer input is the person's keys, not the terminal's
/// own answer to a query (a cursor report, colours), which comes as one
/// escape sequence.
fn typed(bytes: &[u8]) -> bool {
    !bytes.is_empty() && !bytes.starts_with(b"\x1b")
}

/// What a viewer's `bytes` at `now` are, after a lone Esc `pending` (ms; 0
/// none): the keystroke they stamp, if any, and the lone Esc pending after
/// them. A lone Esc waits on what follows: the tail of a sequence split
/// from it within [`ESC_TAIL_MS`] stamps nothing, anything else makes it a
/// key at its own time.
fn keyed(pending: i64, bytes: &[u8], now: i64) -> (Option<i64>, i64) {
    let tail = pending != 0
        && now - pending <= ESC_TAIL_MS
        && matches!(bytes.first(), Some(b'[' | b']' | b'O'));
    if tail {
        return (None, 0);
    }
    let esc = (pending != 0).then_some(pending);
    match bytes {
        b"\x1b" => (esc, now),
        _ => (typed(bytes).then_some(now).or(esc), 0),
    }
}

/// A lone Esc `pending` (ms; 0 none) as a keystroke at `now`: one nothing
/// followed within [`ESC_TAIL_MS`] was a key.
fn esc_key(pending: i64, now: i64) -> Option<i64> {
    (pending != 0 && now - pending > ESC_TAIL_MS).then_some(pending)
}

/// How many of a screen's last lines a draft is looked for in: its
/// prompt's input and what frames it, not what the session said above.
const COMPOSER_LINES: usize = 10;

/// How much of a draft's start and end is looked for on its screen.
const DRAFT_MARK: usize = 40;

/// The fewest letters and digits a draft's start or end is looked for
/// with: a shorter draft must be the whole content of a run of prompt rows.
const DRAFT_MARK_MIN: usize = 12;

/// What Codex (`[Pasted Content 1200 chars]`) and Claude Code (`[Pasted
/// text #1 +40 lines]`) show in their prompt for a long paste instead of
/// its words.
const COLLAPSED_PASTES: [&str; 2] = ["[Pasted Content ", "[Pasted text #"];

/// The person's draft in a prompt: when it was put there, and its words as
/// its screen would show them, letters and digits only (what wraps it,
/// borders and spacing aside).
#[derive(Debug)]
struct Draft {
    at: chrono::DateTime<chrono::Utc>,
    plain: String,
    /// What it shows when it has no letters or digits ("?", "..."): its
    /// text, spacing and what frames a prompt aside.
    bare: String,
}

impl Draft {
    fn new(text: &str) -> Self {
        Self {
            at: chrono::Utc::now(),
            plain: Self::plain(text),
            bare: Self::bare(text),
        }
    }

    fn plain(text: &str) -> String {
        text.chars().filter(|c| c.is_alphanumeric()).collect()
    }

    /// `text` with no spacing, box drawing or prompt sign.
    fn bare(text: &str) -> String {
        text.chars()
            .filter(|c| !c.is_whitespace() && !('\u{2500}'..='\u{257f}').contains(c))
            .filter(|c| !matches!(c, '>' | '›' | '❯'))
            .collect()
    }

    /// Whether a run of consecutive `rows` joins to exactly `text`.
    fn in_a_run(rows: &[String], text: &str) -> bool {
        (0..rows.len())
            .any(|from| (from + 1..=rows.len()).any(|to| rows[from..to].concat() == text))
    }

    /// Whether `screen` (as [`Pty::text`] gives it) still shows it in its
    /// prompt, its last lines. Unsure is shown: a prompt with nothing on
    /// it yet, or one showing a long paste collapsed, which may be it.
    fn shown_in(&self, screen: &str) -> bool {
        let prompt = shown_end(screen, COMPOSER_LINES);
        if prompt.trim().is_empty() || COLLAPSED_PASTES.iter().any(|p| prompt.contains(p)) {
            return true;
        }
        if self.plain.is_empty() {
            let rows: Vec<String> = prompt.lines().map(Self::bare).collect();
            return self.bare.is_empty() || Self::in_a_run(&rows, &self.bare);
        }
        let rows: Vec<String> = prompt.lines().map(Self::plain).collect();
        let chars: Vec<char> = self.plain.chars().collect();
        if chars.len() < DRAFT_MARK_MIN {
            return Self::in_a_run(&rows, &self.plain);
        }
        let shown = rows.concat();
        let first: String = chars.iter().take(DRAFT_MARK).collect();
        let last: String = chars[chars.len().saturating_sub(DRAFT_MARK)..]
            .iter()
            .collect();
        shown.contains(&first) || shown.contains(&last)
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn at_ms(ms: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    (ms != 0)
        .then(|| chrono::DateTime::from_timestamp_millis(ms))
        .flatten()
}

/// One viewer of a [`Pty`]; dropping it detaches it, giving up the active
/// role if it held it.
pub struct Viewer {
    id: u64,
    pty: Arc<Pty>,
}

impl Pty {
    pub(crate) fn from_parts(screen: Arc<Screen>, io: Box<dyn Io>, pid: Option<u32>) -> Self {
        Self {
            screen,
            io,
            pid,
            typed: Default::default(),
            esc_at: Default::default(),
            draft: Default::default(),
            turned: Default::default(),
        }
    }

    /// Starts `spec` as the hub's own child: it ends when this does.
    pub fn spawn(
        spec: &Spawn,
        cols: u16,
        rows: u16,
        history: usize,
    ) -> Result<(Self, oneshot::Receiver<Exit>)> {
        Self::spawn_with(spec, cols, rows, history, None)
    }

    /// [`Self::spawn`], answering colour queries from `palette`.
    pub fn spawn_with(
        spec: &Spawn,
        cols: u16,
        rows: u16,
        history: usize,
        palette: Option<crate::vt::Palette>,
    ) -> Result<(Self, oneshot::Receiver<Exit>)> {
        let (local, screen, exit) = Local::spawn(spec, cols, rows, history, palette, false)?;
        let pid = local.pid;
        Ok((Self::from_parts(screen, Box::new(local), pid), exit))
    }

    /// [`Self::spawn`] for a terminal no one is ever shown (an engine's own
    /// sign-in): no viewer will answer its program's queries, so the hub
    /// answers every one it waits on itself, seen or blind. Its colours
    /// are white on black (OSC 10, 11), and it has no kitty keyboard flags
    /// (`CSI ? u`), so the program reads plain keys from it.
    pub fn spawn_unseen(
        spec: &Spawn,
        cols: u16,
        rows: u16,
        history: usize,
    ) -> Result<(Self, oneshot::Receiver<Exit>)> {
        let palette = crate::vt::Palette::default();
        palette.set(crate::vt::Colors::white_on_black());
        let (local, screen, exit) = Local::spawn(spec, cols, rows, history, Some(palette), true)?;
        let pid = local.pid;
        Ok((Self::from_parts(screen, Box::new(local), pid), exit))
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The holder's id for this terminal; none for the hub's own child.
    pub(crate) fn held_as(&self) -> Option<uuid::Uuid> {
        self.io.held_as()
    }

    pub(crate) fn screen(&self) -> &Arc<Screen> {
        &self.screen
    }

    /// Attaches a viewer: the frames that bring it up to date (size, who
    /// is active, the screen with its history) and every frame after them.
    /// The first viewer to attach while no one is active becomes active.
    pub fn attach(self: &Arc<Self>) -> (Viewer, Vec<Frame>, broadcast::Receiver<Frame>) {
        self.attach_as(true)
    }

    /// [`Self::attach`], as a viewer that takes part or one that only looks
    /// on ([`Viewer::look_on`]).
    pub fn attach_as(
        self: &Arc<Self>,
        takes_part: bool,
    ) -> (Viewer, Vec<Frame>, broadcast::Receiver<Frame>) {
        let mut core = self.screen.core.lock();
        let id = core.next_viewer;
        core.next_viewer += 1;
        if takes_part {
            core.join(id, &self.screen.tx);
        }
        let rx = self.screen.tx.subscribe();
        let (cols, rows) = core.term.size();
        let frames = vec![
            Frame::Size { cols, rows },
            Frame::Active(core.active),
            Frame::Bytes(Bytes::from(core.term.snapshot(true))),
        ];
        drop(core);
        (
            Viewer {
                id,
                pty: Arc::clone(self),
            },
            frames,
            rx,
        )
    }

    /// Tells the program the terminal turned light or dark (`CSI ? 997 ; 1
    /// n` dark, `2` light), when it asked to be told (mode 2031): it asks for
    /// the colours again. In a terminal whose process is its `shell`, only
    /// while another program is in the foreground: a program that asked and
    /// then crashed leaves the shell at its prompt, which would take the
    /// notice as typing. Whether it was told.
    pub fn tell_ground(&self, ground: crate::vt::Ground, shell: bool) -> bool {
        if !self.screen.core.lock().term.color_scheme_events() {
            return false;
        }
        if shell && !self.shell_in_background() {
            return false;
        }
        let n = match ground {
            crate::vt::Ground::Dark => 1,
            crate::vt::Ground::Light => 2,
        };
        self.io.write(format!("\x1b[?997;{n}n").as_bytes()).is_ok()
    }

    /// Whether the terminal's foreground process group is another than its
    /// process's own (a shell's, running a program). Read with `ps`, which
    /// works the same for a process the PTY holder keeps; false when it
    /// can't be told.
    fn shell_in_background(&self) -> bool {
        let Some(pid) = self.pid else {
            return false;
        };
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "tpgid=", "-p", &pid.to_string()])
            .output();
        let foreground = out
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|t| t.trim().parse::<i64>().ok());
        foreground.is_some_and(|g| g > 0 && g != i64::from(pid))
    }

    /// Forgets that its program asked to be told of colour scheme changes:
    /// the program that asked has ended, and its shell must never be sent one.
    pub fn forget_color_scheme_events(&self) {
        self.screen.core.lock().term.forget_color_scheme_events();
    }

    /// Types `input` whoever is active (the hub's own writes: prompts from
    /// agents, a holder's client).
    pub fn write(&self, input: &[u8]) -> Result<()> {
        self.io.write(input)
    }

    /// The person's words `text` were put in its prompt for them (not
    /// sent): a draft that waits there until a turn starts, or they clear it.
    pub fn drafted(&self, text: &str) {
        *self.draft.lock() = Some(Draft::new(text));
    }

    /// When the person's draft was put in its prompt, while it waits there.
    pub fn draft_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.draft.lock().as_ref().map(|d| d.at)
    }

    /// Whether the person's draft still shows at the end of its screen:
    /// one it no longer shows was cleared, and is forgotten.
    pub fn draft_shown(&self) -> bool {
        let screen = self.text();
        let mut draft = self.draft.lock();
        let kept = draft.as_ref().is_some_and(|d| d.shown_in(&screen));
        if !kept {
            *draft = None;
        }
        kept
    }

    /// A turn started in it, whoever prompted it: what waited in its
    /// prompt went in.
    pub fn turn_started(&self) {
        self.turned.store(now_ms(), Ordering::Relaxed);
        *self.draft.lock() = None;
    }

    /// When its last turn started, if one has since it started.
    pub fn turned_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        at_ms(self.turned.load(Ordering::Relaxed))
    }

    /// When the person last typed in it, if they have since it started.
    pub fn typed_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let typed = self.typed.load(Ordering::Relaxed);
        let esc = esc_key(self.esc_at.load(Ordering::Relaxed), now_ms());
        at_ms(esc.map_or(typed, |esc| esc.max(typed)))
    }

    /// Resizes the terminal whoever is active.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let (cols, rows) = (cols.max(2), rows.max(2));
        self.io.resize(cols, rows)?;
        self.screen.resized(cols, rows);
        Ok(())
    }

    /// Tells it to hang up, and returns at once: what of its session hasn't
    /// left a few seconds later is killed.
    pub fn kill(&self) {
        self.io.kill();
    }

    /// From now on its output is dropped unread: nothing it draws reaches
    /// the screen, its history or a viewer. For a terminal a secret is
    /// about to be typed into, which it may echo.
    pub fn blind(&self) {
        self.screen
            .blind
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the hub's own child was waited for, so its pid is no longer
    /// its own to signal.
    pub fn reaped(&self) -> bool {
        self.reaped_at().is_some()
    }

    #[cfg(test)]
    pub(crate) fn holds_tty(&self) -> bool {
        self.io.holds_tty()
    }

    /// When the hub's own child was waited for, if it was.
    pub fn reaped_at(&self) -> Option<std::time::Instant> {
        *self.screen.reaped.lock()
    }

    /// The screen as plain text: the history and screen, or the alternate
    /// screen while a program has it.
    pub fn text(&self) -> String {
        self.screen.text()
    }

    /// The rows it shows now as plain text, without its history.
    pub fn visible(&self) -> String {
        self.screen.visible()
    }

    /// The same, only while no program has the alternate screen.
    pub fn primary_text(&self) -> Option<String> {
        self.screen.primary_text()
    }

    /// The process's working directory as the system knows it, else the
    /// one the shell last reported (OSC 7, which an `ssh` session would set
    /// to a remote path, so it comes second).
    pub fn cwd(&self) -> Option<String> {
        self.pid
            .and_then(crate::cwd::of_pid)
            .or_else(|| self.screen.cwd())
    }
}

impl Viewer {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_active(&self) -> bool {
        self.pty.screen.core.lock().active == Some(self.id)
    }

    /// Makes this viewer the active one, at the size it last asked for;
    /// nothing while it only looks on.
    pub fn claim(&self) {
        let size = {
            let mut core = self.pty.screen.core.lock();
            match core.has(self.id) {
                true => core.activate(self.id, &self.pty.screen.tx),
                false => None,
            }
        };
        if let Some((cols, rows)) = size {
            let _ = self.pty.resize(cols, rows);
        }
    }

    /// From now on it may become active, as any viewer that attaches.
    pub fn take_part(&self) {
        let mut core = self.pty.screen.core.lock();
        if !core.has(self.id) {
            core.join(self.id, &self.pty.screen.tx);
        }
    }

    /// From now on it only sees the output: its keys, size and claims reach
    /// nothing. When it was active, the most recently attached one left
    /// takes over (a window's terminal reattaching before its old socket
    /// closed must not end up unable to type), at its size; with none left,
    /// no one is.
    pub fn look_on(&self) {
        let size = {
            let mut core = self.pty.screen.core.lock();
            core.viewers.retain(|(v, _)| *v != self.id);
            if core.active != Some(self.id) {
                return;
            }
            match core.viewers.last().map(|(v, _)| *v) {
                Some(next) => core.activate(next, &self.pty.screen.tx),
                None => {
                    core.active = None;
                    let _ = self.pty.screen.tx.send(Frame::Active(None));
                    None
                }
            }
        };
        if let Some((cols, rows)) = size {
            let _ = self.pty.resize(cols, rows);
        }
    }

    /// Keystrokes (and the viewer's answers to queries); dropped unless
    /// this viewer is active. Whether they were sent.
    pub fn input(&self, bytes: &[u8]) -> Result<bool> {
        if !self.is_active() {
            return Ok(false);
        }
        let (key, esc) = keyed(self.pty.esc_at.swap(0, Ordering::Relaxed), bytes, now_ms());
        self.pty.esc_at.store(esc, Ordering::Relaxed);
        if let Some(at) = key {
            self.pty.typed.fetch_max(at, Ordering::Relaxed);
        }
        self.pty.write(bytes).map(|()| true)
    }

    /// The viewer's size: applied when it is active, remembered for when
    /// it becomes so.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<bool> {
        let active = {
            let mut core = self.pty.screen.core.lock();
            if let Some(v) = core.viewers.iter_mut().find(|(v, _)| *v == self.id) {
                v.1 = Some((cols.max(2), rows.max(2)));
            }
            core.active == Some(self.id)
        };
        if !active {
            return Ok(false);
        }
        self.pty.resize(cols, rows).map(|()| true)
    }

    /// The screen without history and a fresh receiver, for a viewer whose
    /// receiver fell behind.
    pub fn resync(&self) -> (Vec<Frame>, broadcast::Receiver<Frame>) {
        let core = self.pty.screen.core.lock();
        let rx = self.pty.screen.tx.subscribe();
        let (cols, rows) = core.term.size();
        let frames = vec![
            Frame::Size { cols, rows },
            Frame::Active(core.active),
            Frame::Bytes(Bytes::from(core.term.snapshot(false))),
        ];
        (frames, rx)
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.look_on();
    }
}

/// How long what runs in a terminal told to hang up has to leave before it
/// is killed. Longer than a stopped session is given between its hang-up,
/// its SIGTERM and its SIGKILL (3 s each, `service::end_firmly`), so this
/// never cuts those short; shorter than the 10 s Desk's helper waits for a
/// stopping holder.
const HANG_UP_FOR: Duration = Duration::from_secs(7);
/// How long what was killed is waited on, from the first time it was.
const KILLED_FOR: Duration = Duration::from_secs(1);
/// Within this, a terminal told to hang up has ended ([`Pty::reaped`]): both
/// waits, and half a second for its thread to be late by.
pub(crate) const ENDED_WITHIN: Duration = Duration::from_millis(8500);

/// The process a terminal was started with, which leads its session: told
/// to hang up once, then killed with whatever is left of its session.
///
/// A single hang-up isn't enough: bash can take one as it starts, and wait
/// at its first prompt all the same (DW-1323).
///
/// Its number, which is its session's too, is signalled only while it can't
/// be another's: until it is reaped, which waits for the ending to be over.
struct Shell {
    pid: libc::pid_t,
    state: Mutex<ShellState>,
    changed: Condvar,
}

#[derive(Default)]
struct ShellState {
    /// Told to hang up.
    closing: bool,
    /// It has exited, reaped or not.
    left: bool,
    /// Its session was seen out ([`Shell::see_out`]).
    ended: bool,
    reaped: bool,
}

impl Shell {
    /// Tells it to hang up, and sees to it from a thread that it ends. Once
    /// only, and never after it was reaped.
    fn hang_up(self: &Arc<Self>) {
        let mut state = self.state.lock();
        if state.closing || state.reaped {
            return;
        }
        state.closing = true;
        // SAFETY: a signal to the child, not reaped while this is locked.
        unsafe { libc::kill(self.pid, libc::SIGHUP) };
        let shell = Arc::clone(self);
        let seen_out = std::thread::Builder::new()
            .name("desk-pty-end".into())
            .spawn(move || shell.see_out());
        if let Err(e) = seen_out {
            tracing::warn!(pid = self.pid, error = %e, "a closed terminal can't be seen out; killing its shell");
            // SAFETY: as above.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            for pid in crate::leader::session_of(self.pid) {
                crate::leader::kill_in_session(pid, self.pid);
            }
            state.ended = true;
        }
    }

    /// Waits for it and the rest of its session to leave, and kills what
    /// hasn't in time.
    fn see_out(&self) {
        let deadline = Instant::now() + HANG_UP_FOR;
        let mut left = {
            let mut state = self.state.lock();
            while !state.left && !self.changed.wait_until(&mut state, deadline).timed_out() {}
            state.left
        };
        let mut killed: Option<Instant> = None;
        loop {
            // Not reaped before `ended`: the number is still its own here.
            let others = crate::leader::session_of(self.pid);
            if left && others.is_empty() {
                break;
            }
            let now = Instant::now();
            // Never before a first kill, however late this thread runs.
            if killed.is_some_and(|at| now >= at + KILLED_FOR) {
                tracing::warn!(
                    pid = self.pid,
                    left,
                    ?others,
                    "a closed terminal still has processes"
                );
                break;
            }
            if now >= deadline {
                killed.get_or_insert(now);
                if !left {
                    // SAFETY: a signal to the child, not reaped yet.
                    unsafe { libc::kill(self.pid, libc::SIGKILL) };
                }
                for pid in others {
                    crate::leader::kill_in_session(pid, self.pid);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
            left = self.state.lock().left;
        }
        self.state.lock().ended = true;
        self.changed.notify_all();
    }

    /// Waits for it to exit, leaving it unreaped: its exit code, 1 when a
    /// signal ended it (as portable-pty has it).
    fn exited(&self) -> Exit {
        const CLD_EXITED: libc::c_int = 1;
        let id = libc::id_t::try_from(self.pid).ok()?;
        loop {
            // SAFETY: all zeroes is a valid siginfo_t.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: waitid writes one siginfo_t into `info`.
            let waited =
                unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) };
            if waited == 0 {
                // SAFETY: waitid filled it in for a child that exited.
                let status = unsafe { info.si_status() };
                return match info.si_code {
                    CLD_EXITED => u32::try_from(status & 0xff).ok(),
                    _ => Some(1),
                };
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                tracing::warn!(pid = self.pid, error = %e, "a terminal's process can't be waited for");
                return None;
            }
        }
    }
}

/// Starts `spec` as the leader of a session of its own on the terminal
/// `tty`, with only the environment asked for (and `SHELL`, the account's
/// when it isn't) and nothing of this process's open.
///
/// Much as portable-pty's own `spawn_command` does, which can't be given what
/// [`open_files::restore_in`] needs: a program inherits the raised limit of
/// the hub or holder that starts it unless it is given the original back.
fn start_on(tty: &Path, spec: &Spawn) -> std::io::Result<std::process::Child> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;

    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(tty)?;
    let mut asked = CommandBuilder::new(&spec.program);
    asked.env_clear();
    for (k, v) in &spec.env {
        asked.env(k, v);
    }
    let home = || spec.env.get("HOME").map_or("/".into(), PathBuf::from);
    let mut cmd = std::process::Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(match spec.cwd.is_dir() {
            true => spec.cwd.clone(),
            false => home(),
        })
        .env_clear()
        .env("SHELL", asked.get_shell())
        .envs(&spec.env)
        .stdin(tty.try_clone()?)
        .stdout(tty.try_clone()?)
        .stderr(tty);
    // Looked up here, since a look allocates.
    let highest = open_files::highest();
    // SAFETY: what portable-pty's own child does before its program, but
    // for how the rest is closed: marked to close as the program starts, so
    // that std can still say why one didn't, and by system calls alone.
    unsafe {
        cmd.pre_exec(move || {
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            // Its type differs from one system to the next.
            #[allow(clippy::unnecessary_cast)]
            let take = libc::TIOCSCTTY as _;
            if libc::setsid() == -1 || libc::ioctl(0, take, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            open_files::close_on_exec(highest);
            Ok(())
        });
    }
    // After the above, which marks what is open below the raised limit.
    open_files::restore_in(&mut cmd);
    cmd.spawn()
}

/// The master of a terminal's PTY and its writer's queue: closed, the writer
/// with them, soon after its process is reaped (once its output is in, or
/// two seconds on), however long the [`Pty`] is kept.
/// The reader keeps a descriptor of its own until the PTY's last other end
/// closes, which a job its shell left can put off.
struct Tty {
    master: Box<dyn MasterPty + Send>,
    /// To the thread that writes to the terminal, so a terminal that isn't
    /// reading never blocks whoever types into it.
    input: std::sync::mpsc::Sender<Vec<u8>>,
}

/// The hub's own child in a PTY; killed when dropped.
pub(crate) struct Local {
    tty: Arc<Mutex<Option<Tty>>>,
    shell: Arc<Shell>,
    pub(crate) pid: Option<u32>,
}

impl Local {
    pub(crate) fn spawn(
        spec: &Spawn,
        cols: u16,
        rows: u16,
        history: usize,
        palette: Option<crate::vt::Palette>,
        unseen: bool,
    ) -> Result<(Self, Arc<Screen>, oneshot::Receiver<Exit>)> {
        let (cols, rows) = (cols.max(2), rows.max(2));
        let pair = native_pty_system()
            .openpty(size(cols, rows))
            .map_err(failed("opening a pseudo-terminal"))?;
        let tty = pair
            .master
            .tty_name()
            .ok_or_else(|| eyre::eyre!("a pseudo-terminal has no name"))?;
        let mut child = start_on(&tty, spec)
            .with_context(|| format!("starting {}", spec.program.display()))
            .map_err(|e| eyre::eyre!("{e:#}"))?;
        // Only once the child has it: a Mac's terminal ends with its last user.
        drop(pair.slave);
        let pid = Some(child.id());
        let shell = Arc::new(Shell {
            pid: pid
                .and_then(|p| libc::pid_t::try_from(p).ok())
                .ok_or_else(|| eyre::eyre!("{} has no process id", spec.program.display()))?,
            state: Default::default(),
            changed: Condvar::new(),
        });
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(failed("reading the terminal"))?;
        let mut writer = writer_of(&*pair.master)?;
        let (input, queue) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("desk-pty-write".into())
            .spawn(move || {
                while let Ok(bytes) = queue.recv() {
                    if writer
                        .write_all(&bytes)
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        return;
                    }
                }
            })
            .context("starting the terminal writer")?;
        let screen = Screen::with(cols, rows, history, palette, unseen);
        let tty = Arc::new(Mutex::new(Some(Tty {
            master: pair.master,
            input,
        })));

        let (sink, answer) = (Arc::clone(&screen), Arc::clone(&tty));
        // Dropped when the reader has taken the last of the output, so the
        // exit watcher can tell the output is all in the screen.
        let (drained, drained_rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("desk-pty-read".into())
            .spawn(move || {
                let _drained = drained;
                let mut buf = [0u8; 8192];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if let Some(replies) = sink.push(&buf[..n]) {
                        if let Some(tty) = answer.lock().as_ref() {
                            let _ = tty.input.send(replies);
                        }
                    }
                }
            })
            .context("starting the terminal reader")?;

        let (exit_tx, exit_rx) = oneshot::channel();
        let (ended, waited, given_up) = (Arc::clone(&screen), Arc::clone(&shell), Arc::clone(&tty));
        std::thread::Builder::new()
            .name("desk-pty-wait".into())
            .spawn(move || {
                let mut reap = || {
                    let code = child
                        .wait()
                        .ok()
                        // 1 when a signal ended it.
                        .map(|s| s.code().and_then(|c| u32::try_from(c).ok()).unwrap_or(1));
                    *ended.reaped.lock() = Some(Instant::now());
                    code
                };
                let mut code = waited.exited();
                let closing = {
                    let mut state = waited.state.lock();
                    state.left = true;
                    waited.changed.notify_all();
                    if !state.closing {
                        code = reap();
                        state.reaped = true;
                    }
                    state.closing
                };
                // The child can be reaped before the reader has taken its
                // last output; announcing the end first would cut that
                // output off for anyone who stops listening at the end. A
                // descendant holding the terminal open must not hold this
                // up for long, so the wait is bounded.
                let _ = drained_rx.recv_timeout(Duration::from_secs(2));
                ended.exited();
                let _ = exit_tx.send(code);
                // What it left running is still being ended, by its number.
                if closing {
                    let mut state = waited.state.lock();
                    while !state.ended {
                        waited.changed.wait(&mut state);
                    }
                    reap();
                    state.reaped = true;
                }
                given_up.lock().take();
            })
            .context("starting the exit watcher")?;

        Ok((Self { tty, shell, pid }, screen, exit_rx))
    }
}

impl Io for Local {
    fn write(&self, input: &[u8]) -> Result<()> {
        self.tty
            .lock()
            .as_ref()
            .and_then(|tty| tty.input.send(input.to_vec()).ok())
            .ok_or_else(|| eyre::eyre!("the terminal is closed"))
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.tty.lock().as_ref().map_or(Ok(()), |tty| {
            tty.master
                .resize(size(cols, rows))
                .map_err(failed("resizing the terminal"))
        })
    }

    fn kill(&self) {
        self.shell.hang_up();
    }

    #[cfg(test)]
    fn holds_tty(&self) -> bool {
        self.tty.lock().is_some()
    }
}

/// A descriptor of `master` to write to. Not portable-pty's own writer,
/// which types an end of line and of file as it closes: whatever its shell
/// left reading the terminal would take them.
fn writer_of(master: &dyn MasterPty) -> Result<std::fs::File> {
    let fd = master
        .as_raw_fd()
        .ok_or_else(|| eyre::eyre!("the terminal has no descriptor"))?;
    // SAFETY: the master's own descriptor, open while it is.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    Ok(fd
        .try_clone_to_owned()
        .context("writing the terminal")?
        .into())
}

impl Drop for Local {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Terminal output with escape sequences removed and blank runs collapsed,
/// for reading rather than rendering.
pub fn plain_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // CSI: parameters, then one final byte in @..~
                Some('[') => {
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ST
                Some(']') => {
                    while let Some(n) = chars.next() {
                        if n == '\x07' || (n == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {}
            c if c == '\n' || c == '\t' || !c.is_control() => out.push(c),
            _ => {}
        }
    }
    let mut kept: Vec<&str> = Vec::new();
    for line in out.lines().map(str::trim_end) {
        if !(line.is_empty() && kept.last().is_some_and(|l| l.is_empty())) {
            kept.push(line);
        }
    }
    kept.join("\n").trim().to_string()
}

/// The end of what a terminal shows (`text`, as [`Pty::text`] gives it) as
/// plain text: its last `lines` lines.
pub fn shown_end(text: &str, lines: usize) -> String {
    let plain = plain_text(text.as_bytes());
    let from = plain
        .match_indices('\n')
        .rev()
        .nth(lines.saturating_sub(1))
        .map_or(0, |(i, _)| i + 1);
    plain[from..].to_string()
}

/// portable-pty reports `anyhow` errors; carry their text into eyre, with
/// what is under it: one of a handle it couldn't copy says why only there.
fn failed<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> eyre::Report + '_ {
    move |e| eyre::eyre!("{what}: {e:#}")
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sh(script: &str) -> Spawn {
        Spawn {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: std::env::temp_dir(),
            env: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
        }
    }

    fn spawn(script: &str) -> (Arc<Pty>, oneshot::Receiver<Exit>) {
        let (pty, exit) = Pty::spawn(&sh(script), 80, 24, 100).unwrap();
        (Arc::new(pty), exit)
    }

    fn open_files() -> usize {
        std::fs::read_dir("/dev/fd").unwrap().count()
    }

    /// How long a test waits for something to come about.
    pub(crate) const WITHIN: Duration = Duration::from_secs(5);

    /// What `f` comes to once it comes to something, asked every 20 ms for
    /// up to `within`.
    pub(crate) async fn eventually<T, F, Fut>(within: Duration, mut f: F) -> Option<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        let until = Instant::now() + within;
        loop {
            if let Some(found) = f().await {
                return Some(found);
            }
            if Instant::now() >= until {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// How many files this process has open once that stops changing, or
    /// [`WITHIN`] on: `None` where other tests run in the same process (all
    /// but nextest), so the count can't tell what this one's terminals hold.
    pub(crate) async fn open_files_settled() -> Option<usize> {
        std::env::var_os("NEXTEST")?;
        let until = Instant::now() + WITHIN;
        let mut was = open_files();
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = open_files();
            if now == was || Instant::now() >= until {
                return Some(now);
            }
            was = now;
        }
    }

    /// That this process's open files come back down to `before` (from
    /// [`open_files_settled`]).
    pub(crate) async fn assert_open_files_back_to(before: Option<usize>, what: &str) {
        let Some(before) = before else {
            return;
        };
        let down = eventually(WITHIN, || async { (open_files() <= before).then_some(()) }).await;
        assert!(
            down.is_some(),
            "{what}: {} files open, {before} before",
            open_files()
        );
    }

    /// Whether `pty` gives up its side of the terminal.
    pub(crate) async fn gives_up_its_tty(pty: &Pty) -> bool {
        eventually(WITHIN, || async { (!pty.holds_tty()).then_some(()) })
            .await
            .is_some()
    }

    pub(crate) fn runs(pid: u32) -> bool {
        // SAFETY: kill with no signal only asks.
        unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), 0) == 0 }
    }

    pub(crate) fn end(pid: u32) {
        // SAFETY: a process this test started, still running or not yet
        // reaped, so its number is still its own.
        unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), libc::SIGKILL) };
    }

    /// The number after `name=` on the terminal's screen, once `up` shows.
    pub(crate) async fn number(pty: &Pty, name: &str) -> u32 {
        let text = wait_for(pty, "up").await;
        text.lines()
            .find_map(|l| l.trim().strip_prefix(name)?.strip_prefix('='))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no {name} in {text:?}"))
    }

    pub(crate) async fn wait_for(pty: &Pty, needle: &str) -> String {
        eventually(WITHIN, || async {
            let text = pty.text();
            text.contains(needle).then_some(text)
        })
        .await
        .unwrap_or_else(|| panic!("terminal never showed {needle:?}"))
    }

    /// Output frames until `needle` shows up in them.
    async fn read_until(rx: &mut broadcast::Receiver<Frame>, needle: &str) -> String {
        let mut seen = String::new();
        while !seen.contains(needle) {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("output in time")
            {
                Ok(Frame::Bytes(b)) => seen.push_str(&String::from_utf8_lossy(&b)),
                Ok(_) => {}
                Err(e) => panic!("{e}"),
            }
        }
        seen
    }

    fn snapshot_of(frames: &[Frame]) -> String {
        frames
            .iter()
            .find_map(|f| match f {
                Frame::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
                _ => None,
            })
            .unwrap()
    }

    /// The tests' allocator: the system's, but a child of the process
    /// [`WATCHED`] that allocates or frees between its fork and its program
    /// ends there, with [`ALLOCATED`].
    struct Watching;

    /// 0 watches none.
    static WATCHED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    const ALLOCATED: u8 = 97;

    #[global_allocator]
    static ALLOCATOR: Watching = Watching;

    impl Watching {
        fn look() {
            let watched = WATCHED.load(Ordering::Relaxed);
            if watched != 0 && watched != std::process::id() {
                // SAFETY: ends this child at once, running nothing more.
                unsafe { libc::_exit(ALLOCATED.into()) };
            }
        }
    }

    // SAFETY: the system's allocator, asked as it is.
    unsafe impl std::alloc::GlobalAlloc for Watching {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            Self::look();
            std::alloc::System.alloc(layout)
        }

        unsafe fn dealloc(&self, at: *mut u8, layout: std::alloc::Layout) {
            Self::look();
            std::alloc::System.dealloc(at, layout);
        }

        unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
            Self::look();
            std::alloc::System.alloc_zeroed(layout)
        }

        unsafe fn realloc(&self, at: *mut u8, was: std::alloc::Layout, size: usize) -> *mut u8 {
            Self::look();
            std::alloc::System.realloc(at, was, size)
        }
    }

    /// A lock another thread held at the fork stays held in the child, and on
    /// a Mac meeting the allocator's gets it killed, its start said to have
    /// worked (DW-1335).
    #[tokio::test]
    async fn a_program_starts_with_nothing_allocated_after_the_fork() {
        WATCHED.store(std::process::id(), Ordering::Relaxed);
        let started = Pty::spawn(&sh("exit 3"), 80, 24, 10);
        WATCHED.store(0, Ordering::Relaxed);
        let (_pty, exit) = started.unwrap();
        let code = tokio::time::timeout(WITHIN, exit).await.unwrap().unwrap();
        assert_eq!(code, Some(3), "{ALLOCATED} is a child that allocated");
    }

    /// The last one's exec is what fails, which only the child can tell.
    #[tokio::test]
    async fn a_program_that_cant_start_is_told_as_failed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, first: &str, mode: u32| {
            let at = dir.path().join(name);
            std::fs::write(&at, first).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode)).unwrap();
            at
        };
        for program in [
            PathBuf::from("/no/such/program"),
            PathBuf::from("no-such-program"),
            script("not-executable", "#!/bin/sh\n", 0o644),
            script("no-interpreter", "#!/no/such/interpreter\n", 0o755),
        ] {
            let spec = Spawn {
                program: program.clone(),
                ..sh("")
            };
            let told = Pty::spawn(&spec, 80, 24, 10).err();
            assert!(told.is_some(), "{} started", program.display());
        }
    }

    #[tokio::test]
    async fn a_program_has_none_of_what_its_starter_left_open() {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open("/dev/null").unwrap();
        // Open to whatever this process runs, unless it is marked.
        // SAFETY: a number of this test's own.
        let left = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 100) };
        assert!(left >= 100);
        let look = format!("[ -e /dev/fd/{left} ]");
        let plain = std::process::Command::new("/bin/sh")
            .args(["-c", &look])
            .status()
            .unwrap();
        assert!(plain.success(), "the look itself can't see it");
        let (_pty, exit) = Pty::spawn(&sh(&look), 80, 24, 10).unwrap();
        let code = tokio::time::timeout(WITHIN, exit).await.unwrap().unwrap();
        unsafe { libc::close(left) };
        assert_eq!(code, Some(1), "it has {left} open");
    }

    #[tokio::test]
    async fn a_program_that_asked_is_told_the_terminal_turned_light() {
        let (quiet, _q) = spawn("stty raw -echo; printf 'ready'; sleep 5");
        wait_for(&quiet, "ready").await;
        assert!(
            !quiet.tell_ground(crate::vt::Ground::Light, false),
            "a program that didn't ask is sent nothing: its shell would echo it"
        );
        let (pty, _exit) = spawn(
            "stty raw -echo; printf '\\033[?2031hready\\r\\n'; head -c 9 | od -An -c | tr -d ' '; sleep 5",
        );
        wait_for(&pty, "ready").await;
        assert!(pty.tell_ground(crate::vt::Ground::Light, false));
        wait_for(&pty, "033[?997;2n").await;
    }

    #[tokio::test]
    async fn a_shell_at_its_prompt_is_never_told_though_its_program_asked() {
        // The program asked, then left the shell in the foreground (it
        // crashed): the notice would be typed at the prompt.
        let (shell, _s) = spawn(
            "stty raw -echo; printf '\\033[?2031hready\\r\\n'; read x; printf 'typed:%s\\r\\n' \"$x\"; sleep 5",
        );
        wait_for(&shell, "ready").await;
        assert!(!shell.tell_ground(crate::vt::Ground::Light, true));
        // A program in the foreground of it (job control on) is told.
        let (pty, _exit) = spawn(
            "set -m; stty raw -echo; printf '\\033[?2031hready\\r\\n'; head -c 9 | od -An -c | tr -d ' '; sleep 5",
        );
        wait_for(&pty, "ready").await;
        let mut told = false;
        for _ in 0..50 {
            // Until the pipeline is the foreground job.
            if pty.tell_ground(crate::vt::Ground::Light, true) {
                told = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(told);
        wait_for(&pty, "033[?997;2n").await;
    }

    #[tokio::test]
    async fn an_ended_terminal_gives_up_its_files_while_it_is_still_kept() {
        let (_warm, exit) = spawn("exit 0");
        exit.await.unwrap();
        let before = open_files_settled().await;
        let (pty, exit) = spawn("printf 'last words\\n'; exit 4");
        assert_eq!(exit.await.unwrap(), Some(4));
        assert!(gives_up_its_tty(&pty).await);
        assert_open_files_back_to(before, "an ended terminal").await;
        assert!(pty.text().contains("last words"));
        assert!(pty.write(b"x").is_err());
        pty.resize(100, 30).unwrap();
    }

    #[tokio::test]
    async fn a_terminal_let_go_of_while_it_runs_is_typed_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let typed = dir.path().join("typed");
        let (pty, _exit) = spawn(&format!(
            "trap '' HUP; echo up; read l && echo typed > {}; sleep 3",
            typed.display()
        ));
        wait_for(&pty, "up").await;
        let pid = pty.pid().unwrap();
        drop(pty);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let was_typed = typed.exists();
        if runs(pid) {
            end(pid);
        }
        assert!(!was_typed, "the program read a line no one typed");
    }

    /// A shell that exits by itself, leaving a job reading its terminal:
    /// the job is typed nothing as the terminal is given up.
    #[tokio::test]
    async fn what_an_ended_shell_left_reading_its_terminal_is_typed_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let typed = dir.path().join("typed");
        let (pty, exit) = spawn(&format!(
            "exec 3<&0; (trap '' HUP; read l <&3 && echo typed > {}) & echo \"job=$!\"; sleep 0.5; echo up",
            typed.display()
        ));
        let job = number(&pty, "job").await;
        assert_eq!(exit.await.unwrap(), Some(0));
        let given_up = gives_up_its_tty(&pty).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let was_typed = typed.exists();
        let ran = runs(job);
        if ran {
            end(job);
        }
        assert!(given_up);
        // macOS takes the terminal from what is left when its shell ends.
        assert!(ran || cfg!(not(target_os = "linux")), "the job was gone");
        assert!(!was_typed, "the job read a line no one typed");
    }

    #[tokio::test]
    async fn output_lands_on_the_screen_and_exit_code_is_reported() {
        let (pty, exit) = spawn("printf 'hello desk\\n'; exit 3");
        wait_for(&pty, "hello desk").await;
        assert_eq!(exit.await.unwrap(), Some(3));
    }

    #[tokio::test]
    async fn input_reaches_the_process_and_output_streams_to_attached_viewers() {
        let (pty, _exit) = spawn("read line; echo \"got:$line\"");
        let (viewer, _, mut rx) = pty.attach();
        assert!(viewer.input(b"ping\r").unwrap());
        read_until(&mut rx, "got:ping").await;
    }

    #[test]
    fn a_split_escape_sequences_tail_within_its_window_stamps_nothing() {
        let (key, esc) = keyed(0, b"\x1b", 1_000);
        assert_eq!(
            (key, esc),
            (None, 1_000),
            "a lone Esc waits on what follows"
        );
        assert_eq!(esc_key(esc, 1_040), None);
        assert_eq!(keyed(esc, b"[I", 1_040), (None, 0));
        assert_eq!(keyed(esc, b"]11;rgb:0/0/0\x07", 1_050), (None, 0));
        assert_eq!(keyed(esc, b"OP", 1_010), (None, 0));
        assert_eq!(
            keyed(0, b"\x1b[I", 1_000),
            (None, 0),
            "whole, it never was a key"
        );
    }

    #[test]
    fn a_lone_esc_is_a_key_at_its_own_time() {
        // Nothing within the window: read as a key once it has passed.
        assert_eq!(esc_key(1_000, 1_051), Some(1_000));
        // A key after it, in time or not.
        assert_eq!(keyed(1_000, b"a", 1_020), (Some(1_020), 0));
        assert_eq!(keyed(1_000, b"\r", 1_020).0, Some(1_020));
        // A tail too late is keys of its own, or a second Esc.
        assert_eq!(keyed(1_000, b"[I", 1_051), (Some(1_051), 0));
        assert_eq!(keyed(1_000, b"\x1b", 1_020), (Some(1_000), 1_020));
        // What isn't a key after it still makes it one.
        assert_eq!(keyed(1_000, b"\x1b[I", 1_020), (Some(1_000), 0));
        assert_eq!(keyed(0, b"", 1_020), (None, 0));
    }

    /// A screen busy with what its session said, its prompt at the end.
    fn screen(prompt: &str) -> String {
        let said: String = (0..40)
            .map(|i| format!("● ok: step {i} of the build is done, it's OK\n"))
            .collect();
        format!("{said}\n╭──────────────────────────────────────╮\n{prompt}\n╰──────────────────────────────────────╯\n  ? for shortcuts")
    }

    #[test]
    fn a_draft_is_shown_while_its_prompt_shows_its_start_or_end() {
        let draft = Draft::new(
            "About your questions: keep the old table, it still has rows from March, and drop the new one",
        );
        assert!(draft.shown_in(&screen(
            "│ > About your questions: keep the old table, it still │\n│ has rows from March, and drop the new one            │"
        )));
        assert!(draft.shown_in(&screen(
            "│ > …old table, it still has rows from March, and drop the new one │"
        )));
        assert!(draft.shown_in(&screen(
            "│ > About your questions: keep the old table, it still │"
        )));
        assert!(!draft.shown_in(&screen("│ > About your questions: keep the old │")));
        assert!(!draft.shown_in(&screen("│ >                                     │")));
    }

    #[test]
    fn a_long_paste_its_prompt_collapsed_is_shown() {
        let draft = Draft::new(&"Keep the old table. ".repeat(60));
        assert!(
            draft.shown_in(&screen("› [Pasted Content 1200 chars]")),
            "Codex"
        );
        assert!(
            draft.shown_in(&screen("│ > [Pasted text #1 +40 lines] │")),
            "Claude Code"
        );
        assert!(!draft.shown_in(&screen("│ >                                     │")));
    }

    #[test]
    fn a_draft_is_looked_for_in_its_prompt_not_in_what_was_said_above_it() {
        let draft = Draft::new("OK\nkeep the old table, and drop the new one");
        assert!(draft.shown_in(&screen("│ > OK                                  │\n│   keep the old table, and drop the new one │")));
        assert!(
            !draft.shown_in(&screen("│ >                                     │")),
            "cleared"
        );
        let short = Draft::new("ok!");
        assert!(short.shown_in(&screen("│ > ok!                                 │")));
        assert!(
            !short.shown_in(&screen("│ >                                     │")),
            "cleared"
        );
        assert!(
            !short.shown_in(&screen("│ > ok, and the docs                    │")),
            "not all of it"
        );
        let lines = Draft::new("Yes.\nGo ahead");
        assert!(lines.shown_in(&screen(
            "│ > Yes.                                │\n│   Go ahead                            │"
        )));
        assert!(
            !lines.shown_in(&screen("│ > Yes.                                │")),
            "not all of it"
        );
        assert!(
            !lines.shown_in(&screen("│ >                                     │")),
            "cleared"
        );
    }

    #[test]
    fn a_draft_with_no_letters_or_digits_is_looked_for_as_it_is() {
        let draft = Draft::new(" ? ");
        assert!(draft.shown_in(&screen("│ > ?                                   │")));
        assert!(
            !draft.shown_in(&screen("│ >                                     │")),
            "cleared"
        );
        let dots = Draft::new("...");
        assert!(dots.shown_in(&screen("│ > ...                                 │")));
        assert!(
            !dots.shown_in(&screen("│ > ..                                  │")),
            "not all of it"
        );
        assert!(
            !dots.shown_in(&screen("│ >                                     │")),
            "cleared"
        );
    }

    #[test]
    fn a_prompt_not_yet_drawn_keeps_a_draft() {
        assert!(Draft::new("ok").shown_in(""));
        assert!(Draft::new("ok").shown_in("\n\n   \n"));
    }

    #[tokio::test]
    async fn a_viewers_keys_stamp_its_terminal_and_a_turn_takes_its_draft() {
        let (pty, _exit) = spawn("sleep 30");
        let (viewer, _, _) = pty.attach();
        assert_eq!(pty.typed_at(), None);
        viewer.input(b"\x1b[I").unwrap();
        assert_eq!(pty.typed_at(), None, "the terminal's own report");
        viewer.input(b"\x1b").unwrap();
        viewer.input(b"a").unwrap();
        let typed = pty.typed_at().expect("Esc, then a key");
        assert!(chrono::Utc::now() - typed < chrono::Duration::seconds(5));
        pty.drafted("About it");
        assert!(pty.draft_at().is_some());
        pty.turn_started();
        assert_eq!(pty.draft_at(), None);
        assert!(pty.turned_at().is_some_and(|t| t >= typed));
        assert_eq!(
            pty.typed_at(),
            Some(typed),
            "the keystroke stays the wheel's"
        );
    }

    #[tokio::test]
    async fn attaching_mid_session_restores_the_screen_and_its_modes() {
        let (pty, _exit) = spawn(
            "printf 'before\\n\\033[?2004h\\033[?1004h\\033[?1049h\\033[2J\\033[Hin the app'; sleep 30",
        );
        wait_for(&pty, "in the app").await;
        let (_viewer, frames, _) = pty.attach();
        assert!(matches!(frames[0], Frame::Size { cols: 80, rows: 24 }));
        let snap = snapshot_of(&frames);
        for mode in [
            "\x1b[?2004h",
            "\x1b[?1004h",
            "\x1b[?1049h",
            "in the app",
            "before",
        ] {
            assert!(snap.contains(mode), "snapshot lacks {mode:?}");
        }
        pty.kill();
    }

    #[tokio::test]
    async fn only_the_active_viewers_keys_and_size_count() {
        let (pty, _exit) = spawn("stty -echo; while read line; do echo \"got:$line\"; done");
        let (first, frames, mut rx) = pty.attach();
        assert!(matches!(frames[1], Frame::Active(Some(id)) if id == first.id()));
        let (mirror, frames, _) = pty.attach();
        assert!(matches!(frames[1], Frame::Active(Some(id)) if id == first.id()));
        assert!(!mirror.input(b"from-mirror\r").unwrap());
        assert!(!mirror.resize(50, 10).unwrap());
        assert!(first.input(b"from-first\r").unwrap());
        let seen = read_until(&mut rx, "got:from-first").await;
        assert!(!seen.contains("from-mirror"));

        assert!(first.resize(100, 30).unwrap());
        assert_eq!(pty.screen().snapshot(false).0, 100);
        mirror.claim();
        assert!(!first.is_active());
        assert!(mirror.input(b"now-mirror\r").unwrap());
        assert!(!first.input(b"stale\r").unwrap());
        let seen = read_until(&mut rx, "got:now-mirror").await;
        assert!(!seen.contains("stale"));
        // Sizes go out to every viewer, in order with the output.
        mirror.resize(90, 20).unwrap();
        let size = loop {
            if let Frame::Size { cols, rows } = rx.recv().await.unwrap() {
                break (cols, rows);
            }
        };
        assert_eq!(size, (90, 20));
        // The first asked for 70x15 while mirroring; it gets that when the
        // active one goes and it takes over.
        assert!(!first.resize(70, 15).unwrap());
        drop(mirror);
        assert!(first.is_active());
        assert_eq!(pty.screen().snapshot(false).0, 70);
        assert!(first.input(b"first-again\r").unwrap());
        read_until(&mut rx, "got:first-again").await;
        drop(first);
        let (late, frames, _) = pty.attach();
        assert!(matches!(frames[1], Frame::Active(Some(id)) if id == late.id()));
        pty.kill();
    }

    #[tokio::test]
    async fn queries_are_answered_by_the_hub_only_while_no_viewer_is_active() {
        // Asks DA1 and prints what came back.
        let script =
            "stty raw -echo; printf '\\033[c'; dd bs=1 count=7 2>/dev/null | od -An -c; sleep 30";
        let (pty, _exit) = spawn(script);
        wait_for(&pty, "?   1   ;   2   c").await;
        pty.kill();

        let (pty, _exit) = spawn(&format!("sleep 1; {script}"));
        let (viewer, _, mut rx) = pty.attach();
        read_until(&mut rx, "\x1b[c").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !pty.text().contains("?   1"),
            "the active viewer answers, not the hub"
        );
        viewer.input(b"\x1b[?6;4c").unwrap();
        wait_for(&pty, "6   ;   4   c").await;
        pty.kill();
    }

    /// Goes nowhere.
    struct Null;

    impl Io for Null {
        fn write(&self, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn resize(&self, _: u16, _: u16) -> Result<()> {
            Ok(())
        }
        fn kill(&self) {}
    }

    #[tokio::test]
    async fn a_viewer_that_falls_behind_is_resynced_with_the_screen() {
        let screen = Screen::new(40, 10, 100, None);
        let pty = Arc::new(Pty::from_parts(Arc::clone(&screen), Box::new(Null), None));
        screen.push(b"row 0\r\n");
        let (viewer, _, mut rx) = pty.attach();
        for i in 1..3000 {
            screen.push(format!("row {i}\r\n").as_bytes());
        }
        // Half an escape sequence is where the viewer's bytes stop.
        screen.push(b"done\x1b[3");
        screen.push(b"1mred");
        let lagged = loop {
            match rx.recv().await {
                Err(broadcast::error::RecvError::Lagged(n)) => break n,
                Ok(_) => {}
                Err(e) => panic!("{e}"),
            }
        };
        assert!(lagged > 0);
        let (frames, _rx) = viewer.resync();
        let snap = snapshot_of(&frames);
        assert!(snap.starts_with('\x18'));
        assert!(snap.contains("row 2999") && snap.contains("done\x1b[31mred"));
        assert!(!snap.contains("row 0\r"), "a resync doesn't resend history");
    }

    #[test]
    fn a_blind_screen_takes_nothing_in_but_still_answers_what_its_program_waits_on() {
        // A seen one leaves the kitty query to xterm.js, blind or not.
        let seen = Screen::new(80, 24, 100, None);
        seen.blind.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            seen.push(b"\x1b[?u\x1b[c").as_deref(),
            Some(&b"\x1b[?1;2c"[..])
        );
        let screen = Screen::with(80, 24, 100, None, true);
        screen
            .blind
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let replies = screen.push(
            b"Token: secret-123\x1b[6n more \x1b[c\x1b[0c\x1b[5n\x1b]10;?\x07\x1b]11;?\x1b\\\x1b[?u\x1b[>1u\x1b]12;?\x07",
        );
        assert_eq!(
            replies.as_deref(),
            Some(
                &b"\x1b[1;1R\x1b[?1;2c\x1b[?1;2c\x1b]10;rgb:ffff/ffff/ffff\x1b\\\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[?0u"[..]
            )
        );
        // Devin's own, as 3000.12.57 asks them before its code prompt.
        let devin = include_bytes!("../fixtures/devin/3-manual.bin");
        let replies = screen.push(devin).unwrap();
        assert_eq!(
            replies,
            [BLIND_FOREGROUND, BLIND_BACKGROUND].concat().repeat(2),
            "{}",
            String::from_utf8_lossy(&replies)
        );
        // A query cut in two is answered once it is whole, and only then.
        assert_eq!(screen.push(b"code: abc\x1b]1"), None);
        assert_eq!(screen.push(b"1;?").as_deref(), None);
        assert_eq!(screen.push(b"\x07").as_deref(), Some(BLIND_BACKGROUND));
        assert_eq!(screen.push(b"x\x1b["), None);
        assert_eq!(screen.push(b"?u").as_deref(), Some(&b"\x1b[?0u"[..]));
        // What is kept between chunks is only ever a query's start.
        assert_eq!(screen.push(b"secret\x1b"), None);
        assert_eq!(screen.blind_tail.lock().as_slice(), b"\x1b");
        assert_eq!(screen.push(b"secret-789"), None);
        assert!(screen.blind_tail.lock().is_empty());
        // Its own answer, echoed back, is never answered.
        assert_eq!(screen.push(b"\x1b[?0u"), None);
        assert!(!screen.text().contains("secret"), "{}", screen.text());
        assert_eq!(screen.push(b"secret-456"), None);
        assert!(screen.text().trim().is_empty());
        // A viewer never sees blind output, so the hub answers even then.
        screen.core.lock().active = Some(1);
        assert_eq!(screen.push(b"\x1b[6n").as_deref(), Some(&b"\x1b[1;1R"[..]));
    }

    #[tokio::test]
    async fn an_unseen_terminal_answers_colours_and_kitty_flags_and_reads_its_screen() {
        // Asks Devin's colour queries, and (for robustness: the recording
        // has none) the kitty flags and DA1, and prints what came back.
        let script = "stty raw -echo; printf 'Hi\\033]10;?\\007\\033]11;?\\007\\033[?u\\033[c'; \
             dd bs=1 count=62 2>/dev/null | od -An -c | tr -d ' \\n'; sleep 30";
        let (pty, _exit) = Pty::spawn_unseen(&sh(script), 120, 10, 0).unwrap();
        let said = wait_for(&pty, "?1;2c").await;
        assert!(
            said.contains(
                "033]10;rgb:ffff/ffff/ffff033\\033]11;rgb:0000/0000/0000033\\033[?0u033[?1;2c"
            ),
            "{said}"
        );
        assert!(said.starts_with("Hi"), "{said}");
        pty.kill();
        // A terminal a person is shown leaves the kitty query to them.
        let seen = Screen::new(80, 24, 0, None);
        assert_eq!(seen.push(b"\x1b[?u\x1b]10;?\x07"), None);
    }

    #[test]
    fn plain_text_drops_escapes_and_blank_runs() {
        let raw = b"\x1b[2J\x1b[38;5;208m\xe2\x97\x8f Bash\x1b[0m(cargo test)\r\n\r\n\r\n\x1b]0;title\x07done  \r\n";
        assert_eq!(plain_text(raw), "\u{25cf} Bash(cargo test)\n\ndone");
    }

    #[tokio::test]
    async fn kill_ends_the_process_and_tells_viewers() {
        let (pty, exit) = spawn("sleep 30");
        let (_viewer, _, mut rx) = pty.attach();
        pty.kill();
        tokio::time::timeout(Duration::from_secs(5), exit)
            .await
            .expect("exit after kill")
            .unwrap();
        loop {
            if let Frame::Exit = rx.recv().await.unwrap() {
                break;
            }
        }
    }

    /// Real Claude Code with no viewer attached: the hub's answers get it
    /// past its terminal probes. Run with DESK_REAL_CLAUDE=<path to claude>.
    #[tokio::test]
    #[ignore = "needs a real Claude Code: DESK_REAL_CLAUDE=<path>"]
    async fn real_claude_code_starts_with_no_viewer_attached() {
        let Ok(claude) = std::env::var("DESK_REAL_CLAUDE") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let env: BTreeMap<String, String> = std::env::vars()
            .filter(|(k, _)| !k.starts_with("CLAUDE"))
            .chain([("TERM".to_string(), "xterm-256color".to_string())])
            .collect();
        let spec = Spawn {
            program: claude.into(),
            args: vec![],
            cwd: dir.path().into(),
            env,
        };
        let started = std::time::Instant::now();
        let (pty, _exit) = Pty::spawn(&spec, 120, 40, 100).unwrap();
        let mut shown = String::new();
        for _ in 0..300 {
            shown = pty.text();
            if shown.to_lowercase().contains("trust") || shown.contains('>') {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        eprintln!("first screen after {:?}:\n{shown}", started.elapsed());
        pty.kill();
        assert!(!shown.trim().is_empty(), "Claude Code drew nothing");
    }
}
