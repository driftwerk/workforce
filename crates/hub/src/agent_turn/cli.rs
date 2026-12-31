//! One agent turn on a CLI route: the Claude Code or Codex CLI, contained to
//! the agent's own tools over MCP, answering as the agent on the payer's
//! plan.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use eyre::{ensure, eyre, Result, WrapErr};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_agent::llm::anthropic::CACHE_BREAK_MARKER;
use workforce_agent::llm::types::{ContentBlock, ImageSource, TokenUsage};
use workforce_agent::runner::{
    current_progress_tx, note_served, scope_turn, InjectedMessage, InjectedUserMessage,
    ProgressEvent, RunResult, StreamDiscardReason, ToolInvocation, SELF_SERVE_APPROVAL_TIMEOUT,
};
use workforce_agent::tools::approval::TurnApprovals;
use workforce_agent::turn_journal::TurnJournal;
use workforce_common::session::{EngineSlot, Session};
use workforce_common::subscription::Served;

use super::conversation::{
    answered, keeps_passages, opening, read_out, Conversation, Reading, Transcript,
};
use super::kept::{transcript_file, Kept, TranscriptKeeper};
use super::pulse::{Pulse, Tap};
use super::round::{continued, drain, let_in, Round, RoundEnd, RoundInput};
use super::{model_id, spec, tools_model, CliKind, Oversight, RouteMiss, ANSWER_RESERVE};
use crate::claude_code::{ClaudeCodeResult, Completion};
use crate::cli_session::RotationPolicy;
use crate::code::worktree::WorktreeManager;
use crate::coding_engine::codex;
use crate::coding_sandbox::{
    clean_up_detached, worker_full, CodingSandbox, EmptyScope, HomeSpec, SandboxCommand,
    SandboxLauncher,
};
use crate::mcp_turn::{ClientTimeout, McpExposure, RoundTools};
use crate::serve::AgentService;
use crate::subscription::completion::failure_of;
use crate::subscription::pools::{HeldSlot, TurnSlot};
use crate::subscription::{Login, SubscriptionError};
use crate::turn_loop::tools::TurnTools;

/// The project every agent turn's workspace is made under: no repos, so
/// the CLI starts in an empty directory of the turn's own.
const AGENT_TURN_PROJECT: &str = "_agent-turn";

/// How the agent's tools are named to Claude Code, which reaches them over
/// MCP.
const CLAUDE_TOOL_NAMING: &str = "\n\n## Tool names\n\
Your tools are served over MCP by the `workforce` server: a tool these instructions call `a.b` \
is `mcp__workforce__a_b`. Load a tool's schema with ToolSearch before you first call it.";

/// What runs agent turns on CLI routes on this hub: where their workspaces
/// are made, and when a kept transcript is replaced.
pub struct AgentTurnRig {
    /// Where Claude Code turns run.
    launcher: Arc<dyn SandboxLauncher>,
    /// The hub's remote coding worker, where Codex turns run but a boss's
    /// one conversation's on a Desk hub ([`super::codex_here`]).
    codex_worker: Option<Arc<dyn SandboxLauncher>>,
    /// The hub's data directory, under which Codex turns seated on this
    /// host keep their homes.
    data_dir: PathBuf,
    rotation: RotationPolicy,
    /// How long a turn's keyed home outlives its last turn on a worker.
    home_ttl: Duration,
    /// How long a turn waits for a workspace on a full coding worker.
    seat_wait: SeatWait,
    /// How long a turn's scope stays up on a worker once the turn is over.
    idle_release: Duration,
    /// Where a boss's one conversation's transcripts are kept, once the
    /// hub's boss runtime says.
    keeper: OnceLock<Arc<dyn TranscriptKeeper>>,
    #[cfg(test)]
    programs: std::collections::HashMap<CliKind, PathBuf>,
}

/// How long a turn waits for a workspace on a full coding worker before its
/// route gives the turn up: briefly when another route can take it, longer
/// when the person would otherwise get no answer at all. Only a worker whose
/// every scope is busy makes a turn wait: an idle conversation's workspace
/// gives way to it at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeatWait {
    pub before_another_route: Duration,
    pub last_route: Duration,
}

impl Default for SeatWait {
    fn default() -> Self {
        Self {
            before_another_route: Duration::from_secs(15),
            last_route: Duration::from_secs(120),
        }
    }
}

impl SeatWait {
    /// The wait of a route that is `last` in its turn's chain, or not.
    pub(crate) fn of(self, last: bool) -> Duration {
        match last {
            true => self.last_route,
            false => self.before_another_route,
        }
    }
}

impl AgentTurnRig {
    pub fn new(
        launcher: Arc<dyn SandboxLauncher>,
        codex_worker: Option<Arc<dyn SandboxLauncher>>,
        data_dir: PathBuf,
        rotation: RotationPolicy,
        home_ttl: Duration,
        idle_release: Duration,
    ) -> Self {
        Self {
            launcher,
            codex_worker,
            data_dir,
            rotation,
            home_ttl,
            seat_wait: SeatWait::default(),
            idle_release,
            keeper: OnceLock::new(),
            #[cfg(test)]
            programs: std::collections::HashMap::new(),
        }
    }

    /// Keeps a boss's one conversation's transcripts with `keeper` from now
    /// on; the first keeper set stays.
    pub fn keep_transcripts_with(&self, keeper: Arc<dyn TranscriptKeeper>) {
        let _ = self.keeper.set(keeper);
    }

    /// The keeper of `conversation`'s transcripts, when it is a boss's one
    /// conversation and they are kept.
    fn keeper_of<'c>(
        &self,
        conversation: Option<&'c Conversation<'c>>,
    ) -> Option<(&'c Session, &Arc<dyn TranscriptKeeper>)> {
        conversation
            .map(|c| c.session)
            .filter(|s| s.is_boss_conversation())
            .zip(self.keeper.get())
    }

    /// How long this rig's turns wait for a workspace on a full worker.
    pub(crate) fn seat_wait(&self) -> SeatWait {
        self.seat_wait
    }

    /// Wait `seat_wait` for a workspace on a full worker instead.
    #[cfg(test)]
    pub(crate) fn with_seat_wait(mut self, seat_wait: SeatWait) -> Self {
        self.seat_wait = seat_wait;
        self
    }

    /// Whether the rig seats every Codex turn, on the hub's coding worker.
    pub(crate) fn has_codex_worker(&self) -> bool {
        self.codex_worker.is_some()
    }

    /// Run the rig's turns on `cli` on the scripted CLI at `program`.
    #[cfg(test)]
    pub(crate) fn with_program(mut self, cli: CliKind, program: PathBuf) -> Self {
        self.programs.insert(cli, program);
        self
    }

    /// Where `cli`'s turns are seated: Codex's on the remote coding worker,
    /// as its patch tool has no switch, else on this host when the turn may
    /// run `here` in Codex's read-only sandbox ([`super::codex_here`]).
    fn launcher(&self, cli: CliKind, here: bool) -> Result<Arc<dyn SandboxLauncher>, String> {
        match cli {
            CliKind::ClaudeCode => Ok(Arc::clone(&self.launcher)),
            CliKind::Codex => self
                .codex_worker
                .clone()
                .or_else(|| here.then(|| Arc::clone(&self.launcher)))
                .ok_or_else(|| codex::WORKER_ONLY.to_string()),
        }
    }
}

/// One turn a CLI route is asked to serve.
pub(crate) struct CliTurn {
    pub cli: CliKind,
    pub model: String,
    pub system_prompt: String,
    pub task: Vec<ContentBlock>,
    pub tools: TurnTools,
    pub max_turns: u32,
    pub principal: String,
    pub oversight: Oversight,
    pub self_serve: workforce_agent::tools::approval::SelfServe,
    pub journal: Option<Arc<dyn TurnJournal>>,
    pub progress: Option<mpsc::Sender<ProgressEvent>>,
    pub cancel: CancellationToken,
    pub timeout: Duration,
    /// The most the turn waits for a workspace on a full coding worker,
    /// within `timeout`.
    pub seat_wait: Duration,
}

/// How a CLI route took a turn.
pub(crate) enum CliAttempt {
    Served(Box<CliServed>),
    /// It produced nothing and ran no tool, so the next route may take the
    /// turn.
    Unserved(RouteMiss),
}

/// A turn a CLI served.
pub(crate) struct CliServed {
    pub text: String,
    /// What this turn's rounds used: each round's own, not its transcript's.
    pub usage: TokenUsage,
    pub rounds: u32,
    pub invocations: Vec<ToolInvocation>,
    pub duration: Duration,
    /// The cost ledger's key for the model that served.
    pub model: String,
    pub injected: Vec<InjectedUserMessage>,
    pub capped: bool,
    /// Whether any of its rounds was cut at its cap or its time, though a
    /// later one ended well.
    pub cut_short: bool,
    /// The transcript the turn continued, when its session keeps one.
    pub slot: Option<EngineSlot>,
    /// The plan that paid for it.
    pub served: Served,
}

impl CliServed {
    /// The turn as a runner's result, the calls `seeded` before it first.
    pub(crate) fn into_result(self, seeded: Vec<ToolInvocation>) -> RunResult {
        RunResult {
            response: self.text,
            total_usage: self.usage,
            rounds: self.rounds,
            tool_invocations: seeded.into_iter().chain(self.invocations).collect(),
            round_details: Vec::new(),
            duration_ms: self.duration.as_millis() as u64,
            model: self.model,
            model_switches: Vec::new(),
            budget_capped: self.capped,
            hit_round_cap: self.cut_short,
            refused: false,
            footer: String::new(),
            injected_user_messages: self.injected,
            gate_notice: None,
            // The turn's guard, as its round's calls armed it.
            guard: workforce_agent::runner::caller_content_guard()
                .and_then(|guard| guard.armed_scope()),
        }
    }
}

/// What a turn has so far across its rounds.
#[derive(Default)]
struct Tally {
    usage: TokenUsage,
    rounds: u32,
    injected: Vec<InjectedUserMessage>,
    /// What its CLI said of the transcript: its first round's first call,
    /// its last round's last call and window, and whether any compacted it.
    read: Reading,
    cut_short: bool,
}

impl Tally {
    fn spend(&mut self, usage: TokenUsage) {
        self.usage = std::mem::take(&mut self.usage) + usage;
    }

    fn add(&mut self, result: &ClaudeCodeResult) {
        self.spend(result.usage());
        self.rounds += result.num_turns;
        self.cut_short |= matches!(result.completion, Completion::TurnCap | Completion::Timeout);
        self.read = self.read.then(Reading::of(result));
    }
}

/// The agent's prompt as a turn's CLI is given it: one text, told how the
/// CLI names its tools.
#[derive(Default)]
pub(super) struct Instructions {
    pub(super) text: String,
    /// Where in the workspace it was placed, for a CLI that reads it there.
    pub(super) file: Option<Placed>,
}

impl Instructions {
    /// The agent's prompt for `cli` in `sandbox`: Claude Code reads it from a
    /// file in the workspace, and Codex is handed it with each round.
    async fn of(cli: CliKind, sandbox: &Arc<dyn CodingSandbox>, stable: &str) -> Result<Self> {
        let named = |note: &str| format!("{}{note}", stable.replace(CACHE_BREAK_MARKER, "\n\n"));
        Ok(match cli {
            CliKind::ClaudeCode => {
                let text = named(CLAUDE_TOOL_NAMING);
                Self {
                    file: Some(Placed::prompt(Arc::clone(sandbox), text.clone()).await?),
                    text,
                }
            }
            CliKind::Codex => Self {
                text: named(&codex::tool_naming()),
                file: None,
            },
        })
    }
}

/// Something a turn put in its workspace, readable by no one but the user
/// its CLI runs as, and removed however the turn ends.
pub(super) struct Placed {
    sandbox: Arc<dyn CodingSandbox>,
    /// Where, relative to the workspace.
    pub(super) path: PathBuf,
}

impl Placed {
    /// Write `prompt` into `sandbox`: on this host by the hub, for the CLI's
    /// user to read; in a remote scope by the scope's own user, the one its
    /// CLI runs as.
    async fn prompt(sandbox: Arc<dyn CodingSandbox>, prompt: String) -> Result<Self> {
        let file = Self {
            path: PathBuf::from(format!(".workforce-system-prompt-{}.md", Uuid::new_v4())),
            sandbox,
        };
        match file.sandbox.placement() {
            None => write_here(&file.here(), prompt.as_bytes()).await?,
            Some(_) => {
                file.in_scope("umask 077 && cat > \"$1\"", &[], prompt)
                    .await?
            }
        }
        Ok(file)
    }

    /// Write `images`, each under its file extension, into a directory of
    /// their own in `sandbox`, as a prompt is written; returns it and each
    /// image's path.
    pub(super) async fn images(
        sandbox: &Arc<dyn CodingSandbox>,
        images: &[(&str, &ImageSource)],
    ) -> Result<(Self, Vec<PathBuf>)> {
        use base64::Engine;
        let dir = Self {
            path: PathBuf::from(format!(".workforce-images-{}", Uuid::new_v4())),
            sandbox: Arc::clone(sandbox),
        };
        let named: Vec<(String, &ImageSource)> = images
            .iter()
            .enumerate()
            .map(|(n, (extension, image))| (format!("{}.{extension}", n + 1), *image))
            .collect();
        let here = dir.here();
        let placed = &dir;
        match sandbox.placement() {
            None => {
                make_dir_here(&here).await?;
                futures::future::try_join_all(named.iter().map(|(name, image)| {
                    let path = here.join(name);
                    async move {
                        let bytes =
                            base64::engine::general_purpose::STANDARD.decode(&image.data)?;
                        write_here(&path, &bytes).await
                    }
                }))
                .await?;
            }
            Some(_) => {
                futures::future::try_join_all(named.iter().map(|(name, image)| async move {
                    placed
                        .in_scope(
                            "umask 077 && mkdir -p \"$1\" && base64 -d > \"$1/$2\"",
                            &[name],
                            image.data.clone(),
                        )
                        .await
                }))
                .await?;
            }
        }
        let paths = named.into_iter().map(|(name, _)| here.join(name)).collect();
        Ok((dir, paths))
    }

    fn here(&self) -> PathBuf {
        self.sandbox.workdir().join(&self.path)
    }

    /// Run `script` in the workspace as the user its CLI runs as, `$1` naming
    /// this path and `args` following it, fed `stdin`.
    async fn in_scope(&self, script: &str, args: &[&str], stdin: String) -> Result<()> {
        let written = self
            .sandbox
            .exec(
                SandboxCommand::new(
                    "sh",
                    ["-c".to_string(), script.to_string(), "sh".to_string()]
                        .into_iter()
                        .chain(std::iter::once(self.path.display().to_string()))
                        .chain(args.iter().map(|arg| arg.to_string())),
                )
                .stdin(stdin),
            )
            .await?;
        ensure!(
            written.success(),
            "exit {}: {}",
            written.exit_code(),
            written.stderr.trim()
        );
        Ok(())
    }
}

/// Whether the CLI on this host runs as the privilege-separated runner,
/// which reads what the hub writes through the group they share.
fn shared_with_runner() -> bool {
    crate::claude_code::sandbox_runner().is_some()
}

/// Write `content` to a new file at `path`: owner-only, or readable by the
/// runner's group when the CLI runs as it.
async fn write_here(path: &Path, content: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await?;
    file.write_all(content).await?;
    file.flush().await?;
    if shared_with_runner() {
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o640)).await?;
    }
    Ok(())
}

/// Make a new directory at `path`, as private as [`write_here`]'s files.
async fn make_dir_here(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .await?;
    if shared_with_runner() {
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o750)).await?;
    }
    Ok(())
}

/// The file extension of an image a CLI can be shown, by its media type:
/// raster images alone.
pub(super) fn raster_extension(media_type: &str) -> Option<&'static str> {
    match media_type {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

impl Drop for Placed {
    /// Removed here when the hub may; else, and in a remote scope, by the
    /// user who wrote it, through the workspace.
    fn drop(&mut self) {
        if self.sandbox.placement().is_none() {
            let here = self.here();
            let removed = match here.is_dir() {
                true => std::fs::remove_dir_all(&here),
                false => std::fs::remove_file(&here),
            };
            match removed {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => {}
            }
        }
        let sandbox = Arc::clone(&self.sandbox);
        let removed =
            SandboxCommand::new("rm", ["-rf".to_string(), self.path.display().to_string()]);
        clean_up_detached(
            format!("a turn's file {} was left behind", self.path.display()),
            async move { sandbox.exec(removed).await.map(drop) },
        );
    }
}

impl AgentTurnRig {
    /// Serve `turn` on its CLI, in `conversation` when it has one. The
    /// turn's injected messages arrive on `inbox`: approval answers settle
    /// its prompts, a follow-up runs another round, a stop cuts the round
    /// short and has the turn wrap up.
    pub(crate) async fn run(
        &self,
        service: &AgentService,
        turn: CliTurn,
        conversation: Option<&Conversation<'_>>,
        inbox: Option<mpsc::Receiver<InjectedMessage>>,
    ) -> Result<CliAttempt> {
        let route = spec(turn.cli, &turn.model);
        let unserved = |reason: String| CliAttempt::Unserved(RouteMiss::new(route.clone(), reason));
        let login = match service.logins.resolve_on(
            turn.cli.login(),
            crate::subscription::cooldown::Asks::of(Some(&turn.model)),
        ) {
            Ok(login) => login,
            Err(no_login) => return Ok(unserved(SubscriptionError::NoLogin(no_login).to_string())),
        };
        let here = conversation.is_some_and(|c| super::codex_here(service, c.session));
        let launcher = match self.launcher(turn.cli, here) {
            Ok(launcher) => launcher,
            Err(reason) => return Ok(unserved(reason)),
        };
        let started = Instant::now();
        let deadline = started + turn.timeout;
        let pools = service.subscriptions().pools();
        let pool = match conversation.is_some_and(|c| crate::boss::front::is_front(&c.session.id)) {
            true => pools.fronts(),
            false => pools.turns(),
        };
        let slot = match tokio::time::timeout_at(
            deadline,
            TurnSlot::acquire(
                pool,
                &turn.cancel,
                waiting(turn.cli, turn.progress.as_ref(), "waiting for a free slot"),
            ),
        )
        .await
        {
            Ok(Ok(slot)) => slot,
            Ok(Err(_)) => return Err(eyre!("turn cancelled")),
            Err(_) => {
                return Ok(unserved(
                    "no CLI turn slot came free before the turn's deadline".to_string(),
                ))
            }
        };
        let scope = format!(
            "at-{}",
            WorktreeManager::scope_id_for_session(
                conversation
                    .as_ref()
                    .map_or("tool-loop", |c| c.session.id.as_str())
            )
        );
        let full_worker = format!(
            "the coding worker is full; waiting up to {} for a workspace",
            spoken_duration(turn.seat_wait)
        );
        // Whose share of the worker the turn counts against while it queues:
        // the person it is for, else the agent working for nobody.
        let owner = match crate::user_config::current_payer() {
            workforce_common::subscription::Payer::Person(person) => format!("person-{person}"),
            _ => format!("agent-{}", service.agent_id),
        };
        let sandbox = match (EmptyScope {
            agent_id: service.agent_id.as_str(),
            project: AGENT_TURN_PROJECT,
            scope: &scope,
            home: HomeSpec::Keyed {
                key: scope.clone(),
                ttl_secs: self.home_ttl.as_secs(),
            },
            // Its transcript and bench live in the keyed home, so the worker
            // releases the scope once the conversation is idle, and sooner
            // when it is full; the home stays for the next turn.
            idle_release: Some(self.idle_release),
            queue: Some(&owner),
        })
        .seat(
            launcher.as_ref(),
            deadline.min(Instant::now() + turn.seat_wait).into_std(),
            Some(&turn.cancel),
            |ahead| {
                let detail = match ahead {
                    Some(ahead) => queued_detail(ahead),
                    None => full_worker.clone(),
                };
                let progress = turn.progress.clone();
                let cli = turn.cli;
                async move { waiting(cli, progress.as_ref(), &detail).await }
            },
        )
        .await
        {
            Ok(sandbox) => sandbox,
            Err(_) if turn.cancel.is_cancelled() => return Err(eyre!("turn cancelled")),
            Err(e) if worker_full(&e) => {
                return Ok(CliAttempt::Unserved(
                    RouteMiss::new(route.clone(), format!("no workspace for the turn: {e:#}"))
                        .worker_full(),
                ))
            }
            Err(e) => return Ok(unserved(format!("no workspace for the turn: {e:#}"))),
        };
        let instructions = match Instructions::of(turn.cli, &sandbox, &turn.system_prompt).await {
            Ok(instructions) => instructions,
            Err(e) => {
                return Ok(unserved(format!(
                    "the system prompt could not be written: {e:#}"
                )))
            }
        };
        Box::pin(self.serve(
            service,
            &turn,
            &login,
            Seated {
                sandbox: &sandbox,
                instructions: &instructions,
                slot: &slot,
                started,
            },
            conversation,
            inbox,
        ))
        .await
    }

    /// The rounds of a turn seated in its workspace, until one answers. A
    /// turn that produced nothing and ran no tool is the route's miss;
    /// anything after output is final.
    async fn serve(
        &self,
        service: &AgentService,
        turn: &CliTurn,
        login: &Login,
        seated: Seated<'_>,
        conversation: Option<&Conversation<'_>>,
        inbox: Option<mpsc::Receiver<InjectedMessage>>,
    ) -> Result<CliAttempt> {
        let Seated {
            sandbox,
            instructions,
            slot,
            started,
        } = seated;
        let route = spec(turn.cli, &turn.model);
        let model = model_id(turn.cli, &turn.model, service);
        let deadline = started + turn.timeout;
        let (ledger, mut inbox) = TurnApprovals::split(inbox, turn.self_serve);
        let _ledger_end = ledger.clone().map(TurnApprovals::end_on_drop);
        let pulse = Pulse::default();
        let tap = turn
            .progress
            .clone()
            .or_else(current_progress_tx)
            .map(|sink| pulse.tap(Some(sink)));
        let watched = tap.is_some().then_some(&pulse);
        let tools = scope_turn(tap.as_ref().map(Tap::sender), ledger, async {
            RoundTools::bind(
                service,
                &turn.principal,
                McpExposure::Turn(turn.tools.clone()),
                Some(&turn.cancel),
                client_timeout(turn.timeout),
            )
        })
        .await
        .map(|tools| {
            let tools = match turn.oversight {
                Oversight::Attended(resume) => tools.resumed(resume),
                Oversight::Unattended => tools.unattended(),
            };
            let tools = match &turn.journal {
                Some(journal) => tools.with_journal(Arc::clone(journal)),
                None => tools,
            };
            tools
                .for_agent_turn(slot.slot().clone())
                .with_model(tools_model(turn.cli, &model, service))
        });
        if tools.is_none() {
            tracing::warn!(
                agent = %service.agent_id,
                route = %route,
                offered = turn.tools.registry.names().len(),
                "none of the turn's tools can be served over MCP; it runs without tools"
            );
        }

        let kept = self.keeper_of(conversation);
        let (restored, afresh) = match (
            kept,
            conversation.and_then(|c| c.session.engine_slot(turn.cli.slot_key())),
        ) {
            (Some((session, keeper)), Some(slot)) => (
                match transcript_file(turn.cli, sandbox.as_ref(), &slot, &self.data_dir) {
                    Some(file) => keeper
                        .restore(session, turn.cli, &slot, file.as_ref())
                        .await
                        .wrap_err("the conversation's transcript couldn't be put back")?,
                    None => false,
                },
                keeper
                    .afresh(session, &task_text(&turn.task))
                    .await
                    .wrap_err("what the conversation is owed whole couldn't be read")?,
            ),
            _ => (false, None),
        };
        let mut transcript = Transcript::of(
            conversation,
            turn.cli,
            &model,
            &self.rotation,
            sandbox.fresh() && !restored,
        );
        let resumed = transcript.resume;
        let mut tally = Tally::default();
        let mut pending = Vec::new();
        let (follow_ups, mut stopping) = drain(inbox.as_mut(), &mut pending);
        let follow_ups = let_in(follow_ups).await;
        took(turn.progress.as_ref(), &follow_ups).await;
        tally.injected.extend(follow_ups);
        let owed_of = |transcript: &Transcript| afresh.as_ref().filter(|_| !transcript.resume);
        let opened_of = |transcript: &Transcript| {
            let regiven: BTreeMap<String, String> = owed_of(transcript)
                .iter()
                .flat_map(|owed| owed.words.clone())
                .chain(crate::boss::hands::boss_turn().map_or_else(BTreeMap::new, |t| t.regiven()))
                .collect();
            opening(&turn.task, transcript, conversation, &regiven)
        };
        let opening_of =
            |transcript: &Transcript, opened: Vec<ContentBlock>, tally: &Tally, stopping: bool| {
                RoundInput::of(
                    owed_of(transcript)
                        .map(|owed| ContentBlock::Text {
                            text: owed.text.clone(),
                        })
                        .into_iter()
                        .chain(opened)
                        .collect(),
                    &tally.injected,
                    stopping,
                    turn.max_turns,
                )
            };
        let opened = opened_of(&transcript);
        if let Some(c) = conversation.filter(|c| c.session.is_boss_conversation()) {
            read_out(
                &instructions.text,
                afresh.as_ref().map(|owed| owed.text.as_str()),
                &turn.task,
                &opened,
                transcript.resume,
                c,
            );
        }
        let mut input = opening_of(&transcript, opened, &tally, stopping);
        let mut recovered = false;
        let mut produced = false;
        let answer = loop {
            let round = Round {
                service,
                turn,
                model: &model,
                login,
                sandbox,
                instructions,
                tools: tools.as_ref(),
                pulse: watched,
                transcript: &transcript,
                pinned_effort: conversation.and_then(|c| c.session.claude_chat_effort()),
                data_dir: &self.data_dir,
                deadline,
                #[cfg(test)]
                program: self.programs.get(&turn.cli),
            };
            let ran = Box::pin(round.run(&input, inbox.as_mut(), &mut pending)).await;
            if let Some(tap) = &tap {
                tap.drained().await;
            }
            let (end, mut seen) = ran?;
            produced |= seen.produced();
            stopping |= seen.stopped;
            tally.injected.append(&mut seen.answered);
            let result = match end {
                RoundEnd::Stopped { spent, read } => {
                    tally.spend(spent);
                    tally.read = tally.read.then(read);
                    produced = true;
                    transcript.resume |= transcript.keeps();
                    input = RoundInput::of(
                        continued(transcript.resume, &input, &seen.streamed),
                        &[],
                        true,
                        1,
                    );
                    stopping = true;
                    continue;
                }
                RoundEnd::Finished(result) => *result,
            };
            if !result.completion.is_usable() {
                if !recovered && result.lost_transcript(transcript.resume) {
                    recovered = true;
                    tracing::warn!(agent = %service.agent_id, route = %route, "the turn's transcript is gone or past its model's window; starting a fresh one");
                    transcript = Transcript::fresh();
                    let opened = opened_of(&transcript);
                    input = opening_of(&transcript, opened, &tally, stopping);
                    continue;
                }
                let failure =
                    failure_of(login, service.agent_id.as_str(), turn.cli.route(), &result);
                let called = tools.as_ref().is_some_and(|t| !t.invocations().is_empty());
                if !produced && !called && tally.rounds == 0 {
                    return Ok(CliAttempt::Unserved(
                        RouteMiss::new(route, failure.to_string()).on_login(login.key.clone()),
                    ));
                }
                return Err(failure);
            }
            // What a served round says of its login too: how full the plan's
            // windows are, kept as its reading.
            login.settle(&result.round_end(), service.agent_id.as_str());
            crate::subscription::catalog::note_seen(login.kind, result.served_model.as_deref());
            tally.add(&result);
            transcript.resume |= transcript.keeps();
            let (follow_ups, stop) = drain(inbox.as_mut(), &mut pending);
            let follow_ups = let_in(follow_ups).await;
            if stopping || (follow_ups.is_empty() && !stop) {
                break result;
            }
            if let Some(progress) = &turn.progress {
                let _ = progress
                    .send(ProgressEvent::StreamDiscard {
                        reason: StreamDiscardReason::Superseded,
                    })
                    .await;
            }
            took(turn.progress.as_ref(), &follow_ups).await;
            stopping |= stop;
            tally.injected.extend(follow_ups.iter().cloned());
            input = RoundInput::of(
                continued(transcript.resume, &input, &result.text),
                &follow_ups,
                stopping,
                turn.max_turns,
            );
        };

        let served = login.served(turn.cli.route(), service.agent_id.as_str());
        let mut slot = transcript.slot.map(|slot| {
            answered(
                slot,
                conversation.is_some_and(|c| keeps_passages(c.session)),
                &turn.task,
                &model,
                tally.read,
            )
        });
        let outgrown = match (kept, &slot) {
            (Some((session, keeper)), Some(answered)) => {
                match transcript_file(turn.cli, sandbox.as_ref(), answered, &self.data_dir) {
                    Some(file) => {
                        keeper
                            .keep(session, turn.cli, answered, file.as_ref())
                            .await
                            .wrap_err("the conversation's transcript couldn't be kept")?
                            == Kept::Outgrown
                    }
                    None => false,
                }
            }
            _ => false,
        };
        if outgrown {
            tracing::warn!(agent = %service.agent_id, route = %route, "the conversation's transcript is too long to keep; its next turn starts a fresh one");
            slot = Some(EngineSlot::fresh());
        }
        let served_turn = CliServed {
            text: answer.text.clone(),
            usage: tally.usage,
            rounds: tally.rounds.max(1),
            invocations: tools
                .as_ref()
                .map(RoundTools::invocations)
                .unwrap_or_default(),
            duration: started.elapsed(),
            model: served.ledger_model(&model),
            injected: tally.injected,
            capped: answer.completion == Completion::TurnCap,
            cut_short: tally.cut_short,
            slot,
            served: served.clone(),
        };
        tracing::info!(
            agent = %service.agent_id,
            route = %route,
            resumed = resumed && !recovered,
            rounds = served_turn.rounds,
            calls = served_turn.invocations.len(),
            opened_tokens = tally.read.opened_tokens,
            context_tokens = tally.read.context_tokens,
            window = tally.read.window,
            duration_ms = served_turn.duration.as_millis() as u64,
            "a CLI turn was served"
        );
        note_served(served);
        Ok(CliAttempt::Served(Box::new(served_turn)))
    }
}

/// Where a turn's rounds run: its workspace, how its CLI is given the
/// agent's prompt there, its pool permit, and when it began.
struct Seated<'a> {
    sandbox: &'a Arc<dyn CodingSandbox>,
    instructions: &'a Instructions,
    slot: &'a HeldSlot,
    started: Instant,
}

/// How long a turn's CLI waits on one MCP call, and how much of that the
/// tool may take: all of the turn but the time kept to answer in, which a
/// short turn shrinks to a fifth of itself.
pub(crate) fn client_timeout(timeout: Duration) -> ClientTimeout {
    let client = timeout.saturating_sub(ANSWER_RESERVE.min(timeout / 5));
    ClientTimeout {
        tool: client.saturating_sub(SELF_SERVE_APPROVAL_TIMEOUT),
        client,
    }
}

/// The words of `task`.
fn task_text(task: &[ContentBlock]) -> String {
    task.iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `wait` as a person reads it: whole minutes once it is a minute or more.
fn spoken_duration(wait: Duration) -> String {
    match wait.as_secs() {
        secs @ 0..=59 => format!("{secs}s"),
        60..=119 => "a minute".to_string(),
        secs => format!("{} minutes", secs / 60),
    }
}

/// What the status line says of a turn queued for the coding worker.
fn queued_detail(ahead: u32) -> String {
    match ahead {
        0 => "queued for the coding worker · next in line".to_string(),
        ahead => format!("queued for the coding worker · {ahead} ahead"),
    }
}

/// Tells `progress` that the turn took `follow_ups` into a round's input,
/// as the CLI says of those it takes mid-run.
async fn took(progress: Option<&mpsc::Sender<ProgressEvent>>, follow_ups: &[InjectedUserMessage]) {
    if let Some(progress) = progress.filter(|_| !follow_ups.is_empty()) {
        let _ = progress
            .send(ProgressEvent::InjectedMessage {
                count: u32::try_from(follow_ups.len()).unwrap_or(u32::MAX),
            })
            .await;
    }
}

/// Tell the turn's watcher what its `cli` is waiting for, when anyone
/// watches it.
async fn waiting(cli: CliKind, progress: Option<&mpsc::Sender<ProgressEvent>>, detail: &str) {
    if let Some(progress) = progress {
        let _ = progress
            .send(ProgressEvent::SubActivity {
                source: cli.route().label().to_string(),
                detail: detail.to_string(),
            })
            .await;
    }
}
