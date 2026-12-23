//! Only a person's own message runs one of the hub's commands: whatever
//! else starts a turn is refused, says so, and keeps what the command
//! carried to itself.

use super::testing::service_on_mock_llm;
use super::*;
use crate::environments;
use crate::secret_cache::{testing::GlobalCache, InMemorySecretCache};
use std::sync::Arc;
use workforce_common::secret_marker::{MarkerId, SecretCache};
use workforce_orchestrator::workflow_store::EditContext;

/// A value no credential pattern knows, so only the refusal keeps it out.
const VALUE: &str = "plainwordsnopatternknows";

/// Each command a person changes something with, by its name.
fn changing() -> [(&'static str, String); 3] {
    [
        ("secret", format!("cmd: secret bank_key {VALUE}")),
        ("env", "cmd: env create work".to_string()),
        ("asks", "cmd: asks on".to_string()),
    ]
}

/// An agent on a mock model with environments on, where each command of
/// [`changing`] would take.
async fn agent(data: &std::path::Path) -> (Arc<AgentService>, wiremock::MockServer) {
    let (service, llm) = service_on_mock_llm(data).await;
    let edit = EditContext::new("command", Some("admin"));
    environments::update(&service, edit, |mut envs| {
        envs.enabled = Some(true);
        Ok(envs)
    })
    .await
    .unwrap();
    (service, llm)
}

fn has_environment(service: &AgentService, name: &str) -> bool {
    let snapshot = service.resolved.snapshot();
    snapshot.environments.defs.contains_key(name)
}

/// `why` names the command alone, and nothing of it ran or was passed on.
async fn assert_refused(
    route: &str,
    name: &str,
    why: &str,
    service: &AgentService,
    llm: &wiremock::MockServer,
) {
    assert!(
        why.contains(&format!("Not run: `cmd: {name}` is a command")),
        "{route}, {name}: {why}"
    );
    assert!(!why.contains(VALUE), "{route}, {name}: {why}");
    assert!(!has_environment(service, "work"), "{route}, {name}");
    let asked = llm.received_requests().await.unwrap();
    assert!(
        asked.iter().all(|request| {
            let body = String::from_utf8_lossy(&request.body);
            !body.contains(VALUE) && !body.contains("cmd: env create")
        }),
        "{route}, {name}: the model was sent it"
    );
    let mut kept = ["alice", "scheduler", "heartbeat", "monitor", "games"]
        .iter()
        .flat_map(|owner| service.sessions.list_for_owner(owner, 100).unwrap())
        .flat_map(|session| session.messages);
    assert!(
        kept.all(|m| !m.content.contains(VALUE)),
        "{route}, {name}: a conversation kept it"
    );
}

/// A streamed turn of `user` saying `said` on `channel`: its answer.
async fn streamed(
    service: &Arc<AgentService>,
    channel: &str,
    user: &str,
    said: &str,
) -> eyre::Result<String> {
    let MessageProgress {
        mut progress_rx,
        handle,
        ..
    } = service
        .process_message_with_progress(
            channel, user, None, said, None, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None, None, None, None, None,
        )
        .await?;
    while progress_rx.recv().await.is_some() {}
    Ok(handle.await??.response)
}

/// A turn of `user` saying `said` on `channel`: its answer.
async fn asked(service: &Arc<AgentService>, channel: &str, user: &str, said: &str) -> String {
    service
        .process_message(
            channel, user, said, None, None, None, None, None, None, None, None, None, None,
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_job_runs_no_command_and_its_record_says_so() {
    use crate::scheduler::{JobPayload, Schedule, Scheduler};
    let tmp = tempfile::tempdir().unwrap();
    let (service, llm) = agent(tmp.path()).await;
    let sched = Scheduler::new(Arc::clone(&service));
    for (name, message) in changing() {
        let payload = JobPayload::AgentTurn {
            message,
            channel: None,
            channel_id: None,
            thread_id: None,
            model: None,
            user_id: None,
            max_rounds: None,
            agent_owns_delivery: false,
            tools: None,
        };
        let every_day = Schedule::Every {
            every_secs: 86_400,
            anchor: None,
        };
        let id = sched
            .add_job_owned(name, None, every_day, payload, Some("alice".into()), None)
            .await
            .unwrap();
        let record = sched.run_job_now(&id).await.unwrap();
        assert!(!record.success, "{record:?}");
        assert_refused("job", name, &record.output, &service, &llm).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_heartbeat_runs_no_command() {
    let tmp = tempfile::tempdir().unwrap();
    let (service, llm) = agent(tmp.path()).await;
    let (runner, _wake) = crate::heartbeat::HeartbeatRunner::new(
        Default::default(),
        Arc::clone(&service),
        &service.workspace,
        chrono_tz::UTC,
    );
    for (name, prompt) in changing() {
        let outcome = runner.turn("heartbeat:1", &prompt, None, None).await;
        let why = outcome.unwrap().into_reply();
        assert_refused("heartbeat", name, &why, &service, &llm).await;
    }
}

/// The gate on a monitor's turn, given a bare command: a real monitor's
/// task always follows the hub's own opening words, so it never is one.
#[tokio::test(flavor = "multi_thread")]
async fn a_monitor_runs_no_command() {
    use crate::monitor::scope::{Delivery, MonitorTurn};
    let tmp = tempfile::tempdir().unwrap();
    let (service, llm) = agent(tmp.path()).await;
    let monitor = serde_json::from_value(serde_json::json!({
        "id": "inbox",
        "name": "Inbox watch",
        "source": { "tool": "email.inbox", "items": "/messages", "item_id": "/uid" },
        "action": { "type": "agent_task", "prompt": "Summarise it.", "deliver_to": "#ops" },
    }))
    .unwrap();
    for (name, task) in changing() {
        let why = MonitorTurn::new(&monitor, &Delivery::Told, &[])
            .run(&service, "monitor:inbox:1", &task, None, Some("alice"))
            .await
            .unwrap()
            .into_reply();
        assert_refused("monitor", name, &why, &service, &llm).await;
    }
}

/// Work an automation set going, entering as the person themself, and the
/// turns of games.
#[tokio::test(flavor = "multi_thread")]
async fn work_descending_from_automation_runs_no_command_whoever_it_enters_as() {
    use crate::hub_core::origins::descending_from;
    let tmp = tempfile::tempdir().unwrap();
    let (service, llm) = agent(tmp.path()).await;
    let from = |origin: &str| Some(origin.to_string());
    for (name, said) in changing() {
        let turn = asked(&service, "desk:boss", "alice", &said);
        let why = descending_from(from("wake"), Box::pin(turn)).await;
        assert_refused("wake", name, &why, &service, &llm).await;

        let turn = streamed(&service, "desk:boss", "alice", &said);
        let why = descending_from(from("wake"), Box::pin(turn)).await;
        let why = why.unwrap_err().to_string();
        assert_refused("streamed wake", name, &why, &service, &llm).await;

        let why = asked(&service, "games", "games", &said).await;
        assert_refused("game", name, &why, &service, &llm).await;
    }
}

/// What reads as no command is a turn like any other.
#[tokio::test(flavor = "multi_thread")]
async fn automated_work_that_is_no_command_reaches_the_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let (service, _llm) = agent(tmp.path()).await;
    for said in ["Summarise the env changes", "/stauts", "/tmp/report.md"] {
        let answer = asked(&service, "scheduler:j1:1", "scheduler", said).await;
        assert!(answer.contains("done"), "{said}: {answer}");
    }
}

/// The person's own commands run, on both ways into a turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_own_command_runs() {
    let cache: Arc<dyn SecretCache> = Arc::new(InMemorySecretCache::with_defaults());
    let _cache = GlobalCache::install(Arc::clone(&cache));
    let tmp = tempfile::tempdir().unwrap();
    let (service, _llm) = agent(tmp.path()).await;
    let bank_key = MarkerId::named("bank_key").unwrap();
    let secret = format!("cmd: secret bank_key {VALUE}");

    let answer = asked(&service, "slack:w1:C1:1", "alice", &secret).await;
    assert!(answer.contains("Stored secret `bank_key`"), "{answer}");
    assert!(cache.lookup("slack:w1:C1:1", &bank_key).is_some());
    let answer = streamed(&service, "desk", "alice", &secret).await.unwrap();
    assert!(answer.contains("Stored secret `bank_key`"), "{answer}");
    assert!(cache.lookup("desk", &bank_key).is_some());

    asked(&service, "slack:w1:C1:1", "alice", "cmd: env create work").await;
    assert!(has_environment(&service, "work"));
    streamed(&service, "desk", "alice", "/env create home")
        .await
        .unwrap();
    assert!(has_environment(&service, "home"));

    let answer = asked(&service, "desk", "alice", "cmd: asks").await;
    assert!(answer.starts_with("It acts on its own."), "{answer}");
}
