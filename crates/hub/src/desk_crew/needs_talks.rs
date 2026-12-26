//! Requests to talk in the person's Needs you list (DW-1020 §6): each talk
//! of an agent's that waits on their OK is an item, kept in step with the
//! talks in Postgres alone, as approvals and plans are. Answering it is the
//! person's decision, given as theirs.

use std::collections::HashSet;

use chrono::{TimeDelta, Utc};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::Scope as Group;
use workforce_desk::crew::ItemRefused;
use workforce_desk::needs_you::approvals::{
    talk_item, talk_settled, Asked, Decided, TalkRef, TalkSettled, Verdict,
};
use workforce_desk::open_item::OpenItem;
use workforce_desk::open_item_store::Opened;

use super::items::needs_you;
use super::CrewHub;
use crate::agent_talks::{Choice, PgTalks, Scope, Talk, TalkError, TalkState};
use crate::serve::AgentService;

/// How long a request's own line in its agent's DM is waited for before
/// its item gets a card of its own.
const LINE_WAITS: TimeDelta = TimeDelta::minutes(1);

/// What a person is told when this hub keeps no talks to decide.
const NO_TALKS: &str = "Talks between agents aren't kept on this hub.";

/// Where `talk`, no longer asking (none when it is gone), went.
fn settled_of(talk: Option<&Talk>) -> Option<TalkSettled> {
    let Some(talk) = talk else {
        return Some(TalkSettled::Gone);
    };
    match (talk.state, talk.scope) {
        (TalkState::Asking, _) => None,
        (TalkState::Declined, _) => Some(TalkSettled::Declined),
        (TalkState::Lapsed, _) => Some(TalkSettled::Lapsed),
        (_, Some(Scope::Once)) => Some(TalkSettled::AllowedOnce),
        (_, Some(_)) => Some(TalkSettled::AllowedPair),
        (_, None) => Some(TalkSettled::Lapsed),
    }
}

/// Where `person`'s talk `at`, no longer asking, went; none when it can't
/// be read now.
async fn talk_now(talks: &PgTalks, person: &str, at: TalkRef) -> Option<TalkSettled> {
    match talks.talk(person, at.id, i32::MAX, Utc::now()).await {
        Ok((talk, _)) => settled_of(Some(&talk)),
        Err(TalkError::NotFound) => settled_of(None),
        Err(e) => {
            tracing::warn!(talk = %at.id, error = %format!("{e:#}"), "a request to talk couldn't be read to settle its item: the next look settles it");
            None
        }
    }
}

/// The message of `talk`'s request line in `boss`'s DM with `person`, when
/// it is there.
fn talk_line(boss: &AgentService, person: &str, talk: &Talk) -> Option<String> {
    let sessions = &boss.sessions;
    let head = sessions.find(DESK_CHANNEL, person).ok().flatten()?;
    sessions
        .get(&head.id)
        .ok()
        .flatten()?
        .messages
        .into_iter()
        .rev()
        .find(|m| m.desk.as_ref().is_some_and(|d| d.talk == Some(talk.id)))
        .map(|m| m.id)
}

/// What the person is told of a decision that didn't take.
fn undecided(e: TalkError) -> ItemRefused {
    match e {
        TalkError::NotFound | TalkError::Settled(_) => ItemRefused::Closed,
        TalkError::Unlinked => ItemRefused::Cant(
            "Its hub isn't linked yet: allow it on its card in Desk, which links it first.".into(),
        ),
        TalkError::Refused(why) => ItemRefused::Cant(why.into()),
        TalkError::NotOffered(why) => ItemRefused::Cant(why.words().into()),
        e => {
            tracing::warn!(error = %format!("{e:#}"), "a request to talk couldn't be decided from Needs you");
            ItemRefused::Cant("Your decision couldn't be recorded: try again.".into())
        }
    }
}

impl CrewHub {
    /// Keeps `person`'s request-to-talk items in step with their `talks`:
    /// those of `open` whose talk no longer asks closed, and one opened for
    /// each asking talk that has none. How many it opened and closed.
    pub(super) async fn sync_talks(
        &self,
        talks: &PgTalks,
        person: &str,
        open: &[&OpenItem],
    ) -> (usize, usize) {
        let now = Utc::now();
        let asking: Vec<Talk> = match talks.talks(person, true, now).await {
            Ok(live) => live
                .into_iter()
                .map(|v| v.talk)
                .filter(|t| t.state == TalkState::Asking)
                .collect(),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the person's requests to talk couldn't be read: the next look syncs them");
                return (0, 0);
            }
        };
        let mut closed = 0;
        for (item, at) in open.iter().filter_map(|i| Some((i, talk_ref(i)?))) {
            if asking.iter().any(|t| t.id == at.id) {
                continue;
            }
            let Some(settled) = talk_now(talks, person, at).await else {
                continue;
            };
            let (by, why) = talk_settled(settled);
            match self.desk.store().item_close(item.id, by, &why).await {
                Ok(Some(_)) => closed += 1,
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(item = %item.id, error = %format!("{e:#}"), "a request to talk's item wasn't closed: the next look closes it");
                }
            }
        }
        let kept: HashSet<&str> = open.iter().map(|i| i.dedupe_key.as_str()).collect();
        let mut opened = 0;
        for talk in asking
            .iter()
            .filter(|t| !kept.contains(TalkRef { id: t.id }.key().as_str()))
        {
            opened += usize::from(self.open_talk(person, talk).await);
        }
        (opened, closed)
    }

    /// Opens asking `talk`'s item for `person`, kept by its agent when that
    /// is a boss, else the boss it answers to, else the main boss: whether
    /// it was new. A boss's own request is anchored on its line in their
    /// DM, which is waited for a while; any other gets the item's card.
    async fn open_talk(&self, person: &str, talk: &Talk) -> bool {
        let Some((boss, _)) = self
            .answers_to(&talk.agent)
            .or_else(|| self.overseer_for(&Group::Ungrouped))
        else {
            return false;
        };
        let own = boss.agent_id.as_str() == talk.agent;
        let line = match own {
            true => talk_line(&boss, person, talk),
            false => None,
        };
        if own && line.is_none() && Utc::now() < talk.created_at + LINE_WAITS {
            return false;
        }
        let name = self
            .state
            .registry
            .get(&talk.agent)
            .map_or_else(|| talk.agent.clone(), |s| super::name_of(&s));
        let title = format!("{name} wants to talk to {} on {}", talk.peer, talk.hub);
        let what = match talk.shares.as_slice() {
            [] => format!("About: {}", talk.purpose),
            shares => format!(
                "About: {}\nIt would share: {}",
                talk.purpose,
                shares.join(", ")
            ),
        };
        let asked = Asked {
            title: &title,
            what: &what,
            source: &name,
            waits: format!("{name} waits on your OK to talk to {}.", talk.peer),
        };
        let new = talk_item(boss.agent_id.as_str(), TalkRef { id: talk.id }, &asked);
        match self.desk.store().item_open(&new).await {
            Ok(Opened::New(i)) => {
                match line {
                    Some(line) => {
                        self.anchor(i.id, &line).await;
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
                tracing::warn!(talk = %talk.id, error = %format!("{e:#}"), "a request to talk wasn't kept in the person's list: the next look keeps it");
                false
            }
        }
    }

    /// The person's `verdict` on request to talk `at`, in the hub's talks.
    pub(super) async fn decide_talk(
        &self,
        at: TalkRef,
        verdict: Verdict,
    ) -> Result<(), ItemRefused> {
        let talks =
            crate::agent_talks::installed().ok_or_else(|| ItemRefused::Cant(NO_TALKS.into()))?;
        self.decide_talk_in(&talks, at, verdict).await
    }

    /// The person's `verdict` on request to talk `at` in `talks`, given as
    /// theirs: allowing needs its hub linked. Their Desks are told and the
    /// talks woken.
    pub(super) async fn decide_talk_in(
        &self,
        talks: &PgTalks,
        at: TalkRef,
        verdict: Verdict,
    ) -> Result<(), ItemRefused> {
        let person = self
            .person(None)
            .ok_or_else(|| ItemRefused::Cant(NO_TALKS.into()))?;
        let choice = match verdict {
            Verdict::Allow => Choice::Once,
            Verdict::ForThePair => Choice::Pair,
            Verdict::No => Choice::No,
            Verdict::Approve | Verdict::Deny | Verdict::ForEveryone => {
                return Err(ItemRefused::Cant(Decided::Talk(at).refusal().into()))
            }
        };
        crate::agent_talks::decide(&self.state, &self.desk, talks, &person, at.id, choice, None)
            .await
            .map_err(undecided)?;
        crate::agent_talks::decided(&person).await;
        Ok(())
    }
}

/// The request to talk item `i` is about, when it is one.
fn talk_ref(i: &OpenItem) -> Option<TalkRef> {
    match Decided::of(&i.dedupe_key)? {
        Decided::Talk(at) => Some(at),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_talks::NotOffered;

    /// A yes its hub wouldn't take leaves the request open, and says why.
    #[test]
    fn a_yes_the_other_hub_wont_take_says_why_and_stays() {
        let why = NotOffered::TakesNoTalks;
        assert!(matches!(
            undecided(TalkError::NotOffered(why)),
            ItemRefused::Cant(said) if said == why.words()
        ));
    }
}
