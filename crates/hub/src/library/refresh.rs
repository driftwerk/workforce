//! Refreshing feeds on every replica: each pass takes the watched feeds
//! that are due, one taker per feed, runs them as their owners in their
//! agents, keeps what they gave, and tells whoever watches a feed whose
//! data changed.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;
use workforce_agent::tools::registry::ToolRegistry;

use super::feed::{self, FeedSpec, Ran, Refresh, Unready};
use super::{changed, Due, Frame, LibraryStore, Settled};
use crate::agent_registry::AgentRegistry;
use crate::monitor::GovernedInvoker;

const PASS: Duration = Duration::from_secs(5);
const LEASE: TimeDelta = TimeDelta::minutes(2);
const BATCH: usize = 8;
/// How soon a feed waiting for its inputs' first data looks again.
const INPUT_WAIT: TimeDelta = TimeDelta::seconds(15);
/// How soon a suspended owner's feed looks again whether they're back.
const HELD_WAIT: TimeDelta = TimeDelta::minutes(5);

/// Whose a feed's tool is, as a failed run of it is said to the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// A connector's, anything else that isn't a wasm skill's, or a skill's
    /// whose grants couldn't be read: its failure said as it was.
    NotASkill,
    /// A wasm skill's, which may call the tools it declares.
    Granted(String),
    /// A wasm skill's, waiting for its owner's tools grant.
    Ungranted(String),
}

/// What runs a feed's tool in its agent: the hub's agents, or a test's.
#[async_trait]
pub trait Runner: Send + Sync {
    fn tools(&self, agent: &str) -> Option<Arc<ToolRegistry>>;
    /// Why nothing may run as `owner` in `agent` for now, if so: they're
    /// suspended.
    fn held(&self, agent: &str, owner: &str) -> Option<String>;
    async fn run(
        &self,
        agent: &str,
        owner: &str,
        spec: &FeedSpec,
        inputs: BTreeMap<String, Frame>,
        inputs_sealed: Vec<String>,
    ) -> Result<Ran, String>;
    /// Whose `tool` is, as `owner` runs it in `agent`.
    fn standing(&self, _agent: &str, _owner: &str, _tool: &str) -> Standing {
        Standing::NotASkill
    }
}

/// This hub's agents, each running the feeds made with it.
pub struct HubRunner(pub Arc<AgentRegistry>);

#[async_trait]
impl Runner for HubRunner {
    fn tools(&self, agent: &str) -> Option<Arc<ToolRegistry>> {
        self.0.get(agent).map(|service| Arc::clone(&service.tools))
    }

    fn held(&self, agent: &str, owner: &str) -> Option<String> {
        self.0
            .get(agent)
            .and_then(|service| service.suspended(owner))
            .map(|_| {
                "Its owner is suspended, so it isn't refreshed until they're back.".to_string()
            })
    }

    async fn run(
        &self,
        agent: &str,
        owner: &str,
        spec: &FeedSpec,
        inputs: BTreeMap<String, Frame>,
        inputs_sealed: Vec<String>,
    ) -> Result<Ran, String> {
        let service = self.0.get(agent).ok_or_else(|| gone(agent))?;
        if !admits(&service, owner) {
            return Err(format!(
                "Its owner may no longer use the agent it runs as ({agent}). Ask an agent they can \
                 use to take the feed over."
            ));
        }
        let invoker = GovernedInvoker::for_service(service).from_origin(feed::ACTOR);
        feed::run(
            &invoker,
            &feed::installed_skill,
            owner,
            spec,
            inputs,
            inputs_sealed,
        )
        .await
    }

    fn standing(&self, agent: &str, owner: &str, tool: &str) -> Standing {
        let Some(skill) = tool
            .split_once('.')
            .map(|(skill, _)| skill)
            .filter(|skill| feed::installed_skill(skill).is_some())
        else {
            return Standing::NotASkill;
        };
        let grants = self.0.get(agent).map(|service| {
            crate::skill_consent::Consent::for_service(
                &service,
                owner,
                crate::skill_consent::Surface::Web,
            )
            .grants(Some(skill))
        });
        match grants {
            Some(Ok(grants)) => match grants
                .into_iter()
                .next()
                .and_then(|grants| grants.tools)
                .is_none_or(|tools| tools.held())
            {
                true => Standing::Granted(skill.to_string()),
                false => Standing::Ungranted(skill.to_string()),
            },
            Some(Err(_)) | None => Standing::NotASkill,
        }
    }
}

/// How a run that failed `error` settles, said to the person by whose tool
/// it ran (`standing`): a skill waiting for its owner's tools grant says
/// that, and names the skill so its Allow can be offered; any other skill's
/// failure says it couldn't fetch, its runtime's words left to the agent
/// that previews it; anything else's as it said it.
pub(super) fn failed(error: String, standing: Standing, next_at: DateTime<Utc>) -> Settled {
    match standing {
        Standing::Ungranted(skill) => Settled::Failed {
            error: format!("{skill} needs your OK before it can fetch this."),
            needs_grant: Some(skill),
            next_at,
        },
        Standing::Granted(skill) => Settled::Failed {
            error: format!(
                "{skill} couldn't fetch this. Ask the agent that made it to look into it."
            ),
            needs_grant: None,
            next_at,
        },
        Standing::NotASkill => Settled::Failed {
            error,
            needs_grant: None,
            next_at,
        },
    }
}

/// Whether `service`'s access policy still lets `owner` use it, as a
/// workflow step asks before it runs as them.
pub(crate) fn admits(service: &crate::serve::AgentService, owner: &str) -> bool {
    service.access_gate.read().as_ref().is_none_or(|gate| {
        matches!(
            gate.check(crate::access_gate::AccessRequest {
                agent_id: service.agent_id.as_str(),
                identity_id: Some(owner),
                surface_ids: &[],
                is_external: false,
            }),
            workforce_common::settings::AccessDecision::Allow
        )
    })
}

pub fn gone(agent: &str) -> String {
    format!(
        "The agent this feed runs as ({agent}) isn't on this hub any more. Ask an agent to take \
         the feed over."
    )
}

static RUNNER: OnceLock<Arc<dyn Runner>> = OnceLock::new();

pub fn runner() -> Option<Arc<dyn Runner>> {
    RUNNER.get().cloned()
}

/// Starts refreshing this hub's feeds with its agents until `cancel`, and
/// running its apps' actions with them.
pub fn start(store: Arc<dyn LibraryStore>, agents: Arc<AgentRegistry>, cancel: CancellationToken) {
    super::act::install(Arc::clone(&agents));
    let runner: Arc<dyn Runner> = Arc::clone(RUNNER.get_or_init(|| Arc::new(HubRunner(agents))));
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(PASS);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            if let Err(e) = pass(store.as_ref(), runner.as_ref()).await {
                tracing::warn!(target: "library", error = %format!("{e:#}"), "feeds couldn't be refreshed");
            }
        }
    });
}

/// Refreshes every feed due now, a batch at a time; how many.
pub async fn pass(store: &dyn LibraryStore, runner: &dyn Runner) -> Result<usize> {
    let mut refreshed = 0;
    loop {
        let taken = store.take_due(Utc::now(), LEASE, BATCH).await?;
        let n = taken.len();
        futures::stream::iter(taken)
            .for_each_concurrent(BATCH, |due| async move {
                let id = due.entry.id;
                match refresh(store, runner, due).await {
                    Ok(told) => changed(&told).await,
                    Err(e) => {
                        tracing::warn!(target: "library", error = %format!("{e:#}"), feed = %id, "a feed couldn't be refreshed");
                    }
                }
            })
            .await;
        refreshed += n;
        if n < BATCH {
            return Ok(refreshed);
        }
    }
}

/// Refreshes `due` and keeps how it ended; who to tell its data changed.
pub(super) async fn refresh(
    store: &dyn LibraryStore,
    runner: &dyn Runner,
    due: Due,
) -> Result<Vec<String>> {
    let at = Utc::now();
    let (agent, owner) = (due.entry.agent.as_str(), due.entry.owner.as_str());
    let settled = match feed::parse(&due.spec) {
        Err(error) => Settled::Failed {
            error,
            needs_grant: None,
            next_at: Refresh::default().retry_at(due.failures, at),
        },
        Ok(spec) => match runner.held(agent, owner) {
            Some(error) => Settled::Waiting {
                error,
                next_at: at + HELD_WAIT,
            },
            None => match feed::input_frames(store, owner, &spec).await {
                Err(Unready::Waiting(error)) => Settled::Waiting {
                    error,
                    next_at: at + INPUT_WAIT,
                },
                Err(Unready::Gone(error)) => Settled::Failed {
                    error,
                    needs_grant: None,
                    next_at: spec.refresh.retry_at(due.failures, at),
                },
                Ok((inputs, sealed)) => match runner.run(agent, owner, &spec, inputs, sealed).await
                {
                    Ok(ran) => Settled::Fetched {
                        frame: ran.frame,
                        sealed_scopes: ran.sealed_scopes,
                        fetched_at: at,
                        next_at: at + spec.refresh.interval(),
                    },
                    Err(error) => failed(
                        error,
                        runner.standing(agent, owner, &spec.source.tool),
                        spec.refresh.retry_at(due.failures, at),
                    ),
                },
            },
        },
    };
    match store
        .settle(due.entry.id, due.entry.live(), &settled)
        .await?
    {
        true => store.watchers(due.entry.id, Utc::now()).await,
        false => Ok(Vec::new()),
    }
}
