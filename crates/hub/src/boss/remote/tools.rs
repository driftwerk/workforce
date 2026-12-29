//! The tools of a boss that runs a Desk group elsewhere as one conversation
//! (DW-868 §9.3): the conversation's own tools, each made into the crew
//! call an engine of the group serves and sent through the group's links
//! from whichever replica runs the turn ([`Uplinks::reach`]). Every call is
//! decided by the engine under its grant, as a classic remote boss's is: a
//! call no engine serves is refused here, never widened, and nothing the
//! model writes names a link, a person or an agent.
//!
//! [`Uplinks::reach`]: crate::boss_links::uplink::Uplinks::reach

use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_desk::update_cadence::Saying;

use crate::boss::deliver::{self, Word};
use crate::boss::remote::hands::RemoteHands;
use crate::boss::roundup;
use crate::boss::runner::Hands;
use crate::boss::store::{BossStore, Conversation, SetBy};
use crate::boss::updates::{self, Kept};
use crate::boss::work::waits::{self, Going};
use crate::boss::work::{self, WorkTool};
use crate::boss::{newer_word, BossKey};
use crate::boss_links::conversation::BossConversation;
use crate::boss_links::route::{LinkCall, Unreached};
use crate::boss_links::{links, merge, tools as classic};
use crate::desk_crew::conversing::{all_in_its_words, plainly, route, schema_served, Call};
use crate::desk_crew::served::{SERVED_ACT, SERVED_READ};
use crate::desk_crew::{asks_in_tool, cadence_tool};
use crate::gateway::GatewayState;
use crate::sentinel_switch::{may_flip, By};

/// The tools a boss of a Desk elsewhere has: those of a local one whose
/// crew calls an engine serves, and its own bookkeeping and words.
pub(crate) const NAMES: [&str; 11] = [
    "crew.sessions",
    "crew.read",
    "crew.start",
    "crew.send",
    "crew.control",
    "crew.decide",
    "crew.watch",
    work::NAME,
    "crew.ask_person",
    "crew.tell_person",
    "crew.preferences",
];

/// The words of a tool's input that pick its crew call.
const PICKS: [&str; 3] = ["action", "decision", "kind"];

/// The fields of a local boss's tools that reach what a Desk elsewhere
/// keeps for itself: another agent and its DM, the person's logins, tickets, Desk
/// plans, a session handed between engines, a thread of its DM, the
/// person's notifications, several sessions closed at once, and a hold,
/// which names one of the person's directives: it can list none.
const LOCAL_ONLY: [&str; 17] = [
    "agent_id",
    "dm_id",
    "logins",
    "ticket",
    "plan_id",
    "proposal",
    "from",
    "take_on",
    "to",
    "account",
    "thread",
    "notifications",
    "older_than",
    "session_ids",
    "directive_id",
    "until",
    "hold_met",
];

/// The fields of a local boss's waits a boss of a Desk elsewhere isn't
/// offered: a wait on GitHub, read on this hub as the person, is past what
/// the group's engines show it ([`time_only`]), and a session it is for is
/// an engine's, not this hub's.
const WATCH_LOCAL_ONLY: [&str; 6] = [
    "repo",
    "number",
    "until_merged",
    "run_id",
    "branch",
    "session_id",
];

/// The tools of the boss `conversation` is, for `person`, its turns run on
/// `state`.
pub(crate) fn for_conversation(
    state: &Arc<GatewayState>,
    store: &Arc<dyn BossStore>,
    conversation: &BossConversation,
    person: Uuid,
    group: &str,
) -> Vec<Arc<dyn Tool>> {
    let mut engines: Vec<String> =
        links::group_links(state, person, &conversation.agent, &conversation.group_key)
            .unwrap_or_default()
            .into_iter()
            .map(|l| l.engine_name)
            .collect();
    engines.sort();
    engines.dedup();
    NAMES
        .iter()
        .map(|&name| -> Arc<dyn Tool> {
            match name {
                work::NAME => Arc::new(WorkTool::new(store.clone(), &conversation.agent)),
                _ => Arc::new(RemoteTool {
                    name,
                    state: Arc::downgrade(state),
                    store: store.clone(),
                    key: super::key_of(person, &conversation.agent, &conversation.group_key),
                    person,
                    group: group.to_string(),
                    engines: engines.clone(),
                }),
            }
        })
        .collect()
}

/// What the tool `name` makes of `input`: the crew call it is.
fn call_of(name: &str, input: &Value) -> Result<Call, String> {
    match name {
        "crew.ask_person" => Ok(Call::Act("crew.escalate", input.clone())),
        _ => route(name, input),
    }
}

/// Whether an engine serves the crew call named `call`; the rich blocks its
/// own chat draws are read here.
fn call_served(call: &str) -> bool {
    call == crate::desk_crew::rich::NAME
        || SERVED_READ.contains(&call)
        || SERVED_ACT.contains(&call)
}

/// Whether an engine serves the crew call `call` is, or it is the boss's
/// own, as the rich blocks its own chat draws are.
fn served(call: &Call) -> bool {
    match call {
        Call::Read(crate::desk_crew::rich::NAME, _) => true,
        Call::Read(c, _) => SERVED_READ.contains(c),
        Call::Act(c, _) => SERVED_ACT.contains(c),
        Call::Sessions { .. }
        | Call::Own(..)
        | Call::Tell { .. }
        | Call::Roundup(_)
        | Call::React { .. } => true,
    }
}

/// One tool of a boss of a Desk elsewhere.
struct RemoteTool {
    name: &'static str,
    state: Weak<GatewayState>,
    store: Arc<dyn BossStore>,
    key: BossKey,
    person: Uuid,
    group: String,
    /// The group's engines as the turn began, for the schema.
    engines: Vec<String>,
}

impl RemoteTool {
    async fn run(&self, state: &Arc<GatewayState>, input: Value) -> Result<Value, String> {
        let call = call_of(self.name, &input)?;
        if self.name == "crew.preferences" {
            return match &call {
                Call::Own(cadence_tool::NAME, input) | Call::Act(cadence_tool::NAME, input) => {
                    self.updates(state, input).await
                }
                Call::Own(asks_in_tool::NAME, input) => self.asks_in(state, input).await,
                _ => Err("Nothing was done: a boss of a Desk elsewhere keeps only how and when it updates the person (of: updates) and where an agent's approval requests open (of: approvals).".into()),
            };
        }
        if !served(&call) {
            let doing = match &call {
                Call::Act(c, _) | Call::Read(c, _) => plainly(c),
                _ => "do that",
            };
            return Err(format!(
                "Nothing was done: a boss can't {doing} for a Desk elsewhere."
            ));
        }
        match call {
            Call::Sessions { .. } => Ok(self.everywhere(state, "crew.overview", json!({})).await),
            Call::Read(crate::desk_crew::rich::NAME, _) => state
                .registry
                .get(&self.key.agent)
                .map(|service| crate::desk_crew::rich::guide(&service))
                .ok_or_else(|| "Not read: this boss isn't serving now.".to_string()),
            Call::Read(tool, input) => self.sent(state, tool, input).await,
            Call::Act(tool, mut input) => {
                let since = self.store.now().await.map_err(unread)?;
                let c = self.conversation().await?;
                if self.name == "crew.start" {
                    let named = input["name"].as_str();
                    crate::boss::work::asks::named_for_start(self.store.as_ref(), &c, named)
                        .await?;
                }
                let engine = classic::aim(tool, &mut input)?;
                let about: Vec<String> = match (&engine, input["session_id"].as_str()) {
                    (Some(engine), Some(id)) => vec![format!("session:{engine}/{id}")],
                    _ => Vec::new(),
                };
                match newer_word::check(self.store.as_ref(), c.id, since, &about).await {
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "the person's newer words couldn't be read");
                        Err("Not done: Desk couldn't read whether the person spoke since; try again in a moment.".into())
                    }
                    Ok(Some(words)) => Err(newer_word::said(
                        &self.person_name(state),
                        &words.iter().collect::<Vec<_>>(),
                    )),
                    Ok(None) => self.on(state, engine, tool, input).await,
                }
            }
            Call::Own(tool, input) => {
                time_only(tool, &input)?;
                crate::boss::watch::tool(
                    self.store.as_ref(),
                    &self.key.agent,
                    tool,
                    None,
                    &input,
                    chrono_tz::UTC,
                )
                .await
            }
            Call::Tell {
                text,
                kind,
                done,
                about,
                ..
            } => {
                let c = self.conversation().await?;
                let told = Telling {
                    text: text.clone(),
                    kind,
                    done,
                    named: &[],
                    answer: None,
                    about: about.as_deref(),
                };
                let posted = tell(state, self.store.as_ref(), &c, told).await?;
                let tell = waits::Tell {
                    text: &text,
                    names: &[],
                    about: about.as_deref(),
                    kind,
                    done,
                    place: None,
                };
                waits::told(self.store.as_ref(), &c, &tell).await;
                Ok(posted)
            }
            Call::Roundup(written) => {
                let c = self.conversation().await?;
                let bosses = state
                    .boss
                    .clone()
                    .ok_or("Not posted: this hub isn't serving bosses now.")?;
                let hands = RemoteHands::new(state, bosses);
                roundup::by_boss(self.store.as_ref(), &hands, &c, &written)
                    .await
                    .map(Value::from)
            }
            Call::React { .. } => {
                Err("Not reacted: a Desk elsewhere shows no reaction; say it with crew.tell_person if it needs saying.".into())
            }
        }
    }

    /// `tool` with `input`, sent to the engine it names.
    async fn sent(
        &self,
        state: &GatewayState,
        tool: &str,
        mut input: Value,
    ) -> Result<Value, String> {
        let engine = classic::aim(tool, &mut input)?;
        self.on(state, engine, tool, input).await
    }

    /// `tool` with `input` on `engine`, or on every engine of the group.
    async fn on(
        &self,
        state: &GatewayState,
        engine: Option<String>,
        tool: &str,
        input: Value,
    ) -> Result<Value, String> {
        let Some(engine) = engine else {
            return Ok(self.everywhere(state, tool, input).await);
        };
        let link = self
            .links(state)
            .into_iter()
            .find(|l| l.engine_name == engine)
            .ok_or("That isn't one of this group's engines: crew.sessions names them.")?;
        let result = state
            .uplinks
            .reach(state, self.call(link.link_id, tool, input.clone()))
            .await
            .map_err(|u| unreached(&engine, u))?;
        let going = result
            .as_ref()
            .ok()
            .filter(|done| merge::status(done) == "ok")
            .and_then(|done| {
                let body = match &done["body"] {
                    Value::String(said) => serde_json::from_str(said).unwrap_or_default(),
                    body => body.clone(),
                };
                Going::by_call(tool, &input, &body, Some(engine.as_str()))
            });
        if going.is_some() {
            match self.conversation().await {
                Ok(c) => waits::set_going(self.store.as_ref(), &c, going).await,
                Err(why) => {
                    tracing::warn!(%why, "the requests a session was set to work for weren't left waiting on it")
                }
            }
        }
        Ok(merge::answer(&engine, result))
    }

    /// `tool` with `input` on every engine of the group, their answers
    /// merged; an engine not connected anywhere is named as such.
    async fn everywhere(&self, state: &GatewayState, tool: &str, input: Value) -> Value {
        let asks = self.links(state).into_iter().map(|l| {
            let call = self.call(l.link_id, tool, input.clone());
            async move { (l.engine_name, state.uplinks.reach(state, call).await) }
        });
        let (reached, offline): (Vec<_>, Vec<_>) = futures::future::join_all(asks)
            .await
            .into_iter()
            .partition(|(_, r)| !matches!(r, Err(Unreached::Offline)));
        let reached = reached
            .into_iter()
            .map(|(engine, r)| {
                let r = r.unwrap_or_else(|u| Err(unreached(&engine, u)));
                (engine, r)
            })
            .collect();
        let mut offline: Vec<String> = offline.into_iter().map(|(e, _)| e).collect();
        offline.sort();
        offline.dedup();
        merge::merge(reached, offline)
    }

    /// The group's live links for this boss and person.
    fn links(&self, state: &GatewayState) -> Vec<workforce_identity::remote_mcp_token::DeskLink> {
        links::group_links(state, self.person, &self.key.agent, &self.key.scope).unwrap_or_default()
    }

    fn call(&self, link: Uuid, tool: &str, input: Value) -> LinkCall {
        LinkCall {
            id: Uuid::new_v4(),
            link,
            person: self.person,
            agent: self.key.agent.clone(),
            group_key: self.key.scope.clone(),
            tool: tool.to_string(),
            input,
        }
    }

    /// `crew.preferences of: updates` in the person's conversation: their
    /// settings said or their roundup asked for, or changed in their own
    /// row, over its owner's, on their own word this turn.
    async fn updates(&self, state: &Arc<GatewayState>, input: &Value) -> Result<Value, String> {
        let c = self.conversation().await?;
        let bosses = state
            .boss
            .clone()
            .ok_or("Nothing was done: this hub isn't serving bosses now.")?;
        let hands = RemoteHands::new(state, bosses.clone());
        if cadence_tool::changes(input)?.is_empty() {
            return updates::said(&bosses, &hands, &c, input).await;
        }
        if !updates::heard(self.store.as_ref(), &c).await {
            return Err("Not changed: only the person changes how you tell them things, in a message of their own. If they just asked, ask them to say it again; else tell them what you'd change.".into());
        }
        let (base, _) = hands
            .updates(&c)
            .ok_or("Not changed: you no longer run this conversation.")?;
        updates::set(&bosses, &Kept::Row { base }, Some(&c), input, SetBy::Chat)
            .await
            .map(|cadence| updates::changed(&cadence))
            .map_err(String::from)
    }

    /// `crew.preferences of: approvals` in the person's conversation: where
    /// an agent's asks from its jobs and monitors open, for an agent the
    /// person may change, or changed on their own word this turn.
    async fn asks_in(&self, state: &Arc<GatewayState>, input: &Value) -> Result<Value, String> {
        let c = self.conversation().await?;
        let agent = asks_in_tool::agent_of(input)?;
        let by = By {
            person: Some(&self.key.person),
            admin: false,
            via: "boss",
        };
        let service = state
            .registry
            .get(agent)
            .filter(|service| may_flip(service, &by))
            .ok_or_else(|| {
                format!(
                    "Nothing was done: {agent} isn't an agent on this hub the person can change."
                )
            })?;
        let theirs = updates::heard(self.store.as_ref(), &c).await;
        asks_in_tool::answer(
            &service,
            state.def_store.as_deref(),
            input,
            Some(&self.key.person),
            theirs,
        )
        .await
    }

    /// The conversation whose turn this is, when it is this boss's over
    /// this group.
    async fn conversation(&self) -> Result<Conversation, String> {
        crate::boss::this_turns(self.store.as_ref())
            .await
            .map_err(unread)?
            .filter(|c| c.key == self.key)
            .ok_or_else(|| "Nothing was done: this turn isn't one of your conversation's.".into())
    }

    fn person_name(&self, state: &GatewayState) -> String {
        crate::desk_surface::person_name(state.identity_store.as_ref(), &self.key.person)
            .unwrap_or_else(|| "The person you work for".into())
    }

    /// What a turn with nobody there asks the person before `input` runs:
    /// exactly the calls a classic boss's wake turn asks of them, those that
    /// start work ([`classic::WAKE_HELD`]).
    fn held(&self, input: &Value) -> Option<String> {
        let unattended = workforce_agent::runner::CURRENT_AUTOMATED_ORIGIN
            .try_with(|o| o == crate::boss_links::wake::ORIGIN)
            .unwrap_or(false);
        let starting = match call_of(self.name, input) {
            Ok(Call::Act(call, _)) if classic::WAKE_HELD.contains(&call) => Some(call),
            _ => None,
        };
        starting.filter(|_| unattended).map(|call| {
            format!(
                "{} wants to {} from {}'s boss conversation while you're away: it starts work, \
                 so it runs only if you allow it, this once.",
                self.key.agent,
                plainly(call),
                self.group
            )
        })
    }
}

/// What a boss of a Desk elsewhere tells its person: `text`, of `kind`
/// when it isn't their answer, finishing what they asked this turn when
/// `done`, those of their asks `named` when it names any, else the open one
/// it is `about` when its turn heard none ([`deliver::asked_about`]). A
/// turn's reply is their `answer`, posted as the id it names once however
/// often it is told, never held by their settings.
pub(crate) struct Telling<'a> {
    pub text: String,
    pub kind: Option<workforce_desk::update_write::EventKind>,
    pub done: bool,
    pub named: &'a [Uuid],
    pub answer: Option<crate::desk_surface::Once<'a>>,
    pub about: Option<&'a str>,
}

/// Tells `c`'s person `told` where their Desk elsewhere shows `c`: what the
/// boss's tell, and its turn's reply, are answered with.
pub(crate) async fn tell(
    state: &GatewayState,
    store: &dyn BossStore,
    c: &Conversation,
    told: Telling<'_>,
) -> Result<Value, String> {
    const UNTOLD: &str = "Not told: it couldn't be posted just now; try again in a moment.";
    let Telling {
        text,
        kind,
        done,
        named,
        answer,
        about,
    } = told;
    let service = state
        .registry
        .get(&c.key.agent)
        .ok_or("Not told: this boss isn't serving now.")?;
    let unposted = |e: eyre::Report| {
        tracing::warn!(error = %format!("{e:#}"), "a boss's post to the person failed");
        UNTOLD.to_string()
    };
    let posted = match answer {
        Some(once) => crate::desk_surface::posted(&service, &c.key.person, &super::target(c), once)
            .map_err(unposted)?,
        None => false,
    };
    let given = match answer {
        Some(_) => None,
        None => crate::boss::dm::last_given(store, c.id, None)
            .await
            .map_err(unposted)?,
    };
    let heard = given
        .as_ref()
        .is_some_and(|n| crate::boss::work::asks::given_this_turn(c, n));
    let about_ask: Vec<Uuid> = match (heard, named.is_empty(), answer) {
        (false, true, None) => deliver::asked_about(store, c, about)
            .await?
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    let named = match about_ask.is_empty() {
        true => named,
        false => about_ask.as_slice(),
    };
    let answers = heard || answer.is_some() || !named.is_empty();
    let passing = match posted {
        true => deliver::Passing {
            text,
            roundup: false,
        },
        false => {
            deliver::passing(
                store,
                service.sessions.as_ref(),
                c,
                (&text, kind),
                (answers, given.as_ref(), named),
                about,
                |_| None,
            )
            .await?
        }
    };
    let word = Word {
        text: passing.text,
        thread: None,
        saying: match answer {
            Some(_) => Saying::Answer,
            None => deliver::telling(answers, kind),
        },
        event: c.latest_turn(),
    };
    let delivered = super::told(
        state,
        store,
        &service,
        c,
        (&word, passing.roundup),
        Some(c.latest_turn()),
        answer,
    )
    .await
    .map_err(unposted)?;
    if let Some(unsent) = delivered.unsent(service.config.user_timezone()) {
        return Ok(deliver::unsent_answer(unsent));
    }
    let said = crate::boss::work::asks::told_naming(
        store,
        c,
        "Told the person.".into(),
        done,
        None,
        named,
    )
    .await;
    Ok(json!({ "told": said, (crate::boss::person::LANDED): crate::boss::person::DM }))
}

/// Refuses a wait `tool` would start on anything but a time: GitHub is read
/// for a wait as the person on this hub, where a classic boss of a Desk
/// elsewhere never reads it.
fn time_only(tool: &str, input: &Value) -> Result<(), String> {
    use crate::boss::{store::WatchKind, watch};
    match tool == watch::WATCH && watch::asked(input).is_ok_and(|a| a.kind != WatchKind::Time) {
        true => Err(
            "Nothing was done: a boss of a Desk elsewhere waits only on a time. \
                     You hear how a pull request or a run goes only when its session \
                     says so: to look again, start a wait with crew.watch (minutes)."
                .into(),
        ),
        false => Ok(()),
    }
}

/// What the boss is told when `engine` wasn't reached.
fn unreached(engine: &str, why: Unreached) -> String {
    match why {
        Unreached::Offline => {
            format!("{engine} isn't connected now (asleep, or Desk closed there).")
        }
        Unreached::Late => {
            format!("{engine} didn't answer in time; what it did, if anything, is in its activity.")
        }
    }
}

fn unread(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's conversation couldn't be read");
    "Nothing was done: your conversation couldn't be read just now; try again in a moment.".into()
}

/// The input `name` takes from a boss of a Desk elsewhere: a local boss's,
/// with sessions named `<engine>/<id>`, an engine to start on, and only the
/// words an engine serves.
fn input_schema(name: &str, engines: &[String]) -> Value {
    if name == "crew.ask_person" {
        // A classic boss's input, naming the tools this one has.
        let mut s = classic::schema("crew.escalate", engines);
        all_in_its_words(&mut s);
        return s;
    }
    if name == "crew.preferences" {
        let mut s = cadence_tool::schema();
        s["properties"]["of"] = json!({ "type": "string", "enum": ["updates", "approvals"], "description": "How and when you update the person, or where an agent's approval requests from its jobs and monitors open" });
        let asks_in = asks_in_tool::schema();
        for key in ["agent", "asks_in"] {
            s["properties"][key] = asks_in["properties"][key].clone();
        }
        s["required"] = json!(["of"]);
        return s;
    }
    let mut s = schema_served(name, workforce_desk::engine::startable, call_served);
    let session = json!({ "type": "string", "description": "A session as crew.sessions names it: <engine>/<id>" });
    if let Some(props) = s["properties"].as_object_mut() {
        for key in LOCAL_ONLY {
            props.remove(key);
        }
        if name == "crew.watch" {
            for key in WATCH_LOCAL_ONLY {
                props.remove(key);
            }
        }
        // It has no list of its assignments: a refusal names the one it means.
        if let Some(replaces) = props.get_mut("replaces") {
            replaces["description"] = json!("The assignment (a:…, as a refusal names it) this takes over, with its job: its holder is told to stand down first, and this waits until it answers when it may have started");
        }
        // It closes none: what the field says a local boss may do then.
        if let Some(done) = props.get_mut("done").filter(|_| name == "crew.control") {
            done["description"] = json!("release: true only when the session's work is finished");
        }
        for key in ["session_id", "subject_id"] {
            if props.contains_key(key) {
                props.insert(key.into(), session.clone());
            }
        }
        for pick in PICKS {
            if let Some(Value::Array(words)) = props.get_mut(pick).and_then(|p| p.get_mut("enum")) {
                words.retain(
                    |w| !matches!(call_of(name, &json!({ pick: w })), Ok(c) if !served(&c)),
                );
            }
        }
        if name == "crew.start" {
            props.insert(
                "on".into(),
                json!({ "type": "string", "enum": engines, "description": "The engine to start it on, as crew.sessions names it" }),
            );
            if let Some(kind) = props.get_mut("engine").and_then(Value::as_object_mut) {
                kind.insert(
                    "description".into(),
                    json!("Claude Code or Codex: the kind of session to start"),
                );
            }
        }
    }
    if name == "crew.start" {
        if let Some(Value::Array(required)) = s.get_mut("required") {
            required.push(json!("on"));
        }
    }
    s
}

/// What each tool does, as a boss of a Desk elsewhere reads it.
fn describe(name: &str) -> &'static str {
    match name {
        "crew.sessions" => "The group's sessions on each of its engines (the machines its person's Desk links you to): what each is doing and asks (with approval ids), since when, and whether you run it. An engine that isn't connected now says so. Name a session from here on as <engine>/<id>.",
        "crew.read" => "One session in depth (session_id: <engine>/<id>): its last prompt, reply, pending request and terminal; facet for more, as far as the person lets you see it. rich_output: true gives the syntax of the rich blocks this chat draws (tables, charts, forms and the others): read it before you write one.",
        "crew.start" => "Start a real session on one of the group's engines (on), in one of the group's folders there, with a goal: the person sees it, can type into it and take it over, and you run it from the start. engine says Claude Code or Codex. The engine decides whether you may, and how many you run at once.",
        "crew.send" => "Send a session (session_id: <engine>/<id>) a short message: a check-in, a hint, a correction; with reply_to (a question's message id), your answer to what it asked you. The result says where it stands.",
        "crew.control" => "Act on a session (session_id: <engine>/<id>): stop, interrupt, resume, restart (prompt optional) or release (let the person run it). Its engine decides whether you may.",
        "crew.decide" => "Answer a session's permission request (session_id: <engine>/<id>, approval_id from crew.sessions): allow or deny, with reason. Its engine decides whether you may.",
        "crew.watch" => "Your background waits: start one on a time (minutes from now, with note: why, and what you'll do), list them, or end one (watch_id). Its end comes back to you as a notice.",
        "crew.ask_person" => "Give a question a session asked you to the person (on: the engine it is on; message_id: the question's): say why in reason, offer answers in options, and draft one in draft if you can. For what only they can decide.",
        "crew.tell_person" => "Tell the person something in your conversation with them, in your own words (text): your answer to what they wrote, what finished, what you decided, what waits on them. It reaches them the moment you call it. Your other words reach no one, except those you end a turn that carries their words alone with, which reach them as your reply: so tell them now what can't wait for that, what a turn without their words has for them, and your answer in a turn that carries other notices beside their words.",
        "crew.preferences" => "How and when you update the person (of: updates): with nothing else, their settings, the next roundup and what waits for it; roundup_now: true sends their roundup now. Change them only when they say so in their own message to you: a preset (as_it_happens, balanced, roundups_only, very_quiet), or any of needs_you, problems, finished, progress, routine and stopped (right_away, roundup, ask; needs_you ask is Off), roundup (30m, 1h, 2h, meals, never), quiet_hours (\"22:00-07:00\", or \"\" for none), quiet_needs_you, decisions (important, important_right_away, all, ask), also_to (desk, slack, iphone) and working_notes (off, important, all). They are the person's own, kept over the group's boss's; then tell them in one line what you changed. Where an agent's approval requests from its jobs and monitors open (of: approvals, agent: its id, asks_in: boss or agent) reads with no asks_in, and changes only when they say so in their own message to you.",
        _ => "",
    }
}

#[async_trait]
impl Tool for RemoteTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        describe(self.name)
    }

    fn input_schema(&self) -> Value {
        input_schema(self.name, &self.engines)
    }

    fn approval_requirement_for(&self, input: &Value) -> Option<String> {
        self.held(input)
    }

    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        let started = Instant::now();
        let ran = match self.state.upgrade() {
            Some(state) => self.run(&state, input).await,
            None => Err("This hub isn't serving bosses now.".into()),
        };
        let ms = started.elapsed().as_millis() as u64;
        Ok(match ran {
            Ok(v) => ToolResult::success(v, ms),
            Err(e) => ToolResult::failure(e, ms),
        })
    }

    /// Each engine decides every call under the person's grant there: the
    /// person's standing choice for every call.
    fn standing_choice(&self, _input: &Value) -> bool {
        true
    }

    fn reach(&self, input: &Value) -> Option<Reach> {
        match call_of(self.name, input).ok()? {
            Call::Read(..) | Call::Sessions { .. } => Some(Reach::Reads),
            Call::Own(..) => Some(Reach::Stays),
            Call::Act(..) | Call::Tell { .. } | Call::Roundup(_) | Call::React { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests;
