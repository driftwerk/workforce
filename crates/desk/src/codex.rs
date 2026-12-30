//! Codex: the real `codex` TUI attached to an app-server the hub runs per
//! session (`--remote unix://…`). The hub joins the same app-server as a
//! second client and reads the session's state from its notifications, so
//! nothing is scraped off the screen. Subscribed to the session's thread
//! (`thread/resume`), it is asked what the TUI is asked, and answers the
//! command and file approvals the person answers in Desk; whoever answers
//! first, Desk or the terminal, wins (verified on CLI 0.166).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::claude::tool_summary;
use crate::model::Decision;
use crate::pty::Spawn;
use crate::usage::{LocalAccount, LocalPlan, PlanSink};

pub enum Launch<'a> {
    New,
    Resume { thread_id: &'a str },
}

pub struct CodexSpawn<'a> {
    pub program: &'a Path,
    pub cwd: &'a Path,
    pub socket: &'a Path,
    pub launch: Launch<'a>,
    pub prompt: Option<&'a str>,
    /// Fast mode: Codex asks the ChatGPT backend's faster tier.
    pub fast: bool,
    /// The model its thread runs; none, Codex's own default. Given to the
    /// TUI as a setting, as [`FAST`] is, so it starts (and resumes) the
    /// thread on it. Only a name [`crate::plan::model_ok`] passes is given.
    pub model: Option<&'a str>,
    /// What a new thread starts in; none, Codex's own settings. Never
    /// given on a resume ([`Permissions`]).
    pub permissions: Option<Permissions>,
    pub env: &'a BTreeMap<String, String>,
}

/// What Fast mode sets: Codex's `service_tier`, which it sends to a model
/// its catalogue lists with the tier (and drops for one it doesn't). Its
/// `fast_mode` feature, on by default since 0.16x, must stay on for it to
/// apply. Given to the TUI, whose settings start and resume its thread.
pub const FAST: &str = "service_tier=\"priority\"";

/// Keeps the TUI from asking, as it starts, whether to update Codex: once a
/// newer release is out, CLI 0.166 holds its start on that question until
/// someone answers it in its terminal, which no boss sees. Desk reads the
/// CLI's version itself.
const NO_UPDATE_PROMPT: &str = "check_for_update_on_startup=false";

/// Has the TUI take the alternate screen whatever the person's settings
/// say: a resumed session is up once its TUI is on it, and one running
/// inline (`never`, or `auto` where Codex judges the terminal can't) would
/// never be (verified on CLI 0.166, through `--remote`).
const ALTERNATE_SCREEN: &str = "tui.alternate_screen=\"always\"";

/// The tier [`FAST`] names, as the app-server's `serviceTier`.
const PRIORITY: &str = "priority";

/// What a thread runs in: its approval policy and sandbox, as Codex's
/// settings and its app-server's `thread/resume` both spell them, its
/// network, and who reviews its approvals. A new thread takes them from
/// the TUI's settings ([`Self::args`]), which it forwards to its own
/// `thread/start` and which keep the TUI's own settings (CLI 0.166,
/// `tui/src/app_server_session.rs`). A resumed one takes them from the
/// app-server only ([`resume_params`]): the TUI refuses them on a resume
/// through `--remote` ("Permission overrides are not supported when
/// resuming a remote task") and joins the thread Desk resumed with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    pub approval: &'static str,
    pub sandbox: &'static str,
    pub network: Network,
    pub reviewer: Reviewer,
}

/// A workspace-write sandbox's network: the person's own setting, or on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Person,
    On,
}

crate::model::text_enum!(Reviewer { User => "user", AutoReview => "auto_review" });

impl Permissions {
    /// What a session runs in, where Desk sets it: the mode Desk keeps for
    /// it, else Codex's default, under a boss's charge or not, with Approve
    /// for me or not ([`crate::mode::Mode::codex_permissions`]). With no
    /// mode kept, no charge and no Approve for me, none: it runs in the
    /// person's own, from Codex's settings or as its thread last ran.
    pub fn of(
        mode: Option<crate::mode::Mode>,
        approve_for_me: bool,
        charged: bool,
    ) -> Option<Self> {
        (approve_for_me || charged || mode.is_some()).then(|| {
            mode.unwrap_or(crate::mode::Mode::Default)
                .codex_permissions(charged, approve_for_me)
        })
    }

    /// As the TUI's settings, for a new thread.
    pub fn args(self) -> Vec<String> {
        [
            format!("approvals_reviewer={}", self.reviewer.as_str()),
            format!("approval_policy={}", self.approval),
            format!("sandbox_mode={}", self.sandbox),
        ]
        .into_iter()
        .chain((self.network == Network::On).then(|| NETWORK_ON.to_string()))
        .collect()
    }

    /// Into a `thread/resume`'s params.
    fn resume_into(self, params: &mut Value) {
        params["approvalPolicy"] = json!(self.approval);
        params["sandbox"] = json!(self.sandbox);
        params["approvalsReviewer"] = json!(self.reviewer.as_str());
        if self.network == Network::On {
            params["config"] = json!({ "sandbox_workspace_write": { "network_access": true } });
        }
    }
}

/// How Codex starts its refusal to resume a thread it never wrote a turn
/// of (CLI 0.166, `core/src/thread_manager.rs`).
pub const NO_ROLLOUT: &str = "no rollout found for thread id";

/// The setting that turns a workspace-write sandbox's network on.
const NETWORK_ON: &str = "sandbox_workspace_write.network_access=true";

/// What a thread runs in, as its app-server says on `thread/resume`: who
/// reviews its approvals, its sandbox's kind, and whether its network is
/// on. The truth, whatever Desk asked: the person's own config layers and
/// profiles can't be read reliably.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runs {
    pub reviewer: Option<String>,
    pub sandbox: Option<String>,
    pub network: Option<bool>,
}

impl Runs {
    /// What a `thread/resume` result says of it; none when it says nothing.
    fn of(result: &Value) -> Option<Self> {
        let text = |p: &str| {
            result
                .pointer(p)
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let runs = Self {
            reviewer: text("/approvalsReviewer"),
            sandbox: text("/sandbox/type"),
            network: result
                .pointer("/sandbox/networkAccess")
                .and_then(|n| n.as_bool().or_else(|| n.as_str().map(|s| s == "enabled"))),
        };
        (runs.reviewer.is_some() || runs.sandbox.is_some()).then_some(runs)
    }

    /// How it differs from `asked`, in words: none when it runs in what
    /// was asked, as far as Codex says.
    pub fn differs(&self, asked: &Permissions) -> Option<String> {
        let sandbox = asked.sandbox.replace('-', "");
        let mut said = Vec::new();
        if let Some(r) = self
            .reviewer
            .as_deref()
            .filter(|r| *r != asked.reviewer.as_str())
        {
            said.push(format!("reviewer {r} (asked {})", asked.reviewer.as_str()));
        }
        if let Some(s) = self
            .sandbox
            .as_deref()
            .filter(|s| !s.eq_ignore_ascii_case(&sandbox))
        {
            said.push(format!("sandbox {s} (asked {})", asked.sandbox));
        }
        if asked.network == Network::On && self.network == Some(false) {
            said.push("network off (asked on)".into());
        }
        (!said.is_empty()).then(|| said.join(", "))
    }
}

pub fn spawn(s: &CodexSpawn<'_>) -> Spawn {
    let remote = format!("unix://{}", s.socket.display());
    let (mut args, permissions) = match s.launch {
        Launch::New => (vec![], s.permissions),
        Launch::Resume { thread_id } => (vec!["resume".to_string(), thread_id.to_string()], None),
    };
    args.extend([
        "--remote".to_string(),
        remote,
        "-C".to_string(),
        s.cwd.display().to_string(),
    ]);
    let settings = [NO_UPDATE_PROMPT, ALTERNATE_SCREEN]
        .map(str::to_string)
        .into_iter()
        .chain(permissions.into_iter().flat_map(Permissions::args))
        .chain(s.fast.then(|| FAST.to_string()))
        // A TOML string, so it is only ever the value of `model`.
        .chain(
            s.model
                .filter(|m| crate::plan::model_ok(m))
                .map(|m| format!("model={}", toml_string(m))),
        );
    args.extend(settings.flat_map(|c| ["-c".to_string(), c]));
    // Its prompt is a prompt whatever it says: nothing after `--` is read
    // as an option.
    if let Some(p) = s.prompt {
        args.extend(["--".to_string(), p.to_string()]);
    }
    Spawn {
        program: s.program.to_path_buf(),
        args,
        cwd: s.cwd.to_path_buf(),
        env: s.env.clone(),
    }
}

/// Desk's `thread/resume` of a session's thread, sent before its TUI
/// starts: the thread is loaded in `permissions`, else in what it last ran
/// in, and the TUI, resumed without them, joins it as it is. Its folder,
/// model and tier are the TUI's own, which a loaded thread would otherwise
/// not take from it.
pub fn resume_params(
    thread: &str,
    cwd: &Path,
    model: Option<&str>,
    fast: bool,
    permissions: Option<Permissions>,
) -> Value {
    let mut params = json!({
        "threadId": thread,
        "excludeTurns": true,
        "cwd": cwd,
    });
    if let Some(p) = permissions {
        p.resume_into(&mut params);
    }
    if let Some(m) = model.filter(|m| crate::plan::model_ok(m)) {
        params["model"] = json!(m);
    }
    if fast {
        params["serviceTier"] = json!(PRIORITY);
    }
    params
}

/// Why Codex's TUI didn't start, when the end of what its terminal shows
/// (`shown`, plain text) is the error its `main` printed (`Error: …`). It
/// may stay up after it (CLI 0.166 on a refused resume), so its process
/// ending is no sign of it.
fn start_error(shown: &str) -> Option<&str> {
    shown
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .filter(|l| l.starts_with("Error: "))
}

/// What Desk makes of a starting TUI's terminal, look by look.
#[derive(Debug, Default)]
pub struct StartWatch {
    /// What the last look found it stopped at.
    last: Option<String>,
}

impl StartWatch {
    /// Why its TUI didn't start, once two looks in a row find the same
    /// error ([`start_error`]) at the end of its primary screen (`shown`,
    /// none while its program has the alternate one): its `main` prints
    /// it as it leaves its alternate screen, and a line mid-frame, or
    /// mid-redraw, is no such word.
    pub fn look(&mut self, shown: Option<&str>) -> Option<String> {
        let now = shown.and_then(start_error).map(str::to_string);
        let held = now.is_some() && now == self.last;
        self.last = now;
        held.then(|| self.last.clone()).flatten()
    }
}

/// Where a session's app-server reaches Desk's line: its MCP address, and
/// the session's token, which goes in the app-server's environment (as
/// [`LINE_TOKEN`]), never in its arguments, which `ps` shows.
#[derive(Debug, Clone, Copy)]
pub struct LineMcp<'a> {
    pub url: &'a str,
    pub token: &'a str,
}

/// The variable a session's app-server reads its line token from.
pub const LINE_TOKEN: &str = "DESK_LINE_TOKEN";

/// The settings that give a session's app-server Desk's line ([`crate::line`])
/// as the MCP server `desk` at `url`, its token sent as a bearer token from
/// [`LINE_TOKEN`]: its tools run in the app-server, not the TUI
/// (`codex app-server -c key=value`, CLI 0.164). Its tools are
/// pre-approved, and a waiting `ask` (up to 300 s) isn't cut off.
pub fn line_settings(url: &str) -> [String; 4] {
    [
        format!("mcp_servers.desk.url={}", toml_string(url)),
        format!(
            "mcp_servers.desk.bearer_token_env_var={}",
            toml_string(LINE_TOKEN)
        ),
        "mcp_servers.desk.tool_timeout_sec=330".to_string(),
        "mcp_servers.desk.default_tools_approval_mode=\"approve\"".to_string(),
    ]
}

/// `s` as a TOML basic string.
fn toml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// What shell a session's app-server runs its commands in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandShell {
    /// The person's login shell, its profiles read first: Codex's own.
    Login,
    /// A plain one, with no login shell and no snapshot of one
    /// ([`PLAIN_SHELL`]): what the person's profiles put on `PATH` can't go
    /// ahead of the `PATH` Desk gives it (its own `gh` first,
    /// [`crate::gh_shim`]), which must already be the person's login one.
    Plain,
}

/// The settings of a [`CommandShell::Plain`] (CLI 0.166).
pub const PLAIN_SHELL: [&str; 2] = ["allow_login_shell=false", "features.shell_snapshot=false"];

/// How to run a session's app-server, listening on `socket`, with Desk's
/// line at `line` when it has one, its commands run in `shell`.
pub fn app_server(
    program: &Path,
    socket: &Path,
    env: &BTreeMap<String, String>,
    line: Option<LineMcp<'_>>,
    shell: CommandShell,
) -> Spawn {
    let mut args = vec![
        "app-server".to_string(),
        "--listen".into(),
        format!("unix://{}", socket.display()),
    ];
    if shell == CommandShell::Plain {
        for setting in PLAIN_SHELL {
            args.extend(["-c".to_string(), setting.to_string()]);
        }
    }
    let mut env = env.clone();
    if let Some(line) = line {
        for setting in line_settings(line.url) {
            args.extend(["-c".to_string(), setting]);
        }
        env.insert(LINE_TOKEN.into(), line.token.into());
    }
    Spawn {
        program: program.to_path_buf(),
        args,
        cwd: socket
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf),
        env,
    }
}

/// Makes `socket`'s folder, waits for the server last on it to end, and
/// clears a stale socket, before a server starts.
pub async fn prepare_socket(socket: &Path) -> Result<()> {
    if let Some(dir) = socket.parent() {
        tokio::fs::create_dir_all(dir).await?;
        // Codex listens only in a folder no other user can write in, which
        // a umask of 002 would leave it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(dir).await?.permissions().mode();
            if mode & 0o022 != 0 {
                tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & !0o022))
                    .await?;
            }
        }
    }
    last_server_ended(socket, LAST_SERVER_WITHIN).await;
    let _ = tokio::fs::remove_file(socket).await;
    Ok(())
}

/// How long a session's last app-server gets to end before its next one
/// starts: its stop's grace, and its kill.
const LAST_SERVER_WITHIN: Duration = Duration::from_secs(7);

/// Waits, up to `within`, for whatever app-server still listens on
/// `socket` to end: a session's last one, stopping without being waited
/// for, holds its thread until it has ([`HELD_ELSEWHERE`]).
async fn last_server_ended(socket: &Path, within: Duration) {
    let named = format!("app-server --listen unix://{}", socket.display());
    let Some(all) = crate::procs::table().await else {
        return;
    };
    let last: Vec<u32> = all
        .iter()
        .filter(|p| p.args.contains(&named))
        .map(|p| p.pid)
        .collect();
    let left = wait_gone(last, within).await;
    if !left.is_empty() {
        tracing::warn!(pids = ?left, socket = %socket.display(), "a session's last codex app-server is still running as its next one starts");
    }
}

/// Waits up to ten seconds for a server to open `socket`.
pub async fn wait_for_socket(socket: &Path) -> Result<()> {
    for _ in 0..100 {
        if tokio::fs::try_exists(socket).await.unwrap_or(false) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eyre::bail!("codex app-server did not open {}", socket.display())
}

/// How long an app-server gets to wind down once told to stop, before it
/// is killed.
pub const STOP_GRACE: Duration = Duration::from_secs(5);
/// The same for what it left running (a worker outliving its server).
const WORKER_GRACE: Duration = Duration::from_secs(2);

/// The per-session app-server as the hub's own child.
pub struct AppServer {
    /// Until it is stopped: then a task reaps it.
    child: parking_lot::Mutex<Option<Child>>,
    pid: Option<u32>,
    pub socket: PathBuf,
}

impl AppServer {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub async fn start(
        program: &Path,
        socket: PathBuf,
        env: &BTreeMap<String, String>,
        line: Option<LineMcp<'_>>,
        shell: CommandShell,
    ) -> Result<Self> {
        prepare_socket(&socket).await?;
        let spec = app_server(program, &socket, env, line, shell);
        let mut command = Command::new(&spec.program);
        // It runs the session's own commands.
        workforce_common::open_files::restore_in(command.as_std_mut());
        let child = command
            .args(&spec.args)
            .env_clear()
            .envs(&spec.env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // Last resort, when the hub goes without stopping it.
            .kill_on_drop(true)
            .spawn()
            .context("starting codex app-server")?;
        wait_for_socket(&socket).await?;
        Ok(Self {
            pid: child.id(),
            child: parking_lot::Mutex::new(Some(child)),
            socket,
        })
    }

    /// Stops it and what it started, in the background (see
    /// [`stop_app_server`]); its exit is collected, so it leaves no zombie.
    pub fn stop(&self) {
        let (Some(pid), Some(mut child)) = (self.pid, self.child.lock().take()) else {
            return;
        };
        // Collects its exit as soon as it comes; killed through the handle
        // (which knows whether the number is still its own) when the
        // process list could not confirm it.
        let (unconfirmed, give_up) = oneshot::channel::<()>();
        let reaper = tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => {}
                Ok(()) = give_up => {
                    let _ = child.kill().await;
                }
            }
        });
        let socket = self.socket.clone();
        tokio::spawn(async move {
            if stop_app_server(pid, &socket, STOP_GRACE).await == Stopped::Unconfirmed {
                let _ = unconfirmed.send(());
            }
            let _ = reaper.await;
        });
    }
}

fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only asks whether the process exists.
    (unsafe { libc::kill(pid, 0) } == 0)
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn signal(pid: u32, sig: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: a signal to a process id; one already gone is no error.
        unsafe { libc::kill(pid, sig) };
    }
}

/// Waits until none of `pids` runs, or `within` is up; those still running.
async fn wait_gone(mut pids: Vec<u32>, within: Duration) -> Vec<u32> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        pids.retain(|p| alive(*p));
        if pids.is_empty() || tokio::time::Instant::now() >= deadline {
            return pids;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Stops the app-server `pid` listening on `socket`, and everything it
/// started (Codex's workers run in process groups of their own, so a signal
/// to the server's does not reach them): a polite stop first, which lets a
/// turn in progress save its session, then a kill of whatever is still
/// running when `grace` is up. Each process is signalled by its own pid,
/// and only while it is still the one that was seen. Does nothing when
/// `pid` is no longer that server (it ended, and the number may be
/// someone else's by now): [`Stopped::Unconfirmed`], so a caller that owns
/// another way to end it can use that.
pub async fn stop_app_server(pid: u32, socket: &Path, grace: Duration) -> Stopped {
    let Some(all) = crate::procs::table().await else {
        tracing::warn!(
            pid,
            "codex app-server not stopped: the process list can't be read"
        );
        return Stopped::Unconfirmed;
    };
    let named = format!("unix://{}", socket.display());
    let is_server = |p: &crate::procs::Proc| {
        p.pid == pid && p.args.contains("app-server") && p.args.contains(&named)
    };
    if !all.iter().any(is_server) {
        return Stopped::Unconfirmed;
    }
    let mut below: Vec<crate::procs::Proc> = crate::procs::under(&all, pid)
        .into_iter()
        .cloned()
        .collect();
    signal(pid, libc::SIGTERM);
    if !wait_gone(vec![pid], grace).await.is_empty() {
        tracing::warn!(pid, "codex app-server did not stop in time; killing it");
        // The first look is up to `grace` old, and numbers are reused: of
        // what it showed, only what is still the same process is killed,
        // and whatever the server started since goes too.
        match crate::procs::table().await {
            Some(now) => {
                let same =
                    |b: &crate::procs::Proc| now.iter().any(|p| p.pid == b.pid && p.args == b.args);
                below.retain(same);
                // What runs under the number now is only the server's while
                // the number is still the server.
                let still = now.iter().any(is_server);
                if still {
                    for p in crate::procs::under(&now, pid) {
                        if !below.iter().any(|b| b.pid == p.pid) {
                            below.push(p.clone());
                        }
                    }
                }
                below.iter().for_each(|p| signal(p.pid, libc::SIGKILL));
                if still {
                    signal(pid, libc::SIGKILL);
                }
            }
            // Unreadable now: nothing can be confirmed, so nothing is killed
            // here; the caller that owns another way to end it uses that.
            None => {
                tracing::warn!(
                    pid,
                    "codex app-server not killed: the process list can't be read"
                );
                return Stopped::Unconfirmed;
            }
        }
        wait_gone(vec![pid], WORKER_GRACE).await;
    }
    // What outlived the server: told to stop, then killed. A process is
    // only touched while it is still the one that was seen.
    let seen = |now: &[crate::procs::Proc]| -> Vec<u32> {
        below
            .iter()
            .filter(|b| now.iter().any(|p| p.pid == b.pid && p.args == b.args))
            .map(|b| b.pid)
            .collect()
    };
    let Some(now) = crate::procs::table().await else {
        return Stopped::Done;
    };
    let left = seen(&now);
    if left.is_empty() {
        return Stopped::Done;
    }
    tracing::warn!(
        pid,
        left = left.len(),
        "codex app-server left workers running; stopping them"
    );
    left.iter().for_each(|p| signal(*p, libc::SIGTERM));
    if wait_gone(left.clone(), WORKER_GRACE).await.is_empty() {
        return Stopped::Done;
    }
    if let Some(now) = crate::procs::table().await {
        seen(&now).iter().for_each(|p| signal(*p, libc::SIGKILL));
    }
    Stopped::Done
}

/// What [`stop_app_server`] could tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// It was the server, and it and its workers were stopped.
    Done,
    /// The process list couldn't be read, or `pid` isn't the server: nothing
    /// was signalled.
    Unconfirmed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CodexEvent {
    /// A conversation (not one of Codex's own side threads) started; its
    /// rollout file, when the server says where.
    Thread {
        rollout: Option<String>,
    },
    /// Desk's own resume loaded the conversation, before its TUI joins it;
    /// its rollout file, when the server says where. Not a sign the
    /// session is up: its TUI isn't yet.
    Loaded {
        rollout: Option<String>,
    },
    Working {
        waiting: bool,
    },
    Idle,
    /// A turn of its thread started (`turn/started`), whoever prompted it.
    TurnStarted,
    Prompt(String),
    Tool(String),
    /// A tool call it ran failed (a command's non-zero exit, a failed MCP
    /// call).
    ToolFailed(String),
    /// Its turn failed (`turn/completed` with an error, or its thread's
    /// `systemError`): on its plan's usage limit, or in Codex's words, or
    /// [`TURN_FAILED`] until it says. Said before the turn's
    /// [`CodexEvent::Idle`].
    TurnFailed(crate::limit::TurnFailure),
    /// Desk couldn't follow it again within [`SIGHT_WITHIN`] of losing its
    /// app-server's connection: it keeps trying, every [`LOST_AGAIN`].
    Lost,
    /// Followed again after it was [`CodexEvent::Lost`].
    Found,
    Reply(String),
    /// A sub-agent thread it started.
    Child(String),
    /// A model call's tokens, as the app-server reported them.
    Usage(crate::ledger::Spend),
    /// It asks to run a command or change files, and Desk can answer.
    Asks(Ask),
    /// It asks the person something only its terminal answers: a question
    /// with its options (`item/tool/requestUserInput`), an MCP server's
    /// request for input. The request's JSON-RPC id.
    Question {
        request: Value,
        question: crate::claude::Question,
        /// It asks to allow something.
        permission: bool,
        /// Its questions whole (`item/tool/requestUserInput`, none of them
        /// secret): what a boss that answers its dialogs answers.
        asks: Option<Value>,
    },
    /// It asks something Desk never answers: its TUI's to (a dynamic tool
    /// call, a sign-in refresh, the legacy approvals), or a request Desk
    /// doesn't know (`known: false`). The request's JSON-RPC id, and its
    /// method.
    Elsewhere {
        request: Value,
        method: String,
        known: bool,
    },
    /// A request it asked was answered, by Desk or the terminal (the
    /// request's JSON-RPC id).
    Resolved(Value),
    /// Desk's answer to a request went to Codex, still open.
    Answered(Value),
    /// Desk's answer came after the request was answered (in the
    /// terminal): not sent.
    Late(Value),
    /// What Desk said into its running turn (`turn/steer`) didn't go in:
    /// no turn ran, or Codex refused it. The line message's id.
    SteerRefused(Uuid),
    /// What its thread runs in, as Codex said when Desk subscribed to it
    /// or resumed it.
    Runs(Runs),
    /// Its automatic reviewer ("Approve for me") decided a request: what
    /// it was, and the verdict in plain words.
    Reviewed {
        what: String,
        verdict: &'static str,
    },
}

/// A finished automatic review, as the activity line says it: `None` for
/// one that was called off.
fn reviewed(params: &Value) -> Option<CodexEvent> {
    let verdict = match params.pointer("/review/status").and_then(Value::as_str)? {
        "approved" => "allowed",
        "denied" => "denied",
        "timedOut" => "couldn't decide in time on",
        _ => return None,
    };
    let action = params.get("action")?;
    let what = match action.get("type").and_then(Value::as_str) {
        Some("command") => action
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string),
        Some("execve") => action
            .get("program")
            .and_then(Value::as_str)
            .map(str::to_string),
        Some("applyPatch") => action.get("files").and_then(Value::as_array).map(|f| {
            f.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        }),
        _ => None,
    }
    .filter(|w| !w.is_empty())
    .unwrap_or_else(|| "a request".into());
    Some(CodexEvent::Reviewed { what, verdict })
}

/// A command or file change Codex asks to be allowed.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    /// The request's JSON-RPC id, to answer it under.
    pub request: Value,
    /// `Bash` or `Edit`, as a Claude Code session's requests are named.
    pub tool: String,
    /// The command, or the files.
    pub detail: String,
    /// Codex's reason, and where it runs.
    pub why: Option<String>,
    /// What it can be answered with, of what Desk offers.
    pub choices: Vec<Decision>,
    /// What it asks in full: the command as it runs, or every file it
    /// changes.
    pub whole: Option<crate::model::Request>,
}

/// An answer to one of Codex's requests.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub request: Value,
    pub decision: Decision,
    /// A question's answers, by its questions' ids
    /// (`ToolRequestUserInputResponse.answers`): sent in place of a
    /// decision.
    pub answers: Option<Value>,
}

/// Codex's word for `d`, in an approval's answer.
pub fn codex_decision(d: Decision) -> Option<&'static str> {
    match d {
        Decision::Allow => Some("accept"),
        Decision::AllowForSession => Some("acceptForSession"),
        Decision::Deny => Some("decline"),
        Decision::Cancel => Some("cancel"),
        Decision::Terminal => None,
    }
}

/// What a request can be answered with: of what it lists, the plain
/// answers (a standing rule, the execpolicy and network amendments, is the
/// terminal's to write); all four when it lists none.
fn choices_of(params: &Value) -> Vec<Decision> {
    let Some(listed) = params.get("availableDecisions").and_then(Value::as_array) else {
        return vec![
            Decision::Allow,
            Decision::AllowForSession,
            Decision::Deny,
            Decision::Cancel,
        ];
    };
    listed
        .iter()
        .filter_map(|d| match d.as_str()? {
            "accept" => Some(Decision::Allow),
            "acceptForSession" => Some(Decision::AllowForSession),
            "decline" => Some(Decision::Deny),
            "cancel" => Some(Decision::Cancel),
            _ => None,
        })
        .collect()
}

/// `path` with the home folder as `~`.
fn tilde(path: &str, home: Option<&Path>) -> String {
    match home.and_then(|h| Path::new(path).strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.to_string(),
    }
}

/// "in ~/repo · Codex's reason".
fn why_of(params: &Value, home: Option<&Path>) -> Option<String> {
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(|c| format!("in {}", tilde(c, home)));
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_string);
    let said: Vec<String> = cwd.into_iter().chain(reason).collect();
    (!said.is_empty()).then(|| said.join(" · "))
}

/// Every path one of a file change's changes touches: its own, and where a
/// move takes it (`kind: {type: "update", move_path}`, either case).
fn changed_paths(change: &Value) -> Vec<String> {
    let mut out: Vec<String> = change
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_string)
        .into_iter()
        .collect();
    for at in [
        "/kind/move_path",
        "/kind/movePath",
        "/move_path",
        "/movePath",
    ] {
        if let Some(to) = change.pointer(at).and_then(Value::as_str) {
            out.push(to.to_string());
        }
    }
    out
}

/// What a file change item it started changes, by item id: the files, and
/// each one's change (its kind and diff, as Codex said them).
#[derive(Debug, Default)]
pub struct Changed {
    pub files: HashMap<String, Vec<String>>,
    pub diffs: HashMap<String, Vec<Value>>,
}

/// How much of one file's diff a request carries, and of all of them; how
/// many files, and how long a command. Past any of them the request says
/// it is `clipped`: not seen whole, so only the person allows it.
const DIFF_MAX: usize = 4000;
const DIFFS_MAX: usize = 16000;
const PATHS_MAX: usize = 100;
const COMMAND_MAX: usize = 8000;

/// What a command request runs, whole: the command (where is the request's
/// `cwd`), the kind of action, its environment, and where on the network
/// it goes. Only these: never Codex's own account of it (`reason`, its
/// parsed `commandActions`), nor what it proposes for later (standing
/// rules Desk never sends), nor anything a later Codex adds.
fn what_runs(params: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for k in ["command", "kind", "environmentId", "networkApprovalContext"] {
        if let Some(v) = params.get(k).filter(|v| !v.is_null()) {
            out.insert(k.to_string(), v.clone());
        }
    }
    if let Some(Value::String(c)) = out.get("command") {
        if c.chars().count() > COMMAND_MAX {
            let cut = crate::crew::clip(c, COMMAND_MAX);
            out.insert("command".into(), Value::String(cut));
            out.insert("clipped".into(), Value::Bool(true));
        }
    }
    Value::Object(out)
}

/// Whether a change deletes its file: its old contents aren't shown.
fn deletes(change: &Value) -> bool {
    let kind = change.get("kind");
    kind.and_then(Value::as_str) == Some("delete")
        || kind.and_then(|k| k.get("type")).and_then(Value::as_str) == Some("delete")
}

/// What a request says of itself and not of what it does: whose it is, when
/// it was asked, Codex's own account of it, the answers it offers and the
/// standing rules it proposes (which Desk never sends), and its `cwd`, kept
/// beside its input. As in CLI 0.177's app-server schema.
const ABOUT_IT: &[&str] = &[
    "threadId",
    "turnId",
    "itemId",
    "approvalId",
    "startedAtMs",
    "reason",
    "commandActions",
    "availableDecisions",
    "proposedExecpolicyAmendment",
    "proposedNetworkPolicyAmendments",
    "cwd",
];

/// Names what a request said that its input leaves out.
const LEFT_OUT: &str = "leftOutByDesk";

/// What `said` says by a name `known` doesn't have.
fn unknown_in<'a>(
    said: &'a Value,
    known: impl Fn(&str) -> bool + 'a,
) -> impl Iterator<Item = &'a str> {
    said.as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, _)| k.as_str())
        .filter(move |k| !known(k))
}

/// `input`, naming what `params`, and the `changes` it is about, say that it
/// leaves out.
fn owning_up(mut input: Value, params: &Value, changes: &[Value]) -> Value {
    let left_out: Vec<&str> =
        unknown_in(params, |k| ABOUT_IT.contains(&k) || input.get(k).is_some())
            .chain(
                changes
                    .iter()
                    .flat_map(|c| unknown_in(c, |k| ["path", "kind", "diff"].contains(&k))),
            )
            .chain(
                params
                    .get("permissions")
                    .into_iter()
                    .flat_map(|p| unknown_in(p, |k| GRANTED.contains(&k))),
            )
            .collect();
    if !left_out.is_empty() {
        input[LEFT_OUT] = json!(left_out);
    }
    input
}

/// Whether a request's input (as [`ask_of`] keeps it) leaves out nothing it
/// said, nor how any of its files changes; true of any other engine's.
pub(crate) fn told_whole(input: &Value) -> bool {
    if input.get(LEFT_OUT).is_some() {
        return false;
    }
    let list = |k: &str| input.get(k).and_then(Value::as_array);
    let (Some(paths), Some(changes)) = (list("paths"), list("changes")) else {
        return true;
    };
    let told: Vec<String> = changes
        .iter()
        .flat_map(|c| {
            let touched = changed_paths(c);
            let diff = c.get("diff").and_then(Value::as_str);
            let says = deletes(c) || diff.is_some_and(|d| touched.len() > 1 || !d.is_empty());
            if says {
                touched
            } else {
                Vec::new()
            }
        })
        .collect();
    paths
        .iter()
        .all(|p| p.as_str().is_some_and(|p| told.iter().any(|t| t == p)))
}

/// Who answers a server request, by its method: every request CLI 0.166's
/// app-server sends (`app-server-protocol/src/protocol/common.rs`,
/// `server_request_definitions!`), and any other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// Desk: an approval of a command, a file change or more permissions
    /// ([`ask_of`]), or a question ([`question_of`]).
    Desk,
    /// The TUI: Desk only sees it.
    Tui,
    /// No request 0.166 sends: Desk never answers it.
    Unknown,
}

pub fn owner_of(method: &str) -> Owner {
    match method {
        "item/commandExecution/requestApproval"
        | "item/fileChange/requestApproval"
        | "item/permissions/requestApproval"
        | "item/tool/requestUserInput"
        | "mcpServer/elicitation/request" => Owner::Desk,
        "item/tool/call"
        | "account/chatgptAuthTokens/refresh"
        | "attestation/generate"
        | "currentTime/read"
        | "applyPatchApproval"
        | "execCommandApproval" => Owner::Tui,
        _ => Owner::Unknown,
    }
}

/// What a permissions request asks, in words: its network, and the
/// folders it would read and write.
fn permissions_asked(asked: &Value, home: Option<&Path>) -> String {
    let paths = |k: &str| -> Vec<String> {
        asked
            .pointer(&format!("/fileSystem/{k}"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|p| tilde(p, home))
            .collect()
    };
    let network = (asked.pointer("/network/enabled").and_then(Value::as_bool) == Some(true))
        .then(|| "network access".to_string());
    let listed =
        |verb: &str, p: Vec<String>| (!p.is_empty()).then(|| format!("{verb} {}", p.join(", ")));
    let entries = asked
        .pointer("/fileSystem/entries")
        .and_then(Value::as_array)
        .is_some_and(|e| !e.is_empty())
        .then(|| "file system entries".to_string());
    let said: Vec<String> = network
        .into_iter()
        .chain(listed("write", paths("write")))
        .chain(listed("read", paths("read")))
        .chain(entries)
        .collect();
    match said.is_empty() {
        true => "more permissions".into(),
        false => said.join("; "),
    }
}

/// What a profile of permissions is made of.
const GRANTED: [&str; 2] = ["network", "fileSystem"];

/// The permissions a request asks, as Codex takes them back granted:
/// exactly its profile's network and file system, nothing it might add.
fn requested_grant(params: &Value) -> Value {
    let asked = params.get("permissions");
    let mut grant = serde_json::Map::new();
    for k in GRANTED {
        if let Some(v) = asked.and_then(|a| a.get(k)).filter(|v| !v.is_null()) {
            grant.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(grant)
}

/// The approval a server request is, when it is one Desk answers: a
/// command's, a file change's (whose files and diffs its item named, in
/// `changed`), or more permissions for the rest of its turn.
pub fn ask_of(
    method: &str,
    id: &Value,
    params: &Value,
    changed: &Changed,
    home: Option<&Path>,
) -> Option<Seen> {
    let files = &changed.files;
    let about = params
        .get("itemId")
        .and_then(Value::as_str)
        .filter(|_| method == "item/fileChange/requestApproval")
        .and_then(|item| changed.diffs.get(item))
        .map_or(&[][..], Vec::as_slice);
    let thread = params.get("threadId")?.as_str()?.to_string();
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (tool, detail, input) = match method {
        "item/commandExecution/requestApproval" => {
            let actions: Vec<&str> = params
                .get("commandActions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|a| a.get("command").and_then(Value::as_str))
                .collect();
            let run = params.get("command").and_then(Value::as_str);
            let command = match actions.is_empty() {
                true => run?.to_string(),
                false => actions.join("; "),
            };
            // What runs is `command`; its actions are Codex's reading of it.
            let input = run.map(|_| what_runs(params));
            ("Bash", command, input)
        }
        "item/fileChange/requestApproval" => {
            let item = params.get("itemId").and_then(Value::as_str)?;
            // A grant of a folder for the rest of the session rides along.
            let mut left = DIFFS_MAX;
            let mut clipped = false;
            let known = changed.diffs.get(item);
            let changes: Vec<Value> = known
                .into_iter()
                .flatten()
                .take(PATHS_MAX)
                .map(|c| {
                    if deletes(c) {
                        return json!({"path": c.get("path"), "kind": c.get("kind")});
                    }
                    let Some(diff) = c.get("diff").and_then(Value::as_str) else {
                        return json!({"path": c.get("path"), "kind": c.get("kind")});
                    };
                    let room = DIFF_MAX.min(left);
                    let cut = diff.chars().count() > room;
                    let shown = match cut {
                        true => crate::crew::clip(diff, room),
                        false => diff.to_string(),
                    };
                    left = left.saturating_sub(shown.chars().count());
                    clipped |= cut;
                    let mut v =
                        json!({"path": c.get("path"), "kind": c.get("kind"), "diff": shown});
                    if cut {
                        v["clipped"] = Value::Bool(true);
                    }
                    v
                })
                .collect();
            let input = files.get(item).map(|f| {
                clipped |= f.len() > PATHS_MAX || known.is_some_and(|k| k.len() > PATHS_MAX);
                let paths: Vec<&String> = f.iter().take(PATHS_MAX).collect();
                let mut v =
                    json!({ "paths": paths, "grantRoot": params.get("grantRoot"), "changes": changes });
                if clipped {
                    v["clipped"] = Value::Bool(true);
                }
                v
            });
            let named = files
                .get(item)
                .map(|f| {
                    f.iter()
                        .map(|p| tilde(p, home))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            ("Edit", named, input)
        }
        "item/permissions/requestApproval" => {
            let grant = requested_grant(params);
            let detail = permissions_asked(&grant, home);
            let input = json!({ "permissions": grant, "cwd": cwd });
            ("Permissions", detail, Some(input))
        }
        _ => return None,
    };
    Some(Seen {
        thread,
        event: CodexEvent::Asks(Ask {
            request: id.clone(),
            tool: tool.into(),
            detail,
            why: why_of(params, home),
            choices: match method {
                "item/permissions/requestApproval" => vec![Decision::Allow, Decision::Deny],
                _ => choices_of(params),
            },
            whole: input.map(|input| crate::model::Request {
                tool: tool.into(),
                input: owning_up(input, params, about),
                cwd,
                read_only: false,
            }),
        }),
    })
}

/// How the id of a question that approves an MCP tool's calls starts, one
/// call's or a conversation's, as Codex names it
/// (`core/src/mcp_tool_call.rs`, `request_mcp_tool_user_approval`).
const TOOL_APPROVALS: [&str; 2] = ["mcp_tool_call_approval", "codex-mcp-conversation-grant"];

/// The question a server request puts to the person, when it is one only
/// the terminal answers: `item/tool/requestUserInput` that blocks the turn
/// (its first question, and its options' labels), or an MCP server's
/// `mcpServer/elicitation/request`. Shapes from 0.166's app-server schema.
/// Both may ask to allow a call: a server asks so before it acts, and Codex
/// asks about a tool's call with a question named so ([`TOOL_APPROVALS`]).
pub fn question_of(method: &str, id: &Value, params: &Value) -> Option<Seen> {
    let thread = params.get("threadId")?.as_str()?.to_string();
    let text = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    };
    let mut asks = None;
    let permission;
    let question = match method {
        // One the turn goes on past (`isBlocking: false`) doesn't wait.
        "item/tool/requestUserInput"
            if params.get("isBlocking").and_then(Value::as_bool) != Some(false) =>
        {
            let questions = params.get("questions")?.as_array()?;
            let first = questions.first()?;
            let detail = text(first, "question").or_else(|| text(first, "header"))?;
            // A secret is the person's to type, always.
            let secret = questions
                .iter()
                .any(|q| q.get("isSecret").and_then(Value::as_bool) == Some(true));
            asks = (!secret).then(|| Value::Array(questions.clone()));
            permission = questions.iter().any(|q| {
                text(q, "id").is_some_and(|id| TOOL_APPROVALS.iter().any(|a| id.starts_with(a)))
            });
            let options: Vec<String> = first
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|o| text(o, "label"))
                .collect();
            crate::claude::Question {
                tool: "Question".into(),
                detail: crate::crew::clip(&detail, 300),
                why: (questions.len() > 1).then(|| format!("(1 of {} questions)", questions.len())),
                options: (!options.is_empty()).then_some(options),
            }
        }
        "mcpServer/elicitation/request" => {
            permission = true;
            let said = text(params, "message")
                .or_else(|| text(params, "title"))
                .unwrap_or_else(|| "An MCP server needs your input".into());
            crate::claude::Question {
                tool: "Input".into(),
                detail: crate::crew::clip(&said, 300),
                why: text(params, "serverName").map(|s| format!("({s})")),
                options: None,
            }
        }
        _ => return None,
    };
    Some(Seen {
        thread,
        event: CodexEvent::Question {
            request: id.clone(),
            question,
            permission,
            asks,
        },
    })
}

/// What happened, and on which thread.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub thread: String,
    pub event: CodexEvent,
}

/// Maps one app-server notification to what the session card shows.
/// Verified on CLI 0.164: `thread/started` and `thread/status/changed`
/// reach every client; item notifications, and the thread's requests, only
/// reach its subscribers (0.166).
pub fn interpret(method: &str, params: &Value) -> Option<Seen> {
    let s = |p: &str| {
        params
            .pointer(p)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let seen = |thread: Option<String>, event| thread.map(|thread| Seen { thread, event });
    match method {
        "thread/started"
            if params
                .pointer("/thread/parentThreadId")
                .is_some_and(|p| !p.is_null()) =>
        {
            seen(
                s("/thread/parentThreadId"),
                CodexEvent::Child(s("/thread/id")?),
            )
        }
        "thread/started" => {
            let ephemeral =
                params.pointer("/thread/ephemeral").and_then(Value::as_bool) == Some(true);
            let side = params
                .pointer("/thread/environments")
                .and_then(Value::as_array)
                .is_some_and(|e| e.is_empty());
            if ephemeral || side {
                return None;
            }
            seen(
                s("/thread/id"),
                CodexEvent::Thread {
                    rollout: s("/thread/path"),
                },
            )
        }
        "thread/status/changed" => {
            let event = match params.pointer("/status/type").and_then(Value::as_str)? {
                "active" => CodexEvent::Working {
                    waiting: params
                        .pointer("/status/activeFlags")
                        .and_then(Value::as_array)
                        .is_some_and(|f| {
                            f.iter()
                                .any(|x| x == "waitingOnApproval" || x == "waitingOnUserInput")
                        }),
                },
                // A turn that failed (a usage limit, a lost sign-in) ends
                // in `systemError`, never `idle` (verified on CLI 0.166).
                "idle" | "systemError" => CodexEvent::Idle,
                _ => return None,
            };
            seen(s("/threadId"), event)
        }
        "turn/started" => seen(s("/threadId"), CodexEvent::TurnStarted),
        "item/started" => {
            let event = match params.pointer("/item/type").and_then(Value::as_str)? {
                "userMessage" => CodexEvent::Prompt(
                    params
                        .pointer("/item/content")
                        .and_then(Value::as_array)
                        .and_then(|c| c.iter().find_map(|i| i.get("text").and_then(Value::as_str)))?
                        .to_string(),
                ),
                "commandExecution" => CodexEvent::Tool(tool_summary("Bash", params.get("item")).0),
                "fileChange" => CodexEvent::Tool("Edit files".into()),
                "mcpToolCall" => CodexEvent::Tool(format!(
                    "{} · {}",
                    s("/item/server").unwrap_or_default(),
                    s("/item/tool").unwrap_or_default()
                )),
                "webSearch" => CodexEvent::Tool("Web search".into()),
                _ => return None,
            };
            seen(s("/threadId"), event)
        }
        "item/autoApprovalReview/completed" => seen(s("/threadId"), reviewed(params)?),
        "thread/tokenUsage/updated" => seen(
            s("/threadId"),
            CodexEvent::Usage(crate::ledger::codex_spend(params, chrono::Utc::now())?),
        ),
        "item/completed"
            if params.pointer("/item/type").and_then(Value::as_str) == Some("agentMessage") =>
        {
            seen(s("/threadId"), CodexEvent::Reply(s("/item/text")?))
        }
        "item/completed" => {
            let failed = params.pointer("/item/status").and_then(Value::as_str) == Some("failed")
                || params
                    .pointer("/item/exitCode")
                    .and_then(Value::as_i64)
                    .is_some_and(|c| c != 0);
            let label = match params.pointer("/item/type").and_then(Value::as_str)? {
                "commandExecution" => tool_summary("Bash", params.get("item")).0,
                "mcpToolCall" => format!(
                    "{} · {}",
                    s("/item/server").unwrap_or_default(),
                    s("/item/tool").unwrap_or_default()
                ),
                _ => return None,
            };
            failed
                .then(|| seen(s("/threadId"), CodexEvent::ToolFailed(label)))
                .flatten()
        }
        _ => None,
    }
}

/// The id the observer reads the account's rate limits under.
const LIMITS_READ: i64 = 2;
/// The id it subscribes to the session's thread under.
const SUBSCRIBE: i64 = 3;
/// The id it steers the session's turn under.
const STEER: i64 = 4;
/// The id it says the person's message on Desk's line into the turn under:
/// apart from [`STEER`] (Desk's breaker), so a refusal is said only of the
/// message it refused.
const LINE_STEER: i64 = 5;

/// Folds `from` into `into`: what it holds replaces what was known, and a
/// value it leaves out or sends as null keeps it.
fn fold(into: &mut Value, from: &Value) {
    match (into.as_object_mut(), from.as_object()) {
        (Some(into), Some(from)) => from
            .iter()
            .filter(|(_, v)| !v.is_null())
            .for_each(|(k, v)| match into.get_mut(k) {
                Some(known) if known.is_object() && v.is_object() => fold(known, v),
                _ => {
                    into.insert(k.clone(), v.clone());
                }
            }),
        _ => *into = from.clone(),
    }
}

/// The account's rate-limit snapshot with `msg` folded into `prev`: the
/// answer to `account/rateLimits/read`, or an `account/rateLimits/updated`
/// notice, which is sparse. `None` when `msg` holds no limits.
pub fn merge_limits(prev: Option<&Value>, msg: &Value) -> Option<Value> {
    let limits = msg.get("rateLimits").filter(|l| l.is_object())?;
    let mut merged = prev.cloned().unwrap_or_else(|| json!({}));
    fold(
        &mut merged,
        &json!({ "rateLimits": limits, "accountId": msg.get("accountId") }),
    );
    Some(merged)
}

/// What opens a conversation with an app-server: who Desk is.
fn greeting() -> [Value; 2] {
    [
        json!({ "id": 1, "method": "initialize",
            "params": { "clientInfo": { "name": "workforce-desk", "version": env!("CARGO_PKG_VERSION") } } }),
        json!({ "method": "initialized" }),
    ]
}

/// The ask for the account's rate limits.
fn limits_read() -> Value {
    json!({ "id": LIMITS_READ, "method": "account/rateLimits/read",
        "params": { "excludeResetCreditDetails": true } })
}

/// The longest a one-off read of the account's rate limits may take.
const LIMITS_WAIT: Duration = Duration::from_secs(30);

/// This computer's Codex sign-in's rate-limit snapshot, as a one-off
/// app-server run as `program` with `env` in `cwd` answers
/// `account/rateLimits/read` over stdio: no model call. Why not, in plain
/// words.
pub async fn read_limits(
    program: &Path,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> std::result::Result<Value, String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut child = Command::new(program)
        .arg("app-server")
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "Codex couldn't be run".to_string())?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("Codex couldn't be run".into());
    };
    let said: String = greeting()
        .into_iter()
        .chain([limits_read()])
        .map(|m| format!("{m}\n"))
        .collect();
    stdin
        .write_all(said.as_bytes())
        .await
        .map_err(|_| "Codex stopped before it was asked".to_string())?;
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let answer = async {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("id").and_then(Value::as_i64) != Some(LIMITS_READ) {
                continue;
            }
            return match v.get("result") {
                Some(result) => {
                    merge_limits(None, result).ok_or_else(|| "Codex said no limits".to_string())
                }
                None => Err(v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex refused to say its limits")
                    .to_string()),
            };
        }
        Err("Codex stopped without answering".to_string())
    };
    let read = tokio::time::timeout(LIMITS_WAIT, answer)
        .await
        .map_err(|_| "Codex didn't answer in time".to_string())?;
    drop(stdin);
    read
}

/// Who a snapshot's account is, and its plan.
pub fn account_of(snapshot: &Value) -> LocalAccount {
    let text = |p: &str| {
        snapshot
            .pointer(p)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    LocalAccount {
        ids: text("/accountId").into_iter().collect(),
        plan: text("/rateLimits/planType").filter(|p| p != "unknown"),
    }
}

/// What the observer knows of the session's thread, and what it does
/// with each message: kept apart from the socket, to be tested alone.
pub struct Follower {
    /// The session's thread: known at start when it is resumed or taken
    /// back, else the first conversation it starts.
    thread: Option<String>,
    /// Subscribed to it, or asking to be.
    subscribed: bool,
    /// Subscribes as soon as it joins: a session taken back, whose TUI
    /// already has its thread. Otherwise at the thread's first status, so
    /// the TUI loads it first, with its own settings.
    at_once: bool,
    /// The files each file change item it started touches, and how.
    files: Changed,
    /// The requests it forwarded that nobody has answered, by id.
    open: HashMap<String, Opened>,
    home: Option<PathBuf>,
    /// The thread's turn running now, which a steer must name.
    turn: Option<String>,
    /// Whether the thread's status said its last turn ended: a turn's
    /// `turn/completed` says so only when its status didn't.
    settled: bool,
    /// The line's messages said into its turns, oldest first, until Codex
    /// answers each (`turn/steer` answers in order).
    steering: std::collections::VecDeque<Uuid>,
    /// Its own resume of the thread, before its TUI's, while unanswered.
    priming: Option<Priming>,
    /// The turn it last said failed: `Some(None)` when the turn wasn't
    /// known. Its completion's words then replace the ones said first.
    failed: Option<Option<String>>,
    /// Codex answered its subscription on this connection.
    followed: bool,
    /// Joined again on a new connection, its subscription not yet answered:
    /// the answer says the thread's status, which may have moved meanwhile.
    rejoined: bool,
    /// What it had open as it joined again, until Codex sends each again
    /// ([`Self::confirmed`]).
    unconfirmed: Option<HashSet<String>>,
    /// The methods of what Codex sent that Desk couldn't read, each said once.
    unread: HashSet<String>,
    /// Codex refused to follow its thread: its connection ends, to be made
    /// again.
    refused: bool,
    /// Desk's answers Codex hasn't said resolved, by request: one Codex
    /// sends again as it is followed again never had its answer, which goes
    /// again; one it doesn't was answered.
    sent: HashMap<String, Sent>,
    /// Its turn running now ran into its plan's usage limit, as Codex said.
    limited: bool,
    /// Desk lost sight of it ([`CodexEvent::Lost`]) and hasn't followed it
    /// since.
    lost: bool,
}

/// An answer Desk sent: the request it answers, its thread, the request
/// as Codex sent it, and the answer.
struct Sent {
    request: Value,
    thread: String,
    asked: Value,
    answer: Value,
}

/// A request it forwarded: its thread, and for a permissions request, what
/// it asks, which is what an allow grants.
struct Opened {
    request: Value,
    /// The request as Codex sent it, its method and params.
    asked: Value,
    thread: String,
    grant: Option<Value>,
}

/// A follower's resume of its thread as it joins ([`Follower::resuming`]).
struct Priming {
    /// Its params ([`resume_params`]).
    params: Value,
    /// Told whether it was taken, or Codex's words why not.
    told: oneshot::Sender<Result<(), String>>,
    /// How many more times it is asked again while another app-server
    /// still holds the thread.
    waits: u32,
}

/// What Codex says when another app-server still holds a thread: its last
/// one, as it ends (`rollout/src/writer_lock.rs`, CLI 0.166).
const HELD_ELSEWHERE: &str = "already has an active writer";

/// How many times, and how often, a resume of a thread another app-server
/// still holds is asked again.
const HELD_WAITS: u32 = 5;
const HELD_WAIT: Duration = Duration::from_secs(1);

/// What a failed turn says until Codex says how it failed.
pub const TURN_FAILED: &str = "Codex's turn failed";

/// How long Desk tries to follow a session again once it loses its
/// app-server's connection, before it says it lost sight of it.
pub const SIGHT_WITHIN: Duration = if cfg!(test) {
    Duration::from_secs(3)
} else {
    Duration::from_secs(30)
};

/// How long Codex has, once it follows a thread again, to send again what
/// it still asks. It sends each straight after its answer, the same
/// request with the same id (CLI 0.166: `thread/resume` replays
/// `pending_requests_for_thread`, app-server/src/outgoing_message.rs,
/// `replay_requests_to_connection_for_thread`).
const REPLAY_WITHIN: Duration = Duration::from_secs(2);

/// How long Desk's own resume of a thread, as it joins, may take to load
/// it before its connection is made again.
const RESUME_WITHIN: Duration = Duration::from_secs(300);

/// How often Desk tries to follow a session again once it lost sight of it.
const LOST_AGAIN: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(30)
};

/// What Codex calls the error of a turn its plan's usage limit stopped.
const USAGE_LIMIT: &str = "usageLimitExceeded";

/// The waits between tries to follow a session again, the last repeated.
const AGAIN_AFTER: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

/// How a turn Codex completed failed, in its words, or [`TURN_FAILED`]
/// when it gave none; none for a turn that didn't fail.
fn turn_error(params: &Value) -> Option<String> {
    let error = params.pointer("/turn/error").filter(|e| !e.is_null());
    let failed =
        error.is_some() || params.pointer("/turn/status").and_then(Value::as_str) == Some("failed");
    failed.then(|| {
        error
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(TURN_FAILED)
            .to_string()
    })
}

impl Follower {
    pub fn new(thread: Option<String>, home: Option<PathBuf>) -> Self {
        Self {
            thread,
            subscribed: false,
            at_once: false,
            files: Changed::default(),
            open: HashMap::new(),
            home,
            turn: None,
            settled: false,
            steering: std::collections::VecDeque::new(),
            priming: None,
            failed: None,
            followed: false,
            rejoined: false,
            unconfirmed: None,
            unread: HashSet::new(),
            refused: false,
            sent: HashMap::new(),
            limited: false,
            lost: false,
        }
    }

    /// Subscribes as soon as it joins (see `at_once`).
    pub fn at_once(mut self) -> Self {
        self.at_once = true;
        self
    }

    /// Resumes the thread with `params` as soon as it joins, and says how
    /// to `primed`: Codex's words when it refuses. Nothing is asked again
    /// but a thread its last app-server still holds as it ends ([`Self::waits`]).
    pub fn resuming(mut self, params: Value, primed: oneshot::Sender<Result<(), String>>) -> Self {
        self.priming = Some(Priming {
            params,
            told: primed,
            waits: HELD_WAITS,
        });
        self.at_once()
    }

    /// Whether its resume waits to be asked again ([`Self::again`]).
    pub fn waits(&self) -> bool {
        self.priming.is_some() && !self.subscribed
    }

    /// Its resume, asked again.
    pub fn again(&mut self) -> Option<Value> {
        self.waits().then(|| self.subscribe()).flatten()
    }

    /// Subscribes to the thread, when it is known and not yet subscribed.
    /// Without, it hears only the thread's status, never its requests.
    fn subscribe(&mut self) -> Option<Value> {
        let thread = self.thread.as_ref().filter(|_| !self.subscribed)?;
        self.subscribed = true;
        // Not its history, which can outgrow a frame: what it asks still
        // comes.
        let params = self.priming.as_ref().map_or_else(
            || json!({ "threadId": thread, "excludeTurns": true }),
            |p| p.params.clone(),
        );
        Some(json!({ "id": SUBSCRIBE, "method": "thread/resume", "params": params }))
    }

    /// What to send once joined.
    pub fn joined(&mut self) -> Option<Value> {
        // Otherwise at its first status.
        self.at_once.then(|| self.subscribe()).flatten()
    }

    /// Joins again on a new connection: the thread it follows is
    /// subscribed to again at once as it joins, what it had open
    /// stays open until Codex sends it again or doesn't ([`Self::confirmed`]),
    /// and what the line said into its turn, which Codex can no longer
    /// answer, is said refused.
    pub fn rejoin(&mut self) -> Vec<Seen> {
        self.subscribed = false;
        self.followed = false;
        self.rejoined = true;
        self.refused = false;
        self.at_once = true;
        let held: HashSet<String> = self.open.keys().chain(self.sent.keys()).cloned().collect();
        self.unconfirmed = (!held.is_empty()).then_some(held);
        let refused = self
            .steering
            .drain(..)
            .filter_map(|row| {
                self.thread.clone().map(|thread| Seen {
                    thread,
                    event: CodexEvent::SteerRefused(row),
                })
            })
            .collect();
        refused
    }

    /// Whether it waits to hear what Codex sends again of what it had
    /// open: Desk's answers wait with it, so none goes to a request this
    /// connection doesn't hold yet.
    pub fn confirming(&self) -> bool {
        self.unconfirmed.is_some()
    }

    /// What it had open, or answered without hearing it resolved, that
    /// Codex didn't send again once it followed the thread again: answered
    /// while Desk couldn't see, so gone.
    pub fn confirmed(&mut self) -> Vec<Seen> {
        let unconfirmed = self.unconfirmed.take().unwrap_or_default();
        unconfirmed
            .iter()
            .filter_map(|k| {
                let open = self.open.remove(k).map(|o| (o.thread, o.request));
                open.or_else(|| self.sent.remove(k).map(|s| (s.thread, s.request)))
            })
            .map(|(thread, request)| Seen {
                thread,
                event: CodexEvent::Resolved(request),
            })
            .collect()
    }

    /// How long Codex has to answer its subscription, while it is asked
    /// and not yet answered: its own resume of the thread as it joins
    /// takes as long as the thread takes to load.
    fn asking(&self) -> Option<Duration> {
        let within = match self.priming {
            Some(_) => RESUME_WITHIN,
            None => SIGHT_WITHIN,
        };
        (self.subscribed && !self.followed).then_some(within)
    }

    /// Desk lost sight of it: once followed again, it says so
    /// ([`CodexEvent::Found`]).
    pub fn lose(&mut self) {
        self.lost = true;
    }

    /// How its turn failed, said in `words`: on its plan's usage limit
    /// when Codex said so.
    fn failure_of(&self, words: String) -> crate::limit::TurnFailure {
        match self.limited {
            true => crate::limit::TurnFailure::Limit(crate::limit::LimitHit {
                window: None,
                resets_at: None,
                at: None,
            }),
            false => crate::limit::TurnFailure::Failed(words),
        }
    }

    /// Whether Codex refused to follow its thread since last asked.
    pub fn refused(&mut self) -> bool {
        std::mem::take(&mut self.refused)
    }

    /// Says, once per method, that Codex sent `method` in a shape Desk
    /// couldn't read.
    pub fn unreadable(&mut self, method: &str) {
        if self.unread.insert(method.to_string()) {
            tracing::warn!(%method, "codex sent a message Desk couldn't read");
        }
    }

    /// What `v` says, and what to send for it. A server request other than
    /// a command's or a file change's approval is never answered here,
    /// not even with an error: the first answer wins, and it is the TUI's.
    pub fn heard(&mut self, v: &Value) -> (Vec<Seen>, Option<Value>) {
        let method = v.get("method").and_then(Value::as_str);
        match (v.get("id"), method) {
            (Some(id), None) => {
                // A steer Codex refused (its turn had ended): what was
                // said goes in at the next idle instead.
                if id.as_i64() == Some(LINE_STEER) {
                    let said = self.steering.pop_front();
                    let refused =
                        v.get("error")
                            .and(said)
                            .zip(self.thread.clone())
                            .map(|(said, thread)| Seen {
                                thread,
                                event: CodexEvent::SteerRefused(said),
                            });
                    return (refused.into_iter().collect(), None);
                }
                if id.as_i64() != Some(SUBSCRIBE) {
                    return (Vec::new(), None);
                }
                let priming = self.priming.take();
                if let Some(error) = v.get("error") {
                    let why = error
                        .get("message")
                        .and_then(Value::as_str)
                        .map_or_else(|| error.to_string(), str::to_string);
                    match priming {
                        Some(mut p) => {
                            if p.waits > 0 && why.contains(HELD_ELSEWHERE) {
                                tracing::debug!(why = %why, "codex: its thread's last app-server still holds it; asking again");
                                p.waits -= 1;
                                self.subscribed = false;
                                self.priming = Some(p);
                            } else {
                                let _ = p.told.send(Err(why));
                            }
                        }
                        // Its first turn hasn't written it down yet: again
                        // at its next status.
                        None if why.contains(NO_ROLLOUT) => {
                            tracing::debug!(why = %why, "codex: not subscribed to the thread yet");
                            self.subscribed = false;
                        }
                        None => {
                            tracing::warn!(why = %why, "codex refused to follow the session's thread; following it again");
                            self.subscribed = false;
                            self.refused = true;
                        }
                    }
                    return (Vec::new(), None);
                }
                let Some(thread) = self.thread.clone() else {
                    return (Vec::new(), None);
                };
                tracing::info!(target: crate::STARTS, %thread, "codex: following its thread");
                self.followed = true;
                let found = std::mem::take(&mut self.lost).then(|| Seen {
                    thread: thread.clone(),
                    event: CodexEvent::Found,
                });
                // Joined again: where its thread got to meanwhile, as its
                // status would have said it.
                let moved = std::mem::take(&mut self.rejoined)
                    .then(|| v.pointer("/result/thread/status"))
                    .flatten()
                    .map(|status| {
                        self.heard(&json!({ "method": "thread/status/changed",
                            "params": { "threadId": thread, "status": status } }))
                            .0
                    })
                    .unwrap_or_default();
                // Loaded by its own resume: a resume says no
                // `thread/started` (CLI 0.166), so this is where it is.
                let loaded = priming.map(|p| {
                    let _ = p.told.send(Ok(()));
                    Seen {
                        thread: thread.clone(),
                        event: CodexEvent::Loaded {
                            rollout: v
                                .pointer("/result/thread/path")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        },
                    }
                });
                // What it runs in, as Codex says it.
                let runs = v.get("result").and_then(Runs::of).map(|runs| Seen {
                    thread,
                    event: CodexEvent::Runs(runs),
                });
                (
                    found
                        .into_iter()
                        .chain(loaded)
                        .chain(runs)
                        .chain(moved)
                        .collect(),
                    None,
                )
            }
            (Some(id), Some(method)) => {
                let params = v.get("params").cloned().unwrap_or(Value::Null);
                let following = self.thread.clone();
                let ours = |thread: &str| following.as_deref() == Some(thread);
                if owner_of(method) != Owner::Desk {
                    // Its thread as it names it (`conversationId` on the
                    // legacy approvals): one naming none (a sign-in's
                    // refresh, the time) is no thread's wait, and no
                    // `serverRequest/resolved`, which names a thread, ends it.
                    let thread = ["threadId", "conversationId"]
                        .iter()
                        .find_map(|k| params.get(*k).and_then(Value::as_str))
                        .filter(|t| ours(t))
                        .map(str::to_string);
                    let seen = thread.map(|thread| Seen {
                        thread,
                        event: CodexEvent::Elsewhere {
                            request: id.clone(),
                            method: method.to_string(),
                            known: owner_of(method) == Owner::Tui,
                        },
                    });
                    return (seen.into_iter().collect(), None);
                }
                let key = id.to_string();
                let asked_now = json!({ "method": method, "params": params });
                if let Some(sent) = self.sent.get(&key).filter(|s| s.asked == asked_now) {
                    tracing::info!(%method, "codex asked again what Desk answered: its answer goes again");
                    if let Some(unconfirmed) = &mut self.unconfirmed {
                        unconfirmed.remove(&key);
                    }
                    return (Vec::new(), Some(sent.answer.clone()));
                }
                let asks = ask_of(method, id, &params, &self.files, self.home.as_deref());
                // A question is the terminal's to answer: only shown.
                let asked = asks
                    .is_none()
                    .then(|| question_of(method, id, &params))
                    .flatten();
                if asks.is_none() && asked.is_none() {
                    self.unreadable(method);
                }
                let asks = asks.filter(|s| ours(&s.thread));
                let asked = asked.filter(|s| ours(&s.thread));
                // One a boss may answer is open until answered anywhere.
                let opened = asks
                    .as_ref()
                    .map(|s| (s, method == "item/permissions/requestApproval"))
                    .or_else(|| {
                        asked
                            .as_ref()
                            .filter(|s| {
                                matches!(&s.event, CodexEvent::Question { asks: Some(_), .. })
                            })
                            .map(|s| (s, false))
                    });
                if let Some((s, permissions)) = opened {
                    if let Some(unconfirmed) = &mut self.unconfirmed {
                        unconfirmed.remove(&key);
                    }
                    self.open.insert(
                        key,
                        Opened {
                            request: id.clone(),
                            asked: asked_now,
                            thread: s.thread.clone(),
                            grant: permissions.then(|| requested_grant(&params)),
                        },
                    );
                }
                (asks.into_iter().chain(asked).collect(), None)
            }
            (None, Some(method)) => {
                let params = v.get("params").cloned().unwrap_or(Value::Null);
                // Its files as it starts, and every one a later word about
                // it adds: what it asks to change is all of them.
                if method.starts_with("item/")
                    && params.pointer("/item/type").and_then(Value::as_str) == Some("fileChange")
                {
                    if let Some(item) = params.pointer("/item/id").and_then(Value::as_str) {
                        let paths: Vec<String> = params
                            .pointer("/item/changes")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .flat_map(changed_paths)
                            .collect();
                        // Each file's latest change, as later words say it.
                        let diffs = self.files.diffs.entry(item.to_string()).or_default();
                        for c in params
                            .pointer("/item/changes")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                        {
                            match diffs.iter_mut().find(|d| d.get("path") == c.get("path")) {
                                Some(d) => *d = c.clone(),
                                None => diffs.push(c.clone()),
                            }
                        }
                        let known = self.files.files.entry(item.to_string()).or_default();
                        for p in paths {
                            if !known.contains(&p) {
                                known.push(p);
                            }
                        }
                    }
                }
                let ours = params.get("threadId").and_then(Value::as_str).is_some()
                    && params.get("threadId").and_then(Value::as_str) == self.thread.as_deref();
                // A turn's end, when its status never said it: the turn
                // is over whatever became of the thread. Said once, which
                // ever of the two comes first; how it failed, before it.
                let mut ended = None;
                let mut failure = None;
                let mut said_already = false;
                let turn = params
                    .pointer("/turn/id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                match method {
                    "turn/started" if ours => {
                        self.turn = turn;
                        self.settled = false;
                        self.failed = None;
                        self.limited = false;
                        self.sent.clear();
                    }
                    "error" if ours => {
                        self.limited |= params.pointer("/error/codexErrorInfo")
                            == Some(&json!(USAGE_LIMIT))
                            && params.get("willRetry") != Some(&json!(true));
                    }
                    "turn/completed" if ours => {
                        self.turn = None;
                        self.limited |= params.pointer("/turn/error/codexErrorInfo")
                            == Some(&json!(USAGE_LIMIT));
                        let first = !std::mem::replace(&mut self.settled, true);
                        // Its status said it failed first: these are its words.
                        let fills = self
                            .failed
                            .as_ref()
                            .is_some_and(|f| f.is_none() || *f == turn);
                        failure = turn_error(&params)
                            .filter(|e| first || (fills && (e != TURN_FAILED || self.limited)));
                        if failure.is_some() {
                            self.failed = Some(turn);
                        }
                        if first {
                            ended = Some(CodexEvent::Idle);
                        }
                    }
                    "thread/status/changed" if ours => {
                        let status = params.pointer("/status/type").and_then(Value::as_str);
                        let end = matches!(status, Some("idle" | "systemError"));
                        if status == Some("systemError") && !self.settled {
                            self.failed = Some(self.turn.clone());
                            failure = Some(TURN_FAILED.to_string());
                        }
                        said_already = end && self.settled;
                        self.settled = end;
                    }
                    _ => {}
                }
                let failure = failure.map(|words| CodexEvent::TurnFailed(self.failure_of(words)));
                if method == "serverRequest/resolved" {
                    if let Some(request) = params.get("requestId") {
                        self.open.remove(&request.to_string());
                        self.sent.remove(&request.to_string());
                    }
                    let seen = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .zip(params.get("requestId"))
                        .map(|(thread, request)| Seen {
                            thread: thread.to_string(),
                            event: CodexEvent::Resolved(request.clone()),
                        });
                    return (seen.into_iter().collect(), None);
                }
                let seen = interpret(method, &params).filter(|_| !said_already);
                if let Some(Seen {
                    thread,
                    event: CodexEvent::Thread { .. },
                }) = &seen
                {
                    self.thread.get_or_insert_with(|| thread.clone());
                }
                let send = match (method, params.get("threadId").and_then(Value::as_str)) {
                    ("thread/status/changed", Some(t)) if self.thread.as_deref() == Some(t) => {
                        self.subscribe()
                    }
                    _ => None,
                };
                let own = |event| self.thread.clone().map(|thread| Seen { thread, event });
                let failure = failure.and_then(own);
                let ended = ended.and_then(own);
                (failure.into_iter().chain(seen).chain(ended).collect(), send)
            }
            (None, None) => (Vec::new(), None),
        }
    }
}

impl Follower {
    /// What to send to steer the thread's running turn with `text`
    /// (`turn/steer`, which must name the running turn: verified in the
    /// 0.166 schema); nothing while no turn runs.
    pub fn steer(&self, text: &str) -> Option<Value> {
        let (thread, turn) = (self.thread.as_ref()?, self.turn.as_ref()?);
        Some(json!({ "id": STEER, "method": "turn/steer", "params": {
            "threadId": thread, "expectedTurnId": turn,
            "input": [{ "type": "text", "text": text }] } }))
    }

    /// What to send to say the person's `text` (line message `row`) into
    /// the running turn, kept until Codex answers it; nothing while no turn
    /// runs.
    pub fn line_steer(&mut self, row: Uuid, text: &str) -> Option<Value> {
        let (thread, turn) = (self.thread.as_ref()?, self.turn.as_ref()?);
        let send = json!({ "id": LINE_STEER, "method": "turn/steer", "params": {
            "threadId": thread, "expectedTurnId": turn,
            "input": [{ "type": "text", "text": text }] } });
        self.steering.push_back(row);
        Some(send)
    }

    /// What to send for `reply`, and what to say of it: nothing is sent to
    /// a request already answered.
    pub fn reply(&mut self, reply: &Reply) -> (Option<Seen>, Option<Value>) {
        let key = reply.request.to_string();
        let opened = self.open.remove(&key);
        let answer = opened
            .as_ref()
            .and_then(|o| answer_of(reply, o.grant.as_ref()));
        let event = match answer {
            Some(_) => CodexEvent::Answered(reply.request.clone()),
            None => CodexEvent::Late(reply.request.clone()),
        };
        if let Some((o, answer)) = opened.as_ref().zip(answer.as_ref()) {
            let sent = Sent {
                request: o.request.clone(),
                thread: o.thread.clone(),
                asked: o.asked.clone(),
                answer: answer.clone(),
            };
            self.sent.insert(key, sent);
        }
        let thread = opened.map(|o| o.thread).or_else(|| self.thread.clone());
        (thread.map(|thread| Seen { thread, event }), answer)
    }
}

/// The answer to send for `reply`: to a permissions request (`grant`, what
/// it asks), that grant for its turn or none at all, never for the rest of
/// the session nor with a stricter review.
fn answer_of(reply: &Reply, grant: Option<&Value>) -> Option<Value> {
    if let Some(answers) = &reply.answers {
        return Some(json!({ "id": reply.request, "result": { "answers": answers } }));
    }
    if let Some(grant) = grant {
        let granted = match reply.decision {
            Decision::Allow => grant.clone(),
            Decision::Deny | Decision::Cancel => json!({}),
            Decision::AllowForSession | Decision::Terminal => return None,
        };
        return Some(json!({ "id": reply.request,
            "result": { "permissions": granted, "scope": "turn" } }));
    }
    let decision = codex_decision(reply.decision)?;
    Some(json!({ "id": reply.request, "result": { "decision": decision } }))
}

/// What Desk says to a session's app-server through its observer, kept
/// across its connections: each channel read until it closes.
struct Inbox {
    replies: mpsc::UnboundedReceiver<Reply>,
    steers: mpsc::UnboundedReceiver<String>,
    line_steers: mpsc::UnboundedReceiver<(Uuid, String)>,
    replying: bool,
    steering: bool,
    line_steering: bool,
}

/// Joins the app-server as a second client until `cancel` fires,
/// forwarding what it sees, and the account's rate limits to `plans`;
/// subscribed to `thread` (else the first it starts), it forwards what it
/// is asked, and sends `replies`. A connection that ends (the server
/// closed it, or refused to follow the thread) is made again, the
/// follower's open requests kept; when none follows the thread again
/// within [`SIGHT_WITHIN`], it says it lost sight of it
/// ([`CodexEvent::Lost`]), and keeps trying every [`LOST_AGAIN`] until
/// one does ([`CodexEvent::Found`]) or `cancel` fires.
pub async fn observe(
    socket: PathBuf,
    mut follower: Follower,
    events: mpsc::Sender<Seen>,
    replies: mpsc::UnboundedReceiver<Reply>,
    steers: mpsc::UnboundedReceiver<String>,
    line_steers: mpsc::UnboundedReceiver<(Uuid, String)>,
    plans: Option<Arc<dyn PlanSink>>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut inbox = Inbox {
        replies,
        steers,
        line_steers,
        replying: true,
        steering: true,
        line_steering: true,
    };
    let mut limits = None;
    let mut lost: Option<tokio::time::Instant> = None;
    let mut tries = 0;
    loop {
        let ended = follow(
            &socket,
            &mut follower,
            &events,
            &mut inbox,
            plans.as_ref(),
            &mut limits,
            &cancel,
        )
        .await;
        if cancel.is_cancelled() || events.is_closed() {
            return Ok(());
        }
        // It saw the session on that connection: Codex followed its
        // thread, or it had none yet to follow.
        if follower.followed || (follower.thread.is_none() && ended.is_ok()) {
            lost = None;
            tries = 0;
        }
        let since = *lost.get_or_insert_with(tokio::time::Instant::now);
        if let Err(e) = &ended {
            tracing::debug!(error = %e, "codex: couldn't follow the session");
        }
        if since.elapsed() >= SIGHT_WITHIN && !follower.lost {
            tracing::warn!(
                secs = SIGHT_WITHIN.as_secs(),
                "codex observer couldn't follow the session again; Desk lost sight of it, and keeps trying"
            );
            let thread = follower.thread.clone().unwrap_or_default();
            events
                .send(Seen {
                    thread,
                    event: CodexEvent::Lost,
                })
                .await?;
            follower.lose();
        }
        if tries == 0 {
            tracing::warn!("codex observer lost the session's app-server; following it again");
        }
        let wait = match follower.lost {
            true => LOST_AGAIN,
            false => AGAIN_AFTER[tries.min(AGAIN_AFTER.len() - 1)],
        };
        tries += 1;
        tokio::select! {
            () = cancel.cancelled() => return Ok(()),
            () = tokio::time::sleep(wait) => {}
        }
        for seen in follower.rejoin() {
            events.send(seen).await?;
        }
    }
}

/// Follows the session on one connection to `socket` until the server
/// closes it, or refuses to follow its thread (`Ok`), or `cancel` fires.
async fn follow(
    socket: &Path,
    follower: &mut Follower,
    events: &mpsc::Sender<Seen>,
    inbox: &mut Inbox,
    plans: Option<&Arc<dyn PlanSink>>,
    limits: &mut Option<Value>,
    cancel: &CancellationToken,
) -> Result<()> {
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("connecting to {}", socket.display()))?;
    let (ws, _) = tokio_tungstenite::client_async("ws://localhost/", stream)
        .await
        .context("opening the app-server websocket")?;
    let (mut tx, mut rx) = ws.split();
    for hello in greeting() {
        tx.send(Message::text(hello.to_string())).await?;
    }
    if plans.is_some() {
        tx.send(Message::text(limits_read().to_string())).await?;
    }
    if let Some(subscribe) = follower.joined() {
        tx.send(Message::text(subscribe.to_string())).await?;
    }
    // When a subscription Codex hasn't answered is given up on, and the
    // connection with it.
    let mut unanswered = give_up_at(follower.asking(), None, tokio::time::Instant::now());
    // When its resume, refused while the thread was held elsewhere, is
    // asked again.
    let mut again: Option<tokio::time::Instant> = None;
    // When what it had open and Codex didn't send again is taken as gone.
    let mut confirm: Option<tokio::time::Instant> = None;

    let at = |when: Option<tokio::time::Instant>| when.unwrap_or_else(tokio::time::Instant::now);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            () = tokio::time::sleep_until(at(again)), if again.is_some() => {
                again = None;
                if let Some(send) = follower.again() {
                    tx.send(Message::text(send.to_string())).await?;
                }
            }
            () = tokio::time::sleep_until(at(confirm)), if confirm.is_some() => {
                confirm = None;
                for seen in follower.confirmed() {
                    events.send(seen).await?;
                }
            }
            () = tokio::time::sleep_until(at(unanswered.map(|(_, at)| at))), if unanswered.is_some() => {
                tracing::warn!(
                    "codex never answered the subscription to the session's thread in time; connecting again"
                );
                return Ok(());
            }
            steer = inbox.steers.recv(), if inbox.steering => match steer {
                Some(text) => {
                    if let Some(send) = follower.steer(&text) {
                        tx.send(Message::text(send.to_string())).await?;
                    }
                }
                None => inbox.steering = false,
            },
            said = inbox.line_steers.recv(), if inbox.line_steering => match said {
                Some((row, text)) => match follower.line_steer(row, &text) {
                    Some(send) => tx.send(Message::text(send.to_string())).await?,
                    // No turn runs, or the thread isn't known yet: said at
                    // the next idle instead.
                    None => {
                        let thread = follower.thread.clone().unwrap_or_default();
                        events.send(Seen { thread, event: CodexEvent::SteerRefused(row) }).await?;
                    }
                },
                None => inbox.line_steering = false,
            },
            // Held while what it had open isn't yet known to be open here.
            reply = inbox.replies.recv(), if inbox.replying && !follower.confirming() => match reply {
                Some(reply) => {
                    let (seen, answer) = follower.reply(&reply);
                    if let Some(answer) = answer {
                        tx.send(Message::text(answer.to_string())).await?;
                    }
                    if let Some(seen) = seen {
                        events.send(seen).await?;
                    }
                }
                None => inbox.replying = false,
            },
            msg = rx.next() => {
                let Some(msg) = msg else { return Ok(()) };
                let Message::Text(text) = msg? else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    follower.unreadable(method_in(&text).unwrap_or("a message that isn't JSON"));
                    continue;
                };
                let reported = match (v.get("id"), v.get("method").and_then(Value::as_str)) {
                    (Some(id), None) if id.as_i64() == Some(LIMITS_READ) => v.get("result"),
                    (None, Some("account/rateLimits/updated")) => v.get("params"),
                    _ => None,
                };
                if let (Some(plans), Some(merged)) = (
                    plans,
                    reported.and_then(|r| merge_limits(limits.as_ref(), r)),
                ) {
                    plans.local(LocalPlan::Codex, merged.clone(), account_of(&merged));
                    *limits = Some(merged);
                }
                let (seen, send) = follower.heard(&v);
                if let Some(send) = send {
                    tx.send(Message::text(send.to_string())).await?;
                }
                if again.is_none() && follower.waits() {
                    again = Some(tokio::time::Instant::now() + HELD_WAIT);
                }
                if confirm.is_none() && follower.confirming() && follower.followed {
                    confirm = Some(tokio::time::Instant::now() + REPLAY_WITHIN);
                }
                unanswered = give_up_at(follower.asking(), unanswered, tokio::time::Instant::now());
                for seen in seen {
                    events.send(seen).await?;
                }
                if follower.refused() {
                    return Ok(());
                }
            }
        }
    }
}

/// When a subscription Codex hasn't answered is given up on, as `asking`
/// says how long it has ([`Follower::asking`]): when it `had` while it is
/// the same ask, and from `now` once it is another, as when Desk's own
/// resume is refused and its subscription is left to answer.
fn give_up_at(
    asking: Option<Duration>,
    had: Option<(Duration, tokio::time::Instant)>,
    now: tokio::time::Instant,
) -> Option<(Duration, tokio::time::Instant)> {
    asking.map(|within| match had {
        Some((was, at)) if was == within => (was, at),
        _ => (within, now + within),
    })
}

/// The method a message names, read from its text where it isn't JSON.
fn method_in(text: &str) -> Option<&str> {
    let after = text
        .split_once("\"method\"")?
        .1
        .trim_start()
        .strip_prefix(':')?;
    let name = after.trim_start().strip_prefix('"')?;
    name.split_once('"')
        .map(|(m, _)| m)
        .filter(|m| !m.is_empty())
}

/// Codex keeps each conversation in `~/.codex/sessions/YYYY/MM/DD/rollout-…-<id>.jsonl`.
pub fn find_rollout(home: &Path, thread_id: &str) -> Option<PathBuf> {
    let suffix = format!("-{thread_id}.jsonl");
    let mut stack = vec![home.join(".codex/sessions")];
    while let Some(dir) = stack.pop() {
        // A folder that can't be read is skipped, not the whole search.
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&suffix))
            {
                return Some(path);
            }
        }
    }
    None
}

/// Every rollout Codex has, in one walk (a folder that can't be read is
/// skipped).
pub fn rollouts(home: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![home.join(".codex/sessions")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
            {
                found.push(path);
            }
        }
    }
    found
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test]
    async fn a_sessions_next_app_server_waits_for_its_last_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        // Ended, it takes its sleep with it: nothing of it outlives the test.
        let mut last = tokio::process::Command::new("sh")
            .args([
                "-c",
                "trap 'kill $!; exit' TERM; sleep 30 & wait",
                "app-server",
                "--listen",
            ])
            .arg(format!("unix://{}", socket.display()))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = last.id().unwrap();
        let since = std::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            signal(pid, libc::SIGTERM);
            last.wait().await.unwrap();
        });
        prepare_socket(&socket).await.unwrap();
        let waited = since.elapsed();
        assert!(
            waited >= Duration::from_millis(500),
            "it waited for the last one"
        );
        assert!(waited < LAST_SERVER_WITHIN, "not past its end");

        let since = std::time::Instant::now();
        prepare_socket(&socket).await.unwrap();
        assert!(
            since.elapsed() < Duration::from_secs(2),
            "none left: at once"
        );
    }

    /// Only a plain command shell takes Codex's login shell and its
    /// snapshot away.
    #[test]
    fn an_app_server_runs_its_commands_in_the_shell_it_is_given() {
        let settings = |shell| {
            let spec = app_server(
                Path::new("/bin/codex"),
                Path::new("/run/s.sock"),
                &BTreeMap::new(),
                None,
                shell,
            );
            spec.args
                .windows(2)
                .filter(|w| w[0] == "-c")
                .map(|w| w[1].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(settings(CommandShell::Plain), PLAIN_SHELL);
        assert!(settings(CommandShell::Login).is_empty());
    }

    #[test]
    fn resume_reattaches_the_tui_to_the_session_app_server() {
        let env = BTreeMap::new();
        let s = spawn(&CodexSpawn {
            program: Path::new("/bin/codex"),
            cwd: Path::new("/repo"),
            socket: Path::new("/run/s.sock"),
            launch: Launch::Resume { thread_id: "t1" },
            prompt: None,
            fast: false,
            model: None,
            permissions: None,
            env: &env,
        });
        assert_eq!(
            s.args,
            [
                "resume",
                "t1",
                "--remote",
                "unix:///run/s.sock",
                "-C",
                "/repo",
                "-c",
                "check_for_update_on_startup=false",
                "-c",
                "tui.alternate_screen=\"always\""
            ]
        );
    }

    fn args(
        launch: Launch<'_>,
        approve_for_me: bool,
        mode: Option<crate::mode::Mode>,
    ) -> Vec<String> {
        spawn(&CodexSpawn {
            program: Path::new("/bin/codex"),
            cwd: Path::new("/repo"),
            socket: Path::new("/run/s.sock"),
            launch,
            prompt: Some("go"),
            fast: false,
            model: None,
            permissions: Permissions::of(mode, approve_for_me, false),
            env: &BTreeMap::new(),
        })
        .args
    }

    #[test]
    fn a_new_thread_starts_in_its_permissions_from_the_tuis_settings() {
        use crate::mode::Mode;
        let tail = |a: Vec<String>, n: usize| a[a.len() - n..].to_vec();
        assert_eq!(
            tail(args(Launch::New, true, None), 8),
            [
                "-c",
                "approvals_reviewer=auto_review",
                "-c",
                "approval_policy=on-request",
                "-c",
                "sandbox_mode=workspace-write",
                "--",
                "go"
            ]
        );
        assert_eq!(
            tail(args(Launch::New, false, Some(Mode::Auto)), 10),
            [
                "-c",
                "approvals_reviewer=auto_review",
                "-c",
                "approval_policy=on-request",
                "-c",
                "sandbox_mode=workspace-write",
                "-c",
                "sandbox_workspace_write.network_access=true",
                "--",
                "go"
            ],
            "auto mode, uncharged: Codex's own reviewer, with its network on"
        );
        assert_eq!(
            tail(args(Launch::New, true, Some(Mode::BypassPermissions)), 8),
            [
                "-c",
                "approvals_reviewer=user",
                "-c",
                "approval_policy=never",
                "-c",
                "sandbox_mode=danger-full-access",
                "--",
                "go"
            ]
        );
        assert_eq!(
            args(Launch::New, false, None),
            [
                "--remote",
                "unix:///run/s.sock",
                "-C",
                "/repo",
                "-c",
                "check_for_update_on_startup=false",
                "-c",
                "tui.alternate_screen=\"always\"",
                "--",
                "go"
            ],
            "its own: Codex's settings"
        );
    }

    /// One value, two serializers: each field once in each.
    #[test]
    fn a_threads_permissions_are_written_once_each_for_a_start_and_a_resume() {
        use crate::mode::Mode;
        for mode in Mode::ALL {
            for (afm, charged) in [(false, false), (true, false), (false, true), (true, true)] {
                let p = Permissions::of(Some(mode), afm, charged).unwrap();
                let a = p.args();
                for key in ["approvals_reviewer=", "approval_policy=", "sandbox_mode="] {
                    assert_eq!(a.iter().filter(|x| x.starts_with(key)).count(), 1, "{key}");
                }
                assert_eq!(
                    a.iter()
                        .filter(|x| x.starts_with("sandbox_workspace_write"))
                        .count(),
                    usize::from(p.network == Network::On)
                );
                let r = resume_params("t1", Path::new("/repo"), None, false, Some(p));
                assert_eq!(r["approvalPolicy"], p.approval);
                assert_eq!(r["sandbox"], p.sandbox);
                assert_eq!(r["approvalsReviewer"], p.reviewer.as_str());
                assert_eq!(
                    r.pointer("/config/sandbox_workspace_write/network_access"),
                    (p.network == Network::On).then_some(&json!(true))
                );
            }
        }
        assert_eq!(Permissions::of(None, false, false), None);
        assert_eq!(
            Permissions::of(None, false, true),
            Some(Mode::Default.codex_permissions(true, false)),
            "under a charge, whatever the person's config says, the boss decides"
        );
    }

    #[test]
    fn what_codex_says_its_thread_runs_in_is_read_against_what_was_asked() {
        let asked = crate::mode::Mode::Auto.codex_permissions(false, false);
        let runs = Runs::of(&json!({"approvalsReviewer": "auto_review",
            "sandbox": {"type": "workspaceWrite", "networkAccess": true}}))
        .unwrap();
        assert_eq!(runs.differs(&asked), None);
        let off = Runs::of(&json!({"approvalsReviewer": "user",
            "sandbox": {"type": "workspaceWrite", "networkAccess": false}}))
        .unwrap();
        assert_eq!(
            off.differs(&asked).as_deref(),
            Some("reviewer user (asked auto_review), network off (asked on)")
        );
        let plan = crate::mode::Mode::Plan.codex_permissions(false, false);
        assert_eq!(
            Runs::of(&json!({"approvalsReviewer": "user", "sandbox": {"type": "readOnly"}}))
                .and_then(|r| r.differs(&plan)),
            None
        );
        assert_eq!(Runs::of(&json!({"thread": {"id": "t1"}})), None);
    }

    /// CLI 0.166 refuses a resume through `--remote` that sets any of these
    /// ("Permission overrides are not supported when resuming a remote
    /// task"): Desk's resume of its thread sets them instead.
    #[test]
    fn a_resume_never_gives_the_tui_a_permission_codex_refuses_on_one() {
        let refused = [
            "approval_policy",
            "approvals_reviewer",
            "sandbox_mode",
            "sandbox_workspace_write",
            "default_permissions",
            "permissions",
        ];
        let modes = crate::mode::Mode::ALL.into_iter().map(Some).chain([None]);
        for (mode, approve_for_me) in modes.flat_map(|m| [(m, false), (m, true)]) {
            let a = args(Launch::Resume { thread_id: "t1" }, approve_for_me, mode);
            assert!(
                !a.iter().any(|x| refused.iter().any(|k| x.starts_with(k))),
                "{mode:?} {approve_for_me}: {a:?}"
            );
            assert_eq!(&a[..2], ["resume", "t1"]);
        }
    }

    #[test]
    fn desk_resumes_a_thread_in_its_permissions_and_the_tuis_own_settings() {
        use crate::mode::Mode;
        let plan = Permissions::of(Some(Mode::Plan), true, false);
        assert_eq!(
            resume_params("t1", Path::new("/repo"), Some("gpt-6.1-sol"), true, plan),
            json!({"threadId": "t1", "excludeTurns": true, "cwd": "/repo",
                "approvalPolicy": "on-request", "sandbox": "read-only",
                "approvalsReviewer": "user", "model": "gpt-6.1-sol",
                "serviceTier": "priority"})
        );
        // Its own: what it last ran in, which may be what the person chose
        // in its terminal or Codex's settings.
        assert_eq!(
            resume_params("t1", Path::new("/repo"), Some("a\" b"), false, None),
            json!({"threadId": "t1", "excludeTurns": true, "cwd": "/repo"})
        );
        // What 0.166's app-server takes: never `on-failure`, which it refuses.
        for mode in Mode::ALL {
            let p = Permissions::of(Some(mode), false, false).unwrap();
            assert!(
                ["untrusted", "on-request", "never"].contains(&p.approval),
                "{mode:?}"
            );
            assert!(
                ["read-only", "workspace-write", "danger-full-access"].contains(&p.sandbox),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn a_thread_desk_resumes_is_resumed_once_and_a_refusal_is_said_not_retried() {
        let params = json!({"threadId": "t1", "excludeTurns": true, "sandbox": "read-only"});
        let (tx, mut rx) = oneshot::channel();
        let mut f = Follower::new(Some("t1".into()), None).resuming(params.clone(), tx);
        assert_eq!(
            f.joined(),
            Some(json!({"id": SUBSCRIBE, "method": "thread/resume", "params": params})),
            "at once, before its TUI"
        );
        assert!(rx.try_recv().is_err(), "not answered yet");
        f.heard(&json!({"id": SUBSCRIBE, "error": {"code": -32600,
            "message": "Invalid request: unknown variant `on-failure`"}}));
        assert_eq!(
            rx.try_recv().unwrap(),
            Err("Invalid request: unknown variant `on-failure`".to_string())
        );
        let status = json!({"method": "thread/status/changed",
            "params": {"threadId": "t1", "status": {"type": "idle"}}});
        assert_eq!(f.heard(&status).1, None, "never again on its own");

        let (tx, mut rx) = oneshot::channel();
        let mut f = Follower::new(Some("t1".into()), None).resuming(json!({}), tx);
        f.joined();
        f.heard(&json!({"id": SUBSCRIBE, "result": {"thread": {"id": "t1"}}}));
        assert_eq!(rx.try_recv().unwrap(), Ok(()));
        assert_eq!(f.heard(&status).1, None, "subscribed by it");
    }

    /// The thread's last app-server, ending, still holds it: the resume is
    /// asked again, a few times, and only then said refused.
    #[test]
    fn a_thread_still_held_as_its_last_app_server_ends_is_resumed_once_it_lets_go() {
        let params = json!({"threadId": "t1", "excludeTurns": true});
        let request = json!({"id": SUBSCRIBE, "method": "thread/resume", "params": params});
        let held = json!({"id": SUBSCRIBE, "error": {"code": -32603,
            "message": "thread t1 already has an active writer"}});
        let (tx, mut rx) = oneshot::channel();
        let mut f = Follower::new(Some("t1".into()), None).resuming(params.clone(), tx);
        assert_eq!(f.joined(), Some(request.clone()));
        assert!(!f.waits());
        assert_eq!(f.again(), None, "not while it is answered");
        f.heard(&held);
        assert!(f.waits() && rx.try_recv().is_err(), "waited out, not said");
        assert_eq!(f.again(), Some(request.clone()), "its own params again");
        f.heard(&json!({"id": SUBSCRIBE, "result": {"thread": {"id": "t1"}}}));
        assert_eq!(rx.try_recv().unwrap(), Ok(()));
        assert!(!f.waits());

        let (tx, mut rx) = oneshot::channel();
        let mut f = Follower::new(Some("t1".into()), None).resuming(params, tx);
        f.joined();
        for _ in 0..HELD_WAITS {
            f.heard(&held);
            assert_eq!(f.again(), Some(request.clone()));
        }
        f.heard(&held);
        assert_eq!(
            rx.try_recv().unwrap(),
            Err("thread t1 already has an active writer".to_string()),
            "held for good: said"
        );
        assert!(!f.waits());
    }

    #[test]
    fn a_tui_that_prints_why_it_did_not_start_is_told_from_one_that_runs() {
        let mut term = crate::vt::Term::new(120, 40, 1000);
        let mut look = |watch: &mut StartWatch, bytes: &[u8]| {
            term.feed(bytes);
            let shown = (!term.alternate()).then(|| crate::pty::shown_end(&term.text(), 20));
            watch.look(shown.as_deref())
        };
        // A frame that ends, for now, on a line of the conversation's.
        let drawn: &[u8] = b"\x1b[?1049h\x1b[2J\x1b[H>_ OpenAI Codex (v0.166.0)\r\n\r\n  Resuming session\xe2\x80\xa6\r\n\r\n\xe2\x80\xba hello\r\n  Error: said in the conversation";
        let mut watch = StartWatch::default();
        for _ in 0..3 {
            assert_eq!(look(&mut watch, drawn), None, "it runs");
        }
        // What CLI 0.166 leaves on its terminal as it refuses a resume, and
        // then stays up: said once it is seen twice.
        let refused: &[u8] = b"\x1b[?2026h\x1b[39m\x1b[49m\x1b[0m\x1b[37;3H\x1b[?25h\x1b[?2026l\x1b[?1006l\x1b[?1049l\x1b[<1u\x1b[?2004l\x1b[c\x1b[0 q\x1b[?25hError: Permission overrides are not supported when resuming a remote task.\r\n\x1b[0 q";
        assert_eq!(look(&mut watch, refused), None, "not on one look");
        assert_eq!(
            look(&mut watch, b"").as_deref(),
            Some("Error: Permission overrides are not supported when resuming a remote task.")
        );
        // One that passes before the next look is no word on its start.
        let mut watch = StartWatch::default();
        assert_eq!(look(&mut watch, b"\r\nError: gone by"), None);
        assert_eq!(look(&mut watch, b"\r\n$ "), None);
        assert_eq!(look(&mut watch, b""), None);
        assert_eq!(StartWatch::default().look(Some("")), None);
    }

    #[test]
    fn fast_mode_asks_the_priority_tier_on_every_launch_and_resume() {
        let env = BTreeMap::new();
        for launch in [Launch::New, Launch::Resume { thread_id: "t1" }] {
            let fast = |fast| {
                spawn(&CodexSpawn {
                    program: Path::new("/bin/codex"),
                    cwd: Path::new("/repo"),
                    socket: Path::new("/run/s.sock"),
                    launch: match launch {
                        Launch::New => Launch::New,
                        Launch::Resume { thread_id } => Launch::Resume { thread_id },
                    },
                    prompt: Some("go"),
                    fast,
                    model: None,
                    permissions: None,
                    env: &env,
                })
                .args
            };
            let on = fast(true);
            assert_eq!(
                &on[on.len() - 4..],
                ["-c", "service_tier=\"priority\"", "--", "go"]
            );
            assert!(!fast(false).iter().any(|a| a.contains("service_tier")));
        }
    }

    /// The session's model starts its thread, and resumes it, as a setting
    /// of its own: a name that could read as anything else never goes in.
    #[test]
    fn a_sessions_model_starts_and_resumes_its_thread() {
        let env = BTreeMap::new();
        for launch in [Launch::New, Launch::Resume { thread_id: "t1" }] {
            let args = |model| {
                spawn(&CodexSpawn {
                    program: Path::new("/bin/codex"),
                    cwd: Path::new("/repo"),
                    socket: Path::new("/run/s.sock"),
                    launch: match launch {
                        Launch::New => Launch::New,
                        Launch::Resume { thread_id } => Launch::Resume { thread_id },
                    },
                    prompt: Some("go"),
                    fast: false,
                    model,
                    permissions: None,
                    env: &env,
                })
                .args
            };
            let on = args(Some("gpt-6.1-sol"));
            assert_eq!(
                &on[on.len() - 4..],
                ["-c", "model=\"gpt-6.1-sol\"", "--", "go"]
            );
            assert!(!args(None).iter().any(|a| a.starts_with("model=")));
            for bad in [
                "--yolo",
                "a\" b",
                "x\"\nsandbox_mode=\"danger-full-access",
                "a b",
            ] {
                let a = args(Some(bad));
                assert!(
                    !a.iter()
                        .any(|x| x.starts_with("model=") || x.contains("danger") || x == "--yolo"),
                    "{bad:?}: {a:?}"
                );
            }
        }
    }

    #[test]
    fn its_reviewers_verdicts_are_said_plainly() {
        let done = |status: &str, action: Value| {
            interpret(
                "item/autoApprovalReview/completed",
                &json!({"threadId": "t1", "turnId": "u1", "reviewId": "r1", "startedAtMs": 1,
                    "completedAtMs": 2, "decisionSource": "agent",
                    "review": {"status": status}, "action": action}),
            )
            .map(|s| s.event)
        };
        let rm =
            json!({"type": "command", "command": "rm a.txt", "cwd": "/repo", "source": "shell"});
        assert_eq!(
            done("approved", rm.clone()),
            Some(CodexEvent::Reviewed {
                what: "rm a.txt".into(),
                verdict: "allowed"
            })
        );
        assert_eq!(
            done(
                "denied",
                json!({"type": "applyPatch", "cwd": "/repo", "files": ["a.rs", "b.rs"]})
            ),
            Some(CodexEvent::Reviewed {
                what: "a.rs, b.rs".into(),
                verdict: "denied"
            })
        );
        assert_eq!(done("aborted", rm.clone()), None);
        assert_eq!(done("inProgress", rm), None);
    }

    /// What a follower makes of a turn Codex 0.166 recorded (against a
    /// stand-in model): the session's own events, the turn's ends among them.
    fn replayed(recording: &str) -> Vec<CodexEvent> {
        let mut f = Follower::new(None, None);
        recording
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .flat_map(|v| f.heard(&v).0)
            .filter(|s| s.thread == "t1")
            .map(|s| s.event)
            .filter(|e| matches!(e, CodexEvent::Working { .. } | CodexEvent::Idle))
            .collect()
    }

    /// Desk's resume of a thread as 0.166's app-server answered it, a real
    /// TUI then joining it (recorded): no `thread/started` comes, and none
    /// on the TUI's join. The answer says where the thread is, loaded, and
    /// nothing says the session is up: its TUI does, once on its screen.
    #[test]
    fn a_thread_desk_resumes_is_said_loaded_and_never_started() {
        let thread = "01a20dc3-0000-7000-8000-000000000001";
        let (tx, mut rx) = oneshot::channel();
        let mut f = Follower::new(Some(thread.into()), None).resuming(json!({}), tx);
        f.joined();
        let seen: Vec<CodexEvent> =
            include_str!("../fixtures/codex/app-server-0.166-resumed.jsonl")
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .flat_map(|v| f.heard(&v).0)
                .map(|s| s.event)
                .filter(|e| {
                    matches!(
                        e,
                        CodexEvent::Thread { .. } | CodexEvent::Loaded { .. } | CodexEvent::Runs(_)
                    )
                })
                .collect();
        assert_eq!(rx.try_recv().unwrap(), Ok(()));
        assert_eq!(
            seen,
            [
                CodexEvent::Loaded {
                    rollout: Some(format!(
                        "/home/me/.codex/sessions/2026/11/24/rollout-2026-11-24T13-00-00-{thread}.jsonl"
                    ))
                },
                CodexEvent::Runs(Runs {
                    reviewer: Some("user".into()),
                    sandbox: Some("workspaceWrite".into()),
                    network: Some(false),
                }),
            ]
        );
    }

    #[test]
    fn every_recorded_turn_ends_once_however_it_ended() {
        let working = CodexEvent::Working { waiting: false };
        for (how, recording) in [
            (
                "finished",
                include_str!("../fixtures/codex/app-server-0.166-ok.jsonl"),
            ),
            (
                "interrupted",
                include_str!("../fixtures/codex/app-server-0.166-interrupted.jsonl"),
            ),
            // A usage limit: `systemError`, never `idle`.
            (
                "failed",
                include_str!("../fixtures/codex/app-server-0.166-failed.jsonl"),
            ),
        ] {
            assert_eq!(
                replayed(recording),
                [working.clone(), CodexEvent::Idle],
                "{how}"
            );
        }
    }

    #[test]
    fn a_turns_completion_ends_it_when_its_status_never_does() {
        let mut f = Follower::new(Some("t1".into()), None);
        let heard = |f: &mut Follower, v: Value| -> Vec<CodexEvent> {
            f.heard(&v).0.into_iter().map(|s| s.event).collect()
        };
        let status = |kind: &str| json!({"method": "thread/status/changed", "params": {"threadId": "t1", "status": {"type": kind, "activeFlags": []}}});
        let started =
            json!({"method": "turn/started", "params": {"threadId": "t1", "turn": {"id": "u1"}}});
        let completed = json!({"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "failed"}}});
        let failed = CodexEvent::TurnFailed(crate::limit::TurnFailure::Failed(TURN_FAILED.into()));
        heard(&mut f, status("active"));
        heard(&mut f, started.clone());
        // No status at all: the completion is its end, and it failed.
        assert_eq!(
            heard(&mut f, completed.clone()),
            [failed.clone(), CodexEvent::Idle]
        );
        // And a status after it isn't a second one.
        assert_eq!(heard(&mut f, status("idle")), []);
        // The next turn ends at its status, and its completion says no more.
        assert_eq!(
            heard(&mut f, status("active")),
            [CodexEvent::Working { waiting: false }]
        );
        heard(&mut f, started);
        assert_eq!(
            heard(&mut f, status("systemError")),
            [failed, CodexEvent::Idle]
        );
        assert_eq!(heard(&mut f, completed.clone()), [], "no more words");
        // Another thread's completion is not this session's.
        let other =
            json!({"method": "turn/completed", "params": {"threadId": "t2", "turn": {"id": "x"}}});
        assert_eq!(heard(&mut f, other), []);
        // A sub-agent's thread that failed ends as well.
        assert_eq!(
            interpret(
                "thread/status/changed",
                &json!({"threadId": "child", "status": {"type": "systemError"}})
            )
            .map(|s| s.event),
            Some(CodexEvent::Idle)
        );
    }

    /// A turn that failed is said so once, with Codex's words, whichever
    /// of its completion and its thread's `systemError` comes first; a
    /// turn that didn't fail, or that was interrupted, isn't.
    #[test]
    fn a_failed_turn_is_said_with_its_words_in_either_order() {
        use crate::limit::{LimitHit, TurnFailure};
        let limit = || {
            CodexEvent::TurnFailed(TurnFailure::Limit(LimitHit {
                window: None,
                resets_at: None,
                at: None,
            }))
        };
        let heard = |f: &mut Follower, v: Value| -> Vec<CodexEvent> {
            f.heard(&v).0.into_iter().map(|s| s.event).collect()
        };
        let started = |turn: &str| json!({"method": "turn/started", "params": {"threadId": "t1", "turn": {"id": turn}}});
        let system_error = json!({"method": "thread/status/changed", "params": {"threadId": "t1", "status": {"type": "systemError"}}});
        let words = "stream disconnected before completion";
        let completed = |turn: &str| {
            json!({"method": "turn/completed", "params": {"threadId": "t1",
            "turn": {"id": turn, "status": "failed", "error": {"message": words}}}})
        };
        let said = CodexEvent::TurnFailed(TurnFailure::Failed(words.into()));
        let unsaid = CodexEvent::TurnFailed(TurnFailure::Failed(TURN_FAILED.into()));

        // Its status first: said failed at once, its words once they come.
        let mut f = Follower::new(Some("t1".into()), None);
        heard(&mut f, started("u1"));
        assert_eq!(
            heard(&mut f, system_error.clone()),
            [unsaid.clone(), CodexEvent::Idle]
        );
        assert_eq!(heard(&mut f, completed("u1")), std::slice::from_ref(&said));
        // Another turn's completion doesn't speak for it.
        heard(&mut f, started("u2"));
        heard(&mut f, system_error.clone());
        assert_eq!(heard(&mut f, completed("u1")), []);

        // Its completion first: its words, then nothing more.
        let mut f = Follower::new(Some("t1".into()), None);
        heard(&mut f, started("u1"));
        assert_eq!(
            heard(&mut f, completed("u1")),
            [said.clone(), CodexEvent::Idle]
        );
        assert_eq!(heard(&mut f, system_error), []);

        // Its usage limit, as Codex says it on the turn's completion.
        let mut f = Follower::new(Some("t1".into()), None);
        heard(&mut f, started("u1"));
        let limited = json!({"method": "turn/completed", "params": {"threadId": "t1",
            "turn": {"id": "u1", "status": "failed",
            "error": {"message": "You’ve hit your usage limit.", "codexErrorInfo": "usageLimitExceeded"}}}});
        assert_eq!(heard(&mut f, limited), [limit(), CodexEvent::Idle]);
        // The next turn's start leaves it behind.
        heard(&mut f, started("u2"));
        assert_eq!(
            heard(&mut f, completed("u2")),
            [said.clone(), CodexEvent::Idle]
        );

        // As Codex 0.166 recorded a usage limit: its status first, then its
        // error and words, the limit; a finished or interrupted turn, never.
        for (recording, failures) in [
            (
                include_str!("../fixtures/codex/app-server-0.166-failed.jsonl"),
                vec![unsaid, limit()],
            ),
            (
                include_str!("../fixtures/codex/app-server-0.166-ok.jsonl"),
                vec![],
            ),
            (
                include_str!("../fixtures/codex/app-server-0.166-interrupted.jsonl"),
                vec![],
            ),
        ] {
            let mut f = Follower::new(None, None);
            let seen: Vec<CodexEvent> = recording
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .flat_map(|v| f.heard(&v).0)
                .map(|s| s.event)
                .filter(|e| matches!(e, CodexEvent::TurnFailed(_)))
                .collect();
            assert_eq!(seen, failures);
        }
    }

    /// Joined again on a new connection, it subscribes to its thread at
    /// once, takes the thread's status from the answer, keeps what Codex
    /// sends again of its open requests and lets go of the rest (and of
    /// what it answered that Codex never said resolved), and says refused
    /// what the line said into the turn Codex can no longer answer.
    #[test]
    fn joined_again_it_keeps_what_codex_still_asks_and_lets_go_of_the_rest() {
        let mut f = Follower::new(Some("t1".into()), None).at_once();
        f.joined();
        f.heard(&json!({"id": SUBSCRIBE, "result": {"thread": {"id": "t1"}}}));
        f.heard(
            &json!({"method": "turn/started", "params": {"threadId": "t1", "turn": {"id": "u1"}}}),
        );
        let ask = |id: i64| {
            json!({"id": id, "method": "item/commandExecution/requestApproval",
            "params": {"threadId": "t1", "turnId": "u1", "itemId": format!("exec-{id}"),
                "command": "rm a.txt", "cwd": "/repo"}})
        };
        let reply = |request: i64| Reply {
            request: json!(request),
            decision: Decision::Allow,
            answers: None,
        };
        f.heard(&ask(7));
        f.heard(&ask(8));
        f.heard(&ask(9));
        assert!(f.reply(&reply(9)).1.is_some());
        let row = Uuid::new_v4();
        f.line_steer(row, "and the docs").unwrap();
        assert!(!f.confirming());

        let refused: Vec<CodexEvent> = f.rejoin().into_iter().map(|s| s.event).collect();
        assert_eq!(refused, [CodexEvent::SteerRefused(row)]);
        assert!(f.confirming(), "answers wait until it's known what's open");
        let subscribe = f.joined().expect("subscribed again at once");
        assert_eq!(subscribe["method"], "thread/resume");
        // The answer says its turn ended meanwhile; Codex sends 7 again.
        let (seen, _) = f.heard(&json!({"id": SUBSCRIBE, "result": {"thread": {"id": "t1",
            "status": {"type": "idle"}}}}));
        assert!(seen.iter().any(|s| s.event == CodexEvent::Idle), "{seen:?}");
        let (seen, _) = f.heard(&ask(7));
        assert!(
            matches!(seen.as_slice(), [Seen { event: CodexEvent::Asks(a), .. }] if a.request == json!(7))
        );
        let mut gone: Vec<String> = f
            .confirmed()
            .into_iter()
            .map(|s| format!("{:?}", s.event))
            .collect();
        gone.sort();
        let resolved = |id: i64| format!("{:?}", CodexEvent::Resolved(json!(id)));
        assert_eq!(gone, [resolved(8), resolved(9)]);
        assert!(!f.confirming());
        // What it still asks is answered here; what went, isn't.
        assert!(f.reply(&reply(7)).1.is_some());
        assert!(f.reply(&reply(8)).1.is_none());
    }

    /// Codex refusing to follow a thread before its first turn wrote it
    /// down is asked again at its next status; any other refusal ends the
    /// connection, to be made again.
    #[test]
    fn a_refused_subscription_is_asked_again_or_ends_the_connection() {
        let mut f = Follower::new(Some("t1".into()), None).at_once();
        f.joined();
        f.heard(&json!({"id": SUBSCRIBE, "error": {"code": -32600,
            "message": format!("{NO_ROLLOUT} t1")}}));
        assert!(!f.refused());
        let status = json!({"method": "thread/status/changed",
            "params": {"threadId": "t1", "status": {"type": "idle"}}});
        assert!(f.heard(&status).1.is_some(), "asked again");
        f.heard(&json!({"id": SUBSCRIBE, "error": {"code": -32603, "message": "internal error"}}));
        assert!(f.refused());
        assert!(!f.refused(), "said once");
    }

    /// A subscription Codex doesn't answer is given up on within
    /// [`SIGHT_WITHIN`]; Desk's own resume as it joins, which loads the
    /// thread, within [`RESUME_WITHIN`]; neither once answered.
    #[test]
    fn an_unanswered_subscription_has_its_time_and_a_resume_more() {
        let mut f = Follower::new(Some("t1".into()), None).at_once();
        assert_eq!(f.asking(), None);
        f.joined();
        assert_eq!(f.asking(), Some(SIGHT_WITHIN));
        f.heard(&json!({"id": SUBSCRIBE, "result": {"thread": {"id": "t1"}}}));
        assert_eq!(f.asking(), None);

        let (tx, _rx) = oneshot::channel();
        let mut f = Follower::new(Some("t1".into()), None).resuming(json!({}), tx);
        f.joined();
        assert_eq!(f.asking(), Some(RESUME_WITHIN));
    }

    /// The same ask keeps its time; another, as when Desk's own resume is
    /// refused and its subscription is left unanswered, has its own from
    /// then.
    #[test]
    fn an_unanswered_subscription_left_after_a_refused_resume_has_its_own_time() {
        let start = tokio::time::Instant::now();
        let resume = give_up_at(Some(RESUME_WITHIN), None, start);
        assert_eq!(resume, Some((RESUME_WITHIN, start + RESUME_WITHIN)));
        let later = start + Duration::from_secs(10);
        assert_eq!(give_up_at(Some(RESUME_WITHIN), resume, later), resume);
        assert_eq!(
            give_up_at(Some(SIGHT_WITHIN), resume, later),
            Some((SIGHT_WITHIN, later + SIGHT_WITHIN))
        );
        assert_eq!(give_up_at(None, resume, later), None);
    }

    #[test]
    fn a_message_that_isnt_json_is_named_by_its_method_when_it_says_one() {
        assert_eq!(
            method_in(r#"{"method": "item/started", "params": {"#),
            Some("item/started")
        );
        assert_eq!(method_in(r#"{"id": 3, "result": "#), None);
        assert_eq!(method_in("garbage"), None);
    }

    #[test]
    fn a_steer_names_the_running_turn_and_waits_for_one() {
        let mut f = Follower::new(Some("t1".into()), None);
        assert!(f.steer("stop").is_none(), "no turn runs");
        f.heard(
            &json!({"method": "turn/started", "params": {"threadId": "t1", "turn": {"id": "u9"}}}),
        );
        f.heard(&json!({"method": "turn/started", "params": {"threadId": "other", "turn": {"id": "x"}}}));
        assert_eq!(
            f.steer("stop").unwrap(),
            json!({"id": STEER, "method": "turn/steer", "params": {"threadId": "t1",
                "expectedTurnId": "u9", "input": [{"type": "text", "text": "stop"}]}})
        );
        f.heard(&json!({"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u9"}}}));
        assert!(f.steer("stop").is_none());
    }

    #[test]
    fn a_steer_codex_refuses_is_said_so_and_one_it_takes_is_not() {
        let mut f = Follower::new(Some("t1".into()), None);
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        f.steering.extend([first, second]);
        // The breaker's steer is its own: refused, it says nothing here.
        let (seen, _) =
            f.heard(&json!({"id": STEER, "error": {"code": -32600, "message": "no active turn"}}));
        assert!(seen.is_empty());
        let (seen, _) = f.heard(
            &json!({"id": LINE_STEER, "error": {"code": -32600, "message": "no active turn"}}),
        );
        assert!(matches!(
            seen.as_slice(),
            [Seen {
                event: CodexEvent::SteerRefused(row),
                ..
            }] if *row == first
        ));
        let (seen, _) = f.heard(&json!({"id": LINE_STEER, "result": {}}));
        assert!(seen.is_empty());
        assert!(f.steering.is_empty(), "each answer takes its own");
    }

    #[test]
    fn a_failed_command_or_mcp_call_is_a_failure_and_a_good_one_isnt() {
        let item =
            |item: Value| interpret("item/completed", &json!({"threadId": "t1", "item": item}));
        let failed = item(
            json!({"type": "commandExecution", "command": "cargo test", "status": "completed", "exitCode": 101}),
        );
        assert!(
            matches!(failed, Some(Seen { event: CodexEvent::ToolFailed(l), .. }) if l.contains("cargo test"))
        );
        let failed =
            item(json!({"type": "mcpToolCall", "server": "gh", "tool": "pr", "status": "failed"}));
        assert!(
            matches!(failed, Some(Seen { event: CodexEvent::ToolFailed(l), .. }) if l == "gh · pr")
        );
        assert!(item(json!({"type": "commandExecution", "command": "ls", "status": "completed", "exitCode": 0})).is_none());
    }

    #[test]
    fn notifications_become_card_state() {
        let started = |env: Value| json!({"thread": {"id": "t1", "ephemeral": false, "environments": env, "path": "/r/t1.jsonl"}});
        assert_eq!(
            interpret("thread/started", &started(json!([{"cwd": "/repo"}]))),
            Some(Seen {
                thread: "t1".into(),
                event: CodexEvent::Thread {
                    rollout: Some("/r/t1.jsonl".into())
                }
            })
        );
        assert_eq!(
            interpret("thread/started", &started(json!([]))),
            None,
            "Codex's own side thread"
        );
        assert_eq!(
            interpret(
                "thread/status/changed",
                &json!({"threadId": "t1", "status": {"type": "active", "activeFlags": ["waitingOnApproval"]}})
            ),
            Some(Seen {
                thread: "t1".into(),
                event: CodexEvent::Working { waiting: true }
            })
        );
        assert_eq!(
            interpret(
                "thread/status/changed",
                &json!({"threadId": "t1", "status": {"type": "idle"}})
            )
            .map(|s| s.event),
            Some(CodexEvent::Idle)
        );
        assert_eq!(
            interpret("item/started", &json!({"threadId": "t1", "item": {"type": "commandExecution", "command": "cargo test"}})).map(|s| s.event),
            Some(CodexEvent::Tool("Bash(cargo test)".into()))
        );
        assert_eq!(interpret("item/agentMessage/delta", &json!({})), None);
        assert_eq!(
            interpret(
                "thread/started",
                &json!({"thread": {"id": "t2", "parentThreadId": "t1", "environments": [{"cwd": "/repo"}]}})
            ),
            Some(Seen {
                thread: "t1".into(),
                event: CodexEvent::Child("t2".into())
            }),
            "a sub-agent's thread is its parent's"
        );
    }

    /// A script standing in for `codex app-server`: `body` runs once it has
    /// opened the socket path it was told to listen on.
    fn stand_in(dir: &Path, body: &str) -> (PathBuf, PathBuf) {
        let program = dir.join("fake-codex");
        workforce_common::executable::write(
            &program,
            format!("#!/bin/sh\n: > \"${{3#unix://}}\"\n{body}\n"),
        )
        .unwrap();
        (program, dir.join("s.sock"))
    }

    fn gone(pid: u32) -> bool {
        !alive(pid)
    }

    #[tokio::test]
    async fn a_server_that_winds_down_when_asked_is_not_killed() {
        let dir = tempfile::tempdir().unwrap();
        let said = dir.path().join("said");
        let (program, socket) = stand_in(
            dir.path(),
            &format!(
                "trap 'echo asked > \"{}\"; exit 0' TERM\nwhile :; do sleep 1; done",
                said.display()
            ),
        );
        let env = BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
        let server = AppServer::start(&program, socket.clone(), &env, None, CommandShell::Login)
            .await
            .unwrap();
        let pid = server.pid().unwrap();
        let started = std::time::Instant::now();
        server.stop();
        let left = wait_gone(vec![pid], Duration::from_secs(4)).await;
        assert!(left.is_empty(), "still running");
        assert!(started.elapsed() < Duration::from_secs(4), "not waited out");
        assert!(said.exists(), "it was asked, and wound down itself");
    }

    #[tokio::test]
    async fn a_process_that_is_not_the_server_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut other = Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = other.id().unwrap();
        // The number was the server's once; it is someone else's now.
        let outcome =
            stop_app_server(pid, &dir.path().join("s.sock"), Duration::from_millis(200)).await;
        assert_eq!(outcome, Stopped::Unconfirmed);
        assert!(!gone(pid));
        other.kill().await.unwrap();
    }

    #[test]
    fn rollouts_are_found_by_thread_id() {
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join(".codex/sessions/2026/10/27");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-2026-10-27T17-06-33-t1.jsonl"), "").unwrap();
        assert!(find_rollout(home.path(), "t1").is_some());
        assert!(find_rollout(home.path(), "t2").is_none());
    }

    #[test]
    fn a_folder_that_cant_be_read_does_not_end_the_search() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let sessions = home.path().join(".codex/sessions");
        let locked = sessions.join("2026/10/26");
        let open = sessions.join("2026/10/27");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::create_dir_all(&open).unwrap();
        std::fs::write(open.join("rollout-2026-10-27T17-06-33-t1.jsonl"), "").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let found = find_rollout(home.path(), "t1").is_some();
        let all = rollouts(home.path()).len();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(found);
        assert_eq!(all, 1);
    }

    #[test]
    fn a_sparse_update_folds_into_the_last_read() {
        let read = json!({"accountId": "acct-1", "rateLimits": {"planType": "pro",
            "primary": {"usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1793300000},
            "secondary": {"usedPercent": 40, "windowDurationMins": 10080, "resetsAt": 1793800000}}});
        let first = merge_limits(None, &read).unwrap();
        assert_eq!(
            account_of(&first),
            LocalAccount {
                ids: vec!["acct-1".into()],
                plan: Some("pro".into())
            }
        );
        let update = json!({"rateLimits": {"planType": null,
            "primary": {"usedPercent": 15, "windowDurationMins": null, "resetsAt": 1793300000}}});
        let merged = merge_limits(Some(&first), &update).unwrap();
        assert_eq!(merged["rateLimits"]["primary"]["usedPercent"], 15);
        assert_eq!(
            merged["rateLimits"]["primary"]["windowDurationMins"], 300,
            "null keeps it"
        );
        assert_eq!(
            merged["rateLimits"]["secondary"]["usedPercent"], 40,
            "absent keeps it"
        );
        assert_eq!(merged["rateLimits"]["planType"], "pro");
        assert_eq!(merged["accountId"], "acct-1");
        assert_eq!(merge_limits(Some(&first), &json!({"other": 1})), None);
    }

    /// The escalated command a spike on CLI 0.166 was asked, as it came.
    fn escalated() -> Value {
        json!({"kind": "command", "threadId": "t1", "turnId": "u1", "itemId": "exec-1",
            "startedAtMs": 1793635270599_i64, "environmentId": "local",
            "reason": "Do you want to allow deleting victim.txt?",
            "command": "/bin/zsh -lc 'rm victim.txt'", "cwd": "/Users/k/repo",
            "commandActions": [{"type": "unknown", "command": "rm victim.txt"}],
            "proposedExecpolicyAmendment": ["rm", "victim.txt"],
            "availableDecisions": ["accept",
                {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["rm", "victim.txt"]}},
                "cancel"]})
    }

    #[test]
    fn a_command_request_offers_what_codex_does_without_standing_rules() {
        let home = Path::new("/Users/k");
        let seen = ask_of(
            "item/commandExecution/requestApproval",
            &json!(0),
            &escalated(),
            &Changed::default(),
            Some(home),
        )
        .unwrap();
        assert_eq!(seen.thread, "t1");
        assert_eq!(
            seen.event,
            CodexEvent::Asks(Ask {
                request: json!(0),
                tool: "Bash".into(),
                detail: "rm victim.txt".into(),
                why: Some("in ~/repo · Do you want to allow deleting victim.txt?".into()),
                choices: vec![Decision::Allow, Decision::Cancel],
                whole: Some(crate::model::Request {
                    tool: "Bash".into(),
                    input: json!({"command": "/bin/zsh -lc 'rm victim.txt'", "kind": "command",
                        "environmentId": "local"}),
                    cwd: Some("/Users/k/repo".into()),
                    read_only: false,
                }),
            }),
            "the amendment writes a rule: the terminal's to offer"
        );
        let mut plain = escalated();
        plain.as_object_mut().unwrap().remove("availableDecisions");
        plain.as_object_mut().unwrap().remove("commandActions");
        let Some(CodexEvent::Asks(ask)) = ask_of(
            "item/commandExecution/requestApproval",
            &json!(4),
            &plain,
            &Changed::default(),
            None,
        )
        .map(|s| s.event) else {
            panic!("an ask")
        };
        assert_eq!(ask.detail, "/bin/zsh -lc 'rm victim.txt'");
        assert_eq!(
            ask.choices,
            [
                Decision::Allow,
                Decision::AllowForSession,
                Decision::Deny,
                Decision::Cancel
            ],
            "unlisted: all four"
        );
        for other in [
            "item/tool/requestUserInput",
            "mcpServer/elicitation/request",
            "execCommandApproval",
        ] {
            assert_eq!(
                ask_of(other, &json!(1), &escalated(), &Changed::default(), None),
                None
            );
        }
    }

    #[test]
    fn what_a_later_codex_adds_to_a_request_is_named_as_left_out() {
        let input = |params: &Value| {
            let seen = ask_of(
                "item/commandExecution/requestApproval",
                &json!(0),
                params,
                &Changed::default(),
                None,
            );
            match seen.map(|s| s.event) {
                Some(CodexEvent::Asks(ask)) => ask.whole.unwrap().input,
                other => panic!("an ask: {other:?}"),
            }
        };
        assert!(told_whole(&input(&escalated())));
        let mut more = escalated();
        more["sandbox"] = json!("off");
        more["later"] = Value::Null;
        let input = input(&more);
        assert_eq!(input[LEFT_OUT], json!(["sandbox"]));
        assert!(!told_whole(&input));

        let ask = |method: &str, params: Value, change: Value| {
            let mut changed = Changed::default();
            changed.files.insert("i1".into(), vec!["/r/a".into()]);
            changed.diffs.insert("i1".into(), vec![change]);
            let seen = ask_of(method, &json!(0), &params, &changed, None);
            match seen.map(|s| s.event) {
                Some(CodexEvent::Asks(ask)) => ask.whole.unwrap().input,
                other => panic!("an ask: {other:?}"),
            }
        };
        let of = |mut params: Value| {
            params["threadId"] = json!("t1");
            params["itemId"] = json!("i1");
            params
        };
        let edit = |change| ask("item/fileChange/requestApproval", of(json!({})), change);
        let change = json!({"path": "/r/a", "kind": {"type": "update"}, "diff": "+1"});
        assert!(told_whole(&edit(change.clone())));
        let mut moded = change.clone();
        moded["mode"] = json!("0777");
        assert_eq!(edit(moded)[LEFT_OUT], json!(["mode"]));
        let mut untold = change;
        untold.as_object_mut().unwrap().remove("diff");
        untold["kind"]["move_path"] = json!("/r/b");
        let untold = edit(untold);
        assert!(untold["changes"][0].get("diff").is_none() && !told_whole(&untold));

        let grants = |asked: Value| {
            let params = of(json!({"permissions": asked}));
            ask("item/permissions/requestApproval", params, json!({}))
        };
        let network = json!({"network": {"enabled": true}});
        assert!(told_whole(&grants(network.clone())));
        let mut wider = network;
        wider["devices"] = json!(["camera"]);
        assert_eq!(grants(wider)[LEFT_OUT], json!(["devices"]));
    }

    #[test]
    fn a_request_desk_cannot_show_whole_says_so_and_a_delete_shows_no_contents() {
        let mut long = escalated();
        long["command"] = json!("x".repeat(9000));
        let Some(CodexEvent::Asks(ask)) = ask_of(
            "item/commandExecution/requestApproval",
            &json!(0),
            &long,
            &Changed::default(),
            None,
        )
        .map(|s| s.event) else {
            panic!("an ask")
        };
        let input = &ask.whole.unwrap().input;
        assert_eq!(input["clipped"], true);
        assert!(
            input.get("proposedExecpolicyAmendment").is_none(),
            "never sent: not what runs"
        );
        let mut changed = Changed::default();
        changed.files.insert("fc".into(), vec!["/r/.env".into()]);
        changed.diffs.insert(
            "fc".into(),
            vec![json!({"path": "/r/.env", "kind": {"type": "delete"}, "diff": "-SECRET=1"})],
        );
        let params = json!({"threadId": "t1", "turnId": "u1", "itemId": "fc", "startedAtMs": 1});
        let Some(CodexEvent::Asks(ask)) = ask_of(
            "item/fileChange/requestApproval",
            &json!(1),
            &params,
            &changed,
            None,
        )
        .map(|s| s.event) else {
            panic!("an ask")
        };
        let input = &ask.whole.unwrap().input;
        assert!(!input.to_string().contains("SECRET"), "{input}");
        assert!(input.get("clipped").is_none());
        // Its item never seen: nothing whole to decide on.
        let Some(CodexEvent::Asks(ask)) = ask_of(
            "item/fileChange/requestApproval",
            &json!(2),
            &params,
            &Changed::default(),
            None,
        )
        .map(|s| s.event) else {
            panic!("an ask")
        };
        assert!(ask.whole.is_none());
    }

    #[test]
    fn a_question_or_an_mcp_request_is_the_terminal_s_to_answer() {
        let mut f = Follower::new(Some("t1".into()), None);
        let (seen, send) = f.heard(&json!({"id": 9, "method": "mcpServer/elicitation/request",
            "params": {"threadId": "t1", "serverName": "db", "mode": "form",
                "message": "Which database?", "requestedSchema": {"type": "object", "properties": {}}}}));
        assert_eq!(send, None, "never answered from Desk");
        let [Seen {
            event:
                CodexEvent::Question {
                    request,
                    question,
                    permission: true,
                    ..
                },
            ..
        }] = &seen[..]
        else {
            panic!("{seen:?}")
        };
        assert_eq!(
            (
                request,
                question.tool.as_str(),
                question.detail.as_str(),
                question.why.as_deref()
            ),
            (&json!(9), "Input", "Which database?", Some("(db)"))
        );
        let (seen, _) = f.heard(&json!({"id": 10, "method": "item/tool/requestUserInput",
            "params": {"threadId": "other", "turnId": "u", "itemId": "i", "isBlocking": true,
                "questions": [{"id": "a", "header": "H", "question": "Q?"}]}}));
        assert!(seen.is_empty(), "another thread's");
        for (id, approves) in [
            ("mcp_tool_call_approval_call-1", true),
            ("codex-mcp-conversation-grant-1", true),
            ("confirm_path", false),
        ] {
            let params = json!({"threadId": "t1", "questions": [{"id": id, "question": "Go on?"}]});
            let seen = question_of("item/tool/requestUserInput", &json!(11), &params);
            assert!(
                matches!(seen.unwrap().event, CodexEvent::Question { permission, .. } if permission == approves),
                "{id}"
            );
        }
    }

    /// A move's destination is one of the files a change touches, and a
    /// grant of a folder rides with the request for Desk to refuse a boss.
    #[test]
    fn a_file_change_names_where_a_move_goes_and_any_grant_it_asks() {
        let mut f = Follower::new(Some("t1".into()), Some(PathBuf::from("/Users/k")));
        f.heard(
            &json!({"method": "item/started", "params": {"threadId": "t1",
            "item": {"type": "fileChange", "id": "fc-2", "status": "inProgress",
                "changes": [{"path": "/Users/k/repo/a.rs",
                    "kind": {"type": "update", "move_path": "/Users/k/other/a.rs"}, "diff": ""}]}}}),
        );
        // A later word about the item names another file.
        f.heard(
            &json!({"method": "item/updated", "params": {"threadId": "t1",
            "item": {"type": "fileChange", "id": "fc-2",
                "changes": [{"path": "/Users/k/.zshrc", "kind": "update", "diff": ""}]}}}),
        );
        let (seen, _) = f.heard(
            &json!({"id": 8, "method": "item/fileChange/requestApproval",
            "params": {"threadId": "t1", "turnId": "u1", "itemId": "fc-2",
                "grantRoot": "/Users/k"}}),
        );
        let [Seen {
            event: CodexEvent::Asks(ask),
            ..
        }] = &seen[..]
        else {
            panic!("{seen:?}")
        };
        let whole = ask.whole.as_ref().unwrap();
        assert_eq!(
            (&whole.input["paths"], &whole.input["grantRoot"]),
            (
                &json!([
                    "/Users/k/repo/a.rs",
                    "/Users/k/other/a.rs",
                    "/Users/k/.zshrc"
                ]),
                &json!("/Users/k")
            )
        );
        assert_eq!(
            whole.input["changes"][0]["kind"]["move_path"],
            "/Users/k/other/a.rs"
        );
    }

    #[test]
    fn a_file_change_request_names_the_files_its_item_did() {
        let mut f = Follower::new(Some("t1".into()), Some(PathBuf::from("/Users/k")));
        f.heard(
            &json!({"method": "item/started", "params": {"threadId": "t1",
            "item": {"type": "fileChange", "id": "fc-1", "status": "inProgress",
                "changes": [{"path": "/Users/k/repo/a.rs", "kind": "update", "diff": ""},
                            {"path": "/etc/hosts", "kind": "update", "diff": ""}]}}}),
        );
        // A later word says the hosts change whole.
        f.heard(
            &json!({"method": "item/updated", "params": {"threadId": "t1",
            "item": {"type": "fileChange", "id": "fc-1", "status": "inProgress",
                "changes": [{"path": "/etc/hosts", "kind": "update",
                    "diff": "+127.0.0.1 bank.example"}]}}}),
        );
        let (seen, send) = f.heard(
            &json!({"id": 7, "method": "item/fileChange/requestApproval",
            "params": {"threadId": "t1", "turnId": "u1", "itemId": "fc-1", "startedAtMs": 1,
                "reason": "needs write access"}}),
        );
        assert_eq!(
            send, None,
            "a request is answered only when the person does"
        );
        let [Seen {
            event: CodexEvent::Asks(ask),
            ..
        }] = &seen[..]
        else {
            panic!("{seen:?}")
        };
        assert_eq!(
            (ask.tool.as_str(), ask.detail.as_str()),
            ("Edit", "~/repo/a.rs, /etc/hosts")
        );
        assert_eq!(ask.why.as_deref(), Some("needs write access"));
        assert_eq!(ask.request, json!(7));
        // What its boss decides on is what changes, not why Codex says so.
        let input = &ask.whole.as_ref().unwrap().input;
        assert_eq!(input["changes"][1]["path"], "/etc/hosts");
        assert_eq!(input["changes"][1]["diff"], "+127.0.0.1 bank.example");
        assert_eq!(input["changes"].as_array().unwrap().len(), 2);
        assert!(!input.to_string().contains("needs write access"));
    }

    #[test]
    fn it_subscribes_to_its_thread_once_it_has_one_and_again_when_refused() {
        let mut f = Follower::new(None, None);
        assert_eq!(f.joined(), None, "no thread yet");
        let active = json!({"method": "thread/status/changed",
            "params": {"threadId": "t1", "status": {"type": "active", "activeFlags": []}}});
        assert_eq!(f.heard(&active).1, None, "not its thread yet");
        f.heard(
            &json!({"method": "thread/started", "params": {"thread": {"id": "t1",
            "environments": [{"cwd": "/repo"}]}}}),
        );
        let other = json!({"method": "thread/status/changed",
            "params": {"threadId": "side", "status": {"type": "active", "activeFlags": []}}});
        assert_eq!(f.heard(&other).1, None, "only its own thread");
        let resume = json!({"id": SUBSCRIBE, "method": "thread/resume", "params": {"threadId": "t1", "excludeTurns": true}});
        assert_eq!(f.heard(&active).1, Some(resume.clone()));
        assert_eq!(f.heard(&active).1, None, "asked once");
        f.heard(&json!({"id": SUBSCRIBE, "error": {"code": -32600,
            "message": format!("{NO_ROLLOUT} t1")}}));
        assert_eq!(
            f.heard(&active).1,
            Some(resume),
            "again, at its next status"
        );
        // Taken back: its thread is known, and it subscribes at once.
        let mut launched = Follower::new(Some("t9".into()), None);
        assert_eq!(
            launched.joined(),
            None,
            "known, not taken back: once its TUI has loaded it"
        );
        let status = json!({"method": "thread/status/changed",
            "params": {"threadId": "t9", "status": {"type": "idle"}}});
        assert!(launched.heard(&status).1.is_some());
        let (seen, _) = launched
            .heard(&json!({"id": SUBSCRIBE, "result": {"approvalsReviewer": "auto_review"}}));
        assert_eq!(
            seen,
            [Seen {
                thread: "t9".into(),
                event: CodexEvent::Runs(Runs {
                    reviewer: Some("auto_review".into()),
                    sandbox: None,
                    network: None,
                })
            }],
            "a new thread's start was said already, once"
        );
        let mut back = Follower::new(Some("t9".into()), None).at_once();
        assert_eq!(
            back.joined(),
            Some(
                json!({"id": SUBSCRIBE, "method": "thread/resume", "params": {"threadId": "t9", "excludeTurns": true}})
            )
        );
    }

    /// Every request 0.166's app-server sends is Desk's to answer, its
    /// TUI's, or none Desk knows: each the thread's is seen, and only
    /// Desk's are open for Desk to answer. One naming no thread is none
    /// of its session's waits.
    #[test]
    fn every_request_0_166_sends_is_desks_or_its_tuis_and_any_other_is_unknown() {
        let mut f = Follower::new(Some("t1".into()), None);
        let mut kinds = Vec::new();
        for line in include_str!("../fixtures/codex/server-requests-0.166.jsonl").lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            let method = v["method"].as_str().unwrap().to_string();
            let (seen, send) = f.heard(&v);
            assert_eq!(send, None, "{method}: never answered as it is heard");
            let kind = match seen.as_slice() {
                [Seen {
                    event: CodexEvent::Asks(a),
                    ..
                }] => a.tool.clone(),
                [Seen {
                    event: CodexEvent::Question { .. },
                    ..
                }] => "Question".into(),
                [Seen {
                    event: CodexEvent::Elsewhere { known: true, .. },
                    ..
                }] => "Tui".into(),
                [] => "No thread's".into(),
                other => panic!("{method}: {other:?}"),
            };
            kinds.push((method, kind));
        }
        let owners: Vec<(&str, Owner)> = kinds
            .iter()
            .map(|(m, _)| (m.as_str(), owner_of(m)))
            .collect();
        assert!(
            owners[..5].iter().all(|(_, o)| *o == Owner::Desk),
            "{owners:?}"
        );
        assert!(
            owners[5..].iter().all(|(_, o)| *o == Owner::Tui),
            "{owners:?}"
        );
        assert_eq!(kinds[4].1, "Permissions");
        let unthreaded: Vec<&str> = kinds
            .iter()
            .filter(|(_, k)| k == "No thread's")
            .map(|(m, _)| m.as_str())
            .collect();
        assert_eq!(
            unthreaded,
            ["account/chatgptAuthTokens/refresh", "attestation/generate"]
        );
        assert!(kinds
            .iter()
            .any(|(m, k)| m == "execCommandApproval" && k == "Tui"));
        let (seen, _) =
            f.heard(&json!({"id": 31, "method": "item/tool/call", "params": {"threadId": "t2"}}));
        assert_eq!(seen, [], "another thread's");
        let (seen, _) =
            f.heard(&json!({"id": 30, "method": "item/someday/new", "params": {"threadId": "t1"}}));
        assert_eq!(
            seen[0].event,
            CodexEvent::Elsewhere {
                request: json!(30),
                method: "item/someday/new".into(),
                known: false
            }
        );
        assert_eq!(owner_of("item/someday/new"), Owner::Unknown);
    }

    /// A permissions request is allowed with exactly what it asks, for its
    /// turn, and denied with nothing; never for the session, never with a
    /// stricter review.
    #[test]
    fn a_permissions_request_is_granted_what_it_asks_for_its_turn_or_nothing() {
        let request = |id: i64| {
            json!({"id": id, "method": "item/permissions/requestApproval", "params": {
                "threadId": "t1", "turnId": "u1", "itemId": "perm-1", "startedAtMs": 1,
                "cwd": "/repo", "reason": "Select a workspace root",
                "permissions": {"network": {"enabled": true},
                    "fileSystem": {"write": ["/repo", "/shared"]}, "later": {"x": 1}}}})
        };
        let mut f = Follower::new(Some("t1".into()), None);
        let (seen, _) = f.heard(&request(7));
        let CodexEvent::Asks(ask) = &seen[0].event else {
            panic!("{seen:?}")
        };
        assert_eq!(ask.tool, "Permissions");
        assert_eq!(ask.detail, "network access; write /repo, /shared");
        assert_eq!(ask.choices, [Decision::Allow, Decision::Deny]);
        assert_eq!(
            ask.whole.as_ref().unwrap().input,
            json!({"permissions": {"network": {"enabled": true},
                "fileSystem": {"write": ["/repo", "/shared"]}}, "cwd": "/repo",
                LEFT_OUT: ["later"]})
        );
        let reply = |id: i64, decision| Reply {
            request: json!(id),
            decision,
            answers: None,
        };
        assert_eq!(
            f.reply(&reply(7, Decision::Allow)).1,
            Some(
                json!({"id": 7, "result": {"permissions": {"network": {"enabled": true},
                "fileSystem": {"write": ["/repo", "/shared"]}}, "scope": "turn"}})
            )
        );
        f.heard(&request(8));
        assert_eq!(
            f.reply(&reply(8, Decision::Deny)).1,
            Some(json!({"id": 8, "result": {"permissions": {}, "scope": "turn"}}))
        );
        f.heard(&request(9));
        assert_eq!(
            f.reply(&reply(9, Decision::Cancel)).1,
            Some(json!({"id": 9, "result": {"permissions": {}, "scope": "turn"}})),
            "cancelled as a boss closing its session cancels: nothing granted"
        );
    }

    #[test]
    fn requests_of_another_thread_and_resolutions_are_told_apart() {
        let mut f = Follower::new(Some("t1".into()), None);
        let mut child = escalated();
        child["threadId"] = json!("child");
        let (seen, _) = f.heard(
            &json!({"id": 0, "method": "item/commandExecution/requestApproval", "params": child}),
        );
        assert!(seen.is_empty(), "a sub-agent's asks stay its terminal's");
        let (seen, _) = f.heard(&json!({"method": "serverRequest/resolved",
            "params": {"threadId": "t1", "requestId": 0}}));
        assert_eq!(
            seen,
            [Seen {
                thread: "t1".into(),
                event: CodexEvent::Resolved(json!(0))
            }]
        );
        assert_eq!(
            answer_of(
                &Reply {
                    request: json!(0),
                    decision: Decision::AllowForSession,
                    answers: None,
                },
                None
            ),
            Some(json!({"id": 0, "result": {"decision": "acceptForSession"}}))
        );
        assert_eq!(
            answer_of(
                &Reply {
                    request: json!(0),
                    decision: Decision::Terminal,
                    answers: None,
                },
                None
            ),
            None
        );
    }

    /// A stand-in app-server on a socket of its own: what each test does
    /// with the connection the observer opens.
    pub(crate) async fn fake_server(
        socket: &Path,
    ) -> tokio::task::JoinHandle<tokio_tungstenite::WebSocketStream<UnixStream>> {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        })
    }

    /// An app-server on `socket` that takes each connection made to it.
    pub(crate) fn fake_servers(
        socket: &Path,
    ) -> mpsc::UnboundedReceiver<tokio_tungstenite::WebSocketStream<UnixStream>> {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if let Ok(ws) = tokio_tungstenite::accept_async(stream).await {
                    let _ = tx.send(ws);
                }
            }
        });
        rx
    }

    /// The next message the observer sends whose `method` (or answer) is
    /// `what`, skipping the rest.
    pub(crate) async fn next_sent(
        ws: &mut tokio_tungstenite::WebSocketStream<UnixStream>,
        what: impl Fn(&Value) -> bool,
    ) -> Value {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("in time")
                .expect("open")
                .unwrap();
            if let Message::Text(t) = msg {
                let v: Value = serde_json::from_str(&t).unwrap();
                if what(&v) {
                    return v;
                }
            }
        }
    }

    pub(crate) async fn say(ws: &mut tokio_tungstenite::WebSocketStream<UnixStream>, v: Value) {
        ws.send(Message::text(v.to_string())).await.unwrap();
    }

    /// The app-server's connection lost while its TUI lives: the observer
    /// follows the thread again, keeps what Codex sends again of what it
    /// had open, answers again what Codex never had Desk's answer to, and
    /// lets go of what Codex no longer asks.
    #[tokio::test]
    async fn the_observer_follows_again_and_keeps_what_codex_still_asks() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let mut servers = fake_servers(&socket);
        let (events, mut seen) = mpsc::channel(16);
        let (replies, answers) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        tokio::spawn(observe(
            socket,
            Follower::new(Some("t1".into()), None).at_once(),
            events,
            answers,
            mpsc::unbounded_channel().1,
            mpsc::unbounded_channel().1,
            None,
            cancel.clone(),
        ));
        let asked = |id: i64| json!({"id": id, "method": "item/commandExecution/requestApproval", "params": escalated()});
        let allow = |id: i64| Reply {
            request: json!(id),
            decision: Decision::Allow,
            answers: None,
        };
        let accepted = |id: i64| json!({"id": id, "result": {"decision": "accept"}});
        let mut next = async || {
            tokio::time::timeout(Duration::from_secs(5), seen.recv())
                .await
                .unwrap()
                .unwrap()
                .event
        };
        let followed = async |ws: &mut tokio_tungstenite::WebSocketStream<UnixStream>,
                              status: Value| {
            let resume = next_sent(ws, |v| v["method"] == "thread/resume").await;
            say(
                ws,
                json!({"id": resume["id"], "result": {"thread": {"id": "t1", "status": status}}}),
            )
            .await;
        };
        let mut ws = servers.recv().await.unwrap();
        followed(&mut ws, json!({"type": "active", "activeFlags": []})).await;
        for id in [0, 3, 5] {
            say(&mut ws, asked(id)).await;
            assert!(matches!(next().await, CodexEvent::Asks(a) if a.request == json!(id)));
        }
        // Answered, and the connection lost before Codex said so.
        replies.send(allow(0)).unwrap();
        assert_eq!(
            next_sent(&mut ws, |v| v.get("result").is_some()).await,
            accepted(0)
        );
        assert_eq!(next().await, CodexEvent::Answered(json!(0)));
        drop(ws);

        let mut ws = servers.recv().await.unwrap();
        next_sent(&mut ws, |v| v["method"] == "initialize").await;
        followed(
            &mut ws,
            json!({"type": "active", "activeFlags": ["waitingOnApproval"]}),
        )
        .await;
        assert_eq!(next().await, CodexEvent::Working { waiting: true });
        // Codex sends again what it still asks, 0 and 3, never 5: 0's
        // answer goes again, 3 is still asked.
        say(&mut ws, asked(0)).await;
        assert_eq!(
            next_sent(&mut ws, |v| v.get("result").is_some()).await,
            accepted(0)
        );
        say(&mut ws, asked(3)).await;
        assert!(matches!(next().await, CodexEvent::Asks(a) if a.request == json!(3)));
        assert_eq!(next().await, CodexEvent::Resolved(json!(5)));
        replies.send(allow(3)).unwrap();
        assert_eq!(
            next_sent(&mut ws, |v| v.get("result").is_some()).await,
            accepted(3)
        );
        assert_eq!(next().await, CodexEvent::Answered(json!(3)));
        cancel.cancel();
    }

    /// A Codex session Desk lost sight of is followed again once its
    /// app-server answers: said found, its thread's status as it is now.
    /// A subscription Codex never answers ends its connection, to be made
    /// again.
    #[tokio::test]
    async fn a_session_desk_lost_sight_of_is_found_again_and_an_unanswered_subscription_asked_again(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let mut servers = fake_servers(&socket);
        let (events, mut seen) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        tokio::spawn(observe(
            socket,
            Follower::new(Some("t1".into()), None).at_once(),
            events,
            mpsc::unbounded_channel().1,
            mpsc::unbounded_channel().1,
            mpsc::unbounded_channel().1,
            None,
            cancel.clone(),
        ));
        // Asked, never answered: given up on, and asked again on a new
        // connection.
        let mut ws = servers.recv().await.unwrap();
        next_sent(&mut ws, |v| v["method"] == "thread/resume").await;
        let again = tokio::time::timeout(SIGHT_WITHIN * 2, servers.recv())
            .await
            .expect("connected again")
            .unwrap();
        drop((ws, again));
        // Every connection lost at once: lost sight of, said once.
        let lost = tokio::time::timeout(SIGHT_WITHIN * 3, async {
            loop {
                tokio::select! {
                    ws = servers.recv() => drop(ws),
                    lost = seen.recv() => return lost.unwrap().event,
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(lost, CodexEvent::Lost);
        let mut ws = tokio::time::timeout(LOST_AGAIN * 4, servers.recv())
            .await
            .expect("tried again")
            .unwrap();
        // Its app-server back: followed, found, and where its thread is.
        let resume = next_sent(&mut ws, |v| v["method"] == "thread/resume").await;
        say(
            &mut ws,
            json!({"id": resume["id"], "result": {"thread": {"id": "t1",
                "status": {"type": "active", "activeFlags": []}}}}),
        )
        .await;
        let mut next = async || {
            tokio::time::timeout(Duration::from_secs(5), seen.recv())
                .await
                .unwrap()
                .unwrap()
                .event
        };
        assert_eq!(next().await, CodexEvent::Found);
        assert_eq!(next().await, CodexEvent::Working { waiting: false });
        cancel.cancel();
    }

    #[tokio::test]
    async fn the_observer_hears_what_codex_asks_and_answers_it() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let server = fake_server(&socket).await;
        let (events, mut seen) = mpsc::channel(16);
        let (replies, answers) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let observer = tokio::spawn(observe(
            socket,
            Follower::new(Some("t1".into()), None).at_once(),
            events,
            answers,
            mpsc::unbounded_channel().1,
            mpsc::unbounded_channel().1,
            None,
            cancel.clone(),
        ));
        let mut ws = server.await.unwrap();
        let method = |m: &'static str| move |v: &Value| v["method"] == m;
        next_sent(&mut ws, method("initialize")).await;
        let resume = next_sent(&mut ws, method("thread/resume")).await;
        assert_eq!(resume["params"]["threadId"], "t1");
        say(
            &mut ws,
            json!({"id": resume["id"], "result": {"thread": {"id": "t1"}}}),
        )
        .await;
        say(&mut ws, json!({"id": 0, "method": "item/commandExecution/requestApproval", "params": escalated()})).await;
        // Something it is never to answer: the TUI's.
        say(
            &mut ws,
            json!({"id": 1, "method": "item/tool/requestUserInput", "params": {"threadId": "t1"}}),
        )
        .await;
        let got = tokio::time::timeout(Duration::from_secs(5), seen.recv())
            .await
            .unwrap()
            .unwrap();
        let CodexEvent::Asks(ask) = got.event else {
            panic!("{got:?}")
        };
        replies
            .send(Reply {
                request: ask.request,
                decision: Decision::Allow,
                answers: None,
            })
            .unwrap();
        let answer = next_sent(&mut ws, |v| v.get("result").is_some()).await;
        assert_eq!(answer, json!({"id": 0, "result": {"decision": "accept"}}));
        macro_rules! next {
            () => {
                tokio::time::timeout(Duration::from_secs(5), seen.recv())
                    .await
                    .unwrap()
                    .unwrap()
            };
        }
        assert_eq!(next!().event, CodexEvent::Answered(json!(0)));
        say(&mut ws, json!({"method": "serverRequest/resolved", "params": {"threadId": "t1", "requestId": 0}})).await;
        assert_eq!(next!().event, CodexEvent::Resolved(json!(0)));
        // Answered again, after: not sent, and said so.
        replies
            .send(Reply {
                request: json!(0),
                decision: Decision::Allow,
                answers: None,
            })
            .unwrap();
        assert_eq!(next!().event, CodexEvent::Late(json!(0)));
        // The server goes (without a goodbye) for good: the observer tries
        // to follow it again, says it lost sight of it once none follows
        // within its time, once, and keeps trying until it is stopped.
        drop(ws);
        let lost = tokio::time::timeout(SIGHT_WITHIN * 3, seen.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lost.event, CodexEvent::Lost);
        assert!(
            tokio::time::timeout(LOST_AGAIN * 4, seen.recv())
                .await
                .is_err(),
            "said once"
        );
        assert!(!observer.is_finished());
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), observer)
            .await
            .unwrap()
            .unwrap();
        assert!(seen.recv().await.is_none());
    }

    /// A stand-in Codex whose app-server answers its rate-limit read with
    /// `answer`, a line that isn't JSON and its greeting's answer first.
    fn limits_server(dir: &Path, name: &str, answer: &serde_json::Value) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let script = [
            "#!/bin/sh".to_string(),
            "[ \"$1\" = app-server ] || exit 2".to_string(),
            "while read -r line; do".to_string(),
            "  case \"$line\" in".to_string(),
            "    *'\"initialize\"'*) echo '{\"id\":1,\"result\":{}}'; echo 'not json' ;;"
                .to_string(),
            format!("    *rateLimits/read*) echo '{answer}' ;;"),
            "  esac".to_string(),
            "done".to_string(),
        ]
        .join("\n");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn a_one_off_app_server_says_the_accounts_limits_with_no_model_call() {
        let dir = tempfile::tempdir().unwrap();
        let read = |program: PathBuf| {
            let cwd = dir.path().to_path_buf();
            async move { read_limits(&program, &BTreeMap::new(), &cwd).await }
        };
        let snapshot = read(limits_server(
            dir.path(),
            "codex",
            &json!({ "id": LIMITS_READ, "result": { "accountId": "acct-1", "rateLimits": {
                "primary": { "usedPercent": 42, "windowDurationMins": 300, "resetsAt": 4_102_444_800_i64 } } } }),
        ))
        .await
        .unwrap();
        assert_eq!(snapshot["rateLimits"]["primary"]["usedPercent"], 42);
        assert_eq!(snapshot["accountId"], "acct-1");
        assert_eq!(
            read(limits_server(
                dir.path(),
                "refusing",
                &json!({ "id": LIMITS_READ, "error": { "code": -32600, "message": "not signed in" } }),
            ))
            .await,
            Err("not signed in".to_string())
        );
        assert_eq!(
            read(dir.path().join("missing")).await,
            Err("Codex couldn't be run".to_string())
        );
    }
}
