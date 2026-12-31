//! Fakes for driving coding rounds through their surfaces in tests: a
//! launcher seating every round on a worker that keeps its jobs (or does
//! not), and an engine that, like a worker, gives each job the same answer
//! every time.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use eyre::Result;
use workforce_agent::tools::exec_runner::{HomeSpec, JobId, RunnerEndpoint, ScopeId};
use workforce_agent::turn_journal::ToolCall;
use workforce_common::session::TurnPrincipal;

use crate::claude_code::{self, RemotePlacement};
use crate::coding_engine::{CliRoundResult, CodingEngine, CodingRound, ModelChoices, RoundContext};
use crate::coding_sandbox::{
    CodingSandbox, DirEntry, ExecOutcome, SandboxCommand, SandboxLauncher, WorkspaceSpec,
};
use crate::projects::setup::SetupReport;

/// A workspace of its own in the temp dir, placed on a worker that keeps its jobs
/// through a restart, or one that does not. It is fresh when its seats are
/// made so; otherwise it stands for the workspace of a thread that has run
/// before.
pub(crate) struct Seat {
    inner: Arc<dyn CodingSandbox>,
    kept: bool,
    fresh: bool,
}

#[async_trait]
impl CodingSandbox for Seat {
    fn workdir(&self) -> &Path {
        self.inner.workdir()
    }
    fn setup(&self) -> &[SetupReport] {
        self.inner.setup()
    }
    fn hub_tool_patterns(&self) -> Vec<String> {
        self.inner.hub_tool_patterns()
    }
    fn fresh(&self) -> bool {
        self.fresh
    }
    async fn exec(&self, command: SandboxCommand) -> Result<ExecOutcome> {
        self.inner.exec(command).await
    }
    async fn read(&self, path: &Path, max_bytes: usize) -> Result<Option<String>> {
        self.inner.read(path, max_bytes).await
    }
    async fn write(&self, path: &Path, content: &str) -> Result<()> {
        self.inner.write(path, content).await
    }
    async fn list(&self, path: &Path) -> Result<Vec<DirEntry>> {
        self.inner.list(path).await
    }
    fn home(&self) -> PathBuf {
        self.inner.home()
    }

    fn placement(&self) -> Option<RemotePlacement> {
        Some(RemotePlacement {
            endpoint: RunnerEndpoint::Unix(PathBuf::from("/run/worker.sock")),
            scope: ScopeId::new("seat"),
            jobs: self.kept,
        })
    }
}

/// Seats every round in a temp dir of its own, serving it the hub tools
/// `hub_tools` name, and keeps the workspaces it was asked for, which it was
/// asked to discard, which jobs to end, and which of the scopes `on_disk` a
/// sweep reaped. A `local` seat runs its rounds on this host; with `repo`
/// set, the workspace is a git checkout with one commit.
#[derive(Default)]
pub(crate) struct Seats {
    pub(crate) hub_tools: Vec<String>,
    pub(crate) local: bool,
    pub(crate) repo: bool,
    pub(crate) ensured: Mutex<Vec<(String, String, HomeSpec)>>,
    pub(crate) closed: Mutex<Vec<String>>,
    pub(crate) ended: Mutex<Vec<(String, String)>>,
    pub(crate) unkept: bool,
    /// Whether every workspace it seats is made afresh, as a worker's is
    /// once it reclaimed the last.
    pub(crate) fresh: bool,
    pub(crate) on_disk: Vec<String>,
    pub(crate) reaped: Mutex<Vec<String>>,
}

#[async_trait]
impl SandboxLauncher for Seats {
    async fn ensure(&self, spec: &WorkspaceSpec<'_>) -> Result<Arc<dyn CodingSandbox>> {
        self.ensured.lock().unwrap().push((
            spec.project.name.clone(),
            spec.scope.to_string(),
            spec.home.clone(),
        ));
        let workdir = tempfile::tempdir()?.keep();
        if self.repo {
            committed_checkout(&workdir)?;
        }
        let inner = crate::coding_sandbox::adopt_workdir(workdir, self.hub_tools.clone(), None);
        Ok(match self.local {
            true => inner,
            false => Arc::new(Seat {
                inner,
                kept: !self.unkept,
                fresh: self.fresh,
            }),
        })
    }
    async fn exists(&self, _: &str, _: &str, _: &str) -> bool {
        true
    }
    async fn close(&self, _: &str, _: &str, scope: &str) -> Result<()> {
        self.closed.lock().unwrap().push(scope.to_string());
        Ok(())
    }
    async fn end_job(&self, _: &str, _: &str, scope: &str, job: &JobId) {
        self.ended
            .lock()
            .unwrap()
            .push((scope.to_string(), job.to_string()));
    }
    async fn sweep(
        &self,
        _: &str,
        _: &str,
        prefix: &str,
        live: &(dyn for<'a> Fn(&'a str) -> bool + Sync),
    ) {
        let orphans = self
            .on_disk
            .iter()
            .filter(|scope| scope.starts_with(prefix) && !live(scope))
            .cloned();
        self.reaped.lock().unwrap().extend(orphans);
    }
}

/// A coding worker whose every scope is busy: each prepare is refused at
/// capacity, and counted. With `ahead` set it keeps a queue, and tells each
/// queued prepare that many go first.
#[derive(Default)]
pub(crate) struct FullWorker {
    pub(crate) refused: std::sync::atomic::AtomicUsize,
    pub(crate) ahead: Option<u32>,
    /// Whom each queued prepare was for.
    pub(crate) owners: std::sync::Mutex<Vec<String>>,
    /// How many queued callers gave their place up.
    pub(crate) left: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl SandboxLauncher for FullWorker {
    async fn ensure(&self, _: &WorkspaceSpec<'_>) -> Result<Arc<dyn CodingSandbox>> {
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(crate::coding_sandbox::AtCapacity.into())
    }
    async fn ensure_queued(
        &self,
        spec: &WorkspaceSpec<'_>,
        owner: &str,
    ) -> Result<Arc<dyn CodingSandbox>> {
        let Some(ahead) = self.ahead else {
            return self.ensure(spec).await;
        };
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.owners.lock().unwrap().push(owner.to_string());
        Err(crate::coding_sandbox::Queued { ahead }.into())
    }
    async fn leave_queue(&self, _: &str, _: &str, _: &str) {
        self.left.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    async fn exists(&self, _: &str, _: &str, _: &str) -> bool {
        false
    }
    async fn close(&self, _: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn sweep(&self, _: &str, _: &str, _: &str, _: &(dyn for<'a> Fn(&'a str) -> bool + Sync)) {
    }
}

/// Make `dir` a git checkout whose one commit holds `src/lib.rs`.
fn committed_checkout(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(dir.join("src/lib.rs"), "")?;
    let out = std::process::Command::new("sh")
        .args([
            "-c",
            "git init -q && git add -A && git -c user.name=t -c user.email=t@example.com commit -qm base",
        ])
        .current_dir(dir)
        .output()?;
    eyre::ensure!(out.status.success(), "git: {out:?}");
    Ok(())
}

/// `person` on their own Claude route for `service`'s agent, waiting rather
/// than falling back, with the hub's switch on and a shared Claude login on
/// the agent beside it.
pub(crate) async fn on_own_claude(service: &crate::serve::AgentService, person: &str) {
    use crate::hub_core::personal_routes::{MemoryRouteStore, PersonRouteStore};
    use workforce_common::personal_route::{
        PersonalRoute, PersonalRouteKind, PersonalRoutesConfig, RouteFallback,
    };
    let routes = service.subscriptions().personal_routes();
    routes.set_switch(PersonalRoutesConfig {
        enabled: true,
        ..Default::default()
    });
    let store = Arc::new(MemoryRouteStore::default());
    routes.attach_store(Arc::clone(&store) as Arc<dyn PersonRouteStore>);
    store
        .set_every_agent(
            person.parse().unwrap(),
            Some(PersonalRoute::new(
                PersonalRouteKind::ClaudeCode,
                RouteFallback::Wait,
            )),
            "test",
        )
        .await
        .unwrap();
    service
        .vault
        .as_ref()
        .expect("the agent's vault")
        .set(
            workforce_common::subscription::SubscriptionKind::Claude.vault_key(),
            "shared-token",
        )
        .unwrap();
}

/// The answer every round of [`Rounds`] gives.
pub(crate) const ANSWER: &str = "done\nPR_URL: https://github.com/o/r/pull/1";

/// Why [`Rounds`] with `model_held` set refuses a round's model.
pub(crate) const MODEL_HELD: &str = "every login is held for this model";

/// An engine that keeps each round it was given, and whom it ran as. A
/// keyed round records its job as the round's checkpoint before it runs, as
/// dispatching one does. With `lost` set, the driver's transcript is gone for
/// every leg but the cold restart; with `failing` set, every round fails. A
/// probe, when set, runs mid-round, and each round makes its `writes`. A
/// round answers with the next of `answers` while any are left.
#[derive(Default)]
pub(crate) struct Rounds {
    pub(crate) seen: Mutex<Vec<(CodingRound, TurnPrincipal)>>,
    pub(crate) lost: bool,
    pub(crate) failing: bool,
    /// Whether every login is held for any round's model, though not whole.
    pub(crate) model_held: bool,
    /// The engine it stands for; Claude Code unless set.
    pub(crate) label: Option<&'static str>,
    /// Whether its rounds do something (a command, an edit) before they end.
    pub(crate) acting: bool,
    pub(crate) probe: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Files each round writes into its workspace, by path and content.
    pub(crate) writes: Vec<(&'static str, &'static str)>,
    pub(crate) answers: Mutex<std::collections::VecDeque<&'static str>>,
    /// When set, each round resolves its Claude login as an engine does
    /// and keeps the tier that served it, or why none did.
    pub(crate) logins: Option<
        Mutex<Vec<std::result::Result<workforce_common::subscription::CredentialTier, String>>>,
    >,
}

impl Rounds {
    /// An engine whose rounds give `answers` in turn.
    pub(crate) fn answering(answers: &[&'static str]) -> Self {
        Self {
            answers: Mutex::new(answers.iter().copied().collect()),
            ..Default::default()
        }
    }

    /// Each keyed job the engine was asked to run, whether it was pinned to
    /// that one job, and who it ran as.
    pub(crate) fn runs(&self) -> Vec<(String, bool, Option<String>)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(round, principal)| {
                let jobs = round.jobs.as_ref()?;
                Some((
                    jobs.job().to_string(),
                    jobs.pinned(),
                    principal.run_as.clone(),
                ))
            })
            .collect()
    }

    /// Whom each round was billed to, apart from whom it ran as.
    pub(crate) fn billed(&self) -> Vec<Option<String>> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, principal)| principal.bill_to.clone())
            .collect()
    }
}

#[async_trait]
impl CodingEngine for Rounds {
    fn label(&self) -> &'static str {
        self.label.unwrap_or("claude-code")
    }
    fn preflight(&self, _: &RoundContext<'_>) -> Result<(), crate::coding_engine::Refusal> {
        Ok(())
    }
    fn preflight_for(
        &self,
        _: &RoundContext<'_>,
        _: Option<&str>,
    ) -> Result<(), crate::coding_engine::Refusal> {
        match self.model_held {
            true => Err(crate::coding_engine::Refusal::no_token(MODEL_HELD)),
            false => Ok(()),
        }
    }
    fn model_choices(&self) -> ModelChoices {
        ModelChoices {
            models: Vec::new(),
            efforts: &[],
            raw_id_prefixes: &[],
        }
    }
    async fn run(
        &self,
        sandbox: Arc<dyn CodingSandbox>,
        round: &CodingRound,
        ctx: &RoundContext<'_>,
        _: Option<tokio_util::sync::CancellationToken>,
        progress: Option<tokio::sync::mpsc::Sender<workforce_agent::runner::ProgressEvent>>,
    ) -> Result<CliRoundResult> {
        if let Some(logins) = &self.logins {
            let login = ctx
                .login(workforce_common::subscription::SubscriptionKind::Claude)
                .map(|login| login.tier)
                .map_err(|refusal| refusal.reason);
            logins.lock().unwrap().push(login);
        }
        if let (Some(jobs), Some(call)) = (round.jobs.as_ref(), ToolCall::current()) {
            call.checkpoint(jobs.job().as_str()).await?;
        }
        if let Some(probe) = self.probe.lock().unwrap().as_ref() {
            probe();
        }
        for (path, content) in &self.writes {
            sandbox.write(Path::new(path), content).await?;
        }
        if let Some(progress) = progress {
            let _ = progress
                .send(workforce_agent::runner::ProgressEvent::Response {
                    text: ANSWER.into(),
                })
                .await;
        }
        self.seen
            .lock()
            .unwrap()
            .push((round.clone(), crate::user_config::current_principal()));
        let cold = round
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.round.ends_with("-cold"));
        let completion = match (self.failing, self.lost && !cold) {
            (true, _) => claude_code::Completion::Failed,
            (false, true) => claude_code::Completion::SessionNotFound,
            (false, false) => claude_code::Completion::Success,
        };
        let answer = self.answers.lock().unwrap().pop_front().unwrap_or(ANSWER);
        Ok(CliRoundResult {
            text: answer.into(),
            engine: self.label().to_string(),
            exit_code: i32::from(self.failing),
            completion,
            acted: self.acting,
            ..Default::default()
        })
    }
}

/// A chat surface that keeps what was posted to it and every edit made to
/// what it posted; with `forgetful` set, it holds no message to edit.
#[derive(Default)]
pub(crate) struct Board {
    pub(crate) posted: Mutex<Vec<String>>,
    pub(crate) edits: Mutex<Vec<(String, String)>>,
    pub(crate) forgetful: bool,
}

#[async_trait]
impl workforce_common::channels::ChannelSurface for Board {
    fn platform(&self) -> &str {
        "board"
    }
    fn capabilities(&self) -> workforce_common::channels::ChannelCapabilities {
        Default::default()
    }
    async fn add_reaction(&self, _: &workforce_common::channels::Reaction) -> Result<()> {
        Ok(())
    }
    async fn remove_reaction(&self, _: &workforce_common::channels::Reaction) -> Result<()> {
        Ok(())
    }
    async fn send_message(
        &self,
        message: &workforce_common::channels::OutboundMessage,
    ) -> Result<workforce_common::channels::SentMessage> {
        let mut posted = self.posted.lock().unwrap();
        posted.push(message.text.clone());
        Ok(workforce_common::channels::SentMessage {
            channel: message.channel.clone(),
            message_id: format!("card-{}", posted.len()),
            thread_id: message.thread_id.clone(),
            platform: "board".into(),
        })
    }
    async fn edit_message(&self, _: &str, message_id: &str, text: &str) -> Result<()> {
        eyre::ensure!(!self.forgetful, "message {message_id} not found");
        self.edits
            .lock()
            .unwrap()
            .push((message_id.to_string(), text.to_string()));
        Ok(())
    }
}
