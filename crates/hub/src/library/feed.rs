//! A feed: one read-only tool call, the frame taken from its answer, and
//! how often it is made again. Its tool is a connector's read or a wasm
//! skill's, and its inputs are other feeds' frames handed to that tool.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::Reach;
use workforce_wasm_runtime::SkillManifest;

use super::frame::{self, Frame, Select};
use super::{Entry, Kind, LibraryStore};
use crate::serve::AgentService;

pub const MIN_LIVE_SECS: u32 = 15;
pub const MIN_EVERY_SECS: u32 = 60;
pub const DEFAULT_EVERY_SECS: u32 = 3600;
pub const DEFAULT_MAX_AGE_SECS: u32 = 300;
/// The longest a failing feed waits before it is tried again.
pub const MAX_BACKOFF: TimeDelta = TimeDelta::hours(1);
/// The most one input chain may hold.
pub const MAX_DEPTH: usize = 3;
/// The largest answer a feed's tool may give before its frame is taken.
pub const MAX_ANSWER: usize = 8 * 1024 * 1024;
/// How long one refresh may run.
pub const RUN_FOR: Duration = Duration::from_secs(60);
const MAX_INPUT_NAME: usize = 40;

/// Finds an installed wasm skill's manifest by the skill's name.
pub type Skills = dyn Fn(&str) -> Option<SkillManifest> + Send + Sync;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub tool: String,
    #[serde(default = "no_args")]
    pub args: Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, Uuid>,
}

fn no_args() -> Value {
    json!({})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Refresh {
    Live {
        #[serde(default = "live_default")]
        every_secs: u32,
    },
    Every {
        #[serde(default = "every_default")]
        every_secs: u32,
    },
    OnOpen {
        #[serde(default = "max_age_default")]
        max_age_secs: u32,
    },
}

const fn live_default() -> u32 {
    MIN_LIVE_SECS
}

const fn every_default() -> u32 {
    DEFAULT_EVERY_SECS
}

const fn max_age_default() -> u32 {
    DEFAULT_MAX_AGE_SECS
}

impl Default for Refresh {
    fn default() -> Self {
        Self::Every {
            every_secs: DEFAULT_EVERY_SECS,
        }
    }
}

impl Refresh {
    pub fn interval(self) -> TimeDelta {
        let secs = match self {
            Self::Live { every_secs } | Self::Every { every_secs } => every_secs,
            Self::OnOpen { max_age_secs } => max_age_secs,
        };
        TimeDelta::seconds(i64::from(secs))
    }

    fn validate(self) -> Result<(), String> {
        let (secs, least, what) = match self {
            Self::Live { every_secs } => (every_secs, MIN_LIVE_SECS, "A live feed"),
            Self::Every { every_secs } => (every_secs, MIN_EVERY_SECS, "A scheduled feed"),
            Self::OnOpen { max_age_secs } => (max_age_secs, MIN_EVERY_SECS, "A feed read on open"),
        };
        match secs >= least {
            true => Ok(()),
            false => Err(format!(
                "{what} refreshes at most every {least} seconds; {secs} is too often."
            )),
        }
    }

    /// When a refresh that failed `failures` times in a row is tried again.
    pub fn retry_at(self, failures: i32, at: DateTime<Utc>) -> DateTime<Utc> {
        let doubled = u32::try_from(failures.clamp(0, 16)).unwrap_or(16);
        let wait = self
            .interval()
            .checked_mul(2_i32.saturating_pow(doubled))
            .unwrap_or(MAX_BACKOFF)
            .min(MAX_BACKOFF);
        at + wait
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedSpec {
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<Select>,
    #[serde(default)]
    pub refresh: Refresh,
}

/// `value` as a feed's spec, its shape checked: what it reads with is
/// checked by [`checked`].
pub fn parse(value: &Value) -> Result<FeedSpec, String> {
    let spec: FeedSpec = serde_json::from_value(value.clone())
        .map_err(|e| format!("That isn't a feed this hub can keep: {e}."))?;
    if spec.source.tool.trim().is_empty() {
        return Err("A feed names the tool it reads with.".into());
    }
    if !spec.source.args.is_object() {
        return Err("A feed's `args` are an object of the tool's arguments.".into());
    }
    if spec.source.inputs.keys().any(|name| {
        name.is_empty()
            || name.len() > MAX_INPUT_NAME
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    }) {
        return Err(format!(
            "An input's name is letters, digits and _ only, up to {MAX_INPUT_NAME} of them."
        ));
    }
    spec.refresh.validate()?;
    spec.select.as_ref().map_or(Ok(()), Select::validate)?;
    Ok(spec)
}

/// Whether `name`, called with `args`, only reads: what it says of itself,
/// the adapters' read lists, or a wasm skill's tool that reaches no host and
/// may call only reads. `skill` finds an installed skill's manifest.
pub fn reads_only(tools: &ToolRegistry, skill: &Skills, name: &str, args: &Value) -> bool {
    reads_within(tools, skill, name, args, 0)
}

fn reads_within(
    tools: &ToolRegistry,
    skill: &Skills,
    name: &str,
    args: &Value,
    depth: usize,
) -> bool {
    let says = tools
        .get(name)
        .is_some_and(|tool| tool.reach(args) == Some(Reach::Reads));
    says || workforce_skills::adapters::feed_read_tools().contains(&name)
        || (depth < MAX_DEPTH
            && name.split_once('.').is_some_and(|(skill_name, tool)| {
                skill(skill_name).is_some_and(|manifest| {
                    manifest.tools.iter().any(|t| t.name == tool)
                        && manifest.allowed_hosts.is_empty()
                        && manifest
                            .permissions
                            .iter()
                            .all(|p| reads_within(tools, skill, &p.tool, &Value::Null, depth + 1))
                })
            }))
}

/// The installed wasm skill called `name`, as this hub keeps it.
pub fn installed_skill(name: &str) -> Option<SkillManifest> {
    crate::wasm_skill_tools::global_skill_store()?
        .get_installed(name)
        .map(|installed| installed.manifest)
}

/// `spec`, made by `owner` for `id` (none: a new feed), refused when its
/// tool isn't one the agent has, changes anything, or its inputs aren't
/// the owner's feeds in a chain of at most [`MAX_DEPTH`] without a loop.
pub async fn checked(
    store: &dyn LibraryStore,
    tools: &ToolRegistry,
    skill: &Skills,
    owner: &str,
    id: Option<Uuid>,
    spec: &FeedSpec,
) -> Result<(), String> {
    let tool = &spec.source.tool;
    if tool.starts_with("library.") {
        return Err(
            "A feed reads from a connector or a skill, not from the Library itself; name the \
             feed it would read as an input instead."
                .into(),
        );
    }
    if tools.get(tool).is_none() {
        return Err(format!(
            "This agent has no tool called {tool}, so a feed can't read with it. Connect it first, \
             or choose one of the agent's tools."
        ));
    }
    if !reads_only(tools, skill, tool, &spec.source.args) {
        return Err(format!(
            "A feed only reads, and {tool} may change things. Use a tool that only reads, or make \
             an app action for it."
        ));
    }
    inputs_ok(store, owner, id, &spec.source.inputs).await
}

async fn inputs_ok(
    store: &dyn LibraryStore,
    owner: &str,
    id: Option<Uuid>,
    inputs: &BTreeMap<String, Uuid>,
) -> Result<(), String> {
    let mut seen: BTreeSet<Uuid> = id.into_iter().collect();
    let mut level: Vec<Uuid> = inputs.values().copied().collect();
    for depth in 1.. {
        if level.is_empty() {
            return Ok(());
        }
        if depth > MAX_DEPTH {
            return Err(format!(
                "A feed's inputs chain at most {MAX_DEPTH} feeds deep; this one goes deeper."
            ));
        }
        let mut next = Vec::new();
        for input in level {
            if !seen.insert(input) {
                return Err(
                    "A feed's inputs loop back to it, so none of them could ever refresh.".into(),
                );
            }
            let entry = store
                .entry(input)
                .await
                .map_err(|e| format!("The Library couldn't be read: {e:#}"))?
                .filter(|e| e.owner == owner && e.kind == Kind::Feed)
                .ok_or_else(|| format!("An input ({input}) isn't one of your feeds."))?;
            next.extend(input_feeds(store, &entry).await?);
        }
        level = next;
    }
    Ok(())
}

async fn input_feeds(store: &dyn LibraryStore, entry: &Entry) -> Result<Vec<Uuid>, String> {
    let version = store
        .version(entry.id, entry.live())
        .await
        .map_err(|e| format!("The Library couldn't be read: {e:#}"))?;
    Ok(version
        .and_then(|v| parse(&v.spec).ok())
        .map(|spec| spec.source.inputs.into_values().collect())
        .unwrap_or_default())
}

/// What a run gave: its frame, and the sealed scopes of what it read.
#[derive(Debug, Clone, PartialEq)]
pub struct Ran {
    pub frame: Frame,
    pub sealed_scopes: Vec<String>,
}

/// Runs `spec` once as `owner`, in `service`, with no one there: through
/// the same gates as a workflow's tool step, its inputs' frames handed to
/// the tool under `args.inputs`.
pub async fn run(
    service: &AgentService,
    owner: &str,
    spec: &FeedSpec,
    inputs: BTreeMap<String, Frame>,
    inputs_sealed: Vec<String>,
) -> Result<Ran, String> {
    let mut args = spec.source.args.clone();
    if !inputs.is_empty() {
        args["inputs"] = serde_json::to_value(&inputs).map_err(|e| e.to_string())?;
    }
    let call = async {
        let result = workforce_agent::tools::dispatch::unattended_call(
            &service.tools,
            service.agent_id.as_str(),
            &spec.source.tool,
            args,
            service.config.tools.validation.mode,
            service.computer_gate().as_deref(),
        )
        .await;
        (result, workforce_agent::personal::scopes())
    };
    let (result, scopes) = tokio::time::timeout(
        RUN_FOR,
        workforce_agent::runner::CURRENT_USER_ID.scope(
            owner.to_string(),
            workforce_agent::personal::scoped_with(Default::default(), call),
        ),
    )
    .await
    .map_err(|_| format!("{} didn't answer within a minute.", spec.source.tool))?;
    let result = result?;
    if !result.success {
        return Err(format!(
            "{} said: {}",
            spec.source.tool,
            result
                .error
                .as_deref()
                .unwrap_or("it failed, without saying why")
        ));
    }
    let size = serde_json::to_vec(&result.output).map_or(0, |b| b.len());
    if size > MAX_ANSWER {
        return Err(format!(
            "{} answered with {} MiB, more than a feed takes ({} MiB). Ask it for less.",
            spec.source.tool,
            size / (1024 * 1024),
            MAX_ANSWER / (1024 * 1024)
        ));
    }
    let frame = frame::take(&result.output, spec.select.as_ref())?;
    let sealed_scopes: BTreeSet<String> = scopes.into_iter().chain(inputs_sealed).collect();
    Ok(Ran {
        frame,
        sealed_scopes: sealed_scopes.into_iter().collect(),
    })
}

/// The frames of `spec`'s inputs, as they are kept now, and their sealed
/// scopes; refused while any has no data yet.
pub async fn input_frames(
    store: &dyn LibraryStore,
    spec: &FeedSpec,
) -> Result<(BTreeMap<String, Frame>, Vec<String>), String> {
    let ids: Vec<Uuid> = spec.source.inputs.values().copied().collect();
    if ids.is_empty() {
        return Ok((BTreeMap::new(), Vec::new()));
    }
    let kept = store
        .snapshots(&ids)
        .await
        .map_err(|e| format!("The Library couldn't be read: {e:#}"))?;
    let mut sealed = BTreeSet::new();
    let frames = spec
        .source
        .inputs
        .iter()
        .map(|(name, id)| {
            let snapshot = kept.iter().find(|s| s.feed == *id);
            sealed.extend(
                snapshot
                    .map(|s| s.sealed_scopes.clone())
                    .unwrap_or_default(),
            );
            snapshot
                .and_then(|s| s.frame.clone())
                .map(|frame| (name.clone(), frame))
                .ok_or_else(|| format!("Its input '{name}' has no data yet; it's waiting for it."))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    Ok((frames, sealed.into_iter().collect()))
}

/// Every feed `roots` read through, themselves included.
pub async fn with_inputs(store: &dyn LibraryStore, roots: &[Uuid]) -> Vec<Uuid> {
    let mut all: Vec<Uuid> = roots.to_vec();
    let mut level: Vec<Uuid> = roots.to_vec();
    for _ in 0..MAX_DEPTH {
        let mut next = Vec::new();
        for id in level {
            if let Ok(Some(entry)) = store.entry(id).await {
                next.extend(input_feeds(store, &entry).await.unwrap_or_default());
            }
        }
        next.retain(|id| !all.contains(id));
        next.sort();
        next.dedup();
        all.extend(&next);
        level = next;
    }
    all
}
