//! A person's request keeps going until it is done.
//!
//! A request the person asks is kept on its session, as [`Carrying`], from
//! the turn that asks it until one ends it: when it was asked, and the
//! passes it has carried on for. A pass that reaches its round cap with work
//! left hands over in a working note and the hub carries straight on in a
//! fresh pass, bounded by `[tools.follow_through] carry_ons` and
//! `carry_on_minutes`; a request with none left, one whose pass only
//! repeated the last, or one the agent's spend limit stops, ends plainly
//! blocked and the person is notified. Everything lives in the session,
//! written by the turns' own saves, and each pass is taken by exactly one
//! turn, so a pass cut by a restart is taken up on whichever replica sweeps
//! it, never run twice nor counted again.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use workforce_agent::carry_on::{blocked_line, handover, AtCap, Blocked, Pass};
use workforce_agent::runner::RunResult;
use workforce_common::channels::desk::DeskTurnContext;
use workforce_common::session::{Session, SessionStore, TurnPrincipal, CARRYING_KEY};
use workforce_common::settings::FollowThroughConfig;
use workforce_common::subscription::is_automated_source;
use workforce_core::desk::{Importance, NoticeOpen};

use crate::serve::AgentService;
use crate::slack_manager::{ResumeDelivery, RESUME_PROMPT};

/// The message a fresh pass of a person's request is asked with.
pub(crate) const CARRY_ON_PROMPT: &str = "[SYSTEM: Carry straight on with the person's \
     request from where your working note above left it. Your earlier tool calls and their \
     results are above: do not repeat them. Keep going until it is done, or until a hard \
     blocker only the person can clear.]";

/// What a person is told after the answer of a request a restart cut; after
/// it, so a blocked answer still starts with its blocker.
pub(crate) const RESUMED_NOTE: &str =
    "_A hub restart interrupted this, and I carried on where I left off._";

/// How long a pass waits for the turn before it to let the session go.
const WAIT: Duration = Duration::from_secs(20 * 60);

/// What a blocked request asks the person for when it may not go on by itself.
const GO_AHEAD: &str = "a go-ahead to keep going";

/// A pass of a person's request that is not this turn's to run: another
/// instance took it, or none is due.
#[derive(Debug)]
pub(crate) struct PassTaken;

impl std::fmt::Display for PassTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the request's pass is not due here")
    }
}

impl std::error::Error for PassTaken {}

/// Whether `error` says a pass was not this turn's to run.
pub(crate) fn taken_elsewhere(error: &eyre::Report) -> bool {
    error.chain().any(|cause| cause.is::<PassTaken>())
}

/// A person's request in progress on its session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Carrying {
    /// When it was asked.
    pub since: DateTime<Utc>,
    /// The fresh passes it has carried on for past its round cap.
    #[serde(default)]
    pub passes: u32,
    /// Whether a pass handed over and the next is still to run.
    #[serde(default)]
    pub due: bool,
    /// The instance that took the due pass to run it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taker: Option<String>,
    /// The turn record kept open while it carries on, ended with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    /// What the last pass's calls did, so a pass that only repeats it is
    /// stuck ([`workforce_agent::follow_through::did`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub did: Option<String>,
}

impl Carrying {
    /// A request asked at `now`.
    pub(crate) fn asked(now: DateTime<Utc>) -> Self {
        Self {
            since: now,
            passes: 0,
            due: false,
            taker: None,
            record: None,
            did: None,
        }
    }

    /// The request `session` holds in progress.
    pub(crate) fn of(session: &Session) -> Option<Self> {
        session
            .metadata
            .get(CARRYING_KEY)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    /// What stops the request once it has run as long as one may by itself.
    fn overdue(&self, config: &FollowThroughConfig, now: DateTime<Utc>) -> Option<Blocked> {
        let minutes = config.carry_on_minutes;
        (now >= self.since + chrono::Duration::minutes(i64::from(minutes))).then(|| {
            Blocked::new(
                format!("I've worked on this for {minutes} minutes, the longest one request runs by itself"),
                GO_AHEAD,
            )
        })
    }

    /// What the request's next cap does: carry on while it has a pass and
    /// time left, else report what stops it. `carry_ons = 0` keeps every
    /// request to its rounds.
    pub(crate) fn at_cap(&self, config: &FollowThroughConfig, now: DateTime<Utc>) -> AtCap {
        if self.passes >= config.carry_ons {
            AtCap::Report(Blocked::new(
                match self.passes {
                    0 => "this request used the rounds it may take, and it is set not to carry \
                          on by itself"
                        .to_string(),
                    taken => format!(
                        "I've carried this on by myself {taken} time{}, the most one request may",
                        if taken == 1 { "" } else { "s" }
                    ),
                },
                GO_AHEAD,
            ))
        } else if let Some(blocked) = self.overdue(config, now) {
            AtCap::Report(blocked)
        } else {
            AtCap::CarryOn(Pass {
                taken: self.passes,
                most: config.carry_ons,
            })
        }
    }

    /// The request once a pass on it handed over, its turn record `record`
    /// left open and its calls having done `did`.
    fn handed_over(self, record: &str, did: Option<String>) -> Self {
        Self {
            passes: self.passes + 1,
            due: true,
            taker: None,
            record: Some(record.to_string()).filter(|record| !record.is_empty()),
            did,
            ..self
        }
    }

    /// Keep the request on `session`, for its next turn and any replica.
    pub(crate) fn kept(&self, session: &mut Session) {
        if !session.metadata.is_object() {
            session.metadata = serde_json::Value::Object(serde_json::Map::new());
        }
        if let (Some(meta), Ok(value)) =
            (session.metadata.as_object_mut(), serde_json::to_value(self))
        {
            meta.insert(CARRYING_KEY.into(), value);
        }
    }
}

/// Whether `message` is a pass the hub asks of a request in progress, or
/// the re-run of one a restart cut.
fn continues(message: &str) -> bool {
    message.starts_with(CARRY_ON_PROMPT) || message.starts_with(RESUME_PROMPT)
}

/// Whether `message` is a fresh pass of a request in progress.
pub(crate) fn is_pass(message: &str) -> bool {
    message.starts_with(CARRY_ON_PROMPT)
}

/// The person's request the turn `user` takes on `message` in `session`
/// works on: a fresh one the person asks at `now`, or the one in progress
/// that a pass or a resume continues. `None` for every other turn: a
/// heartbeat, a schedule, another agent's hand-off, a check-in, and any turn
/// of a boss conversation.
pub(crate) fn request(
    session: &Session,
    desk: Option<&DeskTurnContext>,
    user: &str,
    message: &str,
    now: DateTime<Utc>,
) -> Option<Carrying> {
    if session.is_boss_conversation() || session.claims_desk_boss() {
        return None;
    }
    match continues(message) {
        true => Carrying::of(session),
        false => {
            crate::desk_floor::asked_by_person(desk, user, message).then(|| Carrying::asked(now))
        }
    }
}

/// The request the turn on `message` in `session_id` runs, once it holds
/// the session: a pass runs only when it takes the one due, so of two
/// replicas, or two waiting carriers, exactly one runs it
/// ([`workforce_common::session::SessionStore::take_pass`]); a resume takes
/// the pass a restart cut, when one was due. [`PassTaken`] when it is not
/// this turn's.
pub(crate) fn taken(
    service: &AgentService,
    session_id: &str,
    message: &str,
    request: Option<Carrying>,
) -> eyre::Result<Option<Carrying>> {
    match request {
        Some(mut request) if request.due => {
            if !service.sessions.take_pass(session_id, request.passes)? {
                return Err(PassTaken.into());
            }
            request.taker = Some(workforce_common::instance::process_instance_id().to_string());
            Ok(Some(request))
        }
        _ if is_pass(message) => Err(PassTaken.into()),
        request => Ok(request),
    }
}

/// What a turn does once its rounds are spent: a person's request carries
/// on or reports, an automated turn summarises, and any other conversation
/// answers as it always has.
pub(crate) fn at_cap(
    config: &FollowThroughConfig,
    request: Option<&Carrying>,
    user: &str,
    now: DateTime<Utc>,
) -> AtCap {
    match request {
        Some(request) => request.at_cap(config, now),
        None if is_automated_source(user) => AtCap::Summarise,
        None => AtCap::Answer,
    }
}

/// How a person's request stands once a turn on it has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settled {
    /// It carries straight on in a fresh pass.
    CarriesOn,
    /// It is over, done or blocked.
    Over,
}

/// What a pass that changed nothing since the last one is blocked by.
fn stuck() -> Blocked {
    Blocked::new(
        "I'm stuck: my last pass at this did nothing the one before it hadn't",
        "a pointer on how to get past it",
    )
}

/// Keep on `session` how the turn on `request` that ran with `at_cap`, its
/// turn record `record`, came to `result`, and tell the person under its
/// answer of the restart a resumed turn carried on past. A pass that spent
/// its rounds carries on, unless the person has said something since
/// (`heard`), which is their next turn, or its calls only did again what
/// the last pass's did, which is stuck; neither then says it carries on.
/// Anything else ends the request.
pub(crate) fn settle(
    session: &mut Session,
    request: Option<Carrying>,
    at_cap: &AtCap,
    message: &str,
    heard: bool,
    record: &str,
    result: &mut RunResult,
) -> Settled {
    let Some(request) = request else {
        return Settled::Over;
    };
    if message.starts_with(RESUME_PROMPT) && !result.response.ends_with(RESUMED_NOTE) {
        result.response = format!("{}\n\n{RESUMED_NOTE}", result.response.trim_end());
    }
    if !(at_cap.carries_on() && result.budget_capped) {
        ended(session);
        return Settled::Over;
    }
    let did = workforce_agent::follow_through::did(&result.tool_invocations);
    let worked = handover(&result.response).to_string();
    match (heard, did.is_none() || did == request.did) {
        (true, _) => result.response = worked,
        (false, true) => result.response = stuck().led(&worked),
        (false, false) => {
            request.handed_over(record, did).kept(session);
            result.budget_capped = false;
            result.hit_round_cap = false;
            return Settled::CarriesOn;
        }
    }
    ended(session);
    Settled::Over
}

fn ended(session: &mut Session) {
    if let Some(meta) = session.metadata.as_object_mut() {
        meta.remove(CARRYING_KEY);
    }
}

/// Whether the sweep should run the turn of `session` again although an
/// answer follows its question: the answer was a pass's working note, and
/// the next pass never ran.
pub(crate) fn pass_due(session: &Session) -> bool {
    Carrying::of(session).is_some_and(|carrying| carrying.due)
}

/// The note on the fresh start of `request`, kept before its turn runs so a
/// restart mid-turn finds it.
pub(crate) fn begun(session: &mut Session, request: Option<&Carrying>) {
    if let Some(request) = request {
        request.kept(session);
    }
}

/// The turn record a turn that does not stream keeps on a person's request,
/// so a restart before its next pass finds the request: ended when dropped,
/// on every way out of the turn, unless the request carries on.
pub(crate) struct Record {
    sessions: Arc<dyn SessionStore>,
    session_id: String,
    token: String,
}

impl Record {
    /// Open the record of the turn on `session`'s last message, as
    /// `principal`.
    pub(crate) fn begin(
        sessions: &Arc<dyn SessionStore>,
        session: &Session,
        principal: &TurnPrincipal,
    ) -> Self {
        Self {
            sessions: Arc::clone(sessions),
            session_id: session.id.clone(),
            token: crate::turn_loop::begin_turn_record(
                sessions,
                &session.id,
                session.messages.last().map(|m| m.id.as_str()),
                principal,
            ),
        }
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// Leave the record open for the pass after this turn.
    pub(crate) fn keep(mut self) {
        self.token.clear();
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        if !self.token.is_empty() {
            crate::serve::end_turn_record(&self.sessions, &self.session_id, &self.token);
        }
    }
}

/// What follows a turn on `request` once its session is saved: the next
/// pass, when it carries on and no pass already runs it, and the person told
/// when it ended blocked.
pub(crate) fn follow(
    service: &Arc<AgentService>,
    session: &Session,
    request: Option<&Carrying>,
    carried: Settled,
    message: &str,
    answer: &str,
    principal: TurnPrincipal,
) {
    let Some(request) = request else {
        return;
    };
    if carried == Settled::CarriesOn && !is_pass(message) {
        tokio::spawn(carry_on(Arc::clone(service), session.id.clone(), principal));
    }
    if blocked_line(answer).is_some() {
        let told = Told::of(session, request);
        let (service, answer) = (Arc::clone(service), answer.to_string());
        tokio::spawn(async move { told.blocked(&service, &answer).await });
    }
}

/// Whom a request's blocker is told to, and which request it is.
struct Told {
    session_id: String,
    owner: String,
    asked: DateTime<Utc>,
}

impl Told {
    fn of(session: &Session, request: &Carrying) -> Self {
        Self {
            session_id: session.id.clone(),
            owner: session.owner.clone(),
            asked: request.since,
        }
    }

    /// Tell the person their request is blocked, when `answer` leads with
    /// it, through the notification path: once a request.
    async fn blocked(&self, service: &AgentService, answer: &str) {
        let Some(line) = blocked_line(answer) else {
            return;
        };
        let Some(store) = crate::notices::install(&service.config).await else {
            return;
        };
        let sent = crate::notices::send::send(
            store.as_ref(),
            crate::notices::send::Reach {
                service,
                voice: None,
            },
            &self.owner,
            crate::notices::send::Sending {
                title: line.chars().take(crate::notices::TITLE_MAX).collect(),
                body: answer.chars().take(crate::notices::BODY_MAX).collect(),
                open: Some(NoticeOpen::Session(self.session_id.clone())),
                importance: Importance::Important,
                key: Some(format!(
                    "blocked:{}:{}",
                    self.session_id,
                    self.asked.timestamp_millis()
                )),
                exempt: false,
            },
            Utc::now(),
        )
        .await;
        if let Err(e) = sent {
            tracing::warn!(session = %self.session_id, error = %format!("{e:#}"), "telling the person their request is blocked failed");
        }
    }
}

/// What one pass came to.
enum Passed {
    /// It handed over again: another pass is due.
    Again,
    /// The request is over, or the pass is not this carrier's to run.
    Over,
}

/// Carry the request in progress on `session_id` on, pass after pass, as
/// `principal`, delivering each pass's answer where the session's answers
/// go, until a pass ends it. A conversation busy past the wait is waited on
/// again, bounded by the request's minutes; a hub shutting down leaves the
/// pass due for the replica that sweeps it; anything else ends the request
/// plainly blocked.
pub(crate) async fn carry_on(
    service: Arc<AgentService>,
    session_id: String,
    principal: TurnPrincipal,
) {
    let (service, session_id, principal) = (&service, session_id.as_str(), &principal);
    loop {
        let passed = crate::live_turns::when_free(
            service,
            || Some(session_id.to_string()),
            WAIT,
            crate::shutdown::begun(),
            || pass(service, session_id, principal),
        )
        .await;
        match passed {
            Ok(Passed::Again) => {}
            Ok(Passed::Over) => return,
            Err(e) => match e.downcast_ref::<crate::live_turns::Unfreed>() {
                Some(crate::live_turns::Unfreed::Busy) => {}
                Some(crate::live_turns::Unfreed::Stopped) => return,
                None => return failed(service, session_id, &e).await,
            },
        }
    }
}

/// Run the next pass of the request on `session_id`, when one is due and
/// someone waits on its answer; past its minutes, it ends blocked instead.
async fn pass(
    service: &Arc<AgentService>,
    session_id: &str,
    principal: &TurnPrincipal,
) -> eyre::Result<Passed> {
    let Some(session) = service.sessions.get(session_id)? else {
        return Ok(Passed::Over);
    };
    let Some(request) = Carrying::of(&session).filter(|carrying| carrying.due) else {
        return Ok(Passed::Over);
    };
    let Some(delivery) = crate::slack_manager::delivery_for(&session)
        .filter(|_| !crate::slack_manager::already_handed_over(&session))
    else {
        drop_request(service, &session, &request);
        return Ok(Passed::Over);
    };
    if let Some(blocked) = request.overdue(&service.config.tools.follow_through, Utc::now()) {
        return conclude(service, &session, &request, &delivery, blocked).await;
    }
    let denied = crate::user_config::as_principal(
        principal,
        crate::turn_loop::admit_turn_or_deny(service, principal.run_as.as_deref(), None, None),
    )
    .await;
    if let Some(denied) = denied {
        let blocked = Blocked::new(
            format!(
                "my spend limit stopped me carrying this on ({})",
                denied.trim()
            ),
            "a higher limit, or a go-ahead once it resets",
        );
        return conclude(service, &session, &request, &delivery, blocked).await;
    }
    let ran =
        crate::slack_manager::resume_turn(service, &session, principal, &delivery, CARRY_ON_PROMPT)
            .await;
    match ran {
        Ok(answer) => {
            deliver(service, &session, &delivery, answer).await;
            let due = service
                .sessions
                .get(session_id)?
                .is_some_and(|now| pass_due(&now));
            Ok(if due { Passed::Again } else { Passed::Over })
        }
        Err(e) if crate::session_turn_claim::held(&e) => Err(e),
        Err(e) if taken_elsewhere(&e) => Ok(Passed::Over),
        Err(e)
            if e.downcast_ref::<crate::hub_core::live_turns::TurnStopped>()
                .is_some() =>
        {
            drop_request(service, &session, &request);
            Ok(Passed::Over)
        }
        Err(e) => {
            let blocked = Blocked::new(
                format!("carrying this on failed ({})", format!("{e:#}").trim()),
                "a go-ahead to try again",
            );
            conclude(service, &session, &request, &delivery, blocked).await
        }
    }
}

/// End the request on `session_id` that carrying on failed for with
/// `error`, when it is still due and someone waits on it.
async fn failed(service: &Arc<AgentService>, session_id: &str, error: &eyre::Report) {
    tracing::warn!(session = %session_id, error = %format!("{error:#}"), "carrying a person's request on failed");
    let Ok(Some(session)) = service.sessions.get(session_id) else {
        return;
    };
    let (Some(request), Some(delivery)) = (
        Carrying::of(&session).filter(|carrying| carrying.due),
        crate::slack_manager::delivery_for(&session),
    ) else {
        return;
    };
    let blocked = Blocked::new(
        format!("carrying this on failed ({})", format!("{error:#}").trim()),
        "a go-ahead to try again",
    );
    if let Err(e) = conclude(service, &session, &request, &delivery, blocked).await {
        tracing::warn!(session = %session_id, error = %format!("{e:#}"), "ending a request that failed to carry on");
    }
}

/// End `request` on `session` at `blocked`, which no turn said, when its
/// due pass is this carrier's: one of this instance's turns took it, or it
/// takes it now. Kept in the conversation, delivered and notified, and its
/// turn record ended.
async fn conclude(
    service: &Arc<AgentService>,
    session: &Session,
    request: &Carrying,
    delivery: &ResumeDelivery,
    blocked: Blocked,
) -> eyre::Result<Passed> {
    let Some(mut now) = service.sessions.get(&session.id)? else {
        return Ok(Passed::Over);
    };
    let me = workforce_common::instance::process_instance_id();
    let ours = Carrying::of(&now).is_some_and(|held| {
        held.due && held.passes == request.passes && held.taker.as_deref() == Some(me)
    });
    if !ours && !service.sessions.take_pass(&session.id, request.passes)? {
        return Ok(Passed::Over);
    }
    let answer = blocked.lead();
    ended(&mut now);
    now.add_assistant_message(&answer, workforce_common::session::estimate_tokens(&answer));
    service.sessions.save(&now)?;
    end_record(service, session, request);
    Told::of(session, request).blocked(service, &answer).await;
    deliver(service, session, delivery, answer).await;
    Ok(Passed::Over)
}

/// Drop `request` from `session`, which nobody waits on any more, with its
/// turn record.
fn drop_request(service: &AgentService, session: &Session, request: &Carrying) {
    if let Err(e) =
        service
            .sessions
            .merge_metadata(&session.id, serde_json::Map::new(), &[CARRYING_KEY])
    {
        tracing::warn!(session = %session.id, error = %e, "dropping a request that no longer carries on");
    }
    end_record(service, session, request);
}

fn end_record(service: &AgentService, session: &Session, request: &Carrying) {
    if let Some(record) = &request.record {
        crate::serve::end_turn_record(&service.sessions, &session.id, record);
    }
}

/// Hand a pass's `answer` to where `session`'s answers go.
async fn deliver(
    service: &AgentService,
    session: &Session,
    delivery: &ResumeDelivery,
    answer: String,
) {
    let Some(push) = crate::session_push::installed() else {
        tracing::warn!(session = %session.id, "no session push installed; the pass's answer stays in the conversation");
        return;
    };
    let surfaces = slack_surface(service, session).await;
    crate::slack_manager::deliver_resumed(service, delivery, &surfaces, push, &session.id, answer)
        .await;
}

/// The surface of the Slack workspace `session` is in, if it is in one.
async fn slack_surface(
    service: &AgentService,
    session: &Session,
) -> Vec<Arc<dyn workforce_common::channels::ChannelSurface>> {
    let Some(workspace) = crate::slack_manager::slack_workspace(session) else {
        return Vec::new();
    };
    service
        .surface_registry
        .read()
        .await
        .get(&workforce_common::channels::SurfaceKey::workspace(
            "slack", workspace,
        ))
        .cloned()
        .into_iter()
        .collect()
}

#[cfg(test)]
#[path = "carry_on_tests.rs"]
mod tests;
