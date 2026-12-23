//! An automated run's agent step under the content guard, end to end on a
//! scripted model: it reads outside content, then calls a tool the guard
//! holds.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Value};
use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_common::channels::{SurfaceKey, SurfaceRegistry};
use workforce_common::settings::ToolLoadingMode;
use workforce_core::access::Visibility;
use workforce_orchestrator::workflow::definition::WorkflowDefinition;
use workforce_orchestrator::workflow::engine::WorkflowExecutor;
use workforce_orchestrator::workflow::instance::{
    InstanceStatus, TriggerInfo, TriggerSource, WorkflowInstance,
};

use super::testing::RecordingSurface;
use super::{OwnedDefinition, WorkflowRuntime};
use crate::mcp_turn::testing::Routes;
use crate::serve::testing::service_on_mock_llm_with;

const RUN_CHANNEL: &str = "CRUN000001";

/// What the step writes in place of the work it never did: it still passes
/// the `not_empty` check.
const WROTE: &str = "OUTPUTS:\nbooking: not made yet\nEND_OUTPUTS";

/// Answers each call with `output`, keeping what it was called with.
struct Fake {
    name: &'static str,
    output: Value,
    calls: Mutex<Vec<Value>>,
}

impl Fake {
    fn new(name: &'static str, output: Value) -> Arc<Self> {
        Arc::new(Self {
            name,
            output,
            calls: Mutex::default(),
        })
    }

    /// The actions it was called to do.
    fn actions(&self) -> Vec<String> {
        self.calls
            .lock()
            .iter()
            .map(|input| input["action"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

#[async_trait::async_trait]
impl Tool for Fake {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "fake"
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }
    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        self.calls.lock().push(input);
        Ok(ToolResult::success(self.output.clone(), 0))
    }
}

/// A streamed chat completion of `delta`, ending on `finish`.
fn streamed(delta: Value, finish: &str) -> String {
    let chunk = |choice: Value, usage: Value| {
        let body = json!({
            "id": "c1", "object": "chat.completion.chunk", "model": "mock",
            "choices": [choice], "usage": usage,
        });
        format!("data: {body}\n\n")
    };
    [
        chunk(
            json!({ "index": 0, "delta": delta, "finish_reason": null }),
            Value::Null,
        ),
        chunk(
            json!({ "index": 0, "delta": {}, "finish_reason": finish }),
            json!({ "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }),
        ),
        "data: [DONE]\n\n".to_string(),
    ]
    .concat()
}

/// Has the model answer its rounds with `calls`, one each, then [`WROTE`].
async fn script(server: &wiremock::MockServer, calls: &[(&str, Value)]) {
    use wiremock::matchers::{body_partial_json, method, path};
    let rounds = calls.iter().enumerate().map(|(i, (tool, input))| {
        streamed(
            json!({ "role": "assistant", "tool_calls": [{
                "index": 0, "id": format!("call_{i}"), "type": "function",
                "function": { "name": tool, "arguments": input.to_string() },
            }]}),
            "tool_calls",
        )
    });
    let wrote = streamed(json!({ "role": "assistant", "content": WROTE }), "stop");
    for (round, body) in rounds.chain([wrote]).enumerate() {
        let mock = wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(json!({ "stream": true })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .with_priority(round as u8 + 1);
        match round < calls.len() {
            true => mock.up_to_n_times(1).mount(server).await,
            false => mock.mount(server).await,
        }
    }
}

struct Ran {
    run: WorkflowInstance,
    /// What was asked of the `workflow` tool.
    asked: Vec<String>,
    /// Everything the run posted to its channel.
    posted: String,
}

/// Run a one-step workflow whose agent asks first and makes `calls`, with
/// its approvals routed by `routes` when given.
async fn ran(calls: &[(&str, Value)], routes: Option<Arc<Routes>>) -> Ran {
    let dir = tempfile::tempdir().unwrap();
    let (service, server) = service_on_mock_llm_with(dir.path(), |config| {
        config.tools.loading.mode = ToolLoadingMode::Off;
    })
    .await;
    crate::sentinel_asks::asks_first(&service);
    script(&server, calls).await;
    let mail =
        wrap_external_content("Two nights from Friday, please", "a guest's email").wrapped_content;
    service
        .tools
        .register(Fake::new("email.read", json!({ "body": mail })));
    let workflow = Fake::new("workflow", json!({ "instance_id": "run-2" }));
    service
        .tools
        .register(Arc::clone(&workflow) as Arc<dyn Tool>);
    if let Some(routes) = routes {
        service.set_approval_router(routes);
    }

    let telemetry = Arc::clone(&service.telemetry_store);
    let runtime = Arc::new(WorkflowRuntime::new(
        service,
        telemetry,
        dir.path().join("workflows"),
    ));
    let surface = Arc::new(RecordingSurface::default());
    let mut surfaces = SurfaceRegistry::new();
    surfaces.register(SurfaceKey::workspace("slack", "W1"), surface.clone());
    runtime.set_surface_registry(Arc::new(tokio::sync::RwLock::new(surfaces)));

    let def = WorkflowDefinition::from_toml(
        "[workflow]\nid = \"bookings\"\nname = \"Bookings\"\n\
         failure_report = \"No booking at {{ step }}: {{ error }}\"\n\n\
         [[step]]\nid = \"book\"\nname = \"Book\"\ntask = \"Book the room.\"\n\
         outputs = [{ name = \"booking\", validate = \"not_empty\" }]\nexit = true\n",
    )
    .unwrap();
    let trigger = TriggerInfo {
        source: TriggerSource::Api,
        payload: json!({}),
    };
    let instance = WorkflowExecutor::start(&def, trigger, None).unwrap();
    runtime.save_instance(&instance).unwrap();
    runtime.definitions.write().await.insert(
        "bookings".into(),
        OwnedDefinition {
            def,
            owner: None,
            visibility: Visibility::Global,
            last_editor: None,
            run_as: None,
            content_hash: None,
        },
    );
    tokio::time::timeout(
        Duration::from_secs(60),
        runtime.execute_loop(
            &instance.id,
            Some(RUN_CHANNEL.into()),
            Some("T1".into()),
            None,
        ),
    )
    .await
    .expect("nothing waits on a person")
    .unwrap();

    Ran {
        run: runtime.load_instance(&instance.id).unwrap(),
        asked: workflow.actions(),
        posted: surface
            .posted_to(RUN_CHANNEL)
            .await
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn read() -> (&'static str, Value) {
    ("email_read", json!({ "uid": 7 }))
}

fn start() -> (&'static str, Value) {
    (
        "workflow",
        json!({ "action": "start", "workflow_id": "reserve" }),
    )
}

/// What the guard says of [`start`] in a turn that read [`read`].
const WHY: &str = "`workflow` start would change standing automation. \
                   This turn read outside content (from email.read)";

fn failed_on_the_refusal(ran: &Ran) {
    assert_eq!(ran.run.status, InstanceStatus::Failed);
    let reason = ran.run.variables["_failure_reason"].as_str().unwrap();
    assert!(reason.contains(WHY), "{reason}");
    assert!(reason.contains("To fix it"), "{reason}");
    let step = ran.run.step_history.last().expect("the attempt is kept");
    assert!(step.failed);
    assert!(step.agent_response.contains(WHY));
    assert!(step.agent_response.contains(WROTE), "what it wrote is kept");
    assert!(ran.posted.contains("No booking at book:"));
    assert!(ran.posted.contains(WHY), "{}", ran.posted);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_whose_call_the_guard_refused_fails_whatever_it_then_wrote() {
    let ran = ran(&[read(), start()], None).await;
    assert!(ran.asked.is_empty(), "refused");
    failed_on_the_refusal(&ran);
    assert_eq!(
        super::read_outside(&ran.run.variables),
        Some("email.read"),
        "the step run again is guarded from its start"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn another_call_that_ran_after_the_refused_one_does_not_clear_it() {
    let status = ("workflow", json!({ "action": "status" }));
    let ran = ran(&[read(), start(), status], None).await;
    assert_eq!(ran.asked, ["status"]);
    failed_on_the_refusal(&ran);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_the_guard_refused_nothing_of_completes() {
    let status = ("workflow", json!({ "action": "status" }));
    for calls in [vec![start()], vec![read(), status]] {
        let ran = ran(&calls, None).await;
        assert_eq!(ran.asked.len(), 1);
        assert_ne!(ran.run.status, InstanceStatus::Failed, "{}", ran.posted);
        assert!(ran.run.is_terminal());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_put_to_someone_who_can_approve_it_does_not_fail_the_step() {
    let routes = Arc::new(Routes::default());
    let ran = ran(&[read(), start()], Some(Arc::clone(&routes))).await;
    assert!(ran.asked.is_empty(), "it waits on its approver");
    assert_eq!(routes.0.lock().len(), 1);
    assert_ne!(ran.run.status, InstanceStatus::Failed, "{}", ran.posted);
}

#[test]
fn many_refusals_are_named_once_each_and_the_first_few() {
    use workforce_agent::security::monitor::{AnomalySignal, ContentScope};
    let to = |n: usize| AnomalySignal::Exfiltration {
        tool: "email.send".into(),
        to: format!("email p{n}@a.example"),
    };
    let scope = ContentScope {
        armed: Some("web.fetch".into()),
        stops: [0, 0].into_iter().chain(1..7).map(to).collect(),
        ..ContentScope::default()
    };
    let reason = super::guard_refusal(&scope).unwrap();
    assert_eq!(reason.matches("p0@a.example").count(), 1);
    assert!(
        reason.contains("p4@a.example") && !reason.contains("p5@"),
        "{reason}"
    );
    assert!(
        reason.contains("; and 2 more. This turn read outside content (from web.fetch)"),
        "{reason}"
    );
    assert_eq!(super::guard_refusal(&ContentScope::default()), None);
}
