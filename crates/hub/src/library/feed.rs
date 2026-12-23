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
use workforce_wasm_runtime::manifest::is_denied_family;
use workforce_wasm_runtime::{Capability, SkillManifest};

use super::frame::{self, Frame, Select};
use super::{Kind, LibraryStore};
use crate::monitor::{GovernedInvoker, ToolCall};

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

/// Where a linked feed's data is: a feed on another hub, which Desk reads
/// there as the person. This hub never fetches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub hub: String,
    pub feed: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Linked {
    source: LinkedSource,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkedSource {
    linked: Link,
}

/// The feed of another hub's that `spec` links to, when it is a linked
/// feed's.
pub fn linked(spec: &Value) -> Option<Link> {
    serde_json::from_value::<Linked>(spec.clone())
        .ok()
        .map(|l| l.source.linked)
}

pub fn linked_spec(link: &Link) -> Value {
    json!({ "source": { "linked": link } })
}

const LINKED: &str = "A linked feed shows another hub's feed, which Desk reads there, so this \
hub never fetches it. One is made by copying a widget into the Library from Desk.";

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
    if linked(value).is_some() {
        return Err(LINKED.into());
    }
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

/// What a wasm skill a feed reads through may do besides its tools: none
/// of these writes anything (with no `allowed_hosts`, `http` reaches nowhere).
const READ_CAPABILITIES: [Capability; 3] =
    [Capability::Http, Capability::Config, Capability::Tools];

/// Whether `name`, called with `args`, only reads: what it says of this
/// call, or [`always_reads`].
pub fn reads_only(tools: &ToolRegistry, skill: &Skills, name: &str, args: &Value) -> bool {
    tools
        .get(name)
        .is_some_and(|tool| tool.reach(args) == Some(Reach::Reads))
        || always_reads(skill, name, 0)
}

/// Whether every call of `name`, whatever its arguments, only reads.
pub fn reads_whatever_asked(skill: &Skills, name: &str) -> bool {
    always_reads(skill, name, 0)
}

/// Whether every call of `name`, whatever its arguments, only reads: one of
/// the adapters' reads, or a wasm skill's tool that reaches no host, keeps
/// nothing, and may call only such tools itself.
fn always_reads(skill: &Skills, name: &str, depth: usize) -> bool {
    workforce_skills::adapters::feed_read_tools().contains(&name)
        || (depth < MAX_DEPTH
            && name.split_once('.').is_some_and(|(skill_name, tool)| {
                skill(skill_name).is_some_and(|manifest| {
                    manifest.tools.iter().any(|t| t.name == tool)
                        && manifest.allowed_hosts.is_empty()
                        && manifest
                            .capabilities
                            .iter()
                            .all(|c| READ_CAPABILITIES.contains(c))
                        && manifest
                            .permissions
                            .iter()
                            .all(|p| always_reads(skill, &p.tool, depth + 1))
                })
            }))
}

/// The installed wasm skill called `name`, as this hub keeps it.
pub fn installed_skill(name: &str) -> Option<SkillManifest> {
    crate::wasm_skill_tools::global_skill_store()?
        .get_installed(name)
        .map(|installed| installed.manifest)
}

/// Why a feed can't read with `tool` and `args`, if it can't: it is the
/// Library's own, in a family nothing unattended calls, or may change
/// something.
fn unreadable(
    tools: &ToolRegistry,
    skill: &Skills,
    tool: &str,
    args: &Value,
) -> Result<(), String> {
    if tool.starts_with("library.") {
        return Err(
            "A feed reads from a connector or a skill, not from the Library itself; name the \
             feed it would read as an input instead."
                .into(),
        );
    }
    if is_denied_family(tool) {
        return Err(format!(
            "A feed can't read with {tool}: the hub's admin, vault and execution tools stay out \
             of reach of anything that runs with no one there."
        ));
    }
    match reads_only(tools, skill, tool, args) {
        true => Ok(()),
        false => Err(format!(
            "A feed only reads, and {tool} may change things. Use a tool that only reads, or make \
             an app action for it."
        )),
    }
}

/// `spec`, made by `owner` for `id` (none: a new feed), refused when its
/// tool isn't one the agent has, may change anything, or its inputs aren't
/// the owner's feeds in a chain of at most [`MAX_DEPTH`] that never comes
/// back to it.
pub async fn checked(
    store: &dyn LibraryStore,
    tools: &ToolRegistry,
    skill: &Skills,
    owner: &str,
    id: Option<Uuid>,
    spec: &FeedSpec,
) -> Result<(), String> {
    let tool = &spec.source.tool;
    if tools.get(tool).is_none() && !tool.starts_with("library.") {
        return Err(format!(
            "This agent has no tool called {tool}, so a feed can't read with it. Connect it first, \
             or choose one of the agent's tools."
        ));
    }
    unreadable(tools, skill, tool, &spec.source.args)?;
    inputs_ok(store, owner, id, &spec.source.inputs).await
}

pub(super) fn library_unread(e: &eyre::Report) -> String {
    format!("The Library couldn't be read: {e:#}")
}

/// Every earlier save was checked the same way, so a loop could only come
/// back through `id`: the walk refuses that, and stops at the depth cap.
pub async fn inputs_ok(
    store: &dyn LibraryStore,
    owner: &str,
    id: Option<Uuid>,
    inputs: &BTreeMap<String, Uuid>,
) -> Result<(), String> {
    let mut level: Vec<Uuid> = inputs.values().copied().collect();
    for depth in 1.. {
        level.sort();
        level.dedup();
        if level.is_empty() {
            return Ok(());
        }
        if id.is_some_and(|id| level.contains(&id)) {
            return Err(
                "A feed's inputs loop back to it, so none of them could ever refresh.".into(),
            );
        }
        if depth > MAX_DEPTH {
            return Err(format!(
                "A feed's inputs chain at most {MAX_DEPTH} feeds deep; this one goes deeper."
            ));
        }
        let found = store.live(&level).await.map_err(|e| library_unread(&e))?;
        if let Some(input) = level.iter().find(|input| {
            !found
                .iter()
                .any(|(e, _)| e.id == **input && e.owner == owner && e.kind == Kind::Feed)
        }) {
            return Err(format!("An input ({input}) isn't one of your feeds."));
        }
        if let Some((input, link)) = found
            .iter()
            .find_map(|(e, spec)| linked(spec).map(|link| (e, link)))
        {
            return Err(format!(
                "\"{}\" is linked from {}, whose data this hub never reads, so it can't be an \
                 input.",
                input.name, link.hub
            ));
        }
        level = found.iter().flat_map(|(_, spec)| inputs_of(spec)).collect();
    }
    Ok(())
}

pub(super) fn inputs_of(spec: &Value) -> Vec<Uuid> {
    parse(spec)
        .map(|spec| spec.source.inputs.into_values().collect())
        .unwrap_or_default()
}

/// What a run gave: its frame, and the sealed scopes of what it read.
#[derive(Debug, Clone, PartialEq)]
pub struct Ran {
    pub frame: Frame,
    pub sealed_scopes: Vec<String>,
}

/// Who a feed's calls are recorded as, and what their tools are told they
/// descend from.
pub const ACTOR: &str = "library";

/// Runs `spec` once as `owner` through `invoker`, with no one there: the
/// gauntlet an agent's call faces, nothing on it able to ask, its inputs'
/// frames handed to the tool under `args.inputs`. Whether its tool only
/// reads is asked again here, as the tool or its skill may have changed
/// since the feed was saved.
pub async fn run(
    invoker: &GovernedInvoker,
    skill: &Skills,
    owner: &str,
    spec: &FeedSpec,
    inputs: BTreeMap<String, Frame>,
    inputs_sealed: Vec<String>,
) -> Result<Ran, String> {
    let tool = spec.source.tool.as_str();
    let mut args = spec.source.args.clone();
    if !inputs.is_empty() {
        args["inputs"] = serde_json::to_value(&inputs).map_err(|e| e.to_string())?;
    }
    invoker.resolve_for(tool, Some(owner), ACTOR).await?;
    unreadable(invoker.tools(), skill, tool, &args)?;
    let call = async {
        let answer = invoker
            .run_resolved(ToolCall {
                owner: Some(owner),
                actor: ACTOR,
                tool,
                input: args,
            })
            .await;
        (answer, workforce_agent::personal::scopes())
    };
    let (answer, scopes) = tokio::time::timeout(
        RUN_FOR,
        workforce_agent::personal::scoped_with(Default::default(), call),
    )
    .await
    .map_err(|_| format!("{tool} didn't answer within a minute."))?;
    let answer = answer.map_err(|e| format!("{tool} said: {}", e.message()))?;
    let size = serde_json::to_vec(&answer).map_or(0, |b| b.len());
    if size > MAX_ANSWER {
        return Err(format!(
            "{tool} answered with {} MiB, more than a feed takes ({} MiB). Ask it for less.",
            size / (1024 * 1024),
            MAX_ANSWER / (1024 * 1024)
        ));
    }
    let frame = frame::take(&answer, spec.select.as_ref())?;
    let sealed_scopes: BTreeSet<String> = scopes.into_iter().chain(inputs_sealed).collect();
    Ok(Ran {
        frame,
        sealed_scopes: sealed_scopes.into_iter().collect(),
    })
}

/// Why a feed's inputs can't be handed to it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unready {
    /// One has no data yet: it will soon.
    Waiting(String),
    /// One is gone, or no longer the owner's: it never will.
    Gone(String),
}

impl Unready {
    pub fn said(self) -> String {
        match self {
            Self::Waiting(said) | Self::Gone(said) => said,
        }
    }
}

/// The frames of `owner`'s feed `spec`'s inputs, as they are kept now, and
/// their sealed scopes.
pub async fn input_frames(
    store: &dyn LibraryStore,
    owner: &str,
    spec: &FeedSpec,
) -> Result<(BTreeMap<String, Frame>, Vec<String>), Unready> {
    let ids: Vec<Uuid> = spec.source.inputs.values().copied().collect();
    if ids.is_empty() {
        return Ok((BTreeMap::new(), Vec::new()));
    }
    let unread = |e: eyre::Report| Unready::Waiting(library_unread(&e));
    let found = store.live(&ids).await.map_err(unread)?;
    let kept = store.snapshots(&ids).await.map_err(unread)?;
    let mut sealed = BTreeSet::new();
    let frames = spec
        .source
        .inputs
        .iter()
        .map(|(name, id)| {
            if !found
                .iter()
                .any(|(e, _)| e.id == *id && e.owner == owner && e.kind == Kind::Feed)
            {
                return Err(Unready::Gone(format!(
                    "Its input '{name}' was removed from the Library; give it another input."
                )));
            }
            let snapshot = kept.iter().find(|s| s.feed == *id);
            sealed.extend(
                snapshot
                    .map(|s| s.sealed_scopes.clone())
                    .unwrap_or_default(),
            );
            snapshot
                .and_then(|s| s.frame.clone())
                .map(|frame| (name.clone(), frame))
                .ok_or_else(|| {
                    Unready::Waiting(format!(
                        "Its input '{name}' has no data yet; it's waiting for it."
                    ))
                })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    Ok((frames, sealed.into_iter().collect()))
}

/// Every feed `roots` read through, themselves included.
pub async fn with_inputs(store: &dyn LibraryStore, roots: &[Uuid]) -> Result<Vec<Uuid>, String> {
    let mut all: Vec<Uuid> = roots.to_vec();
    let mut level: Vec<Uuid> = roots.to_vec();
    for _ in 0..MAX_DEPTH {
        let mut next: Vec<Uuid> = store
            .live(&level)
            .await
            .map_err(|e| library_unread(&e))?
            .iter()
            .flat_map(|(_, spec)| inputs_of(spec))
            .filter(|id| !all.contains(id))
            .collect();
        next.sort();
        next.dedup();
        all.extend(&next);
        level = next;
    }
    Ok(all)
}
