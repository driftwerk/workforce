//! What this hub's Desk does for a boss that runs as one conversation
//! (DW-868 §5): its calls read into actions, weighed by the level table
//! ([`crate::boss::tools::allowed`]) and by Desk's own rules for the
//! action ([`CrewHub::gate`]), and done with none of the classic checks
//! that could drop them (§5.2). What stays refuses them in words: scope
//! and grant, Desk's never list and rules, the session the person took
//! back, the person's parallel limit, budget, Stop and the loop guard on
//! agents' hops.

pub(crate) mod cards;
mod machine;
mod route;

use std::sync::Arc;

use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::desk::DeliveryKind;
use workforce_common::oversight::{Level, Runtime, Scope};
use workforce_desk::crew::{By, RoundupNow, Turn};
use workforce_desk::decision::{BossDecision, DecisionKind, How, Need};
use workforce_desk::line::{Delivery, LineMessage, Wait};
use workforce_desk::model::{Origin, SessionState};
use workforce_desk::update_cadence::Saying;
use workforce_desk::update_write::EventKind;

use self::cards::MadeIn;
use super::actions::{Action, Gate, Handout, Performed, Target};
use super::assignments::Order;
use super::phone_said::{from_phones, from_phones_given};
use super::read_only::read_only_in;
use super::refusal::{Refusal, Refused};
use super::tools::{Bound, CrewTool, Prepared};
use super::CrewHub;
use crate::boss::channels::{Event, Said};
use crate::boss::deliver::{self, Word};
use crate::boss::roundup::Asked;
use crate::boss::runner::Hands;
use crate::boss::store::{BossStore, Conversation, PauseWhy, SetBy, WorkItem};
use crate::boss::tools::allowed::{allowed, Acting, Allowed, Control, Recipient, Ticket};
use crate::boss::work::waits::{self, Going, SETS_GOING};
use crate::boss::{newer_word, person, slack};

pub(crate) use route::{
    all_in_its_words, cleans_up, in_its_words, plainly, route, schema, schema_served, Call,
    REWORDED,
};

/// What the boss tells the person with `crew.tell_person`: `text`, in the
/// thread of its DM `place` names, or the DM; of `kind` and about what
/// `about` names when it isn't their answer; finishing what they asked when
/// `done`, those of their messages `asks` names by their handles when it
/// names any. A turn's reply is their `answer`, naming its asks itself,
/// posted once however often it is told ([`crate::desk_surface::posted`]),
/// never held by their settings.
pub(crate) struct Telling<'a> {
    pub text: &'a str,
    pub place: Option<&'a str>,
    pub kind: Option<EventKind>,
    pub done: bool,
    pub asks: &'a [String],
    pub answer: Option<crate::desk_surface::Once<'a>>,
    pub about: Option<&'a str>,
}

/// The person's asks `ids`, those that are there still.
async fn asked(store: &dyn BossStore, ids: &[Uuid]) -> Result<Vec<WorkItem>, String> {
    let mut asks = Vec::new();
    for id in ids {
        asks.extend(store.item(*id).await.map_err(|_| UNTOLD)?);
    }
    Ok(asks)
}

/// What a tell Desk couldn't post just now is answered with.
const UNTOLD: &str = "Not told: Desk couldn't post it just now; try again in a moment.";

/// A boss's call read into what it would do, and what the level table
/// weighs it by.
pub(crate) struct Weighed {
    pub acting: Acting,
    /// What the person's newer word about it is about: its session's and
    /// ticket's notices (`session:<id>`, `ticket:<key>`).
    pub about: Vec<String>,
    /// Desk's own rules for it, as they stand for any boss at its level:
    /// what is the person's whatever the switches say. None for what
    /// another machine decides.
    pub rules: Option<Gate>,
    pub doing: Doing,
}

/// Where a weighed call is done.
pub(crate) enum Doing {
    /// One of this Desk's crew actions.
    Here {
        tool: &'static str,
        prepared: Box<Prepared>,
        order: Order,
    },
    /// A call of a session on one of the person's machines, decided there
    /// under its grant.
    Machine {
        tool: &'static str,
        machine: String,
        grant: String,
        input: Value,
    },
    /// A crew tool whose own code does it, once its level is weighed: a
    /// new board, a Desk plan or a change of one of its tickets, a held
    /// order let go, a folder or a check on one of the person's machines.
    Tool { tool: &'static str, input: Value },
}

/// What a done call came to.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// Done, said as Desk said it.
    Done(Value),
    /// A message on a session's line, as its row stands now, what it
    /// waits on when it isn't in yet, and whether it goes in only once the
    /// turn its session is in ends ([`behind`]).
    Line {
        session: String,
        message: Box<LineMessage>,
        waits: Option<Wait>,
        urgent: bool,
        behind: bool,
    },
}

impl Outcome {
    /// Whether it is a message that goes in only once the turn its session
    /// is in ends.
    pub(crate) fn behind(&self) -> bool {
        matches!(self, Self::Line { behind: true, .. })
    }
}

impl CrewHub {
    /// What the boss `agent` of `scope` acts with now, while it runs as
    /// one conversation over that scope.
    pub(crate) fn conversing_bound(&self, agent: &str, scope: &Scope) -> Result<Bound, String> {
        let (service, oversight) = self
            .overseer_named(agent)
            .filter(|(_, o)| &o.scope == scope && o.runtime == Runtime::Conversation)
            .ok_or("You no longer run as this conversation's boss over these sessions: nothing was done.")?;
        Ok(Bound {
            service,
            seen: self.desk.seen_by(scope),
            oversight,
            turn: Turn::Main,
        })
    }

    /// The level in force for `b`: Act fully whose budget is spent is Act.
    pub(crate) fn conversing_level(&self, b: &Bound) -> Level {
        self.level_now(b.service.agent_id.as_str(), &b.oversight).0
    }

    /// One of the crew's reads, run as it is for the boss `agent` of
    /// `scope`.
    pub(crate) async fn crew_read(
        self: &Arc<Self>,
        agent: &str,
        scope: &Scope,
        tool: &'static str,
        input: Value,
    ) -> Result<Value, String> {
        CrewTool::named(self, tool, agent, scope).run(input).await
    }

    /// What the boss `agent` of `scope` keeps for itself, done as the crew
    /// does it, in its turn `turn`.
    pub(crate) async fn crew_call(
        self: &Arc<Self>,
        agent: &str,
        scope: &Scope,
        tool: &'static str,
        input: Value,
        turn: Turn,
    ) -> Result<Value, String> {
        CrewTool::named(self, tool, agent, scope)
            .run_in(input, turn)
            .await
    }

    /// The sessions the boss `agent` of `scope` oversees, and the person's
    /// logins when asked.
    pub(crate) async fn crew_sessions(
        self: &Arc<Self>,
        agent: &str,
        scope: &Scope,
        logins: bool,
    ) -> Result<Value, String> {
        let sessions = self
            .crew_read(agent, scope, "crew.overview", json!({}))
            .await?;
        Ok(match logins {
            false => sessions,
            true => json!({
                "sessions": sessions,
                "logins": self.crew_read(agent, scope, super::tools::LOGINS, json!({})).await?,
            }),
        })
    }

    /// `tool`'s call with `input`, read into what it would do, for the boss
    /// `b` at `level` in its turn of `c`.
    pub(crate) async fn weigh(
        self: &Arc<Self>,
        b: &Bound,
        level: Level,
        c: &Conversation,
        tool: &'static str,
        input: &Value,
    ) -> Result<Weighed, String> {
        let agent = b.service.agent_id.as_str();
        if let Some(weighed) = self.weigh_machine(b, tool, input, c).await? {
            return Ok(weighed);
        }
        // A ticket of an open plan changes through its plan.
        if tool == super::tickets::EDIT {
            if let Some((key, _)) = self.plan_edit(b, input).await? {
                return Ok(Weighed {
                    acting: Acting::Plan,
                    about: vec![format!("ticket:{key}")],
                    rules: None,
                    doing: Doing::Tool {
                        tool,
                        input: input.clone(),
                    },
                });
            }
        }
        let acting = match tool {
            super::plan::NAME | super::plan::UPDATE | super::plan_conversing::FINISH => {
                Some(Acting::Plan)
            }
            super::plan::BOARD_CREATE => Some(Acting::Ticket(Ticket::Write)),
            super::machines::MAKE_FOLDER => Some(Acting::MakeFolder),
            super::machines::RUN => Some(Acting::MachineRun),
            // A held order let go is sent to its session.
            super::assignments::CLOSE => Some(Acting::Send {
                to: Recipient::Session,
                answer: false,
                urgent: false,
            }),
            _ => None,
        };
        if let Some(acting) = acting {
            let rules = match tool {
                super::machines::RUN => {
                    let action = Action::parse(
                        tool,
                        &super::machines::own_check(input, b.service.agent_id.as_str()),
                    )?;
                    Some(self.gate(&action, &b.oversight))
                }
                _ => None,
            };
            return Ok(Weighed {
                acting,
                about: Vec::new(),
                rules,
                doing: Doing::Tool {
                    tool,
                    input: input.clone(),
                },
            });
        }
        // The person's own close, in the words the turn was given, is
        // theirs whoever runs it; the main overseer's reaches any session.
        let persons_close = tool == super::closing::TOOL
            && self
                .close_acting(input["person_asked"].as_bool().unwrap_or(false), c)
                .await
                == Acting::PersonsClose;
        let reaches_any = persons_close && b.oversight.scope == Scope::Ungrouped;
        let mut prepared = self.prepare(tool, b, input, reaches_any, |_| {}).await?;
        self.answer_is_boss(b, &prepared.action)?;
        self.review_head(b, &mut prepared.action, &mut prepared.input)
            .await?;
        prepared.action = self.as_sent(&prepared.action).await?;
        let order = Order {
            conversing: true,
            always: input["always"].as_bool().unwrap_or(false),
            ..Order::of(input)
        };
        let acting = match persons_close {
            true => Acting::PersonsClose,
            false => {
                self.acting(&prepared.action, agent, level, order.urgent, c)
                    .await
            }
        };
        let about = about(&prepared.action);
        let rules = match acting {
            Acting::Updates { theirs: true } => None,
            Acting::Control(Control::End { charge: true }) | Acting::PersonsClose => {
                Some(self.ending_rules(&prepared.action, &b.oversight))
            }
            _ => Some(self.gate(&prepared.action, &b.oversight)),
        };
        Ok(Weighed {
            acting,
            about,
            rules,
            doing: Doing::Here {
                tool,
                prepared: Box::new(prepared),
                order,
            },
        })
    }

    /// An answer to a session's question while the person has typed into
    /// it lately is refused: its questions are theirs till they've been
    /// quiet there (`answer_after_minutes`, never less than their hold).
    fn answer_is_boss(&self, b: &Bound, action: &Action) -> Result<(), String> {
        let Action::Nudge {
            to: Target::Session(s),
            reply_to: Some(_),
            ..
        } = action
        else {
            return Ok(());
        };
        let gap = self.answer_gap(&b.oversight);
        match self.desk.person_in_control(*s, gap) {
            false => Ok(()),
            true => Err(format!(
                "Not sent: the person typed into {} lately, so its questions are theirs until they've been quiet there for {} minutes. Leave this one to them.",
                self.session_name(*s),
                gap.num_minutes().max(1)
            )),
        }
    }

    /// A call naming a session on one of the person's machines
    /// (`<machine>/<id>`), in the boss's turn of `c`, with the grant it goes
    /// under there; none when it names none. The person's own close of one
    /// no grant there holds for the main overseer goes under
    /// [`super::relay::PERSONS_CLOSE`].
    async fn weigh_machine(
        self: &Arc<Self>,
        b: &Bound,
        tool: &'static str,
        input: &Value,
        c: &Conversation,
    ) -> Result<Option<Weighed>, String> {
        let Some((machine, id)) = input["session_id"]
            .as_str()
            .and_then(super::relay::machine_session)
        else {
            return Ok(None);
        };
        let acting = match tool {
            "crew.nudge" | "crew.ask_session" => Acting::Send {
                to: Recipient::Session,
                answer: input["reply_to"].as_str().is_some(),
                urgent: input["urgent"].as_bool().unwrap_or(false),
            },
            // Whose it is there is the machine's to judge, under its grant,
            // and the person's ask to close one is carried to it.
            "crew.stop" | "crew.release" => Acting::Control(Control::End { charge: true }),
            super::closing::TOOL => {
                self.close_acting(input["person_asked"].as_bool().unwrap_or(false), c)
                    .await
            }
            "crew.interrupt" => Acting::Control(Control::Interrupt),
            "crew.resume" | "crew.restart" => Acting::Control(Control::Restart),
            "crew.approve" | "crew.deny" => Acting::Decide {
                allow: tool == "crew.approve",
                read_only: false,
                persons: None,
            },
            _ => {
                return Err(format!(
                    "Not done: that can't be done to a session on {machine} from here yet. Tell the person what you'd do, or tell the session to do it with crew.send."
                ))
            }
        };
        let grant = CrewTool::named(self, tool, b.service.agent_id.as_str(), &b.oversight.scope)
            .grant_for(self, b, machine, id)
            .or_else(|why| match (&acting, &b.oversight.scope) {
                (Acting::PersonsClose, Scope::Ungrouped) => {
                    Ok(super::relay::PERSONS_CLOSE.to_string())
                }
                _ => Err(why),
            })?;
        let mut sent = super::preferences::unpreferred(input);
        sent["session_id"] = json!(id.to_string());
        Ok(Some(Weighed {
            acting,
            about: vec![format!(
                "session:{}",
                input["session_id"].as_str().unwrap_or_default()
            )],
            rules: None,
            doing: Doing::Machine {
                tool,
                machine: machine.to_string(),
                grant,
                input: sent,
            },
        }))
    }

    /// What `action` would do, as the level table weighs it, read now, in
    /// the boss's turn of `c`.
    async fn acting(
        &self,
        action: &Action,
        agent: &str,
        level: Level,
        urgent: bool,
        c: &Conversation,
    ) -> Acting {
        let to = |s: &Uuid| match self.desk.view(*s).map(|v| v.origin) {
            Ok(Origin::External) => Recipient::Terminal,
            _ => Recipient::Session,
        };
        match action {
            Action::Nudge {
                to: Target::Session(s),
                reply_to,
                ..
            } => Acting::Send {
                to: to(s),
                answer: reply_to.is_some(),
                urgent,
            },
            Action::Nudge {
                to: Target::Agent(_),
                ..
            }
            | Action::Assign { .. } => Acting::Send {
                to: Recipient::Agent,
                answer: false,
                urgent: false,
            },
            Action::StartSession { .. } | Action::TakeOn { .. } => Acting::Start { from: false },
            Action::Handoff { .. } => Acting::Start { from: true },
            // The person's ask to close one is theirs, whoever runs it.
            Action::Close { asked: true, .. } => self.close_acting(true, c).await,
            Action::Stop { session }
            | Action::Close { session, .. }
            | Action::Release { session, .. } => Acting::Control(Control::End {
                charge: self.runs(*session, agent),
            }),
            Action::Interrupt { .. } => Acting::Control(Control::Interrupt),
            Action::Resume { .. } | Action::Restart { .. } | Action::SwitchLogin { .. } => {
                Acting::Control(Control::Restart)
            }
            Action::SetMode { mode, .. } => Acting::Control(Control::SetMode { asks: mode.asks() }),
            Action::Approve { session, approval } | Action::Deny { session, approval } => {
                let allow = matches!(action, Action::Approve { .. });
                let pending = self
                    .desk
                    .view(*session)
                    .ok()
                    .and_then(|v| v.pending.filter(|p| p.id == *approval).map(|p| (v.cwd, p)));
                let read_only = pending
                    .as_ref()
                    .is_some_and(|(cwd, p)| p.choices.is_empty() && read_only_in(cwd, p));
                let persons = match (allow, level, &pending) {
                    (true, Level::Full, Some((_, p))) => {
                        self.persons_request(*session, p, agent).await
                    }
                    _ => None,
                };
                Acting::Decide {
                    allow,
                    read_only,
                    persons,
                }
            }
            Action::AssignTicket { .. } | Action::MoveTicket { .. } => {
                Acting::Ticket(Ticket::HandOut)
            }
            Action::ChangeTicket { .. } if action.deletes_ticket() => {
                Acting::Ticket(Ticket::Delete)
            }
            Action::ChangeTicket { .. } | Action::CreateTicket { .. } => {
                Acting::Ticket(Ticket::Write)
            }
            Action::MachineRun { .. } => Acting::MachineRun,
            Action::Preference { tool, .. } if tool == super::cadence_tool::NAME => {
                Acting::Updates {
                    theirs: self.heard(c).await,
                }
            }
            Action::Preference { .. }
            | Action::ChangeOversight { .. }
            | Action::Escalate { .. } => Acting::Preference,
        }
    }

    /// Whether the turn of `c` now running was given the person's own
    /// words alone ([`crate::boss::updates::heard`]).
    async fn heard(&self, c: &Conversation) -> bool {
        match self.bosses() {
            Some(bosses) => crate::boss::updates::heard(bosses.store.as_ref(), c).await,
            None => false,
        }
    }

    /// How a close is weighed: as the person's own when they asked for it
    /// (`asked`) in the words the turn of `c` was given; else as an end of
    /// a session the boss runs, which its level holds.
    async fn close_acting(&self, asked: bool, c: &Conversation) -> Acting {
        match asked && self.heard(c).await {
            true => Acting::PersonsClose,
            false => Acting::Control(Control::End { charge: true }),
        }
    }

    /// Why Desk's own rules keep session `session`'s request `p` the
    /// person's whoever answers: what no boss allows, shipping outside the
    /// repositories they named, a merge whose checks aren't green.
    async fn persons_request(
        &self,
        session: Uuid,
        p: &workforce_desk::model::PendingApproval,
        agent: &str,
    ) -> Option<String> {
        if let Err(why) = self.desk.boss_answerable(session, p.id, agent) {
            return Some(format!("it {}", why.0));
        }
        self.desk
            .merge_refused(session, p)
            .await
            .map(|why| workforce_desk::plan::merge_refused(&why))
    }

    /// The acting crew call `tool` with `input`, for the boss `b` in its
    /// conversation `c`, whose call began at `since` on `store`'s clock:
    /// weighed by its level, the person's switches and Desk's rules, held
    /// when the person spoke since, and done, carded or refused, said in
    /// words. What isn't done is recorded as its decision.
    pub(crate) async fn act_conversing(
        self: &Arc<Self>,
        store: &dyn BossStore,
        c: &Conversation,
        since: chrono::DateTime<chrono::Utc>,
        b: &Bound,
        tool: &'static str,
        input: &Value,
    ) -> Result<Value, String> {
        if cleans_up(tool, input) {
            return self.clean_up(store, c, since, b, input).await;
        }
        let level = self.conversing_level(b);
        let w = match self.weigh(b, level, c, tool, input).await {
            Ok(w) => w,
            Err(why) => {
                let session = input["session_id"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .filter(|s| self.session_seen(*s, &b.seen).is_ok());
                self.record_not_done(b, plainly(tool), session, &Refused::other(why.clone()))
                    .await;
                return Err(why);
            }
        };
        self.act_weighed(store, c, since, b, tool, input, w).await
    }

    /// [`Self::act_conversing`] of `tool`'s call with `input`, once
    /// weighed into `w`.
    #[allow(clippy::too_many_arguments)]
    async fn act_weighed(
        self: &Arc<Self>,
        store: &dyn BossStore,
        c: &Conversation,
        since: chrono::DateTime<chrono::Utc>,
        b: &Bound,
        tool: &'static str,
        input: &Value,
        w: Weighed,
    ) -> Result<Value, String> {
        let level = self.conversing_level(b);
        if let Some(why) = self.start_refused(c, tool, input).await {
            let refused = Refused::new(Refusal::PastLimit, why);
            self.record_refused(b, &w, &refused).await;
            return Err(refused.into());
        }
        if let Some(session) = input["session_id"].as_str() {
            match crate::boss::channels::session_held(store, c, session).await {
                Ok(None) => {}
                Ok(Some(why)) => return Err(why),
                Err(e) => {
                    tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "who acts on a session couldn't be read");
                    return Err("Not done: Desk couldn't read who acts on that session; try again in a moment.".into());
                }
            }
        }
        let o = &b.oversight;
        let done = match verdict(allowed(level, &o.act, o.work.style, &w.acting), w.rules.as_ref()) {
            Allowed::Refuse(why) => Err(Refused::other(why.into_owned())),
            Allowed::Suggest(why) => {
                return self
                    .suggest_weighed(b, &w, &why, c)
                    .await
                    .unwrap_or_else(|| {
                        Err(format!(
                            "Not done: {why}. It can't wait for the person as a card: tell them what you'd do."
                        ))
                    })
            }
            Allowed::Run => match self.newer_words(store, c, since, &w.about).await {
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "the person's newer words couldn't be read");
                    return Err("Not done: Desk couldn't read whether the person spoke since; try again in a moment.".into());
                }
                Ok(Some(words)) => Err(Refused::new(
                    Refusal::PersonSpoke,
                    newer_word::said(
                        &self.person_name(&c.key.person),
                        &words.iter().collect::<Vec<_>>(),
                    ),
                )),
                Ok(None) => self.run_weighed(b, &w, c).await.and_then(|out| match out {
                    Outcome::Done(v) => Ok(v),
                    Outcome::Line {
                        session,
                        message,
                        waits,
                        urgent,
                        ..
                    } => delivered(&session, &message, waits, urgent)
                        .map(|said| json!({ "delivery": message.delivery.as_str(), "said": said }))
                        .map_err(Refused::other),
                }),
            },
        };
        if let Err(refused) = &done {
            self.record_refused(b, &w, refused).await;
        }
        done.map_err(String::from)
    }

    /// Closes several sessions at once for the boss `b`: those `input`
    /// names in `session_ids`, here or on the person's machines, or, when
    /// the person asked and none are named, every one it still has, here
    /// ([`CrewHub::cleanup_of`]) and on each machine it runs sessions on,
    /// whose Desk closes its own. Each is closed as one close is; the
    /// answer says what became of each, and which it left open and why.
    async fn clean_up(
        self: &Arc<Self>,
        store: &dyn BossStore,
        c: &Conversation,
        since: chrono::DateTime<chrono::Utc>,
        b: &Bound,
        input: &Value,
    ) -> Result<Value, String> {
        let named: Vec<String> = input["session_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect();
        let person_asked = input["person_asked"].as_bool().unwrap_or(false);
        let agent = b.service.agent_id.as_str();
        let (close, left, machines) = match (named.is_empty(), person_asked) {
            (false, _) => (named, Vec::new(), Vec::new()),
            (true, true) => {
                let cleanup = self.cleanup_of(agent);
                let close = cleanup.close.iter().map(Uuid::to_string).collect();
                (
                    close,
                    cleanup.left,
                    self.machine_grants_of(agent, &b.oversight),
                )
            }
            (true, false) => {
                return Err("Say which session to close (session_id, or session_ids for several), or set person_asked when the person asked you to clean up.".into())
            }
        };
        if close.is_empty() && left.is_empty() && machines.is_empty() {
            return Ok(json!("Nothing to close: you have no session open."));
        }
        let mut closes = Vec::new();
        for id in close {
            let mut one = input.clone();
            if let Some(o) = one.as_object_mut() {
                o.remove("session_ids");
                o.insert("session_id".into(), json!(id));
            }
            let closed =
                Box::pin(self.act_conversing(store, c, since, b, super::closing::TOOL, &one))
                    .await
                    .map_err(Value::from);
            closes.push((id, closed));
        }
        let sent = {
            let mut sent = super::preferences::unpreferred(input);
            if let Some(o) = sent.as_object_mut() {
                o.remove("session_ids");
            }
            sent
        };
        let acting = self.close_acting(person_asked, c).await;
        let on_machines = machines.into_iter().map(|(machine, grant)| {
            let doing = Doing::Machine {
                tool: super::closing::TOOL,
                machine: machine.clone(),
                grant,
                input: sent.clone(),
            };
            let acting = acting.clone();
            async move {
                let w = Weighed {
                    acting,
                    about: Vec::new(),
                    rules: None,
                    doing,
                };
                let tool = super::closing::TOOL;
                Box::pin(self.act_weighed(store, c, since, b, tool, input, w))
                    .await
                    .map_or_else(
                        |why| json!({ "machine": machine, "not_done": why }),
                        |done| {
                            let ids = format!("Name them as {machine}/<id>.");
                            json!({ "machine": machine, "done": done, "ids": ids })
                        },
                    )
            }
        });
        let on_machines = futures::future::join_all(on_machines).await;
        let mut said = self.cleared(closes, &left);
        if !on_machines.is_empty() {
            said["machines"] = Value::Array(on_machines);
        }
        Ok(said)
    }

    /// Why `tool` with `input` may not run for `c`'s boss now: it starts a
    /// session while the plan is past the person's limit
    /// ([`crate::boss::limit::Limits::start_refused`]).
    async fn start_refused(&self, c: &Conversation, tool: &str, input: &Value) -> Option<String> {
        let limits = self
            .conversation_limits()
            .filter(|_| starts_session(tool, input))?;
        limits.start_refused(c).await
    }

    /// Does `w` for the boss `b` of conversation `c`.
    pub(crate) async fn run_weighed(
        self: &Arc<Self>,
        b: &Bound,
        w: &Weighed,
        c: &Conversation,
    ) -> Result<Outcome, Refused> {
        let agent = b.service.agent_id.as_str();
        match &w.doing {
            Doing::Here { prepared, .. } if w.acting == (Acting::Updates { theirs: true }) => self
                .updates_changed(b, Some(c), &prepared.input, SetBy::Chat)
                .await
                .map(Outcome::Done)
                .map_err(Refused::other),
            Doing::Here {
                tool,
                prepared,
                order,
            } => {
                let by = self.by_at_level(self.conversing_by(b, prepared), &b.oversight);
                let since = self.work_since(tool).await;
                let done = Box::pin(self.perform_conversing(&prepared.action, by, order)).await;
                let started = done.as_ref().map_or_else(|r| r.started, |p| p.started);
                if let (Some(started), Some(bosses)) = (started, self.bosses()) {
                    let charged = bosses
                        .store
                        .charge(&started.to_string(), c.id, c.root())
                        .await;
                    if let Err(e) = charged {
                        tracing::warn!(conversation = %c.id, session = %started, error = %format!("{e:#}"), "the session a boss started wasn't charged to its conversation");
                    }
                }
                let going = set_to_work(tool, &prepared.action, started, done.as_ref().ok());
                self.set_going(c, going.map(|g| g.since(since))).await;
                let done = done?;
                Ok(self
                    .sent_line(&prepared.action, &done, order.urgent)
                    .await
                    .unwrap_or_else(|| Outcome::Done(json!(done.said))))
            }
            Doing::Machine {
                tool,
                machine,
                grant,
                input,
            } => {
                let ceiling = self.ceiling_now(agent, &b.oversight);
                let since = self.work_since(tool).await;
                let (sent, unheld) = self
                    .with_jobs_held(agent, machine, grant, tool, input.clone(), &ceiling)
                    .await
                    .map_err(Refused::other)?;
                let answer = self
                    .relay(machine, grant, tool, sent, agent, &ceiling)
                    .await
                    .map_err(Refused::other)?;
                let said = super::watcher::reported(
                    &workforce_desk::sees::capped(
                        &answer.body.to_string(),
                        workforce_desk::sees::MAX_CHARS,
                    ),
                    &format!("{machine}'s answer"),
                );
                match answer.status {
                    super::served::ServedStatus::Ok => {
                        if *tool == super::closing::TOOL {
                            self.follow_machine_close(machine, agent, input, &answer.body);
                        }
                        let on = Some(machine.as_str());
                        let going = Going::by_call(tool, input, &answer.body, on);
                        self.set_going(c, going.map(|g| g.since(since))).await;
                        Ok(Outcome::Done(json!(said)))
                    }
                    super::served::ServedStatus::Refused => {
                        let why = super::relay::older(machine, tool, &answer).unwrap_or(said);
                        let why = match unheld {
                            true => super::assignments::unheld(machine, &why),
                            false => why,
                        };
                        Err(Refused::other(format!("Not sent: {why}")))
                    }
                    super::served::ServedStatus::Suggested => Err(Refused::other(format!(
                        "Not sent: {machine}'s grant leaves this to the person there, so nothing went to the session and no card to them. Tell the person, or ask them to widen what {machine} lets you do. {said}"
                    ))),
                }
            }
            Doing::Tool { tool, input } => {
                let done = self
                    .tool_weighed(tool, b, input, Gate::Run, c)
                    .await
                    .map_err(Refused::other)?;
                if *tool == super::assignments::CLOSE {
                    let going = done["session_id"]
                        .as_str()
                        .and_then(|s| Going::of(s, done["machine"].as_str()));
                    self.set_going(c, going).await;
                }
                Ok(Outcome::Done(done))
            }
        }
    }

    /// When the work a call of crew tool `tool` sets going counts from, read
    /// before it is sent ([`waits::counts_before`]): none for any other.
    async fn work_since(&self, tool: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        let bosses = self.bosses().filter(|_| waits::counts_before(tool))?;
        bosses.store.now().await.ok()
    }

    /// Leaves the person's requests of `c` that `going` serves waiting on
    /// its session's work ([`waits::set_going`]).
    async fn set_going(&self, c: &Conversation, going: Option<Going>) {
        if let Some(bosses) = self.bosses() {
            waits::set_going(bosses.store.as_ref(), c, going).await;
        }
    }

    /// Whether any of `sessions`, as the hub names them
    /// ([`waits::session_key`]), is at work: working, or waiting on a
    /// question of its own; none when one on a machine or another engine,
    /// which this Desk can't see, might be.
    pub(crate) fn at_work(&self, sessions: &[String]) -> Option<bool> {
        let (here, elsewhere): (Vec<&String>, Vec<&String>) =
            sessions.iter().partition(|s| !s.contains('/'));
        let working = here
            .iter()
            .filter_map(|s| s.parse::<Uuid>().ok())
            .any(|id| {
                self.desk
                    .view(id)
                    .is_ok_and(|v| v.state.busy() || v.state == SessionState::Asking)
            });
        (working || elsewhere.is_empty()).then_some(working)
    }

    /// When each of `lines`, line messages to sessions here, went in, as
    /// [`waits::WentIn`] has it: one gone no way it can, or unread, isn't.
    pub(crate) async fn went_in(&self, lines: &[Uuid]) -> waits::WentIn {
        let store = self.desk.store();
        let read = futures::future::join_all(lines.iter().map(|&id| async move {
            match store.line_message(id).await {
                Ok(Some(m)) => match m.delivery {
                    Delivery::Delivered => m.delivered_at.map(|at| (id, Some(at))),
                    _ if m.waits() => Some((id, None)),
                    _ => None,
                },
                Ok(None) => {
                    tracing::warn!(line = %id, "a line message that set a session to work is gone: an end its session is heard to have counts as its work's");
                    None
                }
                Err(e) => {
                    tracing::warn!(line = %id, error = %format!("{e:#}"), "when a line message went in couldn't be read: an end its session is heard to have counts as its work's");
                    None
                }
            }
        }))
        .await;
        read.into_iter().flatten().collect()
    }

    /// The crew tool `tool`'s own code, with `input`, for the boss `b` of
    /// conversation `c`, gated as `gate` says.
    async fn tool_weighed(
        &self,
        tool: &str,
        b: &Bound,
        input: &Value,
        gate: Gate,
        c: &Conversation,
    ) -> Result<Value, String> {
        match tool {
            super::machines::RUN => self.machine_run_tool(b, input, Some((gate, c))).await,
            super::machines::MAKE_FOLDER => self.machine_tool(tool, b, input).await,
            super::assignments::CLOSE => self.assignment_tool(b, input).await,
            super::tickets::EDIT => self.edit_by_plan(b, input).await?.ok_or_else(|| {
                "Not changed: its plan finished meanwhile. Read the ticket again and change it on its board.".into()
            }),
            _ => self.plan_tool(tool, b, input).await,
        }
    }

    /// Who does `prepared` for the boss `b`, and why.
    fn conversing_by(&self, b: &Bound, prepared: &Prepared) -> By {
        let reason = match &prepared.applied {
            Some(a) => format!(
                "{}; {}",
                prepared.reason.trim_end().trim_end_matches('.'),
                a.cite
            ),
            None => prepared.reason.clone(),
        };
        let mut by = self.by_bound(b, &reason);
        by.preference = prepared.applied.as_ref().map(|a| a.id);
        by
    }

    /// Line message `id` to session `s`, as its row stands now, `steered`
    /// into its running turn or not.
    async fn line_outcome(&self, s: Uuid, id: Uuid, urgent: bool, steered: bool) -> Outcome {
        let session = self.session_name(s);
        match self.desk.store().line_message(id).await {
            Ok(Some(row)) => {
                let waits = match row.waits() {
                    true => self.desk.line_waits(&row).await,
                    false => None,
                };
                let in_turn = self
                    .desk
                    .view(s)
                    .is_ok_and(|v| v.state.busy() || v.pending.is_some());
                Outcome::Line {
                    behind: behind(row.delivery, waits, in_turn, steered),
                    waits,
                    session,
                    message: Box::new(row),
                    urgent,
                }
            }
            _ => Outcome::Done(json!(format!("told {session}"))),
        }
    }

    /// The line message that `action`, `done`, sent a session, as its row
    /// stands now ([`Self::line_outcome`]): none when it sent none, as a
    /// resume or a restart, which start a turn of their own, never do.
    pub(crate) async fn sent_line(
        &self,
        action: &Action,
        done: &Performed,
        urgent: bool,
    ) -> Option<Outcome> {
        match (action, done.line) {
            (
                Action::Nudge {
                    to: Target::Session(s),
                    ..
                },
                Some(id),
            ) => Some(self.line_outcome(*s, id, urgent, done.steered).await),
            _ => None,
        }
    }

    /// A card for the person of what `w` would do, made by the boss `b` of
    /// conversation `c`, `why` it is theirs: its answer comes back to that
    /// conversation. None when `w` can't be a card.
    pub(crate) async fn suggest_weighed(
        &self,
        b: &Bound,
        w: &Weighed,
        why: &str,
        c: &Conversation,
    ) -> Option<Result<Value, String>> {
        let (tool, prepared) = match &w.doing {
            Doing::Here { tool, prepared, .. } => (tool, prepared),
            Doing::Tool {
                tool: tool @ super::machines::RUN,
                input,
            } => {
                return Some(
                    self.tool_weighed(tool, b, input, Gate::Suggest(why.to_string().into()), c)
                        .await,
                )
            }
            Doing::Machine {
                tool,
                machine,
                grant,
                input,
            } => {
                return Some(
                    self.machine_card(b, tool, machine, grant, input, why, c)
                        .await,
                )
            }
            Doing::Tool { .. } => return None,
        };
        let by = self.conversing_by(b, prepared);
        let made = self
            .suggest_for(
                tool,
                &prepared.input,
                &prepared.action,
                &by,
                Some(MadeIn::Conversation(c.id)),
            )
            .await;
        Some(match made {
            Ok(s) => {
                let level = self.conversing_level(b);
                self.record_drafted(&prepared.action, &by, &s.text, why, level)
                    .await;
                Ok(self.carded(&b.service, c, &s, why).await)
            }
            Err(e) => Err(e),
        })
    }

    /// Records that the boss `b` didn't do `w`, and why.
    async fn record_refused(&self, b: &Bound, w: &Weighed, refused: &Refused) {
        let (what, session) = match &w.doing {
            Doing::Here { prepared, .. } => (
                self.describe(&prepared.action),
                Self::session_of(&prepared.action),
            ),
            Doing::Machine { tool, machine, .. } => {
                (format!("{} on {machine}", plainly(tool)), None)
            }
            Doing::Tool { tool, .. } => (plainly(tool).to_string(), None),
        };
        self.record_not_done(b, &what, session, refused).await;
    }

    /// Records that the boss `b` didn't do `what` (to `session`), and why:
    /// its decision, with the refusal's kind.
    async fn record_not_done(
        &self,
        b: &Bound,
        what: &str,
        session: Option<Uuid>,
        refused: &Refused,
    ) {
        let boss = b.service.agent_id.as_str();
        let what = format!("didn't do: {}", workforce_desk::crew::clip(what, 200));
        let mut d = BossDecision::new(boss, Need::Choice, &what, &refused.why, How::Own)
            .briefly("Didn't do it.", None);
        d.kind = DecisionKind::Refused;
        d.session = session;
        d.action = json!({ "refused": refused.kind.as_str() });
        self.record(&mut d).await;
    }

    /// Says `text`, the hub's own notice, in the DM of `boss` when it runs
    /// as one conversation, as its person's update settings let it, weighed
    /// as `saying`: whether it does, so a classic boss's is said plainly.
    pub(crate) async fn said_in_conversation(
        &self,
        boss: &str,
        text: &str,
        saying: Saying,
    ) -> bool {
        let Some((service, o)) = self
            .overseer_named(boss)
            .filter(|(_, o)| o.runtime == Runtime::Conversation)
        else {
            return false;
        };
        let (Some(bosses), Some(key)) = (
            self.bosses(),
            crate::boss::conversation::key_of(self, &service, &o),
        ) else {
            return false;
        };
        let store = bosses.store.as_ref();
        let c = match store.find(&key).await {
            Ok(Some(c)) => c,
            Ok(None) => return false,
            Err(e) => {
                tracing::warn!(%boss, error = %format!("{e:#}"), "a boss's conversation couldn't be read to say a notice in");
                return false;
            }
        };
        let word = Word {
            text: text.to_string(),
            thread: None,
            saying,
            event: "notice".into(),
        };
        let delivered = deliver::deliver(
            store,
            &c,
            &o.updates.cadence,
            self.desk().timezone(),
            &word,
            |stamp| deliver::notice(&service, &c, &word, stamp),
        )
        .await;
        if let Err(e) = delivered {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the hub's notice in a boss's DM couldn't be posted");
        }
        true
    }

    /// Posts `told`'s words to the person of `c`, the boss `b`'s
    /// conversation, in its own words, as their update settings let it and
    /// only as [`deliver::for_person`] lets it: its answer to them always,
    /// but one that only holds them off once they were acknowledged; a
    /// report naming its subject in their terms, under that subject's name,
    /// of its kind (progress unsaid) right away or at the roundup as that
    /// says, held for the roundup or kept for when they ask. In its Desk
    /// DM, or the thread of it `told` names, by default where the asks it
    /// names were asked, else where the person's words this turn answers
    /// were said last; then in its Slack thread when they have it there. The
    /// asks given this turn where it is told, those it names alone when it
    /// names any, are closed as answered when it says it finishes them; with
    /// several open and none named, nothing is told, so one answer never
    /// closes another. Nor is Watch's word on an ask main is still
    /// answering. A helper's words are its answer, under the person's
    /// message ([`Self::helper_tells`]).
    pub(crate) async fn tell_person(
        &self,
        b: &Bound,
        c: &Conversation,
        told: Telling<'_>,
    ) -> Result<Value, String> {
        let bosses = self.bosses().ok_or("Not told: Desk is not running.")?;
        let store = bosses.store.as_ref();
        let named = match told.answer {
            Some(reply) => reply.asks.to_vec(),
            None => crate::boss::helpers::asks_named(store, c, told.asks).await?,
        };
        if crate::boss::helpers::is_helper(c) {
            return self.helper_tells(b, c, told, &named).await;
        }
        let at_work = crate::boss::work::asks::main_at_work_on(store, c, &named)
            .await
            .map_err(|e| {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether main is answering what its Watch would couldn't be read");
                UNTOLD.to_string()
            })?;
        if !at_work.is_empty() {
            return Err(format!(
                "Not told: main is still answering ask {}, so this could answer the person twice. Leave it to main, and see to it only if it is still open once main is done with it.",
                at_work
                    .iter()
                    .map(|id| crate::boss::work::handle(*id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let Telling {
            text,
            place,
            kind,
            done,
            answer,
            about,
            ..
        } = told;
        let asked_in = match (&answer, &c.child) {
            (None, None) => crate::boss::helpers::asked_in(store, &named, place).await?,
            _ => None,
        };
        let place = place.filter(|_| asked_in.is_none());
        let words = crate::boss::dm::words_given(store, c.id)
            .await
            .map_err(|e| {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "where a boss answers the person couldn't be read");
                UNTOLD.to_string()
            })?;
        let given = crate::boss::dm::last_of(&words, place);
        if let (None, Some(named)) = (&given, place.filter(|p| *p != person::DM)) {
            return Err(format!("Not told: {}", person::unwritten(named)));
        }
        let thread = match asked_in {
            Some(asked_in) => Some(asked_in).filter(|place| place != person::DM),
            None => given
                .as_ref()
                .and_then(|n| person::thread_of(&n.notice.dedupe)),
        };
        let answered = thread.clone().unwrap_or_else(|| person::DM.to_string());
        let heard = given
            .as_ref()
            .is_some_and(|n| crate::boss::work::asks::given_this_turn(c, n))
            || crate::boss::dm::answered_on_card(c, &words);
        let (words_of, named) =
            deliver::tell_names(store, c, &named, answer.is_some(), about, heard).await?;
        if done && named.is_empty() {
            crate::boss::helpers::one_answer(store, c, &answered).await?;
        }
        let answers = heard || !named.is_empty() || answer.is_some();
        if !answers {
            self.not_of_muted(store, c, about).await?;
        }
        let target = person::told_in(c, thread.clone());
        let posted = match answer {
            Some(once) => crate::desk_surface::posted(&b.service, &c.key.person, &target, once)
                .map_err(|e| {
                    tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether a boss's answer was posted couldn't be read");
                    UNTOLD.to_string()
                })?,
            None => None,
        };
        let passing = match &posted {
            Some(_) => deliver::Passing {
                text: text.to_string(),
                roundup: false,
            },
            None => {
                deliver::passing(
                    store,
                    b.service.sessions.as_ref(),
                    c,
                    (text, kind),
                    (answers, given.as_ref(), named.as_slice()),
                    about,
                    |id| self.desk.view(id).ok().map(|v| v.label().to_string()),
                )
                .await?
            }
        };
        let sent = passing.text.as_str();
        let word = Word {
            text: passing.text.clone(),
            thread: thread.clone(),
            saying: match answer {
                Some(_) => Saying::Answer,
                None => deliver::telling(answers, kind),
            },
            event: c.latest_turn(),
        };
        let origin = match asked(store, &words_of).await {
            Ok(named) if answers => {
                let sessions = b.service.sessions.as_ref();
                let asks: (&[WorkItem], &[WorkItem]) = (&named, &[]);
                crate::boss::dm::answered_origin(store, sessions, c, asks, Some(&answered)).await
            }
            _ => None,
        };
        let phones = match named.as_slice() {
            _ if thread.is_some() || c.child.is_some() => Vec::new(),
            [] => from_phones_given(store, c).await,
            named => from_phones(&asked(store, named).await?),
        };
        let id = crate::desk_surface::post_id(answer.map(|o| o.id));
        let tz = self.desk().timezone();
        let cadence = &b.oversight.updates.cadence;
        let delivered = match (&posted, passing.roundup) {
            (Some(row), _) => {
                self.phone_told(c, &phones, row).await;
                Ok(deliver::Delivered::Now)
            }
            (None, true) => deliver::deliver_at_roundup(store, c, cadence, tz, &word).await,
            (None, false) => {
                deliver::deliver(store, c, cadence, tz, &word, |stamp| async {
                    let delivery = crate::desk_surface::Delivery::told(sent, Some(c.latest_turn()))
                        .stamped(stamp)
                        .replying_to(None, origin)
                        .once(answer);
                    let post = crate::desk_surface::deliver_as(
                        &b.service,
                        &c.key.person,
                        &target,
                        delivery,
                        id.clone(),
                    );
                    self.posted_to_phones(&b.service, c, &phones, &id, post)
                        .await
                        .map(drop)
                })
                .await
            }
        }
        .map_err(|e| {
            tracing::warn!(error = %format!("{e:#}"), "a boss's post to the person failed");
            UNTOLD.to_string()
        })?;
        waits::told(
            store,
            c,
            (text, kind, done),
            (&words_of, answer.is_none()),
            Some(answered.as_str()),
            about,
        )
        .await;
        if let Some(unsent) = delivered.unsent(tz) {
            let said = crate::boss::work::asks::done_naming(
                store,
                c,
                unsent,
                done,
                Some(&answered),
                &named,
            )
            .await;
            return Ok(deliver::unsent_answer(said));
        }
        let told = match thread {
            Some(_) => "Told the person, in their thread.",
            None => "Told the person.",
        };
        let weighty = match kind {
            Some(EventKind::Problem) => Some("problem"),
            Some(EventKind::Finished) => Some("finished"),
            _ => None,
        };
        if let (Some(of), Some(kind)) = (weighty, kind) {
            let key = format!("{}:{of}", c.latest_turn());
            let said = Said {
                event: Event::Told,
                key: &key,
                text: sent,
                saying: Saying::Report(kind),
                card: None,
            };
            self.told_main(c, &said, false).await;
        }
        let said = match posted {
            Some(_) => "Told the person already.".to_string(),
            None => slack::said_with(told, slack::post(self, c, slack::Post::Text(sent)).await),
        };
        let said =
            crate::boss::work::asks::told_naming(store, c, said, done, Some(&answered), &named)
                .await;
        Ok(json!({ "told": said, (person::LANDED): answered }))
    }

    /// Posts the words of `told`, the helper `c`'s answer unless it is a
    /// report of its kind that finishes nothing, to the person under their
    /// message it answers, in main's DM, as their update settings let it;
    /// then in main's Slack thread when they have it there. It answers the
    /// asks it holds that [`helpers::answering`] gives for `named`, closing
    /// those still open when `told` says it finishes them, posted once
    /// however often a turn lost with its hub says it, and main hears it
    /// answered without being woken.
    /// Nothing is told by a helper stopped or ended meanwhile.
    async fn helper_tells(
        &self,
        b: &Bound,
        c: &Conversation,
        told: Telling<'_>,
        named: &[Uuid],
    ) -> Result<Value, String> {
        use crate::boss::helpers;
        let Telling {
            text,
            kind,
            done,
            answer,
            about,
            ..
        } = told;
        const ENDED: &str =
            "Not told: you have ended, and what you held is main's again; end your turn.";
        let bosses = self.bosses().ok_or("Not told: Desk is not running.")?;
        let store = bosses.store.as_ref();
        if answer.is_none() && !done && kind.is_some() {
            self.not_of_muted(store, c, told.about).await?;
        }
        let read = |id| async move { store.conversation(id).await.ok().flatten() };
        let c = read(c.id).await.ok_or(UNTOLD)?;
        if helpers::is_ended(&c) || c.pause.as_ref().is_some_and(|p| p.why == PauseWhy::Stop) {
            return Err(ENDED.into());
        }
        let main = read(c.root()).await.ok_or(UNTOLD)?;
        let answers = helpers::answering(store, &c, named, done).await?;
        let (target, row) = helpers::told_at(&c);
        let unread = |e: eyre::Report| {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether a helper's answer was posted couldn't be read");
            UNTOLD
        };
        let own = (answer.is_none() && done && !answers.is_empty()).then(|| {
            let starts = c.child.as_ref().map_or(0, |k| k.starts);
            helpers::answer_id(c.id, starts, &answers)
        });
        let phones = match answer {
            Some(_) => asked(store, named).await?,
            None if named.is_empty() => {
                let on_thread = helpers::is_on_its_thread(store, &c).await.map_err(unread)?;
                let finishes = |a: &&WorkItem| done && a.state.is_open();
                let answered = answers.iter().filter(|a| !on_thread || finishes(a));
                answered.cloned().collect()
            }
            None => answers.clone(),
        };
        let phones = from_phones(&phones);
        let once = answer.or_else(|| own.as_deref().map(crate::desk_surface::Once::of));
        let posted = match once {
            Some(once) => crate::desk_surface::posted(&b.service, &c.key.person, &target, once)
                .map_err(unread)?,
            None => None,
        };
        if posted.is_none() {
            if answer.is_none() {
                helpers::none_answered(named, kind, &answers)?;
            }
            deliver::helper_passing(
                store,
                b.service.sessions.as_ref(),
                &main,
                (text, kind),
                &answers,
            )
            .await?;
        }
        let sent = match &posted {
            Some(row) => {
                self.phone_told(&c, &phones, row).await;
                Ok("Told the person already, under their message.".to_string())
            }
            None => {
                let id = crate::desk_surface::post_id(once.map(|o| o.id));
                let sessions = b.service.sessions.as_ref();
                let asks: (&[WorkItem], &[WorkItem]) = match named.is_empty() {
                    true => (&[], &answers),
                    false => (&answers, &[]),
                };
                let origin =
                    crate::boss::dm::answered_origin(store, sessions, &c, asks, None).await;
                let word = Word {
                    text: text.to_string(),
                    thread: None,
                    saying: match answer {
                        Some(_) => Saying::Answer,
                        None => deliver::telling(done || kind.is_none(), kind),
                    },
                    event: c.latest_turn(),
                };
                let tz = self.desk().timezone();
                let delivered = deliver::deliver(
                    store,
                    &c,
                    &b.oversight.updates.cadence,
                    tz,
                    &word,
                    |stamp| async {
                        let delivery =
                            crate::desk_surface::Delivery::told(text, Some(c.latest_turn()))
                                .stamped(stamp)
                                .replying_to(row, origin)
                                .once(once);
                        let post = crate::desk_surface::deliver_as(
                            &b.service,
                            &c.key.person,
                            &target,
                            delivery,
                            id.clone(),
                        );
                        self.posted_to_phones(&b.service, &c, &phones, &id, post)
                            .await
                            .map(drop)
                    },
                )
                .await
                .map_err(|e| {
                    tracing::warn!(error = %format!("{e:#}"), "a helper's post to the person failed");
                    UNTOLD.to_string()
                })?;
                match delivered.unsent(tz) {
                    Some(unsent) => Err(unsent),
                    None => {
                        let slack = slack::post(self, &main, slack::Post::Text(text)).await;
                        Ok(slack::said_with(
                            "Told the person, under their message.",
                            slack,
                        ))
                    }
                }
            }
        };
        let answered: Vec<Uuid> = answers.iter().map(|a| a.id).collect();
        let boss_named = answer.is_none() && !named.is_empty();
        waits::told(
            store,
            &c,
            (text, kind, done),
            (&answered, boss_named),
            None,
            about,
        )
        .await;
        let closed = match sent.is_ok() || done {
            true => helpers::answered(bosses, &c, &answers, named, done, text).await,
            false => Ok(Vec::new()),
        };
        let said = |said: String| match closed {
            Ok(closed) if !closed.is_empty() => {
                format!("{said} Closed as answered: ask {}.", closed.join(", "))
            }
            Ok(_) => said,
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the asks a helper answered couldn't be kept");
                format!("{said} What it answered wasn't kept: don't tell them again; close it with crew.work done.")
            }
        };
        Ok(match sent {
            Ok(sent) => json!({ "told": said(sent), (person::LANDED): person::DM }),
            Err(unsent) => deliver::unsent_answer(said(unsent)),
        })
    }

    /// Reacts with `emoji` on the person's message the boss `b`'s
    /// conversation `c` was given in this turn, where `place` names or last,
    /// where they wrote it in its Desk DM: the answer to words that need
    /// none in return.
    pub(crate) async fn react(
        &self,
        b: &Bound,
        c: &Conversation,
        emoji: &str,
        place: Option<&str>,
    ) -> Result<Value, String> {
        use crate::boss::dm::Reacted;
        let bosses = self.bosses().ok_or("Not reacted: Desk is not running.")?;
        let sessions = b.service.sessions.as_ref();
        let reacted = crate::boss::dm::react(bosses.store.as_ref(), sessions, c, emoji, place)
            .await
            .map_err(|e| {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's reaction wasn't kept");
                "Not reacted: Desk couldn't keep it just now; try again in a moment.".to_string()
            })?;
        match reacted {
            Reacted::Kept {
                row,
                new: true,
                session,
                thread,
            } => {
                let delivered = crate::desk_surface::Delivered {
                    session_id: session,
                    message_id: row.id,
                };
                crate::desk_surface::signal(
                    (&b.service).into(),
                    &c.key.person,
                    &person::told_in(c, thread),
                    &delivered,
                    DeliveryKind::Update,
                )
                .await;
            }
            Reacted::Kept { new: false, .. } => {}
            Reacted::NothingGiven => {
                return Err(match place.filter(|p| *p != person::DM) {
                    Some(named) => format!("Not reacted: {}", person::unwritten(named)),
                    None => "Not reacted: the person wrote nothing in this turn to react to.".into(),
                })
            }
            Reacted::InSlack => {
                return Err("Not reacted: they wrote in Slack, which shows no reaction; answer them with crew.tell_person.".into())
            }
        }
        Ok(json!(format!("Reacted {emoji} on their message.")))
    }

    /// The person accepted (and it was done) or dismissed `s`, a card a
    /// boss made in its conversation, or on its link from another hub:
    /// told there.
    pub(crate) async fn card_answered(&self, s: &workforce_desk::crew::Suggestion) {
        use workforce_desk::crew::SuggestionState;
        let Some(made_in) = cards::made_in(s) else {
            return;
        };
        let (state, said) = match s.state {
            SuggestionState::Done => ("accepted", "accepted your card, and it was done"),
            SuggestionState::Dismissed => ("dismissed", "dismissed your card; nothing was done"),
            SuggestionState::Open => return,
        };
        let about = machine::about(&s.action).or_else(|| {
            Action::from_suggestion(&s.action)
                .ok()
                .and_then(|a| Self::session_of(&a))
                .map(|id| format!("session:{id}"))
        });
        let dedupe = format!("suggestion:{}:{state}", s.id);
        let told = |card: &str| {
            format!(
                "The person {said}: {}",
                crate::boss::notices::quoted_own(card, "your card")
            )
        };
        match made_in {
            MadeIn::Conversation(c) => {
                self.notice(c, about, dedupe, told(&s.text)).await;
                self.settle_held(c, &format!("card:{}", s.id)).await;
            }
            MadeIn::Link { link, shown } => {
                self.notice_link(link, about, dedupe, told(&shown)).await
            }
        }
    }

    /// Keeps the person's doing elsewhere for the boss on another hub that
    /// `link` serves, while its grant serves it here, for the link's uplink
    /// to send.
    async fn notice_link(&self, link: Uuid, about: Option<String>, dedupe: String, text: String) {
        let Some(l) = crate::boss::notices::remote::link(self, link) else {
            tracing::info!(%link, "the person answered a card of a boss this engine no longer serves on that link: it isn't told");
            return;
        };
        let n = crate::boss::notices::remote::person_elsewhere(&l, about, dedupe, text);
        self.outbox(&n).await;
    }

    /// Tells the conversation of the boss `agent`, when it runs as one, of
    /// the person's doing elsewhere: which conversation was told, the one of
    /// its family that asked `asked`, or acts on what it is `about`. Only
    /// when one person has a running conversation with it here: what they
    /// do on Desk's buttons doesn't say whose it is, so with two it is told
    /// to neither.
    pub(crate) async fn notice_conversing(
        &self,
        agent: &str,
        asked: Option<Uuid>,
        about: Option<String>,
        dedupe: String,
        text: String,
    ) -> Result<Uuid, Untold> {
        let bosses = self.state.boss.as_ref().ok_or(Untold::Unreached)?;
        let running = self.running_with(bosses, agent).await.map_err(|e| {
            tracing::warn!(agent, error = %format!("{e:#}"), "a boss's conversations weren't read: the person's doing isn't told");
            Untold::Unreached
        })?;
        match running.as_slice() {
            [c] => {
                let asked = asked.map(crate::boss::channels::ask_key);
                let abouts: Vec<&str> = asked
                    .iter()
                    .map(String::as_str)
                    .chain(about.as_deref())
                    .collect();
                let notice = crate::boss::channels::routed_by(
                    bosses.store.as_ref(),
                    elsewhere(c.id, about.clone(), dedupe, text),
                    &abouts,
                )
                .await;
                let to = notice.conversation;
                match self.keep_notice(&notice).await {
                    true => Ok(to),
                    false => Err(Untold::Unreached),
                }
            }
            [] => Err(Untold::Unreached),
            _ => Err(Untold::Whose),
        }
    }

    /// Changes the update settings of the person of `c`, the boss `b`'s
    /// conversation with them, as `input` says and `by` asked, in `b`'s
    /// config.toml, theirs: what the boss is told.
    pub(crate) async fn updates_changed(
        &self,
        b: &Bound,
        c: Option<&Conversation>,
        input: &Value,
        by: SetBy,
    ) -> Result<Value, String> {
        let bosses = self.bosses().ok_or("Not changed: Desk is not running.")?;
        let kept = crate::boss::updates::Kept::Config {
            crew: self,
            service: &b.service,
            oversight: &b.oversight,
            editor: c.map(|c| c.key.person.as_str()),
        };
        self.with_needs_from(input, || async {
            crate::boss::updates::set(bosses, &kept, c, input, by)
                .await
                .map(|cadence| crate::boss::updates::changed(&cadence))
                .map_err(String::from)
        })
        .await
    }

    /// The person asks the conversation boss `agent` for its roundup now:
    /// made in its conversation with them and the boss woken to write it,
    /// or what they are told when nothing happened since the last, said in
    /// that conversation too, where an older Desk shows it.
    pub(crate) async fn roundup_of_conversation(&self, agent: &str) -> RoundupNow {
        const UNASKED: &str = "Desk couldn't ask for the roundup just now; try again in a moment.";
        let Some(bosses) = self.bosses() else {
            return RoundupNow::Unasked(UNASKED.into());
        };
        let c = match self.conversing_boss(agent).await {
            Ok(Some((_, c))) => c,
            Ok(None) => {
                return RoundupNow::Unasked(
                    "Your boss has no conversation with you yet, so there is nothing to round up."
                        .into(),
                )
            }
            Err(e) => {
                tracing::warn!(agent, error = %format!("{e:#}"), "a boss's conversation couldn't be read for its roundup now");
                return RoundupNow::Unasked(UNASKED.into());
            }
        };
        let hands = crate::boss::hands::HubHands::new(&self.me(), bosses.clone());
        match crate::boss::roundup::asked(bosses, &hands, &c).await {
            Ok(Asked::Coming) => RoundupNow::Asked,
            Ok(Asked::Nothing(said)) => {
                let word = Word {
                    text: said.clone(),
                    thread: None,
                    saying: Saying::Answer,
                    event: c.latest_turn(),
                };
                hands.say(&c, word).await;
                RoundupNow::Nothing(said)
            }
            Err(e) => {
                tracing::warn!(agent, error = %format!("{e:#}"), "a boss's roundup now couldn't be made");
                RoundupNow::Unasked(UNASKED.into())
            }
        }
    }

    /// Every person's main conversation with the boss `agent` that it runs
    /// now.
    async fn running_with(
        &self,
        bosses: &crate::boss::Bosses,
        agent: &str,
    ) -> eyre::Result<Vec<Conversation>> {
        let mut running = Vec::new();
        for (person, _) in bosses.store.people().await? {
            running.extend(
                bosses
                    .store
                    .of_person(&person)
                    .await?
                    .into_iter()
                    .filter(|c| {
                        c.key.agent == agent
                            && c.child.is_none()
                            && crate::boss::conversation::running(self, c).is_some()
                    }),
            );
        }
        Ok(running)
    }

    /// Keeps that the conversation whose turn this is asked the person
    /// `question`, the Desk item `item`, so their answer goes back to it;
    /// a channel's main is told, with no line for the person when it is of
    /// a session they `muted`. That conversation, when one asked.
    pub(crate) async fn asked_in_turn(
        &self,
        item: Uuid,
        question: &str,
        muted: bool,
    ) -> Option<Conversation> {
        let bosses = self.state.boss.as_ref()?;
        let store = bosses.store.as_ref();
        let asking = match crate::boss::this_turns(store).await {
            Ok(asking) => asking?,
            Err(e) => {
                tracing::warn!(%item, error = %format!("{e:#}"), "who asked the person wasn't read: their answer goes to main");
                return None;
            }
        };
        if let Err(e) = crate::boss::channels::asked(store, &asking, item).await {
            tracing::warn!(%item, error = %format!("{e:#}"), "who asked the person wasn't kept: their answer goes to main");
        }
        let key = item.to_string();
        let said = Said {
            event: Event::Needs,
            key: &key,
            text: question,
            saying: Saying::NeedsYou,
            card: Some(item),
        };
        self.told_main(&asking, &said, muted).await;
        Some(asking)
    }

    /// Tells the main of `c`, when it is a channel or a helper, what it just
    /// `said` to the person, and points main's DM to it as the person's
    /// settings let it (DW-927 §6). Watch's words are in the DM itself.
    /// What it said of a session they `muted` gets no line there, nor in
    /// main's Slack.
    async fn told_main(&self, c: &Conversation, said: &Said<'_>, muted: bool) {
        let Some(bosses) = self.state.boss.as_ref() else {
            return;
        };
        if c.child.as_ref().is_none_or(|k| k.watch) {
            return;
        }
        let store = bosses.store.as_ref();
        let told = async {
            crate::boss::channels::tell_main(bosses, c, said.event, said.key, said.text).await?;
            if muted {
                return Ok(());
            }
            let Some((service, o)) = self.overseer_named(&c.key.agent) else {
                return Ok(());
            };
            let cadence = crate::boss::updates::of(store, c, o.updates.cadence).await;
            let now = (chrono::Utc::now(), self.desk().timezone());
            let line =
                crate::boss::channels::point(store, (&service).into(), c, said, &cadence, now)
                    .await?;
            let main = store.conversation(c.root()).await?;
            if let Some((line, main)) = line.zip(main) {
                if let Some(Err(why)) = slack::post(self, &main, slack::Post::Text(&line)).await {
                    tracing::warn!(conversation = %main.id, why, "a channel's line in main didn't reach main's Slack thread");
                }
            }
            eyre::Ok(())
        };
        if let Err(e) = told.await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "main wasn't told what its channel said to the person");
        }
    }

    /// Refuses a report `about` a session the person muted: news of it is
    /// theirs only when they ask.
    async fn not_of_muted(
        &self,
        store: &dyn BossStore,
        c: &Conversation,
        about: Option<&str>,
    ) -> Result<(), String> {
        let Some(about) = about else {
            return Ok(());
        };
        let muted = deliver::session_about(store, c, about)
            .await?
            .and_then(|s| self.muted_words(s));
        match muted {
            Some(why) => Err(format!("Not told: {why}")),
            None => Ok(()),
        }
    }

    /// Records the person's doing elsewhere in `conversation`: whether it
    /// was kept.
    async fn notice(
        &self,
        conversation: Uuid,
        about: Option<String>,
        dedupe: String,
        text: String,
    ) -> bool {
        self.keep_notice(&elsewhere(conversation, about, dedupe, text))
            .await
    }

    /// Records `notice`, and wakes its conversation for it: whether it was
    /// kept, by what the store has when recording it failed.
    async fn keep_notice(&self, notice: &crate::boss::store::NewNotice) -> bool {
        let Some(bosses) = self.state.boss.as_ref() else {
            return false;
        };
        let conversation = notice.conversation;
        match bosses.store.record(notice).await {
            Ok(recorded) => {
                if recorded.is_some() {
                    bosses.bus.kick(conversation).await;
                }
                true
            }
            Err(e) => {
                let there = bosses.store.noticed(conversation, &notice.dedupe).await;
                if matches!(there, Ok(Some(_))) {
                    bosses.bus.kick(conversation).await;
                    return true;
                }
                tracing::warn!(%conversation, error = %format!("{e:#}"), "the person's answer wasn't kept for their boss");
                false
            }
        }
    }
}

/// The person's doing elsewhere, as a notice for `conversation`.
fn elsewhere(
    conversation: Uuid,
    about: Option<String>,
    dedupe: String,
    text: String,
) -> crate::boss::store::NewNotice {
    crate::boss::store::NewNotice {
        conversation,
        kind: crate::boss::store::NoticeKind::PersonElsewhere,
        source: "desk".into(),
        about,
        dedupe,
        text,
        at: chrono::Utc::now(),
        digest: None,
    }
}

/// Why the person's doing elsewhere wasn't told to their boss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Untold {
    /// It runs no conversation, or it couldn't be kept just now.
    Unreached,
    /// More than one person has a conversation with it here.
    Whose,
}

const DESK_REFUSES: &str = "Not done: Desk's own rules keep that from you, so it isn't even suggested. Tell the person what you'd want instead.";

/// What the level table allows, weighed with Desk's own rules for the
/// action (`rules`): what they keep the person's is a card, or refused,
/// whatever the switches say.
/// Whether the crew call `tool` with `input` starts a new session: taking
/// on one the person runs starts none.
fn starts_session(tool: &str, input: &Value) -> bool {
    match tool {
        "crew.start_session" | "crew.handoff" => true,
        "crew.assign_ticket" => input["to"].get("newSession").is_some(),
        _ => false,
    }
}

fn verdict(allowed: Allowed, rules: Option<&Gate>) -> Allowed {
    match (allowed, rules) {
        (refused @ Allowed::Refuse(_), _) => refused,
        (_, Some(Gate::No(why))) => Allowed::Refuse(format!("Not done: {why}.").into()),
        (_, Some(Gate::Refuse)) => Allowed::Refuse(DESK_REFUSES.into()),
        (suggest @ Allowed::Suggest(_), _) => suggest,
        (Allowed::Run, Some(Gate::Suggest(why))) => Allowed::Suggest(why.clone()),
        (Allowed::Run, _) => Allowed::Run,
    }
}

/// What notices of the person's newer word about `action` are about.
fn about(action: &Action) -> Vec<String> {
    let session = CrewHub::session_of(action).map(|s| format!("session:{s}"));
    let ticket = action.ticket_key().map(|t| format!("ticket:{t}"));
    let handed = match action {
        Action::AssignTicket {
            to: Handout::Session(s),
            ..
        } => Some(format!("session:{s}")),
        _ => None,
    };
    session.into_iter().chain(ticket).chain(handed).collect()
}

/// The session a boss's `action`, a call of crew tool `tool`, set to work:
/// the one it `started`, though what followed failed; else, once it was
/// `done`, the one it set going, by the line message it sent when it sent
/// one.
fn set_to_work(
    tool: &str,
    action: &Action,
    started: Option<Uuid>,
    done: Option<&Performed>,
) -> Option<Going> {
    match (started, done) {
        (Some(s), _) => Going::of(&s.to_string(), None),
        (None, Some(done)) => super::decisions::session_of(action, &Default::default())
            .filter(|_| SETS_GOING.contains(&tool))
            .and_then(|s| Going::of(&s.to_string(), None))
            .map(|going| going.line(done.line)),
        (None, None) => None,
    }
}

/// Whether a line message gone as `delivery`, waiting on `waits`, to a
/// session `in_turn` or not, goes in only once a turn it isn't in ends:
/// queued while that session's turn runs, unless it was `steered` into it
/// or that turn takes it with a call, or queued behind an earlier message,
/// which starts a turn of its own.
pub(crate) fn behind(
    delivery: Delivery,
    waits: Option<Wait>,
    in_turn: bool,
    steered: bool,
) -> bool {
    delivery == Delivery::Queued
        && !steered
        && match waits {
            Some(Wait::NextCall | Wait::Awaited) => false,
            Some(Wait::Behind) => true,
            _ => in_turn,
        }
}

/// A line message's delivery, in the words the boss reads (§5.2).
pub(crate) fn delivered(
    session: &str,
    m: &LineMessage,
    waits: Option<Wait>,
    urgent: bool,
) -> Result<String, String> {
    let queued = |why: &str| {
        Ok(format!(
            "Queued: {session} {why}. Wait for it; don't send it again."
        ))
    };
    match (m.delivery, waits) {
        (Delivery::Delivered | Delivery::Handed, _) => Ok(format!("Sent to {session}; it has it.")),
        (Delivery::Held, _) | (_, Some(Wait::Stopped)) => Ok(format!(
            "Held: {session} isn't running; it goes in when it runs again (crew.control resume starts it)."
        )),
        (Delivery::Refused | Delivery::Withdrawn | Delivery::Unreceived | Delivery::Noted, _) => {
            Err(format!(
                "Not sent: {session} {}.",
                match m.delivery {
                    Delivery::Withdrawn => "moved on to the person before it went in",
                    Delivery::Unreceived => "never showed it had it after Desk's tries",
                    Delivery::Noted => "was only shown it in its thread",
                    _ => "isn't there to take it",
                }
            ))
        }
        (_, Some(Wait::Typing | Wait::Draft)) => {
            queued("has the person typing in it; it gets this when they stop, and nothing is dropped")
        }
        (_, Some(Wait::PersonDriving)) => queued("is being driven by the person; it gets this once they hand it back or stop for a little while"),
        (_, Some(Wait::Asking)) => queued("is waiting on the person's answer; it gets this once they answer"),
        (_, Some(Wait::Dialog)) => queued("has a dialog waiting on an answer; it gets this once that is answered and its turn ends"),
        (_, Some(Wait::Paused)) => queued("was paused by Desk's breaker; it gets this once the person lets it go on"),
        (_, Some(Wait::NextCall)) => queued("is mid-turn; it reads this with its next tool call's result"),
        (_, Some(Wait::Awaited)) => queued("has a call waiting on its question; it takes this as the answer"),
        (_, Some(Wait::ModeEnding | Wait::Restarting)) => queued("is being started again in its own mode; it gets this then"),
        (_, Some(Wait::Behind)) => queued("has an earlier message still going in; this goes after it"),
        (_, Some(Wait::Working) | None) => match urgent {
            true => queued("is mid-turn; it gets this now, with its next step"),
            false => queued("is mid-turn; it gets this when this turn ends (or now, if you send it urgent)"),
        },
    }
}

#[cfg(test)]
mod tests;
