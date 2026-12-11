//! The notices Desk's changes make for the bosses on this hub that run as
//! one conversation (DW-868 §4.1): which boss hears of each change, and in
//! what words. Desk writes them in the transaction of the change itself
//! ([`workforce_desk::boss_notice`]).
//!
//! A boss hears of a session its scope holds and its settings track,
//! unless another boss runs it or the person took it back; of the person's
//! words only in a session it runs; of a request only at Act fully in
//! force, and only one Desk's own rules leave to it. What a session says is
//! fenced as data; the person's words as theirs.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::Result;
use tokio_postgres::Transaction;
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::board::Ticket;
use workforce_desk::boss_notice::{Addressed, BossNotices, Happened, Noticed, SessionChange};
use workforce_desk::charge::{left_alone, Charge};
use workforce_desk::computer::boss::Class;
use workforce_desk::crew::{ItemQuestion, Party, PartyKind};
use workforce_desk::floor::Outcome;
use workforce_desk::line::{Asked, Delivery, LineKind, LineMessage};
use workforce_desk::model::{PendingApproval, SessionView};

use super::store::postgres::record_in;
use super::store::{NewNotice, NoticeKind};
use super::bus::BossBus;
use super::{BossKey, BossStore};
use crate::desk_crew::{own, reported, tracked, CrewHub};
use crate::serve::AgentService;

/// The most of a session's reply a notice carries: past it, its end.
pub const REPLY_MAX: usize = 24_000;

/// Where these notices come from ([`NewNotice::source`]).
const SOURCE: &str = "desk";

/// Said of a session the person has been in lately ([`CrewHub::person_has_questions`]).
const PERSONS: &str =
    "The person has been in it lately, so its questions are theirs for now: leave this to them.";

/// Desk's notices for this hub's conversation bosses: installed on Desk's
/// store, which writes them with the changes they report.
pub struct DeskNotices {
    crew: Weak<CrewHub>,
    store: Arc<dyn BossStore>,
    bus: Arc<dyn BossBus>,
}

impl DeskNotices {
    pub fn new(crew: &Arc<CrewHub>, store: Arc<dyn BossStore>, bus: Arc<dyn BossBus>) -> Self {
        Self {
            crew: Arc::downgrade(crew),
            store,
            bus,
        }
    }

    /// The conversation `service`, overseeing with `o`, has with the
    /// person whose Desk this is, once it has one.
    async fn conversation(
        &self,
        crew: &CrewHub,
        service: &AgentService,
        o: &Oversight,
    ) -> Result<Option<Uuid>> {
        let Some(person) = crew.person(Some(service)) else {
            return Ok(None);
        };
        let key = BossKey::of(service.agent_id.as_str(), person, &o.scope);
        Ok(self.store.find(&key).await?.map(|c| c.id))
    }
}

#[async_trait]
impl BossNotices for DeskNotices {
    fn listening(&self) -> bool {
        self.crew
            .upgrade()
            .is_some_and(|crew| !crew.conversing().is_empty())
    }

    async fn address(&self, noticed: Noticed<'_>) -> Result<Option<Box<dyn Addressed>>> {
        let Some(crew) = self.crew.upgrade() else {
            return Ok(None);
        };
        let mut inbox = Vec::new();
        for (service, o) in crew.conversing() {
            let drafts = drafts(&crew, noticed, service.agent_id.as_str(), &o).await;
            if drafts.is_empty() {
                continue;
            }
            if let Some(conversation) = self.conversation(&crew, &service, &o).await? {
                inbox.extend(drafts.into_iter().map(|d| d.to(conversation)));
            }
        }
        Ok((!inbox.is_empty()).then(|| {
            Box::new(Inbox {
                notices: inbox,
                bus: Arc::clone(&self.bus),
            }) as Box<dyn Addressed>
        }))
    }
}

/// Notices addressed, written together, and their conversations woken once
/// they are.
struct Inbox {
    notices: Vec<NewNotice>,
    bus: Arc<dyn BossBus>,
}

#[async_trait]
impl Addressed for Inbox {
    async fn record(&self, tx: &Transaction<'_>) -> Result<()> {
        for notice in &self.notices {
            record_in(tx, notice).await?;
        }
        Ok(())
    }

    async fn committed(&self) {
        let woken: std::collections::BTreeSet<Uuid> =
            self.notices.iter().map(|n| n.conversation).collect();
        for conversation in woken {
            self.bus.kick(conversation).await;
        }
    }
}

/// A notice before it is addressed to a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Draft {
    kind: NoticeKind,
    about: Option<String>,
    dedupe: String,
    text: String,
    at: DateTime<Utc>,
}

impl Draft {
    fn to(self, conversation: Uuid) -> NewNotice {
        NewNotice {
            conversation,
            kind: self.kind,
            source: SOURCE.into(),
            about: self.about,
            dedupe: self.dedupe,
            text: self.text,
            at: self.at,
        }
    }
}

/// What `noticed` tells the boss `agent`, overseeing with `o`.
async fn drafts(crew: &CrewHub, noticed: Noticed<'_>, agent: &str, o: &Oversight) -> Vec<Draft> {
    match noticed {
        Noticed::Session(change) => {
            let standing = standing(crew, change, agent, o).await;
            session_drafts(change, &standing, crew.desk().timezone())
        }
        Noticed::Line(m) => line_draft(m, agent, &line_standing(crew, m, agent, o))
            .into_iter()
            .collect(),
        Noticed::Charge(c) => {
            let label = crew
                .desk()
                .view(c.session)
                .map_or_else(|_| c.session.to_string(), |v| v.label().to_string());
            charge_draft(c, agent, &label).into_iter().collect()
        }
    }
}

/// Where a boss stands toward a session, as the hub reads it now.
#[derive(Debug, Clone, Default)]
struct Standing {
    /// Its scope holds the session, it tracks its kind, and no other boss
    /// runs it, nor did the person take it back.
    oversees: bool,
    /// It runs the session: its charge.
    runs: bool,
    /// The person has been in the session lately: its questions are theirs.
    persons: bool,
    /// The requests it decides itself, and their kind: the ones Desk's own
    /// rules leave to it at Act fully in force.
    decides: Vec<(Uuid, Class)>,
    /// The session's ticket, in words.
    ticket: Option<String>,
}

async fn standing(crew: &CrewHub, change: &SessionChange, agent: &str, o: &Oversight) -> Standing {
    let view = &change.session;
    let charge = crew.desk().charge_of(view.id);
    let oversees = match &charge {
        Some(c) if c.live() => c.boss == agent,
        Some(c) if c.taken_back() => false,
        _ => {
            crew.desk()
                .seen_by(&o.scope)
                .sees(view.group.as_ref().map(|g| g.id.as_str()))
                && tracked(o, &Party::session(view))
        }
    };
    if !oversees {
        return Standing::default();
    }
    let mut decides = Vec::new();
    let unbound = crew.unbound_given(agent, o) && !crew.dialog_is_persons(view, agent);
    for p in change.happened.iter().filter_map(|h| match h {
        Happened::Requested(p) if unbound && p.answerable => Some(p),
        _ => None,
    }) {
        let ruled = crew.by_rules(view, p, agent).await;
        if ruled.verdict.is_none() {
            decides.push((p.id, ruled.class));
        }
    }
    let ended = change
        .happened
        .iter()
        .any(|h| matches!(h, Happened::Ended(Outcome::Finished)));
    let ticket = match ended {
        true => crew
            .desk()
            .store()
            .session_tickets(view.id)
            .await
            .inspect_err(|e| tracing::debug!(session = %view.id, error = %format!("{e:#}"), "a session's tickets weren't read for its turn's notice"))
            .ok()
            .and_then(|t| t.first().map(ticket_words)),
        false => None,
    };
    Standing {
        oversees,
        runs: charge.is_some_and(|c| c.live() && c.boss == agent),
        persons: crew.person_has_questions(view, agent),
        decides,
        ticket,
    }
}

/// A line message's place toward a boss, as the hub reads it now.
#[derive(Debug, Clone, Default)]
struct LineStanding {
    /// The boss's scope sees the row.
    seen: bool,
    /// The boss runs the session it went to.
    runs_recipient: bool,
    /// The person has been in the session it came from lately.
    persons: bool,
}

fn line_standing(crew: &CrewHub, m: &LineMessage, agent: &str, o: &Oversight) -> LineStanding {
    LineStanding {
        seen: crew
            .desk()
            .seen_by(&o.scope)
            .sees_row(m.group.as_deref(), m.at),
        runs_recipient: m.to_session().is_some_and(|s| crew.runs(s, agent)),
        persons: m
            .from_session()
            .and_then(|s| crew.desk().view(s).ok())
            .is_some_and(|v| crew.person_has_questions(&v, agent)),
    }
}

fn ticket_words(t: &Ticket) -> String {
    let key = t
        .external
        .as_ref()
        .map_or_else(|| format!("#{}", t.number), |e| e.key.clone());
    format!("{key} “{}”", t.title)
}

fn about_session(id: Uuid) -> String {
    format!("session:{id}")
}

/// A session as a boss reads it named.
fn named(view: &SessionView) -> String {
    format!("“{}” (session {})", view.label(), view.id)
}

/// What a session's words are fenced as coming from.
fn from_session(label: &str) -> String {
    format!("session {label}")
}

/// What `change` tells a boss standing toward its session as `standing`
/// says, times read in `tz`.
fn session_drafts(change: &SessionChange, standing: &Standing, tz: Tz) -> Vec<Draft> {
    let view = &change.session;
    if !standing.oversees {
        return Vec::new();
    }
    change
        .happened
        .iter()
        .filter_map(|happened| {
            let (kind, text) = match happened {
                Happened::Ended(Outcome::Finished) => (
                    NoticeKind::TurnEnd,
                    turn_end(view, change.reply.as_deref(), standing.ticket.as_deref()),
                ),
                Happened::Ended(_) => (NoticeKind::Failed, turn_failed(view, tz)),
                Happened::Asked(q) => (
                    NoticeKind::Asked,
                    asked(view, q, change.reply.as_deref(), standing.persons),
                ),
                Happened::Requested(p) => {
                    let (_, class) = standing.decides.iter().find(|(id, _)| *id == p.id)?;
                    (NoticeKind::Request, request(view, p, *class))
                }
                Happened::Stopped(words) => {
                    (NoticeKind::Failed, format!("{} {words}.", named(view)))
                }
                Happened::PersonSaid(words) if standing.runs => (
                    NoticeKind::PersonElsewhere,
                    format!(
                        "The person wrote into {}, which you run:\n{}",
                        named(view),
                        own(words, "the person")
                    ),
                ),
                Happened::PersonSaid(_) => return None,
            };
            Some(Draft {
                kind,
                about: Some(about_session(view.id)),
                dedupe: format!(
                    "{}:{}:{}",
                    kind.as_str(),
                    view.id,
                    view.updated_at.timestamp_micros()
                ),
                text,
                at: view.updated_at,
            })
        })
        .collect()
}

fn turn_end(view: &SessionView, reply: Option<&str>, ticket: Option<&str>) -> String {
    let mut lines = vec![format!("{} finished its turn.", named(view))];
    let mut facts = vec![format!("folder {}", view.cwd)];
    facts.extend(view.branch.as_ref().map(|b| format!("branch {b}")));
    facts.extend(ticket.map(|t| format!("ticket {t}")));
    lines.push(format!("It works in {}.", facts.join(", ")));
    match view.waiting_on() {
        0 => {}
        1 => lines.push("It still waits on 1 piece of work it started.".into()),
        n => lines.push(format!("It still waits on {n} pieces of work it started.")),
    }
    lines.push(final_reply(view, reply));
    lines.join("\n")
}

/// The reply `view`'s turn ended on, fenced: heard whole, else as Desk
/// kept it; past [`REPLY_MAX`], its end.
fn final_reply(view: &SessionView, reply: Option<&str>) -> String {
    let Some(reply) = reply
        .or(view.last_reply.as_deref())
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return "It ended with no reply Desk heard.".into();
    };
    let length = reply.chars().count();
    let (head, kept) = match length.checked_sub(REPLY_MAX).filter(|cut| *cut > 0) {
        None => ("Its final reply:".to_string(), reply.to_string()),
        Some(cut) => (
            format!(
                "Its final reply, its last {REPLY_MAX} of {length} characters (crew.read gives the rest):"
            ),
            reply.chars().skip(cut).collect(),
        ),
    };
    format!("{head}\n{}", reported(&kept, &from_session(view.label())))
}

fn turn_failed(view: &SessionView, tz: Tz) -> String {
    let why = view.failed.as_deref().unwrap_or("its turn failed");
    let resets = view
        .failure
        .as_ref()
        .and_then(|f| f.limit())
        .and_then(|hit| hit.resets_at)
        .map(|at| {
            format!(
                " It resets {}.",
                at.with_timezone(&tz).format("%a %-d %b %H:%M")
            )
        })
        .unwrap_or_default();
    format!("{} stopped: {why}.{resets}", named(view))
}

fn asked(view: &SessionView, q: &ItemQuestion, reply: Option<&str>, persons: bool) -> String {
    let label = view.label();
    let mut lines = vec![
        format!("{} ended its turn asking:", named(view)),
        reported(&q.text, &from_session(label)),
    ];
    lines.extend(
        q.options
            .as_ref()
            .filter(|o| !o.is_empty())
            .map(|o| reported(&o.join("\n"), &from_session(label)))
            .map(|o| format!("Its options:\n{o}")),
    );
    if reply.is_some_and(|r| r.trim() != q.text.trim()) {
        lines.push(final_reply(view, reply));
    }
    lines.push("It waits on an answer.".into());
    lines.extend(persons.then(|| PERSONS.to_string()));
    lines.join("\n")
}

fn request(view: &SessionView, p: &PendingApproval, class: Class) -> String {
    let label = view.label();
    let mut lines = vec![
        format!(
            "{} waits on your decision to allow a {} step ({}):",
            named(view),
            class.as_str().replace('_', " "),
            p.tool
        ),
        reported(&p.detail, &from_session(label)),
    ];
    lines.extend(
        p.why
            .as_ref()
            .map(|why| format!("Its engine says: {}", reported(why, &from_session(label)))),
    );
    lines.push(format!(
        "Allow or deny it with crew.decide (request {}).",
        p.id
    ));
    lines.join("\n")
}

/// What line message `m`, as its row now is, tells the boss `agent`.
fn line_draft(m: &LineMessage, agent: &str, standing: &LineStanding) -> Option<Draft> {
    if !standing.seen {
        return None;
    }
    let to_agent = m.to.kind == PartyKind::Manager && m.to.id == agent;
    let from_agent = m.from.kind == PartyKind::Manager && m.from.id == agent;
    let (kind, about, dedupe, text) = match (m.kind, m.from.kind) {
        (LineKind::Ask, PartyKind::Session) if to_agent && m.asked == Some(Asked::Open) => (
            NoticeKind::Asked,
            m.from_session(),
            format!("asked:{}", m.id),
            line_asked(m, standing.persons),
        ),
        (_, PartyKind::Manager) if from_agent && undelivered(m.delivery) => (
            NoticeKind::Delivery,
            m.to_session(),
            format!("delivery:{}:{}", m.id, m.delivery.as_str()),
            delivery(m),
        ),
        (LineKind::Tell | LineKind::Answer, PartyKind::You) if standing.runs_recipient => (
            NoticeKind::PersonElsewhere,
            m.to_session(),
            format!("person:{}", m.id),
            person_on_line(m),
        ),
        _ => return None,
    };
    Some(Draft {
        kind,
        about: about.map(about_session),
        dedupe,
        text,
        at: m.updated_at,
    })
}

/// Whether a message's delivery says it never went in, and never will.
fn undelivered(d: Delivery) -> bool {
    matches!(
        d,
        Delivery::Unreceived | Delivery::Refused | Delivery::Withdrawn
    )
}

fn line_asked(m: &LineMessage, persons: bool) -> String {
    let from = from_session(&m.from.name);
    let mut lines = vec![
        format!("“{}” asks you on its line (message {}):", m.from.name, m.id),
        reported(&m.text, &from),
    ];
    lines.extend(m.details.as_ref().map(|d| reported(d, &from)));
    lines.extend(m.chose.as_ref().map(|c| {
        format!(
            "If no answer comes in time, it goes ahead with: {}",
            reported(c, &from)
        )
    }));
    lines.extend(persons.then(|| PERSONS.to_string()));
    lines.join("\n")
}

fn delivery(m: &LineMessage) -> String {
    let why = match m.delivery {
        Delivery::Unreceived => {
            "it never showed there, though Desk tried twice; it isn't put in again"
        }
        Delivery::Refused => "it has gone",
        _ => {
            "it was withdrawn before it went in: the person runs it now, or took your message back"
        }
    };
    format!(
        "Your message to “{}” (message {}) was not delivered: {why}. It said:\n{}",
        m.to.name,
        m.id,
        own(&m.text, "you")
    )
}

fn person_on_line(m: &LineMessage) -> String {
    let did = match m.kind {
        LineKind::Answer => "answered the question of",
        _ => "wrote to",
    };
    format!(
        "The person {did} “{}”, which you run, from Desk:\n{}",
        m.to.name,
        own(&m.text, "the person")
    )
}

/// What charge `c`, as its row now is, tells the boss `agent`: that the
/// person took back `label`, a session it ran.
fn charge_draft(c: &Charge, agent: &str, label: &str) -> Option<Draft> {
    let at = c
        .released_at
        .filter(|_| c.taken_back() && c.boss == agent)?;
    Some(Draft {
        kind: NoticeKind::PersonElsewhere,
        about: Some(about_session(c.session)),
        dedupe: format!("taken_back:{}:{}", c.session, at.timestamp_micros()),
        text: left_alone(&format!("“{label}” (session {})", c.session)),
        at,
    })
}

#[cfg(test)]
mod tests;
