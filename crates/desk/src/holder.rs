//! The PTY holder: a small long-lived process (`workforce desk-pty-holder`)
//! that owns Desk's terminals so they outlive the hub. The hub starts every
//! terminal through it and, after a restart, takes back the ones still
//! running, screens and all.
//!
//! Protocol, over a unix socket only its owner can open: frames of
//! `[u32 length][u32 header length][header JSON][payload]`, big-endian. The
//! header is a [`Msg`]; output, input and snapshots carry their bytes as the
//! payload. The first frame is `hello {version, token}`; the holder answers
//! `welcome` or `denied` and closes.
//!
//! The holder keeps each terminal's screen (as the hub does, [`crate::vt`]),
//! so an attaching hub is sent a snapshot and then the output. While no hub
//! is attached to a terminal the holder answers its queries; a terminal
//! that ends with no hub attached is kept, exit code and all, until a hub
//! has seen it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::open_files;

use crate::pty::{Exit, Frame, Io, Pty, Screen, Spawn, Viewer};

pub const PROTOCOL_VERSION: u32 = 1;
/// The environment variable the holder reads its token from.
pub const TOKEN_ENV: &str = "WORKFORCE_PTY_HOLDER_TOKEN";
const MAX_FRAME: usize = 16 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub(crate) enum Msg {
    Hello {
        version: u32,
        token: String,
    },
    Welcome {
        version: u32,
    },
    Denied {
        error: String,
    },
    Spawn {
        req: u64,
        id: Uuid,
        spec: Spawn,
        cols: u16,
        rows: u16,
        history: usize,
        meta: Value,
    },
    Spawned {
        req: u64,
        id: Uuid,
        pid: Option<u32>,
    },
    Failed {
        req: u64,
        error: String,
    },
    List {
        req: u64,
    },
    Listing {
        req: u64,
        ptys: Vec<Held>,
    },
    /// Subscribe: a `snapshot`, then `output` until `exited`.
    Attach {
        id: Uuid,
    },
    /// Payload: the screen, with its history.
    Snapshot {
        id: Uuid,
        cols: u16,
        rows: u16,
    },
    /// Payload: what the terminal wrote.
    Output {
        id: Uuid,
    },
    /// Payload: what to type.
    Input {
        id: Uuid,
    },
    Resize {
        id: Uuid,
        cols: u16,
        rows: u16,
    },
    Kill {
        id: Uuid,
    },
    Exited {
        id: Uuid,
        code: Option<u32>,
    },
    /// No such terminal.
    Gone {
        id: Uuid,
    },
    /// Forget an ended terminal.
    Reap {
        id: Uuid,
    },
}

/// A terminal the holder has, as `list` reports it. `meta` is whatever the
/// hub gave at spawn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Held {
    pub id: Uuid,
    pub pid: Option<u32>,
    pub meta: Value,
    pub cols: u16,
    pub rows: u16,
    pub exited: bool,
    pub code: Option<u32>,
}

pub(crate) fn encode(msg: &Msg, payload: &[u8]) -> Vec<u8> {
    let header = serde_json::to_vec(msg).expect("a message always serialises");
    let total = 4 + header.len() + payload.len();
    let mut out = Vec::with_capacity(4 + total);
    out.extend_from_slice(&u32::try_from(total).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(
        &u32::try_from(header.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    out.extend_from_slice(&header);
    out.extend_from_slice(payload);
    out
}

/// The next frame, or `None` at a clean end of stream.
pub(crate) async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<(Msg, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let total = u32::from_be_bytes(len) as usize;
    if !(4..=MAX_FRAME).contains(&total) {
        eyre::bail!("a frame of {total} bytes");
    }
    let mut body = vec![0u8; total];
    r.read_exact(&mut body).await?;
    let header_len = u32::from_be_bytes(body[..4].try_into().expect("4 bytes")) as usize;
    if header_len > total - 4 {
        eyre::bail!("a header longer than its frame");
    }
    let msg = serde_json::from_slice(&body[4..4 + header_len]).context("reading a frame header")?;
    Ok(Some((msg, body.split_off(4 + header_len))))
}

/// Whether the two tokens are equal, in time that doesn't depend on where
/// they differ.
pub(crate) fn same_token(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether the peer runs as this process's user; `None` when it hung up
/// before it could be asked (another holder checking the socket is in use).
fn same_user(stream: &UnixStream) -> Option<bool> {
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    stream.peer_cred().ok().map(|c| c.uid() == me)
}

// ---------------------------------------------------------------- holder

struct Entry {
    pty: Arc<Pty>,
    meta: Value,
    exit: watch::Receiver<Option<Exit>>,
}

struct HolderState {
    token: String,
    ptys: Mutex<HashMap<Uuid, Entry>>,
}

/// Prepares `socket`'s folder (owner-only) and clears a stale socket.
/// `Ok(false)` when a holder already answers there.
async fn claim_socket(socket: &Path) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    if UnixStream::connect(socket).await.is_ok() {
        return Ok(false);
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    match std::fs::remove_file(socket) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    Ok(true)
}

/// Serves the holder on `socket` until `cancel`, then ends every terminal
/// it holds. Returns at once, successfully, when another holder already
/// serves there.
pub async fn serve(socket: &Path, token: &str, cancel: CancellationToken) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if token.len() < 16 {
        eyre::bail!("the holder's token must be at least 16 characters");
    }
    // macOS keeps a socket's path in 104 bytes, its NUL included.
    if socket.as_os_str().len() > 103 {
        eyre::bail!(
            "{} is too long for a unix socket ({} bytes; at most 103)",
            socket.display(),
            socket.as_os_str().len()
        );
    }
    if !claim_socket(socket).await? {
        tracing::info!(socket = %socket.display(), "a PTY holder is already running");
        return Ok(());
    }
    // Two holders starting at once: only the one holding the lock serves,
    // so neither unlinks the other's socket. Held until this returns.
    let Some(_lock) = lock_beside(socket)? else {
        tracing::info!(socket = %socket.display(), "another PTY holder is starting");
        return Ok(());
    };
    let listener =
        UnixListener::bind(socket).with_context(|| format!("listening on {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    // Beside the socket, for whoever must replace this holder (a new
    // protocol version) to find it.
    let pid_file = pid_file(socket);
    std::fs::write(&pid_file, format!("{}\n", std::process::id()))?;
    tracing::info!(socket = %socket.display(), "PTY holder listening");
    let state = Arc::new(HolderState {
        token: token.to_string(),
        ptys: Mutex::new(HashMap::new()),
    });
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => match same_user(&stream) {
                    Some(true) => {
                        tokio::spawn(connection(Arc::clone(&state), stream, cancel.clone()));
                    }
                    Some(false) => tracing::warn!("PTY holder refused a connection from another user"),
                    None => tracing::debug!("a connection closed before it was checked"),
                },
                Err(e) => tracing::warn!(error = %e, "PTY holder accept failed"),
            },
        }
    }
    let ptys: Vec<_> = state.ptys.lock().drain().map(|(_, e)| e.pty).collect();
    tracing::info!(
        count = ptys.len(),
        "PTY holder stopping; ending its terminals"
    );
    ptys.iter().for_each(|p| p.kill());
    // This process ends next, and what sees them out with it.
    let until = tokio::time::Instant::now() + crate::pty::ENDED_WITHIN;
    while ptys.iter().any(|p| !p.reaped()) && tokio::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = std::fs::remove_file(socket);
    let _ = std::fs::remove_file(pid_file);
    Ok(())
}

/// An exclusive lock on `<socket>.lock`; `None` when another process has it.
fn lock_beside(socket: &Path) -> Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(socket.with_extension("lock"))?;
    // SAFETY: flock on a descriptor this function owns.
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    Ok(locked.then_some(file))
}

/// Where a holder serving `socket` writes its process id.
pub fn pid_file(socket: &Path) -> PathBuf {
    socket.with_extension("pid")
}

/// `workforce pty-holder`: detaches from whoever started it (its own
/// session, so it outlives the supervisor restarting the hub, and SIGHUP is
/// ignored), and serves until SIGTERM or SIGINT, which end its terminals.
/// `token` is what it requires of every client; the caller reads it from
/// [`TOKEN_ENV`], which Desk Helper hands over on a pipe, never in the
/// environment.
pub async fn run(socket: &Path, token: &str) -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};

    // Each running terminal takes three of them, and a Mac app starts with
    // 256. Its terminals' programs get the original limit back.
    match open_files::raise(open_files::SERVER) {
        Ok(limit) => tracing::info!(
            from = limit.from,
            to = limit.to,
            "the PTY holder's open files limit"
        ),
        Err(error) => tracing::warn!(
            %error,
            "the PTY holder's open files limit could not be raised; it may run out of open files"
        ),
    }

    // SAFETY: setsid has no preconditions; it fails harmlessly when this
    // process already leads a group.
    if unsafe { libc::setsid() } == -1 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "PTY holder could not start its own session; it ends with its starter's process group"
        );
    }
    let mut hup = signal(SignalKind::hangup())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = hup.recv() => tracing::info!("PTY holder ignores SIGHUP"),
                _ = term.recv() => break,
                _ = int.recv() => break,
            }
        }
        stop.cancel();
    });
    serve(socket, token, cancel).await
}

async fn connection(state: Arc<HolderState>, stream: UnixStream, cancel: CancellationToken) {
    let (mut rd, mut wr) = stream.into_split();
    let hello = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut rd)).await;
    let denied = match hello {
        Ok(Ok(Some((Msg::Hello { version, token }, _)))) => {
            if !same_token(&token, &state.token) {
                Some("wrong token".to_string())
            } else if version != PROTOCOL_VERSION {
                Some(format!(
                    "this holder speaks protocol {PROTOCOL_VERSION}, not {version}"
                ))
            } else {
                None
            }
        }
        _ => Some("expected hello".to_string()),
    };
    if let Some(error) = denied {
        tracing::warn!(%error, "PTY holder refused a client");
        let _ = wr.write_all(&encode(&Msg::Denied { error }, &[])).await;
        return;
    }
    let (out, mut queue) = mpsc::channel::<Vec<u8>>(256);
    let writer = tokio::spawn(async move {
        while let Some(frame) = queue.recv().await {
            if wr.write_all(&frame).await.is_err() {
                return;
            }
        }
    });
    let _ = out
        .send(encode(
            &Msg::Welcome {
                version: PROTOCOL_VERSION,
            },
            &[],
        ))
        .await;
    // The tasks forwarding each terminal's output to this client. Each has
    // the client's viewer (so, while it is attached, the holder leaves
    // queries to it), and with it the terminal: both go when the task ends,
    // not when the client hangs up, which can be days later (DW-1335).
    let mut attached: HashMap<Uuid, tokio::task::JoinHandle<()>> = HashMap::new();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => break,
            next = read_frame(&mut rd) => next,
        };
        let frame = match next {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(e) => {
                tracing::debug!(error = %e, "PTY holder client sent a bad frame");
                break;
            }
        };
        let reply = match frame {
            (
                Msg::Spawn {
                    req,
                    id,
                    spec,
                    cols,
                    rows,
                    history,
                    meta,
                },
                _,
            ) => Some(match spawn(&state, id, &spec, cols, rows, history, meta) {
                Ok(pid) => Msg::Spawned { req, id, pid },
                Err(e) => Msg::Failed {
                    req,
                    error: format!("{e:#}"),
                },
            }),
            (Msg::List { req }, _) => Some(Msg::Listing {
                req,
                ptys: list(&state),
            }),
            (Msg::Attach { id }, _) => {
                let found = state
                    .ptys
                    .lock()
                    .get(&id)
                    .map(|e| (Arc::clone(&e.pty), e.exit.clone()));
                match found {
                    Some((pty, exit)) => {
                        if let Some(old) = attached.remove(&id) {
                            detach(old).await;
                        }
                        attached.retain(|_, task| !task.is_finished());
                        // Claimed, snapshotted and subscribed at once: output
                        // (a program's queries) can't fall between them.
                        let (viewer, first, rx) = pty.attach();
                        let task = tokio::spawn(forward(
                            Arc::clone(&state),
                            id,
                            (pty, viewer),
                            exit,
                            out.clone(),
                            (first, rx),
                        ));
                        attached.insert(id, task);
                        None
                    }
                    None => Some(Msg::Gone { id }),
                }
            }
            (Msg::Input { id }, input) => {
                if let Some(pty) = pty_of(&state, id) {
                    if let Err(e) = pty.write(&input) {
                        tracing::debug!(%id, error = %e, "PTY holder input dropped");
                    }
                }
                None
            }
            (Msg::Resize { id, cols, rows }, _) => {
                if let Some(pty) = pty_of(&state, id) {
                    let _ = pty.resize(cols, rows);
                }
                None
            }
            (Msg::Kill { id }, _) => {
                if let Some(pty) = pty_of(&state, id) {
                    pty.kill();
                }
                None
            }
            (Msg::Reap { id }, _) => {
                let mut ptys = state.ptys.lock();
                if ptys.get(&id).is_some_and(|e| e.exit.borrow().is_some()) {
                    ptys.remove(&id);
                }
                None
            }
            (other, _) => {
                tracing::debug!(?other, "PTY holder ignored a message");
                None
            }
        };
        if let Some(reply) = reply {
            if out.send(encode(&reply, &[])).await.is_err() {
                break;
            }
        }
    }
    for (_, task) in attached {
        detach(task).await;
    }
    drop(out);
    let _ = writer.await;
}

/// Ends a task forwarding a terminal's output, its viewer gone once this
/// returns.
async fn detach(task: tokio::task::JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

fn pty_of(state: &HolderState, id: Uuid) -> Option<Arc<Pty>> {
    state.ptys.lock().get(&id).map(|e| Arc::clone(&e.pty))
}

fn spawn(
    state: &Arc<HolderState>,
    id: Uuid,
    spec: &Spawn,
    cols: u16,
    rows: u16,
    history: usize,
    meta: Value,
) -> Result<Option<u32>> {
    if state.ptys.lock().contains_key(&id) {
        eyre::bail!("there is already a terminal {id}");
    }
    let (pty, exit) = Pty::spawn(spec, cols, rows, history)?;
    let pid = pty.pid();
    let (code_tx, code_rx) = watch::channel(None);
    tokio::spawn(async move {
        let code = exit.await.ok().flatten();
        let _ = code_tx.send(Some(code));
    });
    state.ptys.lock().insert(
        id,
        Entry {
            pty: Arc::new(pty),
            meta,
            exit: code_rx,
        },
    );
    tracing::info!(%id, ?pid, program = %spec.program.display(), "PTY holder started a terminal");
    if let Ok(files) = open_files::used() {
        if files.nearly_all() {
            tracing::warn!(
                open = files.open,
                limit = files.limit,
                terminals = state.ptys.lock().len(),
                "the PTY holder is close to its open files limit; past it no session or terminal can start"
            );
        }
    }
    Ok(pid)
}

fn list(state: &HolderState) -> Vec<Held> {
    let ptys = state.ptys.lock();
    let mut all: Vec<Held> = ptys
        .iter()
        .map(|(id, e)| {
            let (cols, rows, _) = e.pty.screen().snapshot(false);
            let exit = *e.exit.borrow();
            Held {
                id: *id,
                pid: e.pty.pid(),
                meta: e.meta.clone(),
                cols,
                rows,
                exited: exit.is_some(),
                code: exit.flatten(),
            }
        })
        .collect();
    all.sort_by_key(|h| h.id);
    all
}

/// Sends one terminal's screen and then its output to a client, a fresh
/// snapshot whenever the client falls behind, and its end — after which
/// the holder forgets it, since a hub has seen it. `_viewer` is the
/// client's: it is attached for as long as this runs.
async fn forward(
    state: Arc<HolderState>,
    id: Uuid,
    (pty, _viewer): (Arc<Pty>, Viewer),
    mut exit: watch::Receiver<Option<Exit>>,
    out: mpsc::Sender<Vec<u8>>,
    (first, mut rx): (Vec<Frame>, broadcast::Receiver<Frame>),
) {
    let snapshot = |pty: &Pty| {
        let (cols, rows, bytes, rx) = pty.screen().snapshot_and_subscribe(true);
        (encode(&Msg::Snapshot { id, cols, rows }, &bytes), rx)
    };
    let (mut cols, mut rows, mut bytes) = (0, 0, Vec::new());
    for frame in first {
        match frame {
            Frame::Size { cols: c, rows: r } => (cols, rows) = (c, r),
            Frame::Bytes(b) => bytes = b.to_vec(),
            _ => {}
        }
    }
    let snap = encode(&Msg::Snapshot { id, cols, rows }, &bytes);
    if out.send(snap).await.is_err() {
        return;
    }
    let output = |bytes: &[u8]| encode(&Msg::Output { id }, bytes);
    loop {
        tokio::select! {
            frame = rx.recv() => match frame {
                Ok(Frame::Bytes(b)) => {
                    if out.send(output(&b)).await.is_err() { return }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (again, fresh) = snapshot(&pty);
                    rx = fresh;
                    if out.send(again).await.is_err() { return }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            code = async { exit.wait_for(Option::is_some).await.map(|c| (*c).flatten()) } => {
                let code = code.unwrap_or(None);
                while let Ok(frame) = rx.try_recv() {
                    if let Frame::Bytes(b) = frame {
                        let _ = out.send(output(&b)).await;
                    }
                }
                if out.send(encode(&Msg::Exited { id, code }, &[])).await.is_ok() {
                    // Kept while what it left running is being ended, so a
                    // stopping holder waits for that too.
                    while !pty.reaped() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    state.ptys.lock().remove(&id);
                }
                return;
            }
        }
    }
}

// ---------------------------------------------------------------- client

/// The hub's connection to a holder.
#[derive(Clone)]
pub struct Holder(Arc<Client>);

struct Attached {
    screen: Arc<Screen>,
    history: usize,
    exit: Option<oneshot::Sender<Exit>>,
}

struct Client {
    out: mpsc::UnboundedSender<Vec<u8>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Msg>>>,
    attached: Mutex<HashMap<Uuid, Attached>>,
    next: AtomicU64,
    closed: CancellationToken,
}

impl Client {
    fn send(&self, msg: &Msg, payload: &[u8]) -> Result<()> {
        if self.closed.is_cancelled() {
            eyre::bail!("the PTY holder is gone");
        }
        self.out
            .send(encode(msg, payload))
            .map_err(|_| eyre::eyre!("the PTY holder is gone"))
    }

    fn dispatch(&self, msg: Msg, payload: Vec<u8>) {
        match msg {
            Msg::Spawned { req, .. } | Msg::Failed { req, .. } | Msg::Listing { req, .. } => {
                if let Some(tx) = self.pending.lock().remove(&req) {
                    let _ = tx.send(msg);
                }
            }
            Msg::Snapshot { id, cols, rows } => {
                let found = self
                    .attached
                    .lock()
                    .get(&id)
                    .map(|a| (Arc::clone(&a.screen), a.history));
                if let Some((screen, history)) = found {
                    screen.reset(cols, rows, history, &payload);
                }
            }
            Msg::Output { id } => {
                let screen = self.attached.lock().get(&id).map(|a| Arc::clone(&a.screen));
                if let Some(replies) = screen.and_then(|s| s.push(&payload)) {
                    let _ = self.send(&Msg::Input { id }, &replies);
                }
            }
            Msg::Exited { id, code } => self.ended(id, code),
            Msg::Gone { id } => self.ended(id, None),
            other => tracing::debug!(?other, "unexpected message from the PTY holder"),
        }
    }

    fn ended(&self, id: Uuid, code: Exit) {
        if let Some(mut a) = self.attached.lock().remove(&id) {
            a.screen.exited();
            if let Some(tx) = a.exit.take() {
                let _ = tx.send(code);
            }
        }
    }

    fn lost(&self) {
        self.closed.cancel();
        self.pending.lock().clear();
        let all: Vec<Uuid> = self.attached.lock().keys().copied().collect();
        for id in all {
            self.ended(id, None);
        }
    }
}

/// Keystrokes, sizes and kills for a terminal the holder has.
struct HeldIo {
    client: Arc<Client>,
    id: Uuid,
}

impl Io for HeldIo {
    fn write(&self, input: &[u8]) -> Result<()> {
        self.client.send(&Msg::Input { id: self.id }, input)
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.client.send(
            &Msg::Resize {
                id: self.id,
                cols,
                rows,
            },
            &[],
        )
    }

    fn kill(&self) {
        let _ = self.client.send(&Msg::Kill { id: self.id }, &[]);
    }
}

impl Holder {
    /// Connects and says hello; fails when nothing listens at `socket` or
    /// the holder turns the token or protocol down.
    pub async fn connect(socket: &Path, token: &str) -> Result<Self> {
        let stream = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(socket))
            .await
            .map_err(|_| eyre::eyre!("timed out"))?
            .with_context(|| format!("connecting to {}", socket.display()))?;
        let (mut rd, mut wr) = stream.into_split();
        wr.write_all(&encode(
            &Msg::Hello {
                version: PROTOCOL_VERSION,
                token: token.to_string(),
            },
            &[],
        ))
        .await?;
        match tokio::time::timeout(Duration::from_secs(5), read_frame(&mut rd))
            .await
            .map_err(|_| eyre::eyre!("the PTY holder didn't answer"))??
        {
            Some((Msg::Welcome { .. }, _)) => {}
            Some((Msg::Denied { error }, _)) => eyre::bail!("the PTY holder refused: {error}"),
            _ => eyre::bail!("the PTY holder answered something else"),
        }
        let (out, mut queue) = mpsc::unbounded_channel::<Vec<u8>>();
        let client = Arc::new(Client {
            out,
            pending: Mutex::new(HashMap::new()),
            attached: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            closed: CancellationToken::new(),
        });
        let closed = client.closed.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = closed.cancelled() => return,
                    frame = queue.recv() => match frame {
                        Some(frame) => if wr.write_all(&frame).await.is_err() { return },
                        None => return,
                    },
                }
            }
        });
        let reader = Arc::clone(&client);
        tokio::spawn(async move {
            loop {
                match read_frame(&mut rd).await {
                    Ok(Some((msg, payload))) => reader.dispatch(msg, payload),
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!(error = %e, "PTY holder connection failed");
                        break;
                    }
                }
            }
            // This hub hung up (it is stopping): the holder keeps the
            // terminals for the next hub, so nothing is lost or ended here.
            if reader.closed.is_cancelled() {
                tracing::debug!("hung up on the PTY holder; it keeps the terminals");
                reader.pending.lock().clear();
                return;
            }
            tracing::warn!("lost the PTY holder; its terminals are gone to this hub");
            reader.lost();
        });
        Ok(Self(client))
    }

    /// Hangs up; the holder keeps the terminals.
    pub fn close(&self) {
        self.0.closed.cancel();
    }

    pub fn is_connected(&self) -> bool {
        !self.0.closed.is_cancelled()
    }

    async fn request(&self, make: impl FnOnce(u64) -> Msg) -> Result<Msg> {
        let req = self.0.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.0.pending.lock().insert(req, tx);
        self.0.send(&make(req), &[])?;
        tokio::time::timeout(Duration::from_secs(30), rx)
            .await
            .map_err(|_| eyre::eyre!("the PTY holder didn't answer"))?
            .map_err(|_| eyre::eyre!("the PTY holder is gone"))
    }

    /// Every terminal the holder has.
    pub async fn list(&self) -> Result<Vec<Held>> {
        match self.request(|req| Msg::List { req }).await? {
            Msg::Listing { ptys, .. } => Ok(ptys),
            other => eyre::bail!("unexpected answer {other:?}"),
        }
    }

    /// Starts `spec` in the holder, tagged with `meta`, and attaches to it.
    pub async fn spawn(
        &self,
        spec: &Spawn,
        cols: u16,
        rows: u16,
        history: usize,
        meta: Value,
        palette: Option<crate::vt::Palette>,
    ) -> Result<(Pty, oneshot::Receiver<Exit>)> {
        let id = Uuid::new_v4();
        let answer = self
            .request(|req| Msg::Spawn {
                req,
                id,
                spec: spec.clone(),
                cols,
                rows,
                history,
                meta,
            })
            .await?;
        match answer {
            Msg::Spawned { pid, .. } => Ok(self.attach(id, pid, cols, rows, history, palette)),
            Msg::Failed { error, .. } => Err(not_started(error)),
            other => eyre::bail!("unexpected answer {other:?}"),
        }
    }

    /// Has the holder forget every terminal that has ended: for a hub that
    /// connects again while it runs, which has already counted what it lost
    /// as ended and asks for none of it. Those running carry on.
    pub async fn reap_ended(&self) -> Result<()> {
        for ended in self.list().await?.iter().filter(|h| h.exited) {
            self.reap(ended.id);
        }
        Ok(())
    }

    /// Takes back a terminal the holder kept: its screen comes with it.
    /// Its colour queries are answered from `palette`.
    pub fn adopt(
        &self,
        held: &Held,
        history: usize,
        palette: Option<crate::vt::Palette>,
    ) -> (Pty, oneshot::Receiver<Exit>) {
        self.attach(held.id, held.pid, held.cols, held.rows, history, palette)
    }

    fn attach(
        &self,
        id: Uuid,
        pid: Option<u32>,
        cols: u16,
        rows: u16,
        history: usize,
        palette: Option<crate::vt::Palette>,
    ) -> (Pty, oneshot::Receiver<Exit>) {
        let screen = Screen::new(cols, rows, history, palette);
        let (tx, rx) = oneshot::channel();
        self.0.attached.lock().insert(
            id,
            Attached {
                screen: Arc::clone(&screen),
                history,
                exit: Some(tx),
            },
        );
        if self.0.send(&Msg::Attach { id }, &[]).is_err() {
            self.0.ended(id, None);
        }
        let io = HeldIo {
            client: Arc::clone(&self.0),
            id,
        };
        (Pty::from_parts(screen, Box::new(io), pid), rx)
    }

    /// Ends a terminal by id (one the hub didn't take back).
    pub fn kill(&self, id: Uuid) {
        let _ = self.0.send(&Msg::Kill { id }, &[]);
    }

    /// Forgets a terminal that has ended.
    pub fn reap(&self, id: Uuid) {
        let _ = self.0.send(&Msg::Reap { id }, &[]);
    }
}

/// Why the holder couldn't start a terminal, for the person: in plain words
/// when it has no files left to open, what it said under them.
fn not_started(error: String) -> eyre::Report {
    let none_left = error.contains("Too many open files");
    let said = eyre::eyre!(error);
    match none_left {
        true => said.wrap_err(
            "Desk has too many terminals open to start another. Close sessions or terminals you don't need, then try again.",
        ),
        false => said,
    }
}

/// Where Desk's helper puts the holder's socket under its run folder.
pub fn socket_in(run_dir: &Path) -> PathBuf {
    run_dir.join("pty.sock")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pty::tests::{sh, wait_for};
    use serde_json::json;

    pub(crate) const TOKEN: &str = "a-holder-token-for-tests";

    /// A holder serving in this process on a short socket path.
    pub(crate) async fn holder() -> (tempfile::TempDir, PathBuf, CancellationToken) {
        let dir = tempfile::Builder::new()
            .prefix("h")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = dir.path().join("run").join("pty.sock");
        let cancel = CancellationToken::new();
        tokio::spawn({
            let (socket, cancel) = (socket.clone(), cancel.clone());
            async move { serve(&socket, TOKEN, cancel).await.unwrap() }
        });
        for _ in 0..100 {
            if Holder::connect(&socket, TOKEN).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (dir, socket, cancel)
    }

    #[tokio::test]
    async fn frames_round_trip_and_bad_ones_are_refused() {
        let frame = encode(&Msg::Output { id: Uuid::nil() }, b"\x1b[31mhi");
        let mut r = &frame[..];
        let (msg, payload) = read_frame(&mut r).await.unwrap().unwrap();
        assert!(matches!(msg, Msg::Output { id } if id.is_nil()));
        assert_eq!(payload, b"\x1b[31mhi");
        assert!(read_frame(&mut r).await.unwrap().is_none());
        let mut huge = &u32::MAX.to_be_bytes()[..];
        assert!(read_frame(&mut huge).await.is_err());
    }

    #[tokio::test]
    async fn the_wrong_token_and_a_second_holder_are_turned_away() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, socket, cancel) = holder().await;
        let err = Holder::connect(&socket, "not-the-token-at-all")
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("wrong token"), "{err}");
        let pid = std::fs::read_to_string(pid_file(&socket)).unwrap();
        assert_eq!(pid.trim(), std::process::id().to_string());
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(socket.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        // A second holder on the same socket leaves the first serving.
        serve(&socket, TOKEN, CancellationToken::new())
            .await
            .unwrap();
        assert!(Holder::connect(&socket, TOKEN).await.is_ok());
        cancel.cancel();
    }

    /// A held terminal has only the environment the hub asked for: none of
    /// the holder's own (its token among it), which here is this test's.
    #[tokio::test]
    async fn a_held_terminal_has_none_of_the_holders_environment() {
        let (_dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let mut spec = sh("env; echo env-done");
        spec.env.insert("ASKED_FOR".into(), "yes".into());
        let (pty, _exit) = client
            .spawn(&spec, 200, 50, 100, json!({ "kind": "terminal" }), None)
            .await
            .unwrap();
        let text = wait_for(&pty, "env-done").await;
        assert!(text.contains("ASKED_FOR=yes"), "{text}");
        assert!(text.contains("PATH=/usr/bin:/bin"), "{text}");
        // sh sets PWD, SHLVL and _; portable-pty always sets SHELL, from
        // the password database when the spec has none.
        for (k, _) in std::env::vars() {
            if spec.env.contains_key(&k) || ["PWD", "SHLVL", "_", "SHELL"].contains(&k.as_str()) {
                continue;
            }
            let set = format!("{k}=");
            assert!(
                !text.lines().any(|l| l.trim_start().starts_with(&set)),
                "{k} leaked into a held terminal"
            );
        }
        assert!(!text.contains(TOKEN_ENV));
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_terminal_outlives_its_client_and_comes_back_with_its_screen() {
        let (_dir, socket, cancel) = holder().await;
        let first = Holder::connect(&socket, TOKEN).await.unwrap();
        let script = "stty -echo; printf '\\033[?2004h\\033[?1049hready\\n'; while read l; do echo \"got:$l\"; done";
        let (pty, _exit) = first
            .spawn(
                &sh(script),
                80,
                24,
                100,
                json!({ "kind": "terminal", "terminal": "t1" }),
                None,
            )
            .await
            .unwrap();
        let pty = Arc::new(pty);
        wait_for(&pty, "ready").await;
        pty.write(b"one\r").unwrap();
        wait_for(&pty, "got:one").await;
        let pid = pty.pid();
        first.close();
        drop(pty);

        let second = Holder::connect(&socket, TOKEN).await.unwrap();
        let held = second.list().await.unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(
            (held[0].pid, &held[0].meta["terminal"], held[0].exited),
            (pid, &json!("t1"), false)
        );
        let (pty, exit) = second.adopt(&held[0], 100, None);
        let pty = Arc::new(pty);
        let text = wait_for(&pty, "got:one").await;
        assert!(text.contains("ready"));
        let (_viewer, frames, _) = pty.attach();
        let snap = frames.iter().find_map(|f| match f {
            Frame::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        });
        assert!(snap.unwrap().contains("\x1b[?2004h"), "modes come back");
        pty.write(b"two\r").unwrap();
        wait_for(&pty, "got:two").await;
        pty.resize(100, 30).unwrap();
        pty.kill();
        tokio::time::timeout(Duration::from_secs(5), exit)
            .await
            .unwrap()
            .unwrap();
        // Seen ending by a client: forgotten.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(second.list().await.unwrap().is_empty());
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_terminal_that_ends_unwatched_is_kept_until_reaped() {
        let (_dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let (pty, _exit) = client
            .spawn(&sh("sleep 1; exit 7"), 80, 24, 10, json!({}), None)
            .await
            .unwrap();
        let id_pid = pty.pid();
        client.close();
        drop(pty);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let held = client.list().await.unwrap();
        assert_eq!(
            (held[0].pid, held[0].exited, held[0].code),
            (id_pid, true, Some(7))
        );
        client.reap(held[0].id);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(client.list().await.unwrap().is_empty());
        cancel.cancel();
    }

    #[tokio::test]
    async fn the_holder_answers_queries_while_no_client_is_attached() {
        let (_dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let script = "stty raw -echo; sleep 1; printf '\\033[c'; dd bs=1 count=7 2>/dev/null | od -An -c; sleep 30";
        let (pty, _exit) = client
            .spawn(&sh(script), 80, 24, 10, json!({}), None)
            .await
            .unwrap();
        let held = client.list().await.unwrap();
        client.close();
        drop(pty);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let (pty, _exit) = client.adopt(&held[0], 10, None);
        wait_for(&pty, "?   1   ;   2   c").await;
        cancel.cancel();
    }

    #[tokio::test]
    async fn losing_the_holder_ends_its_terminals_for_the_hub() {
        let (_dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let (_pty, exit) = client
            .spawn(&sh("sleep 30"), 80, 24, 10, json!({}), None)
            .await
            .unwrap();
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), exit)
            .await
            .unwrap()
            .unwrap();
        for _ in 0..100 {
            if !client.is_connected() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the client never noticed the holder went");
    }

    /// How long a closed terminal's processes may take to be gone: within
    /// the 20 s Desk's smoke test gives them.
    const GONE_WITHIN: Duration = Duration::from_secs(15);

    fn runs(pid: u32) -> bool {
        // SAFETY: kill with no signal only asks.
        unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), 0) == 0 }
    }

    fn end(pid: u32) {
        // SAFETY: a process this test started and saw still running.
        unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), libc::SIGKILL) };
    }

    async fn gone(pid: u32) -> bool {
        let until = tokio::time::Instant::now() + GONE_WITHIN;
        while runs(pid) {
            if tokio::time::Instant::now() > until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }

    fn bash(args: &[&str], home: &Path) -> Spawn {
        let mut spec = sh("");
        spec.program = "/bin/bash".into();
        spec.args = args.iter().map(ToString::to_string).collect();
        spec.env
            .insert("HOME".into(), home.to_string_lossy().into_owned());
        spec.env.insert("TERM".into(), "xterm-256color".into());
        spec
    }

    /// The number after `name=` on the terminal's screen, once `up` shows.
    async fn number(pty: &Pty, name: &str) -> u32 {
        let text = wait_for(pty, "up").await;
        text.lines()
            .find_map(|l| l.trim().strip_prefix(name)?.strip_prefix('='))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no {name} in {text:?}"))
    }

    /// DW-1323 as it happened: a real login bash, closed at every moment
    /// from its start to its first prompt. A single hang-up that reaches it
    /// then can go unheeded, and it waits at its prompt for good.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_login_bash_closed_straight_after_opening_never_stays() {
        const ROUNDS: u32 = 1000;
        let (dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let spec = bash(&["-l"], dir.path());
        let open = || client.spawn(&spec, 80, 24, 100, json!({ "kind": "terminal" }), None);

        // How long it takes to its first prompt here.
        let mut starts = Vec::new();
        for _ in 0..5 {
            let (pty, _exit) = open().await.unwrap();
            let began = std::time::Instant::now();
            while pty.text().trim().is_empty() && began.elapsed() < Duration::from_secs(5) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            starts.push(began.elapsed());
            end(pty.pid().unwrap());
        }
        starts.sort();
        let ready = starts[starts.len() / 2];

        let mut closed = Vec::new();
        for round in 0..ROUNDS {
            let (pty, exit) = open().await.unwrap();
            // Finer than the runtime's own timer.
            let after = ready * (round % 100) / 100;
            std::thread::sleep(after);
            pty.kill();
            closed.push((after, pty.pid().unwrap(), exit));
        }
        let until = tokio::time::Instant::now() + GONE_WITHIN;
        let mut stayed = Vec::new();
        for (after, pid, exit) in closed {
            if tokio::time::timeout_at(until, exit).await.is_err() {
                let ps = std::process::Command::new("ps")
                    .args(["-o", "pid=,stat=,args=", "-p", &pid.to_string()])
                    .output()
                    .unwrap();
                let ps = String::from_utf8_lossy(&ps.stdout).trim().to_string();
                stayed.push(format!("closed after {after:?}: {ps}"));
                end(pid);
            }
        }
        cancel.cancel();
        assert!(
            stayed.is_empty(),
            "{} of {ROUNDS} closed shells still run {GONE_WITHIN:?} later (first prompt after {ready:?}):\n{}",
            stayed.len(),
            stayed.join("\n")
        );
    }

    /// Not the fault as it happened, but certain: a shell that takes no
    /// notice of a hang-up at all.
    #[tokio::test]
    async fn a_closed_shell_that_ignores_the_hang_up_is_ended() {
        let (_dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let script = "trap '' HUP; echo up; while :; do sleep 1; done";
        let (pty, exit) = client
            .spawn(&sh(script), 80, 24, 10, json!({}), None)
            .await
            .unwrap();
        wait_for(&pty, "up").await;
        pty.kill();
        let ended = tokio::time::timeout(GONE_WITHIN, exit).await.is_ok();
        if !ended {
            end(pty.pid().unwrap());
        }
        cancel.cancel();
        assert!(ended, "the shell still runs");
    }

    /// The shell leaves at the hang-up; its job, in a process group of its
    /// own as a shell's jobs are, ignores it.
    #[tokio::test]
    async fn what_a_closed_shell_started_is_ended_with_it() {
        let (dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let script =
            "set -m; (trap '' HUP; exec sleep 300) & echo \"job=$!\"; sleep 0.5; echo up; wait";
        let (pty, _exit) = client
            .spawn(
                &bash(&["-c", script], dir.path()),
                80,
                24,
                10,
                json!({}),
                None,
            )
            .await
            .unwrap();
        let job = number(&pty, "job").await;
        assert!(runs(job));
        pty.kill();
        let ended = gone(job).await;
        if !ended {
            end(job);
        }
        cancel.cancel();
        assert!(ended, "the closed shell's job still runs");
    }

    #[tokio::test]
    async fn a_closed_shell_has_time_to_leave_by_itself() {
        let (dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let said = dir.path().join("said");
        let script = format!(
            "trap 'sleep 1; echo bye > {}; exit 5' HUP; echo up; while :; do sleep 0.1; done",
            said.display()
        );
        let (pty, exit) = client
            .spawn(&sh(&script), 80, 24, 10, json!({}), None)
            .await
            .unwrap();
        wait_for(&pty, "up").await;
        pty.kill();
        let code = tokio::time::timeout(GONE_WITHIN, exit).await.unwrap();
        assert_eq!(code.unwrap(), Some(5));
        assert_eq!(std::fs::read_to_string(&said).unwrap(), "bye\n");
        cancel.cancel();
    }

    /// Only closing a terminal ends what its shell left running: a shell
    /// that exits by itself leaves its background job.
    #[tokio::test]
    async fn a_shell_that_exits_by_itself_leaves_its_job_running() {
        let (dir, socket, cancel) = holder().await;
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let script =
            "set -m; (trap '' HUP; exec sleep 300) & echo \"job=$!\"; sleep 0.5; echo up; exit 3";
        let (pty, exit) = client
            .spawn(
                &bash(&["-c", script], dir.path()),
                80,
                24,
                10,
                json!({}),
                None,
            )
            .await
            .unwrap();
        let job = number(&pty, "job").await;
        assert_eq!(exit.await.unwrap(), Some(3));
        drop(pty);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let left = runs(job);
        end(job);
        cancel.cancel();
        assert!(left, "its job was ended");
    }

    /// The holder's process ends as soon as it has stopped serving, so
    /// its terminals must have ended by then.
    #[tokio::test]
    async fn a_stopping_holder_ends_a_shell_that_ignores_the_hang_up_first() {
        let dir = tempfile::Builder::new()
            .prefix("h")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = dir.path().join("pty.sock");
        let cancel = CancellationToken::new();
        let serving = tokio::spawn({
            let (socket, cancel) = (socket.clone(), cancel.clone());
            async move { serve(&socket, TOKEN, cancel).await }
        });
        while UnixStream::connect(&socket).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let client = Holder::connect(&socket, TOKEN).await.unwrap();
        let script = "trap '' HUP; echo up; while :; do sleep 1; done";
        let (pty, _exit) = client
            .spawn(&sh(script), 80, 24, 10, json!({}), None)
            .await
            .unwrap();
        wait_for(&pty, "up").await;
        let pid = pty.pid().unwrap();
        cancel.cancel();
        tokio::time::timeout(GONE_WITHIN, serving)
            .await
            .expect("the holder stops")
            .unwrap()
            .unwrap();
        let left = runs(pid);
        if left {
            end(pid);
        }
        assert!(!left, "the holder stopped with its shell still running");
    }

    /// Where [`a_holder_in_a_process_of_its_own`] serves, when it is to.
    const SERVE_AT: &str = "WORKFORCE_TEST_HOLDER_SOCKET";

    /// Not a test by itself: the holder [`OwnHolder`] starts, which is this
    /// test binary run again with [`SERVE_AT`] set.
    #[test]
    fn a_holder_in_a_process_of_its_own() {
        let Some(socket) = std::env::var_os(SERVE_AT) else {
            return;
        };
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run(Path::new(&socket), TOKEN))
            .unwrap();
    }

    /// A holder in a process of its own, so that what it has open is its
    /// own and no other test's, and with the 256 files a Mac app may have.
    pub(crate) struct OwnHolder {
        process: std::process::Child,
        pub(crate) socket: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl OwnHolder {
        pub(crate) async fn start() -> Self {
            // Its hard limit too, so nothing it does gives it more.
            Self::limited("ulimit -n 256").await
        }

        async fn limited(ulimit: &str) -> Self {
            let dir = tempfile::Builder::new()
                .prefix("h")
                .tempdir_in("/tmp")
                .unwrap();
            let socket = dir.path().join("pty.sock");
            let process = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("{ulimit} && exec \"$0\" \"$@\"")])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "holder::tests::a_holder_in_a_process_of_its_own",
                    "--exact",
                    "--nocapture",
                ])
                .env(SERVE_AT, &socket)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let own = Self {
                process,
                socket,
                _dir: dir,
            };
            let until = tokio::time::Instant::now() + GONE_WITHIN;
            while Holder::connect(&own.socket, TOKEN).await.is_err() {
                assert!(
                    tokio::time::Instant::now() < until,
                    "the holder never served"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            own
        }

        /// How many handles on terminals (`/dev/ptmx`) it has open.
        pub(crate) fn handles(&self) -> usize {
            let pid = self.process.id();
            if let Ok(open) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
                return open
                    .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
                    .filter(|to| to.ends_with("ptmx"))
                    .count();
            }
            let lsof = std::process::Command::new("lsof")
                .args(["-p", &pid.to_string()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&lsof.stdout)
                .lines()
                .filter(|l| l.contains("/dev/ptmx"))
                .count()
        }

        /// How many of its threads are called `name`, where `/proc` says.
        fn threads(&self, name: &str) -> Option<usize> {
            let all = std::fs::read_dir(format!("/proc/{}/task", self.process.id())).ok()?;
            let named = all
                .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
                .filter(|comm| comm.trim() == name)
                .count();
            Some(named)
        }

        /// [`Self::handles`], once there are none or 5 s have gone by.
        async fn handles_left(&self) -> usize {
            let until = tokio::time::Instant::now() + Duration::from_secs(5);
            while self.handles() > 0 && tokio::time::Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            self.handles()
        }
    }

    impl Drop for OwnHolder {
        fn drop(&mut self) {
            // SAFETY: a process this started and hasn't waited for.
            unsafe {
                libc::kill(
                    libc::pid_t::try_from(self.process.id()).unwrap(),
                    libc::SIGTERM,
                )
            };
            let _ = self.process.wait();
        }
    }

    type Opened = (Pty, oneshot::Receiver<Exit>);

    /// `count` terminals open at once, each with its program up.
    async fn open(client: &Holder, count: usize) -> Result<Vec<Opened>> {
        let spec = sh("echo up; read l; exit 3");
        let mut all = Vec::new();
        for _ in 0..count {
            let meta = json!({ "kind": "session" });
            all.push(client.spawn(&spec, 80, 24, 100, meta, None).await?);
        }
        for (pty, _) in &all {
            wait_for(pty, "up").await;
        }
        Ok(all)
    }

    /// Ends them as Desk's sessions end, the hub attached throughout: every
    /// other one closed (`Live::end`), the rest leaving by themselves.
    async fn close(client: &Holder, all: Vec<Opened>) {
        for (i, (pty, _)) in all.iter().enumerate() {
            match i % 2 {
                0 => pty.kill(),
                _ => pty.write(b"\n").unwrap(),
            }
        }
        for (i, (pty, exit)) in all.into_iter().enumerate() {
            let code = tokio::time::timeout(GONE_WITHIN, exit).await;
            let code = code.expect("the terminal ends").unwrap();
            assert_eq!(code, Some(if i % 2 == 0 { 1 } else { 3 }));
            drop(pty);
        }
        let until = tokio::time::Instant::now() + GONE_WITHIN;
        while !client.list().await.unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < until,
                "an ended terminal is still on the holder's list"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// DW-1335: what an ended terminal had open is closed while the hub
    /// that saw it end is still connected.
    #[tokio::test]
    async fn an_ended_terminal_leaves_nothing_open_in_the_holder() {
        const TERMINALS: usize = 20;
        let holder = OwnHolder::start().await;
        let client = Holder::connect(&holder.socket, TOKEN).await.unwrap();
        assert_eq!(holder.handles(), 0);
        let all = open(&client, TERMINALS).await.unwrap();
        let running = holder.handles();
        assert!(running >= TERMINALS, "{running} handles");
        close(&client, all).await;
        let ended = holder.handles_left().await;
        // Whether it was this connection that kept them.
        client.close();
        let hung_up = holder.handles_left().await;
        assert_eq!(
            ended, 0,
            "{TERMINALS} terminals had {running} handles while they ran; all have ended and left the holder's list, and {ended} are still open ({hung_up} once the hub hangs up)"
        );
    }

    /// DW-1335 as it was met: sessions opened and closed under one hub,
    /// never many at once, until the holder could start no more.
    #[tokio::test]
    async fn a_holder_starts_new_terminals_however_many_have_ended() {
        const ROUNDS: usize = 10;
        const AT_ONCE: usize = 20;
        let holder = OwnHolder::start().await;
        let client = Holder::connect(&holder.socket, TOKEN).await.unwrap();
        for round in 0..ROUNDS {
            let all = open(&client, AT_ONCE).await.unwrap_or_else(|e| {
                panic!(
                    "after {} terminals had ended, a new one couldn't start ({} handles open): {e:#}",
                    round * AT_ONCE,
                    holder.handles()
                )
            });
            close(&client, all).await;
        }
    }

    /// What ended with no hub attached is kept for the next one, which is
    /// given its last output and its exit code; then nothing of it stays.
    #[tokio::test]
    async fn a_hub_that_comes_back_hears_how_a_terminal_ended_and_it_is_let_go() {
        let holder = OwnHolder::start().await;
        let client = Holder::connect(&holder.socket, TOKEN).await.unwrap();
        let spec = sh("sleep 1; echo last words; exit 7");
        let (pty, _exit) = client
            .spawn(&spec, 80, 24, 100, json!({}), None)
            .await
            .unwrap();
        client.close();
        drop(pty);
        let client = Holder::connect(&holder.socket, TOKEN).await.unwrap();
        let until = tokio::time::Instant::now() + GONE_WITHIN;
        let ended = loop {
            let held = client.list().await.unwrap().remove(0);
            if held.exited {
                break held;
            }
            assert!(tokio::time::Instant::now() < until, "it never ended");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        // Kept for the hub to come: of its three handles the reading
        // thread's is closed, and the writing thread's and the terminal's
        // own stay for as long as anything holds the terminal.
        assert_eq!(holder.handles(), 2);
        if let Some(reading) = holder.threads("desk-pty-read") {
            assert_eq!(reading, 0);
            assert_eq!(holder.threads("desk-pty-write"), Some(1));
        }
        let (pty, exit) = client.adopt(&ended, 100, None);
        let code = tokio::time::timeout(GONE_WITHIN, exit).await.unwrap();
        assert_eq!(code.unwrap(), Some(7));
        assert!(pty.text().contains("last words"), "{:?}", pty.text());
        assert_eq!(holder.handles_left().await, 0);
        assert!(client.list().await.unwrap().is_empty());
    }

    /// It raises its own limit as it starts, and what it runs has the one
    /// it started with.
    #[tokio::test]
    async fn a_holder_runs_more_than_its_first_limit_allows_and_its_shells_keep_that_limit() {
        // Three handles each: well past 256.
        const TERMINALS: usize = 100;
        let holder = OwnHolder::limited("ulimit -Sn 256").await;
        let client = Holder::connect(&holder.socket, TOKEN).await.unwrap();
        let spec = sh("echo soft=$(ulimit -Sn) hard=$(ulimit -Hn) up; read l");
        let mut all = Vec::new();
        for n in 0..TERMINALS {
            let (pty, _exit) = client
                .spawn(&spec, 80, 24, 100, json!({}), None)
                .await
                .unwrap_or_else(|e| panic!("terminal {n} couldn't start: {e:#}"));
            all.push(pty);
        }
        let hard = std::process::Command::new("/bin/sh")
            .args(["-c", "ulimit -Hn"])
            .output()
            .unwrap();
        let hard = String::from_utf8(hard.stdout).unwrap();
        let limits = format!("soft=256 hard={} up", hard.trim());
        for pty in &all {
            let text = wait_for(pty, "up").await;
            assert!(text.contains(&limits), "{text:?}, not {limits:?}");
        }
    }

    /// At its limit it says so in words the person can act on, what the
    /// system said under them, and starts terminals again once some ended.
    #[tokio::test]
    async fn a_holder_with_no_files_left_says_so_plainly_and_recovers() {
        let holder = OwnHolder::start().await;
        let client = Holder::connect(&holder.socket, TOKEN).await.unwrap();
        let spec = sh("read l");
        let mut all = Vec::new();
        let refused = loop {
            match client.spawn(&spec, 80, 24, 100, json!({}), None).await {
                Ok((pty, _exit)) => all.push(pty),
                Err(e) => break e,
            }
            assert!(all.len() < 100, "its limit doesn't hold");
        };
        let said = refused.to_string();
        assert!(said.contains("Close sessions or terminals"), "{said}");
        assert!(!said.contains("os error"), "{said}");
        let whole = format!("{refused:#}");
        assert!(whole.contains("Too many open files"), "{whole}");
        all.iter().for_each(Pty::kill);
        assert_eq!(holder.handles_left().await, 0);
        client
            .spawn(&spec, 80, 24, 100, json!({}), None)
            .await
            .expect("there is room again");
    }
}
