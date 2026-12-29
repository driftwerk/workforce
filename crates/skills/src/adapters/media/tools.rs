//! The tools of a connector that makes media. Each takes `workspace`, the
//! account to use; one that makes something also takes `model`, `title` and
//! `deliver`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use eyre::{bail, eyre, Report, Result};
use futures::future::BoxFuture;
use serde_json::{json, Map, Value};
use uuid::Uuid;
use workforce_agent::llm::environment::{resolve_instance, InstanceSource};
use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_agent::turn_journal::ToolCall;
use workforce_common::settings::SecretStore;

use super::account::{Access, Account, Net, Service, Trouble};
use super::jobs::{self, Planned};
use super::ledger::{self, Begun, Ledger};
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

/// What a tool does, which says what it costs and how it is kept from being
/// paid for twice.
#[derive(Clone, Copy)]
pub enum Does {
    /// Reads, at no cost.
    Reads(Handler),
    /// Reads what the hub keeps, with no account needed.
    ReadsHere(fn(Value) -> BoxFuture<'static, Result<Value>>),
    /// Makes something the account is charged for, while the call waits.
    Makes(Handler),
    /// Plans a job the account is charged for, which goes on after the call.
    Starts(fn(Access, Value) -> BoxFuture<'static, Result<Planned>>),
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

/// The keys of `input` among `keys` that say something, as a request's body.
pub fn given(input: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|k| {
            Some((
                k.to_string(),
                input.get(*k).filter(|v| !v.is_null())?.clone(),
            ))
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
pub fn finish(
    access: &Access,
    tool: &str,
    model: &str,
    input: &Value,
    asked: &str,
    media: Media,
) -> Result<Value> {
    finish_all(access, tool, model, input, asked, vec![media])
}

/// [`finish`] for several files made by one request.
pub fn finish_all(
    access: &Access,
    tool: &str,
    model: &str,
    input: &Value,
    asked: &str,
    made: Vec<Media>,
) -> Result<Value> {
    let stem = stem(input, asked);
    let several = made.len() > 1;
    let staged = made
        .into_iter()
        .enumerate()
        .map(|(i, media)| match several {
            true => stage::stage(tool, &format!("{stem}-{}", i + 1), media),
            false => stage::stage(tool, &stem, media),
        })
        .collect::<Result<Vec<_>>>()
        .map_err(|e| Trouble::Unclear(format!("It was made, but {e}")))?;
    let mut out = stage::answer(&staged, input["deliver"] != false);
    out["model"] = json!(model);
    out["workspace"] = json!(access.account);
    Ok(out)
}

/// What tells this request from every other, for [`ledger`]. Spacing, and
/// naming the model or a value it would use anyway (its `default` in the
/// schema), make no other request of it; nor does an argument the tool
/// doesn't have, which changes nothing it sends.
fn print_of(spec: &Spec, access: &Access, input: &Value) -> String {
    let mut asked = input.clone();
    if let Some(map) = asked.as_object_mut() {
        map.retain(|key, value| {
            let word = value.as_str().map(str::trim);
            let usual = key == "model"
                && word.is_none_or(|m| m.is_empty() || access.defaults().values().any(|d| d == m));
            let has = spec.schema["properties"].get(key);
            let default = has.and_then(|p| p.get("default"));
            let usual = usual || word == Some("") || default.is_some_and(|d| same(d, value));
            let sent = key == "model" || has.is_some();
            sent && !usual && !value.is_null()
        });
        for value in map.values_mut() {
            if let Some(words) = value.as_str() {
                *value = json!(words.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
    }
    print_as_asked(spec.name, &access.account, &asked)
}

/// What tells what a job is about to send from every other: the request
/// itself, so that however it was asked for, what is sent and charged alike
/// is one.
fn print_of_sent(spec: &Spec, planned: &Planned) -> String {
    let sent = one_spaced(planned.body.clone());
    print_as_asked(spec.name, &planned.access.account, &sent)
}

/// `value`, every text in it with single spaces.
fn one_spaced(value: Value) -> Value {
    match value {
        Value::String(s) => json!(s.split_whitespace().collect::<Vec<_>>().join(" ")),
        Value::Array(all) => all.into_iter().map(one_spaced).collect(),
        Value::Object(map) => map.into_iter().map(|(k, v)| (k, one_spaced(v))).collect(),
        plain => plain,
    }
}

/// The print of `asked` by the current person through the current agent.
fn print_as_asked(tool: &str, account: &str, asked: &Value) -> String {
    use workforce_agent::runner::{CURRENT_AGENT_ID, CURRENT_USER_ID};
    let who = |local: &'static tokio::task::LocalKey<String>| {
        local.try_with(Clone::clone).unwrap_or_default()
    };
    ledger::print_of(
        &[
            &who(&CURRENT_AGENT_ID),
            &who(&CURRENT_USER_ID),
            tool,
            account,
        ],
        asked,
    )
}

/// Whether two values say the same: 1 is 1.0, and " mp3" is "mp3".
fn same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => a == b || (a.is_string() && a.as_str().map(str::trim) == b.as_str().map(str::trim)),
    }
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
            Does::Makes(run) => self.make(run, input).await,
            Does::Starts(plan) => {
                let access = self.account(&input)?.access()?;
                stage::ready()?;
                let planned = plan(access, input.clone()).await?;
                let print = print_of_sent(&self.spec, &planned);
                let stem = stem(&input, &planned.asked);
                let deliver = input["deliver"] != false;
                jobs::start(planned, self.spec.name, print, stem, deliver).await
            }
        }
    }

    /// Runs a call that is charged for while it waits, once.
    async fn make(&self, run: Handler, input: Value) -> Result<Value> {
        let account = self.account(&input)?;
        let access = account.access()?;
        stage::ready()?;
        let print = print_of(&self.spec, &access, &input);
        let unwritten =
            |e: Report| eyre!("nothing was sent, as it couldn't be written down first: {e:#}");
        let ledger = ledger::ledger().map_err(unwritten)?;
        // Down before it is sent: a turn stopped while it waits, or a hub
        // that goes down, leaves it there.
        let mark = match ledger.begin(&print).await.map_err(unwritten)? {
            Begun::Ours(mark) => mark,
            Begun::Before(sent) => bail!(
                "This same request was sent at {} and may have been made and charged for, or is \
                 still being made, so it wasn't sent again, and nothing you can pass will send \
                 it. It can be asked for again after {}. Tell the person, and that the usage page \
                 of the {} account '{}' shows whether it was charged for: they should look there \
                 first. Making it in other words is a new request, charged for again: do that \
                 only if they say so.",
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
        let done = run(access, input).await;
        let unclear = done
            .as_ref()
            .is_err_and(|e| matches!(e.downcast_ref(), Some(Trouble::Unclear(_))));
        if !unclear {
            self.settle(ledger.as_ref(), &print, mark).await;
        }
        done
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
    /// perhaps after it was sent. Nothing is sent here; a job goes on
    /// without the call.
    async fn collect(
        &self,
        _input: Value,
        plan: Value,
        _checkpoint: Option<String>,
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
        Ok(ToolResult::failure(
            format!(
                "The hub restarted while {} was making this on account '{}', and how it ended \
                 isn't known. It may have been made and charged for, and the same request won't \
                 be sent again. Tell the person, and ask them before making it in other words.",
                self.service.name,
                plan["account"].as_str().unwrap_or("unknown"),
            ),
            0,
        ))
    }
}
