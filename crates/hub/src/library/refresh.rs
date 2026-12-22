//! Refreshing feeds on every replica: each pass takes the watched feeds
//! that are due, one taker per feed, runs them as their owners in their
//! agents, keeps what they gave, and tells whoever watches a feed whose
//! data changed.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use eyre::Result;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;
use workforce_agent::tools::registry::ToolRegistry;

use super::feed::{self, FeedSpec, Ran, Refresh};
use super::{changed, Due, Frame, LibraryStore, Settled};
use crate::agent_registry::AgentRegistry;

const PASS: Duration = Duration::from_secs(5);
const LEASE: TimeDelta = TimeDelta::minutes(2);
const BATCH: usize = 8;
/// How soon a feed waiting for its inputs' first data looks again.
const INPUT_WAIT: TimeDelta = TimeDelta::seconds(15);

/// What runs a feed's tool in its agent: the hub's agents, or a test's.
#[async_trait]
pub trait Runner: Send + Sync {
    fn tools(&self, agent: &str) -> Option<Arc<ToolRegistry>>;
    async fn run(
        &self,
        agent: &str,
        owner: &str,
        spec: &FeedSpec,
        inputs: BTreeMap<String, Frame>,
        inputs_sealed: Vec<String>,
    ) -> Result<Ran, String>;
}

/// This hub's agents, each running the feeds made with it.
pub struct HubRunner(pub Arc<AgentRegistry>);

#[async_trait]
impl Runner for HubRunner {
    fn tools(&self, agent: &str) -> Option<Arc<ToolRegistry>> {
        self.0.get(agent).map(|service| Arc::clone(&service.tools))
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
        feed::run(&service, owner, spec, inputs, inputs_sealed).await
    }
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

/// Starts refreshing this hub's feeds with its agents until `cancel`.
pub fn start(store: Arc<dyn LibraryStore>, agents: Arc<AgentRegistry>, cancel: CancellationToken) {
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
                if let Err(e) = refresh(store, runner, due).await {
                    tracing::warn!(target: "library", error = %format!("{e:#}"), feed = %id, "a feed couldn't be refreshed");
                }
            })
            .await;
        refreshed += n;
        if n < BATCH {
            return Ok(refreshed);
        }
    }
}

async fn refresh(store: &dyn LibraryStore, runner: &dyn Runner, due: Due) -> Result<()> {
    let at = Utc::now();
    let settled = match feed::parse(&due.spec) {
        Err(error) => Settled::Failed {
            error,
            next_at: Refresh::default().retry_at(due.failures, at),
        },
        Ok(spec) => match feed::input_frames(store, &spec).await {
            Err(error) => Settled::Failed {
                error,
                next_at: at + INPUT_WAIT,
            },
            Ok((inputs, sealed)) => match runner
                .run(&due.entry.agent, &due.entry.owner, &spec, inputs, sealed)
                .await
            {
                Ok(ran) => Settled::Fetched {
                    frame: ran.frame,
                    sealed_scopes: ran.sealed_scopes,
                    fetched_at: at,
                    next_at: at + spec.refresh.interval(),
                },
                Err(error) => Settled::Failed {
                    error,
                    next_at: spec.refresh.retry_at(due.failures, at),
                },
            },
        },
    };
    if store
        .settle(due.entry.id, due.entry.live(), &settled)
        .await?
    {
        changed(&store.watchers(due.entry.id, Utc::now()).await?).await;
    }
    Ok(())
}
