//! The notices a machine's sessions make for a boss on this Mac that runs
//! as one conversation (DW-868 §4.1, H10). They come on the relay's takes
//! ([`crate::desk_crew::relayed_work`], [`crate::desk_crew::relayed_decide`])
//! rather than from Desk's own store, so each is keyed by what the machine
//! names it by: a take handed again, by this hub or another replica of it,
//! is the same row.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::computer::boss::Class;
use workforce_desk::crew::{clip, ItemState, Kind};
use workforce_desk::line::LineKind;

use super::{
    delivery, from_session, line_asked, named_as, quoted, request_text, undelivered, Asker, Draft,
    OnLine, PERSONS,
};
use crate::boss::store::{NewNotice, NoticeKind};
use crate::desk_crew::left::Left;
use crate::desk_crew::relayed_decide::Asking;
use crate::desk_crew::relayed_work::{Frame, Run, Taken};
use crate::desk_crew::CrewHub;
use crate::serve::AgentService;

/// Where a machine's notices come from ([`NewNotice::source`]).
fn source(machine: &str) -> String {
    format!("machine:{machine}")
}

/// How long a machine's word that a session runs there holds without a
/// take: through a Mac's sleep or Desk's link dropped, a session left
/// running there is still running, until a take says otherwise.
const MACHINE_HOLDS: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Stamps the sessions `t`, `agent`'s take under the grant `k` (machine,
/// group), says run there, so every replica's sweep knows them running
/// ([`super::quiet`]): each take as all its grant runs, never another's.
pub(crate) async fn seen(crew: &CrewHub, agent: &str, k: &(String, String), t: &Taken) {
    let Some(bosses) = crew.bosses() else {
        return;
    };
    let (machine, group) = k;
    let sessions: Vec<Uuid> = t.sessions.iter().map(|s| s.id).collect();
    let holder = format!("{}:{group}:{agent}", source(machine));
    if let Err(e) = bosses
        .store
        .seen_running(&sessions, &holder, MACHINE_HOLDS)
        .await
    {
        tracing::warn!(machine, error = %format!("{e:#}"), "a machine's running sessions weren't stamped");
    }
}

/// The most of a name a machine gives that a notice repeats.
const NAME_MAX: usize = 200;

/// `text`, a name a machine gives (a session's, its folder, a tool), as a
/// notice repeats it: one line, capped.
fn word(text: &str) -> String {
    clip(&text.lines().collect::<Vec<_>>().join(" "), NAME_MAX)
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
/// Desk's line, the requests it may answer (but one its decision call left,
/// told as [`left`] with why), what of its own never went in, and which have gone quiet.
pub(crate) fn taken(machine: &str, t: &Taken, now: DateTime<Utc>) -> Vec<Heard> {
    let run = |s: Uuid| t.sessions.iter().find(|r| r.id == s);
    let events = t.events.iter().filter_map(|e| {
        let r = run(e.subject)?;
        Some(Heard::new(machine, r.id, event(machine, e, r, now)))
    });
    let said = t.asks.iter().chain(&t.reports).filter_map(|l| {
        let r = run(l.session)?;
        let asks = l.said.kind == LineKind::Ask;
        let name = word(&r.name);
        let who = asker(machine, r.id, &name);
        let line = OnLine {
            id: l.said.id,
            text: &l.said.text,
            details: None,
            chose: None,
            words: true,
        };
        let (kind, dedupe, text) = match asks {
            true => (
                NoticeKind::Asked,
                format!("asked:{}", l.said.id),
                line_asked(&who, &line, r.persons),
            ),
            false => (
                NoticeKind::TurnEnd,
                format!("told:{}", l.said.id),
                format!(
                    "{} tells you on its line (message {}):\n{}",
                    who.named,
                    l.said.id,
                    quoted(&l.said.text, &from_session(&name))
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
                digest: None,
            },
        ))
    });
    // The same row as [`asking`]'s, whichever is heard first.
    let requests = t.requests.iter().filter_map(|q| {
        if q.kind.as_deref() == Some(crate::desk_crew::relayed_work::LEFT) {
            return None;
        }
        let r = run(q.subject)?;
        let name = word(&r.name);
        Some(Heard::new(
            machine,
            r.id,
            Draft {
                kind: NoticeKind::Request,
                about: None,
                dedupe: format!("request:{}", q.id),
                text: format!(
                    "{} waits on your decision:\n{}\nAllow or deny it with crew.decide (request {}).",
                    asker(machine, r.id, &name).named,
                    quoted(&q.line, &from_session(&name)),
                    word(&q.id)
                ),
                at: now,
                digest: None,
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
                    &format!("{} on {machine}", word(&r.name)),
                    u.said.id,
                    &u.said.text,
                    why,
                    true,
                ),
                at: u.at,
                digest: None,
            },
        ))
    });
    let quiet = t.sessions.iter().filter_map(|r| {
        let item = r.item.as_ref().filter(|i| i.state == ItemState::Quiet)?;
        let since = item.since.or(item.last_activity)?;
        let name = word(&r.name);
        let doing = item
            .detail
            .as_deref()
            .or(item.task.as_deref())
            .map(|d| format!("\nIts last activity:\n{}", quoted(d, &from_session(&name))))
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
                    named_as(&name, on(machine, r.id)),
                    since.format("%H:%M"),
                ),
                at: since,
                digest: None,
            },
        ))
    });
    events
        .chain(said)
        .chain(requests)
        .chain(unsent)
        .chain(quiet)
        .collect()
}

/// What event `e` of `r`, a session on `machine`, tells its boss.
fn event(machine: &str, e: &Frame, r: &Run, now: DateTime<Utc>) -> Draft {
    let name = word(&r.name);
    let named = named_as(&name, on(machine, r.id));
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
    let from = from_session(&name);
    let mut lines = vec![
        format!("{named} {did}, in folder {} on {machine}.", word(&r.folder)),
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
    if notice == NoticeKind::Asked && r.persons {
        lines.push(PERSONS.into());
    }
    Draft {
        kind: notice,
        about: None,
        dedupe: format!("{tag}:{}:{}", on(machine, r.id), e.id),
        text: lines.join("\n"),
        at: now,
        digest: None,
    }
}

/// The notice of request `a` of a session on `machine`, left to its boss
/// there: decided with `crew.decide` on `<machine>/<id>`.
pub(crate) fn asking(machine: &str, a: &Asking) -> Heard {
    let name = word(&a.name);
    Heard::new(
        machine,
        a.session,
        Draft {
            kind: NoticeKind::Request,
            about: None,
            dedupe: format!("request:{}", a.approval),
            text: request_text(
                &asker(machine, a.session, &name),
                &word(&a.tool),
                &a.detail,
                a.why.as_deref(),
                Class::parse(&a.class).unwrap_or(Class::Other).as_str(),
                a.approval,
            ),
            at: a.since,
            digest: None,
        },
    )
}

/// The notice of note `id`, `left` of a request by its boss's decision call
/// on a machine: why no call decides it, or decides it slowly, and what the
/// boss can still do. None for what is about no request.
pub(crate) fn left(machine: &str, id: Uuid, left: &Left, now: DateTime<Utc>) -> Option<Heard> {
    let of = left.of()?;
    let (session, ask, why, then) = match left {
        Left::Waits {
            session, ask, why, ..
        } if of.terminal => (
            session,
            Some(ask),
            Some(why),
            format!(
                "It still waits, and no answer from Desk reaches it. To decide it still, {}.",
                crate::desk_crew::left::CLEARS_IT
            ),
        ),
        Left::Waits {
            session, ask, why, ..
        } => (
            session,
            Some(ask),
            Some(why),
            format!(
                "It waits, and no decision call is deciding it now: it was left to the person. If \
                 the person's directives let you allow it, do so with crew.decide (request {}): \
                 its checks, a hold and the jobs your sessions hold are looked at again, and you \
                 are told if one of them refuses it. Desk holds it for an hour unless set \
                 otherwise; then only its session's terminal can answer it.",
                of.approval
            ),
        ),
        Left::Slow {
            session,
            ask,
            why,
            given_up: false,
            ..
        } => (
            session,
            Some(ask),
            Some(why),
            format!(
                "It still waits: you can decide it yourself now with crew.decide (request {}).",
                of.approval
            ),
        ),
        Left::Slow {
            session, ask, why, ..
        } => (
            session,
            Some(ask),
            Some(why),
            "It was turned down for now, not on its merits, and its session goes on without it."
                .to_string(),
        ),
        Left::YoursAgain { session, .. } => (
            session,
            None,
            None,
            format!(
                "Act fully lapsed for you there before what you decided was done, so it wasn't: the \
                 request still waits, and was left to the person. Once Act fully is in force again \
                 you can decide it with crew.decide (request {}).",
                of.approval
            ),
        ),
        _ => return None,
    };
    let name = word(session);
    let from = from_session(&name);
    let mut lines = vec![format!(
        "{} asked for this, and your decision call for it didn't settle it:",
        asker(machine, of.session, &name).named
    )];
    lines.extend(ask.map(|ask| quoted(ask, &from)));
    lines.extend(why.map(|why| format!("What was said of it:\n{}", quoted(why, &from))));
    lines.extend(
        of.failed
            .as_deref()
            .map(|f| format!("Why the call failed:\n{}", quoted(f, &from))),
    );
    lines.push(then);
    Some(Heard::new(
        machine,
        of.session,
        Draft {
            kind: NoticeKind::Request,
            about: None,
            dedupe: format!("left:{id}"),
            text: lines.join("\n"),
            at: now,
            digest: None,
        },
    ))
}

/// Records `heard` in the conversation the boss `service`, overseeing as
/// `o`, has with the person whose Desk this is, and wakes it: the dedupe
/// keys of those kept, now or before, none while it has no conversation.
/// An error when one of them couldn't be: it is heard again from a later
/// take.
pub(crate) async fn record(
    crew: &CrewHub,
    service: &AgentService,
    o: &Oversight,
    heard: &[Heard],
) -> eyre::Result<Vec<String>> {
    let Some(bosses) = crew.bosses().filter(|_| !heard.is_empty()) else {
        return Ok(Vec::new());
    };
    let Some(conversation) = super::conversation_of(bosses.store.as_ref(), crew, service, o)
        .await?
        .map(|c| c.id)
    else {
        return Ok(Vec::new());
    };
    let mut kept = Vec::new();
    let mut failed = None;
    let mut woken = std::collections::BTreeSet::new();
    for h in heard {
        let notice = crate::boss::channels::routed(bosses.store.as_ref(), h.to(conversation)).await;
        match bosses.store.record(&notice).await {
            Ok(recorded) => {
                if recorded.is_some() {
                    woken.insert(notice.conversation);
                }
                kept.push(h.dedupe().to_string());
            }
            Err(e) => failed = Some(e),
        }
    }
    for conversation in woken {
        bosses.bus.kick(conversation).await;
    }
    failed.map_or(Ok(kept), Err)
}

#[cfg(test)]
mod tests;
