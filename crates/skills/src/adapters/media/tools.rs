//! The tools of a connector that makes media. Each takes `workspace`, the
//! account to use; one that makes something also takes `model`, `title` and
//! `deliver`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use eyre::{bail, eyre, Report, Result};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;
use workforce_agent::llm::environment::{resolve_instance, InstanceSource};
use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::arguments::{check_arguments, summarise_argument_problems};
use workforce_agent::tools::{Tool, ToolResult};
use workforce_agent::turn_journal::ToolCall;
use workforce_common::settings::SecretStore;

use super::account::{Access, Account, Net, Service, Trouble};
use super::jobs::{self, Planned};
use super::ledger::{self, Begun, Ledger};
use super::order::{self, Order};
use super::stage::{self, Media};
use crate::adapters::utils::{
    unknown_instance, wrap_fields_in_place, LiveInstances, WorkspacesTool,
    LIVE_INSTANCE_DESCRIPTION,
};
use crate::definition::{
    CredentialRequirement, SkillDefinition, SkillPolicy, SkillRequirements, SkillTool,
};

type Accounts = Arc<LiveInstances<Account>>;
type Handler = fn(Access, Value) -> BoxFuture<'static, Result<Value>>;
type Plan = fn(Access, Value) -> BoxFuture<'static, Result<Order>>;
type JobPlan = fn(Access, Value) -> BoxFuture<'static, Result<Planned>>;

/// What a tool does, which says what it costs and how it is kept from being
/// paid for twice.
#[derive(Clone, Copy)]
pub enum Does {
    /// Reads, at no cost.
    Reads(Handler),
    /// Reads what the hub keeps, with no account needed.
    ReadsHere(fn(Value) -> BoxFuture<'static, Result<Value>>),
    /// Makes something the account is charged for, while the call waits: it
    /// is planned at no cost, then sent once.
    Makes(Plan),
    /// Plans a job the account is charged for, which goes on after the call.
    Starts(JobPlan),
}

impl Does {
    fn is_paid(self) -> bool {
        matches!(self, Does::Makes(_) | Does::Starts(_))
    }
}

/// One tool of a connector.
pub struct Spec {
    pub name: &'static str,
    pub description: &'static str,
    /// Its own inputs: a JSON Schema object.
    pub schema: Value,
    pub does: Does,
}

/// A connector: its provider and its tools beside `workspaces` and
/// `models`, which every one has.
pub struct Connector {
    pub service: &'static Service,
    pub about: &'static str,
    pub workspaces_tool: &'static str,
    pub models_tool: &'static str,
    pub specs: fn() -> Vec<Spec>,
}

/// A connector loaded for an agent.
pub struct MediaSkill {
    connector: &'static Connector,
    accounts: Accounts,
}

impl MediaSkill {
    /// Every account the caller has in `store`, read as they call;
    /// `selector` names the one a call naming none uses.
    pub fn with_store(
        connector: &'static Connector,
        store: Arc<dyn SecretStore>,
        selector: Option<String>,
        net: Net,
    ) -> Self {
        let service = connector.service;
        let paths = service.instance_paths();
        let keys = Arc::clone(&store);
        let accounts = LiveInstances::live(store, paths, selector, move |name| {
            Ok(Account::new(service, name, Arc::clone(&keys), net.clone()))
        });
        Self {
            connector,
            accounts: Arc::new(accounts),
        }
    }

    pub fn instance_source(&self) -> Arc<dyn InstanceSource> {
        Arc::clone(&self.accounts) as Arc<dyn InstanceSource>
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let workspaces: Arc<dyn Tool> = Arc::new(WorkspacesTool::new(
            self.connector.workspaces_tool,
            WORKSPACES,
            Arc::clone(&self.accounts),
            None,
        ));
        std::iter::once(workspaces)
            .chain(specs(self.connector).into_iter().map(|spec| {
                Arc::new(MediaTool {
                    accounts: Arc::clone(&self.accounts),
                    service: self.connector.service,
                    spec,
                }) as Arc<dyn Tool>
            }))
            .collect()
    }
}

const WORKSPACES: &str =
    "The accounts connected here by name, and the one used when a call names none.";

fn specs(connector: &'static Connector) -> Vec<Spec> {
    let models = Spec {
        name: connector.models_tool,
        description: "The provider's models now, read live from it, with what each makes and this \
                      account's chosen defaults. `refresh` reads the list again. A default is \
                      chosen by the person in the account's settings; `model` on a call overrides \
                      it for that call.",
        schema: object(
            json!({ "refresh": { "type": "boolean", "description": "Read the list again now" } }),
            &[],
        ),
        does: Does::Reads(|access, input| {
            Box::pin(async move { models_answer(&access, input["refresh"] == true).await })
        }),
    };
    std::iter::once(models).chain((connector.specs)()).collect()
}

/// The account's live models and its defaults.
pub async fn models_answer(access: &Access, refresh: bool) -> Result<Value> {
    let listed = access.models(refresh).await?;
    let mut out = serde_json::to_value(&listed)?;
    let chosen: Map<String, Value> = access
        .service
        .makes
        .iter()
        .map(|(makes, _)| (makes.to_string(), json!(access.default_model(makes))))
        .collect();
    out["defaults"] = Value::Object(chosen);
    // It may quote the provider.
    wrap_fields_in_place(&mut out, &["stale"], access.service.id);
    Ok(out)
}

pub fn tool_names(connector: &'static Connector) -> Vec<&'static str> {
    std::iter::once(connector.workspaces_tool)
        .chain(specs(connector).into_iter().map(|s| s.name))
        .collect()
}

pub fn definition(connector: &'static Connector) -> SkillDefinition {
    let service = connector.service;
    let allow = |name: &str| SkillPolicy {
        tool: name.to_string(),
        action: "allow".to_string(),
    };
    let tool = |name: &str, description: &str, input_schema: Value| SkillTool {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
    };
    let specs = specs(connector);
    SkillDefinition {
        name: format!("{}-integration", service.id.replace('_', "-")),
        version: "1.0.0".to_string(),
        description: connector.about.to_string(),
        author: "workforce".to_string(),
        license: "MIT".to_string(),
        tools: std::iter::once(tool(
            connector.workspaces_tool,
            WORKSPACES,
            object(json!({}), &[]),
        ))
        .chain(
            specs
                .iter()
                .map(|s| tool(s.name, s.description, whole_schema(service, s))),
        )
        .collect(),
        event_sources: Vec::new(),
        default_policies: std::iter::once(allow(connector.workspaces_tool))
            .chain(specs.iter().map(|s| allow(s.name)))
            .collect(),
        memory_schemas: Vec::new(),
        requirements: SkillRequirements {
            credentials: vec![CredentialRequirement {
                name: format!("{}_api_key", service.id),
                r#type: "api_key".to_string(),
                description: format!("{} API key", service.name),
            }],
            config: Vec::new(),
        },
        dependencies: Vec::new(),
    }
}

/// `{type: object}` of `properties`.
pub fn object(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required })
}

/// `input[key]`, trimmed, when it says something.
pub fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub fn needed<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    text(input, key).ok_or_else(|| eyre!("'{key}' is needed"))
}

/// The keys of `input` among `keys` that say something, as a request's body;
/// words trimmed.
pub fn given(input: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|k| {
            let value = match input.get(*k)? {
                Value::Null => return None,
                Value::String(_) => json!(text(input, k)?),
                other => other.clone(),
            };
            Some((k.to_string(), value))
        })
        .collect()
}

/// What to name a file by: its `title`, else the start of what was asked.
pub fn stem(input: &Value, asked: &str) -> String {
    let words: String = text(input, "title")
        .unwrap_or(asked)
        .split_whitespace()
        .take(7)
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-')
        .take(48)
        .collect();
    match words.trim_matches('-') {
        "" => "clip".to_string(),
        words => words.to_lowercase(),
    }
}

/// Keeps what was just made and answers for it. A file that can't be kept
/// was still paid for, and says so.
pub fn finish(order: &Order, input: &Value, media: Media) -> Result<Value> {
    finish_all(order, input, vec![media])
}

/// [`finish`] for several files made by one request.
pub fn finish_all(order: &Order, input: &Value, made: Vec<Media>) -> Result<Value> {
    let stem = stem(input, &order.asked);
    let several = made.len() > 1;
    let staged = made
        .into_iter()
        .enumerate()
        .map(|(i, media)| match several {
            true => stage::stage(order.tool, &format!("{stem}-{}", i + 1), media),
            false => stage::stage(order.tool, &stem, media),
        })
        .collect::<Result<Vec<_>>>()
        .map_err(|e| Trouble::Unclear(format!("It was made, but {e}")))?;
    let mut out = stage::answer(&staged, input["deliver"] != false);
    out["model"] = json!(order.model);
    out["workspace"] = json!(order.access.account);
    Ok(out)
}

/// `spec`'s inputs with the ones every tool of its kind has.
fn whole_schema(service: &Service, spec: &Spec) -> Value {
    let mut schema = spec.schema.clone();
    let mut also = match spec.does {
        Does::ReadsHere(_) => json!({}),
        _ => json!({
            "workspace": { "type": "string", "description": LIVE_INSTANCE_DESCRIPTION },
        }),
    };
    if spec.does.is_paid() {
        also["model"] = json!({ "type": "string", "description": format!(
            "Model id for this call only, from {}.models. Omit for the account's default.",
            service.id
        )});
        also["title"] = json!({ "type": "string", "description": "What to name the file" });
        also["deliver"] = json!({ "type": "boolean", "description": "false keeps the file without showing it in the chat, for a part of something you are still making. Default true." });
    }
    if let (Some(props), Some(also)) = (schema["properties"].as_object_mut(), also.as_object()) {
        props.extend(also.clone());
    }
    schema
}

/// How a request the hub went down after had ended, as its turn's record
/// keeps it: the artifacts made, none when it ended without a file. A
/// provider's words are left out.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Ended {
    made: Vec<String>,
}

/// The artifact ids in a tool's answer ([`stage::answer`]).
fn made(answer: &Value) -> Vec<String> {
    let files = answer["files"].as_array().into_iter().flatten();
    files
        .filter_map(|f| f["artifact_id"].as_str().map(str::to_string))
        .collect()
}

struct MediaTool {
    accounts: Accounts,
    service: &'static Service,
    spec: Spec,
}

impl MediaTool {
    fn account(&self, input: &Value) -> Result<Arc<Account>> {
        let (accounts, default) = self.accounts.for_caller();
        let name = resolve_instance(
            self.service.id,
            input["workspace"].as_str(),
            &default,
            &*accounts,
        )
        .map_err(|d| eyre!("{}", d.message))?;
        accounts.get(&name).cloned().ok_or_else(|| {
            unknown_instance(&format!("{} account", self.service.name), &name, &accounts)
        })
    }

    async fn run(&self, input: Value) -> Result<Value> {
        match self.spec.does {
            Does::ReadsHere(run) => run(input).await,
            Does::Reads(run) => run(self.account(&input)?.access()?, input).await,
            Does::Makes(plan) => self.make(plan, input).await,
            Does::Starts(plan) => self.start(plan, input).await,
        }
    }

    /// Refuses input the schema doesn't allow, whatever the hub's setting
    /// for that is: a value a paid request would pass over unseen looks like
    /// it changed something.
    fn check(&self, input: &Value) -> Result<()> {
        let report = check_arguments(&self.input_schema(), input)
            .ok_or_else(|| eyre!("the arguments couldn't be checked, so nothing was sent"))?;
        match report.problems.as_slice() {
            [] => Ok(()),
            problems => bail!(
                "nothing was sent or charged for: {}",
                summarise_argument_problems(problems)
            ),
        }
    }

    /// Starts a job that is charged for and goes on after the call, once.
    async fn start(&self, plan: JobPlan, input: Value) -> Result<Value> {
        self.check(&input)?;
        let access = self.account(&input)?.access()?;
        stage::ready()?;
        let planned = plan(access, input.clone()).await?;
        let account = &planned.access.account;
        let sent = json!({ "model": planned.model, "body": planned.body });
        let print = order::print_of(self.spec.name, account, sent, &planned.usual);
        let stem = stem(&input, &planned.asked);
        let deliver = input["deliver"] != false;
        jobs::start(planned, self.spec.name, print, stem, deliver).await
    }

    /// Makes something that is charged for while the call waits, once.
    async fn make(&self, plan: Plan, input: Value) -> Result<Value> {
        self.check(&input)?;
        let account = self.account(&input)?;
        let access = account.access()?;
        stage::ready()?;
        let order = plan(access, input.clone()).await?;
        let print = order.print();
        let unwritten =
            |e: Report| eyre!("nothing was sent, as it couldn't be written down first: {e:#}");
        let ledger = ledger::ledger().map_err(unwritten)?;
        // Down before it is sent: a turn stopped while it waits, or a hub
        // that goes down, leaves it there.
        let mark = match ledger.begin(&print).await.map_err(unwritten)? {
            Begun::Ours(mark) => mark,
            Begun::Before(sent) => bail!(
                "This same request was sent at {} and may have been made and charged for, or is \
                 still being made, so it wasn't sent again. It can be asked for again after {}. \
                 Tell the person, and that the usage page of the {} account '{}' shows whether it \
                 was charged for: they should look there first. Asking in other words, or with \
                 other settings, is a new request, charged for again: do that only if they say so.",
                sent.format("%Y-%m-%d %H:%M UTC"),
                // A minute on, as the seconds aren't said.
                (sent + ledger::REMEMBERED + Duration::from_secs(60)).format("%Y-%m-%d %H:%M UTC"),
                self.service.name,
                account.name
            ),
        };
        // And in the turn's own record, so that a turn taken up again after
        // a restart is told of it, whatever words it would use next.
        if let Some(call) = ToolCall::current() {
            let plan = json!({ "account": account.name });
            if let Err(e) = call.pending(self.spec.name, plan).await {
                self.settle(ledger.as_ref(), &print, mark).await;
                return Err(unwritten(e));
            }
        }
        let done = (order.send)(order, input).await;
        let unclear = done
            .as_ref()
            .is_err_and(|e| matches!(e.downcast_ref(), Some(Trouble::Unclear(_))));
        if !unclear && self.record(&done).await {
            self.settle(ledger.as_ref(), &print, mark).await;
        }
        done
    }

    /// Puts how a request ended in the turn's own record, before it is let
    /// go of: a hub that goes down between the two still says it ended.
    /// Whether it may be let go of.
    async fn record(&self, done: &Result<Value>) -> bool {
        let Some(call) = ToolCall::current() else {
            return true;
        };
        let ended = Ended {
            made: done.as_ref().map(made).unwrap_or_default(),
        };
        let kept = match serde_json::to_string(&ended) {
            Ok(mark) => call.checkpoint(&mark).await,
            Err(e) => Err(e.into()),
        };
        kept.inspect_err(|e| {
            tracing::warn!(tool = self.spec.name, error = %format!("{e:#}"), "a paid request's end wasn't journalled, so it stays held");
        })
        .is_ok()
    }

    async fn settle(&self, ledger: &dyn Ledger, print: &str, mark: Uuid) {
        if let Err(e) = ledger.settle(print, mark).await {
            tracing::warn!(tool = self.spec.name, error = %format!("{e:#}"), "a paid request's end wasn't written down");
        }
    }

    /// Why a call failed, as the agent is told it: a provider's own words
    /// are fenced, as any from outside are.
    fn failed(&self, e: &Report, took: u64) -> ToolResult {
        let result = ToolResult::from_report(e, took);
        let quotes = e.chain().any(|cause| {
            matches!(
                cause.downcast_ref(),
                Some(Trouble::Refused { .. } | Trouble::Limited(_))
            )
        });
        if !quotes {
            return result;
        }
        let told = wrap_external_content(&format!("{e:#}"), self.service.id).wrapped_content;
        ToolResult {
            error: Some(told),
            ..result
        }
    }
}

#[async_trait]
impl Tool for MediaTool {
    fn name(&self) -> &str {
        self.spec.name
    }

    fn description(&self) -> &str {
        self.spec.description
    }

    fn input_schema(&self) -> Value {
        whole_schema(self.service, &self.spec)
    }

    fn reach(&self, _input: &Value) -> Option<workforce_agent::tools::Reach> {
        (!self.spec.does.is_paid()).then_some(workforce_agent::tools::Reach::Reads)
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = Instant::now();
        let done = self.run(input).await;
        let took = start.elapsed().as_millis() as u64;
        Ok(match done {
            Ok(output) => ToolResult::success(output, took),
            Err(e) => {
                tracing::warn!(tool = self.spec.name, error = %format!("{e:#}"), "media tool failed");
                self.failed(&e, took)
            }
        })
    }

    /// A restart ended the call after its request was written down, and so
    /// perhaps after it was sent; `checkpoint` is its end, where it had one.
    /// Nothing is sent here; a job goes on without the call.
    async fn collect(
        &self,
        _input: Value,
        plan: Value,
        checkpoint: Option<String>,
    ) -> Result<ToolResult> {
        if let Some(job) = plan["job"].as_str() {
            let service = self.service;
            let comes = match plan["deliver"] == false {
                true => "It isn't shown when it is done.",
                false => "What comes of it is told in this conversation by itself.",
            };
            return Ok(ToolResult::failure(
                format!(
                    "The hub restarted while {} was being asked for this. It is job {job}. \
                     {comes} Don't ask for it again: {}.status says where it stands.",
                    service.name, service.id,
                ),
                0,
            ));
        }
        let name = self.service.name;
        let account = plan["account"].as_str().unwrap_or("unknown");
        let ended = checkpoint.and_then(|mark| serde_json::from_str::<Ended>(&mark).ok());
        let told = match ended {
            None => format!(
                "The hub restarted while {name} was making this on account '{account}', and how \
                 it ended isn't known. It may have been made and charged for, and the same \
                 request is refused for a day. Tell the person, and ask them before making it in \
                 other words."
            ),
            Some(Ended { made }) if made.is_empty() => format!(
                "{name} ended this on account '{account}' with no file just before the hub \
                 restarted, and why is no longer known. It isn't known to have been charged for."
            ),
            Some(Ended { made }) => format!(
                "{name} made this, and charged account '{account}' for it, just before the hub \
                 restarted. It is kept as {}, and may not have been shown yet: \
                 messaging.send_file sends it. Making it again would be charged for again.",
                made.join(", ")
            ),
        };
        Ok(ToolResult::failure(told, 0))
    }
}
