//! The boss's decision log on the hub (the boss understands sessions, H4):
//! each crew action a boss performs, each question it gives the person and
//! each line or work turn it ends doing nothing is recorded as it happens,
//! never read out of what it said. Recording is a store write, outside the
//! check-in budget and the held list, and never stops an action: a write
//! that fails is logged. Undo is honest per action ([`undo_of`]), done as
//! the person, and recorded too.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::desk::DeliveryKind;
use workforce_desk::crew::{self, By, Extras, Kind, PartyKind, UndoRefused};
use workforce_desk::decision::{BossDecision, DecisionKind, Handled, How, Need, Undo, UndoPlan};
use workforce_desk::given::Giver;
use workforce_desk::line::{Delivery, LineMessage};

use super::actions::{Action, Target};
use super::watcher::reported;
use super::CrewHub;

/// The reading tool over the log.
pub const NAME: &str = "crew.decisions";

pub const DESCRIPTION: &str = "What you decided for the person, from Desk's log of it (since: a time, default the start of today): each thing you did for a session, each question you gave the person and each turn you let a session wait, with its time, why, and whether it was undone; grouped by session, with how many of the needs (approvals, questions, stalls) you handled yourself. Answer \"what did you decide?\" from this, never from memory.";

pub fn schema() -> Value {
    json!({ "type": "object", "properties": {
        "since": { "type": "string", "description": "An RFC 3339 time; the start of today when left out" },
        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
    }})
}

/// What a performed action left behind that its undo needs, handed back by
/// [`CrewHub::perform`]'s branches: never read from what it said.
#[derive(Debug, Default, Clone)]
pub(crate) struct Done {
    /// The line message it sent a session, and how it went.
    pub line: Option<(Uuid, Delivery)>,
    /// The session it started.
    pub started: Option<Uuid>,
    /// The session it closed has a conversation to resume.
    pub resumable: bool,
    /// The session it closed was removed from Desk too: what brings it
    /// back on Undo.
    pub removed: Option<workforce_desk::KeptSession>,
    /// The session it removed was closed already: Undo brings it back
    /// closed, not resumed.
    pub closed_before: bool,
}

/// What was true before the action that its undo goes back to.
#[derive(Debug, Default, Clone)]
pub(crate) struct Before {
    pub mode: Option<String>,
    /// A dialog's question its boss answers (by denying its start, with the
    /// answer as its reason): what it asked.
    pub question: Option<String>,
    /// A plan its boss reviewed at its start (approved, or changes asked
    /// for): its heading.
    pub plan: Option<String>,
    /// The name of the session it closes, as the person knew it.
    pub name: Option<String>,
    /// The request it allows (its tool and what it runs): whether that is
    /// important to tell.
    pub request: Option<String>,
}

/// How `action`, done as `done` says, is undone: the kind, and what the
/// undo does. Pure, so the whole matrix is tested without a desk.
pub(crate) fn undo_of(action: &Action, done: &Done, before: &Before) -> (Undo, Option<UndoPlan>) {
    match action {
        Action::Nudge {
            to: Target::Session(s),
            message,
            reply_to,
        } => match done.line {
            Some((id, delivery)) => {
                let delivered = !matches!(delivery, Delivery::Queued | Delivery::Held);
                let plan = UndoPlan::Line {
                    session: *s,
                    message: id,
                    text: message.clone(),
                    ask: *reply_to,
                    delivered,
                };
                match delivery {
                    Delivery::Queued | Delivery::Held => (Undo::Withdraw, Some(plan)),
                    Delivery::Handed | Delivery::Delivered | Delivery::Noted => {
                        (Undo::Correct, Some(plan))
                    }
                    // It never goes in, or was given up on: nothing to
                    // take back.
                    Delivery::Refused | Delivery::Withdrawn | Delivery::Unreceived => {
                        (Undo::None, None)
                    }
                }
            }
            None => (Undo::None, None),
        },
        Action::SetMode { session, .. } => match &before.mode {
            Some(mode) => (
                Undo::Reverse,
                Some(UndoPlan::SetMode {
                    session: *session,
                    mode: mode.clone(),
                }),
            ),
            None => (Undo::None, None),
        },
        Action::TakeOn { session } => {
            (Undo::Reverse, Some(UndoPlan::Release { session: *session }))
        }
        Action::Release { session, .. } => {
            (Undo::Reverse, Some(UndoPlan::TakeOn { session: *session }))
        }
        Action::MoveTicket {
            ticket,
            id,
            was: Some(was),
            ..
        } => (
            Undo::Reverse,
            Some(UndoPlan::MoveTicket {
                ticket: ticket.clone(),
                id: *id,
                state: serde_json::to_value(was)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
            }),
        ),
        Action::Stop { session } => (
            Undo::Reverse,
            Some(UndoPlan::Resume {
                session: *session,
                prompt: None,
            }),
        ),
        // Reopened by resuming it; one with no conversation has nothing
        // to resume, and one closed already, nothing to undo unless it was
        // removed.
        Action::Close { session, .. } => {
            let plan = UndoPlan::Reopen {
                session: *session,
                name: before.name.clone().unwrap_or_default(),
                removed: done.removed.clone().map(Box::new),
                closed_before: done.closed_before,
            };
            let undoes = match done.closed_before {
                true => done.removed.is_some(),
                false => done.resumable,
            };
            match undoes {
                true => (Undo::Reverse, Some(plan)),
                false => (Undo::None, Some(plan)),
            }
        }
        Action::Interrupt { session } => (
            Undo::Reverse,
            Some(UndoPlan::Resume {
                session: *session,
                prompt: Some("carry on".into()),
            }),
        ),
        Action::StartSession { .. } => match done.started {
            Some(session) => (Undo::Reverse, Some(UndoPlan::StopStarted { session })),
            None => (Undo::None, None),
        },
        // What ran (an approval, a deny, a restart, a hand-out, a message to
        // an agent) is fixed forward, by a new session or the person.
        _ => (Undo::None, None),
    }
}

/// The session a decision about `action` is about.
fn session_of(action: &Action, done: &Done) -> Option<Uuid> {
    match action {
        Action::TakeOn { session } | Action::Release { session, .. } => Some(*session),
        Action::StartSession { .. } => done.started,
        a => CrewHub::session_of(a),
    }
}

/// The need it settled, and its ref.
fn need_of(action: &Action) -> (Need, Option<String>) {
    match action {
        Action::Approve { approval, .. } | Action::Deny { approval, .. } => {
            (Need::Approval, Some(approval.to_string()))
        }
        Action::Nudge {
            reply_to: Some(ask),
            ..
        } => (Need::Question, Some(ask.to_string())),
        _ => (Need::Choice, None),
    }
}

/// The full text `action` sent a session or an agent, when it sent one.
fn message_of(action: &Action) -> Option<&str> {
    match action {
        Action::Nudge { message, .. } => Some(message),
        Action::Resume { prompt, .. } | Action::Restart { prompt, .. } => prompt.as_deref(),
        Action::StartSession { goal, .. } => Some(goal),
        Action::Assign { task, .. } => Some(task),
        Action::AssignTicket { text, .. } => Some(text),
        _ => None,
    }
}

/// Whether `action` (with what was true `before` it, done by `by`) is
/// important enough to be told ("Decided without you"): it overrode a
/// session, allowed a request that merges, releases, deletes or spends, or
/// told a session to do one of those, now or later.
pub(crate) fn important_of(
    action: &Action,
    before: &Before,
    by: &By,
) -> Option<workforce_desk::update_cadence::Important> {
    use workforce_desk::update_cadence::{important, ActionKind};
    let (kind, text) = match action {
        Action::Nudge { message, .. } => (ActionKind::Message, message.clone()),
        // A dialog's question, answered by denying its start with the answer.
        Action::Deny { .. } if before.question.is_some() => (ActionKind::Message, why_of(by)),
        // A plan approved, or sent back for changes: no step of its own.
        Action::Approve { .. } | Action::Deny { .. } if before.plan.is_some() => {
            (ActionKind::Other, String::new())
        }
        Action::Approve { .. } => (
            ActionKind::Approve,
            before.request.clone().unwrap_or_default(),
        ),
        Action::Deny { .. } => (ActionKind::Deny, String::new()),
        Action::Stop { .. }
        | Action::Interrupt { .. }
        | Action::SetMode { .. }
        | Action::Close { .. } => (ActionKind::Override, String::new()),
        _ => (ActionKind::Other, String::new()),
    };
    important(kind, &text)
}

/// What `said` (the action's own account, "started web (…); you run it")
/// says before its detail: the plain short line.
fn said_short(said: &str) -> &str {
    let cut = [";", " (", ": "]
        .iter()
        .filter_map(|p| said.find(p))
        .min()
        .unwrap_or(said.len());
    said[..cut].trim()
}

/// The whole of `why` once the level's tag (" (at Act fully)") is said.
fn why_of(by: &By) -> String {
    by.reason.clone().unwrap_or_default()
}

/// A decision's short why, saying what the call of its own that made it
/// spent when one did: the person's to read, never a session's.
fn with_spend(why: String, by: &By) -> String {
    match (
        by.party.turn.as_ref().and_then(crew::Turn::spent),
        why.trim(),
    ) {
        (None, _) => why,
        (Some(s), "") => format!("Decided in {}.", s.said()),
        (Some(s), w) => format!("{} ({}).", w.trim_end_matches('.'), s.said()),
    }
}

/// Decisions being kept. An update says the decisions timed after its last
/// and up to now, then moves its mark to now; a decision timed before now
/// but written after it read them would never be said. So each decision is
/// timed and written under this held shared, and an update takes it whole
/// before it reads them ([`CrewHub::decisions_settled`]): by then every
/// decision timed before its now is written, and every one timed after
/// is timed after it.
#[derive(Default)]
pub(crate) struct Kept(pub(super) tokio::sync::RwLock<()>);

impl CrewHub {
    /// The boss a decision by `by` is recorded for: a boss overseeing
    /// here, or a boss on another hub served from a grant while it is at
    /// Act fully in force here, whose every decision on this engine's
    /// sessions is then kept here, with its reason and Undo. The person
    /// (saying yes to a suggestion), Desk, and a served boss short of Act
    /// fully record none here: theirs are kept where they are made.
    pub(crate) fn deciding_boss(&self, by: &By) -> Option<String> {
        if by.party.kind != PartyKind::Manager {
            return None;
        }
        let id = &by.party.id;
        let here = match workforce_desk::grant::is_served(id) {
            // Its decision from the decide loop, judged just before it was
            // done, is recorded whatever its grant reads as now.
            true => self.is_deciding(id) || self.served_full(id).is_some_and(|f| f.unbound),
            false => self.overseer_named(id).is_some(),
        };
        here.then(|| id.clone())
    }

    /// How many decisions `boss` has recorded about `session` (and about no
    /// session), for telling whether a turn did anything.
    pub(crate) fn acted_mark(&self, boss: &str, session: Uuid) -> (u64, u64) {
        let acted = self.acted.lock();
        (
            acted
                .get(&(boss.to_string(), Some(session)))
                .copied()
                .unwrap_or(0),
            acted.get(&(boss.to_string(), None)).copied().unwrap_or(0),
        )
    }

    /// `boss` did something about `session` (a decision, or a suggestion).
    pub(crate) fn acted_on(&self, boss: &str, session: Option<Uuid>) {
        *self
            .acted
            .lock()
            .entry((boss.to_string(), session))
            .or_default() += 1;
    }

    /// Keeps `d`, counted as something its boss did. A write that fails is
    /// logged, never the action's failure.
    pub(crate) async fn record(&self, d: &mut BossDecision) {
        self.acted_on(&d.boss, d.session);
        self.keep_logged(d).await;
    }

    async fn keep_logged(&self, d: &mut BossDecision) {
        if let Err(e) = self.keep(d).await {
            tracing::warn!(boss = %d.boss, error = %e, "a boss's decision wasn't kept");
        }
    }

    /// Writes `d`, timed now: as it is written, so an update that reads
    /// decisions up to a time never misses one timed before it and written
    /// after ([`Kept`]).
    async fn keep(&self, d: &mut BossDecision) -> eyre::Result<()> {
        let _keeping = self.keeping.0.read().await;
        d.at = crew::now();
        self.desk.store().decision_put(d).await
    }

    /// Waits until every decision timed so far is written, or failed: what
    /// an update reads of them up to now is then all there will be.
    pub(crate) async fn decisions_settled(&self) {
        drop(self.keeping.0.write().await);
    }

    /// What `before` an action knows that its undo goes back to.
    pub(crate) fn before(&self, action: &Action) -> Before {
        match action {
            Action::SetMode { session, .. } => Before {
                mode: self
                    .desk
                    .view(*session)
                    .ok()
                    .and_then(|v| v.mode)
                    .map(|m| m.as_str().to_string()),
                ..Before::default()
            },
            Action::Deny { session, approval } | Action::Approve { session, approval }
                if self.desk.asks_in_dialog(*session) =>
            {
                let asked = self
                    .desk
                    .view(*session)
                    .ok()
                    .and_then(|v| v.pending)
                    .filter(|p| p.id == *approval);
                match asked {
                    Some(p) if p.tool == "Plan" => Before {
                        plan: Some(p.detail),
                        ..Before::default()
                    },
                    Some(p) if matches!(action, Action::Deny { .. }) => Before {
                        question: Some(p.detail),
                        ..Before::default()
                    },
                    _ => Before::default(),
                }
            }
            Action::Close { session, .. } => Before {
                name: self.desk.view(*session).ok().map(|v| v.label().to_string()),
                ..Before::default()
            },
            Action::Approve { session, approval } => Before {
                request: self
                    .desk
                    .view(*session)
                    .ok()
                    .and_then(|v| v.pending)
                    .filter(|p| p.id == *approval)
                    .map(|p| format!("{}: {}", p.tool, p.detail)),
                ..Before::default()
            },
            _ => Before::default(),
        }
    }

    /// Records what `action`, done by `by` and said as `said`, decided, when
    /// it is a boss's here. Escalating is recorded where it happens
    /// ([`Self::record_escalated`]).
    pub(crate) async fn record_action(
        &self,
        action: &Action,
        by: &By,
        said: &str,
        done: &Done,
        before: &Before,
    ) -> Option<BossDecision> {
        if matches!(action, Action::Escalate { .. }) {
            return None;
        }
        let boss = self.deciding_boss(by)?;
        let (need, need_ref) = need_of(action);
        let what = match action {
            Action::Nudge {
                to: Target::Session(s),
                message,
                reply_to: None,
            } => format!(
                "told {} “{}”",
                self.name_of_session(*s),
                crew::clip(message, 200)
            ),
            Action::Nudge {
                to: Target::Session(s),
                message,
                reply_to: Some(ask),
            } => {
                let question = self.questions.lock().get(ask).cloned();
                match question {
                    Some(q) => format!(
                        "answered {}'s question “{}” with “{}”",
                        self.name_of_session(*s),
                        crew::one_line(&q, 160),
                        crew::clip(message, 200)
                    ),
                    None => format!(
                        "answered {} with “{}”",
                        self.name_of_session(*s),
                        crew::clip(message, 200)
                    ),
                }
            }
            Action::Approve { session, .. } if before.plan.is_some() => format!(
                "approved {}'s plan “{}”",
                self.name_of_session(*session),
                crew::one_line(before.plan.as_deref().unwrap_or_default(), 160),
            ),
            Action::Deny { session, .. } if before.plan.is_some() => format!(
                "asked {} to change its plan “{}”: “{}”",
                self.name_of_session(*session),
                crew::one_line(before.plan.as_deref().unwrap_or_default(), 160),
                crew::clip(&why_of(by), 200)
            ),
            Action::Deny { session, .. } if before.question.is_some() => format!(
                "answered {}'s question “{}” with “{}”",
                self.name_of_session(*session),
                crew::one_line(before.question.as_deref().unwrap_or_default(), 160),
                crew::clip(&why_of(by), 200)
            ),
            _ => crew::clip(said, 240),
        };
        // The short line never quotes what was sent: that is its message.
        let brief = match action {
            Action::Nudge {
                to: Target::Session(s),
                reply_to: Some(_),
                ..
            } => format!("Answered {}'s question.", self.name_of_session(*s)),
            Action::Nudge {
                to: Target::Session(s),
                ..
            } => format!("Sent {} a message.", self.name_of_session(*s)),
            _ => said_short(said).to_string(),
        };
        // A boss on another hub is named with its hub, and the home's own
        // as at home, in the lines the person reads.
        let what = super::remote_decide::named(&boss, what);
        let brief = match boss.contains('/') {
            true => super::remote_decide::named(&boss, brief.trim_end_matches('.').to_string()),
            false => brief,
        };
        // One made by a preference says so (its why already cites it).
        let how = match by.preference {
            Some(_) => How::Preference,
            None => How::Own,
        };
        let mut d = BossDecision::new(&boss, need, &what, &why_of(by), how)
            .briefly(&brief, message_of(action));
        d.brief_why = with_spend(d.brief_why, by);
        d.need_ref = need_ref;
        d.session = session_of(action, done);
        d.preference = by.preference;
        let (undo, plan) = undo_of(action, done, before);
        d.undo = undo;
        d.action = plan.map(|p| p.value()).unwrap_or(Value::Null);
        d.important = important_of(action, before, by);
        self.record(&mut d).await;
        // Its words are the boss's own when its turn had read no outside
        // content and they quote no session's: Desk keeps that with it, so
        // its log reads them as its own ([`Self::decision_log`]).
        let quotes = before.question.is_some()
            || before.plan.is_some()
            || matches!(
                action,
                Action::Nudge {
                    reply_to: Some(_),
                    ..
                }
            );
        if super::watcher::turn_carries().is_none() && by.outside.is_none() && !quotes {
            self.stamp_written(d.id, false).await;
        }
        if let Some(p) = d.preference {
            self.preference_used(p).await;
        }
        Some(d)
    }

    /// Records that `action`, which a boss acting at Act or Act fully
    /// wanted to do, became a suggestion for the person because of a
    /// setting or rule (`why`, which names it), said as `said`: the
    /// decision line tells the person what to allow if they want it done.
    /// An answer to a session's question is recorded where it is given to
    /// the person ([`Self::record_escalated`]); at Suggest, suggesting is
    /// the work and nothing is recorded.
    pub(crate) async fn record_drafted(
        &self,
        action: &Action,
        by: &By,
        said: &str,
        why: &str,
        level: workforce_common::oversight::Level,
    ) {
        if !level.acts()
            || matches!(
                action,
                Action::Nudge {
                    reply_to: Some(_),
                    ..
                } | Action::Escalate { .. }
                    | Action::ChangeOversight { .. }
                    | Action::Preference { .. }
                    | Action::MachineRun { .. }
            )
        {
            return;
        }
        let Some(boss) = self.deciding_boss(by) else {
            return;
        };
        // Unbound, what it holds (the person driving, a mode kept) is no
        // setting of theirs to allow.
        if self.by_unbound(by) {
            return;
        }
        let (need, need_ref) = need_of(action);
        // Suggested again, the same need is one escalation.
        if let Some(r) = need_ref.as_deref() {
            let since = crew::now() - chrono::Duration::days(1);
            if self
                .desk
                .store()
                .decision_escalated_since(&boss, r, since)
                .await
                .unwrap_or(false)
            {
                return;
            }
        }
        let what = format!("left it to you: {}", crew::clip(said, 240));
        let why = format!(
            "I couldn't do it myself: {}. It's yours to do, or to allow.",
            why.trim().trim_end_matches('.')
        );
        let mut d = BossDecision::new(&boss, need, &what, &why, How::Escalated)
            // A draft left to the person was never sent: no message.
            .briefly("Left it to you.", None);
        d.kind = DecisionKind::Escalated;
        d.need_ref = need_ref;
        d.session = session_of(action, &Done::default());
        self.record(&mut d).await;
    }

    /// Records a session's question `ask` given to the person by `by`,
    /// saying `why`, when it is a boss's here.
    pub(crate) async fn record_escalated(&self, q: &LineMessage, by: &By, why: &str) {
        let Some(boss) = self.deciding_boss(by) else {
            return;
        };
        let what = format!(
            "gave you {}'s question “{}”",
            q.from.name,
            crew::one_line(
                &workforce_desk::line::without_marks(workforce_desk::line::unstamped(
                    q.headline(),
                    &q.from.name
                )),
                160
            )
        );
        let mut d = BossDecision::new(&boss, Need::Question, &what, why, How::Escalated)
            .briefly(&format!("Gave you {}'s question.", q.from.name), None);
        d.kind = DecisionKind::Escalated;
        d.need_ref = Some(q.id.to_string());
        d.session = q.from_session();
        self.record(&mut d).await;
    }

    /// Records that `boss`'s line or work turn on `session` ended doing
    /// nothing, with what it said (`reply`) as why. A work turn's session
    /// waits for its next step: its undo tells it to go ahead.
    pub(crate) async fn record_nothing(&self, boss: &str, session: Uuid, work: bool, reply: &str) {
        let name = self.name_of_session(session);
        let why = match crew::one_line(reply, 300) {
            w if w.is_empty() => "It didn't say why.".to_string(),
            w => w,
        };
        let (need, what) = match work {
            true => (Need::TurnEnd, format!("let {name} wait")),
            false => (Need::Choice, format!("sent {name} nothing")),
        };
        let mut d = BossDecision::new(boss, need, &what, &why, How::Own).briefly(&what, None);
        d.kind = DecisionKind::LeftAlone;
        d.session = Some(session);
        if work {
            d.undo = Undo::Reverse;
            d.action = UndoPlan::GoAhead { session }.value();
        }
        self.keep_logged(&mut d).await;
    }

    pub(crate) fn name_of_session(&self, id: Uuid) -> String {
        self.desk
            .view(id)
            .map(|v| v.label().to_string())
            .unwrap_or_else(|_| "a session".into())
    }

    /// Puts decision `d` in its boss's DM, said verbatim from the row, with
    /// its Undo where it has one.
    pub(crate) async fn post_decision(&self, d: &BossDecision) {
        let Some((service, _)) = self.overseer_named(&d.boss) else {
            return;
        };
        let Some(owner) = self.person(Some(&service)) else {
            return;
        };
        let extras = Extras {
            decisions: vec![d.line()],
            ..Default::default()
        };
        let delivery = crate::desk_surface::Delivery::text(DeliveryKind::Notice, d.said());
        if let Err(e) = self
            .deliver_with_extras(&service, &owner, delivery, &extras)
            .await
        {
            tracing::warn!(error = %e, "putting a decision in the DM failed");
        }
    }

    /// Undoes decision `id` as the person, as its kind allows, and records
    /// that as a decision of its own. Once only.
    pub(crate) async fn undo(&self, id: Uuid) -> Result<String, UndoRefused> {
        let store = self.desk.store();
        let found = store.decision(id).await.map_err(|e| {
            tracing::warn!(error = %e, "a decision couldn't be read");
            UndoRefused::Cant("Something went wrong on this Mac.".into())
        })?;
        let d = found.ok_or(UndoRefused::NotFound)?;
        if d.undone_at.is_some() {
            return Err(UndoRefused::Already);
        }
        let plan = match (d.undo, d.plan()) {
            (Undo::None, _) | (_, None) => {
                return Err(UndoRefused::Cant(
                    "That can't be undone: what ran is fixed forward.".into(),
                ))
            }
            (_, Some(plan)) => plan,
        };
        let Some(claimed) = store.decision_claim_undo(id).await.map_err(|e| {
            tracing::warn!(error = %e, "a decision's undo couldn't be claimed");
            UndoRefused::Cant("Something went wrong on this Mac.".into())
        })?
        else {
            return Err(UndoRefused::Already);
        };
        let reason = format!("You undid my decision: {}.", d.what.trim_end_matches('.'));
        let by = By {
            reason: Some(reason.clone()),
            ..By::you()
        };
        match self.undo_plan(&plan, by).await {
            Ok(done) => {
                // Undone, what the boss told the session was taken back or
                // corrected: saying it again is a new message, not a repeat.
                if let UndoPlan::Line { session, .. } = &plan {
                    self.forget_told(&claimed.boss, *session);
                }
                let mut mine = BossDecision::new(
                    &claimed.boss,
                    Need::Undo,
                    &format!("you undid: {}", claimed.what),
                    &done,
                    How::PersonFirst,
                )
                .briefly(
                    &format!("You undid: {}", claimed.brief().trim_end_matches('.')),
                    None,
                );
                mine.kind = DecisionKind::Undone;
                mine.session = claimed.session;
                mine.need_ref = Some(claimed.id.to_string());
                if let Err(e) = self.keep(&mut mine).await {
                    tracing::warn!(error = %e, "an undo wasn't kept as a decision");
                }
                // Undoing what a preference decided overrules it: counted,
                // and the person is asked whether to change it.
                if let (How::Preference, Some(pref)) = (claimed.how, claimed.preference) {
                    self.overruled(&claimed.boss, pref, &claimed.what).await;
                }
                Ok(done)
            }
            Err(why) => {
                if let Err(e) = store.decision_unclaim_undo(id).await {
                    tracing::warn!(error = %e, "a failed undo's claim wasn't let go");
                }
                Err(UndoRefused::Cant(why))
            }
        }
    }

    /// Does `plan` as `by` (the person): what was done.
    async fn undo_plan(&self, plan: &UndoPlan, by: By) -> Result<String, String> {
        let person_tells = |session: Uuid, text: String| async move {
            self.desk
                .line_send(
                    workforce_desk::LineSender::Person.in_words_of(Some(Giver::Desk)),
                    workforce_desk::line::Send::Tell {
                        to: workforce_desk::line::Target::Session(session),
                        text,
                        when: workforce_desk::line::When::Queue,
                    },
                )
                .await
                .map(drop)
                .map_err(|e| match e {
                    workforce_desk::LineError::Refused(r) => r.to_string(),
                    workforce_desk::LineError::Desk(e) => {
                        tracing::warn!(error = %e, "an undo's message wasn't sent");
                        "Something went wrong on this Mac.".to_string()
                    }
                })
        };
        let action = match plan {
            UndoPlan::Line {
                session,
                message,
                text,
                ask,
                ..
            } => {
                let name = self.name_of_session(*session);
                // Read again now: one still waiting is taken back; one gone
                // in is corrected.
                match self.desk.line_withdraw(*message).await {
                    Ok(Some((_, reopened))) => {
                        // An answer taken back: its question is the
                        // person's again, carded in the DM.
                        if let Some(q) = reopened {
                            self.post_question(&q).await;
                        }
                        self.desk.note(
                            by.event(
                                Kind::Dismissed,
                                self.desk
                                    .view(*session)
                                    .ok()
                                    .map(|v| crew::Party::session(&v)),
                                format!("took back Desk's message to {name} before it went in"),
                            ),
                        );
                        return Ok(match ask {
                            Some(_) => format!(
                                "took back Desk's answer to {name} before it went in; its question is yours"
                            ),
                            None => format!("took back Desk's message to {name} before it went in"),
                        });
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "a boss's message couldn't be taken back");
                        return Err("Something went wrong on this Mac.".into());
                    }
                }
                // No longer waiting: read again. Only one that went in is
                // corrected; one that never will (withdrawn, refused, gone)
                // has nothing to take back.
                let now = self
                    .desk
                    .store()
                    .line_message(*message)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "a boss's message couldn't be read");
                        "Something went wrong on this Mac.".to_string()
                    })?;
                if !now.as_ref().is_some_and(|m| {
                    matches!(
                        m.delivery,
                        Delivery::Handed | Delivery::Delivered | Delivery::Noted
                    )
                }) {
                    return Ok(format!(
                        "Desk's message to {name} never went in, so there was nothing to take back"
                    ));
                }
                let said = match ask {
                    Some(_) => format!(
                        "Please disregard Desk's earlier answer to your question (“{}”); I'll tell you what to do instead.",
                        crew::clip(text, 200)
                    ),
                    None => format!(
                        "Please disregard Desk's earlier message (“{}”); I'll tell you what to do instead.",
                        crew::clip(text, 200)
                    ),
                };
                person_tells(*session, said).await?;
                return Ok(format!(
                    "{name} already had Desk's message, so it was told to disregard it"
                ));
            }
            UndoPlan::GoAhead { session } => {
                person_tells(*session, "Go ahead with your next step.".into()).await?;
                return Ok(format!(
                    "told {} to go ahead",
                    self.name_of_session(*session)
                ));
            }
            UndoPlan::SetMode { session, mode } => Action::parse(
                "crew.set_mode",
                &json!({ "session_id": session.to_string(), "mode": mode }),
            )?,
            UndoPlan::Release { session } => Action::Release {
                session: *session,
                done: false,
            },
            UndoPlan::TakeOn { session } => Action::TakeOn { session: *session },
            UndoPlan::MoveTicket { ticket, id, state } => {
                let mut a = Action::parse(
                    "crew.move_ticket",
                    &json!({ "ticket": ticket, "state": state }),
                )?;
                if let Action::MoveTicket { id: slot, .. } = &mut a {
                    *slot = *id;
                }
                a
            }
            UndoPlan::Resume { session, prompt } => Action::Resume {
                session: *session,
                prompt: prompt.clone(),
            },
            UndoPlan::StopStarted { session } => Action::Stop { session: *session },
            UndoPlan::Reopen {
                session,
                removed,
                closed_before,
                ..
            } => {
                // Removed too: back in Desk first, closed, then resumed
                // unless it was closed already.
                if let Some(kept) = removed {
                    self.desk.restore_removed(kept).await.map_err(|e| match e {
                        workforce_desk::DeskError::Internal(e) => {
                            tracing::warn!(error = %e, "a removed session couldn't be brought back");
                            "Something went wrong on this Mac.".to_string()
                        }
                        other => format!("It couldn't be brought back: {other}"),
                    })?;
                    if *closed_before {
                        return Ok(format!(
                            "brought {} back among the closed sessions",
                            self.name_of_session(*session)
                        ));
                    }
                }
                Action::Resume {
                    session: *session,
                    prompt: None,
                }
            }
        };
        self.perform(&action, by).await
    }

    /// `crew.decisions` for `boss`: its decisions since `input.since`.
    pub(crate) async fn decisions_tool(&self, boss: &str, input: &Value) -> Result<Value, String> {
        let since = match input["since"].as_str().filter(|s| !s.trim().is_empty()) {
            Some(s) => s.trim().parse::<DateTime<Utc>>().map_err(|_| {
                "since must be an RFC 3339 time, like 2026-11-12T18:00:00Z.".to_string()
            })?,
            None => workforce_desk::crew::Crew::midnight(self),
        };
        let limit = input["limit"].as_i64().unwrap_or(100).clamp(1, 200);
        let list = self
            .desk
            .store()
            .decisions_since(boss, since, limit)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "a boss's decisions couldn't be read");
                "Your decisions could not be read just now.".to_string()
            })?;
        let tz = workforce_desk::crew::Crew::timezone(self);
        let h = self
            .desk
            .store()
            .decisions_handled(boss, since)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "a boss's handled counts couldn't be read");
                Handled::of(&list)
            });
        Ok(json!({
            "since": since.to_rfc3339(),
            "handled": {
                "needs": h.needs(),
                "yourself": h.itself(),
                "by_preference": h.preference,
                "escalated": h.escalated,
                "person_first": h.person_first,
            },
            "decisions": self.decision_log(&list, tz).await,
        }))
    }
}

impl CrewHub {
    /// `list` as its boss reads it, fenced by where each one's words came
    /// from: those Desk kept as written by a turn of its that had read no
    /// outside content and quoting no session as its own, the rest (from
    /// before Desk kept that too) as outside content.
    async fn decision_log(&self, list: &[BossDecision], tz: chrono_tz::Tz) -> String {
        let ids: Vec<Uuid> = list.iter().map(|d| d.id).collect();
        let clean = self.written_clean(&ids).await;
        let (mine, rest): (Vec<BossDecision>, Vec<BossDecision>) =
            list.iter().cloned().partition(|d| clean.contains(&d.id));
        let name = |s| self.name_of_session(s);
        match (mine.is_empty(), rest.is_empty()) {
            (_, true) => super::watcher::own(&grouped(&mine, tz, name), "your decision log"),
            (true, false) => reported(&grouped(&rest, tz, name), "your decision log"),
            (false, false) => format!(
                "{}\n{}",
                super::watcher::own(&grouped(&mine, tz, name), "your decision log, in your own words"),
                reported(
                    &grouped(&rest, tz, name),
                    "your decision log, where it quotes a session or your turn had read outside content"
                )
            ),
        }
    }
}

/// `list` grouped by session, oldest first in each, at `tz`.
fn grouped(list: &[BossDecision], tz: chrono_tz::Tz, name: impl Fn(Uuid) -> String) -> String {
    let mut order: Vec<Option<Uuid>> = Vec::new();
    for d in list {
        if !order.contains(&d.session) {
            order.push(d.session);
        }
    }
    let mut out = String::new();
    for s in order {
        out.push_str(&match s {
            Some(id) => format!("{} (session_id {id}):\n", name(id)),
            None => "Not about one session:\n".to_string(),
        });
        for d in list.iter().filter(|d| d.session == s) {
            let undo = match (d.undone_at, d.button()) {
                (Some(_), _) => " · undone".to_string(),
                (None, Some(b)) => format!(" · can {b}"),
                (None, None) => String::new(),
            };
            out.push_str(&format!(
                "- {} {} — {} [{}]{undo}\n",
                d.at.with_timezone(&tz).format("%H:%M"),
                d.what,
                match d.why.as_str() {
                    "" => "no reason given",
                    w => w,
                },
                d.how.as_str(),
            ));
        }
    }
    if out.is_empty() {
        out.push_str("Nothing decided in that time.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_desk::board::TicketState;

    #[test]
    fn each_action_is_undone_as_honestly_as_it_can_be() {
        let s = Uuid::new_v4();
        let line = |d| Done {
            line: Some((Uuid::new_v4(), d)),
            ..Done::default()
        };
        let nudge = Action::Nudge {
            to: Target::Session(s),
            message: "Wait for green CI.".into(),
            reply_to: None,
        };
        let none = Before::default();
        // Still queued or held: withdrawn. In already: corrected.
        assert_eq!(
            undo_of(&nudge, &line(Delivery::Queued), &none).0,
            Undo::Withdraw
        );
        assert_eq!(
            undo_of(&nudge, &line(Delivery::Held), &none).0,
            Undo::Withdraw
        );
        assert_eq!(
            undo_of(&nudge, &line(Delivery::Delivered), &none).0,
            Undo::Correct
        );
        assert_eq!(
            undo_of(&nudge, &line(Delivery::Handed), &none).0,
            Undo::Correct
        );
        assert_eq!(
            undo_of(&nudge, &line(Delivery::Withdrawn), &none).0,
            Undo::None
        );
        let answer = Action::Nudge {
            to: Target::Session(s),
            message: "5433".into(),
            reply_to: Some(Uuid::new_v4()),
        };
        let (undo, plan) = undo_of(&answer, &line(Delivery::Queued), &none);
        assert_eq!(undo, Undo::Withdraw);
        assert!(matches!(plan, Some(UndoPlan::Line { ask: Some(_), .. })));
        // The reverse call.
        let mode = Before {
            mode: Some("default".into()),
            ..Before::default()
        };
        let set = Action::SetMode {
            session: s,
            mode: workforce_desk::mode::Mode::Auto,
        };
        assert_eq!(
            undo_of(&set, &Done::default(), &mode).1,
            Some(UndoPlan::SetMode {
                session: s,
                mode: "default".into()
            })
        );
        assert_eq!(undo_of(&set, &Done::default(), &none).0, Undo::None);
        assert_eq!(
            undo_of(&Action::TakeOn { session: s }, &Done::default(), &none).1,
            Some(UndoPlan::Release { session: s })
        );
        assert_eq!(
            undo_of(
                &Action::Release {
                    session: s,
                    done: false
                },
                &Done::default(),
                &none
            )
            .1,
            Some(UndoPlan::TakeOn { session: s })
        );
        let mv = Action::MoveTicket {
            ticket: "ACM-12".into(),
            id: None,
            state: TicketState::Done,
            was: Some(TicketState::Doing),
            off_external: false,
            planned: false,
        };
        assert!(matches!(
            undo_of(&mv, &Done::default(), &none).1,
            Some(UndoPlan::MoveTicket { ref state, .. }) if state == "doing"
        ));
        assert_eq!(
            undo_of(&Action::Stop { session: s }, &Done::default(), &none).1,
            Some(UndoPlan::Resume {
                session: s,
                prompt: None
            })
        );
        // A closed session is reopened by resuming it, named as it was;
        // one with no conversation has nothing to resume, and is still
        // known as closed.
        let close = Action::Close {
            session: s,
            asked: false,
        };
        let named = Before {
            name: Some("web".into()),
            ..Before::default()
        };
        let resumable = Done {
            resumable: true,
            ..Done::default()
        };
        let reopen = Some(UndoPlan::Reopen {
            session: s,
            name: "web".into(),
            removed: None,
            closed_before: false,
        });
        assert_eq!(
            undo_of(&close, &resumable, &named),
            (Undo::Reverse, reopen.clone())
        );
        assert_eq!(
            undo_of(&close, &Done::default(), &named),
            (Undo::None, reopen)
        );
        // One a cleanup removed that was closed already comes back closed;
        // one it only left closed has nothing to undo.
        let kept: workforce_desk::KeptSession = serde_json::from_value(json!({
            "id": s, "engine": "claude", "view": "terminal", "name": "web",
            "cwd": "/work/web", "approvals": "desk", "cliSessionId": s.to_string(),
            "createdAt": chrono::Utc::now(),
        }))
        .unwrap();
        let closed_before = Done {
            closed_before: true,
            removed: Some(kept),
            ..resumable.clone()
        };
        assert!(matches!(
            undo_of(&close, &closed_before, &named),
            (
                Undo::Reverse,
                Some(UndoPlan::Reopen {
                    closed_before: true,
                    removed: Some(_),
                    ..
                })
            )
        ));
        let left_closed = Done {
            removed: None,
            ..closed_before
        };
        assert!(matches!(
            undo_of(&close, &left_closed, &named),
            (Undo::None, Some(UndoPlan::Reopen { .. }))
        ));
        assert_eq!(
            undo_of(&Action::Interrupt { session: s }, &Done::default(), &none).1,
            Some(UndoPlan::Resume {
                session: s,
                prompt: Some("carry on".into())
            })
        );
        let start = Action::StartSession {
            folder: "/tmp".into(),
            goal: "g".into(),
            name: None,
            engine: None,
            model: None,
            view: None,
            worktree: None,
            fresh: false,
            review_of: None,
            pull: None,
        };
        let started = Done {
            started: Some(s),
            ..Done::default()
        };
        assert_eq!(
            undo_of(&start, &started, &none).1,
            Some(UndoPlan::StopStarted { session: s })
        );
        // What ran is fixed forward.
        for a in [
            Action::Approve {
                session: s,
                approval: Uuid::new_v4(),
            },
            Action::Deny {
                session: s,
                approval: Uuid::new_v4(),
            },
            Action::Restart {
                session: s,
                prompt: None,
            },
        ] {
            assert_eq!(undo_of(&a, &Done::default(), &none), (Undo::None, None));
        }
    }

    #[test]
    fn the_log_reads_grouped_by_session_with_its_undo() {
        let s = Uuid::new_v4();
        let mut a = BossDecision::new(
            "desk",
            Need::Approval,
            "allowed web",
            "Safe read.",
            How::Own,
        );
        a.session = Some(s);
        let mut b = BossDecision::new("desk", Need::TurnEnd, "let web wait", "CI runs.", How::Own);
        b.session = Some(s);
        b.undo = Undo::Reverse;
        b.action = UndoPlan::GoAhead { session: s }.value();
        let c = BossDecision::new("desk", Need::Choice, "assigned scout", "", How::Own);
        let text = grouped(&[a, b, c], chrono_tz::UTC, |_| "web".into());
        assert!(text.starts_with("web (session_id"), "{text}");
        assert!(
            text.contains("let web wait — CI runs. [own] · can undo"),
            "{text}"
        );
        assert!(text.contains("Not about one session:\n- "), "{text}");
        assert!(text.contains("no reason given"), "{text}");
    }
}
