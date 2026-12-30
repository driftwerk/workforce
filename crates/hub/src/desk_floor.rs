//! The floor as the hub composes it for a person: their turns from the
//! log, live or not by who still runs them, named as they are now; the
//! needs they make, less those they set aside; their plans' readings; and
//! the routes that read and answer them (`GET /api/desk/floor`,
//! `POST /api/desk/needs/decide`, `POST /api/desk/needs/aside` and its
//! `undo`, `GET /api/desk/usage`, `POST /api/desk/usage/check`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::channels::desk::{DeskPlace, DeskSignal, DeskSpeaker, DeskTurnContext};
use workforce_common::channels::{is_platform, DESK_CHANNEL};
use workforce_common::subscription::{is_automated_source, split_per_user_key, SubscriptionKind};
use workforce_common::usage::{LoginRef, PlanKind, Reading, Window};
use workforce_core::policy::PermissionChoice;
use workforce_desk::crew::{By, PartyKind};
use workforce_desk::engine::{Engine, SignIns};
use workforce_desk::floor::{
    self, Answer, DecideRef, Need, NeedKind, Place, Scope, Subject, Turn, Who,
};
use workforce_desk::memory::Redactor;
use workforce_desk::model::Decision;
use workforce_desk::needs_aside::{self, Marks, Outcome, Why};
use workforce_desk::phone::{Phone, PhoneRefused};
use workforce_desk::shown_request::{hide_in, hide_in_detail};
use workforce_desk::{Desk, DeskError};
use workforce_identity::store::IdentityStore;

use crate::approvals::resume::APPROVAL_DIRECTIVE;
use crate::approvals::{PendingApproval, PendingApprovalStore};
use crate::desk_crew::CHECK_IN;
use crate::desk_phones::approvals::{foretold, may_decide};
use crate::desk_phones::caller_of;
use crate::floor::plan_reads::{PlanReads, Readings};
use crate::floor::Installed;
use crate::gateway::{owns_session, AuthFailure, CallerContext, GatewayState};
use crate::hub_core::logins::resolve::held;
use crate::slack_manager::RESUME_PROMPT;

/// What an agent's turn came in as.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Origin<'a> {
    pub channel: &'a str,
    pub user: &'a str,
    pub run_as: Option<&'a str>,
    pub message: &'a str,
    pub channel_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    /// The Desk turn it is, when Desk asked it.
    pub desk: Option<&'a DeskTurnContext>,
    /// Where on Desk a run made there answers (a job, a workflow step).
    pub answers_to: Option<&'a DeskPlace>,
}

impl Origin<'_> {
    /// Whose work it is: who it runs as, else who sent it.
    pub(crate) fn owner(&self) -> &str {
        self.run_as.unwrap_or(self.user)
    }
}

/// Where in Desk something said at `place` is found. A room an older Desk
/// knows only by its slug has no id to open, and its answers go to the DM.
pub(crate) fn place_in_desk(place: &DeskPlace) -> Place {
    match place {
        DeskPlace::Dm { thread } => Place::Dm {
            thread: thread.clone(),
        },
        DeskPlace::LegacyRoom { .. } => Place::DM,
        DeskPlace::Room { room, thread, .. } => Place::Room {
            room: *room,
            thread: *thread,
        },
        DeskPlace::Call => Place::Call,
    }
}

/// Where a turn, and anything it asks, can be found.
pub(crate) fn place_of(o: &Origin<'_>) -> Place {
    if let Some(place) = o.desk.map(|d| &d.turn.place).or(o.answers_to) {
        return place_in_desk(place);
    }
    if o.channel == DESK_CHANNEL {
        return Place::DM;
    }
    if is_platform(o.channel, "slack") {
        let mut key = o.channel.split(':').skip(1);
        let team = key.next().filter(|t| !t.is_empty()).map(str::to_string);
        if let Some(channel) = o.channel_id.or_else(|| key.next()) {
            return Place::Slack {
                team,
                channel: channel.to_string(),
                thread: o.thread_id.map(str::to_string),
            };
        }
    }
    Place::Elsewhere
}

/// Whether the person started the turn themselves, which settles what the
/// agent asked them: not a scheduled job, a workflow step, another agent's
/// hand-off, Desk's own check-in, a turn resumed after a restart, a pass the
/// hub carries their request on in, or one resumed once an approval it asked
/// for was decided.
pub(crate) fn by_person_of(o: &Origin<'_>) -> bool {
    asked_by_person(o.desk, o.user, o.message)
}

/// [`by_person_of`] for a turn `user` takes on `message`, in the Desk turn
/// `desk` when Desk asked it.
pub(crate) fn asked_by_person(desk: Option<&DeskTurnContext>, user: &str, message: &str) -> bool {
    desk.is_none_or(|d| d.turn.speaker == DeskSpeaker::Person)
        && !is_automated_source(user)
        && !user.starts_with("agent:")
        && !user.starts_with("system")
        && !message.starts_with(RESUME_PROMPT)
        && !crate::turn_loop::carry_on::is_pass(message)
        && !message.starts_with(APPROVAL_DIRECTIVE)
        && !message.starts_with(CHECK_IN)
}

/// Whether `identity` holds this hub: on a hub running Desk, its sessions
/// are the person's who administers it, however they connect (the Desk app
/// reads its own hub with its device). In a [talk](workforce_agent::talk)
/// nobody does: it has a member's powers at most.
pub(crate) fn holds_the_hub(
    identities: Option<&Arc<dyn IdentityStore>>,
    has_desk: bool,
    identity: Option<&str>,
) -> bool {
    has_desk && holder_read(identities, identity).unwrap_or(false)
}

/// [`holds_the_hub`] on a hub running Desk; an error when who `identity` is
/// can't be read.
pub(crate) fn holder_read(
    identities: Option<&Arc<dyn IdentityStore>>,
    identity: Option<&str>,
) -> eyre::Result<bool> {
    if workforce_agent::talk::in_talk() {
        return Ok(false);
    }
    let Some((id, store)) = identity
        .and_then(|id| Uuid::parse_str(id).ok())
        .zip(identities)
    else {
        return Ok(false);
    };
    let who = store.get_by_id(id)?;
    Ok(who.is_some_and(|i| crate::authz::is_effective_admin(i.role, i.status)))
}

/// Who the floor is read for: a person (their identity, else their paired
/// device), and whether this hub is theirs, with its Desk sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloorCaller {
    pub id: String,
    pub personal: bool,
}

/// Why a request names no one the floor can be read for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    Unauthorized,
    Unavailable,
}

impl FloorCaller {
    /// `holds`: whether the caller's identity holds the hub
    /// ([`holds_the_hub`]).
    fn of(caller: &CallerContext, holds: bool) -> Result<Self, Refused> {
        match caller.auth_failure {
            Some(AuthFailure::InvalidCredentials) => return Err(Refused::Unauthorized),
            Some(AuthFailure::StoreError) => return Err(Refused::Unavailable),
            None => {}
        }
        let id = caller
            .identity_id
            .clone()
            .or_else(|| caller.device_id.clone())
            .ok_or(Refused::Unauthorized)?;
        Ok(Self {
            id,
            personal: holds,
        })
    }

    fn scope(&self) -> Scope {
        Scope {
            owner: self.id.clone(),
            personal: self.personal,
        }
    }
}

/// What the floor reads from: the hub's store, its Desk when it runs one,
/// and what reads its ChatGPT logins' plans when it serves agents.
#[derive(Clone)]
pub struct Sources {
    floor: Installed,
    desk: Arc<dyn Fn() -> Option<Desk> + Send + Sync>,
    reads: Option<Arc<PlanReads>>,
}

impl Sources {
    pub fn new(floor: Installed, desk: Arc<dyn Fn() -> Option<Desk> + Send + Sync>) -> Self {
        Self {
            floor,
            desk,
            reads: None,
        }
    }

    /// The same, reading the hub's ChatGPT logins' plans with `reads`.
    pub fn with_reads(self, reads: Arc<PlanReads>) -> Self {
        Self {
            reads: Some(reads),
            ..self
        }
    }

    /// The hub's own, once its store is open.
    pub fn installed() -> Option<Self> {
        crate::floor::installed().map(|floor| {
            Self::new(
                floor.clone(),
                Arc::new(|| crate::desk_driver::desk().cloned()),
            )
        })
    }

    /// The same, reading `state`'s ChatGPT logins' plans on its leader until
    /// `cancel`, when it serves agents.
    pub fn reading_plans(self, state: &Arc<GatewayState>, cancel: CancellationToken) -> Self {
        let Some(host) = state.registry.host() else {
            return self;
        };
        let logins = {
            let state = Arc::clone(state);
            Arc::new(move || {
                held(
                    SubscriptionKind::ChatGpt,
                    &crate::gateway::login_vaults(&state),
                    state.vault.as_ref(),
                )
            })
        };
        let reads = PlanReads::new(
            host.subscriptions().chatgpt().clone(),
            Arc::clone(&host.leader_gate),
            Arc::clone(&self.floor.store) as Arc<dyn Readings>,
            logins,
        );
        tokio::spawn(Arc::clone(&reads).run(cancel));
        self.with_reads(reads)
    }
}

/// What says which open turns still run: the sessions' live turn tokens,
/// the instances still running, and the Desk turns open now.
#[derive(Debug, Default)]
struct Running {
    tokens: HashMap<String, String>,
    alive: HashSet<String>,
    desk: HashSet<Uuid>,
}

/// Whether an open turn still runs. An agent's turn with a session record
/// runs while that record's token is its own on a live instance; one
/// without runs while its instance does. A Desk session's runs while the
/// desk has it open.
fn runs(t: &Turn, r: &Running) -> bool {
    match &t.subject {
        Subject::Session { .. } => r.desk.contains(&t.id),
        Subject::Agent { session_id, .. } => match &t.token {
            Some(token) => r.tokens.get(session_id) == Some(token),
            None => t.instance.as_ref().is_some_and(|i| r.alive.contains(i)),
        },
    }
}

async fn running(state: &GatewayState, sources: &Sources, turns: &[Turn]) -> eyre::Result<Running> {
    let open: Vec<&Turn> = turns.iter().filter(|t| t.ended_at.is_none()).collect();
    let mut by_agent: HashMap<&str, Vec<String>> = HashMap::new();
    open.iter().for_each(|t| {
        if let (
            Subject::Agent {
                agent_id,
                session_id,
            },
            Some(_),
        ) = (&t.subject, &t.token)
        {
            by_agent
                .entry(agent_id.as_str())
                .or_default()
                .push(session_id.clone());
        }
    });
    let mut tokens = HashMap::new();
    for (agent, sessions) in by_agent {
        let Some(service) = state.registry.get(agent) else {
            continue;
        };
        let store = Arc::clone(&service.sessions);
        let live = tokio::task::spawn_blocking(move || store.live_turns(&sessions)).await??;
        tokens.extend(live);
    }
    let instances: Vec<String> = open
        .iter()
        .filter(|t| t.token.is_none())
        .filter_map(|t| t.instance.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut alive = sources.floor.store.alive(&instances).await?;
    alive.insert(workforce_common::instance::process_instance_id().to_string());
    Ok(Running {
        tokens,
        alive,
        desk: (sources.desk)().map(|d| d.open_turns()).unwrap_or_default(),
    })
}

/// `turns` named as their agents and sessions are called now. What an
/// agent or session that is gone asked is no one's to answer, and is left
/// out; the rest of its work keeps the name it had.
fn named(turns: Vec<Turn>, name: impl Fn(&Subject) -> Option<String>) -> Vec<Turn> {
    turns
        .into_iter()
        .filter_map(|t| match name(&t.subject) {
            Some(name) => Some(Turn { name, ..t }),
            None => (!t.asking()).then_some(t),
        })
        .collect()
}

/// The caller's turns since `since`, every open one and every question
/// still asked, each open one settled by whether it still runs.
pub(crate) async fn turns(
    state: &GatewayState,
    sources: &Sources,
    caller: &FloorCaller,
    since: DateTime<Utc>,
) -> eyre::Result<Vec<Turn>> {
    let logged = sources.floor.log.relevant(&caller.scope(), since).await?;
    let running = running(state, sources, &logged).await?;
    let live: HashSet<Uuid> = logged
        .iter()
        .filter(|t| t.ended_at.is_none() && runs(t, &running))
        .map(|t| t.id)
        .collect();
    let desk = (sources.desk)();
    let settled = floor::settle(logged, &live);
    // A session's wait stands only while the session asks it.
    let settled = match &desk {
        Some(d) => floor::backed(settled, &d.ask_keys()),
        None => settled,
    };
    Ok(named(settled, |subject| match subject {
        Subject::Agent { agent_id, .. } => state
            .registry
            .get(agent_id)
            .map(|s| crate::desk_crew::name_of(&s)),
        Subject::Session { id, .. } => desk
            .as_ref()
            .and_then(|d| d.view(*id).ok())
            .map(|v| v.label().to_string()),
    }))
}

/// Routed approvals waiting on their approver, as one need: a request
/// alone, or the requests of one batch (`rows`, never empty, oldest
/// first) as the action in words with how many. It is asked where its
/// card is, else where the run that asked was made (the DM, when neither
/// is known), by the agent that asked, by its display name.
fn routed_need(
    state: &GatewayState,
    store: &dyn PendingApprovalStore,
    rows: &[PendingApproval],
) -> Need {
    let row = &rows[0];
    let (name, view) = crate::approvals::card::shown(&state.registry, row);
    let place = row
        .card
        .as_ref()
        .map(|card| place_in_desk(&card.place))
        .or_else(|| {
            crate::approvals::resume::resume_service(&state.registry, row)
                .and_then(|s| s.sessions.find(&row.session_key, &row.requester_id).ok())
                .flatten()
                .and_then(|session| session.desk_origin())
                .map(|target| place_in_desk(&target.place))
        })
        .unwrap_or(Place::DM);
    let chat = row
        .card
        .as_ref()
        .map(|card| card.agent.clone())
        .filter(|agent| *agent != row.agent_id);
    let from = row.source.as_ref().map(|source| source.said());
    let (id, ask, at) = match (rows, &row.batch) {
        (rows, Some(batch)) if rows.len() > 1 => (
            format!("batch:{batch}"),
            view.action.sentence(rows.len()),
            DecideRef::Batch {
                batch: batch.clone(),
                request_ids: rows.iter().map(|r| r.request_id.clone()).collect(),
                chat,
                from,
            },
        ),
        _ => (
            format!("routed:{}", row.request_id),
            match view.summary().as_str() {
                "" => view.action.sentence(1),
                summary => format!("{}: {summary}", view.action.sentence(1)),
            },
            DecideRef::Routed {
                request_id: row.request_id.clone(),
                chat,
                from,
            },
        ),
    };
    Need {
        why: on_its_own_why(store, row),
        ..Need::new(
            id,
            NeedKind::Approval,
            Who {
                kind: PartyKind::Agent,
                id: row.agent_id.clone(),
                name,
                engine: None,
            },
            ask,
            row.created_at,
            place,
            Answer::Decide { at },
        )
    }
}

/// The routed approvals waiting on `caller` now, one need a batch.
fn routed_needs(
    state: &GatewayState,
    caller: &FloorCaller,
    now: DateTime<Utc>,
) -> eyre::Result<Vec<Need>> {
    let Some(store) = state
        .registry
        .resolve(None)
        .and_then(|svc| svc.pending_approval_store.read().clone())
    else {
        return Ok(Vec::new());
    };
    let batches = store.pending_for(&caller.id, now)?.into_iter().fold(
        Vec::<Vec<PendingApproval>>::new(),
        |mut batches, row| {
            match batches
                .iter_mut()
                .find(|batch| row.batch.is_some() && batch[0].batch == row.batch)
            {
                Some(batch) => batch.push(row),
                None => batches.push(vec![row]),
            }
            batches
        },
    );
    Ok(batches
        .iter()
        .map(|rows| routed_need(state, store.as_ref(), rows))
        .collect())
}

/// How a decision of a routed request came out, as the Floor answers it.
fn routed_answered(
    decided: Result<crate::approvals::decide::Decided, crate::approvals::decide::DecideError>,
) -> eyre::Result<Result<(), Unanswered>> {
    use crate::approvals::decide::{DecideError, Decided};
    match decided {
        Ok(Decided::Resolved(_)) => Ok(Ok(())),
        Ok(Decided::AlreadyResolved(_)) => Ok(Err(Unanswered::AlreadyAnswered)),
        Err(DecideError::NotAnApprover) => Ok(Err(Unanswered::NotYours)),
        Err(DecideError::NotOffered(_)) => Ok(Err(Unanswered::NotOffered)),
        Err(DecideError::Unknown) => Ok(Err(Unanswered::Unknown)),
        Err(DecideError::Failed(e)) => Err(e),
    }
}

/// Why an agent that acts on its own still asks this: the reason of a
/// request kept reminded or offered again, which every ask of a turn acting
/// on its own is (what its never list or a person's rule holds the call
/// for, or that nobody answered it in time); nothing for any other.
fn on_its_own_why(store: &dyn PendingApprovalStore, row: &PendingApproval) -> Option<String> {
    store
        .kept(&row.request_id)
        .inspect_err(|e| tracing::warn!(request = %row.request_id, error = %e, "Couldn't read how an ask is kept"))
        .ok()
        .flatten()
        .map(|_| row.reason.trim().to_string())
        .filter(|reason| !reason.is_empty())
}

/// A change made to `service`'s settings file outside the hub, as a need:
/// the person uses it (Allow) or keeps the saved file (Deny). No turn asks
/// it, so it waits from when the file last changed.
pub(crate) fn config_need(
    agent_id: &str,
    name: String,
    elsewhere: &crate::agent_config_write::Elsewhere,
    since: DateTime<Utc>,
) -> Need {
    let changed = match (elsewhere.sections.as_slice(), elsewhere.details.as_slice()) {
        ([], _) => String::new(),
        (sections, details) => {
            let mut said = format!(" Changed: {}.", sections.join(", "));
            for detail in details {
                said.push_str(&format!(" {detail}."));
            }
            said
        }
    };
    let wait = format!(" Saves for {name} wait until you choose.");
    let ask = if elsewhere.removed {
        format!(
            "{name}'s settings file was removed outside Desk. If you removed it yourself, \
             tap Allow. Allow leaves it removed; Deny puts the saved one back.{wait}"
        )
    } else if elsewhere.loads {
        format!(
            "{name}'s settings file was changed outside Desk, and isn't in use.{changed} If \
             you edited it yourself, tap Allow. Allow uses the new file; Deny keeps the \
             saved one.{wait}"
        )
    } else {
        format!(
            "{name}'s settings file was changed outside Desk to one {name} can't load.\
             {changed} Deny keeps the saved one.{wait}"
        )
    };
    Need::new(
        format!("config:{agent_id}:{}", elsewhere.hash),
        NeedKind::Approval,
        Who {
            kind: PartyKind::Agent,
            id: agent_id.to_string(),
            name,
            engine: None,
        },
        ask,
        since,
        Place::DM,
        Answer::Decide {
            at: DecideRef::Config {
                agent_id: agent_id.to_string(),
                hash: elsewhere.hash.clone(),
            },
        },
    )
}

/// The changes made to agents' settings files outside the hub, for the
/// person who holds it: only they use or discard one.
fn config_needs(state: &GatewayState, caller: &FloorCaller) -> Vec<Need> {
    if !caller.personal {
        return Vec::new();
    }
    state
        .registry
        .all_services()
        .iter()
        .filter_map(|service| {
            let elsewhere = crate::agent_config_write::changed_elsewhere(service)?;
            let since = std::fs::symlink_metadata(
                service
                    .workspace
                    .join(workforce_common::config_files::WORKSPACE_CONFIG),
            )
            .and_then(|meta| meta.modified())
            .map_or_else(|_| Utc::now(), DateTime::<Utc>::from);
            Some(config_need(
                service.agent_id.as_str(),
                crate::desk_crew::name_of(service),
                &elsewhere,
                since,
            ))
        })
        .collect()
}

/// What Desk's breaker holds, for the person who holds the hub: only they
/// let it go on.
fn breaker_needs(sources: &Sources, caller: &FloorCaller) -> Vec<Need> {
    match (sources.desk)() {
        Some(desk) if caller.personal => desk.breaker_needs(),
        _ => Vec::new(),
    }
}

/// The bosses' plans, and changes to them, waiting on the person who holds
/// the Desk: only they approve one.
fn plan_needs(sources: &Sources, caller: &FloorCaller) -> Vec<Need> {
    match (sources.desk)() {
        Some(desk) if caller.personal => desk.plan_needs(),
        _ => Vec::new(),
    }
}

/// Desk Memory nearly or quite out of room, for the person who holds the
/// Desk: only they free room or raise the limit.
fn memory_needs(sources: &Sources, caller: &FloorCaller) -> Vec<Need> {
    match (sources.desk)() {
        Some(desk) if caller.personal => desk.memory_needs(),
        _ => Vec::new(),
    }
}

/// Whether an agent elsewhere may hand the person who holds the Desk's
/// boss requests, asked when one first did: only they say.
async fn hand_needs(sources: &Sources, caller: &FloorCaller) -> Vec<Need> {
    match (sources.desk)() {
        Some(desk) if caller.personal => desk.hand_needs().await,
        _ => Vec::new(),
    }
}

/// The questions sessions asked on the Desk's lines that wait on the
/// person who holds it.
fn line_needs(sources: &Sources, caller: &FloorCaller) -> Vec<Need> {
    match (sources.desk)() {
        Some(desk) if caller.personal => desk.line_needs(),
        _ => Vec::new(),
    }
}

/// The questions sessions asked the person who holds the Desk on its
/// lines, and went ahead without.
fn line_went_ahead(sources: &Sources, caller: &FloorCaller) -> Vec<floor::WentAhead> {
    match (sources.desk)() {
        Some(desk) if caller.personal => desk.line_went_ahead_list(),
        _ => Vec::new(),
    }
}

/// `view` by the person's sidebar, for the person who holds the hub's Desk:
/// each item stamped with the group it is in now and that group's boss, the
/// bosses, the sealed groups, and the open plans. Only this hub's own sessions and agents
/// are stamped: another hub's and a machine's are Desk's to place by their
/// keys in its layout.
pub(crate) async fn by_group(sources: &Sources, caller: &FloorCaller, view: &mut floor::FloorView) {
    let Some(desk) = (sources.desk)().filter(|_| caller.personal) else {
        return;
    };
    desk.stamp_floor(view);
    view.bosses = desk.floor_bosses(view).await;
    // Plans never hold up the Floor: none when they can't be read in time.
    view.plans = match tokio::time::timeout(PLANS_WAIT, desk.floor_plans()).await {
        Ok(Ok(plans)) => plans,
        Ok(Err(e)) => {
            tracing::warn!(target: "floor", error = %e, "reading the plans for the floor failed");
            Vec::new()
        }
        Err(_) => {
            tracing::debug!(target: "floor", "the plans took too long to read for the floor");
            Vec::new()
        }
    };
}

/// How long the Floor waits for the plans.
const PLANS_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// What still needs the person: what their turns wait on and ask, the
/// routed approvals waiting on them, their agents' settings changed
/// outside the hub, and their sessions' questions on Desk's lines. The one
/// source every count is a count of.
fn needs_of(
    state: &GatewayState,
    sources: &Sources,
    caller: &FloorCaller,
    turns: &[Turn],
    hand: Vec<Need>,
    now: DateTime<Utc>,
) -> eyre::Result<Vec<Need>> {
    // What a session its boss has waits on goes to that boss first, never
    // to the person: only what the boss gives them is theirs.
    let desk = (sources.desk)();
    let boss_has = |n: &Need| {
        n.who.kind == workforce_desk::crew::PartyKind::Session
            && (n.id.starts_with("wait:") || n.id.starts_with("question:"))
            && desk
                .as_ref()
                .is_some_and(|d| n.who.id.parse::<Uuid>().is_ok_and(|s| d.boss_has_it(s)))
    };
    Ok(floor::longest_waiting(
        floor::open_needs(turns)
            .into_iter()
            .filter(|n| !boss_has(n))
            .chain(routed_needs(state, caller, now)?)
            .chain(config_needs(state, caller))
            .chain(breaker_needs(sources, caller))
            .chain(plan_needs(sources, caller))
            .chain(line_needs(sources, caller))
            .chain(memory_needs(sources, caller))
            .chain(hand)
            .map(Need::revised)
            .collect(),
    ))
}

/// How far back the floor looks for the last day's finished work.
const RECENT: Duration = Duration::hours(24);

/// What `caller` set aside: nothing when it can't be read, which shows them
/// too much, never too little.
async fn marks_of(sources: &Sources, caller: &FloorCaller) -> Marks {
    sources
        .floor
        .store
        .aside(&caller.id)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(target: "floor", error = %format!("{e:#}"), "reading the needs set aside failed");
            Marks::new()
        })
}

/// What still needs `caller` now, whether they set it aside or not.
pub(crate) async fn open_needs(
    state: &GatewayState,
    sources: &Sources,
    caller: &FloorCaller,
) -> eyre::Result<Vec<Need>> {
    let now = Utc::now();
    needs_of(
        state,
        sources,
        caller,
        &turns(state, sources, caller, now - RECENT).await?,
        hand_needs(sources, caller).await,
        now,
    )
}

/// [`open_needs`] less what `caller` set aside.
pub(crate) async fn listed_needs(
    state: &GatewayState,
    sources: &Sources,
    caller: &FloorCaller,
) -> eyre::Result<Vec<Need>> {
    let open = open_needs(state, sources, caller).await?;
    let marks = marks_of(sources, caller).await;
    Ok(needs_aside::part(open, &marks, Utc::now()).0)
}

struct Routes {
    state: Arc<GatewayState>,
    sources: Option<Sources>,
    /// The phone every request is from, on the routes built for one.
    phone: Option<Phone>,
}

type S = State<Arc<Routes>>;

/// The floor's routes, answering 404 where the hub keeps no floor.
pub fn router(state: Arc<GatewayState>, sources: Option<Sources>) -> Router {
    routes(Routes {
        state,
        sources,
        phone: None,
    })
}

/// [`router`] for `phone`: its person's floor, whatever a request carries.
pub(crate) fn phone_router(
    state: Arc<GatewayState>,
    sources: Option<Sources>,
    phone: Phone,
) -> Router {
    routes(Routes {
        state,
        sources,
        phone: Some(phone),
    })
}

fn routes(routes: Routes) -> Router {
    Router::new()
        .route("/api/desk/floor", get(floor_view))
        .route("/api/desk/needs/aside", post(set_aside))
        .route("/api/desk/needs/aside/undo", post(put_back))
        .route("/api/desk/needs/decide", post(decide))
        .route("/api/desk/usage", get(usage))
        .route("/api/desk/usage/check", post(check_usage))
        .route("/api/desk/usage/work", get(work_usage))
        .with_state(Arc::new(routes))
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

fn failed(e: eyre::Report) -> Response {
    tracing::warn!(target: "floor", error = %format!("{e:#}"), "reading the floor failed");
    refusal(StatusCode::INTERNAL_SERVER_ERROR, "unavailable")
}

fn unsaved(e: eyre::Report) -> Response {
    tracing::warn!(target: "floor", error = %format!("{e:#}"), "saving what a person set aside failed");
    refusal(StatusCode::INTERNAL_SERVER_ERROR, "unavailable")
}

/// The caller and what the floor reads from, or why there are none.
async fn reader(
    routes: &Routes,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(FloorCaller, Sources), Response> {
    let caller = caller_of(&routes.state, routes.phone.as_ref(), headers, token).await;
    let sources = routes.sources.clone();
    let caller =
        floor_caller(&routes.state, sources.as_ref(), &caller).map_err(
            |refused| match refused {
                Refused::Unauthorized => refusal(StatusCode::UNAUTHORIZED, "unauthorized"),
                Refused::Unavailable => refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            },
        )?;
    let sources = sources.ok_or_else(|| refusal(StatusCode::NOT_FOUND, "no_floor"))?;
    Ok((caller, sources))
}

/// Who `caller` is to the floor `sources` keeps.
fn floor_caller(
    state: &GatewayState,
    sources: Option<&Sources>,
    caller: &CallerContext,
) -> Result<FloorCaller, Refused> {
    let has_desk = sources.is_some_and(|s| (s.desk)().is_some());
    let holds = holds_the_hub(
        state.identity_store.as_ref(),
        has_desk,
        caller.identity_id.as_deref(),
    );
    FloorCaller::of(caller, holds)
}

/// The floor as one person reads it, for what the Library's built-in feeds
/// show of it: the same reads, and the same scope, as `/api/desk/floor`'s.
pub(crate) struct PersonFloor<'a> {
    state: &'a GatewayState,
    sources: Sources,
    caller: FloorCaller,
}

impl<'a> PersonFloor<'a> {
    pub(crate) fn of(state: &'a GatewayState, caller: &CallerContext) -> Result<Self, String> {
        let sources = Sources::installed().ok_or_else(|| {
            "This hub keeps no floor, so it has no sessions, needs or plans to show.".to_string()
        })?;
        let caller =
            floor_caller(state, Some(&sources), caller).map_err(|refused| match refused {
                Refused::Unauthorized => "Desk isn't signed in to this hub as anyone.".to_string(),
                Refused::Unavailable => "The hub couldn't check who's asking just now.".to_string(),
            })?;
        Ok(Self {
            state,
            sources,
            caller,
        })
    }

    /// What runs now, for the Sessions feed.
    pub(crate) async fn working(&self, now: DateTime<Utc>) -> eyre::Result<Vec<floor::Work>> {
        Ok(
            view_of(self.state, &self.sources, &self.caller, now - RECENT, now)
                .await?
                .working,
        )
    }

    /// What waits on the person now, less what they set aside.
    pub(crate) async fn needs(&self) -> eyre::Result<Vec<Need>> {
        listed_needs(self.state, &self.sources, &self.caller).await
    }

    /// Their plans' usage, for the Plans feed.
    pub(crate) async fn usage(&self, now: DateTime<Utc>) -> eyre::Result<UsageView> {
        usage_for(self.state, &self.sources, &self.caller, now).await
    }

    /// Each lane of their work since the earliest midnight anywhere, for
    /// Today's timeline.
    pub(crate) async fn lanes(&self, now: DateTime<Utc>) -> eyre::Result<Vec<floor::Lane>> {
        Ok(view_of(
            self.state,
            &self.sources,
            &self.caller,
            now - DAY_REACH,
            now,
        )
        .await?
        .lanes)
    }

    /// The hub's Desk, when this is the person who holds it: what its
    /// Activity log is read through, as `/api/desk/activity` admits only
    /// them.
    pub(crate) fn desk(&self) -> Option<Desk> {
        (self.sources.desk)().filter(|_| self.caller.personal)
    }
}

#[derive(Deserialize)]
struct FloorQuery {
    day: Option<String>,
    token: Option<String>,
}

/// How far before now the person's day may start: a midnight in any
/// timezone, an hour longer on a day DST ends.
pub(crate) const DAY_REACH: Duration = Duration::hours(25);

/// How far the clock of the Desk that names the day may be from the hub's.
const CLOCK_SKEW: Duration = Duration::minutes(5);

/// The person's local midnight, read from `day`.
fn day_of(day: Option<&str>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let day = DateTime::parse_from_rfc3339(day?).ok()?.to_utc();
    (day <= now + CLOCK_SKEW && day >= now - DAY_REACH - CLOCK_SKEW).then_some(day)
}

async fn floor_view(State(r): S, headers: HeaderMap, Query(q): Query<FloorQuery>) -> Response {
    let (caller, sources) = match reader(&r, &headers, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let now = Utc::now();
    let Some(day) = day_of(q.day.as_deref(), now) else {
        return refusal(StatusCode::BAD_REQUEST, "bad_day");
    };
    let read = async {
        let mut view = view_of(&r.state, &sources, &caller, day, now).await?;
        let happening = floor::happening(&view, now);
        view.summary = sources
            .floor
            .gists
            .summary(&caller.scope(), happening, now)
            .await;
        if r.phone.is_none() {
            return Ok(Json(view).into_response());
        }
        let desk = (sources.desk)();
        view.needs = foretold(&r.state.registry, desk.as_ref(), view.needs).await;
        let told = tokio::task::spawn_blocking(move || {
            let mut view = serde_json::to_value(view)?;
            hide_in_floor(&mut view, desk.as_ref().and_then(Desk::redactor));
            eyre::Ok(Json(view).into_response())
        });
        told.await?
    };
    let read: eyre::Result<Response> = read.await;
    read.unwrap_or_else(failed)
}

/// Hides the secrets in a floor's `view`: in what its sessions are called and
/// say, in its summary, and in its plans. What an agent asks stays as its own
/// approvals show it.
fn hide_in_floor(view: &mut Value, redactor: Option<&dyn Redactor>) {
    let hide = |of: &mut Value, said: &[&str]| {
        for said in said {
            if let Some(said) = of.pointer_mut(said) {
                hide_in(said, redactor);
            }
        }
    };
    hide(view, &["/summary/text"]);
    for list in [
        "needs",
        "setAside",
        "wentAhead",
        "working",
        "done",
        "lanes",
        "plans",
    ] {
        let items = view.get_mut(list).and_then(Value::as_array_mut);
        for item in items.into_iter().flatten() {
            if list == "plans" {
                hide(item, &["/goal", "/pausedWhy"]);
            } else if item["who"]["kind"] == "session" {
                // What a session needs may be a request's detail.
                match item.get_mut("ask") {
                    Some(ask) if matches!(list, "needs" | "setAside") => {
                        hide_in_detail(ask, redactor)
                    }
                    Some(ask) => hide_in(ask, redactor),
                    None => {}
                }
                let said = ["/who/name", "/why", "/options", "/chose", "/what", "/gist"];
                hide(item, &said);
            }
        }
    }
}

/// What `caller`'s floor shows from `day`, the start of their day, less the
/// paragraph that sums it up.
async fn view_of(
    state: &GatewayState,
    sources: &Sources,
    caller: &FloorCaller,
    day: DateTime<Utc>,
    now: DateTime<Utc>,
) -> eyre::Result<floor::FloorView> {
    let turns = turns(state, sources, caller, day.min(now - RECENT)).await?;
    let hand = hand_needs(sources, caller).await;
    let needs = needs_of(state, sources, caller, &turns, hand, now)?;
    let marks = marks_of(sources, caller).await;
    let (needs, set_aside) = needs_aside::part(needs, &marks, now);
    let gists = sources
        .floor
        .store
        .gists(&caller.scope())
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(target: "floor", error = %format!("{e:#}"), "reading the gists failed");
            floor::Gists::new()
        });
    let mut view = floor::view(&turns, needs, &gists, day, now);
    view.set_aside = set_aside;
    view.went_ahead = line_went_ahead(sources, caller);
    view.went_ahead
        .retain(|w| marks.get(&w.id).is_none_or(|m| m.revision != w.revision));
    by_group(sources, caller, &mut view).await;
    // One tile per piece of work: what was handed on is folded under the
    // session it went on in.
    if let Some(desk) = (sources.desk)().filter(|_| caller.personal) {
        desk.fold_floor(&mut view, day);
    }
    Ok(view)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Choice {
    Allow,
    Deny,
    /// Codex's: allow it, and what is like it, for the rest of the session.
    AllowForSession,
    /// Codex's: deny it and end the turn.
    Cancel,
}

impl Choice {
    /// The answer to a prompt this is: for this call alone, as a quick
    /// action never writes a standing rule. Only Codex takes the others.
    fn permission(self) -> Option<PermissionChoice> {
        match self {
            Self::Allow => Some(PermissionChoice::AllowOnce),
            Self::Deny => Some(PermissionChoice::DenyOnce),
            Self::AllowForSession | Self::Cancel => None,
        }
    }

    pub(crate) fn decision(self) -> Decision {
        match self {
            Self::Allow => Decision::Allow,
            Self::Deny => Decision::Deny,
            Self::AllowForSession => Decision::AllowForSession,
            Self::Cancel => Decision::Cancel,
        }
    }
}

#[derive(Deserialize)]
struct DecideBody {
    at: DecideRef,
    choice: Choice,
    /// With a plan's Allow: what it may spend, as the person approves it
    /// (`null` takes the proposed budget off). Absent keeps what the
    /// revision says.
    #[serde(default, deserialize_with = "workforce_desk::model::present")]
    budget: Option<Option<workforce_desk::plan::PlanBudget>>,
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// Why a decision was not made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unanswered {
    /// Someone answered it first, or it went away.
    AlreadyAnswered,
    NotYours,
    Unknown,
    /// The settings file it would use is one the agent can't load.
    Unloadable(crate::workspace_admission::ConfigRefusal),
    /// Not an answer it takes.
    NotOffered,
    /// It asks something else now than what was judged.
    AskedAnew,
}

/// Answers the request of a session `at` names with `choice`, while it still
/// asks what was `judged`.
fn answer_session(
    sources: &Sources,
    caller: &FloorCaller,
    at: &DecideRef,
    choice: Choice,
    judged: Option<&workforce_desk::model::Request>,
) -> eyre::Result<Result<(), Unanswered>> {
    if !caller.personal {
        return Ok(Err(Unanswered::NotYours));
    }
    if matches!(at, DecideRef::Session { .. }) && choice.permission().is_none() {
        return Ok(Err(Unanswered::NotOffered));
    }
    let Some(((session, approval, _), desk)) = at.of_session().zip((sources.desk)()) else {
        return Ok(Err(Unanswered::Unknown));
    };
    match desk.decide_judged(
        session,
        approval,
        choice.decision(),
        Some(By::you()),
        judged,
    ) {
        Ok(_) => Ok(Ok(())),
        Err(DeskError::NotFound) => Ok(Err(Unanswered::Unknown)),
        Err(DeskError::AskedAnew) => Ok(Err(Unanswered::AskedAnew)),
        Err(DeskError::Conflict(_)) => Ok(Err(Unanswered::AlreadyAnswered)),
        Err(DeskError::Invalid(_)) => Ok(Err(Unanswered::NotOffered)),
        Err(e) => Err(e.into()),
    }
}

/// Answers the need `at` points to with `choice`, as `caller`, through the
/// function that answers it everywhere else; a session's request only while
/// it still asks what was `judged`, when that is said.
pub(crate) async fn answer(
    state: &GatewayState,
    sources: &Sources,
    caller: &FloorCaller,
    at: &DecideRef,
    choice: Choice,
    budget: Option<Option<workforce_desk::plan::PlanBudget>>,
    judged: Option<&workforce_desk::model::Request>,
) -> eyre::Result<Result<(), Unanswered>> {
    // Only a plan's approval takes a budget.
    if budget.is_some() && !(matches!(at, DecideRef::Plan { .. }) && choice == Choice::Allow) {
        return Ok(Err(Unanswered::NotOffered));
    }
    match at {
        DecideRef::Prompt {
            agent_id,
            session_id,
            request_id,
        } => {
            let Some(permission) = choice.permission() else {
                return Ok(Err(Unanswered::NotOffered));
            };
            let Some(service) = state.registry.get(agent_id) else {
                return Ok(Err(Unanswered::Unknown));
            };
            if !owns_session(service.sessions.as_ref(), session_id, &caller.id) {
                return Ok(Err(Unanswered::NotYours));
            }
            // A live turn takes any answer it is sent, so whether the prompt
            // still waits is the floor's to say.
            let waiting = open_needs(state, sources, caller)
                .await?
                .iter()
                .any(|need| matches!(&need.answer, Answer::Decide { at: open } if open == at));
            if !waiting {
                return Ok(Err(Unanswered::AlreadyAnswered));
            }
            let answered = crate::prompt_answer::answer(
                state.nats.as_ref(),
                &state.registry,
                &service,
                &caller.id,
                None,
                session_id,
                request_id,
                permission,
            )
            .await;
            Ok(answered.map_err(|why| match why {
                crate::prompt_answer::Unanswered::NotYours => Unanswered::NotYours,
                crate::prompt_answer::Unanswered::NotLive => Unanswered::AlreadyAnswered,
            }))
        }
        DecideRef::Routed { request_id, .. } => {
            use crate::approvals::decide::{decide, Decider};
            let Some(permission) = choice.permission() else {
                return Ok(Err(Unanswered::NotOffered));
            };
            let decided = decide(
                &state.registry,
                request_id,
                Decider::Person(&caller.id),
                permission,
            )
            .await;
            routed_answered(decided)
        }
        DecideRef::Batch { request_ids, .. } => {
            use crate::approvals::decide::{decide_many, Decider};
            let Some(permission) = choice.permission() else {
                return Ok(Err(Unanswered::NotOffered));
            };
            let decisions: Vec<_> = request_ids
                .iter()
                .map(|request_id| (request_id.clone(), permission))
                .collect();
            let decided =
                match decide_many(&state.registry, &decisions, Decider::Person(&caller.id)).await {
                    Ok(decided) => decided,
                    Err(_) => return Ok(Err(Unanswered::Unknown)),
                };
            // Answered when any of it was this answer's to resolve; else as
            // the first of it was.
            let answered: Vec<_> = decided.into_iter().map(routed_answered).collect();
            match answered.iter().any(|a| matches!(a, Ok(Ok(())))) {
                true => Ok(Ok(())),
                false => answered
                    .into_iter()
                    .next()
                    .unwrap_or(Ok(Err(Unanswered::Unknown))),
            }
        }
        DecideRef::Other => Ok(Err(Unanswered::Unknown)),
        DecideRef::Session { .. } | DecideRef::Codex { .. } => {
            answer_session(sources, caller, at, choice, judged)
        }
        DecideRef::Breaker { subject } => {
            // The person's alone: no agent or overseer path reaches here.
            if !caller.personal {
                return Ok(Err(Unanswered::NotYours));
            }
            let Some(desk) = (sources.desk)() else {
                return Ok(Err(Unanswered::Unknown));
            };
            let answered = match choice {
                Choice::Allow => desk.breaker_continue(subject, By::you()),
                Choice::Deny => desk.breaker_keep(subject),
                Choice::AllowForSession | Choice::Cancel => return Ok(Err(Unanswered::NotOffered)),
            };
            match answered {
                Ok(_) => Ok(Ok(())),
                Err(DeskError::NotFound) => Ok(Err(Unanswered::Unknown)),
                Err(DeskError::Conflict(_)) => Ok(Err(Unanswered::AlreadyAnswered)),
                Err(e) => Err(e.into()),
            }
        }
        DecideRef::Plan { plan, revision } => {
            // The person's alone: a boss proposes, never approves.
            if !caller.personal {
                return Ok(Err(Unanswered::NotYours));
            }
            let Some(desk) = (sources.desk)() else {
                return Ok(Err(Unanswered::Unknown));
            };
            // Allow approves (or continues a plan paused for a ticket that
            // keeps failing to start); Deny turns down a change of a running
            // plan, and leaves one never approved as proposed for Desk to open.
            let allow = match choice {
                Choice::Allow => true,
                Choice::Deny => false,
                Choice::AllowForSession | Choice::Cancel => return Ok(Err(Unanswered::NotOffered)),
            };
            match desk
                .decide_plan(*plan, *revision, allow, budget, &By::you())
                .await
            {
                Ok(_) => Ok(Ok(())),
                Err(DeskError::NotFound) => Ok(Err(Unanswered::Unknown)),
                // A newer revision came, or it ended: it is asked again as
                // it is now.
                Err(DeskError::Conflict(_)) => Ok(Err(Unanswered::AlreadyAnswered)),
                Err(DeskError::Invalid(_)) => Ok(Err(Unanswered::NotOffered)),
                Err(e) => Err(e.into()),
            }
        }
        DecideRef::Hand { agent } => {
            // The person's alone: what an agent elsewhere may hand their
            // boss is never a boss's to say.
            if !caller.personal {
                return Ok(Err(Unanswered::NotYours));
            }
            let Some(crew) = crate::desk_crew::for_state_ref(state) else {
                return Ok(Err(Unanswered::Unknown));
            };
            let allow = match choice {
                Choice::Allow => true,
                Choice::Deny => false,
                Choice::AllowForSession | Choice::Cancel => return Ok(Err(Unanswered::NotOffered)),
            };
            Ok(crew.hand_decide(agent, allow).await?)
        }
        DecideRef::Config { agent_id, hash } => {
            use crate::agent_config_write::{keep_saved, use_changed, Refused};
            if !caller.personal {
                return Ok(Err(Unanswered::NotYours));
            }
            let Some(service) = state.registry.get(agent_id) else {
                return Ok(Err(Unanswered::Unknown));
            };
            let decided = match choice {
                Choice::Allow => {
                    use_changed(&service, state.def_store.as_deref(), hash, Some(&caller.id)).await
                }
                Choice::Deny => keep_saved(&service, hash),
                Choice::AllowForSession | Choice::Cancel => return Ok(Err(Unanswered::NotOffered)),
            };
            match decided {
                Ok(()) => Ok(Ok(())),
                // Changed again since it was shown: the new change is a need
                // of its own.
                Err(Refused::Stale { .. } | Refused::ChangedElsewhere) => {
                    Ok(Err(Unanswered::AlreadyAnswered))
                }
                Err(Refused::Unloadable(refusal)) => Ok(Err(Unanswered::Unloadable(refusal))),
                Err(refused) => Err(eyre::eyre!("{refused}")),
            }
        }
    }
}

async fn decide(
    State(r): S,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<DecideBody>,
) -> Response {
    let (caller, sources) = match reader(&r, &headers, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let judged = if r.phone.is_some() {
        let desk = (sources.desk)();
        match may_decide(&r.state.registry, desk.as_ref(), &body.at, body.choice).await {
            Ok(Ok(judged)) => judged,
            Ok(Err(refused)) => return refused.into_response(),
            Err(_) => return refusal(StatusCode::CONFLICT, "already_answered"),
        }
    } else {
        None
    };
    let answered = answer(
        &r.state,
        &sources,
        &caller,
        &body.at,
        body.choice,
        body.budget,
        judged.as_ref(),
    )
    .await;
    match answered {
        // A plan's card reads the plan as it is now; a phone isn't sent it.
        Ok(Ok(())) => match (&body.at, (sources.desk)()) {
            (DecideRef::Plan { plan, .. }, Some(desk)) if r.phone.is_none() => {
                match desk.plan(*plan).await {
                    Ok(detail) => Json(detail).into_response(),
                    Err(e) => failed(e.into()),
                }
            }
            _ => StatusCode::NO_CONTENT.into_response(),
        },
        Ok(Err(Unanswered::AlreadyAnswered)) => refusal(StatusCode::CONFLICT, "already_answered"),
        Ok(Err(Unanswered::AskedAnew)) => PhoneRefused::AskedAnew.into_response(),
        Ok(Err(Unanswered::NotYours)) => refusal(StatusCode::FORBIDDEN, "not_yours"),
        Ok(Err(Unanswered::Unknown)) => refusal(StatusCode::NOT_FOUND, "unknown"),
        Ok(Err(Unanswered::Unloadable(why))) => {
            let agent = match &body.at {
                DecideRef::Config { agent_id, .. } => agent_id.as_str(),
                _ => "",
            };
            let (_, said) = crate::gateway::config_write_unloadable(agent, why);
            (StatusCode::UNPROCESSABLE_ENTITY, said).into_response()
        }
        Ok(Err(Unanswered::NotOffered)) => refusal(StatusCode::UNPROCESSABLE_ENTITY, "not_offered"),
        Err(e) => failed(e),
    }
}

/// A need as a page listed it.
#[derive(Deserialize)]
struct Listed {
    id: String,
    revision: String,
}

#[derive(Deserialize)]
struct AsideBody {
    needs: Vec<Listed>,
    why: Why,
}

#[derive(Deserialize)]
struct UndoBody {
    needs: Vec<String>,
}

/// Sets needs aside for the person, each only while it still asks what they
/// were shown and never one that has to be decided, and says how each went.
async fn set_aside(
    State(r): S,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<AsideBody>,
) -> Response {
    let (caller, sources) = match reader(&r, &headers, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let open = match open_needs(&r.state, &sources, &caller).await {
        Ok(open) => open,
        Err(e) => return failed(e),
    };
    let went: Vec<_> = body
        .needs
        .iter()
        .map(|n| (n, needs_aside::judge(&open, &n.id, &n.revision)))
        .collect();
    let taken: BTreeMap<&str, &str> = went
        .iter()
        .filter(|(_, outcome)| *outcome == Outcome::Aside)
        .map(|(n, _)| (n.id.as_str(), n.revision.as_str()))
        .collect();
    if !taken.is_empty() {
        let open: Vec<&str> = open.iter().map(|n| n.id.as_str()).collect();
        let store = &sources.floor.store;
        let set = store.set_aside(&caller.id, &taken, body.why, &open, Utc::now());
        if let Err(e) = set.await {
            return unsaved(e);
        }
        sources
            .floor
            .signals
            .send(DeskSignal::Floor, Some(&caller.id));
    }
    let went: Vec<Value> = went
        .iter()
        .map(|(n, outcome)| json!({ "id": n.id, "outcome": outcome }))
        .collect();
    Json(json!({ "needs": went })).into_response()
}

/// Lists again what the person set aside, wherever they did.
async fn put_back(
    State(r): S,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<UndoBody>,
) -> Response {
    let (caller, sources) = match reader(&r, &headers, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    match sources.floor.store.put_back(&caller.id, &body.needs).await {
        Ok(back) => {
            if back {
                sources
                    .floor
                    .signals
                    .send(DeskSignal::Floor, Some(&caller.id));
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => unsaved(e),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Where {
    Mac,
    Hub,
}

/// Whether the person is signed in to a kind of plan, here or on this Mac.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct LoginView {
    kind: PlanKind,
    #[serde(rename = "where")]
    at: Where,
    signed_in: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReadingView {
    pub(crate) kind: PlanKind,
    #[serde(rename = "where")]
    pub(crate) at: Where,
    pub(crate) account: Option<String>,
    /// Which of the hub's logins made it, by its key (a hash, never its
    /// credential): one card a login, never several mixed.
    pub(crate) login: Option<String>,
    pub(crate) plan: Option<String>,
    pub(crate) windows: Vec<Window>,
    pub(crate) observed_at: DateTime<Utc>,
}

/// `GET /api/desk/usage`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UsageView {
    as_of: DateTime<Utc>,
    logins: Vec<LoginView>,
    pub(crate) readings: Vec<ReadingView>,
}

const PLAN_KINDS: [PlanKind; 2] = [PlanKind::Claude, PlanKind::Chatgpt];

/// Whether a reading is of `caller`'s plan: on their own hub every login it
/// holds and this Mac's are; elsewhere only their own per-user logins, as
/// one an agent or the hub shares is not their plan.
fn plan_scope(login: &LoginRef, caller: &FloorCaller) -> bool {
    caller.personal || matches!(login, LoginRef::Hub { owner: Some(o), .. } if *o == caller.id)
}

/// The kinds of plan `caller` holds a login to among `keys`, a vault's.
fn signed_in(keys: impl IntoIterator<Item = String>, caller: &FloorCaller) -> HashSet<PlanKind> {
    keys.into_iter()
        .filter(|key| {
            caller.personal || split_per_user_key(key).is_some_and(|(uid, _)| uid == caller.id)
        })
        .filter_map(|key| {
            SubscriptionKind::of_vault_key(&key).map(|kind| match kind {
                SubscriptionKind::Claude => PlanKind::Claude,
                SubscriptionKind::ChatGpt => PlanKind::Chatgpt,
            })
        })
        .collect()
}

/// What `caller` is shown of their plans: their logins here, this Mac's
/// sign-ins (`mac`, on their own hub), and each reading of theirs as it was
/// kept: the app tells a window reset since and compares readings across
/// hubs by what each said.
fn usage_of(
    readings: Vec<Reading>,
    held: &HashSet<PlanKind>,
    mac: Option<&SignIns>,
    caller: &FloorCaller,
    now: DateTime<Utc>,
) -> UsageView {
    let hub = PLAN_KINDS.iter().map(|&kind| LoginView {
        kind,
        at: Where::Hub,
        signed_in: held.contains(&kind),
    });
    let mac = mac.into_iter().flat_map(|m| {
        [
            LoginView {
                kind: PlanKind::Claude,
                at: Where::Mac,
                signed_in: m.of(Engine::Claude).on_plan(),
            },
            LoginView {
                kind: PlanKind::Chatgpt,
                at: Where::Mac,
                signed_in: m.of(Engine::Codex).on_plan(),
            },
        ]
    });
    UsageView {
        as_of: now,
        logins: hub.chain(mac).collect(),
        readings: readings
            .into_iter()
            .filter(|r| plan_scope(&r.login, caller))
            .map(|r| ReadingView {
                kind: r.kind,
                at: match r.login {
                    LoginRef::Mac => Where::Mac,
                    LoginRef::Hub { .. } => Where::Hub,
                },
                login: match r.login {
                    LoginRef::Mac => None,
                    LoginRef::Hub { login, .. } => Some(login),
                },
                account: r.account,
                plan: r.plan,
                windows: r.windows,
                observed_at: r.observed_at,
            })
            .collect(),
    }
}

/// The readings that are someone's card now. A Claude reading kept under
/// an account key no account or sign-in has now (one removed, a sign-in
/// gone, an account known as its identity since) is nobody's: this Mac's,
/// and a call the hub made on one of the person's accounts alike.
fn current_readings(readings: Vec<Reading>, current: Option<&HashSet<String>>) -> Vec<Reading> {
    readings
        .into_iter()
        .filter(|r| {
            !(r.kind == PlanKind::Claude
                && current
                    .zip(r.account.as_ref())
                    .is_some_and(|(keys, key)| !keys.contains(key)))
        })
        .collect()
}

/// What `caller` is shown of their plans at `now`.
async fn usage_for(
    state: &GatewayState,
    sources: &Sources,
    caller: &FloorCaller,
    now: DateTime<Utc>,
) -> eyre::Result<UsageView> {
    let readings = sources.floor.store.readings().await?;
    let keys = crate::gateway::login_vaults(state)
        .iter()
        .flat_map(|v| v.list(None))
        .collect::<Vec<_>>();
    let desk = caller.personal.then(|| (sources.desk)()).flatten();
    let mac = desk.as_ref().map(|d| d.sign_ins());
    let current: Option<HashSet<String>> = desk
        .as_ref()
        .and_then(|d| d.current_plan_keys())
        .map(|keys| keys.into_iter().collect());
    let readings = current_readings(readings, current.as_ref());
    Ok(usage_of(
        readings,
        &signed_in(keys, caller),
        mac.as_ref(),
        caller,
        now,
    ))
}

async fn usage(State(r): S, headers: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    let (caller, sources) = match reader(&r, &headers, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    match usage_for(&r.state, &sources, &caller, Utc::now()).await {
        Ok(view) => Json(view).into_response(),
        Err(e) => failed(e),
    }
}

/// What Check now reads: the caller's plan logins, of one kind when said.
#[derive(Debug, Deserialize)]
struct CheckQuery {
    token: Option<String>,
    kind: Option<PlanKind>,
}

/// `POST /api/desk/usage/check`: every plan login of the caller's read now,
/// each said in plain words.
async fn check_usage(State(r): S, headers: HeaderMap, Query(q): Query<CheckQuery>) -> Response {
    let (caller, sources) = match reader(&r, &headers, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let mut checks = Vec::new();
    if let Some(desk) = caller.personal.then(|| (sources.desk)()).flatten() {
        checks.extend(desk.check_usage(q.kind).await);
    }
    if let Some(reads) = sources
        .reads
        .as_ref()
        .filter(|_| q.kind.is_none_or(|k| k == PlanKind::Chatgpt))
    {
        checks.extend(reads.check_now(|login| plan_scope(login, &caller)).await);
    }
    Json(json!({ "checks": checks })).into_response()
}

/// What one unit of background work used over a day and a week.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkUsage {
    pub work: String,
    pub label: String,
    pub agent_id: String,
    pub kind: workforce_common::work_use::WorkKind,
    pub day: WorkSpan,
    pub week: WorkSpan,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkSpan {
    pub turns: u64,
    pub tokens: u64,
    pub shares: Vec<workforce_common::work_use::WorkShare>,
}

impl From<workforce_common::work_use::WorkUse> for WorkSpan {
    fn from(u: workforce_common::work_use::WorkUse) -> Self {
        Self {
            turns: u.turns,
            tokens: u.tokens,
            shares: u.shares,
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkUsageView {
    pub as_of: DateTime<Utc>,
    pub works: Vec<WorkUsage>,
    /// Every model call's, background work's or not, by what it was for.
    pub origins: WorkOrigins,
}

/// What each origin's model calls came to over a day and a week.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkOrigins {
    pub day: Vec<workforce_common::cost::OriginUse>,
    pub week: Vec<workforce_common::cost::OriginUse>,
}

/// Each unit of background work's use, the day's and the week's, from a
/// week of `rows`: the most of its plan's longest window first.
pub fn work_usage_of(
    rows: Vec<workforce_common::work_use::WorkUseRow>,
    now: DateTime<Utc>,
) -> WorkUsageView {
    use workforce_common::work_use::{fold, WorkKind};
    let day_from = now - Duration::hours(24);
    let day: Vec<_> = rows.iter().filter(|r| r.at >= day_from).cloned().collect();
    let day = fold(day);
    let mut works: Vec<WorkUsage> = fold(rows)
        .into_iter()
        .map(|week| {
            let today = day.iter().find(|d| d.work == week.work).cloned();
            let kind = WorkKind::of(&week.work);
            WorkUsage {
                work: week.work.clone(),
                label: week.label.clone(),
                agent_id: week.agent_id.clone(),
                kind,
                day: today.map(WorkSpan::from).unwrap_or_default(),
                week: WorkSpan::from(week),
            }
        })
        .collect();
    let longest = |w: &WorkUsage| {
        w.week
            .shares
            .iter()
            .max_by_key(|s| s.window_minutes)
            .map_or(0.0, |s| s.share)
    };
    works.sort_by(|a, b| {
        longest(b)
            .total_cmp(&longest(a))
            .then(b.week.turns.cmp(&a.week.turns))
    });
    WorkUsageView {
        as_of: now,
        works,
        origins: WorkOrigins::default(),
    }
}

/// What the person's background work used of their plans: on their own hub
/// all of it, on a shared hub what was billed to them.
async fn work_usage(State(r): S, headers: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    let (caller, _) = match reader(&r, &headers, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let Some(store) = r.state.telemetry_store.clone() else {
        return Json(work_usage_of(Vec::new(), Utc::now())).into_response();
    };
    let now = Utc::now();
    let payer = (!caller.personal).then(|| caller.id.clone());
    let read = tokio::task::spawn_blocking(move || {
        let payer = payer.as_deref();
        let scope = workforce_common::persistence::CostScope {
            agent_id: None,
            user_id: payer,
        };
        let origins = |from| {
            store
                .cost_split(from, now, scope)
                .map(|rows| workforce_common::cost::by_origin(&rows))
        };
        let rows = store.work_use_rows(now - Duration::days(7), now, payer, None, None)?;
        let origins = WorkOrigins {
            day: origins(now - Duration::hours(24))?,
            week: origins(now - Duration::days(7))?,
        };
        Ok::<_, eyre::Report>(WorkUsageView {
            origins,
            ..work_usage_of(rows, now)
        })
    })
    .await;
    match read {
        Ok(Ok(view)) => Json(view).into_response(),
        Ok(Err(e)) => failed(e),
        Err(e) => failed(eyre::eyre!("{e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The person who holds the hub is no holder in a talk, and stays one
    /// everywhere else while it runs: in their Desk's own conversations, and
    /// on its routes, which run in no conversation at all.
    #[tokio::test]
    async fn a_talk_never_holds_the_hub_and_its_person_still_does() {
        use workforce_agent::runner::{CURRENT_SESSION_KEY, CURRENT_USER_ID};
        let store = Arc::new(workforce_identity::sqlite::SqliteIdentityStore::in_memory().unwrap());
        let sam = workforce_identity::types::Identity::new(
            "Sam",
            workforce_identity::types::IdentityRole::SystemAdmin,
        );
        store.create(&sam).unwrap();
        let id = sam.id.to_string();
        let store: Arc<dyn IdentityStore> = store;
        let holds = || holds_the_hub(Some(&store), true, Some(&id));
        let talking = CURRENT_USER_ID.scope(
            id.clone(),
            CURRENT_SESSION_KEY.scope(workforce_agent::talk::testing::new_channel(&id), async {
                let first = holds();
                tokio::task::yield_now().await;
                (first, holds())
            }),
        );
        let in_desk = CURRENT_USER_ID.scope(
            id.clone(),
            CURRENT_SESSION_KEY.scope("desk".to_string(), async { holds() }),
        );
        let on_a_route = async { holds() };
        let (talking, in_desk, on_a_route) = tokio::join!(talking, in_desk, on_a_route);
        assert_eq!(talking, (false, false));
        assert!(in_desk && on_a_route);
    }

    #[test]
    fn each_works_day_and_week_are_said_the_most_used_first() {
        use workforce_common::work_use::{Work, WorkKind, WorkUseRow};
        let now = DateTime::parse_from_rfc3339("2026-11-19T10:00:00Z")
            .unwrap()
            .to_utc();
        let email = Work::job("atlas", "j1", "email check");
        let boss = Work::boss("atlas", "p", "Atlas");
        let rows = vec![
            WorkUseRow::share(
                &email,
                Some("p"),
                "claude",
                10_080,
                3.0,
                now - Duration::days(3),
            ),
            WorkUseRow::share(
                &email,
                Some("p"),
                "claude",
                10_080,
                1.0,
                now - Duration::hours(2),
            ),
            WorkUseRow::turn(&email, Some("p"), Some("claude"), now - Duration::hours(2)),
            WorkUseRow::share(
                &boss,
                Some("p"),
                "claude",
                10_080,
                0.5,
                now - Duration::hours(1),
            ),
        ];
        let view = work_usage_of(rows, now);
        assert_eq!(view.works.len(), 2);
        let first = &view.works[0];
        assert_eq!(
            (first.label.as_str(), first.kind),
            ("email check", WorkKind::Job)
        );
        assert_eq!(first.week.shares[0].share, 4.0);
        assert_eq!(first.day.shares[0].share, 1.0);
        assert_eq!((first.day.turns, first.week.turns), (1, 1));
        assert_eq!(view.works[1].kind, WorkKind::Boss);
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(
            json["works"][0]["day"]["shares"][0]["windowMinutes"],
            10_080
        );
        assert_eq!(json["works"][1]["kind"], "boss");
    }

    fn origin<'a>(channel: &'a str, user: &'a str, message: &'a str) -> Origin<'a> {
        Origin {
            channel,
            user,
            run_as: None,
            message,
            channel_id: None,
            thread_id: None,
            desk: None,
            answers_to: None,
        }
    }

    #[test]
    fn a_claude_reading_under_a_key_no_account_has_now_is_nobodys_card() {
        let reading = |login: LoginRef, kind: PlanKind, account: Option<&str>| Reading {
            kind,
            login,
            account: account.map(str::to_string),
            plan: None,
            windows: Vec::new(),
            observed_at: Utc::now(),
        };
        let hub = || LoginRef::Hub {
            login: "pooled".into(),
            owner: None,
        };
        let readings = vec![
            reading(LoginRef::Mac, PlanKind::Claude, Some("identity-key")),
            // A call on an account before it was known as its identity.
            reading(hub(), PlanKind::Claude, Some("old-account-key")),
            reading(LoginRef::Mac, PlanKind::Claude, Some("old-account-key")),
            reading(hub(), PlanKind::Claude, None),
            reading(hub(), PlanKind::Chatgpt, Some("chatgpt-account")),
        ];
        let current: HashSet<String> = ["identity-key".to_string()].into();
        let kept: Vec<(PlanKind, Option<String>)> =
            current_readings(readings.clone(), Some(&current))
                .into_iter()
                .map(|r| (r.kind, r.account))
                .collect();
        assert_eq!(
            kept,
            vec![
                (PlanKind::Claude, Some("identity-key".into())),
                (PlanKind::Claude, None),
                (PlanKind::Chatgpt, Some("chatgpt-account".into())),
            ]
        );
        assert_eq!(current_readings(readings, None).len(), 5, "no Desk: all");
    }

    #[test]
    fn a_turn_is_found_where_it_came_in() {
        assert_eq!(place_of(&origin("desk", "u1", "hi")), Place::DM);
        let slack = Origin {
            channel_id: Some("C1"),
            thread_id: Some("1700.1"),
            ..origin("slack:T1:C1:1700.1", "u1", "hi")
        };
        assert_eq!(
            place_of(&slack),
            Place::Slack {
                team: Some("T1".into()),
                channel: "C1".into(),
                thread: Some("1700.1".into())
            }
        );
        assert_eq!(
            place_of(&origin("scheduler", "scheduler", "run")),
            Place::Elsewhere
        );
        assert_eq!(place_of(&origin("ios", "u1", "hi")), Place::Elsewhere);
    }

    fn asked_from(place: DeskPlace, speaker: DeskSpeaker, channel: &str) -> DeskTurnContext {
        DeskTurnContext::new(
            workforce_common::channels::desk::DeskTurn {
                place,
                speaker,
                hop: 0,
                context: vec![],
                message: None,
                spoken: false,
                voice: None,
                members: Vec::new(),
                edit: None,
                starts_thread: false,
            },
            channel,
            None,
            false,
            None,
            "reply-1".into(),
        )
    }

    #[test]
    fn a_desk_turn_is_found_in_its_room_thread_or_call() {
        let (room, thread) = (Uuid::new_v4(), Uuid::new_v4());
        let channel = format!("desk:{room}");
        let in_thread = asked_from(
            DeskPlace::Room {
                room,
                name: "Release".into(),
                thread: Some(thread),
            },
            DeskSpeaker::Person,
            &channel,
        );
        let at = |desk: &DeskTurnContext, channel: &str| {
            place_of(&Origin {
                desk: Some(desk),
                ..origin(channel, "u1", "hi")
            })
        };
        assert_eq!(
            at(&in_thread, &channel),
            Place::Room {
                room,
                thread: Some(thread)
            }
        );
        for thread in [None, Some("m1".to_string())] {
            let place = DeskPlace::Dm {
                thread: thread.clone(),
            };
            let dm = asked_from(place, DeskSpeaker::Person, "desk");
            assert_eq!(at(&dm, "desk"), Place::Dm { thread });
        }
        let call = asked_from(DeskPlace::Call, DeskSpeaker::Person, "desk:tuple");
        assert_eq!(at(&call, "desk:tuple"), Place::Call);
        let legacy = asked_from(
            DeskPlace::LegacyRoom {
                slug: "release".into(),
            },
            DeskSpeaker::Person,
            "desk:release",
        );
        assert_eq!(
            at(&legacy, "desk:release"),
            Place::DM,
            "a room known only by its slug is answered in the DM"
        );
        let job = DeskPlace::Room {
            room,
            name: "Release".into(),
            thread: None,
        };
        assert_eq!(
            place_of(&Origin {
                answers_to: Some(&job),
                ..origin("scheduler:j1", "scheduler", "report")
            }),
            Place::Room { room, thread: None },
            "a job made in a room is found there"
        );
    }

    #[test]
    fn another_agents_hand_off_in_a_room_is_not_the_persons() {
        let room = Uuid::new_v4();
        let channel = format!("desk:{room}");
        let place = || DeskPlace::Room {
            room,
            name: "Release".into(),
            thread: None,
        };
        let handed = asked_from(
            place(),
            DeskSpeaker::Agent {
                name: "Scout".into(),
            },
            &channel,
        );
        let asked = asked_from(place(), DeskSpeaker::Person, &channel);
        let by = |desk: &DeskTurnContext| {
            by_person_of(&Origin {
                desk: Some(desk),
                ..origin(&channel, "u1", "over to you")
            })
        };
        assert!(!by(&handed));
        assert!(by(&asked));
    }

    #[test]
    fn only_the_persons_own_message_is_theirs() {
        assert!(by_person_of(&origin("desk", "u1", "deploy it")));
        assert!(
            by_person_of(&origin("ios", "u1", "deploy it")),
            "a plain /ws message"
        );
        assert!(by_person_of(&origin("slack:T1:C1:1", "u1", "deploy it")));
        assert!(!by_person_of(&origin(
            "scheduler",
            "scheduler",
            "daily report"
        )));
        assert!(!by_person_of(&origin(
            "workflow",
            "workflow-engine",
            "step 2"
        )));
        assert!(!by_person_of(&origin("desk", "agent:scout", "over to you")));
        assert!(!by_person_of(&origin("desk", "u1", RESUME_PROMPT)));
        assert!(
            !by_person_of(&origin(
                "desk",
                "u1",
                &format!("{APPROVAL_DIRECTIVE}Ada approved your request")
            )),
            "a turn resumed on an approval is not the person speaking"
        );
        assert!(!by_person_of(&origin(
            "desk",
            "u1",
            &format!("{CHECK_IN} anything stuck?")
        )));
    }

    #[test]
    fn the_owner_is_who_it_runs_as() {
        let job = Origin {
            run_as: Some("u1"),
            ..origin("scheduler", "scheduler", "run")
        };
        assert_eq!(job.owner(), "u1");
        assert_eq!(origin("desk", "u2", "hi").owner(), "u2");
    }

    fn open_turn(subject: Subject, token: Option<&str>, instance: Option<&str>) -> Turn {
        Turn {
            id: Uuid::new_v4(),
            owner: Some("u1".into()),
            subject,
            name: "Scout".into(),
            place: Place::DM,
            task: None,
            doing: None,
            started_at: Utc::now(),
            heard_at: Utc::now(),
            ended_at: None,
            outcome: None,
            answer: None,
            question: None,
            settled_at: None,
            waits: vec![],
            idle: vec![],
            token: token.map(str::to_string),
            instance: instance.map(str::to_string),
        }
    }

    #[test]
    fn a_turn_runs_while_what_runs_it_does() {
        let agent = || Subject::Agent {
            agent_id: "scout".into(),
            session_id: "s1".into(),
        };
        let running = Running {
            tokens: HashMap::from([("s1".to_string(), "tok-2".to_string())]),
            alive: HashSet::from(["hub-1".to_string()]),
            desk: HashSet::new(),
        };
        assert!(runs(
            &open_turn(agent(), Some("tok-2"), Some("hub-1")),
            &running
        ));
        assert!(
            !runs(&open_turn(agent(), Some("tok-1"), Some("hub-1")), &running),
            "the session has moved on to another turn"
        );
        assert!(runs(&open_turn(agent(), None, Some("hub-1")), &running));
        assert!(
            !runs(&open_turn(agent(), None, Some("hub-dead")), &running),
            "its instance crashed"
        );
        assert!(
            !runs(&open_turn(agent(), None, None), &running),
            "nothing runs it"
        );
        let session = open_turn(
            Subject::Session {
                id: Uuid::new_v4(),
                engine: workforce_desk::model::Engine::Claude,
            },
            None,
            None,
        );
        assert!(!runs(&session, &running));
        let desk = Running {
            desk: HashSet::from([session.id]),
            ..Running::default()
        };
        assert!(runs(&session, &desk));
    }

    #[test]
    fn a_gone_agent_s_question_is_no_one_s_and_its_work_keeps_its_name() {
        let agent = |id: &str| Subject::Agent {
            agent_id: id.into(),
            session_id: "s1".into(),
        };
        let asked = |subject| Turn {
            ended_at: Some(Utc::now()),
            outcome: Some(workforce_desk::floor::Outcome::Asked),
            ..open_turn(subject, None, None)
        };
        let done = Turn {
            ended_at: Some(Utc::now()),
            outcome: Some(workforce_desk::floor::Outcome::Finished),
            ..open_turn(agent("gone"), None, None)
        };
        let kept = named(
            vec![asked(agent("scout")), asked(agent("gone")), done.clone()],
            |subject| match subject {
                Subject::Agent { agent_id, .. } if agent_id == "scout" => Some("Scout 2".into()),
                _ => None,
            },
        );
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].name, "Scout 2");
        assert_eq!(kept[1], done);
    }

    #[test]
    fn the_floor_is_read_for_a_person_and_personal_on_their_own_hub() {
        let caller = |identity: Option<&str>, device: Option<&str>, admin: bool| CallerContext {
            identity_id: identity.map(str::to_string),
            device_id: device.map(str::to_string),
            is_admin: admin,
            scopes: vec![],
            auth_failure: None,
        };
        assert_eq!(
            FloorCaller::of(&caller(Some("u1"), Some("d1"), false), true),
            Ok(FloorCaller {
                id: "u1".into(),
                personal: true
            }),
            "the device of the person who holds the hub"
        );
        assert_eq!(
            FloorCaller::of(&caller(None, Some("d1"), false), false),
            Ok(FloorCaller {
                id: "d1".into(),
                personal: false
            }),
            "a device-only pairing"
        );
        assert_eq!(
            FloorCaller::of(&caller(None, None, true), true),
            Err(Refused::Unauthorized),
            "the admin token is no one's"
        );
        let failed = CallerContext {
            auth_failure: Some(AuthFailure::StoreError),
            ..caller(Some("u1"), None, false)
        };
        assert_eq!(FloorCaller::of(&failed, true), Err(Refused::Unavailable));
    }

    #[test]
    fn a_desk_hub_is_held_by_whoever_administers_it_however_they_connect() {
        use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};
        let store = workforce_identity::sqlite::SqliteIdentityStore::in_memory().unwrap();
        let admin = Identity::new("Admin", IdentityRole::SystemAdmin);
        let member = Identity::new("Member", IdentityRole::Member);
        let suspended = Identity::new("Former", IdentityRole::SystemAdmin)
            .with_status(IdentityStatus::Suspended);
        for i in [&admin, &member, &suspended] {
            store.create(i).unwrap();
        }
        let store: Arc<dyn IdentityStore> = Arc::new(store);
        let holds = |desk, who: Option<&Identity>| {
            holds_the_hub(Some(&store), desk, who.map(|i| i.id.to_string()).as_deref())
        };
        assert!(holds(true, Some(&admin)));
        assert!(
            !holds(false, Some(&admin)),
            "a hub without Desk has no sessions to hold"
        );
        assert!(!holds(true, Some(&member)));
        assert!(!holds(true, Some(&suspended)));
        assert!(!holds(true, None), "a device paired to nobody");
        assert!(!holds_the_hub(None, true, Some(&admin.id.to_string())));
    }

    #[test]
    fn the_day_is_a_recent_midnight() {
        let now = DateTime::parse_from_rfc3339("2026-10-29T16:42:00Z")
            .unwrap()
            .to_utc();
        assert_eq!(
            day_of(Some("2026-10-29T00:00:00+01:00"), now),
            Some(
                DateTime::parse_from_rfc3339("2026-10-28T23:00:00Z")
                    .unwrap()
                    .to_utc()
            )
        );
        assert_eq!(day_of(None, now), None);
        assert_eq!(day_of(Some("yesterday"), now), None);
        assert_eq!(day_of(Some("2026-10-30T00:00:00Z"), now), None, "tomorrow");
        assert_eq!(day_of(Some("2026-10-26T00:00:00Z"), now), None, "days ago");
        assert_eq!(
            day_of(Some("2026-10-28T00:00:00Z"), now),
            None,
            "yesterday's midnight"
        );
        assert!(
            day_of(Some("2026-10-29T16:44:00Z"), now).is_some(),
            "a Desk whose clock runs a little ahead"
        );
    }

    fn reading(login: LoginRef) -> Reading {
        Reading {
            kind: PlanKind::Claude,
            login,
            account: None,
            plan: None,
            windows: vec![],
            observed_at: Utc::now(),
        }
    }

    #[test]
    fn a_plan_is_the_persons_on_their_hub_and_their_own_logins_elsewhere() {
        let mine = |personal| FloorCaller {
            id: "u1".into(),
            personal,
        };
        let hub = |owner: Option<&str>| LoginRef::Hub {
            login: "k".into(),
            owner: owner.map(str::to_string),
        };
        for (login, personal, shown) in [
            (LoginRef::Mac, true, true),
            (hub(None), true, true),
            (hub(Some("u2")), true, true),
            (LoginRef::Mac, false, false),
            (hub(None), false, false),
            (hub(Some("u2")), false, false),
            (hub(Some("u1")), false, true),
        ] {
            assert_eq!(
                plan_scope(&login, &mine(personal)),
                shown,
                "{login:?} {personal}"
            );
        }
        let keys = || {
            [
                "claude_code/oauth_token",
                "users/u2/codex/auth_json",
                "users/u1/claude_code/oauth_token",
                "github/token",
            ]
            .map(str::to_string)
        };
        assert_eq!(
            signed_in(keys(), &mine(false)),
            HashSet::from([PlanKind::Claude])
        );
        assert_eq!(
            signed_in(keys(), &mine(true)),
            HashSet::from([PlanKind::Claude, PlanKind::Chatgpt])
        );
    }

    #[test]
    fn usage_has_the_wire_shape_desk_reads() {
        let at = DateTime::parse_from_rfc3339("2026-10-29T16:42:00Z")
            .unwrap()
            .to_utc();
        let mac = Reading {
            account: Some("3f1c".into()),
            plan: Some("max".into()),
            windows: vec![
                Window {
                    used_percent: 62.0,
                    resets_at: Some(at + Duration::hours(3)),
                    minutes: 300,
                },
                Window {
                    used_percent: 90.0,
                    resets_at: Some(at - Duration::hours(1)),
                    minutes: 10_080,
                },
            ],
            observed_at: at - Duration::days(1),
            ..reading(LoginRef::Mac)
        };
        let hub = Reading {
            account: None,
            observed_at: at,
            ..reading(LoginRef::Hub {
                login: "a659".into(),
                owner: None,
            })
        };
        let view = usage_of(
            vec![mac, hub],
            &HashSet::from([PlanKind::Claude]),
            Some(&SignIns {
                by_engine: [(
                    Engine::Claude,
                    workforce_desk::engine::claude_sign_in(
                        r#"{"loggedIn":true,"authMethod":"oauth_token"}"#,
                    ),
                )]
                .into(),
            }),
            &FloorCaller {
                id: "u1".into(),
                personal: true,
            },
            at,
        );
        assert_eq!(
            serde_json::to_value(view).unwrap(),
            json!({
                "asOf": "2026-10-29T16:42:00Z",
                "logins": [
                    {"kind": "claude", "where": "hub", "signedIn": true},
                    {"kind": "chatgpt", "where": "hub", "signedIn": false},
                    {"kind": "claude", "where": "mac", "signedIn": true},
                    {"kind": "chatgpt", "where": "mac", "signedIn": false}
                ],
                "readings": [{
                    "kind": "claude", "where": "mac", "account": "3f1c", "login": null, "plan": "max",
                    "windows": [
                        {"usedPercent": 62.0, "resetsAt": "2026-10-29T19:42:00Z", "minutes": 300},
                        {"usedPercent": 90.0, "resetsAt": "2026-10-29T15:42:00Z", "minutes": 10_080}
                    ],
                    "observedAt": "2026-10-28T16:42:00Z"
                }, {
                    // The hub's own login, by its key: one card a login.
                    "kind": "claude", "where": "hub", "account": null, "login": "a659", "plan": null,
                    "windows": [],
                    "observedAt": "2026-10-29T16:42:00Z"
                }]
            })
        );
    }

    /// A settings file changed outside the hub is the person's to decide on
    /// the floor, by what it held when shown, and says what each answer does.
    #[test]
    fn a_settings_change_made_elsewhere_is_a_need_bound_to_what_was_shown() {
        use crate::agent_config_write::Elsewhere;
        let since = Utc::now();
        let changed = Elsewhere {
            hash: "abc".into(),
            removed: false,
            loads: true,
            sections: vec!["access".into(), "llm".into()],
            details: vec!["access.mode: allowlist → open".into()],
        };
        let need = config_need("allan", "Allan".into(), &changed, since);
        assert_eq!(need.id, "config:allan:abc");
        assert_eq!(need.kind, NeedKind::Approval);
        assert_eq!(need.who.id, "allan");
        assert_eq!(need.since, since);
        assert!(need.ask.contains("Allow uses the new file"), "{}", need.ask);
        assert!(
            need.ask.contains("Deny keeps the saved one"),
            "{}",
            need.ask
        );
        for said in [
            "If you edited it yourself, tap Allow.",
            "Saves for Allan wait until you choose.",
            "Changed: access, llm. access.mode: allowlist → open.",
        ] {
            assert!(need.ask.contains(said), "{said}: {}", need.ask);
        }
        assert_eq!(
            need.answer,
            Answer::Decide {
                at: DecideRef::Config {
                    agent_id: "allan".into(),
                    hash: "abc".into(),
                },
            }
        );
        let at = serde_json::to_value(DecideRef::Config {
            agent_id: "allan".into(),
            hash: "abc".into(),
        })
        .unwrap();
        assert_eq!(
            at,
            json!({"kind": "config", "agentId": "allan", "hash": "abc"})
        );

        let broken = Elsewhere {
            loads: false,
            ..changed.clone()
        };
        let ask = config_need("allan", "Allan".into(), &broken, since).ask;
        assert!(
            ask.contains("can't load") && !ask.contains("Allow"),
            "{ask}"
        );
        let removed = Elsewhere {
            removed: true,
            ..changed
        };
        let ask = config_need("allan", "Allan".into(), &removed, since).ask;
        assert!(ask.contains("removed"), "{ask}");
    }

    #[test]
    fn a_phones_floor_hides_its_secrets_and_leaves_agents_asks() {
        let said = "deploy --password hunter2";
        let of = |kind: &str| {
            json!({
                "id": said, "who": { "kind": kind, "id": said, "name": said }, "ask": said,
                "why": said, "options": [said], "what": said, "gist": { "now": said },
            })
        };
        let floor = json!({
            "needs": [of("session"), of("agent")],
            "working": [of("session")],
            "lanes": [{ "who": { "kind": "session", "id": said, "name": said }, "spans": [] }],
            "plans": [{ "id": said, "goal": said, "pausedWhy": said }],
            "summary": { "text": said },
        });
        let mut told = floor.clone();
        hide_in_floor(&mut told, None);
        let hidden = "deploy --password [hidden]";
        for of_session in [&told["needs"][0], &told["working"][0]] {
            for text in ["ask", "why", "what"] {
                assert_eq!(of_session[text], hidden);
            }
            assert_eq!(of_session["options"], json!([hidden]));
            assert_eq!(of_session["gist"]["now"], hidden);
            assert_eq!(of_session["who"]["name"], hidden);
            for id in [&of_session["id"], &of_session["who"]["id"]] {
                assert_eq!(id, said, "what it is told apart by");
            }
        }
        assert_eq!(told["lanes"][0]["who"]["name"], hidden);
        assert_eq!(told["summary"]["text"], hidden);
        let plan = json!({ "id": said, "goal": hidden, "pausedWhy": hidden });
        assert_eq!(told["plans"][0], plan);
        assert_eq!(told["needs"][1], floor["needs"][1]);
        assert!(told.get("done").is_none());

        let asks = json!([{ "who": { "kind": "session" }, "ask": "Token: a b" }]);
        let mut told = json!({ "needs": asks, "setAside": asks, "wentAhead": asks });
        hide_in_floor(&mut told, None);
        assert_eq!(told["needs"][0]["ask"], "Token: [hidden]");
        assert_eq!(told["setAside"][0]["ask"], "Token: [hidden]");
        assert_eq!(told["wentAhead"][0]["ask"], "Token: a b");
    }
}
