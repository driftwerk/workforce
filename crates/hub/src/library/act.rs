//! A person's click on an app's action: each call it binds runs as them in
//! the app's agent, through every gate an agent's call faces. When the
//! action is in the version of the app they were shown, as published, the
//! click is the go-ahead for exactly those calls; an action in a draft, or
//! in a version since replaced, is asked as an agent's would be, in Needs
//! you. What ran can be put back for ten minutes, on any replica.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;
use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget, DESK_CHANNEL};

use super::app::{self, Action, Bound};
use super::ops::{self, Refusal};
use super::refresh::{admits, gone};
use super::{ActionLog, Call, Entry, Kind, LibraryStore};
use crate::agent_registry::AgentRegistry;
use crate::monitor::{Clicked, GovernedInvoker, ToolCall};

/// How long a click can be undone.
pub const UNDO_FOR: TimeDelta = TimeDelta::minutes(10);
/// Who an app's calls are recorded as, and what their tools are told they
/// descend from.
pub const ACTOR: &str = "library-app";
const NOT_AN_APP: &str = "There's no such app in the Library that you can see.";
const NOTHING_TO_UNDO: &str =
    "There's nothing to undo: it was undone already, or the ten minutes to undo it have passed.";

/// How one call came out.
#[derive(Debug, Clone, PartialEq)]
pub enum Ran {
    Done(Value),
    Asked,
}

/// What runs an app's calls in its agent: the hub's agents, or a test's.
#[async_trait]
pub trait Actor: Send + Sync {
    /// Runs `call` as `person` in `agent`; `go_ahead` when their click is
    /// the go-ahead for it.
    async fn run(
        &self,
        agent: &str,
        person: &str,
        call: &Call,
        go_ahead: bool,
    ) -> Result<Ran, String>;
}

/// This hub's agents, each running the actions of the apps made with it.
pub struct HubActor(pub Arc<AgentRegistry>);

static ACTOR_OF_HUB: OnceLock<Arc<dyn Actor>> = OnceLock::new();

/// This hub's actor, once its agents are up.
pub fn actor() -> Option<Arc<dyn Actor>> {
    ACTOR_OF_HUB.get().cloned()
}

/// Runs this hub's apps' actions with `agents` from now on.
pub(super) fn install(agents: Arc<AgentRegistry>) {
    ACTOR_OF_HUB.get_or_init(|| Arc::new(HubActor(agents)));
}

/// Runs `fut` answering to `person`'s conversation with the agent, nobody
/// there: what a click asks of them is asked durably, and resumed there once
/// they answer.
pub(super) async fn in_their_dm<F: std::future::Future>(person: &str, fut: F) -> F::Output {
    let dm = DeskScope {
        target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false),
        owner: person.to_string(),
        attended: false,
        relayed: false,
        relayed_by: None,
    };
    workforce_agent::runner::CURRENT_SESSION_KEY
        .scope(
            DESK_CHANNEL.to_string(),
            workforce_agent::runner::CURRENT_CHANNEL_ID.scope(
                DESK_CHANNEL.to_string(),
                workforce_agent::runner::with_desk(Some(dm), fut),
            ),
        )
        .await
}

#[async_trait]
impl Actor for HubActor {
    async fn run(
        &self,
        agent: &str,
        person: &str,
        call: &Call,
        go_ahead: bool,
    ) -> Result<Ran, String> {
        let service = self.0.get(agent).ok_or_else(|| gone(agent))?;
        if service.suspended(person).is_some() || !admits(&service, person) {
            return Err(format!(
                "You may no longer use the agent this app runs as ({agent})."
            ));
        }
        let tool = call.tool.as_str();
        app::actionable(&service.tools, tool)?;
        let router = service.approval_router.read().clone();
        let invoker = GovernedInvoker::for_service(Arc::clone(&service)).from_origin(ACTOR);
        invoker.resolve_for(tool, Some(person), ACTOR).await?;
        let clicked = invoker.run_clicked(
            ToolCall {
                owner: Some(person),
                actor: ACTOR,
                tool,
                input: call.args.clone(),
            },
            go_ahead,
            router.as_deref(),
        );
        let asked = async {
            match clicked.await {
                Ok(Clicked::Ran(answer)) => Ok(Ran::Done(answer)),
                Ok(Clicked::Asked {
                    request_id,
                    approvers,
                }) => {
                    crate::approvals::slack::deliver_routed(
                        &service,
                        vec![crate::approvals::slack::RoutedRequest {
                            request_id,
                            approver_user_ids: approvers,
                            detail: call.args.to_string(),
                        }],
                    )
                    .await;
                    Ok(Ran::Asked)
                }
                Err(e) => Err(format!("{tool} said: {}", e.message())),
            }
        };
        in_their_dm(person, asked).await
    }
}

/// A click: the version of the app shown, the action, and the rows or form
/// it binds.
#[derive(Debug, Clone, Deserialize)]
pub struct Click {
    pub version: i32,
    pub action: String,
    #[serde(default)]
    pub rows: Vec<Map<String, Value>>,
    #[serde(default)]
    pub form: Map<String, Value>,
}

/// One call to make, and the values bound into it, which its undo binds too.
struct Planned<'a> {
    call: Call,
    bound: Bound<'a>,
}

fn planned<'a>(
    action: &Action,
    rows: &'a [Map<String, Value>],
    form: &'a Map<String, Value>,
) -> Result<Vec<Planned<'a>>, String> {
    app::rows_for(action, rows)?
        .into_iter()
        .map(|row| {
            let bound = Bound {
                row,
                form: Some(form),
                result: None,
            };
            Ok(Planned {
                call: Call {
                    tool: action.tool.clone(),
                    args: app::fill(&action.args, &bound)?,
                },
                bound,
            })
        })
        .collect()
}

/// The app `id` as `person` may click it.
async fn clickable(store: &dyn LibraryStore, person: &str, id: Uuid) -> Result<Entry, Refusal> {
    store
        .entry(id)
        .await
        .map_err(|e| Refusal::Broken(super::feed::library_unread(&e)))?
        .filter(|e| e.kind == Kind::App && e.readable_by(person))
        .ok_or_else(|| Refusal::Missing(NOT_AN_APP.into()))
}

/// The feeds app `id` shows now, due again at once, so what a click changed
/// shows.
async fn refreshed(store: &dyn LibraryStore, id: Uuid) {
    let feeds = match store.live(&[id]).await {
        Ok(found) => found
            .iter()
            .flat_map(|(entry, spec)| ops::reads(entry.kind, spec))
            .collect::<Vec<_>>(),
        Err(e) => {
            tracing::warn!(target: "library", error = %format!("{e:#}"), app = %id, "an app's feeds couldn't be read after a click");
            return;
        }
    };
    if let Err(e) = store.due_now(&feeds, Utc::now()).await {
        tracing::warn!(target: "library", error = %format!("{e:#}"), app = %id, "an app's feeds couldn't be refreshed after a click");
    }
}

/// How many of `n` calls ran (each `done_is`), were asked, or failed,
/// said in plain words.
fn said(done_is: &str, n: usize, done: usize, asked: usize, failed: &[String]) -> String {
    let done_said = match (done, n) {
        (0, _) => None,
        (1, 1) => Some(format!("{done_is}.")),
        (d, n) if d == n => Some(format!("{done_is} for all {n}.")),
        (d, n) => Some(format!("{done_is} for {d} of {n}.")),
    };
    let asked_said = match asked {
        0 => None,
        1 if n == 1 => Some("It needs a go-ahead first, so it waits in Needs you.".to_string()),
        a => Some(format!(
            "{a} need a go-ahead first, so they wait in Needs you."
        )),
    };
    let failed_said = match failed {
        [] => None,
        [only] if n == 1 => Some(format!("It couldn\u{2019}t be done: {only}")),
        [first, ..] => Some(format!(
            "{} couldn\u{2019}t be done; the first said: {first}",
            failed.len()
        )),
    };
    [done_said, asked_said, failed_said]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `person` clicks `click` on app `id`: each call it binds runs as them,
/// and what ran is kept to be undone when the action can be.
pub async fn act(
    store: &dyn LibraryStore,
    actor: &dyn Actor,
    person: &str,
    id: Uuid,
    click: &Click,
) -> Result<Value, Refusal> {
    let entry = clickable(store, person, id).await?;
    if entry.shown_version(person, click.version) != click.version {
        return Err(Refusal::Invalid(format!(
            "\u{201c}{}\u{201d} has changed since you opened it; open it again.",
            entry.name
        )));
    }
    let version = store
        .version(id, click.version)
        .await
        .map_err(|e| Refusal::Broken(super::feed::library_unread(&e)))?
        .ok_or_else(|| {
            Refusal::Invalid(format!(
                "\u{201c}{}\u{201d} has no version {}; open it again.",
                entry.name, click.version
            ))
        })?;
    let spec = app::validate(&version.spec).map_err(|e| {
        Refusal::Invalid(format!(
            "That version of \u{201c}{}\u{201d} can\u{2019}t run: {e}.",
            entry.name
        ))
    })?;
    let action = spec.action(&click.action).ok_or_else(|| {
        Refusal::Invalid(format!(
            "\u{201c}{}\u{201d} has no action called \u{201c}{}\u{201d}.",
            entry.name, click.action
        ))
    })?;
    let plan = planned(action, &click.rows, &click.form).map_err(Refusal::Invalid)?;
    let go_ahead = entry.published == Some(click.version);
    let mut outcomes = Vec::with_capacity(plan.len());
    for step in &plan {
        outcomes.push(actor.run(&entry.agent, person, &step.call, go_ahead).await);
    }
    let n = plan.len();
    let (calls, undo, failed) = plan.iter().zip(&outcomes).fold(
        (Vec::new(), Vec::new(), Vec::new()),
        |(mut calls, mut undo, mut failed), (step, outcome)| {
            match outcome {
                Ok(Ran::Done(answer)) => {
                    calls.push(step.call.clone());
                    let bound = Bound {
                        result: Some(answer),
                        ..step.bound
                    };
                    match action.undo.as_ref().map(|u| {
                        app::fill(&u.args, &bound).map(|args| Call {
                            tool: u.tool.clone(),
                            args,
                        })
                    }) {
                        Some(Ok(call)) => undo.push(call),
                        Some(Err(e)) => {
                            failed.push(format!("it ran, but it can\u{2019}t be undone: {e}"))
                        }
                        None => {}
                    }
                }
                Ok(Ran::Asked) => {}
                Err(e) => failed.push(e.clone()),
            }
            (calls, undo, failed)
        },
    );
    let asked = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(Ran::Asked)))
        .count();
    let done = calls.len();
    let log = (done > 0).then(|| ActionLog {
        id: Uuid::new_v4(),
        owner: person.to_string(),
        app: id,
        version: click.version,
        action: action.name.clone(),
        agent: entry.agent.clone(),
        calls,
        undo,
        done_at: Utc::now(),
    });
    if let Some(log) = &log {
        store
            .log_action(log)
            .await
            .map_err(|e| Refusal::Broken(super::feed::library_unread(&e)))?;
        refreshed(store, id).await;
    }
    Ok(json!({
        "said": said(&format!("\u{201c}{}\u{201d} is done", action.label), n, done, asked, &failed),
        "done": done,
        "asked": asked,
        "failed": failed,
        "undo": log.filter(|l| !l.undo.is_empty()).map(|l| l.id),
    }))
}

/// `person` undoes their click `id`: each call that puts back what it did
/// runs as theirs did, and those that fail can be tried again.
pub async fn undo(
    store: &dyn LibraryStore,
    actor: &dyn Actor,
    person: &str,
    id: Uuid,
) -> Result<Value, Refusal> {
    let at = Utc::now();
    let log = store
        .claim_undo(person, id, at - UNDO_FOR, at)
        .await
        .map_err(|e| Refusal::Broken(super::feed::library_unread(&e)))?
        .ok_or_else(|| Refusal::Missing(NOTHING_TO_UNDO.into()))?;
    let go_ahead = store
        .entry(log.app)
        .await
        .map_err(|e| Refusal::Broken(super::feed::library_unread(&e)))?
        .is_some_and(|app| app.published == Some(log.version));
    let mut left = Vec::new();
    let mut failed = Vec::new();
    let mut asked = 0;
    for call in &log.undo {
        match actor.run(&log.agent, person, call, go_ahead).await {
            Ok(Ran::Done(_)) => {}
            Ok(Ran::Asked) => asked += 1,
            Err(e) => {
                left.push(call.clone());
                failed.push(e);
            }
        }
    }
    store
        .undo_left(log.id, &left)
        .await
        .map_err(|e| Refusal::Broken(super::feed::library_unread(&e)))?;
    refreshed(store, log.app).await;
    let n = log.undo.len();
    let again = (!left.is_empty()).then_some("Undo again to try the rest.");
    let words: Vec<String> = std::iter::once(said(
        "It\u{2019}s undone",
        n,
        n - left.len() - asked,
        asked,
        &failed,
    ))
    .chain(again.map(str::to_string))
    .filter(|s| !s.is_empty())
    .collect();
    Ok(json!({
        "said": words.join(" "),
        "failed": failed,
        "undo": (!left.is_empty()).then_some(log.id),
    }))
}
