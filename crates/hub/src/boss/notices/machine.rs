//! The notices a machine's sessions make for a boss on this Mac that runs
//! as one conversation (DW-868 §4.1, H10). They come on the relay's takes
//! ([`crate::desk_crew::relayed_work`], [`crate::desk_crew::relayed_decide`])
//! rather than from Desk's own store, so each is keyed by what the machine
//! names it by: a take handed again, by this hub or another replica of it,
//! is the same row.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::crew::{ItemState, Kind};
use workforce_desk::line::LineKind;

use super::{
    delivery, from_session, line_asked, named_as, quoted, request_text, undelivered, Asker, Draft,
    OnLine,
};
use crate::boss::store::{NewNotice, NoticeKind};
use crate::desk_crew::relayed_decide::Asking;
use crate::desk_crew::relayed_work::{Frame, Run, Taken};
use crate::desk_crew::CrewHub;
use crate::serve::AgentService;

/// Where a machine's notices come from ([`NewNotice::source`]).
fn source(machine: &str) -> String {
    format!("machine:{machine}")
}

/// A machine's session as the boss's tools take it: `<machine>/<id>`.
fn on(machine: &str, session: Uuid) -> String {
    format!("{machine}/{session}")
}

fn asker<'a>(machine: &str, session: Uuid, label: &'a str) -> Asker<'a> {
    Asker {
        named: named_as(label, on(machine, session)),
        label,
    }
}

/// A notice drafted from what a machine handed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Heard {
    draft: Draft,
    machine: String,
}

impl Heard {
    fn new(machine: &str, session: Uuid, draft: Draft) -> Self {
        Self {
            draft: Draft {
                about: Some(format!("session:{}", on(machine, session))),
                ..draft
            },
            machine: machine.to_string(),
        }
    }

    pub(crate) fn dedupe(&self) -> &str {
        &self.draft.dedupe
    }

    fn to(&self, conversation: Uuid) -> NewNotice {
        NewNotice {
            source: source(&self.machine),
            ..self.draft.clone().to(conversation)
        }
    }
}

/// What `t`, a take from `machine` made at `now`, tells the boss of the
/// sessions it runs there: what they did, what they ask and tell it on
/// Desk's line, what of its own never went in, and which have gone quiet.
pub(crate) fn taken(machine: &str, t: &Taken, now: DateTime<Utc>) -> Vec<Heard> {
    let run = |s: Uuid| t.sessions.iter().find(|r| r.id == s);
    let events = t.events.iter().filter_map(|e| {
        let r = run(e.subject)?;
        Some(Heard::new(machine, r.id, event(machine, e, r, now)))
    });
    let said = t.asks.iter().chain(&t.reports).filter_map(|l| {
        let r = run(l.session)?;
        let asks = l.said.kind == LineKind::Ask;
        let who = asker(machine, r.id, &r.name);
        let line = OnLine {
            id: l.said.id,
            text: &l.said.text,
            details: None,
            chose: None,
        };
        let (kind, dedupe, text) = match asks {
            true => (
                NoticeKind::Asked,
                format!("asked:{}", l.said.id),
                line_asked(&who, &line, false),
            ),
            false => (
                NoticeKind::TurnEnd,
                format!("told:{}", l.said.id),
                format!(
                    "{} tells you on its line (message {}):\n{}",
                    who.named,
                    l.said.id,
                    quoted(&l.said.text, &from_session(&r.name))
                ),
            ),
        };
        Some(Heard::new(
            machine,
            r.id,
            Draft {
                kind,
                about: None,
                dedupe,
                text,
                at: now,
            },
        ))
    });
    let unsent = t.undelivered.iter().filter_map(|u| {
        let r = run(u.session)?;
        let why = undelivered(u.delivery)?;
        Some(Heard::new(
            machine,
            r.id,
            Draft {
                kind: NoticeKind::Delivery,
                about: None,
                dedupe: format!("delivery:{}:{}", u.said.id, u.delivery.as_str()),
                text: delivery(
                    &format!("{} on {machine}", r.name),
                    u.said.id,
                    &u.said.text,
                    why,
                ),
                at: u.at,
            },
        ))
    });
    let quiet = t.sessions.iter().filter_map(|r| {
        let item = r.item.as_ref().filter(|i| i.state == ItemState::Quiet)?;
        let since = item.since.or(item.last_activity)?;
        let doing = item
            .detail
            .as_deref()
            .or(item.task.as_deref())
            .map(|d| {
                format!(
                    "\nIts last activity:\n{}",
                    quoted(d, &from_session(&r.name))
                )
            })
            .unwrap_or_default();
        Some(Heard::new(
            machine,
            r.id,
            Draft {
                kind: NoticeKind::Quiet,
                about: None,
                dedupe: format!("quiet:{}:{}", on(machine, r.id), since.timestamp_micros()),
                text: format!(
                    "{} has shown no activity mid-turn since {} UTC.{doing}",
                    named_as(&r.name, on(machine, r.id)),
                    since.format("%H:%M"),
                ),
                at: since,
            },
        ))
    });
    events.chain(said).chain(unsent).chain(quiet).collect()
}

/// What event `e` of `r`, a session on `machine`, tells its boss.
fn event(machine: &str, e: &Frame, r: &Run, now: DateTime<Utc>) -> Draft {
    let named = named_as(&r.name, on(machine, r.id));
    let kind = e.kind.as_deref().and_then(Kind::parse);
    let (notice, tag, did) = match kind {
        Some(Kind::Finished) => (NoticeKind::TurnEnd, "turn_end", "finished its turn"),
        Some(Kind::Question | Kind::NeedsYou) => (NoticeKind::Asked, "asked", "asks"),
        Some(Kind::Failed | Kind::Limit) => (NoticeKind::Failed, "failed", "stopped"),
        Some(Kind::Driving) => (
            NoticeKind::PersonElsewhere,
            "person",
            "is being driven by the person",
        ),
        Some(Kind::HandedBack) => (NoticeKind::PersonElsewhere, "person", "is yours again"),
        _ => (NoticeKind::TurnEnd, "event", "did something"),
    };
    let from = from_session(&r.name);
    let mut lines = vec![
        format!("{named} {did}, in folder {} on {machine}.", r.folder),
        format!("{machine} says:\n{}", quoted(&e.line, &from)),
    ];
    if matches!(notice, NoticeKind::TurnEnd | NoticeKind::Asked) {
        lines.push(match r.reply_page.as_deref().or(r.last_reply.as_deref()) {
            Some(reply) => format!(
                "Its reply, as far as {machine} hands it (crew.read reads the rest):\n{}",
                quoted(reply, &from)
            ),
            None => format!("{machine} handed none of its reply: crew.read reads the session."),
        });
    }
    Draft {
        kind: notice,
        about: None,
        dedupe: format!("{tag}:{}:{}", on(machine, r.id), e.id),
        text: lines.join("\n"),
        at: now,
    }
}

/// The notice of request `a` of a session on `machine`, left to its boss
/// there: decided with `crew.decide` on `<machine>/<id>`.
pub(crate) fn asking(machine: &str, a: &Asking) -> Heard {
    Heard::new(
        machine,
        a.session,
        Draft {
            kind: NoticeKind::Request,
            about: None,
            dedupe: format!("request:{}", a.approval),
            text: request_text(
                &asker(machine, a.session, &a.name),
                &a.tool,
                &a.detail,
                a.why.as_deref(),
                &a.class,
                a.approval,
            ),
            at: a.since,
        },
    )
}

/// Records `heard` in the conversation the boss `service`, overseeing as
/// `o`, has with the person whose Desk this is, and wakes it: the dedupe
/// keys of those kept, now or before. None while it has no conversation,
/// or its store can't be written: each is heard again on a later take.
pub(crate) async fn record(
    crew: &CrewHub,
    service: &AgentService,
    o: &Oversight,
    heard: &[Heard],
) -> Vec<String> {
    let Some(bosses) = crew.bosses().filter(|_| !heard.is_empty()) else {
        return Vec::new();
    };
    let Some(key) = crate::boss::conversation::key_of(crew, service, o) else {
        return Vec::new();
    };
    let conversation = match bosses.store.find(&key).await {
        Ok(Some(c)) => c.id,
        Ok(None) => return Vec::new(),
        Err(e) => {
            tracing::warn!(agent = %key.agent, error = %format!("{e:#}"), "a boss's conversation wasn't read: a machine's notices wait for the next take");
            return Vec::new();
        }
    };
    let mut kept = Vec::new();
    let mut woken = false;
    for h in heard {
        match bosses.store.record(&h.to(conversation)).await {
            Ok(recorded) => {
                woken |= recorded.is_some();
                kept.push(h.dedupe().to_string());
            }
            Err(e) => tracing::warn!(
                machine = %h.machine,
                error = %format!("{e:#}"),
                "a machine's notice for its boss couldn't be recorded; the next take hands it again"
            ),
        }
    }
    if woken {
        bosses.bus.kick(conversation).await;
    }
    kept
}

#[cfg(test)]
mod tests;
