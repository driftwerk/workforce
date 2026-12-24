//! Approvals, plans, requests to talk and Slack drafts in the person's
//! Needs you list (DW-972 §6, DW-1020): one item a card of an agent's
//! grouped asks, one a plan's revision waiting on their go-ahead, one an
//! agent's request to talk to an agent on another hub, one a message an
//! agent drafted for them to post in Slack. Each is decided only by its own
//! decisions: answered with them, never dismissed, left to Desk or taken
//! back, and settled once nothing of it waits.

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use super::{Found, NeedsKind, Offer};
use crate::open_item::{ClosedBy, NewItem};
use crate::plan::{Plan, PlanState};

/// What the key of a card's item starts with.
pub const CARD_KEY: &str = "approval-card:";
/// What the key of a plan revision's item starts with.
pub const PLAN_KEY: &str = "plan:";
/// What the key of a request to talk's item starts with.
pub const TALK_KEY: &str = "agent-talk:";
/// What the key of a Slack draft's item starts with.
pub const DRAFT_KEY: &str = "slack-draft:";

pub const APPROVE_ALL: &str = "Approve all";
pub const DENY_ALL: &str = "Deny all";
pub const APPROVE_PLAN: &str = "Approve and run";
pub const APPROVE_CHANGE: &str = "Approve the change";
pub const KEEP_PLAN: &str = "Keep the plan as it is";
pub const ALLOW: &str = "Allow";
pub const NO: &str = "No";
pub const ALLOW_EVERYONE: &str = "Allow for everyone";
pub const ALLOW_ONCE: &str = "Allow once";
pub const ALLOW_PAIR: &str = "Allow for this pair";
pub const SEND: &str = "Send";
pub const DONT_SEND: &str = "Don't send";

/// Why its boss never decides one, even at Act fully: so its answers are
/// always offered.
const ONLY_THE_PERSON: &str = "Only you decide what waits on your go-ahead.";

/// What a person is told when they try to settle one another way.
pub const DECIDED_ONLY: &str =
    "This is settled only by deciding it: approve or deny it here or on its card.";

const CARD_OFFERS: &[Offer] = &[
    Offer {
        label: APPROVE_ALL,
        then: "Every request on the card that still waits runs.",
    },
    Offer {
        label: DENY_ALL,
        then: "None of them runs, and the agent is told.",
    },
];

const ALLOW_OFFER: Offer = Offer {
    label: ALLOW,
    then: "The helper may use its tools for you.",
};

const NO_OFFER: Offer = Offer {
    label: NO,
    then: "It may not use them.",
};

const GRANT_OFFERS: &[Offer] = &[ALLOW_OFFER, NO_OFFER];

const GRANT_EVERYONE_OFFERS: &[Offer] = &[
    ALLOW_OFFER,
    NO_OFFER,
    Offer {
        label: ALLOW_EVERYONE,
        then: "The helper may use its tools for everyone who can use it.",
    },
];

/// A skill that reads the person's bank is allowed only on its card,
/// ticking its accounts: here it is only turned down.
const BANK_OFFERS: &[Offer] = &[Offer {
    label: NO,
    then: "It may not read your bank.",
}];

const PLAN_OFFERS: &[Offer] = &[Offer {
    label: APPROVE_PLAN,
    then: "Desk starts its tickets as the plan says.",
}];

const CHANGE_OFFERS: &[Offer] = &[
    Offer {
        label: APPROVE_CHANGE,
        then: "The plan runs as changed from here.",
    },
    Offer {
        label: KEEP_PLAN,
        then: "The plan runs as you approved it before.",
    },
];

const TALK_OFFERS: &[Offer] = &[
    Offer {
        label: ALLOW_ONCE,
        then: "They talk this once.",
    },
    Offer {
        label: ALLOW_PAIR,
        then: "These two may talk from now on, without asking.",
    },
    Offer {
        label: NO,
        then: "They don't talk, and the agent doesn't ask again today.",
    },
];

const DRAFT_OFFERS: &[Offer] = &[
    Offer {
        label: SEND,
        then: "Desk posts it as it is. To change it first, edit it on its card.",
    },
    Offer {
        label: DONT_SEND,
        then: "It isn't posted, and the agent is told.",
    },
];

/// One card of grouped asks: its batch, its message, and when it began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardRef {
    pub batch: String,
    pub card: Uuid,
    pub since: DateTime<Utc>,
}

/// A plan at the revision that waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRef {
    pub id: Uuid,
    pub revision: i32,
}

/// What a card asks: its requests approved or denied, a skill's grant
/// allowed, for everyone too when the person may, or a skill's bank grant,
/// which only its card allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardAsks {
    Requests,
    Grant { everyone: bool },
    Bank,
}

/// A request to talk: its talk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TalkRef {
    pub id: Uuid,
}

/// A Slack draft waiting on the person: its draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftRef {
    pub id: Uuid,
}

/// What the person's answer to an item decided only by its own decisions
/// says: its requests or plan approved or turned down, a skill's grant
/// allowed, for everyone too, or not, a request to talk allowed once, for
/// its pair, or not, or a Slack draft sent or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Approve,
    Deny,
    Allow,
    ForEveryone,
    ForThePair,
    No,
}

/// What a grant card's item says to an answer it doesn't take.
pub const GRANT_REFUSAL: &str = "Allow or No here, or answer it on its card.";

/// What an item decided only by its own decisions is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decided {
    Card(CardRef),
    Plan(PlanRef),
    Talk(TalkRef),
    Draft(DraftRef),
}

impl CardRef {
    /// The card of `batch` whose message is `card`, standing since `since`
    /// to the microsecond its key keeps.
    pub fn new(batch: String, card: Uuid, since: DateTime<Utc>) -> Option<Self> {
        Some(Self {
            batch,
            card,
            since: DateTime::from_timestamp_micros(since.timestamp_micros())?,
        })
    }

    /// Its item's key: one word after its family, so the masking of what
    /// an item keeps never touches it.
    pub fn key(&self) -> String {
        format!(
            "{CARD_KEY}_{}_{}_{}",
            self.batch,
            self.card.simple(),
            self.since.timestamp_micros()
        )
    }
}

impl PlanRef {
    /// Its item's key, one word after its family as a card's is.
    pub fn key(&self) -> String {
        format!("{PLAN_KEY}_{}_{}", self.id.simple(), self.revision)
    }
}

impl TalkRef {
    /// Its item's key, one word after its family as a card's is.
    pub fn key(&self) -> String {
        format!("{TALK_KEY}_{}", self.id.simple())
    }
}

impl DraftRef {
    /// Its item's key, one word after its family as a card's is.
    pub fn key(&self) -> String {
        format!("{DRAFT_KEY}_{}", self.id.simple())
    }
}

impl Decided {
    /// What the item keyed `key` is about, when it is decided only by its
    /// own decisions.
    pub fn of(key: &str) -> Option<Self> {
        if let Some(rest) = key.strip_prefix(CARD_KEY) {
            return card_of(rest).map(Self::Card);
        }
        if let Some(rest) = key.strip_prefix(TALK_KEY) {
            return talk_of(rest).map(|id| Self::Talk(TalkRef { id }));
        }
        if let Some(rest) = key.strip_prefix(DRAFT_KEY) {
            return talk_of(rest).map(|id| Self::Draft(DraftRef { id }));
        }
        plan_of(key.strip_prefix(PLAN_KEY)?).map(Self::Plan)
    }

    /// What the person's `answer` decides of it; none for an answer that
    /// decides nothing.
    pub fn verdict(&self, answer: &str) -> Option<Verdict> {
        let said = |label: &str| answer.trim().eq_ignore_ascii_case(label);
        match self {
            Self::Card(_) if said(APPROVE_ALL) => Some(Verdict::Approve),
            Self::Card(_) if said(DENY_ALL) => Some(Verdict::Deny),
            Self::Card(_) if said(ALLOW) => Some(Verdict::Allow),
            Self::Card(_) if said(NO) => Some(Verdict::No),
            Self::Card(_) if said(ALLOW_EVERYONE) => Some(Verdict::ForEveryone),
            Self::Plan(_) if said(APPROVE_PLAN) || said(APPROVE_CHANGE) => Some(Verdict::Approve),
            Self::Plan(_) if said(KEEP_PLAN) => Some(Verdict::Deny),
            Self::Talk(_) if said(ALLOW_ONCE) => Some(Verdict::Allow),
            Self::Talk(_) if said(ALLOW_PAIR) => Some(Verdict::ForThePair),
            Self::Talk(_) if said(NO) => Some(Verdict::No),
            Self::Draft(_) if said(SEND) => Some(Verdict::Approve),
            Self::Draft(_) if said(DONT_SEND) => Some(Verdict::No),
            _ => None,
        }
    }

    /// What the person is told of an answer it doesn't take.
    pub const fn refusal(&self) -> &'static str {
        match self {
            Self::Card(_) => "Approve all or deny all here, or pick some on the card.",
            Self::Plan(_) => "Approve it here, or open the plan to change it.",
            Self::Talk(_) => "Allow it once, for this pair, or say no.",
            Self::Draft(_) => "Send it or don't here, or edit it on its card.",
        }
    }
}

fn card_of(rest: &str) -> Option<CardRef> {
    let mut parts = rest.strip_prefix('_')?.rsplitn(3, '_');
    let (since, card, batch) = (parts.next()?, parts.next()?, parts.next()?);
    if batch.is_empty() {
        return None;
    }
    Some(CardRef {
        batch: batch.to_string(),
        card: Uuid::parse_str(card).ok()?,
        since: DateTime::from_timestamp_micros(since.parse().ok()?)?,
    })
}

fn plan_of(rest: &str) -> Option<PlanRef> {
    let (id, revision) = rest.strip_prefix('_')?.split_once('_')?;
    Some(PlanRef {
        id: Uuid::parse_str(id).ok()?,
        revision: revision.parse().ok()?,
    })
}

/// The id one word after a family's key, as a talk's and a draft's are.
fn talk_of(rest: &str) -> Option<Uuid> {
    Uuid::try_parse(rest.strip_prefix('_')?).ok()
}

/// Whether the item keyed `key` is settled only by its own decisions.
pub fn decided_only(key: &str) -> bool {
    Decided::of(key).is_some()
}

/// What waits, as its item says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked<'a> {
    /// Its one line.
    pub title: &'a str,
    /// What it is, where it came from and why it asks.
    pub what: &'a str,
    /// Who asks: the agent, or the plan's boss.
    pub source: &'a str,
    /// What waits on the answer.
    pub waits: String,
}

fn item(boss: &str, key: String, asked: &Asked<'_>, offers: &'static [Offer]) -> NewItem {
    let found = Found {
        key,
        kind: NeedsKind::Approval,
        title: asked.title.to_string(),
        what: asked.what.to_string(),
        source: asked.source.to_string(),
        offers,
        session: None,
    };
    NewItem {
        holding_up: Some(asked.waits.clone()),
        cant_decide: Some(ONLY_THE_PERSON.into()),
        ..found.item(boss)
    }
}

/// The item of `card`, asking what `asks` says, kept by `boss`.
pub fn card_item(boss: &str, card: &CardRef, asked: &Asked<'_>, asks: CardAsks) -> NewItem {
    let offers = match asks {
        CardAsks::Requests => CARD_OFFERS,
        CardAsks::Grant { everyone: false } => GRANT_OFFERS,
        CardAsks::Grant { everyone: true } => GRANT_EVERYONE_OFFERS,
        CardAsks::Bank => BANK_OFFERS,
    };
    item(boss, card.key(), asked, offers)
}

/// The item of `plan` at its revision now, kept by its boss: approving it,
/// or a change of it, which the person may also turn down. Its first
/// revision has no turning down: that leaves it proposed, still waiting.
pub fn plan_item(plan: &Plan, asked: &Asked<'_>) -> NewItem {
    let at = PlanRef {
        id: plan.id,
        revision: plan.revision,
    };
    let offers = match plan.approved_revision {
        None => PLAN_OFFERS,
        Some(_) => CHANGE_OFFERS,
    };
    item(&plan.boss, at.key(), asked, offers)
}

/// The item of the request to talk `talk`, kept by `boss`.
pub fn talk_item(boss: &str, talk: TalkRef, asked: &Asked<'_>) -> NewItem {
    item(boss, talk.key(), asked, TALK_OFFERS)
}

/// The item of the Slack draft `draft`, kept by `boss`.
pub fn draft_item(boss: &str, draft: DraftRef, asked: &Asked<'_>) -> NewItem {
    item(boss, draft.key(), asked, DRAFT_OFFERS)
}

/// Where a Slack draft that no longer waits went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftSettled {
    Sent,
    Discarded,
    Unsure,
    Gone,
}

/// How a Slack draft's item closes, settled as `settled` says.
pub fn draft_settled(settled: DraftSettled) -> (ClosedBy, String) {
    let (by, why) = match settled {
        DraftSettled::Sent => (ClosedBy::Person, "You sent it."),
        DraftSettled::Discarded => (ClosedBy::Person, "You didn't send it."),
        DraftSettled::Unsure => (
            ClosedBy::Person,
            "It may have been sent: check Slack before sending it again.",
        ),
        DraftSettled::Gone => (ClosedBy::Lapsed, "The draft is gone."),
    };
    (by, why.into())
}

/// Where a request to talk that no longer waits went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TalkSettled {
    Declined,
    Lapsed,
    AllowedOnce,
    AllowedPair,
    Gone,
}

/// How a request to talk closes, settled as `settled` says.
pub fn talk_settled(settled: TalkSettled) -> (ClosedBy, String) {
    let (by, why) = match settled {
        TalkSettled::Declined => (ClosedBy::Person, "You said no."),
        TalkSettled::AllowedOnce => (ClosedBy::Person, "You allowed it once."),
        TalkSettled::AllowedPair => (ClosedBy::Person, "You allowed this pair."),
        TalkSettled::Lapsed => (ClosedBy::Lapsed, "It lapsed."),
        TalkSettled::Gone => (ClosedBy::Lapsed, "The request is gone."),
    };
    (by, why.into())
}

/// How a card whose requests are all settled closes: the person's, when
/// they decided any of it (`approved` and `denied` of theirs), in the
/// fold's words; else settled without them, by someone else (`others`) or
/// by lapsing.
pub fn card_settled(approved: usize, denied: usize, others: bool) -> (ClosedBy, String) {
    let all = |n: usize| match n {
        1 => "it".to_string(),
        n => format!("all {n}"),
    };
    match (approved, denied) {
        (0, 0) if others => (ClosedBy::Lapsed, "It was settled without you.".into()),
        (0, 0) => (ClosedBy::Lapsed, "It lapsed.".into()),
        (a, 0) => (ClosedBy::Person, format!("You approved {}.", all(a))),
        (0, d) => (ClosedBy::Person, format!("You denied {}.", all(d))),
        (a, d) => (
            ClosedBy::Person,
            format!("You approved {a} and denied {d}."),
        ),
    }
}

/// How the item of `at` closes once its plan, now `plan` (none when it is
/// gone), no longer waits at that revision; none while it still does.
pub fn plan_settled(plan: Option<&Plan>, at: PlanRef) -> Option<(ClosedBy, String)> {
    let Some(p) = plan else {
        return Some((ClosedBy::Lapsed, "The plan is gone.".into()));
    };
    match p.state {
        PlanState::Dropped => return Some((ClosedBy::Lapsed, "The plan was dropped.".into())),
        PlanState::Done => return Some((ClosedBy::Lapsed, "The plan ended.".into())),
        PlanState::Proposed | PlanState::Running | PlanState::Paused => {}
    }
    match (p.awaiting(), p.revision, p.approved_revision) {
        (_, _, Some(approved)) if approved == at.revision => {
            Some((ClosedBy::Person, "You approved it.".into()))
        }
        (_, now, _) if now > at.revision => Some((
            ClosedBy::Lapsed,
            "A newer version of the plan replaced it.".into(),
        )),
        (true, _, _) => None,
        (false, _, _) => Some((ClosedBy::Person, "You kept the plan as it was.".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::needs_you::{needs_item, NeedsFrom, NeedsState};
    use crate::open_item::{OpenState, DROPPED_WHY};

    fn card() -> CardRef {
        CardRef {
            batch: "3f2a9c0d1e4b5a6978c0d1e2f3a4b5c6".into(),
            card: Uuid::new_v4(),
            since: DateTime::from_timestamp_micros(1_766_480_000_123_456).unwrap(),
        }
    }

    fn plan(revision: i32, approved: Option<i32>, state: PlanState) -> Plan {
        let now = Utc::now();
        Plan {
            id: Uuid::new_v4(),
            board: Uuid::new_v4(),
            group: None,
            boss: "desk".into(),
            goal: "Ship the new checkout".into(),
            state,
            paused: None,
            paused_why: None,
            paused_until: None,
            paused_at: None,
            paused_for: None,
            parallel: None,
            revision,
            approved_revision: approved,
            approved_at: None,
            created_at: now,
            updated_at: now,
            result: None,
            agreed: None,
            agreed_at: None,
            read_back_at: None,
            goal_ticket: None,
            met: None,
        }
    }

    fn asked() -> Asked<'static> {
        Asked {
            title: "Robin wants to explain a bank transaction in FreeAgent",
            what: "From the scheduled job “Daily books”.",
            source: "Robin",
            waits: "Robin waits on your answer.".into(),
        }
    }

    #[test]
    fn each_key_reads_back_what_it_is_about_and_nothing_else_does() {
        let c = card();
        assert_eq!(Decided::of(&c.key()), Some(Decided::Card(c.clone())));
        let p = PlanRef {
            id: Uuid::new_v4(),
            revision: 3,
        };
        assert_eq!(Decided::of(&p.key()), Some(Decided::Plan(p)));
        for key in [
            "approval:s:a",
            "approval-card:",
            "approval-card:_b_c",
            "approval-card:__00000000000000000000000000000000_1",
            "plan:x",
            "plan:_nope_1",
            "plan-limit:p",
            "line:1",
        ] {
            assert_eq!(Decided::of(key), None, "{key}");
        }
        assert_eq!(
            workforce_common::financial::masked_text(&c.key()),
            c.key(),
            "masking leaves a card's key as it is"
        );
        assert_eq!(workforce_common::financial::masked_text(&p.key()), p.key());
        assert_eq!(NeedsFrom::of(&c.key()), NeedsFrom::Agents);
        assert_eq!(NeedsFrom::of(&p.key()), NeedsFrom::Agents);
    }

    #[test]
    fn a_card_is_answered_by_approving_or_denying_all_of_it() {
        let c = Decided::Card(card());
        assert_eq!(c.verdict("approve all"), Some(Verdict::Approve));
        assert_eq!(c.verdict(" Deny all "), Some(Verdict::Deny));
        assert_eq!(c.verdict("allow"), Some(Verdict::Allow));
        assert_eq!(c.verdict("No"), Some(Verdict::No));
        assert_eq!(c.verdict(ALLOW_EVERYONE), Some(Verdict::ForEveryone));
        assert_eq!(c.verdict("Only the first"), None);
        let p = Decided::Plan(PlanRef {
            id: Uuid::new_v4(),
            revision: 1,
        });
        assert_eq!(p.verdict(APPROVE_PLAN), Some(Verdict::Approve));
        assert_eq!(p.verdict(APPROVE_CHANGE), Some(Verdict::Approve));
        assert_eq!(p.verdict(ALLOW), None);
        assert_eq!(p.verdict(KEEP_PLAN), Some(Verdict::Deny));
        assert_eq!(p.verdict(DENY_ALL), None);
        assert_eq!(p.verdict(ALLOW_EVERYONE), None);
    }

    #[test]
    fn a_cards_item_is_an_approval_that_holds_up_work_and_names_its_card() {
        let c = card();
        let new = card_item("desk", &c, &asked(), CardAsks::Requests);
        assert_eq!(NeedsKind::of(&new), Some(NeedsKind::Approval));
        assert_eq!(new.options, [APPROVE_ALL, DENY_ALL]);
        let grant =
            |everyone| card_item("desk", &c, &asked(), CardAsks::Grant { everyone }).options;
        assert_eq!(grant(false), [ALLOW, NO]);
        assert_eq!(grant(true), [ALLOW, NO, ALLOW_EVERYONE]);
        assert_eq!(
            card_item("desk", &c, &asked(), CardAsks::Bank).options,
            [NO]
        );
        assert_eq!(new.source.as_deref(), Some("Robin"));
        let mut i = crate::needs_you::test_item(Some(NeedsKind::Approval));
        i.dedupe_key = new.dedupe_key.clone();
        i.holding_up = new.holding_up.clone();
        i.options = new.options.clone();
        let n = needs_item(&i, false, Utc::now()).unwrap();
        assert!(n.blocking);
        assert_eq!(n.approval, Some(c));
        assert_eq!(n.plan, None);
        let v = serde_json::to_value(&n).unwrap();
        assert!(v["approval"]["since"].is_string());
        assert!(v["approval"]["card"].is_string());

        let closed = |by: ClosedBy, why: &str| crate::open_item::OpenItem {
            state: OpenState::Closed,
            closed_by: Some(by),
            closed_why: Some(why.into()),
            closed_at: Some(Utc::now()),
            ..i.clone()
        };
        let answered = needs_item(
            &closed(ClosedBy::Person, "You approved all 2."),
            false,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(
            (answered.state, answered.undo),
            (NeedsState::Answered, false),
            "a decision can't be taken back from the list"
        );
        assert!(
            !needs_item(&closed(ClosedBy::Person, DROPPED_WHY), false, Utc::now())
                .unwrap()
                .undo
        );
    }

    #[test]
    fn a_card_stands_since_the_microsecond_its_key_keeps() {
        let since = DateTime::from_timestamp(1_766_480_000, 123_456_789).unwrap();
        let at = CardRef::new("b1".into(), Uuid::new_v4(), since).unwrap();
        assert_eq!(
            at.since.timestamp_nanos_opt(),
            Some(1_766_480_000_123_456_000)
        );
        assert_eq!(Decided::of(&at.key()), Some(Decided::Card(at)));
    }

    #[test]
    fn a_plans_item_offers_turning_down_only_a_change() {
        let first = plan_item(&plan(1, None, PlanState::Proposed), &asked());
        assert_eq!(first.options, [APPROVE_PLAN]);
        assert!(
            first.cant_decide.is_some(),
            "its answers are offered at Act fully too"
        );
        let change = plan_item(&plan(3, Some(2), PlanState::Running), &asked());
        assert_eq!(change.options, [APPROVE_CHANGE, KEEP_PLAN]);
        assert!(matches!(
            Decided::of(&change.dedupe_key),
            Some(Decided::Plan(PlanRef { revision: 3, .. }))
        ));
    }

    #[test]
    fn a_request_to_talk_is_allowed_once_for_its_pair_or_not() {
        let at = TalkRef { id: Uuid::new_v4() };
        assert_eq!(Decided::of(&at.key()), Some(Decided::Talk(at)));
        assert_eq!(Decided::of("agent-talk:_nope"), None);
        assert_eq!(Decided::of("agent-talk:"), None);
        assert_eq!(
            workforce_common::financial::masked_text(&at.key()),
            at.key()
        );
        assert_eq!(NeedsFrom::of(&at.key()), NeedsFrom::Agents);
        let t = Decided::Talk(at);
        assert_eq!(t.verdict(" allow once"), Some(Verdict::Allow));
        assert_eq!(t.verdict(ALLOW_PAIR), Some(Verdict::ForThePair));
        assert_eq!(t.verdict("no"), Some(Verdict::No));
        assert_eq!(t.verdict(ALLOW), None);
        assert_eq!(t.verdict(APPROVE_ALL), None);
        assert_eq!(Decided::Card(card()).verdict(ALLOW_PAIR), None);

        let new = talk_item("desk", at, &asked());
        assert_eq!(NeedsKind::of(&new), Some(NeedsKind::Approval));
        assert_eq!(new.options, [ALLOW_ONCE, ALLOW_PAIR, NO]);
        assert!(new.cant_decide.is_some(), "only the person decides it");
        let mut i = crate::needs_you::test_item(Some(NeedsKind::Approval));
        i.dedupe_key = new.dedupe_key.clone();
        let n = needs_item(&i, true, Utc::now()).unwrap();
        assert_eq!(n.talk, Some(at));
        assert!(n.approval.is_none() && n.plan.is_none());
        let v = serde_json::to_value(&n).unwrap();
        assert_eq!(v["talk"]["id"], at.id.to_string());
    }

    #[test]
    fn a_slack_draft_is_sent_or_not() {
        let at = DraftRef { id: Uuid::new_v4() };
        assert_eq!(Decided::of(&at.key()), Some(Decided::Draft(at)));
        assert_eq!(Decided::of("slack-draft:_nope"), None);
        assert_eq!(Decided::of("slack-draft:"), None);
        assert_eq!(
            workforce_common::financial::masked_text(&at.key()),
            at.key()
        );
        assert_eq!(NeedsFrom::of(&at.key()), NeedsFrom::Agents);
        let d = Decided::Draft(at);
        assert_eq!(d.verdict(" send"), Some(Verdict::Approve));
        assert_eq!(d.verdict(DONT_SEND), Some(Verdict::No));
        assert_eq!(d.verdict(NO), None);
        assert_eq!(d.verdict(APPROVE_ALL), None);
        assert_eq!(Decided::Talk(TalkRef { id: at.id }).verdict(SEND), None);

        let new = draft_item("desk", at, &asked());
        assert_eq!(NeedsKind::of(&new), Some(NeedsKind::Approval));
        assert_eq!(new.options, [SEND, DONT_SEND]);
        assert!(new.cant_decide.is_some(), "only the person decides it");
        let mut i = crate::needs_you::test_item(Some(NeedsKind::Approval));
        i.dedupe_key = new.dedupe_key.clone();
        let n = needs_item(&i, true, Utc::now()).unwrap();
        assert_eq!(n.draft, Some(at));
        assert!(n.talk.is_none() && n.approval.is_none() && n.plan.is_none());
        let v = serde_json::to_value(&n).unwrap();
        assert_eq!(v["draft"]["id"], at.id.to_string());

        assert_eq!(
            draft_settled(DraftSettled::Sent),
            (ClosedBy::Person, "You sent it.".into())
        );
        assert_eq!(
            draft_settled(DraftSettled::Discarded),
            (ClosedBy::Person, "You didn't send it.".into())
        );
        assert!(draft_settled(DraftSettled::Unsure)
            .1
            .contains("check Slack"));
        assert_eq!(draft_settled(DraftSettled::Gone).0, ClosedBy::Lapsed);
    }

    #[test]
    fn a_settled_request_to_talk_closes_saying_what_became_of_it() {
        assert_eq!(
            talk_settled(TalkSettled::AllowedPair),
            (ClosedBy::Person, "You allowed this pair.".into())
        );
        assert_eq!(
            talk_settled(TalkSettled::AllowedOnce),
            (ClosedBy::Person, "You allowed it once.".into())
        );
        assert_eq!(
            talk_settled(TalkSettled::Declined),
            (ClosedBy::Person, "You said no.".into())
        );
        assert_eq!(talk_settled(TalkSettled::Lapsed).0, ClosedBy::Lapsed);
        assert_eq!(talk_settled(TalkSettled::Gone).0, ClosedBy::Lapsed);
    }

    #[test]
    fn a_settled_card_closes_in_the_folds_words() {
        assert_eq!(
            card_settled(2, 0, false),
            (ClosedBy::Person, "You approved all 2.".into())
        );
        assert_eq!(
            card_settled(1, 0, true),
            (ClosedBy::Person, "You approved it.".into())
        );
        assert_eq!(
            card_settled(0, 1, false),
            (ClosedBy::Person, "You denied it.".into())
        );
        assert_eq!(
            card_settled(10, 2, false),
            (ClosedBy::Person, "You approved 10 and denied 2.".into())
        );
        assert_eq!(
            card_settled(0, 0, true),
            (ClosedBy::Lapsed, "It was settled without you.".into())
        );
        assert_eq!(
            card_settled(0, 0, false),
            (ClosedBy::Lapsed, "It lapsed.".into())
        );
    }

    #[test]
    fn a_plans_item_closes_once_its_revision_no_longer_waits() {
        let at = |revision| PlanRef {
            id: Uuid::new_v4(),
            revision,
        };
        assert_eq!(
            plan_settled(Some(&plan(2, Some(1), PlanState::Running)), at(2)),
            None
        );
        assert_eq!(
            plan_settled(Some(&plan(1, None, PlanState::Proposed)), at(1)),
            None
        );
        assert_eq!(
            plan_settled(Some(&plan(2, Some(2), PlanState::Running)), at(2)),
            Some((ClosedBy::Person, "You approved it.".into()))
        );
        assert_eq!(
            plan_settled(Some(&plan(3, Some(1), PlanState::Running)), at(2)),
            Some((
                ClosedBy::Lapsed,
                "A newer version of the plan replaced it.".into()
            ))
        );
        assert_eq!(
            plan_settled(Some(&plan(2, Some(1), PlanState::Dropped)), at(2)),
            Some((ClosedBy::Lapsed, "The plan was dropped.".into()))
        );
        assert_eq!(
            plan_settled(None, at(1)),
            Some((ClosedBy::Lapsed, "The plan is gone.".into()))
        );
        assert_eq!(
            plan_settled(Some(&plan(2, Some(1), PlanState::Done)), at(2)),
            Some((ClosedBy::Lapsed, "The plan ended.".into()))
        );
    }
}
