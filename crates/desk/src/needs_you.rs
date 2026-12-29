//! What waits on the person, as their Needs you list shows it (DW-972): the
//! open items that have a kind here, each with a popup and a channel of its
//! own, blocking work first and then what has waited longest.

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

pub mod approvals;
mod collect;
mod nudge;
mod roundup;
mod sources;

pub use collect::{Found, How, Offer, Settled, WHAT_CHARS};
pub use nudge::{
    nudge_at, nudge_step, out_of_quiet, planned, NudgeStep, NUDGE_GAPS, ROUNDUP_FOLDS,
};
pub use roundup::{roundup_at, roundup_due, roundup_words, Done, Roundup, ROUNDUP_GRACE};
pub use sources::{
    all_said, changed, changes_of, default_setting, follows, from_schema, loudness_of, said,
    NeedsFrom, Part, Scope, SourceChange, SourceSetting, EVERY_SOURCE,
};

use crate::memory::Redactor;
use crate::model::text_enum;
use crate::open_item::{
    matching_option, ClosedBy, NewItem, OpenItem, OpenKind, OpenState, DELEGATED_WHY, DONE_WHY,
    DROPPED_WHY, OUTSIDE_WHY, SET_ASIDE_WHY, WAITING_KEY,
};
use crate::shown_request::hide_in;

text_enum!(NeedsKind {
    Decision => "decision",
    Approval => "approval",
    Followup => "followup",
    Promise => "promise",
    Stalled => "stalled",
    Email => "email",
    Message => "message",
    Invite => "invite",
    Ticket => "ticket",
});

text_enum!(NeedsState {
    Open => "open",
    Snoozed => "snoozed",
    Answered => "answered",
    Dismissed => "dismissed",
    Delegated => "delegated",
    Done => "done",
    Resolved => "resolved",
});

text_enum!(Snooze {
    Hour => "hour",
    Tomorrow => "tomorrow",
    Week => "week",
});

/// What a hub that keeps the person's Needs you list says it has.
pub const FEATURE: &str = "desk.needs_you";
/// What one whose list's sources the person can set says it has.
pub const SOURCES_FEATURE: &str = "desk.needs_you.sources";

/// When "tomorrow" and "next week" wake a snoozed item, in the person's time.
pub const MORNING: NaiveTime = match NaiveTime::from_hms_opt(8, 30, 0) {
    Some(t) => t,
    None => panic!("08:30 is a time"),
};
/// How long a settled item stays in the list, folded, with its Undo.
pub const KEPT_SETTLED: Duration = Duration::hours(24);
/// The most characters an item's channel name has.
const CHANNEL_CHARS: usize = 48;

/// One answer the item offers, with what happens if it is picked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Choice {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub then: Option<String>,
    pub suggested: bool,
}

/// An item as the list and its card read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NeedsItem {
    pub id: Uuid,
    pub boss: String,
    pub kind: NeedsKind,
    pub state: NeedsState,
    pub blocking: bool,
    pub title: String,
    pub what: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_up: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub since: DateTime<Utc>,
    pub choices: Vec<Choice>,
    /// Done, not an answer, settles it: what only the person can do.
    pub for_you: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<DateTime<Utc>>,
    /// What came of it, in one line, once settled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// How it was settled can be taken back: not when it settled by
    /// itself, nor once a session has the answer.
    pub undo: bool,
    /// The row of its boss's main DM its channel is the thread on, once
    /// its card is there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    pub channel: String,
    /// Moves when what it asks or offers does: sent back with what the
    /// person does with it, so nothing settles words they didn't read.
    pub revision: String,
    /// The card of grouped asks it is decided on, for an approval's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<approvals::CardRef>,
    /// The plan revision it is decided on, for a plan's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<approvals::PlanRef>,
    /// The request to talk it is decided on, for one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub talk: Option<approvals::TalkRef>,
    /// The Slack draft it is decided on, for one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<approvals::DraftRef>,
    /// The session it is about, when one waits on it: what its Open shows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<Uuid>,
    /// A form's questions, answered together by their keys.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<crate::questions::Question>,
}

/// Hides the secrets in what the items of `said`, an answer about the list or
/// one of its items, say. What an answer is matched by stays: an item's
/// revision, which is of its words as they are, and its choices.
pub(crate) fn hide_in_items(said: &mut Value, redactor: Option<&dyn Redactor>) {
    let hide = |item: &mut Value| {
        for text in ["title", "what", "why", "holdingUp", "source", "result"] {
            if let Some(text) = item.get_mut(text) {
                hide_in(text, redactor);
            }
        }
        if let Some(questions) = item.get_mut("questions").and_then(Value::as_array_mut) {
            for q in questions.iter_mut() {
                for text in ["question", "answer"] {
                    if let Some(text) = q.get_mut(text) {
                        hide_in(text, redactor);
                    }
                }
            }
        }
    };
    if let Some(items) = said.get_mut("items").and_then(Value::as_array_mut) {
        items.iter_mut().for_each(hide);
    }
    said.get_mut("item").into_iter().for_each(hide);
}

impl NeedsKind {
    /// Whether its words are the person's own (their mail, their Slack
    /// messages): never copied out of Desk or said aloud.
    pub const fn private(self) -> bool {
        matches!(self, Self::Email | Self::Message)
    }

    /// Whether its words were read from outside Desk (a mail, a message,
    /// an invitation, a ticket): data for its boss, never the person's.
    pub const fn outside(self) -> bool {
        matches!(
            self,
            Self::Email | Self::Message | Self::Invite | Self::Ticket
        )
    }

    /// The kind a new item has in Needs you when it doesn't say one: none
    /// for what doesn't wait on the person (the boss's own promises and
    /// orders, the watcher's marks, an offer to move words to a channel).
    pub fn of(new: &NewItem) -> Option<Self> {
        if let Some(kind) = new.needs {
            return Some(kind);
        }
        if !new.said || crate::open_item::move_card_of(&new.dedupe_key).is_some() {
            return None;
        }
        match new.kind {
            OpenKind::Promise | OpenKind::Order => None,
            OpenKind::Todo => Some(Self::Followup),
            OpenKind::Ask | OpenKind::Confirm if new.dedupe_key.starts_with(APPROVAL_KEY) => {
                Some(Self::Approval)
            }
            OpenKind::Ask | OpenKind::Confirm => Some(Self::Decision),
        }
    }
}

const APPROVAL_KEY: &str = "approval:";

/// The channel an item titled `title` is shown as.
pub fn channel_of(title: &str) -> String {
    let name: String = format!("needs-you-{}", crate::rooms::slug_for(title))
        .chars()
        .take(CHANNEL_CHARS)
        .collect();
    name.trim_end_matches('-').to_string()
}

/// `text` trimmed, when there is any.
fn given(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// When an item snoozed at `now` with `snooze` wakes, in `tz`.
pub fn snoozed_till(snooze: Snooze, now: DateTime<Utc>, tz: &Tz) -> DateTime<Utc> {
    let today = now.with_timezone(tz).date_naive();
    let day = match snooze {
        Snooze::Hour => return now + Duration::hours(1),
        Snooze::Tomorrow if now.with_timezone(tz).time() < MORNING => today,
        Snooze::Tomorrow => today + Duration::days(1),
        Snooze::Week => {
            today + Duration::days(7 - i64::from(today.weekday().num_days_from_monday()))
        }
    };
    at_local(tz, day, MORNING)
}

/// `time` on `day`, local in `tz`: the earliest instant it names, or the
/// one read as UTC when the clock skips it.
pub(crate) fn at_local(tz: &Tz, day: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    let local = day.and_time(time);
    tz.from_local_datetime(&local)
        .earliest()
        .unwrap_or_else(|| tz.from_utc_datetime(&local))
        .with_timezone(&Utc)
}

/// Whether `item` holds up work: a session waits on it, or it says what it
/// holds up.
pub fn blocks(item: &OpenItem) -> bool {
    item.holding_up
        .as_deref()
        .is_some_and(|h| !h.trim().is_empty())
        || (item.session.is_some()
            && matches!(item.needs, Some(NeedsKind::Decision | NeedsKind::Approval)))
}

/// Where `item` stands, at `now`.
pub fn state_of(item: &OpenItem, now: DateTime<Utc>) -> NeedsState {
    match (item.state, item.closed_by, item.closed_why.as_deref()) {
        (OpenState::Closed, Some(ClosedBy::Person), Some(DROPPED_WHY | SET_ASIDE_WHY)) => {
            NeedsState::Dismissed
        }
        (OpenState::Closed, Some(ClosedBy::Person), Some(DONE_WHY)) => NeedsState::Done,
        (OpenState::Closed, Some(ClosedBy::Person), Some(w)) if w.starts_with(OUTSIDE_WHY) => {
            NeedsState::Done
        }
        (OpenState::Closed, Some(ClosedBy::Person), Some(w)) if w.starts_with(DELEGATED_WHY) => {
            NeedsState::Delegated
        }
        (OpenState::Closed, Some(ClosedBy::Person), _) => NeedsState::Answered,
        (OpenState::Closed, _, _) => NeedsState::Resolved,
        _ if item.snoozed_until.is_some_and(|at| at > now) => NeedsState::Snoozed,
        _ => NeedsState::Open,
    }
}

/// What came of a settled item, in one line.
fn result_of(item: &OpenItem, state: NeedsState) -> Option<String> {
    let why = given(item.closed_why.as_deref());
    match state {
        NeedsState::Open | NeedsState::Snoozed => None,
        NeedsState::Dismissed => Some("Marked as not needed. Desk stopped tracking it.".into()),
        NeedsState::Resolved => Some(why.unwrap_or_else(|| "It was settled without you.".into())),
        NeedsState::Answered | NeedsState::Delegated | NeedsState::Done => why,
    }
}

/// Whether `item` is a session's question, whose answer or setting aside
/// went to the session itself.
pub fn sessions_own(item: &OpenItem) -> bool {
    item.line_message.is_some() || item.dedupe_key.starts_with(WAITING_KEY)
}

/// Whether how `item` was settled, as `state`, can be taken back: not
/// what settled by itself, nor what already reached its session.
fn undoable(item: &OpenItem, state: NeedsState) -> bool {
    if approvals::decided_only(&item.dedupe_key) {
        return false;
    }
    match state {
        NeedsState::Dismissed => item.line_message.is_none(),
        NeedsState::Done => !item
            .closed_why
            .as_deref()
            .is_some_and(|w| w.starts_with(OUTSIDE_WHY)),
        NeedsState::Answered | NeedsState::Delegated => !sessions_own(item),
        NeedsState::Open | NeedsState::Snoozed | NeedsState::Resolved => false,
    }
}

/// The answers `item` offers at `full` (Act fully) or not: its options,
/// each with what happens if picked, the boss's suggestion marked (its
/// recommendation, never at Act fully, else the option it marked), or
/// first when it is none of them.
pub fn choices_of(item: &OpenItem, full: bool) -> Vec<Choice> {
    let offer = item.offer(full);
    let recommended = given(offer.recommendation.as_deref());
    let named = recommended
        .as_deref()
        .or(item.layout.recommended.as_deref())
        .and_then(|r| matching_option(&offer.options, r));
    let note = |label: &str| item.option_notes.get(label).cloned();
    let extra = recommended.filter(|_| named.is_none()).map(|r| Choice {
        then: note(&r),
        label: r,
        suggested: true,
    });
    extra
        .into_iter()
        .chain(offer.options.iter().map(|o| Choice {
            label: o.clone(),
            then: note(o),
            suggested: named == Some(o.as_str()),
        }))
        .collect()
}

fn revision_of(item: &OpenItem, choices: &[Choice]) -> String {
    let mut read = serde_json::json!([
        item.kind.as_str(),
        item.headline(),
        item.text,
        item.cant_decide,
        item.holding_up,
        choices,
    ]);
    // A form's questions move it too; what asks none reads as it always did.
    if let (Some(read), false) = (read.as_array_mut(), item.layout.questions.is_empty()) {
        read.push(serde_json::json!(item.layout.questions));
    }
    let mut digest = digest(&read);
    digest.truncate(16);
    digest
}

/// What `read` is told apart from any other by.
pub fn digest(read: &serde_json::Value) -> String {
    hex::encode(Sha256::digest(read.to_string().as_bytes()))
}

/// `item` as Needs you shows it at `now`, its boss at `full` (Act fully)
/// or not; `None` when it isn't in the list.
pub fn needs_item(item: &OpenItem, full: bool, now: DateTime<Utc>) -> Option<NeedsItem> {
    let kind = item.needs?;
    let state = state_of(item, now);
    let title = item.headline();
    let (approval, plan, talk, draft) = match approvals::Decided::of(&item.dedupe_key) {
        Some(approvals::Decided::Card(card)) => (Some(card), None, None, None),
        Some(approvals::Decided::Plan(plan)) => (None, Some(plan), None, None),
        Some(approvals::Decided::Talk(talk)) => (None, None, Some(talk), None),
        Some(approvals::Decided::Draft(draft)) => (None, None, None, Some(draft)),
        None => (None, None, None, None),
    };
    let choices = choices_of(item, full);
    Some(NeedsItem {
        revision: revision_of(item, &choices),
        id: item.id,
        boss: item.boss.clone(),
        kind,
        state,
        blocking: blocks(item),
        what: item.text.trim().to_string(),
        why: given(item.cant_decide.as_deref()),
        holding_up: given(item.holding_up.as_deref()),
        source: item.source.clone(),
        since: item.opened_at,
        choices,
        for_you: item.kind == OpenKind::Todo,
        snoozed_until: item.snoozed_until.filter(|_| state == NeedsState::Snoozed),
        settled_at: item.closed_at,
        result: result_of(item, state),
        undo: undoable(item, state),
        anchor: item.anchor.clone(),
        channel: channel_of(&title),
        title,
        approval,
        plan,
        talk,
        draft,
        session: item.session,
        questions: item.form(),
    })
}

impl NeedsItem {
    /// Its title where it may leave Desk (a popup's copy in Slack): who a
    /// private one is from, never what it says.
    pub fn outside_title(&self) -> &str {
        match self.kind.private() {
            true => self.source.as_deref().unwrap_or(PRIVATE_TITLE),
            false => &self.title,
        }
    }
}

/// What a private item with no source is called outside Desk.
const PRIVATE_TITLE: &str = "A private message";

/// Where an item falls in the list: open blocking work, open follow-ups,
/// snoozed, then settled.
fn rank(i: &NeedsItem) -> u8 {
    match i.state {
        NeedsState::Open if i.blocking => 0,
        NeedsState::Open => 1,
        NeedsState::Snoozed => 2,
        _ => 3,
    }
}

/// `items` in the order the list shows them: blocking work first, then
/// follow-ups, each longest waiting first; then snoozed, soonest back
/// first; then settled, latest first.
pub fn listed(mut items: Vec<NeedsItem>) -> Vec<NeedsItem> {
    items.sort_by(|a, b| {
        rank(a).cmp(&rank(b)).then_with(|| match rank(a) {
            2 => a.snoozed_until.cmp(&b.snoozed_until),
            3 => b.settled_at.cmp(&a.settled_at),
            _ => a.since.cmp(&b.since),
        })
    });
    items
}

/// An item asking the person something, of `needs`, for a test.
#[cfg(test)]
pub(crate) fn test_item(needs: Option<NeedsKind>) -> OpenItem {
    let now = Utc::now();
    OpenItem {
        id: Uuid::new_v4(),
        boss: "desk".into(),
        owner: "you".into(),
        kind: OpenKind::Ask,
        session: None,
        line_message: None,
        text: "May the app erase a person's messages for good?".into(),
        holding_up: None,
        recommendation: None,
        options: vec![],
        generalizes: None,
        done_when: None,
        dedupe_key: "k".into(),
        opened_at: now,
        last_said_at: Some(now),
        said_count: 1,
        raised_at: None,
        sessions: vec![],
        prefer_scope: None,
        changed_at: now,
        state: OpenState::Open,
        closed_at: None,
        closed_by: None,
        closed_why: None,
        layout: Default::default(),
        cant_decide: None,
        due_at: None,
        chased_at: None,
        delivered_at: None,
        needs,
        source: None,
        option_notes: std::collections::BTreeMap::new(),
        snoozed_until: None,
        anchor: None,
        nudges: 0,
        next_nudge_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn new(kind: OpenKind, key: &str, said: bool) -> NewItem {
        NewItem {
            dedupe_key: key.into(),
            said,
            ..NewItem::ask("desk", kind, None, "Which fix?")
        }
    }

    #[test]
    fn a_new_item_takes_its_kind_from_what_it_is() {
        assert_eq!(
            NeedsKind::of(&new(OpenKind::Ask, "line:1", true)),
            Some(NeedsKind::Decision)
        );
        assert_eq!(
            NeedsKind::of(&new(OpenKind::Confirm, "ask:none:x", true)),
            Some(NeedsKind::Decision)
        );
        assert_eq!(
            NeedsKind::of(&new(OpenKind::Ask, "approval:s:a", true)),
            Some(NeedsKind::Approval)
        );
        assert_eq!(
            NeedsKind::of(&new(OpenKind::Todo, "todo:x", true)),
            Some(NeedsKind::Followup)
        );
        for (kind, key, said) in [
            (OpenKind::Promise, "promise:x", true),
            (OpenKind::Order, "order:x", true),
            (OpenKind::Ask, "waiting:x", false),
            (
                OpenKind::Ask,
                &crate::open_item::move_card_key(Uuid::new_v4(), "r"),
                true,
            ),
        ] {
            assert_eq!(NeedsKind::of(&new(kind, key, said)), None, "{key}");
        }
        let said = NewItem {
            needs: Some(NeedsKind::Email),
            ..new(OpenKind::Ask, "email:1", true)
        };
        assert_eq!(NeedsKind::of(&said), Some(NeedsKind::Email));
    }

    #[test]
    fn mail_and_messages_stay_in_desk_and_what_was_read_from_outside_is_data() {
        for (kind, private, outside) in [
            (NeedsKind::Email, true, true),
            (NeedsKind::Message, true, true),
            (NeedsKind::Invite, false, true),
            (NeedsKind::Ticket, false, true),
            (NeedsKind::Decision, false, false),
            (NeedsKind::Promise, false, false),
            (NeedsKind::Stalled, false, false),
        ] {
            assert_eq!(
                (kind.private(), kind.outside()),
                (private, outside),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn an_item_with_no_kind_is_not_listed() {
        assert!(needs_item(&test_item(None), false, Utc::now()).is_none());
    }

    #[test]
    fn the_card_reads_each_part_of_the_item() {
        let mut i = test_item(Some(NeedsKind::Decision));
        i.session = Some(Uuid::new_v4());
        i.cant_decide = Some("It's a privacy choice.".into());
        i.source = Some("the erasure session".into());
        i.options = vec!["Hide for 30 days".into(), "Erase now".into()];
        i.recommendation = Some("hide for 30 days".into());
        i.option_notes =
            BTreeMap::from([("Erase now".to_string(), "Nothing lingers.".to_string())]);
        let n = needs_item(&i, false, Utc::now()).unwrap();
        assert!(n.blocking, "a session waits on it");
        assert_eq!(n.state, NeedsState::Open);
        assert_eq!(n.why.as_deref(), Some("It's a privacy choice."));
        assert_eq!(n.source.as_deref(), Some("the erasure session"));
        assert_eq!(n.anchor, None, "its card isn't in the DM yet");
        assert!(n.channel.starts_with("needs-you-may-the-app-erase"));
        assert_eq!(
            n.choices,
            vec![
                Choice {
                    label: "Hide for 30 days".into(),
                    then: None,
                    suggested: true
                },
                Choice {
                    label: "Erase now".into(),
                    then: Some("Nothing lingers.".into()),
                    suggested: false
                },
            ]
        );
        let full = needs_item(&i, true, Utc::now()).unwrap();
        assert!(
            full.choices.iter().all(|c| !c.suggested),
            "nothing suggested at Act fully"
        );
        let v = serde_json::to_value(&n).unwrap();
        assert_eq!(v["kind"], "decision");
        assert_eq!(v["holdingUp"], serde_json::Value::Null);
        assert!(v["snoozedUntil"].is_null());
    }

    #[test]
    fn an_items_revision_moves_only_with_what_the_person_reads_of_it() {
        let item = test_item(Some(NeedsKind::Decision));
        let revision = |i: &OpenItem| needs_item(i, false, Utc::now()).unwrap().revision;
        let read = revision(&item);
        let said_again = OpenItem {
            said_count: item.said_count + 1,
            changed_at: item.changed_at + Duration::hours(1),
            anchor: Some("row".into()),
            ..item.clone()
        };
        assert_eq!(revision(&said_again), read);
        let reworded = OpenItem {
            text: "May the app erase everything?".into(),
            ..item.clone()
        };
        let offering = OpenItem {
            options: vec!["Erase all".into()],
            ..item.clone()
        };
        for moved in [reworded, offering] {
            assert_ne!(revision(&moved), read);
        }
    }

    #[test]
    fn a_suggestion_that_is_none_of_the_options_comes_first() {
        let mut i = test_item(Some(NeedsKind::Decision));
        i.options = vec!["Wait".into()];
        i.recommendation = Some("Keep one warm runner".into());
        let labels: Vec<_> = choices_of(&i, false)
            .into_iter()
            .map(|c| (c.label, c.suggested))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("Keep one warm runner".into(), true),
                ("Wait".into(), false)
            ]
        );
    }

    #[test]
    fn each_settling_reads_as_its_state_and_result() {
        let now = Utc::now();
        let closed = |by: ClosedBy, why: &str| OpenItem {
            state: OpenState::Closed,
            closed_by: Some(by),
            closed_why: Some(why.into()),
            closed_at: Some(now),
            ..test_item(Some(NeedsKind::Decision))
        };
        for (i, state) in [
            (
                closed(ClosedBy::Person, "You answered: Erase now"),
                NeedsState::Answered,
            ),
            (closed(ClosedBy::Person, DROPPED_WHY), NeedsState::Dismissed),
            (closed(ClosedBy::Person, DONE_WHY), NeedsState::Done),
            (
                closed(
                    ClosedBy::Person,
                    &format!("{DELEGATED_WHY}: it went with “Hide”."),
                ),
                NeedsState::Delegated,
            ),
            (
                closed(ClosedBy::Session, "The session answered it."),
                NeedsState::Resolved,
            ),
            (closed(ClosedBy::Lapsed, "It ended."), NeedsState::Resolved),
        ] {
            let n = needs_item(&i, false, now).unwrap();
            assert_eq!(n.state, state, "{:?}", i.closed_why);
            assert!(n.result.is_some());
            assert_eq!(n.undo, state != NeedsState::Resolved, "{state:?}");
        }
        let outside = needs_item(
            &closed(ClosedBy::Person, &format!("{OUTSIDE_WHY}you replied.")),
            false,
            now,
        )
        .unwrap();
        assert_eq!(
            (outside.state, outside.undo, outside.result.as_deref()),
            (
                NeedsState::Done,
                false,
                Some("You settled it outside Desk: you replied.")
            ),
            "what the person did away from Desk can't be taken back here"
        );
        let answered_session = OpenItem {
            line_message: Some(Uuid::new_v4()),
            ..closed(ClosedBy::Person, "You answered: Erase now")
        };
        assert!(
            !needs_item(&answered_session, false, now).unwrap().undo,
            "the session has the answer"
        );
        let set_aside = needs_item(
            &OpenItem {
                line_message: Some(Uuid::new_v4()),
                ..closed(ClosedBy::Person, SET_ASIDE_WHY)
            },
            false,
            now,
        )
        .unwrap();
        assert_eq!(
            (set_aside.state, set_aside.undo),
            (NeedsState::Dismissed, false),
            "a session's question set aside stays set aside"
        );
        let answered_wait = OpenItem {
            dedupe_key: format!("{WAITING_KEY}s:m"),
            ..closed(ClosedBy::Person, "You answered: Erase now")
        };
        assert!(
            !needs_item(&answered_wait, false, now).unwrap().undo,
            "the waiting session has the answer"
        );
        let dropped_wait = OpenItem {
            dedupe_key: format!("{WAITING_KEY}s:m"),
            ..closed(ClosedBy::Person, DROPPED_WHY)
        };
        assert!(
            needs_item(&dropped_wait, false, now).unwrap().undo,
            "nothing went to the session"
        );
        let mut snoozed = test_item(Some(NeedsKind::Followup));
        snoozed.snoozed_until = Some(now + Duration::hours(1));
        assert_eq!(state_of(&snoozed, now), NeedsState::Snoozed);
        assert_eq!(
            state_of(&snoozed, now + Duration::hours(2)),
            NeedsState::Open
        );
        assert!(needs_item(&snoozed, false, now + Duration::hours(2))
            .unwrap()
            .snoozed_until
            .is_none());
    }

    #[test]
    fn the_list_puts_blocking_work_first_then_the_longest_waiting() {
        let now = Utc::now();
        let at = |mins: i64, blocking: bool, state: NeedsState| {
            let mut n = needs_item(&test_item(Some(NeedsKind::Decision)), false, now).unwrap();
            n.since = now - Duration::minutes(mins);
            n.blocking = blocking;
            n.state = state;
            n.snoozed_until = (state == NeedsState::Snoozed).then(|| now + Duration::minutes(mins));
            n.settled_at = (rank(&n) == 3).then(|| now - Duration::minutes(mins));
            n
        };
        let items = vec![
            at(5, false, NeedsState::Open),
            at(10, true, NeedsState::Open),
            at(50, false, NeedsState::Snoozed),
            at(1, true, NeedsState::Answered),
            at(30, true, NeedsState::Open),
            at(20, false, NeedsState::Open),
            at(40, false, NeedsState::Snoozed),
            at(9, true, NeedsState::Dismissed),
        ];
        let order: Vec<_> = listed(items)
            .iter()
            .map(|n| (n.state, n.blocking, (now - n.since).num_minutes()))
            .collect();
        assert_eq!(
            order,
            vec![
                (NeedsState::Open, true, 30),
                (NeedsState::Open, true, 10),
                (NeedsState::Open, false, 20),
                (NeedsState::Open, false, 5),
                (NeedsState::Snoozed, false, 40),
                (NeedsState::Snoozed, false, 50),
                (NeedsState::Answered, true, 1),
                (NeedsState::Dismissed, true, 9),
            ]
        );
    }

    #[test]
    fn snoozing_wakes_an_hour_on_tomorrow_morning_or_next_monday() {
        let tz: Tz = "Europe/London".parse().unwrap();
        let utc = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let wed_noon = utc("2026-07-15T11:00:00Z");
        assert_eq!(
            snoozed_till(Snooze::Hour, wed_noon, &tz),
            wed_noon + Duration::hours(1)
        );
        assert_eq!(
            snoozed_till(Snooze::Tomorrow, wed_noon, &tz),
            utc("2026-07-16T07:30:00Z")
        );
        let wed_early = utc("2026-07-15T05:00:00Z");
        assert_eq!(
            snoozed_till(Snooze::Tomorrow, wed_early, &tz),
            utc("2026-07-15T07:30:00Z"),
            "before 08:30 tomorrow morning is this morning"
        );
        assert_eq!(
            snoozed_till(Snooze::Week, wed_noon, &tz),
            utc("2026-07-20T07:30:00Z")
        );
        let monday = utc("2026-07-20T06:00:00Z");
        assert_eq!(
            snoozed_till(Snooze::Week, monday, &tz),
            utc("2026-07-27T07:30:00Z")
        );
        let sunday = utc("2026-07-19T20:00:00Z");
        assert_eq!(
            snoozed_till(Snooze::Week, sunday, &tz),
            utc("2026-07-20T07:30:00Z")
        );
        let winter = utc("2026-12-22T12:00:00Z");
        assert_eq!(
            snoozed_till(Snooze::Tomorrow, winter, &tz),
            utc("2026-12-23T08:30:00Z")
        );
    }

    #[test]
    fn a_channel_name_is_short_and_plain() {
        assert_eq!(
            channel_of("Slow test queue: which fix?"),
            "needs-you-slow-test-queue-which-fix"
        );
        let long = channel_of(&"word ".repeat(40));
        assert!(long.chars().count() <= CHANNEL_CHARS);
        assert!(!long.ends_with('-'));
    }
}
