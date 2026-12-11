//! `quiet` notices (DW-868 §4.1): a session a conversation boss runs that
//! shows no activity mid-turn for its quiet minutes, and a ticket in Doing
//! on a board it sees whose session hasn't run for as long. Each is told
//! once per silence: its key carries when the session last moved.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::board::{Board, TicketState};
use workforce_desk::model::{SessionState, SessionView};
use workforce_desk::sight::lasted;
use workforce_desk::{TicketQuery, TicketView};

use super::{about_session, from_session, named, named_as, quoted, ticket_of, Draft, Listener};
use crate::boss::store::NoticeKind;
use crate::desk_crew::CrewHub;

/// The tickets in Doing, board by board, read once a sweep for every boss.
pub(super) type Doing = Vec<(Board, Vec<TicketView>)>;

/// What the boss `agent`, overseeing as `o`, is told has gone quiet now,
/// of its sessions and of the tickets in `doing`.
pub(super) fn drafts(crew: &CrewHub, agent: &str, o: &Oversight, doing: &Doing) -> Vec<Draft> {
    if o.wake.quiet_minutes == 0 {
        return Vec::new();
    }
    let quiet = crew.minutes(o.wake.quiet_minutes);
    let now = Utc::now();
    let tz = crew.desk().timezone();
    crew.desk()
        .list()
        .iter()
        .filter(|v| crew.runs(v.id, agent) && gone_quiet(v, now, quiet))
        .map(|v| {
            let glance = crew.desk().glance(v);
            let seen = glance.as_of.map(|_| glance.line(tz, now));
            quiet_session(v, seen.as_deref(), now)
        })
        .chain(orphaned(crew, o, doing, now, quiet))
        .collect()
}

/// The tickets in Doing on every board, when a boss of `listeners` is
/// told of quiet: none read otherwise.
pub(super) async fn doing(crew: &CrewHub, listeners: &[Listener]) -> Doing {
    if listeners
        .iter()
        .all(|l| l.oversight.wake.quiet_minutes == 0)
    {
        return Vec::new();
    }
    let boards = match crew.desk().boards().await {
        Ok(boards) => boards,
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "the boards couldn't be read for tickets left with no session"
            );
            return Vec::new();
        }
    };
    let query = TicketQuery {
        state: Some(TicketState::Doing),
        ..TicketQuery::default()
    };
    let mut doing = Vec::new();
    for b in boards {
        match crew.desk().tickets(b.id, &query).await {
            Ok(tickets) => doing.push((b, tickets)),
            Err(e) => tracing::warn!(
                board = %b.id,
                error = format!("{e:#}"),
                "a board couldn't be read for tickets left with no session"
            ),
        }
    }
    doing
}

/// Whether `view` is mid-turn, waiting on nothing it started, and has shown
/// no activity for `quiet` by `now`.
pub(super) fn gone_quiet(view: &SessionView, now: DateTime<Utc>, quiet: chrono::Duration) -> bool {
    view.live
        && matches!(view.state, SessionState::Starting | SessionState::Working)
        && view.waiting_on() == 0
        && now - view.updated_at >= quiet
}

/// The tickets of `doing` on the boards `o`'s scope sees whose session
/// hasn't run for `quiet` by `now`.
fn orphaned<'a>(
    crew: &'a CrewHub,
    o: &Oversight,
    doing: &'a Doing,
    now: DateTime<Utc>,
    quiet: chrono::Duration,
) -> impl Iterator<Item = Draft> + 'a {
    let seen = crew.desk().seen_by(&o.scope);
    doing
        .iter()
        .filter(move |(b, _)| seen.sees(b.group.as_deref()))
        .flat_map(|(_, tickets)| tickets)
        .filter_map(move |t| {
            let session = t
                .ticket
                .session()
                .filter(|_| t.ticket.state == TicketState::Doing && !t.snoozed)
                .filter(|s| !crew.session_runs(&s.to_string()))?;
            let view = crew.desk().view(session).ok();
            let label = view.as_ref().map(SessionView::label);
            let since = view
                .as_ref()
                .map_or(t.ticket.state_at, |v| v.updated_at.max(t.ticket.state_at));
            (now - since >= quiet).then(|| orphan(t, session, label, since, now))
        })
}

/// The notice of `view`, quiet mid-turn at `now`, with what Desk sees in it
/// (`seen`) when it reads that.
pub(super) fn quiet_session(view: &SessionView, seen: Option<&str>, now: DateTime<Utc>) -> Draft {
    let from = from_session(view.label());
    let mut lines = vec![format!(
        "{} has shown no activity for {} mid-turn.",
        named(view),
        lasted(now - view.updated_at)
    )];
    lines.extend(
        view.current_tool
            .as_deref()
            .map(|t| format!("Its last step:\n{}", quoted(t, &from))),
    );
    lines.extend(seen.map(|s| format!("What Desk sees in it now:\n{}", quoted(s, &from))));
    lines.push("Read it with crew.read, then nudge, interrupt or restart it.".into());
    Draft {
        kind: NoticeKind::Quiet,
        about: Some(about_session(view.id)),
        dedupe: format!("quiet:{}:{}", view.id, view.updated_at.timestamp_micros()),
        text: lines.join("\n"),
        at: now,
    }
}

/// The notice of ticket `t`, in Doing with its session `session` (labelled
/// `label`, while Desk has it) not run since `since`, at `now`.
pub(super) fn orphan(
    t: &TicketView,
    session: Uuid,
    label: Option<&str>,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Draft {
    let (own, title) = ticket_of(&t.ticket);
    let key = t.key.clone().unwrap_or(own);
    let was = label.map_or_else(|| format!("session {session}"), |l| named_as(l, session));
    Draft {
        kind: NoticeKind::Quiet,
        about: Some(format!("ticket:{key}")),
        dedupe: format!(
            "orphan:{}:{session}:{}",
            t.ticket.id,
            since.timestamp_micros()
        ),
        text: format!(
            "Ticket {key} is in Doing, but its session {was} hasn't run for {}. Its title:\n{}\n\
             Restart its session with crew.control, start another with crew.start, or move the \
             ticket.",
            lasted(now - since),
            quoted(&title, &format!("ticket {key}"))
        ),
        at: now,
    }
}
