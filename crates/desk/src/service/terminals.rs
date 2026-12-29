//! Terminals: plain login shells Desk opens, with whatever environment Desk
//! asks them to carry (so a `claude` started in one loads Desk's hooks).
//! The shell's working directory is followed as it moves and kept, with its
//! environment, in Postgres: a terminal the holder kept is taken back as it
//! is after a hub restart; one a reboot ended is reopened where it was.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio_postgres::Row;
use uuid::Uuid;

use serde_json::Value;

use super::{check_env, Desk, DeskError, Live, Persist, RestorePolicy, State};
use crate::claude::{self, Hook};
use crate::holder::{Held, Holder};
use crate::model::DeskEvent;
use crate::model::{Approvals, Engine, Origin, SessionRecord, SessionState, View};
use crate::procs;
use crate::pty::{Exit, Pty, Spawn};
use crate::store::DeskStore;

/// How long a terminal's session may hold an approval open: Desk's hook
/// plugin gives its PermissionRequest hook a day.
pub(super) const TERMINAL_APPROVAL_WAIT: Duration = Duration::from_secs(86_400);
/// The token a terminal's hooks present.
const HOOK_TOKEN: &str = "DESK_HOOK_TOKEN";

/// How often a running shell's working directory is looked at.
pub(super) const CWD_EVERY: Duration = Duration::from_secs(3);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalState {
    /// Its shell is running.
    Running,
    /// Its shell ended (`exit`, or it was stopped).
    Exited,
    /// Its shell ended without anyone ending it (a reboot) and wasn't
    /// reopened (restore is off).
    Lost,
}

impl TerminalState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Lost => "lost",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "running" => Self::Running,
            "exited" => Self::Exited,
            "lost" => Self::Lost,
            other => eyre::bail!("unknown terminal state {other:?}"),
        })
    }
}

/// A terminal as Postgres keeps it.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalRecord {
    pub id: Uuid,
    pub name: String,
    /// Where the shell is (last seen), where it reopens.
    pub cwd: String,
    /// What the shell carries on top of the hub's login environment.
    pub env: BTreeMap<String, String>,
    pub shell: String,
    pub state: TerminalState,
    pub exit_code: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The wire shape of a terminal. Its environment's values are not sent
/// back (they can hold tokens); their names are.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalView {
    pub id: Uuid,
    pub name: String,
    pub cwd: String,
    pub env_keys: Vec<String>,
    pub shell: String,
    pub state: TerminalState,
    pub live: bool,
    /// The shell's process id while it runs.
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl TerminalView {
    fn of(r: &TerminalRecord, pty: Option<&Arc<Pty>>) -> Self {
        Self {
            id: r.id,
            name: r.name.clone(),
            cwd: r.cwd.clone(),
            env_keys: r.env.keys().cloned().collect(),
            shell: r.shell.clone(),
            state: r.state,
            live: pty.is_some(),
            pid: pty.and_then(|p| p.pid()),
            exit_code: r.exit_code,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewTerminal {
    /// Desk's own id for it, when it wants to know it before the shell starts.
    #[serde(default)]
    pub id: Option<Uuid>,
    #[serde(default)]
    pub name: Option<String>,
    pub cwd: String,
    /// Added to the shell's environment, e.g. `CLAUDE_CODE_PLUGIN_DIRS`,
    /// `DESK_HOOK_TOKEN`. `DESK_TERMINAL_ID` is always the terminal's id.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TerminalPatch {
    pub name: Option<String>,
}

fn folder_name(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map_or_else(|| cwd.to_string(), |n| n.to_string_lossy().into_owned())
}

/// The shell terminals run: the login environment's `SHELL`, else the
/// account's shell in the password database, else `/bin/sh`; the first of
/// them that is a file.
pub(super) fn login_shell(
    env: &BTreeMap<String, String>,
    account_shell: impl FnOnce() -> Option<PathBuf>,
    is_file: impl Fn(&Path) -> bool,
) -> String {
    env.get("SHELL")
        .map(PathBuf::from)
        .filter(|shell| is_file(shell))
        .or_else(|| account_shell().filter(|shell| is_file(shell)))
        .map_or_else(
            || "/bin/sh".into(),
            |shell| shell.to_string_lossy().into_owned(),
        )
}

/// The shell the password database gives the account the hub runs as.
pub(super) fn account_shell() -> Option<PathBuf> {
    nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|user| user.shell)
}

impl DeskStore {
    pub async fn terminals(&self) -> Result<Vec<TerminalRecord>> {
        let client = self.pool().get().await?;
        let rows = client
            .query("SELECT * FROM terminals ORDER BY created_at", &[])
            .await?;
        rows.iter().map(terminal).collect()
    }

    pub async fn put_terminal(&self, t: &TerminalRecord) -> Result<()> {
        let client = self.pool().get().await?;
        let env = serde_json::to_value(&t.env)?;
        client
            .execute(
                "INSERT INTO terminals (id, name, cwd, env, shell, state, exit_code, created_at, \
                 updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) \
                 ON CONFLICT (id) DO UPDATE SET name = $2, cwd = $3, env = $4, shell = $5, \
                 state = $6, exit_code = $7, updated_at = $9",
                &[
                    &t.id,
                    &t.name,
                    &t.cwd,
                    &env,
                    &t.shell,
                    &t.state.as_str(),
                    &t.exit_code,
                    &t.created_at,
                    &t.updated_at,
                ],
            )
            .await
            .context("saving desk terminal")?;
        Ok(())
    }

    pub async fn delete_terminal(&self, id: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute("DELETE FROM terminals WHERE id = $1", &[&id])
            .await?;
        Ok(())
    }
}

fn terminal(row: &Row) -> Result<TerminalRecord> {
    Ok(TerminalRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        cwd: row.try_get("cwd")?,
        env: serde_json::from_value(row.try_get("env")?)?,
        shell: row.try_get("shell")?,
        state: TerminalState::parse(row.try_get("state")?)?,
        exit_code: row.try_get("exit_code")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

impl Desk {
    fn terminal_view(&self, r: &TerminalRecord) -> TerminalView {
        let st = self.0.state.lock();
        TerminalView::of(r, st.terminal_ptys.get(&r.id))
    }

    pub fn terminals(&self) -> Vec<TerminalView> {
        let st = self.0.state.lock();
        let mut all: Vec<_> = st
            .terminals
            .values()
            .map(|r| TerminalView::of(r, st.terminal_ptys.get(&r.id)))
            .collect();
        all.sort_by_key(|t| t.created_at);
        all
    }

    pub fn terminal(&self, id: Uuid) -> Result<TerminalView, DeskError> {
        let r = self.terminal_record(id)?;
        Ok(self.terminal_view(&r))
    }

    fn terminal_record(&self, id: Uuid) -> Result<TerminalRecord, DeskError> {
        self.0
            .state
            .lock()
            .terminals
            .get(&id)
            .cloned()
            .ok_or(DeskError::NotFound)
    }

    /// Changes a terminal as it is now, unless it was closed.
    fn change_terminal(
        &self,
        id: Uuid,
        f: impl FnOnce(&mut TerminalRecord),
    ) -> Result<TerminalView, DeskError> {
        let mut st = self.0.state.lock();
        let mut r = st.terminals.get(&id).cloned().ok_or(DeskError::NotFound)?;
        f(&mut r);
        Ok(self.save_terminal(&mut st, r))
    }

    /// Saves and announces a terminal, under the lock it was changed under:
    /// what it writes leaves in the order the terminal changed.
    fn save_terminal(&self, st: &mut State, mut r: TerminalRecord) -> TerminalView {
        r.updated_at = Utc::now();
        st.terminals.insert(r.id, r.clone());
        let view = TerminalView::of(&r, st.terminal_ptys.get(&r.id));
        self.persist(Persist::Terminal(Box::new(r)));
        self.announce(DeskEvent::Terminal {
            terminal: Box::new(view.clone()),
        });
        view
    }

    pub fn attach_terminal(&self, id: Uuid) -> Result<Arc<Pty>, DeskError> {
        self.0
            .state
            .lock()
            .terminal_ptys
            .get(&id)
            .cloned()
            .ok_or_else(|| DeskError::Conflict("terminal is not running".into()))
    }

    /// What is running in terminal `id`, its shell first.
    pub async fn terminal_programs(&self, id: Uuid) -> Result<Vec<String>, DeskError> {
        let shell = self
            .terminal(id)?
            .pid
            .ok_or_else(|| DeskError::Conflict("terminal is not running".into()))?;
        let all = procs::table()
            .await
            .ok_or_else(|| eyre::eyre!("ps could not list this machine's processes"))?;
        Ok(procs::programs(&all, shell))
    }

    /// Opens a login shell in `cwd`.
    pub async fn create_terminal(&self, new: NewTerminal) -> Result<TerminalView, DeskError> {
        if !Path::new(&new.cwd).is_dir() {
            return Err(DeskError::Invalid(format!("{} is not a folder", new.cwd)));
        }
        check_env(&new.env)?;
        let id = new.id.unwrap_or_else(Uuid::new_v4);
        if self.0.state.lock().terminals.contains_key(&id) {
            return Err(DeskError::Conflict(format!(
                "there is already a terminal {id}"
            )));
        }
        let mut env = new.env;
        if env.get(HOOK_TOKEN).is_none_or(|t| t.trim().is_empty()) {
            env.insert(HOOK_TOKEN.into(), Uuid::new_v4().simple().to_string());
        }
        let now = Utc::now();
        let r = TerminalRecord {
            id,
            name: new
                .name
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| folder_name(&new.cwd)),
            cwd: new.cwd,
            env,
            shell: self.0.shell.clone(),
            state: TerminalState::Running,
            exit_code: None,
            created_at: now,
            updated_at: now,
        };
        self.open_terminal(r, false).await
    }

    pub fn update_terminal(&self, id: Uuid, p: TerminalPatch) -> Result<TerminalView, DeskError> {
        self.terminal_record(id)?;
        let name = p.name.map(|n| n.trim().to_string());
        if name.as_deref() == Some("") {
            return Err(DeskError::Invalid("a terminal needs a name".into()));
        }
        self.change_terminal(id, |r| {
            if let Some(name) = name {
                r.name = name;
            }
        })
    }

    /// Opens a terminal that isn't running again, where it last was and
    /// with the environment it had.
    pub async fn reopen_terminal(&self, id: Uuid) -> Result<TerminalView, DeskError> {
        let mut r = self.terminal_record(id)?;
        if self.0.state.lock().terminal_ptys.contains_key(&id) {
            return Err(DeskError::Conflict("terminal is already running".into()));
        }
        if !Path::new(&r.cwd).is_dir() {
            // Where it was is gone: its home instead.
            r.cwd = self
                .0
                .env
                .get("HOME")
                .cloned()
                .unwrap_or_else(|| "/".into());
        }
        r.state = TerminalState::Running;
        r.exit_code = None;
        self.open_terminal(r, true).await
    }

    /// Ends a terminal's shell and forgets it. What ran in it is stopped
    /// here: with the terminal gone from `terminal_ptys`, its exit watcher
    /// no longer finds it to end them.
    pub fn close_terminal(&self, id: Uuid) -> Result<(), DeskError> {
        let (pty, hosted) = {
            let mut st = self.0.state.lock();
            st.terminals.remove(&id).ok_or(DeskError::NotFound)?;
            let hosted: Vec<Uuid> = st
                .live
                .iter()
                .filter(|(_, l)| l.terminal == Some(id))
                .map(|(s, _)| *s)
                .collect();
            self.persist(Persist::DeleteTerminal(id));
            (st.terminal_ptys.remove(&id), hosted)
        };
        if let Some(pty) = pty {
            pty.kill();
        }
        for session in hosted {
            self.end_terminal_session(session, true);
        }
        self.announce(DeskEvent::TerminalRemoved { id });
        Ok(())
    }

    fn terminal_spawn(&self, r: &TerminalRecord) -> Spawn {
        let mut env = self.with_added(&r.env);
        env.insert("DESK_TERMINAL_ID".into(), r.id.to_string());
        let token = r.env.get(HOOK_TOKEN).cloned().unwrap_or_default();
        let hook_url = format!("{}/hook/terminal/{}/{token}", self.0.hook_base, r.id);
        // A session's own, never a terminal's.
        env.remove(claude::HOOK_FILE);
        env.insert("DESK_HOOK_BASE".into(), self.0.hook_base.clone());
        env.insert(claude::USAGE_URL.into(), hook_url.clone());
        env.insert("DESK_HOOK_URL".into(), hook_url);
        // Light or dark, for programs that read it rather than ask.
        if let Some(c) = self.0.palette.get() {
            env.insert("COLORFGBG".into(), c.colorfgbg().into());
        }
        Spawn {
            program: PathBuf::from(&r.shell),
            args: vec!["-l".into()],
            cwd: PathBuf::from(&r.cwd),
            env,
        }
    }

    /// Opens `r`, or opens it `again`: not one closed meanwhile.
    async fn open_terminal(
        &self,
        mut r: TerminalRecord,
        again: bool,
    ) -> Result<TerminalView, DeskError> {
        let spec = self.terminal_spawn(&r);
        // Claude Code started here by hand reads its theme from its config:
        // set to follow the terminal's light or dark, unless the person set one.
        let (env, cwd) = (spec.env.clone(), spec.cwd.clone());
        let _ = tokio::task::spawn_blocking(move || {
            crate::first_run::claude_follows_terminal(&env, &cwd)
        })
        .await;
        let meta = serde_json::json!({
            "kind": "terminal",
            "terminal": r.id,
            "hookPort": self.0.hook_port,
        });
        let (pty, exit) = self.start_pty(&spec, meta).await?;
        let id = r.id;
        let view = {
            let mut st = self.0.state.lock();
            match st.terminals.get(&id) {
                // Renamed while it opened.
                Some(now) => r.name.clone_from(&now.name),
                None if again => {
                    drop(st);
                    pty.kill();
                    return Err(DeskError::NotFound);
                }
                None => {}
            }
            st.terminal_ptys.insert(id, Arc::new(pty));
            self.save_terminal(&mut st, r)
        };
        tokio::spawn(self.clone().on_terminal_exit(id, exit));
        tracing::info!(%id, "desk terminal opened");
        Ok(view)
    }

    async fn on_terminal_exit(self, id: Uuid, exit: oneshot::Receiver<Exit>) {
        let code = exit.await.ok().flatten();
        if self.0.cancel.is_cancelled() {
            return;
        }
        let pty = self.0.state.lock().terminal_ptys.remove(&id);
        let Some(pty) = pty else { return };
        let cwd = pty.cwd();
        // Whatever ran in it ended with it.
        let hosted: Vec<Uuid> = self
            .0
            .state
            .lock()
            .live
            .iter()
            .filter(|(_, l)| l.terminal == Some(id))
            .map(|(s, _)| *s)
            .collect();
        for session in hosted {
            self.end_terminal_session(session, false);
        }
        // Closed meanwhile, there is nothing to say it of.
        let _ = self.change_terminal(id, |r| {
            if let Some(cwd) = cwd {
                r.cwd = cwd;
            }
            r.state = TerminalState::Exited;
            r.exit_code = code.and_then(|c| i32::try_from(c).ok());
        });
    }

    /// Loads the terminals; takes back the ones the holder kept and reopens
    /// (or, with restore off, marks lost) the ones that were running.
    pub(super) async fn adopt_terminals(
        &self,
        holder: Option<&Holder>,
        mut held: Vec<(Uuid, Held)>,
    ) {
        let records = match self.0.store.terminals().await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "could not load desk terminals");
                return;
            }
        };
        {
            let mut st = self.0.state.lock();
            st.terminals = records.iter().map(|r| (r.id, r.clone())).collect();
        }
        let history = crate::pty::history_rows(self.0.opts.scrollback_bytes);
        for r in records {
            let kept = held.iter().position(|(id, _)| *id == r.id);
            match (kept, holder) {
                (Some(i), Some(holder)) => {
                    let (_, h) = held.swap_remove(i);
                    let (pty, exit) = holder.adopt(&h, history, Some(self.0.palette.clone()));
                    self.0
                        .state
                        .lock()
                        .terminal_ptys
                        .insert(r.id, Arc::new(pty));
                    let _ = self.change_terminal(r.id, |r| r.state = TerminalState::Running);
                    // Watched once it is said to run: an exit is said after.
                    tokio::spawn(self.clone().on_terminal_exit(r.id, exit));
                }
                _ if r.state == TerminalState::Running => {
                    if self.0.opts.restore == RestorePolicy::Off {
                        let _ = self.change_terminal(r.id, |r| r.state = TerminalState::Lost);
                    } else if let Err(e) = self.reopen_terminal(r.id).await {
                        tracing::warn!(id = %r.id, error = %e, "desk terminal could not be reopened");
                        let _ = self.change_terminal(r.id, |r| r.state = TerminalState::Lost);
                    }
                }
                _ => {}
            }
        }
        if let Some(holder) = holder {
            for (_, stray) in held {
                holder.adopt(&stray, 0, None).0.kill();
            }
        }
        self.relink_terminal_sessions();
    }

    /// One hook call from a Claude Code session started in terminal
    /// `terminal` (Desk's hook plugin, loaded through the terminal's
    /// environment, posts to `DESK_HOOK_URL`). `None` when the terminal isn't
    /// running or the token isn't its own. SessionStart registers the
    /// session (or takes back the one with that `session_id`); from then on
    /// its hooks drive it exactly as a Desk-launched session's do.
    pub async fn terminal_hook(&self, terminal: Uuid, token: &str, body: &[u8]) -> Option<Value> {
        let pty = {
            let st = self.0.state.lock();
            let expected = st.terminals.get(&terminal)?.env.get(HOOK_TOKEN)?;
            if !crate::holder::same_token(expected, token) {
                return None;
            }
            Arc::clone(st.terminal_ptys.get(&terminal)?)
        };
        let fields: Value = serde_json::from_slice(body).unwrap_or_default();
        let hook = match claude::parse_hook(body) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(%terminal, error = %e, "unreadable Claude Code hook from a terminal");
                return Some(Value::Object(Default::default()));
            }
        };
        if let Hook::Usage(limits) = hook {
            self.report_usage(limits, None);
            return Some(Value::Object(Default::default()));
        }
        let cli = fields["session_id"].as_str().map(str::to_string);
        let cwd = fields["cwd"].as_str().map(str::to_string);
        if let Some(cli) = cli.as_deref() {
            if self.is_hidden(Engine::Claude, cli) {
                // Removed from Desk: started or resumed here again, it is
                // tracked again; anything else of it (a compaction, a
                // cleared conversation, its tools) stays untracked, and its
                // terminal answers for it.
                let deliberate = matches!(hook, Hook::SessionStart { .. })
                    && matches!(fields["source"].as_str(), Some("startup" | "resume"));
                if !deliberate {
                    return Some(claude::ask_in_terminal());
                }
                self.unhide(Engine::Claude, cli);
            }
            // A session resumed here may be one the registry keeps closed.
            self.recall(Engine::Claude, cli).await;
        }
        let found = self.terminal_session(terminal, cli.as_deref());
        let id = match (&hook, found) {
            (Hook::SessionStart { .. }, _) | (_, None) => {
                if matches!(hook, Hook::SessionEnd) {
                    return Some(Value::Object(Default::default()));
                }
                self.register_terminal_session(Engine::Claude, terminal, pty, cli, cwd)
            }
            (_, Some(id)) => id,
        };
        let ending = matches!(hook, Hook::SessionEnd);
        self.mode_said(id, &hook, body);
        let answer = self.apply_hook(id, hook, claude::agent_of(body)).await;
        if ending {
            self.end_terminal_session(id, true);
        }
        Some(answer)
    }

    /// The session running in `terminal` that the terminal's hook token
    /// speaks for: one at a time runs in a terminal.
    pub(crate) fn terminal_line_caller(&self, terminal: Uuid, token: &str) -> Option<Uuid> {
        {
            let st = self.0.state.lock();
            let expected = st.terminals.get(&terminal)?.env.get(HOOK_TOKEN)?;
            if !crate::holder::same_token(expected, token) {
                return None;
            }
        }
        self.terminal_session(terminal, None)
    }

    /// The running session in `terminal` with this Claude Code session id
    /// (any, when the hook didn't say).
    pub(super) fn terminal_session(&self, terminal: Uuid, cli: Option<&str>) -> Option<Uuid> {
        let st = self.0.state.lock();
        st.live
            .iter()
            .filter(|(_, l)| l.terminal == Some(terminal))
            .map(|(id, _)| *id)
            .find(|id| {
                cli.is_none()
                    || st
                        .records
                        .get(id)
                        .is_some_and(|r| r.cli_session_id.as_deref() == cli)
            })
    }

    pub(super) fn register_terminal_session(
        &self,
        engine: Engine,
        terminal: Uuid,
        pty: Arc<Pty>,
        cli: Option<String>,
        cwd: Option<String>,
    ) -> Uuid {
        // One session at a time in a terminal: one still marked running
        // there under another id has gone.
        let others: Vec<Uuid> = {
            let st = self.0.state.lock();
            st.live
                .iter()
                .filter(|(_, l)| l.terminal == Some(terminal))
                .map(|(id, _)| *id)
                .filter(|id| {
                    st.records.get(id).and_then(|r| r.cli_session_id.as_deref()) != cli.as_deref()
                })
                .collect()
        };
        for other in others {
            self.end_terminal_session(other, true);
        }
        let (existing, term) = {
            let st = self.0.state.lock();
            let existing = cli.as_deref().and_then(|c| {
                st.records
                    .values()
                    .find(|r| r.engine == engine && r.cli_session_id.as_deref() == Some(c))
                    .map(|r| r.id)
            });
            (existing, st.terminals.get(&terminal).cloned())
        };
        let token = term
            .as_ref()
            .and_then(|t| t.env.get(HOOK_TOKEN).cloned())
            .unwrap_or_default();
        let id = existing.unwrap_or_else(Uuid::new_v4);
        let live = Live {
            pty,
            token,
            current_tool: None,
            pending: None,
            answer: None,
            ended: false,
            stopping: false,
            _codex: None,
            terminal: Some(terminal),
            fixed_ground: None,
            background: Default::default(),
            baseline: Default::default(),
            prompts: 0,
            denials: Vec::new(),
            allowed: HashSet::new(),
            fail_closed: false,
            interrupted: false,
            ends: 0,
            ended_at: None,
            reading: None,
            closing: false,
            codex_asks: Vec::new(),
            moved: false,
            codex_sent: HashMap::new(),
            held: None,
            open_question: None,
            codex_question: None,
            codex_wait: Default::default(),
            plan_approved: None,
            flights: HashMap::new(),
            behind: Vec::new(),
            own_key: None,
            started_at: chrono::Utc::now(),
            breaker: Default::default(),
            after_dialog: None,
            untrusted: false,
        };
        if existing.is_some_and(|id| self.0.state.lock().live.contains_key(&id)) {
            // Already running here: nothing to take back.
            return id;
        }
        {
            let mut st = self.0.state.lock();
            st.exited.remove(&id);
            st.live.insert(id, live);
        }
        match existing {
            Some(id) => self.change(id, |r, _| {
                r.origin = Origin::Desk;
                r.terminal_id = Some(terminal);
                r.external_pid = None;
                r.restore_offer = false;
                r.state = SessionState::Starting;
                if let Some(cwd) = cwd {
                    r.moved_to(cwd);
                }
            }),
            None => {
                let now = Utc::now();
                let cwd = cwd
                    .or_else(|| term.as_ref().map(|t| t.cwd.clone()))
                    .unwrap_or_default();
                self.save(SessionRecord {
                    id,
                    engine,
                    view: View::Terminal,
                    engine_version: self.version_of(engine),
                    approve_for_me: false,
                    fast: false,
                    model: None,
                    account: None,
                    name: term.map_or_else(|| folder_name(&cwd), |t| t.name),
                    goal: String::new(),
                    cwd,
                    branch: None,
                    origin: Origin::Desk,
                    state: SessionState::Starting,
                    // Its terminal asks, until the person says Desk answers.
                    approvals: Approvals::Terminal,
                    cli_session_id: cli,
                    transcript: None,
                    last_prompt: None,
                    last_reply: None,
                    external_pid: None,
                    restore_offer: false,
                    terminal_id: Some(terminal),
                    display_name: None,
                    folder_chosen: false,
                    asked: None,
                    created_at: now,
                    updated_at: now,
                });
            }
        }
        tracing::info!(%id, %terminal, "a session started in a desk terminal");
        id
    }

    /// A session in a terminal is no longer running: it ended there
    /// (`clean`), or the terminal itself went.
    pub(super) fn end_terminal_session(&self, id: Uuid, clean: bool) {
        let Some(live) = self.0.state.lock().live.remove(&id) else {
            return;
        };
        // Back at its shell, which must never be sent a colour scheme notice.
        live.pty.forget_color_scheme_events();
        drop(live);
        self.change(id, |r, _| {
            r.state = if clean {
                SessionState::Stopped
            } else {
                r.state.after_loss()
            };
        });
    }

    /// After a restart: sessions running in terminals the holder kept are
    /// running again; ones whose terminal didn't survive are not.
    fn relink_terminal_sessions(&self) {
        let hosted: Vec<(Uuid, Uuid)> = self
            .0
            .state
            .lock()
            .records
            .values()
            .filter(|r| r.origin == Origin::Desk && r.state.is_running())
            .filter_map(|r| Some((r.id, r.terminal_id?)))
            .collect();
        for (id, terminal) in hosted {
            let found = {
                let st = self.0.state.lock();
                st.terminal_ptys.get(&terminal).cloned().map(|pty| {
                    let token = st
                        .terminals
                        .get(&terminal)
                        .and_then(|t| t.env.get(HOOK_TOKEN).cloned())
                        .unwrap_or_default();
                    (pty, token)
                })
            };
            match found {
                Some((pty, token)) => {
                    self.0.state.lock().live.insert(
                        id,
                        Live {
                            pty,
                            token,
                            current_tool: None,
                            pending: None,
                            answer: None,
                            ended: false,
                            stopping: false,
                            _codex: None,
                            terminal: Some(terminal),
                            fixed_ground: None,
                            background: Default::default(),
                            baseline: Default::default(),
                            prompts: 0,
                            denials: Vec::new(),
                            allowed: HashSet::new(),
                            fail_closed: false,
                            interrupted: false,
                            ends: 0,
                            // What it asks now it asked before this hub
                            // linked it again: nothing sent before answers it.
                            ended_at: Some(Utc::now()),
                            reading: None,
                            closing: false,
                            codex_asks: Vec::new(),
                            moved: false,
                            codex_sent: HashMap::new(),
                            held: None,
                            open_question: None,
                            codex_question: None,
                            codex_wait: Default::default(),
                            plan_approved: None,
                            flights: HashMap::new(),
                            behind: Vec::new(),
                            own_key: None,
                            started_at: chrono::Utc::now(),
                            breaker: Default::default(),
                            after_dialog: None,
                            untrusted: false,
                        },
                    );
                    self.publish(id);
                }
                None => self.change(id, |r, _| r.state = r.state.after_loss()),
            }
        }
        // A terminal no session runs in now is its shell's: a colour scheme
        // request its snapshot brought back was a session's that has gone.
        let st = self.0.state.lock();
        let hosting: HashSet<Uuid> = st.live.values().filter_map(|l| l.terminal).collect();
        for (id, pty) in &st.terminal_ptys {
            if !hosting.contains(id) {
                pty.forget_color_scheme_events();
            }
        }
    }

    /// Follows each running shell's working directory, saving it when it
    /// changes.
    pub(super) async fn follow_cwds(self) {
        let mut tick = tokio::time::interval(CWD_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.0.cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            self.note_cwds();
        }
    }

    pub(super) fn note_cwds(&self) {
        let running: Vec<(Uuid, Arc<Pty>)> = self
            .0
            .state
            .lock()
            .terminal_ptys
            .iter()
            .map(|(id, p)| (*id, Arc::clone(p)))
            .collect();
        for (id, pty) in running {
            let Some(cwd) = pty.cwd() else { continue };
            let Ok(r) = self.terminal_record(id) else {
                continue;
            };
            if r.cwd != cwd {
                let _ = self.change_terminal(id, |r| r.cwd = cwd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::eventually;
    use super::*;
    use crate::floor::{Outcome, TurnOp};
    use crate::store::build_pool;
    use crate::testing::{desk_on, options};
    use tokio_util::sync::CancellationToken;
    use workforce_postgres::test_support::with_test_pool;

    async fn wait_until(mut ok: impl FnMut() -> bool) {
        for _ in 0..200 {
            if ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("never happened");
    }

    #[test]
    fn a_terminal_runs_the_first_shell_that_is_a_file() {
        let env = |shell: &str| BTreeMap::from([("SHELL".to_string(), shell.to_string())]);
        let files = |p: &Path| {
            ["/bin/fish", "/usr/bin/zsh"]
                .iter()
                .any(|f| p == Path::new(f))
        };
        let account = || Some(PathBuf::from("/usr/bin/zsh"));
        assert_eq!(login_shell(&env("/bin/fish"), account, files), "/bin/fish");
        assert_eq!(
            login_shell(&env("/bin/gone"), account, files),
            "/usr/bin/zsh"
        );
        assert_eq!(
            login_shell(&BTreeMap::new(), account, files),
            "/usr/bin/zsh"
        );
        assert_eq!(
            login_shell(&BTreeMap::new(), || Some("/bin/gone".into()), files),
            "/bin/sh"
        );
        assert_eq!(login_shell(&env("/bin/gone"), || None, files), "/bin/sh");
    }

    #[test]
    fn the_account_has_a_shell() {
        assert!(account_shell().is_some_and(|shell| shell.is_absolute()));
    }

    #[tokio::test]
    async fn a_terminal_lists_what_runs_in_it_shell_first() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let t = d
                .create_terminal(NewTerminal {
                    id: None,
                    name: None,
                    cwd: dir.path().to_string_lossy().into_owned(),
                    env: BTreeMap::new(),
                })
                .await
                .unwrap();
            // A login shell runs its profile scripts first, and what they
            // start (a subshell, `xargs`) is listed while it does: the
            // shell is idle when it is the only one listed, and `sleep`
            // runs after the profile is done.
            let mut programs = Vec::new();
            for _ in 0..400 {
                programs = d.terminal_programs(t.id).await.unwrap();
                if programs == ["sh"] {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(programs, ["sh"], "the shell alone, once it is idle");
            let pty = d.attach_terminal(t.id).unwrap();
            pty.write(b"sleep 30\n").unwrap();
            for _ in 0..400 {
                programs = d.terminal_programs(t.id).await.unwrap();
                if programs.iter().any(|p| p == "sleep") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(programs, ["sh", "sleep"]);
            assert!(matches!(
                d.terminal_programs(Uuid::new_v4()).await,
                Err(DeskError::NotFound)
            ));
            pty.write(b"\x03exit\n").unwrap();
            wait_until(|| d.terminal(t.id).unwrap().state == TerminalState::Exited).await;
            assert!(matches!(
                d.terminal_programs(t.id).await,
                Err(DeskError::Conflict(_))
            ));
            d.close_terminal(t.id).unwrap();
        })
        .await;
    }

    /// A terminal Desk opens without its plugin folder still loads the
    /// person's own.
    #[tokio::test]
    async fn a_terminal_without_desks_plugins_keeps_the_persons() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let t = d
                .create_terminal(NewTerminal {
                    id: None,
                    name: None,
                    cwd: dir.path().to_string_lossy().into_owned(),
                    env: BTreeMap::new(),
                })
                .await
                .unwrap();
            let r = d.0.state.lock().terminals[&t.id].clone();
            assert_eq!(
                d.terminal_spawn(&r)
                    .env
                    .get(super::super::PLUGIN_DIRS)
                    .map(String::as_str),
                Some("/mine")
            );
            let pty = d.attach_terminal(t.id).unwrap();
            pty.write(b"echo \"plugins=$CLAUDE_CODE_PLUGIN_DIRS.\"\n")
                .unwrap();
            crate::pty::tests::wait_for(&pty, "plugins=/mine.").await;
            d.close_terminal(t.id).unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_terminal_carries_its_environment_follows_its_cwd_and_reopens_there() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let sub = dir.path().join("sub dir");
            std::fs::create_dir(&sub).unwrap();
            let mut opts = options(dir.path());
            opts.env = BTreeMap::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("SHELL".into(), "/bin/sh".into()),
                ("HOME".into(), dir.path().to_string_lossy().into_owned()),
            ]);
            crate::store::DeskStore::migrate(&pool).await.unwrap();
            let cancel = CancellationToken::new();
            let d = Desk::start(
                crate::store::DeskStore::from_pool(pool.clone()),
                opts.clone(),
                Default::default(),
                cancel.clone(),
            )
            .await
            .unwrap();
            let id = Uuid::new_v4();
            let t = d
                .create_terminal(NewTerminal {
                    id: Some(id),
                    name: None,
                    cwd: dir.path().to_string_lossy().into_owned(),
                    env: BTreeMap::from([
                        ("CLAUDE_CODE_PLUGIN_DIRS".into(), "/plugins/desk".into()),
                        ("DESK_HOOK_TOKEN".into(), "tok".into()),
                    ]),
                })
                .await
                .unwrap();
            assert_eq!((t.id, t.live, t.state), (id, true, TerminalState::Running));
            assert_eq!(
                t.env_keys,
                vec!["CLAUDE_CODE_PLUGIN_DIRS", "DESK_HOOK_TOKEN"]
            );
            let pty = d.attach_terminal(id).unwrap();
            pty.write(
                format!(
                    "echo \"plug=$CLAUDE_CODE_PLUGIN_DIRS id=$DESK_TERMINAL_ID\"; cd '{}'\n",
                    sub.display()
                )
                .as_bytes(),
            )
            .unwrap();
            crate::pty::tests::wait_for(&pty, &format!("plug=/plugins/desk id={id}")).await;
            let want = sub.canonicalize().unwrap().to_string_lossy().into_owned();
            wait_until(|| {
                d.note_cwds();
                d.terminal(id).unwrap().cwd == want
            })
            .await;

            // A reboot: the hub and the shell are gone.
            cancel.cancel();
            pty.kill();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let store = crate::store::DeskStore::from_pool(pool.clone());
            let saved = store.terminals().await.unwrap();
            assert_eq!(
                (saved[0].cwd.as_str(), saved[0].state),
                (want.as_str(), TerminalState::Running)
            );
            assert_eq!(saved[0].env["DESK_HOOK_TOKEN"], "tok");

            let d = Desk::start(store, opts, Default::default(), CancellationToken::new())
                .await
                .unwrap();
            let back = d.terminal(id).unwrap();
            assert!(back.live, "reopened");
            let pty = d.attach_terminal(id).unwrap();
            pty.write(b"echo \"at=$(pwd) tok=$DESK_HOOK_TOKEN\"\n")
                .unwrap();
            crate::pty::tests::wait_for(&pty, &format!("at={want} tok=tok")).await;

            pty.write(b"exit 4\n").unwrap();
            wait_until(|| d.terminal(id).unwrap().state == TerminalState::Exited).await;
            assert_eq!(d.terminal(id).unwrap().exit_code, Some(4));
            d.close_terminal(id).unwrap();
            assert!(d.terminals().is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_relinked_asking_in_its_terminal_takes_only_what_its_boss_says_after() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, _holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.restore = RestorePolicy::Auto;
            opts.holder = Some(super::super::HolderOptions {
                socket,
                token: crate::holder::tests::TOKEN.into(),
            });
            opts.env = BTreeMap::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("SHELL".into(), "/bin/sh".into()),
                ("HOME".into(), dir.path().to_string_lossy().into_owned()),
            ]);
            // A Claude Code recent enough for its line, whatever is installed.
            let cli = super::super::tests::versioned_cli(dir.path());
            opts.programs = crate::testing::programs(cli.clone(), cli);
            crate::store::DeskStore::migrate(&pool).await.unwrap();
            let bosses = |d: &Desk| {
                d.set_bosses(vec![super::super::Boss {
                    agent: "sarah".into(),
                    name: "Sarah".into(),
                    scope: crate::scope::Scope::Ungrouped,
                    level: "act".into(),
                    takes_questions: true,
                }]);
                crate::crew::By::manager("sarah", "Sarah", "Next step.")
            };
            let tell = |to: Uuid, text: &str| crate::line::Send::Tell {
                to: crate::line::Target::Session(to),
                text: text.into(),
                when: crate::line::When::Queue,
            };
            let cwd = dir.path().to_string_lossy().into_owned();
            let hook = |event: serde_json::Value| {
                let mut body = event;
                body["session_id"] = "cli-1".into();
                body["cwd"] = cwd.clone().into();
                serde_json::to_vec(&body).unwrap()
            };
            let cancel = CancellationToken::new();
            let d = Desk::start(
                crate::store::DeskStore::from_pool(pool.clone()),
                opts.clone(),
                Default::default(),
                cancel.clone(),
            )
            .await
            .unwrap();
            d.engines_read_now(None).await;
            let by = bosses(&d);
            let terminal = Uuid::new_v4();
            d.create_terminal(NewTerminal {
                id: Some(terminal),
                name: None,
                cwd: cwd.clone(),
                env: BTreeMap::from([("DESK_HOOK_TOKEN".into(), "tok".into())]),
            })
            .await
            .unwrap();
            let start = serde_json::json!({"hook_event_name": "SessionStart", "source": "startup"});
            d.terminal_hook(terminal, "tok", &hook(start))
                .await
                .unwrap();
            let s = d
                .terminal_session(terminal, Some("cli-1"))
                .expect("its session");
            d.take_on(
                s,
                &by.party,
                crate::charge::How::Handed,
                &Default::default(),
                &crate::crew::By::you(),
            )
            .await
            .unwrap();
            d.change(s, |r, _| r.state = SessionState::Working);
            let earlier = d
                .line_send(
                    super::super::Sender::Overseer(by.clone()),
                    tell(s, "When that is done, run the linter."),
                )
                .await
                .unwrap();
            let stop = serde_json::json!({"hook_event_name": "Stop",
                "last_assistant_message": "The replica is ready. Should I switch reads to it?"});
            d.terminal_hook(terminal, "tok", &hook(stop)).await.unwrap();
            assert_eq!(d.view(s).unwrap().state, SessionState::Asking);

            // The hub restarts; the holder kept its terminal, and the
            // session in it is linked again, still asking.
            let store = crate::store::DeskStore::from_pool(pool.clone());
            eventually("kept as asking", async || {
                let r = store.get(s).await.ok()??;
                (r.state == SessionState::Asking).then_some(())
            })
            .await;
            let holder = d.holder().await.expect("a holder");
            eventually("its terminal in the holder", async || {
                let held = holder.list().await.ok()?;
                held.iter()
                    .any(|h| {
                        !h.exited
                            && h.meta["kind"].as_str() == Some("terminal")
                            && h.meta["terminal"].as_str() == Some(terminal.to_string().as_str())
                    })
                    .then_some(())
            })
            .await;
            let port = d.0.hook_port;
            cancel.cancel();
            eventually("the last hub gone", async || {
                std::net::TcpListener::bind(("127.0.0.1", port))
                    .ok()
                    .map(drop)
            })
            .await;
            let d = Desk::start(
                crate::store::DeskStore::from_pool(pool.clone()),
                opts,
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let by = bosses(&d);
            eventually("linked again, still asking", async || {
                let v = d.view(s).ok()?;
                (v.live && v.state == SessionState::Asking).then_some(())
            })
            .await;
            assert_eq!(
                d.0.state.lock().live.get(&s).and_then(|l| l.terminal),
                Some(terminal),
                "linked again in its terminal"
            );
            eventually("its boss runs it", async || {
                d.charge_of(s).filter(|c| c.live()).map(drop)
            })
            .await;
            let row = |id| {
                let d = d.clone();
                async move { d.0.store.line_message(id).await.unwrap().unwrap() }
            };
            // What it said before is never the answer: back in its queue
            // once it runs, it waits on the question.
            eventually("queued again, waiting on the question", async || {
                let m = row(earlier.id).await;
                (m.delivery == crate::line::Delivery::Queued
                    && d.line_waits(&m).await == Some(crate::line::Wait::Asking))
                .then_some(())
            })
            .await;
            assert_eq!(d.line_next(s, Duration::from_millis(300)).await, None);
            let after = d
                .line_send(
                    super::super::Sender::Overseer(by),
                    tell(s, "Yes, switch them."),
                )
                .await
                .unwrap();
            assert_ne!(
                d.line_waits(&row(after.id).await).await,
                Some(crate::line::Wait::Asking),
                "its running boss answers it"
            );
            assert_eq!(
                d.line_waits(&row(earlier.id).await).await,
                Some(crate::line::Wait::Asking)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn bad_terminals_are_refused() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk_on(pool, dir.path()).await;
            let new = |cwd: &str, env: &[(&str, &str)]| NewTerminal {
                id: None,
                name: None,
                cwd: cwd.into(),
                env: env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            };
            assert!(matches!(
                d.create_terminal(new("/no/such/dir", &[])).await,
                Err(DeskError::Invalid(_))
            ));
            let cwd = dir.path().to_string_lossy();
            assert!(matches!(
                d.create_terminal(new(&cwd, &[("A=B", "x")])).await,
                Err(DeskError::Invalid(_))
            ));
            assert!(matches!(
                d.reopen_terminal(Uuid::new_v4()).await,
                Err(DeskError::NotFound)
            ));
        })
        .await;
    }

    /// A desk whose terminals run `/bin/sh`, with a plugin folder of the
    /// person's own in its login environment.
    async fn shell_desk(pool: workforce_postgres::PostgresPool, dir: &Path) -> Desk {
        let mut opts = options(dir);
        let cli = dir.join("fake-claude");
        workforce_common::executable::write(&cli, "#!/bin/sh\nexec sleep 60\n").unwrap();
        opts = opts.with_program(Engine::Claude, cli);
        opts.env = BTreeMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("SHELL".into(), "/bin/sh".into()),
            ("CLAUDE_CODE_PLUGIN_DIRS".into(), "/mine".into()),
        ]);
        crate::store::DeskStore::migrate(&pool).await.unwrap();
        Desk::start(
            crate::store::DeskStore::from_pool(pool),
            opts,
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    async fn open(d: &Desk, dir: &Path) -> (Uuid, String) {
        let t = d
            .create_terminal(NewTerminal {
                id: None,
                name: Some("api".into()),
                cwd: dir.to_string_lossy().into_owned(),
                env: BTreeMap::from([
                    ("CLAUDE_CODE_PLUGIN_DIRS".into(), "/plugins/desk".into()),
                    ("DESK_HOOK_TOKEN".into(), "hook-token-1".into()),
                ]),
            })
            .await
            .unwrap();
        (t.id, "hook-token-1".into())
    }

    fn hook(event: &str, session: &str, extra: serde_json::Value) -> Vec<u8> {
        let mut body = serde_json::json!({ "hook_event_name": event, "session_id": session });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        body.to_string().into_bytes()
    }

    #[tokio::test]
    async fn a_closed_session_resumed_in_a_terminal_keeps_its_record() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = crate::store::DeskStore::from_pool(pool.clone());
            crate::store::DeskStore::migrate(&pool).await.unwrap();
            // Ended under an earlier hub: closed, so not loaded at start.
            let was = SessionRecord {
                state: SessionState::Closed,
                cli_session_id: Some("cc-7".into()),
                display_name: Some("Ledger migration".into()),
                ..crate::store::tests::record_fixture("api")
            };
            store.put(&was).await.unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let (tid, token) = open(&d, dir.path()).await;
            // `claude --resume cc-7` in a Desk terminal.
            let repo = dir.path().to_string_lossy().into_owned();
            d.terminal_hook(
                tid,
                &token,
                &hook("SessionStart", "cc-7", serde_json::json!({ "cwd": repo })),
            )
            .await
            .unwrap();
            let listed = d.list();
            assert_eq!(listed.len(), 1, "one record per CLI session");
            let s = &listed[0];
            assert_eq!((s.id, s.terminal_id, s.live), (was.id, Some(tid), true));
            assert_eq!(s.display_name.as_deref(), Some("Ledger migration"));
            for _ in 0..200 {
                if store
                    .get(was.id)
                    .await
                    .unwrap()
                    .is_some_and(|r| r.terminal_id == Some(tid))
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the registry never took the session back in its terminal");
        })
        .await;
    }

    #[tokio::test]
    async fn a_removed_session_in_a_terminal_is_tracked_again_only_when_started_again() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let (tid, token) = open(&d, dir.path()).await;
            let repo = dir.path().to_string_lossy().into_owned();
            let start = |source: &str| {
                hook(
                    "SessionStart",
                    "cc-8",
                    serde_json::json!({ "cwd": repo, "source": source }),
                )
            };
            d.terminal_hook(tid, &token, &start("startup"))
                .await
                .unwrap();
            let s = d.list().pop().unwrap();
            d.remove(s.id, crate::service::Removal::default())
                .await
                .unwrap();
            assert!(
                d.terminal(tid).unwrap().pid.is_some(),
                "its shell is the person's: it stays"
            );

            // Its tools, a compaction, a cleared conversation: still untracked.
            for body in [
                hook("PostToolUse", "cc-8", serde_json::json!({})),
                start("compact"),
                start("clear"),
            ] {
                assert_eq!(
                    d.terminal_hook(tid, &token, &body).await,
                    Some(claude::ask_in_terminal())
                );
                assert!(d.list().is_empty());
            }
            // Resumed there on purpose: tracked again.
            d.terminal_hook(tid, &token, &start("resume"))
                .await
                .unwrap();
            let back = d.list();
            assert_eq!(back.len(), 1);
            assert_eq!(back[0].terminal_id, Some(tid));
            assert!(!d.is_hidden(Engine::Claude, "cc-8"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_claude_started_in_a_terminal_is_tracked_through_its_hooks() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let (tid, token) = open(&d, dir.path()).await;
            assert!(d.terminal(tid).unwrap().pid.is_some());

            // The shell carries the hook URL, and Desk's plugins after the person's own.
            let pty = d.attach_terminal(tid).unwrap();
            pty.write(b"echo \"url=$DESK_HOOK_URL plugins=$CLAUDE_CODE_PLUGIN_DIRS\"\n").unwrap();
            let want = format!("url={}/hook/terminal/{tid}/{token} plugins=/mine:/plugins/desk", d.0.hook_base);
            crate::pty::tests::wait_for(&pty, &want).await;

            // SessionStart, posted where the shell was told to.
            let repo = dir.path().to_string_lossy().into_owned();
            let url = format!("{}/hook/terminal/{tid}/{token}", d.0.hook_base);
            let usage = br#"{"hook_event_name":"DeskUsage","rate_limits":[]}"#;
            assert_eq!(d.terminal_hook(tid, &token, usage).await, Some(serde_json::json!({})));
            assert!(
                d.list().iter().all(|s| s.terminal_id != Some(tid)),
                "a plan's reading starts no session"
            );
            let started = reqwest::Client::new()
                .post(&url)
                .body(hook("SessionStart", "cc-1", serde_json::json!({ "cwd": repo })))
                .send()
                .await
                .unwrap();
            assert!(started.status().is_success());
            let s = d.list().into_iter().find(|s| s.terminal_id == Some(tid)).unwrap();
            assert_eq!(
                (s.origin, s.state, s.live, s.cli_session_id.as_deref(), s.cwd.as_str(), s.name.as_str()),
                (Origin::Desk, SessionState::Idle, true, Some("cc-1"), repo.as_str(), "api")
            );
            assert!(d.stop(s.id, None).is_err(), "ended in its terminal, not by Desk");

            // Its terminal asks, until the person has Desk answer.
            let asked = hook("PermissionRequest", "cc-1",
                serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "cargo build" } }));
            assert_eq!(d.terminal_hook(tid, &token, &asked).await, Some(claude::ask_in_terminal()));
            assert!(!d.view(s.id).unwrap().pending.unwrap().answerable);
            // Answered there: the tool ran.
            d.terminal_hook(tid, &token, &hook("PostToolUse", "cc-1", serde_json::json!({}))).await.unwrap();
            d.update(s.id, crate::model::SessionPatch { approvals: Some(Approvals::Desk), ..Default::default() }).unwrap();

            // An approval goes round Desk as a launched session's does.
            let waiting = tokio::spawn({
                let d = d.clone();
                let token = token.clone();
                async move {
                    let body = hook("PermissionRequest", "cc-1",
                        serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "rm -rf target" } }));
                    d.terminal_hook(tid, &token, &body).await.unwrap()
                }
            });
            let mut pending = None;
            wait_until(|| {
                pending = d.view(s.id).unwrap().pending;
                pending.is_some()
            })
            .await;
            let pending = pending.unwrap();
            assert!(pending.answerable);
            d.decide(s.id, pending.id, crate::model::Decision::Allow, None).unwrap();
            assert_eq!(waiting.await.unwrap(), claude::allow());

            // The adopter sees the same claude and leaves it alone.
            let found = crate::adopt::parse(
                serde_json::json!([{ "pid": std::process::id(), "cwd": "/repo", "kind": "interactive",
                    "sessionId": "cc-1", "status": "busy" }]).to_string().as_bytes(),
            ).unwrap();
            d.reconcile_external(found).await;
            assert_eq!(d.list().iter().filter(|v| v.cli_session_id.as_deref() == Some("cc-1")).count(), 1);
            assert_eq!(d.view(s.id).unwrap().origin, Origin::Desk);

            // It ends; started again with the same id it is the same session.
            d.terminal_hook(tid, &token, &hook("SessionEnd", "cc-1", serde_json::json!({}))).await.unwrap();
            let v = d.view(s.id).unwrap();
            assert_eq!((v.live, v.state), (false, SessionState::Stopped));
            d.terminal_hook(tid, &token, &hook("SessionStart", "cc-1", serde_json::json!({}))).await.unwrap();
            let v = d.view(s.id).unwrap();
            assert_eq!((v.live, v.state, v.terminal_id), (true, SessionState::Idle, Some(tid)));

            // A new conversation in the same terminal is a new session; the old one stops.
            d.terminal_hook(tid, &token, &hook("SessionStart", "cc-2", serde_json::json!({}))).await.unwrap();
            assert!(!d.view(s.id).unwrap().live);
            assert_eq!(d.list().iter().filter(|v| v.terminal_id == Some(tid) && v.live).count(), 1);

            // Resumed from Desk, the old one runs as Desk's own, out of the terminal.
            let resumed = d.resume(s.id, None, None).await.unwrap();
            assert_eq!((resumed.live, resumed.terminal_id), (true, None));
            d.forget(s.id).await.unwrap();

            // Wrong token, unknown terminal: refused.
            assert!(d.terminal_hook(tid, "nope", &hook("SessionStart", "x", serde_json::json!({}))).await.is_none());
            assert!(d.terminal_hook(Uuid::new_v4(), &token, &hook("SessionStart", "x", serde_json::json!({}))).await.is_none());
            let refused = reqwest::Client::new().post(format!("{}/hook/terminal/{tid}/nope", d.0.hook_base))
                .body(hook("Stop", "cc-2", serde_json::json!({}))).send().await.unwrap();
            assert_eq!(refused.status(), reqwest::StatusCode::NOT_FOUND);

            // The terminal going ends what ran in it.
            pty.kill();
            wait_until(|| d.list().iter().all(|v| !v.live)).await;
        })
        .await;
    }

    /// A tracked session started in terminal `tid`, as its SessionStart
    /// registers it.
    async fn tracked(d: &Desk, tid: Uuid, token: &str, cli: &str) -> crate::model::SessionView {
        d.terminal_hook(
            tid,
            token,
            &hook("SessionStart", cli, serde_json::json!({})),
        )
        .await
        .unwrap();
        d.list()
            .into_iter()
            .find(|s| s.terminal_id == Some(tid))
            .unwrap()
    }

    #[tokio::test]
    async fn a_tracked_session_answered_in_desk_goes_back_to_its_terminal_when_switched_back() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let (tid, token) = open(&d, dir.path()).await;
            let s = tracked(&d, tid, &token, "cc-back").await;
            assert_eq!(s.approvals, Approvals::Terminal, "its terminal asks by default");
            d.update(s.id, crate::model::SessionPatch { approvals: Some(Approvals::Desk), ..Default::default() }).unwrap();
            let waiting = tokio::spawn({
                let (d, token) = (d.clone(), token.clone());
                async move {
                    let body = hook("PermissionRequest", "cc-back",
                        serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "git push" } }));
                    d.terminal_hook(tid, &token, &body).await.unwrap()
                }
            });
            wait_until(|| d.view(s.id).unwrap().pending.is_some_and(|p| p.answerable)).await;

            d.update(s.id, crate::model::SessionPatch { approvals: Some(Approvals::Terminal), ..Default::default() }).unwrap();
            assert_eq!(waiting.await.unwrap(), claude::ask_in_terminal(), "Claude Code shows its own dialog");
            let p = d.view(s.id).unwrap().pending.unwrap();
            assert!(!p.answerable);
            assert!(d.decide(s.id, p.id, crate::model::Decision::Allow, None).is_err(), "nothing is answered for it");
        })
        .await;
    }

    #[tokio::test]
    async fn interrupting_a_tracked_session_is_esc_in_its_terminal_and_leaves_the_shell() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let (tid, token) = open(&d, dir.path()).await;
            let s = tracked(&d, tid, &token, "cc-esc").await;
            let pty = d.attach_terminal(tid).unwrap();
            // What the shell reads next, byte by byte, in hex.
            pty.write(b"stty raw -echo; head -c 1 | od -An -tx1; stty sane; echo read-$((40+2))\n").unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;

            let idle = d.interrupt(s.id, None).unwrap();
            assert_eq!(idle.state, SessionState::Idle, "not working: nothing to interrupt");

            let tool = hook("PreToolUse", "cc-esc",
                serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "cargo test" } }));
            d.terminal_hook(tid, &token, &tool).await.unwrap();
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Working);
            let v = d.interrupt(s.id, None).unwrap();
            crate::pty::tests::wait_for(&pty, "1b").await;
            crate::pty::tests::wait_for(&pty, "read-42").await;
            assert_eq!((v.state, v.live, v.current_tool), (SessionState::Done, true, None));
            assert!(d.terminal(tid).unwrap().pid.is_some(), "its shell runs on");

            let refused = d.stop(s.id, None).unwrap_err().to_string();
            assert!(refused.contains("desk.interrupt"), "{refused}");
        })
        .await;
    }

    #[tokio::test]
    async fn closing_a_terminal_stops_the_claude_in_it() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let (tid, token) = open(&d, dir.path()).await;
            d.terminal_hook(
                tid,
                &token,
                &hook("SessionStart", "cc-close", serde_json::json!({})),
            )
            .await
            .unwrap();
            let s = d
                .list()
                .into_iter()
                .find(|s| s.terminal_id == Some(tid))
                .unwrap();
            assert!(s.live);

            d.close_terminal(tid).unwrap();

            // Not left running in a terminal that's gone: stopped, so Desk offers Resume.
            let v = d.view(s.id).unwrap();
            assert_eq!((v.live, v.state), (false, SessionState::Stopped));
            let resumed = d.resume(s.id, None, None).await.unwrap();
            assert_eq!((resumed.live, resumed.terminal_id), (true, None));
            d.forget(s.id).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_the_adopter_found_first_is_taken_over_by_its_terminal() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = shell_desk(pool, dir.path()).await;
            let (tid, token) = open(&d, dir.path()).await;
            let found = crate::adopt::parse(
                serde_json::json!([{ "pid": std::process::id(), "cwd": "/repo", "kind": "interactive",
                    "sessionId": "cc-9", "name": "early", "status": "idle" }]).to_string().as_bytes(),
            ).unwrap();
            d.reconcile_external(found.clone()).await;
            let early = d.list().into_iter().find(|s| s.name == "early").unwrap();
            assert_eq!(early.origin, Origin::External);
            d.terminal_hook(tid, &token, &hook("SessionStart", "cc-9", serde_json::json!({}))).await.unwrap();
            let v = d.view(early.id).unwrap();
            assert_eq!((v.origin, v.live, v.terminal_id), (Origin::Desk, true, Some(tid)));
            d.reconcile_external(found).await;
            assert_eq!(d.view(early.id).unwrap().origin, Origin::Desk);
            assert_eq!(d.list().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn an_ask_pending_across_a_hub_restart_is_shown_again_and_never_left_open() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.env = BTreeMap::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("SHELL".into(), "/bin/sh".into()),
            ]);
            opts.holder = Some(super::super::HolderOptions {
                socket,
                token: crate::holder::tests::TOKEN.into(),
            });
            crate::store::DeskStore::migrate(&pool).await.unwrap();
            let logged = Arc::new(super::super::tests::Logged::default());
            let floor = || super::super::Floor {
                turns: Some(logged.clone()),
                ..Default::default()
            };
            // What the hub's floor lists: only what a session still asks.
            let needs = |d: &Desk| {
                let turns = logged.0.lock().iter().fold(Vec::new(), crate::floor::apply);
                crate::floor::open_needs(&crate::floor::backed(turns, &d.ask_keys()))
            };
            // Until the log has caught up with `n` open waits of its own.
            let kept_open = |n: usize| {
                let logged = logged.clone();
                async move {
                    super::super::tests::logs(&logged, |ops| {
                        crate::floor::open_needs(&ops.iter().fold(Vec::new(), crate::floor::apply))
                            .len()
                            == n
                    })
                    .await
                }
            };
            let cancel = CancellationToken::new();
            let d = Desk::start(
                crate::store::DeskStore::from_pool(pool.clone()),
                opts.clone(),
                floor(),
                cancel.clone(),
            )
            .await
            .unwrap();
            let (tid, token) = open(&d, dir.path()).await;
            let say = |event: &'static str, extra: serde_json::Value| hook(event, "cc-8", extra);
            let transcript = dir.path().join("cc-8.jsonl");
            std::fs::write(&transcript, "").unwrap();
            d.terminal_hook(
                tid,
                &token,
                &say(
                    "SessionStart",
                    serde_json::json!({ "transcript_path": transcript.to_string_lossy() }),
                ),
            )
            .await
            .unwrap();
            d.terminal_hook(tid, &token, &say("UserPromptSubmit", serde_json::json!({ "prompt": "deploy" })))
                .await
                .unwrap();
            let bash = serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "make deploy" } });
            let mut start = bash.clone();
            start["tool_use_id"] = "toolu_P1".into();
            d.terminal_hook(tid, &token, &say("PreToolUse", start)).await.unwrap();
            d.terminal_hook(tid, &token, &say("PermissionRequest", bash)).await.unwrap();
            let s = d.list().into_iter().find(|s| s.terminal_id == Some(tid)).unwrap();
            let asked = d.view(s.id).unwrap().pending.unwrap();
            assert_eq!(asked.call.as_deref(), Some("toolu_P1"));
            assert!(kept_open(1).await);
            let [need] = &needs(&d)[..] else { panic!("{:?}", needs(&d)) };
            assert!(need.id.ends_with(&format!(":{}", asked.id)));
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
            tokio::time::sleep(Duration::from_millis(300)).await;

            // The hub comes back: the terminal still shows the dialog.
            let cancel = CancellationToken::new();
            let d = Desk::start(
                crate::store::DeskStore::from_pool(pool.clone()),
                opts.clone(),
                floor(),
                cancel.clone(),
            )
            .await
            .unwrap();
            let v = d.view(s.id).unwrap();
            assert_eq!(v.state, SessionState::Blocked);
            assert!(
                super::super::tests::logs(&logged, |ops| ops.iter().any(|op| matches!(
                    op,
                    TurnOp::Wait { wait, .. }
                        if wait.key == asked.id.to_string() && wait.answer == crate::floor::Answer::Terminal
                )))
                .await
            );
            let again = v.pending.unwrap();
            assert_eq!((again.id, again.call.as_deref(), again.answerable), (asked.id, Some("toolu_P1"), false));
            let [need] = &needs(&d)[..] else { panic!("{:?}", needs(&d)) };
            assert!(need.id.ends_with(&format!(":{}", asked.id)), "under the same key");
            assert_eq!(need.answer, crate::floor::Answer::Terminal, "the terminal's to answer now");

            // Answered there: its call runs and ends, and so does its wait.
            let mut end = serde_json::json!({ "tool_name": "Bash" });
            end["tool_use_id"] = "toolu_P1".into();
            d.terminal_hook(tid, &token, &say("PostToolUse", end)).await.unwrap();
            assert_eq!(d.view(s.id).unwrap().pending, None);
            assert!(needs(&d).is_empty());
            assert!(
                super::super::tests::logs(&logged, |ops| {
                    crate::floor::open_needs(&ops.iter().fold(Vec::new(), crate::floor::apply)).is_empty()
                })
                .await,
                "nor does the log keep it open"
            );

            // Asked again, and answered while the hub is away: its call's
            // result is in the transcript by the time the hub is back.
            let mut start = serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "make clean" } });
            start["tool_use_id"] = "toolu_P2".into();
            d.terminal_hook(tid, &token, &say("PreToolUse", start)).await.unwrap();
            d.terminal_hook(
                tid,
                &token,
                &say("PermissionRequest", serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "make clean" } })),
            )
            .await
            .unwrap();
            assert!(kept_open(1).await);
            assert_eq!(needs(&d).len(), 1);
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::fs::write(
                &transcript,
                concat!(
                    r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_P2","name":"Bash","input":{}}]}}"#,
                    "\n",
                    r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_P2","content":"done"}]}}"#,
                    "\n"
                ),
            )
            .unwrap();
            let d = Desk::start(
                crate::store::DeskStore::from_pool(pool),
                opts,
                floor(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(d.view(s.id).unwrap().pending, None, "not shown again");
            assert!(needs(&d).is_empty(), "{:?}", needs(&d));
            assert!(
                super::super::tests::logs(&logged, |ops| {
                    crate::floor::open_needs(&ops.iter().fold(Vec::new(), crate::floor::apply)).is_empty()
                })
                .await,
                "no wait is left open"
            );
            d.close_terminal(tid).unwrap();
            holder_cancel.cancel();
        })
        .await;
    }

    #[tokio::test]
    async fn a_held_terminal_and_the_claude_in_it_come_back_after_a_hub_restart() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.env = BTreeMap::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("SHELL".into(), "/bin/sh".into()),
            ]);
            opts.holder = Some(super::super::HolderOptions {
                socket,
                token: crate::holder::tests::TOKEN.into(),
            });
            crate::store::DeskStore::migrate(&pool).await.unwrap();
            let logged = Arc::new(super::super::tests::Logged::default());
            let floor = || super::super::Floor {
                turns: Some(logged.clone()),
                ..Default::default()
            };
            let cancel = CancellationToken::new();
            let d = Desk::start(
                crate::store::DeskStore::from_pool(pool.clone()),
                opts.clone(),
                floor(),
                cancel.clone(),
            )
            .await
            .unwrap();
            let (tid, token) = open(&d, dir.path()).await;
            let pid = d.terminal(tid).unwrap().pid;
            d.terminal_hook(
                tid,
                &token,
                &hook("SessionStart", "cc-5", serde_json::json!({})),
            )
            .await
            .unwrap();
            d.terminal_hook(
                tid,
                &token,
                &hook(
                    "UserPromptSubmit",
                    "cc-5",
                    serde_json::json!({ "prompt": "go" }),
                ),
            )
            .await
            .unwrap();
            let s = d
                .list()
                .into_iter()
                .find(|s| s.terminal_id == Some(tid))
                .unwrap();
            let port = d.0.hook_port;
            let turns = d.open_turns();
            assert_eq!(turns.len(), 1, "its prompt began a turn");
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
            tokio::time::sleep(Duration::from_millis(300)).await;

            let d = Desk::start(
                crate::store::DeskStore::from_pool(pool),
                opts,
                floor(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let t = d.terminal(tid).unwrap();
            assert_eq!((t.live, t.pid), (true, pid), "the same shell");
            let v = d.view(s.id).unwrap();
            assert_eq!((v.live, v.state), (true, SessionState::Working));
            assert_eq!(d.0.hook_port, port);
            assert_eq!(
                d.open_turns(),
                turns,
                "the turn it is in runs on the floor, as it does in the sidebar"
            );
            d.terminal_hook(
                tid,
                &token,
                &hook(
                    "Stop",
                    "cc-5",
                    serde_json::json!({ "last_assistant_message": "Done." }),
                ),
            )
            .await
            .unwrap();
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Done);
            let turn = turns.into_iter().next().unwrap();
            assert!(
                super::super::tests::logs(&logged, |ops| ops.iter().any(|op| matches!(
                    op,
                    TurnOp::End { turn: t, outcome: Outcome::Finished, .. } if *t == turn
                )))
                .await,
                "and ends when it does"
            );
            d.close_terminal(tid).unwrap();
            holder_cancel.cancel();
        })
        .await;
    }
}
