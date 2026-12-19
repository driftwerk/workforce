//! A person's request keeps going until it is done.
//!
//! A request the person asks is kept on its session, as [`Carrying`], from
//! the turn that asks it until one ends it: who asked, when, and the passes
//! it has carried on for. A pass that reaches its round cap with work left
//! hands over in a working note and the hub carries straight on in a fresh
//! pass, bounded by `[tools.follow_through] carry_ons` and
//! `carry_on_minutes`; a request with none left, or one the agent's spend
//! limit stops, ends plainly blocked and the person is notified. Everything
//! lives in the session, written by the turns' own saves, so a pass cut by a
//! restart is taken up on whichever replica sweeps it, never counted again.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use workforce_agent::carry_on::{blocked_line, AtCap, Blocked, Pass};
use workforce_agent::runner::RunResult;
use workforce_common::channels::desk::DeskTurnContext;
use workforce_common::session::{Session, TurnPrincipal};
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

/// The session metadata key of the request in progress.
const CARRYING: &str = "carrying";

/// How long a pass waits for the turn before it to let the session go.
const WAIT: Duration = Duration::from_secs(20 * 60);

/// What a blocked request asks the person for when it may not go on by itself.
const GO_AHEAD: &str = "a go-ahead to keep going";

/// A person's request in progress on its session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Carrying {
    /// The message it was asked in.
    #[serde(default)]
    pub asked: Option<String>,
    /// When it was asked.
    pub since: DateTime<Utc>,
    /// The fresh passes it has carried on for past its round cap.
    #[serde(default)]
    pub passes: u32,
    /// Whether a pass handed over and the next is still to run.
    #[serde(default)]
    pub due: bool,
}

impl Carrying {
    /// A request asked now, in the message `asked`.
    pub(crate) fn asked(asked: Option<&str>, now: DateTime<Utc>) -> Self {
        Self {
            asked: asked.map(str::to_string),
            since: now,
            passes: 0,
            due: false,
        }
    }

    /// The request `session` holds in progress.
    pub(crate) fn of(session: &Session) -> Option<Self> {
        session
            .metadata
            .get(CARRYING)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    /// What the request's next cap does: carry on while it has a pass and
    /// time left, else report what stops it.
    pub(crate) fn at_cap(&self, config: &FollowThroughConfig, now: DateTime<Utc>) -> AtCap {
        let minutes = i64::from(config.carry_on_minutes);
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
        } else if now >= self.since + chrono::Duration::minutes(minutes) {
            AtCap::Report(Blocked::new(
                format!("I've worked on this for {minutes} minutes, the longest one request runs by itself"),
                GO_AHEAD,
            ))
        } else {
            AtCap::CarryOn(Pass {
                taken: self.passes,
                most: config.carry_ons,
            })
        }
    }

    fn handed_over(self) -> Self {
        Self {
            passes: self.passes + 1,
            due: true,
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
            meta.insert(CARRYING.into(), value);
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

/// The person's request the turn `user` takes on `message` (saved as
/// `asked`) in `session` works on: a fresh one the person asks, or the one
/// in progress that a pass or a resume continues. `None` for every other
/// turn: a heartbeat, a schedule, another agent's hand-off, a check-in, and
/// any turn of a boss conversation.
pub(crate) fn request(
    session: &Session,
    desk: Option<&DeskTurnContext>,
    user: &str,
    message: &str,
    asked: Option<&str>,
    now: DateTime<Utc>,
) -> Option<Carrying> {
    if session.is_boss_conversation() || session.claims_desk_boss() {
        return None;
    }
    match continues(message) {
        true => Carrying::of(session),
        false => crate::desk_floor::asked_by_person(desk, user, message)
            .then(|| Carrying::asked(asked, now)),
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
        Some(request) if config.enabled => request.at_cap(config, now),
        _ if is_automated_source(user) => AtCap::Summarise,
        _ => AtCap::Answer,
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

/// Keep on `session` how the turn on `request` that ran with `at_cap` and
/// came to `result` left it, and tell the person under its answer of the
/// restart a resumed turn carried on past. A pass that spent its
/// rounds carries on, unless the person has said something since (`heard`),
/// which is their next turn, and then its working note offers no "continue":
/// the request was not stopped. Anything else ends the request.
pub(crate) fn settle(
    session: &mut Session,
    request: Option<Carrying>,
    at_cap: &AtCap,
    message: &str,
    heard: bool,
    result: &mut RunResult,
) -> Settled {
    let Some(request) = request else {
        return Settled::Over;
    };
    if message.starts_with(RESUME_PROMPT) && !result.response.ends_with(RESUMED_NOTE) {
        result.response = format!("{}\n\n{RESUMED_NOTE}", result.response.trim_end());
    }
    match at_cap.carries_on() && result.budget_capped && !heard {
        true => {
            request.handed_over().kept(session);
            result.budget_capped = false;
            result.hit_round_cap = false;
            Settled::CarriesOn
        }
        false => {
            ended(session);
            Settled::Over
        }
    }
}

fn ended(session: &mut Session) {
    if let Some(meta) = session.metadata.as_object_mut() {
        meta.remove(CARRYING);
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
    /// The request is over, or nothing is left to run.
    Over,
}

/// Carry the request in progress on `session_id` on, pass after pass, as
/// `principal`, delivering each pass's answer where the session's answers
/// go, until a pass ends it.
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
            Ok(Passed::Again) => continue,
            Ok(Passed::Over) => return,
            Err(e) => {
                tracing::warn!(session = %session_id, error = %format!("{e:#}"), "carrying a person's request on stopped");
                return;
            }
        }
    }
}

/// Run the next pass of the request on `session_id`, when one is due and
/// someone waits on its answer.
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
        drop_request(service, session_id);
        return Ok(Passed::Over);
    };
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
        return conclude(service, &session, &request, &delivery, blocked.lead()).await;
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
        Err(e)
            if e.downcast_ref::<crate::hub_core::live_turns::TurnStopped>()
                .is_some() =>
        {
            drop_request(service, session_id);
            Ok(Passed::Over)
        }
        Err(e) => {
            let blocked = Blocked::new(
                format!("carrying this on failed ({})", format!("{e:#}").trim()),
                "a go-ahead to try again",
            );
            conclude(service, &session, &request, &delivery, blocked.lead()).await
        }
    }
}

/// End `request` on `session` with `answer`, which no turn gave: kept in
/// the conversation, delivered and notified.
async fn conclude(
    service: &Arc<AgentService>,
    session: &Session,
    request: &Carrying,
    delivery: &ResumeDelivery,
    answer: String,
) -> eyre::Result<Passed> {
    if let Some(mut now) = service.sessions.get(&session.id)? {
        ended(&mut now);
        now.add_assistant_message(&answer, workforce_common::session::estimate_tokens(&answer));
        service.sessions.save(&now)?;
    }
    Told::of(session, request).blocked(service, &answer).await;
    deliver(service, session, delivery, answer).await;
    Ok(Passed::Over)
}

fn drop_request(service: &AgentService, session_id: &str) {
    if let Err(e) = service
        .sessions
        .merge_metadata(session_id, serde_json::Map::new(), &[CARRYING])
    {
        tracing::warn!(session = %session_id, error = %e, "dropping a request that no longer carries on");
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
    let mut parts = session.channel.split(':');
    let (Some("slack"), Some(workspace)) = (parts.next(), parts.next()) else {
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
