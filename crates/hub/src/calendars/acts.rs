//! Changes the person makes on the screen: making, moving, resizing and
//! removing events. A Desk calendar's change is made at once; any other
//! calendar's is asked of the person on the approval card first, and made
//! by the replica that wins their go-ahead. Every change made can be taken
//! back for a while: a Desk calendar's at once, another's by asking again.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::ops::{self, broken, Done, Edit, Fields, Parts, Refusal, Removal, Scope};
use super::sources::{google_event, google_when, unread};
use super::tools::{held_fields, CalendarTool, Op, DESK_INVITES};
use super::{changed, Calendar, CalendarStore, Kept, Refused, Source, Write};
use crate::approvals::{ApprovalOutcome, PendingApproval};

/// How long a change can be taken back.
pub const UNDO_FOR: TimeDelta = TimeDelta::minutes(10);
/// How long the person is asked before the change lapses.
pub const ASK_FOR: TimeDelta = TimeDelta::hours(1);
/// How long a change is remembered.
pub const KEPT_FOR: TimeDelta = TimeDelta::days(1);
/// What marks the approvals these changes ask, so that deciding one makes
/// the change instead of resuming an agent's turn.
pub const ORIGIN: &str = "calendars.act";

const DENIED: &str = "You said no, so it wasn't changed.";
const LAPSED: &str = "Nobody gave the go-ahead in time, so it wasn't changed.";
const STOPPED: &str = "The hub stopped before it finished, so it may not have been made. \
     Look at the calendar, and try it again if it isn't there.";
const GONE: &str = "That calendar isn't in Desk any more, so it wasn't changed.";
const TOO_LATE: &str = "There's nothing to take back: it's more than ten minutes since it was \
     made, or it was taken back already.";
const CHANGED_SINCE: &str = "It changed meanwhile, so it can't be taken back.";
const REPEATS_STAY: &str = "Done. Google can't bring back what was removed of a repeating \
     event, so this can't be taken back.";

/// One change made on the screen, to the calendar it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Act {
    Create {
        calendar: Uuid,
        #[serde(flatten)]
        fields: Fields,
        /// Who a Google calendar invites.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        invite: Vec<String>,
        /// Made a hold: busy, titled as one, with no guests.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        hold: bool,
    },
    Update {
        calendar: Uuid,
        event: String,
        /// The series a Google occurrence is of, for a change to all of it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        series: Option<String>,
        #[serde(flatten)]
        edit: Edit,
    },
    Delete {
        calendar: Uuid,
        event: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        series: Option<String>,
        #[serde(flatten)]
        removal: Removal,
    },
}

impl Act {
    pub const fn calendar(&self) -> Uuid {
        match self {
            Self::Create { calendar, .. }
            | Self::Update { calendar, .. }
            | Self::Delete { calendar, .. } => *calendar,
        }
    }

    const fn op(&self) -> Op {
        match self {
            Self::Create { .. } => Op::Create,
            Self::Update { .. } => Op::Update,
            Self::Delete { .. } => Op::Delete,
        }
    }

    /// As it is made: a hold's fields made a hold's.
    fn made(self) -> Done<Self> {
        match self {
            Self::Create {
                calendar,
                fields,
                invite,
                hold,
            } => {
                let invite = ops::addresses(&invite)?;
                Ok(Self::Create {
                    calendar,
                    fields: held_fields(fields, hold, &invite).map_err(Refusal::Invalid)?,
                    invite,
                    hold: false,
                })
            }
            other => Ok(other),
        }
    }

    /// The `calendar.*` call that makes it on `calendar`.
    fn call(&self, calendar: &Calendar) -> Value {
        let (mut input, event, series) = match self {
            Self::Create { fields, invite, .. } => {
                let mut input = json!(fields);
                if !invite.is_empty() {
                    input["invite"] = json!(invite);
                }
                (input, None, None)
            }
            Self::Update {
                event,
                series,
                edit,
                ..
            } => (json!(edit), Some(event), series.as_ref()),
            Self::Delete {
                event,
                series,
                removal,
                ..
            } => (json!(removal), Some(event), series.as_ref()),
        };
        input["calendar"] = json!(ops::reference(calendar));
        if let Some(event) = event {
            input["event"] = json!(event);
        }
        if let Some(series) = series {
            input["series"] = json!(series);
        }
        input
    }

    /// The Google event it changes as it is now: the series for a change
    /// to all of one, else the event it names.
    fn google_target(&self) -> Option<&str> {
        match self {
            Self::Create { .. } => None,
            Self::Update {
                event,
                series,
                edit,
                ..
            } => Some(match (edit.scope, series) {
                (Scope::All, Some(series)) => series.as_str(),
                _ => event.as_str(),
            }),
            Self::Delete {
                event,
                series,
                removal,
                ..
            } => Some(match (removal.scope, series) {
                (Scope::All, Some(series)) => series.as_str(),
                _ => event.as_str(),
            }),
        }
    }
}

/// What takes a change back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Inverse {
    /// Writes to the Desk calendar, made at once.
    Desk(Vec<Write>),
    /// Another change, asked of the person as the first one was, while
    /// the Google event it takes back is still as the change left it
    /// (`updated`, Google's stamp).
    Ask {
        act: Box<Act>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated: Option<String>,
    },
}

/// Where a change stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Asking,
    Done,
    Refused,
    Failed,
    Undone,
}

impl State {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Asking => "asking",
            Self::Done => "done",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::Undone => "undone",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Asking,
            Self::Done,
            Self::Refused,
            Self::Failed,
            Self::Undone,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
    }
}

/// A change as kept: what was asked, where it stands, and what takes it
/// back once it is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acted {
    pub id: Uuid,
    pub act: Act,
    pub state: State,
    pub inverse: Option<Inverse>,
    pub said: Option<String>,
    pub at: DateTime<Utc>,
    pub done_at: Option<DateTime<Utc>>,
}

impl Acted {
    pub const fn calendar(&self) -> Uuid {
        self.act.calendar()
    }

    /// Until when it can be taken back, if it can.
    pub fn undo_until(&self) -> Option<DateTime<Utc>> {
        self.done_at
            .filter(|_| self.state == State::Done && self.inverse.is_some())
            .map(|at| at + UNDO_FOR)
    }

    /// As Desk reads it at `now`.
    pub fn shown(&self, now: DateTime<Utc>) -> Value {
        json!({
            "id": self.id,
            "state": self.state,
            "said": self.said,
            "undo_until": self.undo_until().filter(|until| *until > now),
        })
    }
}

/// How a change asked of the person ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Done {
        inverse: Option<Box<Inverse>>,
        said: Option<String>,
    },
    Refused(String),
    Failed(String),
}

impl Ended {
    pub const fn state(&self) -> State {
        match self {
            Self::Done { .. } => State::Done,
            Self::Refused(_) => State::Refused,
            Self::Failed(_) => State::Failed,
        }
    }

    pub fn said(&self) -> Option<&str> {
        match self {
            Self::Done { said, .. } => said.as_deref(),
            Self::Refused(said) | Self::Failed(said) => Some(said),
        }
    }

    pub fn inverse(&self) -> Option<&Inverse> {
        match self {
            Self::Done { inverse, .. } => inverse.as_deref(),
            Self::Refused(_) | Self::Failed(_) => None,
        }
    }
}

/// A change to ask the person's go-ahead for: the approval `request`,
/// asked by `agent`, to call `tool` with `input`, saying `reason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub request: Uuid,
    pub agent: String,
    pub tool: String,
    pub input: Value,
    pub reason: String,
}

/// What Desk is answered: made, or asked on the card of `batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Done { act: Uuid, undo: bool },
    Asking { act: Uuid, batch: Value },
}

/// The writes that take `writes`, made to the series `before` was and
/// answered with `kept`, back: newest first, each only while what it
/// undoes is as the change left it.
pub fn inverse(before: &[Kept], writes: &[Write], kept: &[Kept]) -> Vec<Write> {
    let was = |id: Uuid| before.iter().find(|k| k.id == id);
    let skips = |id: Uuid| {
        writes
            .iter()
            .filter(|w| matches!(w, Write::Skip { series, .. } if *series == id))
            .count()
    };
    let left_at = |id: Uuid| {
        kept.iter()
            .rev()
            .find(|k| k.id == id)
            .map(|k| k.revision)
            .or_else(|| was(id).map(|k| k.revision + i32::try_from(skips(id)).unwrap_or(i32::MAX)))
    };
    let restored = |id: Uuid| {
        was(id).zip(left_at(id)).map(|(k, revision)| {
            Write::Update(Kept {
                revision,
                ..k.clone()
            })
        })
    };
    let mut masters_first = before.to_vec();
    masters_first.sort_by_key(|k| k.series.is_some());
    writes
        .iter()
        .rev()
        .flat_map(|w| match w {
            Write::Insert(k) => vec![
                Write::Check {
                    id: k.id,
                    revision: left_at(k.id).unwrap_or(1),
                },
                Write::Delete(k.id),
            ],
            Write::Update(k) => restored(k.id).into_iter().collect(),
            Write::Delete(id) => masters_first
                .iter()
                .filter(|k| k.id == *id || k.series == Some(*id))
                .cloned()
                .map(Write::Insert)
                .collect(),
            Write::Skip { series, key } => restored(*series)
                .into_iter()
                .chain(
                    before
                        .iter()
                        .filter(|k| k.series == Some(*series) && k.occurrence == Some(*key))
                        .cloned()
                        .map(Write::Insert),
                )
                .collect(),
            Write::Check { .. } => Vec::new(),
        })
        .collect()
}

fn event_id(event: &str) -> Done<Uuid> {
    event
        .parse()
        .map_err(|_| Refusal::Missing(Refused::Missing.said()))
}

/// Makes `act` on the owner's Desk calendar `calendar` at once: what takes
/// it back.
async fn desk(store: &dyn CalendarStore, owner: &str, act: &Act) -> Done<Vec<Write>> {
    let calendar = act.calendar();
    let (before, writes) = match act {
        Act::Create { invite, .. } if !invite.is_empty() => {
            return Err(Refusal::Invalid(DESK_INVITES.into()))
        }
        Act::Create { fields, .. } => (
            Vec::new(),
            vec![Write::Insert(ops::new_event(calendar, fields)?)],
        ),
        Act::Update { event, edit, .. } => {
            ops::editing(store, owner, calendar, event_id(event)?, edit).await?
        }
        Act::Delete { event, removal, .. } => {
            ops::removing(store, owner, calendar, event_id(event)?, *removal).await?
        }
    };
    let kept = store
        .apply(owner, calendar, &writes, Utc::now())
        .await
        .map_err(|e| broken(&e))??;
    changed(owner).await;
    Ok(inverse(&before, &writes, &kept))
}

async fn calendar_of(store: &dyn CalendarStore, owner: &str, id: Uuid) -> Done<Calendar> {
    store
        .calendars(owner)
        .await
        .map_err(|e| broken(&e))?
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| Refusal::Missing(Refused::Missing.said()))
}

fn tool(act: &Act, agent: &str, parts: &Parts) -> CalendarTool {
    CalendarTool::of(act.op(), agent, Some(parts.clone()))
}

/// Makes `act`, the owner's, asked on the screen: at once on a Desk
/// calendar, else asked of them first through `agent`.
pub async fn act(parts: &Parts, owner: &str, agent: &str, act: Act) -> Done<Answer> {
    let act = act.made()?;
    let store = parts.store.as_ref();
    let calendar = calendar_of(store, owner, act.calendar()).await?;
    let id = Uuid::new_v4();
    let now = Utc::now();
    if calendar.source == Source::Desk {
        let writes = desk(store, owner, &act).await?;
        let acted = Acted {
            id,
            act,
            state: State::Done,
            inverse: Some(Inverse::Desk(writes)),
            said: None,
            at: now,
            done_at: Some(now),
        };
        let undo = stored(store.keep_act(owner, &acted).await)
            .inspect_err(|r| {
                tracing::warn!(target: "calendars", act = %id, refused = ?r, "a change made couldn't be kept to take back");
            })
            .is_ok();
        return Ok(Answer::Done { act: id, undo });
    }
    let input = act.call(&calendar);
    tool(&act, agent, parts)
        .checked(owner, parts, &input)
        .await
        .map_err(Refusal::Invalid)?;
    let acted = Acted {
        id,
        act,
        state: State::Asking,
        inverse: None,
        said: None,
        at: now,
        done_at: None,
    };
    stored(store.keep_act(owner, &acted).await)?;
    let asked = Asked {
        request: id,
        agent: agent.to_string(),
        tool: acted.act.op().name().to_string(),
        input,
        reason: format!(
            "You asked for this in Calendars. It changes {} ({}).",
            calendar.name,
            calendar.source.place()
        ),
    };
    match parts.tools.ask(owner, &asked).await {
        Ok(batch) => Ok(Answer::Asking { act: id, batch }),
        Err(said) => {
            store
                .end_act(id, &Ended::Failed(said.clone()), Utc::now())
                .await
                .map_err(|e| broken(&e))?;
            Err(Refusal::Broken(said))
        }
    }
}

fn stored(done: eyre::Result<bool>) -> Done<()> {
    match done.map_err(|e| broken(&e))? {
        true => Ok(()),
        false => Err(Refusal::Missing(Refused::Missing.said())),
    }
}

/// Takes back the owner's change `id`.
pub async fn undo(parts: &Parts, owner: &str, agent: &str, id: Uuid) -> Done<Answer> {
    let store = parts.store.as_ref();
    let now = Utc::now();
    let acted = store
        .take_undo(owner, id, now - UNDO_FOR, now)
        .await
        .map_err(|e| broken(&e))?
        .ok_or_else(|| Refusal::Missing(TOO_LATE.into()))?;
    let undone = match acted.inverse {
        Some(Inverse::Desk(writes)) => {
            match store.apply(owner, acted.act.calendar(), &writes, now).await {
                Ok(Ok(_)) => {
                    changed(owner).await;
                    Ok(Answer::Done {
                        act: id,
                        undo: false,
                    })
                }
                Ok(Err(Refused::Changed | Refused::Missing)) => {
                    return Err(Refusal::Changed(CHANGED_SINCE.into()))
                }
                Ok(Err(other)) => Err(other.into()),
                Err(e) => Err(broken(&e)),
            }
        }
        Some(Inverse::Ask { act: back, updated }) => {
            match unchanged(parts, owner, &back, updated.as_deref()).await {
                Ok(true) => act(parts, owner, agent, *back).await,
                Ok(false) => return Err(Refusal::Changed(CHANGED_SINCE.into())),
                Err(refused) => Err(refused),
            }
        }
        None => return Err(Refusal::Missing(TOO_LATE.into())),
    };
    if undone.is_err() {
        if let Err(e) = store.untake_undo(id).await {
            tracing::warn!(target: "calendars", error = %format!("{e:#}"), act = %id, "a change couldn't be given back to take back");
        }
    }
    undone
}

/// Whether the Google event `back` takes back is still at `updated`, the
/// stamp the change left it with; any is, when there is none to compare.
async fn unchanged(parts: &Parts, owner: &str, back: &Act, updated: Option<&str>) -> Done<bool> {
    let (Some(updated), Some(target)) = (updated, back.google_target()) else {
        return Ok(true);
    };
    let calendar = calendar_of(parts.store.as_ref(), owner, back.calendar()).await?;
    let now = google_event(parts.tools.as_ref(), &calendar, target)
        .await
        .map_err(Refusal::Broken)?;
    Ok(text(&now, "updated").as_deref() == Some(updated))
}

/// The owner's change `id`, as Desk reads it.
pub async fn state(store: &dyn CalendarStore, owner: &str, id: Uuid) -> Done<Value> {
    store
        .act(owner, id)
        .await
        .map_err(|e| broken(&e))?
        .map(|acted| acted.shown(Utc::now()))
        .ok_or_else(|| Refusal::Missing(Refused::Missing.said()))
}

/// The change an approval asked, when it is one of these.
pub fn of(row: &PendingApproval) -> Option<Uuid> {
    (row.origin.as_deref() == Some(ORIGIN))
        .then(|| row.request_id.parse().ok())
        .flatten()
}

/// The changes whose approvals were just decided, or lapsed: each made on
/// a go-ahead, and each ended so its owner's Desks see how.
pub async fn decided(decided: Vec<(PendingApproval, ApprovalOutcome)>) {
    if decided.is_empty() {
        return;
    }
    match Parts::of_hub() {
        Some(parts) => decide(&parts, decided).await,
        None => {
            tracing::warn!(target: "calendars", changes = decided.len(), "changes were decided on a hub that keeps no calendars");
        }
    }
}

/// [`decided`], on `parts`.
pub async fn decide(parts: &Parts, decided: Vec<(PendingApproval, ApprovalOutcome)>) {
    futures::future::join_all(decided.into_iter().filter_map(|(row, outcome)| {
        let id = of(&row)?;
        let parts = parts.clone();
        Some(async move {
            let ended = match outcome {
                ApprovalOutcome::Approved => {
                    made(&parts, &row.requester_id, &row.agent_id, id).await
                }
                ApprovalOutcome::Denied => Ended::Refused(DENIED.into()),
                ApprovalOutcome::Expired => Ended::Refused(LAPSED.into()),
            };
            settle(&parts, &row.requester_id, id, &ended).await;
        })
    }))
    .await;
}

async fn settle(parts: &Parts, owner: &str, id: Uuid, ended: &Ended) {
    match parts.store.end_act(id, ended, Utc::now()).await {
        Ok(true) => changed(owner).await,
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(target: "calendars", error = %format!("{e:#}"), act = %id, "a change's end couldn't be kept");
        }
    }
}

/// Makes the owner's change `id`, now they let it go ahead, as `agent`
/// would have: how it ended.
pub async fn made(parts: &Parts, owner: &str, agent: &str, id: Uuid) -> Ended {
    let store = parts.store.as_ref();
    let acted = match store.act(owner, id).await {
        Ok(Some(acted)) if acted.state == State::Asking => acted,
        Ok(_) => return Ended::Failed(Refused::Missing.said()),
        Err(e) => return Ended::Failed(unread(&e)),
    };
    let Ok(calendar) = calendar_of(store, owner, acted.calendar()).await else {
        return Ended::Failed(GONE.into());
    };
    let before = match (&calendar.source, acted.act.google_target()) {
        (Source::Google { .. }, Some(target)) => {
            match google_event(parts.tools.as_ref(), &calendar, target).await {
                Ok(found) => Some(found),
                Err(said) => return Ended::Failed(said),
            }
        }
        _ => None,
    };
    let done = tool(&acted.act, agent, parts)
        .act(owner, parts, &acted.act.call(&calendar))
        .await;
    match done {
        Ok(done) => {
            let inverse = back(&acted.act, before.as_ref(), &done);
            Ended::Done {
                said: (inverse.is_none()
                    && matches!(acted.act, Act::Delete { .. })
                    && matches!(calendar.source, Source::Google { .. }))
                .then(|| REPEATS_STAY.to_string()),
                inverse: inverse.map(|act| {
                    Box::new(Inverse::Ask {
                        act: Box::new(act),
                        updated: text(&done["google"], "updated"),
                    })
                }),
            }
        }
        Err(said) => Ended::Failed(said),
    }
}

fn text(event: &Value, key: &str) -> Option<String> {
    event.get(key).and_then(Value::as_str).map(str::to_string)
}

/// What takes `act`, made on a Google calendar where it was `before` and
/// answered with `done`, back; none for a repeating event's removal.
fn back(act: &Act, before: Option<&Value>, done: &Value) -> Option<Act> {
    match act {
        Act::Create { calendar, .. } => Some(Act::Delete {
            calendar: *calendar,
            event: text(&done["google"], "id")?,
            series: None,
            removal: Removal::default(),
        }),
        Act::Update { calendar, edit, .. } => {
            let before = before?;
            let fields = &edit.fields;
            let was = |set: bool, key: &str| set.then(|| text(before, key).unwrap_or_default());
            Some(Act::Update {
                calendar: *calendar,
                event: act.google_target()?.to_string(),
                series: None,
                edit: Edit {
                    fields: Fields {
                        title: was(fields.title.is_some(), "summary"),
                        when: fields.when.and(google_when(before)),
                        notes: was(fields.notes.is_some(), "description"),
                        location: was(fields.location.is_some(), "location"),
                        ..Fields::default()
                    },
                    scope: edit.scope,
                    ..Edit::default()
                },
            })
        }
        Act::Delete { calendar, .. } => {
            let before = before
                .filter(|b| b.get("recurringEventId").is_none() && b.get("recurrence").is_none())?;
            Some(Act::Create {
                calendar: *calendar,
                fields: Fields {
                    title: text(before, "summary"),
                    when: google_when(before),
                    notes: text(before, "description"),
                    location: text(before, "location"),
                    ..Fields::default()
                },
                invite: Vec::new(),
                hold: false,
            })
        }
    }
}

/// What every replica does now and again: ends each change still asked
/// long after its approval lapsed, as the hub stopped before making it,
/// and forgets old changes.
pub async fn tidy(store: &dyn CalendarStore, now: DateTime<Utc>) {
    let stale = now - ASK_FOR - TimeDelta::minutes(5);
    match store.tidy_acts(stale, STOPPED, now - KEPT_FOR).await {
        Ok(owners) => {
            futures::future::join_all(owners.iter().map(|o| changed(o))).await;
        }
        Err(e) => {
            tracing::warn!(target: "calendars", error = %format!("{e:#}"), "old changes couldn't be tidied");
        }
    }
}
