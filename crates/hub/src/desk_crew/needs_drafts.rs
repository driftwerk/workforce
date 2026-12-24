//! Slack drafts in the person's Needs you list (DW-1020 §2.4): each draft
//! an agent keeps for them to post is an item, kept in step with the drafts
//! in Postgres alone, as requests to talk are. Answering it is the person's
//! own Send or Don't send, given as theirs; editing it is done on its card.

use std::collections::HashSet;

use chrono::{TimeDelta, Utc};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::Scope as Group;
use workforce_desk::crew::{one_line, ItemRefused};
use workforce_desk::needs_you::approvals::{
    draft_item, draft_settled, Asked, Decided, DraftRef, DraftSettled, Verdict,
};
use workforce_desk::open_item::OpenItem;
use workforce_desk::open_item_store::Opened;

use super::items::needs_you;
use super::CrewHub;
use crate::serve::AgentService;
use crate::slack_reading::sending::{Draft, DraftState, Voice};
use crate::slack_reading::{Answer, Answered, Reader};

/// How long a draft's own card in its agent's DM is waited for before its
/// item gets a card of its own.
const CARD_WAITS: TimeDelta = TimeDelta::minutes(1);

/// The most of a draft's text its item shows.
const SHOWN: usize = 300;

/// What a person is told when this hub keeps no Slack drafts.
const NO_DRAFTS: &str = "Slack drafts aren't kept on this hub.";

/// Where a draft, no longer waiting (none when it is gone), went; none
/// while it waits or is being sent.
fn settled_of(draft: Option<&Draft>) -> Option<DraftSettled> {
    let Some(draft) = draft else {
        return Some(DraftSettled::Gone);
    };
    match draft.state {
        DraftState::Held | DraftState::Sending => None,
        DraftState::Sent => Some(DraftSettled::Sent),
        DraftState::Discarded => Some(DraftSettled::Discarded),
        DraftState::Unsure => Some(DraftSettled::Unsure),
    }
}

/// The message of `draft`'s card in `boss`'s DM with `person`, when it is
/// there.
fn draft_card(boss: &AgentService, person: &str, draft: &Draft) -> Option<String> {
    let sessions = &boss.sessions;
    let head = sessions.find(DESK_CHANNEL, person).ok().flatten()?;
    sessions
        .get(&head.id)
        .ok()
        .flatten()?
        .messages
        .into_iter()
        .rev()
        .find(|m| m.desk.as_ref().is_some_and(|d| d.draft == Some(draft.id)))
        .map(|m| m.id)
}

/// The draft item `i` is about, when it is one.
fn draft_ref(i: &OpenItem) -> Option<DraftRef> {
    match Decided::of(&i.dedupe_key)? {
        Decided::Draft(at) => Some(at),
        _ => None,
    }
}

impl CrewHub {
    /// Keeps `person`'s draft items in step with their drafts in `reader`:
    /// those of `open` whose draft no longer waits closed, and one opened
    /// for each waiting draft that has none. How many it opened and closed.
    pub(super) async fn sync_drafts(
        &self,
        reader: &Reader,
        person: &str,
        open: &[&OpenItem],
    ) -> (usize, usize) {
        let held = match reader.store().waiting_drafts(person).await {
            Ok(held) => held,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the person's Slack drafts couldn't be read: the next look syncs them");
                return (0, 0);
            }
        };
        let mut closed = 0;
        for (item, at) in open.iter().filter_map(|i| Some((i, draft_ref(i)?))) {
            if held.iter().any(|d| d.id == at.id) {
                continue;
            }
            let settled = match reader.store().draft(person, at.id).await {
                Ok(draft) => settled_of(draft.as_ref()),
                Err(e) => {
                    tracing::warn!(draft = %at.id, error = %format!("{e:#}"), "a Slack draft couldn't be read to settle its item: the next look settles it");
                    None
                }
            };
            let Some(settled) = settled else {
                continue;
            };
            let (by, why) = draft_settled(settled);
            match self.desk.store().item_close(item.id, by, &why).await {
                Ok(Some(_)) => closed += 1,
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(item = %item.id, error = %format!("{e:#}"), "a Slack draft's item wasn't closed: the next look closes it");
                }
            }
        }
        let kept: HashSet<&str> = open.iter().map(|i| i.dedupe_key.as_str()).collect();
        let mut opened = 0;
        for draft in held
            .iter()
            .filter(|d| !kept.contains(DraftRef { id: d.id }.key().as_str()))
        {
            opened += usize::from(self.open_draft(person, draft).await);
        }
        (opened, closed)
    }

    /// Opens waiting `draft`'s item for `person`, kept by its agent when
    /// that is a boss, else the boss it answers to, else the main boss:
    /// whether it was new. A boss's own draft is anchored on its card in
    /// their DM, which is waited for a while; any other gets the item's
    /// card.
    async fn open_draft(&self, person: &str, draft: &Draft) -> bool {
        let Some((boss, _)) = self
            .answers_to(&draft.agent)
            .or_else(|| self.overseer_for(&Group::Ungrouped))
        else {
            return false;
        };
        let own = boss.agent_id.as_str() == draft.agent;
        let card = match own {
            true => draft_card(&boss, person, draft),
            false => None,
        };
        if own && card.is_none() && Utc::now() < draft.created_at + CARD_WAITS {
            return false;
        }
        let name = self
            .state
            .registry
            .get(&draft.agent)
            .map_or_else(|| draft.agent.clone(), |s| super::name_of(&s));
        let voice = match draft.voice {
            Voice::Person => "as you".to_string(),
            Voice::Agent => format!("as {name}"),
        };
        let title = format!(
            "{name} wants to post to {} in {}, {voice}",
            draft.target_name, draft.workspace
        );
        let what = one_line(&draft.text, SHOWN);
        let asked = Asked {
            title: &title,
            what: &what,
            source: &name,
            waits: format!("{name} waits on your OK to post it."),
        };
        let new = draft_item(boss.agent_id.as_str(), DraftRef { id: draft.id }, &asked);
        match self.desk.store().item_open(&new).await {
            Ok(Opened::New(i)) => {
                match card {
                    Some(card) => {
                        self.anchor(i.id, &card).await;
                        self.send_opening(&boss, person, &i).await;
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
                tracing::warn!(draft = %draft.id, error = %format!("{e:#}"), "a Slack draft wasn't kept in the person's list: the next look keeps it");
                false
            }
        }
    }

    /// The person's `verdict` on draft `at`, in the hub's drafts.
    pub(super) async fn decide_draft(
        &self,
        at: DraftRef,
        verdict: Verdict,
    ) -> Result<(), ItemRefused> {
        let reader =
            crate::slack_reading::installed().ok_or_else(|| ItemRefused::Cant(NO_DRAFTS.into()))?;
        self.decide_draft_in(&reader, at, verdict).await
    }

    /// The person's `verdict` on draft `at` in `reader`, given as theirs:
    /// sent as it is, or not. A send Slack refused says why, its draft
    /// waiting again.
    pub(super) async fn decide_draft_in(
        &self,
        reader: &Reader,
        at: DraftRef,
        verdict: Verdict,
    ) -> Result<(), ItemRefused> {
        let person = self
            .person(None)
            .ok_or_else(|| ItemRefused::Cant(NO_DRAFTS.into()))?;
        let answer = match verdict {
            Verdict::Approve => Answer::Send {
                text: None,
                always: false,
            },
            Verdict::No => Answer::Discard,
            Verdict::Deny | Verdict::Allow | Verdict::ForEveryone | Verdict::ForThePair => {
                return Err(ItemRefused::Cant(Decided::Draft(at).refusal().into()))
            }
        };
        match reader.answer(&self.state, &person, at.id, answer).await {
            Ok(Answered::Moved(Draft {
                state: DraftState::Held,
                why: Some(why),
                ..
            })) => Err(ItemRefused::Cant(why)),
            Ok(Answered::Moved(_)) => Ok(()),
            Ok(Answered::Settled(_) | Answered::Gone) => Err(ItemRefused::Closed),
            Err(e) => {
                tracing::warn!(draft = %at.id, error = %format!("{e:#}"), "a Slack draft couldn't be answered from Needs you");
                Err(ItemRefused::Cant(
                    "Your answer couldn't be recorded: try again.".into(),
                ))
            }
        }
    }
}
