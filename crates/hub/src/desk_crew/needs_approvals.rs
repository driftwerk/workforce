//! Approvals and plans in the person's Needs you list (DW-972 §6): each
//! card of an agent's grouped asks that waits on them, and each plan
//! revision that waits on their go-ahead, is an item, kept in step with
//! what waits from Postgres alone, so it holds however many replicas look
//! and however the thing moved. Requests to talk join them
//! ([`super::needs_talks`]). The person's answer to one is its decision,
//! given as theirs.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use uuid::Uuid;
use workforce_common::channels::desk::DeskPlace;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::Scope;
use workforce_core::policy::PermissionChoice;
use workforce_desk::crew::{By, ItemRefused};
use workforce_desk::floor::{Answer, DecideRef};
use workforce_desk::needs_you::approvals::{
    card_item, card_settled, decided_only, plan_item, plan_settled, Asked, CardAsks, CardRef,
    Decided, PlanRef, Verdict, CARD_KEY, DRAFT_KEY, GRANT_REFUSAL, PLAN_KEY, TALK_KEY,
};
use workforce_desk::needs_you::{default_setting, digest, NeedsFrom, NeedsItem, NeedsState};
use workforce_desk::open_item::{ClosedBy, OpenItem};
use workforce_desk::open_item_store::Opened;
use workforce_desk::phone::speaker;
use workforce_desk::plan::Plan;
use workforce_desk::DeskError;

use super::items::needs_you;
use super::CrewHub;
use crate::approvals::decide::{decide_many, kept_in, DecideError, Decider};
use crate::approvals::store::{ApprovalCard, PendingApproval, PendingApprovalStore};
use crate::serve::AgentService;

/// What a person is told when this hub keeps no approvals to decide.
const NO_APPROVALS: &str = "Approvals aren't kept on this hub.";

/// What a card whose requests `rows` wait is told apart by.
fn waiting_revision(rows: &[PendingApproval]) -> String {
    let mut ids: Vec<&str> = rows.iter().map(|row| row.request_id.as_str()).collect();
    ids.sort_unstable();
    let mut revision = digest(&serde_json::json!(ids));
    revision.truncate(16);
    revision
}

/// A card of grouped asks that waits on the person, and its requests that
/// still wait.
struct Waiting {
    at: CardRef,
    card: ApprovalCard,
    rows: Vec<PendingApproval>,
}

/// The person's pending requests in `store` that are on a card, one
/// [`Waiting`] a card.
fn waiting_cards(store: &dyn PendingApprovalStore, person: &str) -> eyre::Result<Vec<Waiting>> {
    Ok(store
        .pending_for(person, Utc::now())?
        .into_iter()
        .filter_map(|row| {
            let card = row.card.clone()?;
            let at = CardRef::new(
                row.batch.clone()?,
                Uuid::parse_str(&card.message_id).ok()?,
                card.since,
            )?;
            Some((at, card, row))
        })
        .fold(Vec::<Waiting>::new(), |mut cards, (at, card, row)| {
            match cards.iter_mut().find(|w| w.at == at) {
                Some(w) => w.rows.push(row),
                None => cards.push(Waiting {
                    at,
                    card,
                    rows: vec![row],
                }),
            }
            cards
        }))
}

/// How the item of card `at`, nothing of it pending now, closes: from how
/// its requests were decided, and by whom.
fn card_closing(
    store: &dyn PendingApprovalStore,
    person: &str,
    at: &CardRef,
) -> (ClosedBy, String) {
    let rows = store
        .batch(&at.batch, person, at.since, &at.card.to_string())
        .inspect_err(|e| tracing::warn!(batch = %at.batch, error = %e, "a settled card's requests couldn't be read: its item closes as decided elsewhere"))
        .unwrap_or_default();
    let mine = |status: &str| {
        rows.iter()
            .filter(|r| r.status == status && r.resolved_by.as_deref() == Some(person))
            .count()
    };
    let others = rows.iter().any(|r| {
        matches!(r.status.as_str(), "approved" | "denied")
            && r.resolved_by.as_deref().is_some_and(|by| by != person)
    });
    card_settled(mine("approved"), mine("denied"), others)
}

/// What the person is told of a card's request their decision didn't reach.
fn undecided(e: DecideError) -> ItemRefused {
    match e {
        DecideError::Unknown => ItemRefused::Closed,
        DecideError::NotAnApprover => {
            ItemRefused::Cant("Only the people it asks decide it.".into())
        }
        DecideError::NotOffered(why) => ItemRefused::Cant(why.into()),
        DecideError::Failed(e) => {
            tracing::warn!(error = %format!("{e:#}"), "a card's requests couldn't be decided from Needs you");
            ItemRefused::Cant("Your decision couldn't be recorded: try again.".into())
        }
    }
}

/// How a run that asked is said to wait on the person.
fn waits_of(name: &str, row: &PendingApproval) -> String {
    match &row.source {
        Some(source) => format!("{name} waits on your answer ({}).", source.said()),
        None => format!("{name} waits on your answer."),
    }
}

impl CrewHub {
    /// Whether the person's Needs you list carries what waits on them from
    /// agents: then each approval card's and plan's item popup is the one
    /// alert of it, and the card's own delivery is quiet.
    pub(crate) async fn carries_approvals(&self) -> bool {
        self.needs_sources_now()
            .await
            .into_iter()
            .find(|s| s.from == NeedsFrom::Agents)
            .unwrap_or_else(|| default_setting(NeedsFrom::Agents))
            .enabled
    }

    /// The approvals this hub keeps.
    fn approvals(&self) -> Option<Arc<dyn PendingApprovalStore>> {
        kept_in(&self.state.registry).ok().map(|(_, store)| store)
    }

    /// Keeps the person's approval, plan, request-to-talk and Slack draft
    /// items in step with what waits on them: an item for each that waits
    /// and has none, and each whose thing no longer waits closed, its
    /// popups settled. How many it opened.
    pub(crate) async fn sync_approvals(&self) -> usize {
        let Some(person) = self.person(None) else {
            return 0;
        };
        let store = self.desk.store();
        let open: Vec<OpenItem> = match (
            store.items_keyed_from(CARD_KEY).await,
            store.items_keyed_from(PLAN_KEY).await,
            store.items_keyed_from(TALK_KEY).await,
            store.items_keyed_from(DRAFT_KEY).await,
        ) {
            (Ok(cards), Ok(plans), Ok(talks), Ok(drafts)) => cards
                .into_iter()
                .chain(plans)
                .chain(talks)
                .chain(drafts)
                .filter(|i| decided_only(&i.dedupe_key))
                .collect(),
            (Err(e), _, _, _) | (_, Err(e), _, _) | (_, _, Err(e), _) | (_, _, _, Err(e)) => {
                tracing::warn!(error = %format!("{e:#}"), "the approval items couldn't be read: the next look syncs them");
                return 0;
            }
        };
        if !self.carries_approvals().await {
            if !open.is_empty() {
                self.close_unlooked(NeedsFrom::Agents, &open.iter().collect::<Vec<_>>())
                    .await;
                self.needs_moved().await;
            }
            return 0;
        }
        let cards = match self.approvals() {
            Some(approvals) => match waiting_cards(approvals.as_ref(), &person) {
                Ok(waiting) => Some((approvals, waiting)),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "the person's pending approvals couldn't be read: the next look syncs them");
                    return 0;
                }
            },
            None => None,
        };
        let plans = match store.plans(None).await {
            Ok(plans) => plans,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the plans couldn't be read to sync their items: the next look syncs them");
                return 0;
            }
        };
        let mut closed = 0;
        for item in &open {
            let closing = match Decided::of(&item.dedupe_key) {
                Some(Decided::Card(at)) => cards
                    .as_ref()
                    .filter(|(_, waiting)| !waiting.iter().any(|w| w.at == at))
                    .map(|(approvals, _)| card_closing(approvals.as_ref(), &person, &at)),
                Some(Decided::Plan(at)) => plan_settled(plans.iter().find(|p| p.id == at.id), at),
                Some(Decided::Talk(_) | Decided::Draft(_)) | None => None,
            };
            let Some((by, why)) = closing else {
                continue;
            };
            match store.item_close(item.id, by, &why).await {
                Ok(Some(_)) => closed += 1,
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(item = %item.id, error = %format!("{e:#}"), "an approval item whose thing no longer waits wasn't closed: the next look closes it");
                }
            }
        }
        let kept: HashSet<&str> = open.iter().map(|i| i.dedupe_key.as_str()).collect();
        let mut opened = 0;
        for w in cards
            .iter()
            .flat_map(|(_, waiting)| waiting)
            .filter(|w| !kept.contains(w.at.key().as_str()))
        {
            opened += usize::from(self.open_card(&person, w).await);
        }
        for p in plans.iter().filter(|p| {
            let at = PlanRef {
                id: p.id,
                revision: p.revision,
            };
            p.awaiting() && !kept.contains(at.key().as_str())
        }) {
            opened += usize::from(self.open_plan(p).await);
        }
        let talks: Vec<&OpenItem> = open
            .iter()
            .filter(|i| matches!(Decided::of(&i.dedupe_key), Some(Decided::Talk(_))))
            .collect();
        let (talks_opened, talks_closed) = match crate::agent_talks::installed() {
            Some(store) => self.sync_talks(&store, &person, &talks).await,
            None => (0, 0),
        };
        let drafts: Vec<&OpenItem> = open
            .iter()
            .filter(|i| matches!(Decided::of(&i.dedupe_key), Some(Decided::Draft(_))))
            .collect();
        let (drafts_opened, drafts_closed) = match crate::slack_reading::installed() {
            Some(reader) => self.sync_drafts(&reader, &person, &drafts).await,
            None => (0, 0),
        };
        opened += talks_opened + drafts_opened;
        closed += talks_closed + drafts_closed;
        if opened + closed > 0 {
            self.needs_moved().await;
        }
        opened
    }

    /// Opens card `w`'s item for `person`, kept by the boss whose chat the
    /// card is in, else the one its agent answers to, else the main boss:
    /// whether it was new.
    async fn open_card(&self, person: &str, w: &Waiting) -> bool {
        let Some(row) = w
            .rows
            .iter()
            .find(|r| r.request_id == w.card.opener)
            .or(w.rows.first())
        else {
            return false;
        };
        let Some((boss, _)) = self
            .overseer_named(&w.card.agent)
            .or_else(|| self.answers_to(&row.agent_id))
            .or_else(|| self.overseer_for(&Scope::Ungrouped))
        else {
            return false;
        };
        let (name, view) = crate::approvals::card::shown(&self.state.registry, row);
        let title = format!("{name} wants to {}", view.action.sentence(1));
        let what = crate::approvals::card::asking(&name, &view, row, None);
        let asked = Asked {
            title: &title,
            what: &what,
            source: &name,
            waits: waits_of(&name, row),
        };
        let asks = match crate::approvals::grant::Ask::of_row(row) {
            Some(ask) if ask.reads_bank() => CardAsks::Bank,
            Some(_) => CardAsks::Grant {
                everyone: crate::authz::is_admin(&boss, person),
            },
            None => CardAsks::Requests,
        };
        match self
            .desk
            .store()
            .item_open(&card_item(boss.agent_id.as_str(), &w.at, &asked, asks))
            .await
        {
            Ok(Opened::New(i)) => {
                self.say_card(&boss, person, &i, &w.card).await;
                true
            }
            Ok(Opened::Again(_)) => false,
            Err(e) => {
                tracing::warn!(batch = %w.at.batch, error = %format!("{e:#}"), "a card of approvals wasn't kept in the person's list: the next look keeps it");
                false
            }
        }
    }

    /// Says card item `i` to `person`: a card in its boss's DM is its card
    /// already, so it is the item's anchor and its popup goes on its own;
    /// one elsewhere gets the item's own card in the boss's DM.
    async fn say_card(
        &self,
        boss: &Arc<AgentService>,
        person: &str,
        i: &OpenItem,
        card: &ApprovalCard,
    ) {
        let in_dm = card.agent == boss.agent_id.as_str()
            && card.channel == DESK_CHANNEL
            && matches!(card.place, DeskPlace::Dm { thread: None });
        match in_dm {
            true => {
                self.anchor(i.id, &card.message_id).await;
                self.send_opening(boss, person, i).await;
            }
            false => {
                self.post_item(boss.agent_id.as_str(), i, needs_you(i), Vec::new())
                    .await;
            }
        }
    }

    /// The person of `boss`'s DM and the message of plan `p`'s card at its
    /// revision now there, when one is: posted since the plan was made.
    async fn plan_card(&self, boss: &AgentService, p: &Plan) -> Option<(String, String)> {
        let person = self.person(Some(boss))?;
        let sessions = &boss.sessions;
        let head = sessions.find(DESK_CHANNEL, &person).ok().flatten()?;
        let ids: Vec<String> = sessions
            .get(&head.id)
            .ok()
            .flatten()?
            .messages
            .into_iter()
            .filter(|m| m.timestamp >= p.created_at)
            .map(|m| m.id)
            .collect();
        let extras = self
            .desk
            .store()
            .extras(&ids)
            .await
            .inspect_err(|e| tracing::warn!(plan = %p.id, error = %format!("{e:#}"), "a plan's card couldn't be looked for in its boss's DM: its item gets its own"))
            .ok()?;
        ids.into_iter()
            .rev()
            .find(|id| {
                extras
                    .get(id)
                    .and_then(|e| e.plan.as_ref())
                    .is_some_and(|m| m.id == p.id && m.revision == p.revision)
            })
            .map(|card| (person, card))
    }

    /// Opens plan `p`'s item at its revision now, in the Floor's words for
    /// it: the plan's card in its boss's DM is its card when it is there,
    /// its popup going on its own; else the item's own card is posted
    /// there. Whether it was new.
    async fn open_plan(&self, p: &Plan) -> bool {
        let Some((boss, _)) = self.overseer_named(&p.boss) else {
            return false;
        };
        let at = Answer::Decide {
            at: DecideRef::Plan {
                plan: p.id,
                revision: p.revision,
            },
        };
        let Some(need) = self.desk.plan_needs().into_iter().find(|n| n.answer == at) else {
            return false;
        };
        let boss_name = need.who.name.as_str();
        let waits = match p.approved_revision {
            None => format!("{boss_name}'s plan waits on your go-ahead."),
            Some(_) => format!("A change to {boss_name}'s plan waits on your go-ahead."),
        };
        let what = need.why.clone().unwrap_or_else(|| p.goal.clone());
        let asked = Asked {
            title: &need.ask,
            what: &what,
            source: boss_name,
            waits,
        };
        match self.desk.store().item_open(&plan_item(p, &asked)).await {
            Ok(Opened::New(i)) => {
                match self.plan_card(&boss, p).await {
                    Some((person, card)) => {
                        self.anchor(i.id, &card).await;
                        self.send_opening(&boss, &person, &i).await;
                    }
                    None => {
                        self.post_item(boss.agent_id.as_str(), &i, needs_you(&i), Vec::new())
                            .await;
                    }
                }
                true
            }
            Ok(Opened::Again(_)) => false,
            Err(e) => {
                tracing::warn!(plan = %p.id, error = %format!("{e:#}"), "a plan waiting on the person wasn't kept in their list: the next look keeps it");
                false
            }
        }
    }

    /// The person's `answer` to an item decided only by its own decisions,
    /// about `decided`: given as theirs, then the item settled from what
    /// was decided. Refused when a card has other requests waiting than when
    /// it was read at revision `seen`.
    pub(super) async fn decide_item(
        &self,
        decided: &Decided,
        answer: &str,
        seen: Option<&str>,
    ) -> Result<String, ItemRefused> {
        let verdict = decided
            .verdict(answer)
            .ok_or_else(|| ItemRefused::Cant(decided.refusal().into()))?;
        let given = match decided {
            Decided::Card(at) => self.decide_card(at, verdict, seen).await,
            Decided::Plan(at) => {
                self.decide_plan_item(*at, verdict == Verdict::Approve)
                    .await
            }
            Decided::Talk(at) => self.decide_talk(*at, verdict).await,
            Decided::Draft(at) => self.decide_draft(*at, verdict).await,
        };
        self.sync_approvals().await;
        given.map(|()| "Sent.".into())
    }

    /// `item`'s revision, with that of its card's requests still waiting
    /// when it is one: another may join the card with no word of it changed.
    pub(super) fn with_waiting(&self, item: &NeedsItem) -> String {
        match &item.approval {
            Some(card) if matches!(item.state, NeedsState::Open | NeedsState::Snoozed) => {
                let rows = self.card_waiting(card).unwrap_or_default();
                format!("{}{}", item.revision, waiting_revision(&rows))
            }
            _ => item.revision.clone(),
        }
    }

    /// Card `at`'s requests that still wait on the person.
    pub(super) fn card_waiting(&self, at: &CardRef) -> Result<Vec<PendingApproval>, ItemRefused> {
        let (Some(person), Some(store)) = (self.person(None), self.approvals()) else {
            return Err(ItemRefused::Cant(NO_APPROVALS.into()));
        };
        let rows = store
            .batch(&at.batch, &person, at.since, &at.card.to_string())
            .map_err(|e| ItemRefused::Cant(Self::item_err(eyre::eyre!("{e}"))))?;
        Ok(rows
            .into_iter()
            .filter(PendingApproval::is_pending)
            .collect())
    }

    /// Card `at`'s requests that still wait, each allowed once or denied,
    /// as the person; a skill's grant ask allowed, for everyone too, or not.
    /// Each answers only the card it is offered on.
    async fn decide_card(
        &self,
        at: &CardRef,
        verdict: Verdict,
        seen: Option<&str>,
    ) -> Result<(), ItemRefused> {
        let Some(person) = self.person(None) else {
            return Err(ItemRefused::Cant(NO_APPROVALS.into()));
        };
        let rows = self.card_waiting(at)?;
        if seen.is_some_and(|seen| !seen.ends_with(&waiting_revision(&rows))) {
            return Err(ItemRefused::Reworded);
        }
        // Checked again on the very requests decided here: another may have
        // joined the card since.
        if speaker().is_some() && !matches!(verdict, Verdict::Deny | Verdict::No) {
            crate::desk_phones::approvals::undoable(&self.state.registry, &rows)
                .map_err(|refused| ItemRefused::Cant(refused.said().into()))?;
        }
        let grant = |row: &PendingApproval| row.tool_name == crate::approvals::grant::TOOL;
        let decisions: Vec<(String, PermissionChoice)> = rows
            .iter()
            .map(|row| {
                let choice = match (verdict, grant(row)) {
                    (Verdict::Approve, false) | (Verdict::Allow, true) => {
                        PermissionChoice::AllowOnce
                    }
                    (Verdict::Deny, false) | (Verdict::No, true) => PermissionChoice::DenyOnce,
                    (Verdict::ForEveryone, true) => PermissionChoice::AllowAlways,
                    _ => return None,
                };
                Some((row.request_id.clone(), choice))
            })
            .collect::<Option<_>>()
            .ok_or_else(|| {
                ItemRefused::Cant(
                    match rows.iter().any(grant) {
                        true => GRANT_REFUSAL,
                        false => Decided::Card(at.clone()).refusal(),
                    }
                    .into(),
                )
            })?;
        if decisions.is_empty() {
            return Err(ItemRefused::Closed);
        }
        let decided = decide_many(&self.state.registry, &decisions, Decider::Person(&person))
            .await
            .map_err(|_| ItemRefused::Cant(NO_APPROVALS.into()))?;
        match decided.iter().any(Result::is_ok) {
            true => Ok(()),
            false => Err(decided
                .into_iter()
                .find_map(Result::err)
                .map_or(ItemRefused::Closed, undecided)),
        }
    }

    /// Plan `at` approved, or its change turned down, as the person; a
    /// turning down that leaves it waiting (its first revision) is refused.
    async fn decide_plan_item(&self, at: PlanRef, allow: bool) -> Result<(), ItemRefused> {
        let detail = self
            .desk
            .decide_plan(at.id, at.revision, allow, None, &By::you())
            .await
            .map_err(|e| match e {
                DeskError::NotFound => ItemRefused::NotFound,
                e => ItemRefused::Cant(e.to_string()),
            })?;
        let plan = &detail.summary.plan;
        match plan.awaiting() && plan.revision == at.revision {
            true => Err(ItemRefused::Cant(Decided::Plan(at).refusal().into())),
            false => Ok(()),
        }
    }
}
