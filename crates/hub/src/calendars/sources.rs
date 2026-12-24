//! Reading each kind of calendar: Desk's own from the store, a link's
//! from what it last gave, and Google's from Google through the agent the
//! calendar reads with, as its owner, unattended.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{json, Value};
use workforce_agent::runner::{PendingApprovalCore, CURRENT_USER_ID};
use workforce_agent::tools::Reach;

use super::acts::{self, Asked};
use super::recur::{self, Attendee, Changed, Event, Occurrence, Rule};
use super::when::{When, Window, Zone};
use super::{Calendar, CalendarStore, Kept, Source};
use crate::agent_registry::AgentRegistry;
use crate::approvals::card;
use crate::approvals::place::Place;
use crate::monitor::{GovernedInvoker, ToolCall};

/// Who the reads are recorded as, and what their tools are told they
/// descend from.
pub const ACTOR: &str = "calendars";
/// How long one source has to answer.
pub const READ_FOR: Duration = Duration::from_secs(20);

/// The agents' tools a calendar reads with: this hub's, or a test's.
#[async_trait]
pub trait Tools: Send + Sync {
    /// Runs `tool`, which must only read, with `args` as `owner` in
    /// `agent`, with no one there to ask: the gauntlet an agent's own call
    /// faces.
    async fn read(
        &self,
        agent: &str,
        owner: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, String>;
    /// Runs `tool` with `args` as `owner` in `agent`: only from a call the
    /// person already let go ahead.
    async fn write(
        &self,
        agent: &str,
        owner: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, String>;
    /// Asks `owner` on the approval card for the go-ahead `asked` needs:
    /// the card's batch, as Desk shows it.
    async fn ask(&self, owner: &str, asked: &Asked) -> Result<Value, String>;
}

/// This hub's agents.
pub struct HubTools(pub Arc<AgentRegistry>);

#[async_trait]
impl Tools for HubTools {
    async fn read(
        &self,
        agent: &str,
        owner: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, String> {
        let invoker = self.resolved(agent, owner, tool).await?;
        if invoker.tools().get(tool).and_then(|t| t.reach(&args)) != Some(Reach::Reads) {
            return Err(format!(
                "{tool} doesn't only read, so a calendar can't read with it."
            ));
        }
        let call = invoker.run_resolved(ToolCall {
            owner: Some(owner),
            actor: ACTOR,
            tool,
            input: args,
        });
        tokio::time::timeout(READ_FOR, call)
            .await
            .map_err(|_| format!("{tool} didn't answer in time."))?
            .map_err(|e| e.message().to_string())
    }

    async fn write(
        &self,
        agent: &str,
        owner: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, String> {
        let invoker = self.resolved(agent, owner, tool).await?;
        let found = invoker
            .tools()
            .get(tool)
            .ok_or_else(|| format!("{tool} isn't loaded."))?;
        let run = CURRENT_USER_ID.scope(owner.to_string(), found.execute(args));
        let done = tokio::time::timeout(READ_FOR, run)
            .await
            .map_err(|_| format!("{tool} didn't answer in time."))?
            .map_err(|e| format!("{e:#}"))?;
        match done.success {
            true => Ok(done.output),
            false => Err(done.error.unwrap_or_else(|| format!("{tool} failed."))),
        }
    }

    async fn ask(&self, owner: &str, asked: &Asked) -> Result<Value, String> {
        let unasked = || "Desk couldn't ask you for the go-ahead just now; try again.".to_string();
        let service = self.0.get(&asked.agent).ok_or_else(|| gone(&asked.agent))?;
        let store = service
            .pending_approval_store
            .read()
            .clone()
            .ok_or_else(unasked)?;
        let request = asked.request.to_string();
        let core = PendingApprovalCore {
            request_id: request.clone(),
            agent_id: asked.agent.clone(),
            session_key: format!("{}:{request}", acts::ORIGIN),
            channel_id: String::new(),
            requester_user_id: owner.to_string(),
            tool_name: asked.tool.clone(),
            tool_input: asked.input.clone(),
            reason: asked.reason.clone(),
            allow_self_approval: true,
            approver_user_ids: vec![owner.to_string()],
            ttl: acts::ASK_FOR.to_std().unwrap_or(Duration::from_secs(3600)),
            chat: false,
            origin: Some(acts::ORIGIN.to_string()),
            content_scope: None,
            source: None,
        };
        let kept = |e: eyre::Report| {
            tracing::warn!(target: "calendars", error = %format!("{e:#}"), "a change couldn't be asked");
            unasked()
        };
        store
            .insert_core(&core, None, None, Utc::now() + acts::ASK_FOR)
            .map_err(kept)?;
        let row = store.get(&request).map_err(kept)?.ok_or_else(unasked)?;
        card::ask(&service, &store, &row, Some(owner), Place::Floor).await;
        let row = store.get(&request).map_err(kept)?.ok_or_else(unasked)?;
        let batch = row.batch.ok_or_else(unasked)?;
        Ok(json!({
            "id": batch,
            "since": row.created_at,
            "card": card::message_id(&batch, row.created_at),
        }))
    }
}

impl HubTools {
    async fn resolved(
        &self,
        agent: &str,
        owner: &str,
        tool: &str,
    ) -> Result<GovernedInvoker, String> {
        let service = self.0.get(agent).ok_or_else(|| gone(agent))?;
        if service.suspended(owner).is_some() {
            return Err("You're suspended on this hub, so your calendars can't be reached.".into());
        }
        if !crate::library::refresh::admits(&service, owner) {
            return Err(format!(
                "You may no longer use the agent this calendar reads with ({agent}). Ask Desk to \
                 connect it again."
            ));
        }
        let invoker = GovernedInvoker::for_service(service).from_origin(ACTOR);
        invoker.resolve_for(tool, Some(owner), ACTOR).await?;
        Ok(invoker)
    }
}

pub fn gone(agent: &str) -> String {
    format!(
        "The agent this calendar reads with ({agent}) isn't on this hub any more. Ask Desk to \
         connect it again."
    )
}

/// What a calendar gave a window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Read {
    pub occurrences: Vec<Occurrence>,
    pub cut: bool,
    pub problems: Vec<String>,
}

/// The occurrences `events` of `calendar` give `window`; their ids are
/// iCalendar UIDs when `uids`.
fn expanded(calendar: &Calendar, events: &[Event], window: &Window, uids: bool) -> Read {
    events
        .iter()
        .map(|event| recur::expand(event, window))
        .fold(Read::default(), |mut read, ex| {
            read.cut |= ex.cut;
            read.problems.extend(ex.problem);
            read.occurrences
                .extend(ex.occurrences.iter().map(|(e, key)| {
                    Occurrence::of(calendar.id, e, *key, None, calendar.writable)
                        .with_uid(uids.then(|| super::ics::uid_of(&e.id).to_string()))
                }));
            read
        })
}

/// A Desk calendar's events as series, each with its changed occurrences;
/// every occurrence of a series carries the series' revision, which any
/// change to it moves.
pub fn desk_events(kept: Vec<Kept>) -> Vec<Event> {
    let (masters, changes): (Vec<Kept>, Vec<Kept>) =
        kept.into_iter().partition(|k| k.series.is_none());
    masters
        .into_iter()
        .map(|m| {
            let event = |k: &Kept| Event {
                id: m.id.to_string(),
                title: k.title.clone(),
                notes: k.notes.clone(),
                location: k.location.clone(),
                link: None,
                when: k.when,
                busy: k.busy,
                rule: None,
                changed: Vec::new(),
                attendees: Vec::new(),
                revision: Some(m.revision),
            };
            Event {
                rule: m.rrule.as_ref().map(|line| Rule {
                    lines: vec![line.clone()],
                    extra: Vec::new(),
                    skipped: m.skipped.clone(),
                }),
                changed: changes
                    .iter()
                    .filter(|c| c.series == Some(m.id))
                    .filter_map(|c| {
                        c.occurrence.map(|key| Changed {
                            key,
                            event: Some(Box::new(event(c))),
                        })
                    })
                    .collect(),
                ..event(&m)
            }
        })
        .collect()
}

/// What `calendar` shows in `window`.
pub async fn read(
    store: &dyn CalendarStore,
    tools: &dyn Tools,
    calendar: &Calendar,
    window: &Window,
) -> Result<Read, String> {
    match &calendar.source {
        Source::Desk => {
            let kept = store
                .events(&[calendar.id], window.from, window.to)
                .await
                .map_err(|e| unread(&e))?;
            Ok(expanded(calendar, &desk_events(kept), window, false))
        }
        Source::Ics { .. } | Source::Caldav { .. } => {
            let snapshot = store
                .snapshots(&[calendar.id])
                .await
                .map_err(|e| unread(&e))?
                .into_iter()
                .next();
            match snapshot {
                None => Ok(Read::default()),
                Some(s) => match (s.events, s.error) {
                    (None, Some(error)) => Err(error),
                    (events, error) => Ok(Read {
                        problems: error
                            .map(|e| match s.failures {
                                0 => e,
                                _ => format!(
                                    "{e} Showing what it had{}.",
                                    s.fetched_at.map_or_else(String::new, |at| format!(
                                        " at {}",
                                        at.with_timezone(&window.zone.0).format("%d %b %H:%M")
                                    ))
                                ),
                            })
                            .into_iter()
                            .collect(),
                        ..expanded(calendar, &events.unwrap_or_default(), window, true)
                    }),
                },
            }
        }
        Source::Mac { .. } => {
            let ids = [calendar.id];
            let (mirrored, synced) = futures::try_join!(
                store.mirrored(&ids, window.from, window.to),
                store.synced(&ids)
            )
            .map_err(|e| unread(&e))?;
            Ok(Read {
                occurrences: mirrored
                    .into_iter()
                    .filter(|(_, m)| m.event.when.overlaps(window))
                    .map(|(_, m)| {
                        Occurrence::of(calendar.id, &m.event, m.occurrence, None, calendar.writable)
                            .with_uid(m.uid)
                    })
                    .collect(),
                cut: false,
                problems: super::mac::stale(synced.first(), Utc::now(), window.zone)
                    .into_iter()
                    .collect(),
            })
        }
        Source::Google {
            account,
            calendar: remote,
        } => {
            let answer = tools
                .read(
                    &calendar.agent,
                    &calendar.owner,
                    "google.calendar.events",
                    json!({
                        "workspace": account,
                        "calendar_id": remote,
                        "time_min": window.from.to_rfc3339(),
                        "time_max": window.to.to_rfc3339(),
                        "single_events": true,
                        "order_by": "startTime",
                        "max_results": 2500,
                    }),
                )
                .await
                .map_err(|e| format!("Google said: {e}"))?;
            Ok(google_read(calendar, &answer, window))
        }
    }
}

/// The event `id` of the Google calendar `calendar`, as Google has it now.
pub async fn google_event(
    tools: &dyn Tools,
    calendar: &Calendar,
    id: &str,
) -> Result<Value, String> {
    let Source::Google {
        account,
        calendar: remote,
    } = &calendar.source
    else {
        return Err(format!("\"{}\" isn't a Google calendar.", calendar.name));
    };
    tools
        .read(
            &calendar.agent,
            &calendar.owner,
            "google.calendar.event_get",
            json!({ "workspace": account, "calendar_id": remote, "event_id": id }),
        )
        .await
        .map_err(|e| format!("Google said: {e}"))
}

pub fn unread(e: &eyre::Report) -> String {
    tracing::warn!(target: "calendars", error = %format!("{e:#}"), "calendars couldn't be read");
    "Your calendars couldn't be read just now; try again in a moment.".into()
}

/// When a Google event (`start` and `end`) happens.
pub(crate) fn google_when(item: &Value) -> Option<When> {
    let (start, end) = (item.get("start")?, item.get("end")?);
    let date = |v: &Value| {
        v.get("date")
            .and_then(Value::as_str)
            .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
    };
    let at = |v: &Value| {
        v.get("dateTime")
            .and_then(Value::as_str)
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
    };
    match (date(start), date(end)) {
        (Some(date), until) => Some(When::AllDay {
            date,
            until: until
                .filter(|u| *u > date)
                .unwrap_or(date + chrono::Duration::days(1)),
        }),
        _ => {
            let (s, e) = (at(start)?, at(end)?);
            Some(When::Timed {
                start: s,
                end: e.max(s + chrono::Duration::minutes(1)),
                zone: start
                    .get("timeZone")
                    .and_then(Value::as_str)
                    .and_then(|z| z.parse::<Zone>().ok()),
            })
        }
    }
}

fn text(item: &Value, key: &str) -> String {
    item.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// What Google's `events.list` answer shows of `calendar`.
pub fn google_read(calendar: &Calendar, answer: &Value, window: &Window) -> Read {
    let items = answer
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let occurrences = items
        .iter()
        .filter(|item| text(item, "status") != "cancelled")
        .filter_map(|item| {
            let when = google_when(item)?;
            let attendees: Vec<Attendee> = item
                .get("attendees")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|a| {
                            Some(Attendee {
                                email: a.get("email")?.as_str()?.to_string(),
                                name: a
                                    .get("displayName")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                response: a
                                    .get("responseStatus")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let declined = item
                .get("attendees")
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    list.iter().any(|a| {
                        a.get("self") == Some(&Value::Bool(true))
                            && a.get("responseStatus").and_then(Value::as_str) == Some("declined")
                    })
                });
            let event = Event {
                id: text(item, "id"),
                title: Some(text(item, "summary"))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "Busy".into()),
                notes: text(item, "description"),
                location: text(item, "location"),
                link: item
                    .get("htmlLink")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                when,
                busy: text(item, "transparency") != "transparent" && !declined,
                rule: None,
                changed: Vec::new(),
                attendees,
                revision: None,
            };
            let series = item.get("recurringEventId").and_then(Value::as_str);
            let key = item
                .get("originalStartTime")
                .and_then(|o| google_when(&json!({ "start": o, "end": o })))
                .map(When::key);
            Some(
                Occurrence::of(
                    calendar.id,
                    &event,
                    series.and(key),
                    series,
                    calendar.writable,
                )
                .with_uid(
                    item.get("iCalUID")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                )
                .with_organizer(
                    item.get("organizer")
                        .and_then(|o| o.get("email"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                ),
            )
        })
        .filter(|o| o.when.overlaps(window))
        .collect();
    Read {
        occurrences,
        cut: answer.get("nextPageToken").is_some(),
        problems: Vec::new(),
    }
}
