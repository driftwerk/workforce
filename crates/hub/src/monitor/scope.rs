//! What a monitor's `agent_task` turn may do ([`MonitorTurn`]).

use std::sync::Arc;

use workforce_agent::runner::{names_tool, with_content_guard, with_tool_whitelist, ToolWhitelist};
use workforce_agent::security::monitor::{
    AnomalySignal, ContentGuard, ContentScope, Knowledge, Place,
};
use workforce_orchestrator::monitor::MonitorMeta;

use super::ToolInvoke;
use crate::serve::AgentService;

/// The tool a turn posts its own result with.
const DELIVERY_TOOL: &str = "messaging.send";

/// Reads a monitor's turn is not given unless it names them: a fetch can
/// carry what the turn read out in its URL, and the agent's own files are
/// not what the event is about. `data.*` stays: every whitelisted turn keeps
/// it to read back what a call spilled
/// ([`survives_exclusive_filter`](crate::turn_loop::tools::survives_exclusive_filter)).
const UNOFFERED_READS: &[&str] = &["web.", "filesystem."];

/// How a monitor's turn delivers its result.
pub(crate) enum Delivery<'a> {
    /// It posts it itself on `surface`, to the destination resolved for
    /// `deliver_to`.
    Posts {
        surface: &'a str,
        dest: &'a str,
        deliver_to: &'a str,
    },
    /// Its answer is told for it.
    Told,
}

/// The tools the hub knows only read: the curation set, every adapter's
/// reads, what other people wrote in a connected system, mail's, Google's
/// outside reads and the messaging reads.
pub(crate) fn reads() -> Vec<String> {
    crate::turn_loop::worker::curation_tool_patterns()
        .into_iter()
        .chain(workforce_skills::adapters::outside_reads())
        .chain(
            workforce_skills::adapters::email::READ_TOOLS
                .iter()
                .chain(workforce_skills::adapters::google::tool_helpers::OUTSIDE_READS)
                .chain(workforce_skills::adapters::messaging::READS)
                .map(|tool| tool.to_string()),
        )
        .collect()
}

/// What every guard in the hub knows of its tools: what only reads (the
/// reads a monitor's turn is offered, and the connectors read-only by
/// construction), what returns other people's words, and the
/// authorisation's command-running class. Installed at boot, and by a test
/// that needs it, always the same.
pub(crate) fn knowledge() -> Knowledge {
    Knowledge {
        reads: reads()
            .into_iter()
            .chain(
                crate::aws::read_tool_names()
                    .into_iter()
                    .chain(workforce_skills::adapters::bank::READ_TOOLS.iter().copied())
                    .map(str::to_string),
            )
            .collect(),
        outside_reads: workforce_skills::adapters::outside_reads()
            .into_iter()
            .chain(crate::aws::BODY_TOOLS.iter().map(|tool| tool.to_string()))
            .collect(),
        runs_commands: Some(|tool, input| {
            crate::authz::tool_capability(tool, input) == Some(crate::authz::Capability::ShellExec)
        }),
    }
}

/// The tools a monitor's turn is given: the reads it is offered, its own
/// delivery when it posts, and `named`. A `program_run` the agent offers
/// runs only these, under the same guard.
pub(crate) fn turn_tools(delivery: &Delivery<'_>, named: &[String]) -> Vec<String> {
    let posts = matches!(delivery, Delivery::Posts { .. }).then_some(DELIVERY_TOOL);
    reads()
        .into_iter()
        .filter(|tool| !UNOFFERED_READS.iter().any(|read| tool.starts_with(read)))
        .chain(posts.map(str::to_string))
        .chain(named.iter().cloned())
        .collect()
}

/// Per skill, the tools in `offered` a turn must find loaded: those of the
/// skill that reads its `source`, and of each skill `named` names.
fn needs(source: Option<&str>, named: &[String], offered: &[String]) -> Vec<Vec<&'static str>> {
    let names =
        |entries: &[String], tool: &str| entries.iter().any(|entry| names_tool(entry, tool));
    let skills = source
        .and_then(crate::skill_loader::skill_of_tool)
        .into_iter()
        .chain(
            crate::skill_loader::builtin_skill_catalog()
                .into_iter()
                .map(|meta| meta.name)
                .filter(|skill| {
                    crate::skill_loader::static_skill_tool_names(skill)
                        .iter()
                        .any(|tool| names(named, tool))
                }),
        )
        .fold(Vec::new(), |mut skills, skill| {
            if !skills.contains(&skill) {
                skills.push(skill);
            }
            skills
        });
    skills
        .into_iter()
        .map(|skill| {
            crate::skill_loader::static_skill_tool_names(skill)
                .into_iter()
                .filter(|tool| names(offered, tool))
                .collect::<Vec<_>>()
        })
        .filter(|tools| !tools.is_empty())
        .collect()
}

/// One monitor's `agent_task` turn, scoped to what its job needs. The event
/// that starts it is outside content, so it runs on a frozen set of read
/// tools, its own delivery and what the monitor names, under a guard armed
/// from the start that refuses rather than asks; its owner is told what was
/// refused. What its source's skill and the skills it names offer it is
/// loaded as its owner before it starts, as its polls load their tool.
pub(crate) struct MonitorTurn {
    monitor: String,
    guard: Arc<ContentGuard>,
    tools: Vec<String>,
    needs: Vec<Vec<&'static str>>,
}

impl MonitorTurn {
    pub(crate) fn new(monitor: &MonitorMeta, delivery: &Delivery<'_>, named: &[String]) -> Self {
        let expected = match delivery {
            Delivery::Posts {
                surface,
                dest,
                deliver_to,
            } => vec![Place::on(surface, dest), Place::on(surface, deliver_to)],
            Delivery::Told => Vec::new(),
        };
        let tools = turn_tools(delivery, named);
        Self {
            monitor: monitor.id.clone(),
            guard: Arc::new(ContentGuard::new(ContentScope {
                expected,
                named: named.to_vec(),
                armed: Some(format!("what monitor '{}' was given", monitor.name)),
                refuses: true,
                ..ContentScope::default()
            })),
            needs: needs(
                monitor.source().map(|source| source.tool.as_str()),
                named,
                &tools,
            ),
            tools,
        }
    }

    /// Load, as `owner`, each needed skill one of whose tools `service`'s
    /// agent is missing.
    async fn load_needs(&self, service: &Arc<AgentService>, owner: Option<&str>) {
        if self.needs.is_empty() {
            return;
        }
        let invoker = super::GovernedInvoker::for_service(Arc::clone(service));
        let actor = super::engine::actor_name(owner, &self.monitor);
        let missing = self
            .needs
            .iter()
            .filter_map(|tools| tools.iter().find(|tool| !invoker.has(tool)));
        for tool in missing {
            if let Err(why) = invoker.resolve(tool, owner, &actor).await {
                tracing::warn!(monitor = %self.monitor, tool, error = %why, "A monitor's turn runs without a tool its job reads");
            }
        }
    }

    /// The turn in `session`, as `owner`, told `task`, posting to `dest`.
    pub(crate) async fn run(
        &self,
        service: &Arc<AgentService>,
        session: &str,
        task: &str,
        dest: Option<&str>,
        owner: Option<&str>,
    ) -> eyre::Result<crate::serve::TurnOutcome> {
        self.load_needs(service, owner).await;
        with_tool_whitelist(
            Some(ToolWhitelist::for_own_session(&self.tools)),
            with_content_guard(
                Some(Arc::clone(&self.guard)),
                service.process_turn(
                    session,
                    "monitor",
                    task,
                    None,
                    None,
                    dest,
                    None,
                    None,
                    None,
                    None,
                    Some(session),
                    None,
                    owner,
                    crate::serve::RunAuthor::Other,
                ),
            ),
        )
        .await
    }

    /// What the owner is told when the turn's guard refused anything.
    pub(crate) fn notice(&self, monitor: &MonitorMeta) -> Option<String> {
        stopped_notice(monitor, &self.guard.stops())
    }
}

/// Keep the guard a run that owns `session` set on it, so a turn resumed
/// there later (after a restart) is guarded as this one is.
pub(crate) fn keep(session: &mut workforce_common::session::Session) {
    if let Some(scope) = workforce_agent::runner::caller_content_guard()
        .and_then(|guard| serde_json::to_value(guard.kept_scope()).ok())
    {
        session.set_content_scope(scope);
    }
}

/// The guard kept on `session` for a turn its caller set none for: the
/// unfinished turn's as it stopped ([`keep_turn`], [`TurnKeeper`]), else
/// the one a monitor's run set. A kept scope that can't be read is kept as
/// strictly as any: armed, refusing.
pub(crate) fn kept_guard(
    session: &workforce_common::session::Session,
) -> Option<Arc<ContentGuard>> {
    if workforce_agent::runner::caller_content_guard().is_some() {
        return None;
    }
    let kept = session
        .turn_content_scope()
        .or_else(|| session.content_scope())?;
    Some(guard_of(kept, &session.id))
}

/// The guard `kept` ([`ContentScope`], as a paused turn kept it for what
/// it was waiting on, `what`) restores. One that can't be read is kept as
/// strictly as any: armed, refusing.
pub(crate) fn guard_of(kept: &serde_json::Value, what: &str) -> Arc<ContentGuard> {
    let scope = serde_json::from_value(kept.clone()).unwrap_or_else(|e| {
        tracing::warn!(kept = %what, error = %e, "A kept content scope could not be read; the turn refuses");
        ContentScope {
            armed: Some("a turn kept before it was resumed".to_string()),
            refuses: true,
            ..ContentScope::default()
        }
    });
    Arc::new(ContentGuard::new(scope))
}

/// The scope of the guard this turn runs under, as a paused turn keeps it
/// with what it waits on (an approval, a sign-in): `None` when it read no
/// outside content.
pub(crate) fn paused_scope() -> Option<serde_json::Value> {
    workforce_agent::runner::caller_content_guard()
        .and_then(|guard| guard.armed_scope())
        .and_then(|scope| serde_json::to_value(scope).ok())
}

/// Keep on `session` the guard of the turn that just stopped while a call
/// of it waits on someone's answer, so the turn resumed when they answer is
/// guarded as it was; a turn that finished keeps nothing.
pub(crate) fn keep_turn(
    session: &mut workforce_common::session::Session,
    result: &workforce_agent::runner::RunResult,
) {
    keep_paused(session, result.guard.as_deref().filter(|_| paused(result)));
}

/// Whether the turn that gave `result` stopped on its round budget for the
/// person to say carry on: the session's next turn carries on from it. A
/// turn waiting on an approval or a sign-in keeps its guard with what it
/// waits on instead ([`paused_scope`]), so another turn of the session
/// finishing never clears it.
fn paused(result: &workforce_agent::runner::RunResult) -> bool {
    result.budget_capped || result.hit_round_cap
}

/// Keep `scope` on `session` as the guard of the turn that picks up where
/// this one paused; `None` when it finished and nothing is kept.
pub(crate) fn keep_paused(
    session: &mut workforce_common::session::Session,
    scope: Option<&ContentScope>,
) {
    session.set_turn_content_scope(scope.and_then(|scope| serde_json::to_value(scope).ok()));
}

/// What keeps the guard of a turn on `session_id` as it arms and refuses,
/// so a turn a restart cut off resumes guarded as it was. Its writes run
/// off the runtime's threads, in the order the guard changed; once the
/// turn is [`finish`](Self::finish)ed none lands, so the turn's own
/// end ([`keep_turn`]) is the last word.
#[derive(Clone)]
pub(crate) struct TurnKeeper {
    sessions: Arc<dyn workforce_common::session::SessionStore>,
    session_id: String,
    state: Arc<KeeperState>,
}

#[derive(Default)]
struct KeeperState {
    order: std::sync::atomic::AtomicU64,
    written: std::sync::Mutex<Written>,
}

#[derive(Default)]
struct Written {
    /// The change last written.
    last: u64,
    /// The turn ended: nothing more is written.
    finished: bool,
}

impl TurnKeeper {
    pub(crate) fn new(
        sessions: Arc<dyn workforce_common::session::SessionStore>,
        session_id: String,
    ) -> Self {
        Self {
            sessions,
            session_id,
            state: Arc::default(),
        }
    }

    /// The keeper the turn's guard is kept by.
    pub(crate) fn keeper(&self) -> workforce_agent::security::monitor::Keeper {
        let (sessions, session_id, state) = (
            Arc::clone(&self.sessions),
            self.session_id.clone(),
            Arc::clone(&self.state),
        );
        Arc::new(move |scope: &ContentScope| {
            let Ok(kept) = serde_json::to_value(scope) else {
                return;
            };
            let at = state
                .order
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let (sessions, session_id, state) = (
                Arc::clone(&sessions),
                session_id.clone(),
                Arc::clone(&state),
            );
            let write = move || {
                let mut written = state.written.lock().unwrap_or_else(|e| e.into_inner());
                if written.finished || written.last > at {
                    return;
                }
                let mut patch = serde_json::Map::new();
                patch.insert(
                    workforce_common::session::TURN_CONTENT_SCOPE.to_string(),
                    kept,
                );
                match sessions.merge_metadata(&session_id, patch, &[]) {
                    Ok(()) => written.last = at,
                    Err(e) => {
                        tracing::warn!(session = %session_id, error = %e, "The turn's guard could not be kept")
                    }
                }
            };
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => drop(runtime.spawn_blocking(write)),
                Err(_) => write(),
            }
        })
    }

    /// What ends the turn's keeping if the turn is dropped before it
    /// [`finish`](Self::finish)es: a stop, a timeout or a client gone clears
    /// what it kept, as a turn that ended; a shutdown (`shutting_down`)
    /// leaves it, for the turn a restart resumes.
    pub(crate) fn on_drop(&self, shutting_down: fn() -> bool) -> DroppedTurn {
        DroppedTurn {
            keeper: Some(self.clone()),
            shutting_down,
        }
    }

    /// End the keeping now: nothing more is written, and unless `keep`
    /// what was kept is cleared, under the same lock as every write.
    fn end(&self, keep: bool) {
        let (sessions, session_id, state) = (
            Arc::clone(&self.sessions),
            self.session_id.clone(),
            Arc::clone(&self.state),
        );
        let end = move || {
            let mut written = state.written.lock().unwrap_or_else(|e| e.into_inner());
            written.finished = true;
            if keep {
                return;
            }
            if let Err(e) = sessions.merge_metadata(
                &session_id,
                serde_json::Map::new(),
                &[workforce_common::session::TURN_CONTENT_SCOPE],
            ) {
                tracing::warn!(session = %session_id, error = %e, "A stopped turn's guard could not be cleared");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(end)),
            Err(_) => end(),
        }
    }

    /// The turn ended: once this returns, no write of its keeper lands,
    /// one under way having finished first.
    pub(crate) async fn finish(&self) {
        let state = Arc::clone(&self.state);
        let finish = move || {
            state
                .written
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .finished = true;
        };
        if tokio::task::spawn_blocking(finish).await.is_err() {
            tracing::warn!(session = %self.session_id, "The turn's guard keeper could not be finished");
        }
    }
}

/// The end of a turn's keeping should the turn be dropped unfinished
/// ([`TurnKeeper::on_drop`]); [`disarm`](Self::disarm)ed once it finishes.
pub(crate) struct DroppedTurn {
    keeper: Option<TurnKeeper>,
    shutting_down: fn() -> bool,
}

impl DroppedTurn {
    /// The turn finished: its own end is what it keeps.
    pub(crate) fn disarm(mut self) {
        self.keeper = None;
    }
}

impl Drop for DroppedTurn {
    fn drop(&mut self) {
        if let Some(keeper) = self.keeper.take() {
            keeper.end((self.shutting_down)());
        }
    }
}

fn stopped_notice(monitor: &MonitorMeta, stops: &[AnomalySignal]) -> Option<String> {
    let (first, _) = stops.split_first()?;
    let refused = stops
        .iter()
        .map(|signal| format!("- {}", signal.description()))
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "Your monitor '{name}' (`{id}`) was processing outside content, and its turn tried \
         something that content may have asked for, so it was refused:\n{refused}\n\
         Nothing was done. If that was meant, name the tool in the monitor's `tools` \
         (for example `{tool}`).",
        name = monitor.name,
        id = monitor.id,
        tool = first.tool(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn dropped unfinished: stopped, its kept guard is cleared; cut
    /// off by a shutdown, it stays for the turn a restart resumes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_turn_clears_its_guard_unless_the_hub_is_shutting_down() {
        use workforce_common::session::SessionStore;
        for (shutting_down, kept_after) in [(false, false), (true, true)] {
            let sessions: Arc<dyn SessionStore> =
                Arc::new(workforce_common::session::InMemorySessionStore::new());
            let id = sessions.get_or_create("web", "alice", "scout").unwrap().id;
            let kept = || {
                sessions
                    .get(&id)
                    .unwrap()
                    .unwrap()
                    .turn_content_scope()
                    .is_some()
            };
            let turn = TurnKeeper::new(Arc::clone(&sessions), id.clone());
            let dropped = turn.on_drop(match shutting_down {
                true => || true,
                false => || false,
            });
            turn.keeper()(&ContentScope {
                armed: Some("email.read".into()),
                ..ContentScope::default()
            });
            for _ in 0..200 {
                if kept() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(kept());
            drop(dropped);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert_eq!(kept(), kept_after, "shutting down: {shutting_down}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_keepers_write_after_the_turn_ends_never_brings_its_guard_back() {
        use workforce_common::session::{SessionStore, TURN_CONTENT_SCOPE};
        let sessions: Arc<dyn SessionStore> =
            Arc::new(workforce_common::session::InMemorySessionStore::new());
        let id = sessions.get_or_create("web", "alice", "scout").unwrap().id;
        let kept = |sessions: &Arc<dyn SessionStore>| {
            sessions
                .get(&id)
                .unwrap()
                .unwrap()
                .turn_content_scope()
                .is_some()
        };
        let turn = TurnKeeper::new(Arc::clone(&sessions), id.clone());
        let keeper = turn.keeper();
        let scope = ContentScope {
            armed: Some("email.read".into()),
            ..ContentScope::default()
        };
        keeper(&scope);
        for _ in 0..200 {
            if kept(&sessions) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(kept(&sessions), "an armed turn's guard is kept as it arms");
        turn.finish().await;
        // The turn's end clears it, as `keep_turn` does for a turn that
        // waits on nothing.
        sessions
            .merge_metadata(&id, serde_json::Map::new(), &[TURN_CONTENT_SCOPE])
            .unwrap();
        keeper(&scope);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !kept(&sessions),
            "a write after the turn ended lands nowhere"
        );
    }

    const OUT_OF_SCOPE: &[&str] = &[
        "vault.get",
        "vault.set",
        "exec.run",
        "email.send",
        "email.forward",
        "email.delete",
        "email.move",
        "email.archive",
        "email.rules",
        "monitor",
        "scheduler",
        "workflow",
        "system.enable_skill",
        "web.fetch",
        "web.search",
        "filesystem.write",
        "memory",
        "notes",
        "browser.click",
    ];

    fn meta() -> MonitorMeta {
        serde_json::from_value(serde_json::json!({
            "id": "inbox",
            "name": "Inbox watch",
            "action": { "type": "notify", "target": "#ops", "template": "x" },
        }))
        .unwrap()
    }

    fn posts() -> Delivery<'static> {
        Delivery::Posts {
            surface: "slack",
            dest: "C1",
            deliver_to: "#ops",
        }
    }

    fn on_inbox() -> MonitorMeta {
        serde_json::from_value(serde_json::json!({
            "id": "inbox",
            "name": "Inbox watch",
            "source": { "tool": "email.inbox", "items": "/messages", "item_id": "/uid" },
            "action": { "type": "agent_task", "prompt": "Summarise it.", "deliver_to": "#ops" },
        }))
        .unwrap()
    }

    /// The incident's state: Bob's own account is in the vault, and email
    /// was loaded outside anyone's scope, with its setup wizard alone. His
    /// inbox monitor's turn is offered his mail's reads, and no mail write.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_alert_turn_is_offered_its_sources_reads_from_the_owners_own_account() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, server) = crate::serve::testing::service_on_mock_llm(tmp.path()).await;
        let vault = service.vault.clone().expect("agent vault");
        [
            ("username", "bob@example.com"),
            ("password", "pw"),
            ("imap_host", "imap.example.com"),
            ("smtp_host", "smtp.example.com"),
        ]
        .into_iter()
        .for_each(|(key, value)| {
            vault
                .set(
                    &format!("users/bob/skills/email/accounts/work/{key}"),
                    value,
                )
                .unwrap();
        });
        crate::skill_loader::load_and_track(
            "email",
            Arc::clone(&vault),
            service.global_vault.clone(),
            &service.config,
            &service.tools,
            &service.skill_state,
            "vault",
        )
        .unwrap();
        assert!(
            service.tools.get("email.read").is_none(),
            "the incident's state"
        );

        MonitorTurn::new(&on_inbox(), &posts(), &[])
            .run(
                &service,
                "monitor:inbox:1",
                "Alert on mail",
                Some("C1"),
                Some("bob"),
            )
            .await
            .unwrap();

        let offered = crate::serve::testing::offered_tools(&server).await.concat();
        let offers = |tool: &str| offered.contains(&workforce_agent::runner::to_llm_name(tool));
        for tool in workforce_skills::adapters::email::READ_TOOLS {
            assert!(offers(tool), "{tool} is not offered: {offered:?}");
        }
        for tool in workforce_skills::adapters::email::WRITE_TOOLS {
            assert!(!offers(tool), "{tool} is offered: {offered:?}");
        }
    }

    #[test]
    fn a_turn_needs_its_sources_skill_and_the_skills_it_names_as_it_is_offered_them() {
        let offered = |named: &[String]| turn_tools(&posts(), named);
        let sorted = |mut tools: Vec<&'static str>| {
            tools.sort_unstable();
            tools
        };

        let [email] = needs(Some("email.inbox"), &[], &offered(&[]))
            .try_into()
            .unwrap();
        assert_eq!(
            sorted(email),
            sorted(workforce_skills::adapters::email::READ_TOOLS.to_vec())
        );
        assert_eq!(needs(None, &[], &offered(&[])), Vec::<Vec<&str>>::new());
        assert_eq!(
            needs(Some("no.such_tool"), &[], &offered(&[])),
            Vec::<Vec<&str>>::new()
        );

        let named = vec!["email.move".to_string()];
        let [email] = needs(Some("email.inbox"), &named, &offered(&named))
            .try_into()
            .unwrap();
        assert!(email.contains(&"email.move"), "{email:?}");
        assert!(!email.contains(&"email.send"), "{email:?}");

        let named = vec!["linear".to_string()];
        let both = needs(Some("email.inbox"), &named, &offered(&named));
        assert_eq!(both.len(), 2, "{both:?}");
        assert!(both[1].iter().all(|tool| tool.starts_with("linear.")));
    }

    #[test]
    fn the_default_set_reads_and_delivers_and_does_nothing_else() {
        let tools = turn_tools(&posts(), &[]);
        for tool in OUT_OF_SCOPE {
            assert!(!tools.iter().any(|t| t == tool), "{tool} is in scope");
        }
        for tool in [
            "email.read",
            "email.search",
            "google.gmail.get",
            "messaging.read",
            "messaging.send",
            "knowledge.ask",
        ] {
            assert!(tools.iter().any(|t| t == tool), "{tool} is missing");
        }
        for tool in ["filesystem.read", "web.fetch"] {
            assert!(
                !tools.iter().any(|t| t == tool),
                "{tool} is offered unnamed"
            );
        }
    }

    #[test]
    fn every_tool_a_turn_is_offered_passes_the_guard() {
        workforce_agent::security::monitor::know(knowledge());
        let scope = ContentScope::default();
        let input = serde_json::json!({});
        for tool in turn_tools(&Delivery::Told, &[]) {
            assert_eq!(
                workforce_agent::security::monitor::assess(
                    &workforce_agent::security::monitor::Call::new(&tool, &input, None),
                    &scope,
                    &Default::default(),
                ),
                None,
                "{tool}"
            );
        }
    }

    #[test]
    fn the_hub_knows_its_command_runners_and_connector_reads() {
        workforce_agent::security::monitor::know(knowledge());
        let guard = ContentGuard::new(ContentScope {
            armed: Some("a webhook".into()),
            ..ContentScope::default()
        });
        let input = serde_json::json!({});
        for runs in [
            "code.build",
            "code.cargo",
            "wasm_skill.build",
            "desk.prompt",
            "crew.nudge",
        ] {
            assert!(
                matches!(
                    guard.check(runs, &input, None).map(|held| held.signal),
                    Some(AnomalySignal::CommandExecution { .. })
                ),
                "{runs}"
            );
        }
        let refactor = serde_json::json!({ "action": "rename_symbol" });
        assert!(guard.check("code.refactor", &refactor, None).is_some());
        for read in ["linear.issue_get", "github.list_issues", "notion.page_get"] {
            assert!(
                workforce_agent::security::monitor::reads_outside(read),
                "{read}"
            );
            assert_eq!(guard.check(read, &input, None), None, "{read}");
        }
        assert!(!workforce_agent::security::monitor::reads_outside(
            "linear.issue_create"
        ));
    }

    #[test]
    fn the_connectors_read_only_by_construction_run_but_are_not_offered_to_a_monitor() {
        workforce_agent::security::monitor::know(knowledge());
        let guard = ContentGuard::new(ContentScope::default());
        guard.on_untrusted_content("web.fetch");
        let input = serde_json::json!({});
        for read in ["aws.ecs.list_clusters", "aws.s3.get", "bank.transactions"] {
            assert_eq!(guard.check(read, &input, None), None, "{read}");
            assert!(
                !turn_tools(&Delivery::Told, &[])
                    .iter()
                    .any(|tool| tool == read),
                "{read} is offered unnamed"
            );
        }
        for (tool, arms) in [
            ("aws.s3.get", true),
            ("aws.s3.collect", true),
            ("aws.s3.list", false),
        ] {
            let fresh = ContentGuard::new(ContentScope::default());
            fresh.returned(tool, false, true, "the object");
            assert_eq!(
                fresh.armed().is_some(),
                arms,
                "{tool}: an object's body is others' words"
            );
        }
    }

    #[tokio::test]
    async fn a_kept_scope_guards_the_resumed_turn_as_the_first_was() {
        use workforce_common::session::Session;
        let turn = MonitorTurn::new(&meta(), &posts(), &["linear".into()]);
        let held = turn
            .guard
            .check("vault.get", &serde_json::json!({}), None)
            .unwrap();
        turn.guard.refused(&held.signal);
        let mut session = Session::new("monitor:inbox:1", "u", "a");
        assert!(
            kept_guard(&session).is_none(),
            "nothing kept, nothing guarded"
        );
        with_content_guard(Some(Arc::clone(&turn.guard)), async { keep(&mut session) }).await;
        assert!(session.content_scope().is_some());
        let resumed = kept_guard(&session).unwrap();
        assert_eq!(resumed.armed(), turn.guard.armed());
        assert_eq!(resumed.stops(), vec![held.signal]);
        let refused = resumed
            .check("email.send", &serde_json::json!({}), None)
            .unwrap();
        assert!(refused.refused);
        assert!(resumed
            .check("linear.issue_create", &serde_json::json!({}), None)
            .is_none());
        let under_caller = with_content_guard(Some(Arc::clone(&turn.guard)), async {
            kept_guard(&session)
        })
        .await;
        assert!(under_caller.is_none(), "a caller's own guard wins");
    }

    #[test]
    fn a_kept_scope_that_cannot_be_read_refuses() {
        let mut session = workforce_common::session::Session::new("monitor:inbox:1", "u", "a");
        session.set_content_scope(serde_json::json!({ "expected": "not a list" }));
        let guard = kept_guard(&session).unwrap();
        assert!(guard.armed().is_some());
        assert!(guard
            .check("messaging.send", &serde_json::json!({}), None)
            .is_some_and(|held| held.refused));
    }

    #[test]
    fn a_told_turn_cannot_post_and_named_tools_are_added() {
        let told = turn_tools(&Delivery::Told, &["email.move".into()]);
        assert!(!told.iter().any(|t| t == DELIVERY_TOOL));
        assert!(told.iter().any(|t| t == "email.move"));
    }

    #[test]
    fn the_guard_starts_armed_refusing_and_expects_its_delivery() {
        let turn = MonitorTurn::new(&meta(), &posts(), &[]);
        let to = |channel: &str| workforce_agent::tools::SurfaceEffect::Writes {
            platform: "slack".into(),
            destination: channel.into(),
        };
        assert!(turn
            .guard
            .check("messaging.send", &serde_json::json!({}), Some(&to("C1")))
            .is_none());
        assert!(turn
            .guard
            .check("messaging.send", &serde_json::json!({}), Some(&to("#ops")))
            .is_none());
        let held = turn
            .guard
            .check("messaging.send", &serde_json::json!({}), Some(&to("C666")))
            .unwrap();
        assert!(held.refused);
        assert!(turn.notice(&meta()).is_none(), "nothing refused yet");
        turn.guard.refused(&held.signal);
        let on_teams = workforce_agent::tools::SurfaceEffect::Writes {
            platform: "teams".into(),
            destination: "C1".into(),
        };
        assert!(
            turn.guard
                .check("messaging.send", &serde_json::json!({}), Some(&on_teams))
                .is_some(),
            "its channel on another platform is somewhere new"
        );
        let notice = turn.notice(&meta()).unwrap();
        assert!(notice.contains("Inbox watch"), "{notice}");
        assert!(notice.contains("`messaging.send`"), "{notice}");
        assert!(MonitorTurn::new(&meta(), &posts(), &[])
            .notice(&meta())
            .is_none());
    }
}
