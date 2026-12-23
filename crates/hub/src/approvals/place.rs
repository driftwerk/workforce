//! Where a routed approval is asked on Desk, and of whom.
//!
//! A request a person makes in a live Desk turn is asked in that turn's
//! conversation. One from work nobody attends (a job, a monitor, a webhook,
//! a remote caller) opens where its agent's `[sentinel] asks_in` says: the
//! chat of the person's boss on this hub (`boss`, the default), else the
//! agent's own chat, the conversation the work reports to or its DM. With
//! no Desk on the hub it is asked on the Floor alone.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget, DESK_CHANNEL};
use workforce_common::sentinel_asks::AsksIn;
use workforce_common::settings::OwnerType;

use super::store::{ApprovalCard, PendingApproval};
use crate::desk_surface::Stamp;
use crate::serve::AgentService;

/// Where a request is asked.
#[derive(Clone)]
pub(crate) enum Place {
    /// On a card in the Desk conversation the run that asked was had in.
    Conversation(DeskTarget),
    /// On a card in a chat no run of its was had in: `outbox`'s agent's
    /// conversation with the person at `target`, a boss's when `boss`
    /// weighs how it notifies them.
    Chat {
        outbox: Arc<AgentService>,
        target: DeskTarget,
        boss: Option<Stamp>,
    },
    /// Nowhere on Desk but its Floor.
    Floor,
}

impl Place {
    /// The place as a batch's id says it: the conversation of the agent
    /// whose card it is (`agent`'s own, or the chat's), or the Floor.
    pub(crate) fn key(&self, agent: &str) -> String {
        match self {
            Self::Conversation(target) => format!("{agent}:{}", target.channel),
            Self::Chat { outbox, target, .. } => {
                format!("{}:{}", outbox.agent_id.as_str(), target.channel)
            }
            Self::Floor => "floor".to_string(),
        }
    }
}

/// A boss's chat with the person: the boss, its conversation with them,
/// and how what needs them is weighed there now.
pub(crate) struct BossChat {
    pub boss: Arc<AgentService>,
    pub target: DeskTarget,
    pub stamp: Stamp,
}

/// What places a request.
pub(crate) struct Facts {
    /// The live, attended Desk turn's conversation it was made in.
    pub attended: Option<DeskTarget>,
    pub asks_in: AsksIn,
    /// The person's boss's chat on this hub, unless the agent is its own.
    pub boss: Option<BossChat>,
    /// The agent itself, and its own chat with the person on a hub with
    /// Desk.
    pub agent: Arc<AgentService>,
    pub own: Option<DeskTarget>,
}

/// Where `facts` place a request.
pub(crate) fn place(facts: Facts) -> Place {
    match facts {
        Facts {
            attended: Some(target),
            ..
        } => Place::Conversation(target),
        Facts {
            asks_in: AsksIn::Boss,
            boss:
                Some(BossChat {
                    boss,
                    target,
                    stamp,
                }),
            ..
        } => Place::Chat {
            outbox: boss,
            target,
            boss: Some(stamp),
        },
        Facts {
            agent,
            own: Some(target),
            ..
        } => Place::Chat {
            outbox: agent,
            target,
            boss: None,
        },
        Facts { own: None, .. } => Place::Floor,
    }
}

/// Who on Desk is asked `row`, routed to `approvers`, of an agent owned by
/// `owner`: its requester when they are a person who approves it, else the
/// agent's owner when they approve it (a run as no one is routed to them).
/// None when no person approves it.
pub(crate) fn asked(
    row: &PendingApproval,
    approvers: &[String],
    owner: Option<&str>,
) -> Option<String> {
    std::iter::once(row.requester_id.as_str())
        .chain(owner)
        .filter(|id| approvers.iter().any(|a| a == id))
        .find_map(super::router::person)
}

/// The person who owns `service`'s agent, when one does.
pub(crate) fn owner_of(service: &AgentService) -> Option<String> {
    match service.effective_owner() {
        (Some(owner), OwnerType::User) => Some(owner),
        _ => None,
    }
}

/// The person's DM with an agent.
fn dm() -> DeskTarget {
    DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false)
}

/// Where `row` of `svc`'s agent is asked of `person`, its run answering to
/// `desk`.
pub(crate) async fn placed(
    svc: &Arc<AgentService>,
    row: &PendingApproval,
    person: &str,
    desk: Option<&DeskScope>,
) -> Place {
    let theirs = desk.filter(|_| person == row.requester_id);
    let attended = theirs
        .filter(|scope| scope.attended)
        .map(|scope| scope.target.clone());
    let own = svc.config.desk.enabled.then(|| {
        theirs
            .filter(|scope| !scope.attended)
            .map_or_else(dm, |scope| scope.target.clone())
    });
    let asks_in = crate::sentinel_asks::sentinel(svc).await.asks_in;
    let boss = match (&attended, asks_in) {
        (None, AsksIn::Boss) => boss_chat(svc, person, Utc::now()),
        _ => None,
    };
    place(Facts {
        attended,
        asks_in,
        boss,
        agent: Arc::clone(svc),
        own,
    })
}

/// How `card`, a boss chat's for an ask of `asker`'s agent, notifies at
/// `now`: as that boss's cadence weighs what needs the person, when its
/// chat is still where the ask would open.
pub(crate) fn restamp(
    asker: &AgentService,
    card: &ApprovalCard,
    now: DateTime<Utc>,
) -> Option<Stamp> {
    boss_chat(asker, &card.owner, now)
        .filter(|chat| {
            chat.boss.agent_id.as_str() == card.agent && chat.target.channel == card.channel
        })
        .map(|chat| chat.stamp)
}

/// The chat of `person`'s boss on this hub for `svc`'s agent: the crew's
/// boss it answers to, else a boss reached through the person's live boss
/// links.
fn boss_chat(svc: &AgentService, person: &str, now: DateTime<Utc>) -> Option<BossChat> {
    let agent = svc.agent_id.as_str();
    #[cfg(feature = "postgres")]
    let crew =
        crate::desk_crew::for_agent(svc).and_then(|(crew, _)| crew.boss_chat(agent, person, now));
    #[cfg(not(feature = "postgres"))]
    let crew = None;
    crew.or_else(|| {
        crate::boss_links::tools::hub().and_then(|state| {
            crate::boss_links::conversation::boss_chat(&state, agent, person, now)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(channel: &str) -> DeskTarget {
        DeskTarget {
            place: DeskPlace::Dm { thread: None },
            channel: channel.into(),
            device: None,
            spoken: false,
        }
    }

    async fn agents() -> (tempfile::TempDir, Arc<AgentService>, Arc<AgentService>) {
        let tmp = tempfile::tempdir().unwrap();
        let agent = crate::serve::testing::plain_service(&tmp.path().join("robin")).await;
        let boss = crate::serve::testing::plain_service(&tmp.path().join("boss")).await;
        (tmp, agent, boss)
    }

    /// Where `place` is, by whose conversation and its channel.
    fn said(place: &Place, boss: &Arc<AgentService>) -> (&'static str, Option<String>) {
        match place {
            Place::Conversation(t) => ("run", Some(t.channel.clone())),
            Place::Chat {
                outbox,
                target,
                boss: Some(_),
            } if Arc::ptr_eq(outbox, boss) => ("boss", Some(target.channel.clone())),
            Place::Chat {
                target, boss: None, ..
            } => ("agent", Some(target.channel.clone())),
            Place::Chat { .. } => ("unweighed boss", None),
            Place::Floor => ("floor", None),
        }
    }

    /// A live turn's ask stays in its conversation whatever the setting; a
    /// job's opens in the boss's chat by default, in the agent's own with
    /// `asks_in = "agent"` or with no boss, and on the Floor alone with no
    /// Desk.
    #[tokio::test]
    async fn a_request_is_asked_where_its_run_and_setting_say() {
        let (_tmp, agent, boss) = agents().await;
        let chat = || BossChat {
            boss: Arc::clone(&boss),
            target: target("desk"),
            stamp: Stamp::ANSWER,
        };
        let facts = |attended: Option<&str>, asks_in, boss: bool, own: Option<&str>| Facts {
            attended: attended.map(target),
            asks_in,
            boss: boss.then(chat),
            agent: Arc::clone(&agent),
            own: own.map(target),
        };
        let at = |f| said(&place(f), &boss);
        assert_eq!(
            at(facts(Some("desk:room-1"), AsksIn::Boss, true, Some("desk"))),
            ("run", Some("desk:room-1".into()))
        );
        assert_eq!(
            at(facts(None, AsksIn::Boss, true, Some("desk:room-1"))),
            ("boss", Some("desk".into()))
        );
        assert_eq!(
            at(facts(None, AsksIn::Agent, true, Some("desk:room-1"))),
            ("agent", Some("desk:room-1".into()))
        );
        assert_eq!(
            at(facts(None, AsksIn::Boss, false, Some("desk"))),
            ("agent", Some("desk".into()))
        );
        assert_eq!(at(facts(None, AsksIn::Boss, false, None)), ("floor", None));
    }

    /// The person asked is the requester when they approve it and are a
    /// person; else the agent's owner when they approve it; else no one.
    #[test]
    fn the_person_asked_is_the_requester_else_the_owner() {
        let person = uuid::Uuid::new_v4().to_string();
        let owner = uuid::Uuid::new_v4().to_string();
        let row = |requester: &str| PendingApproval {
            requester_id: requester.into(),
            ..super::super::store::pending_fixture("r1")
        };
        let both = [person.clone(), owner.clone()];
        assert_eq!(
            asked(&row(&person), &both, Some(&owner)),
            Some(person.clone())
        );
        assert_eq!(
            asked(&row(&person), std::slice::from_ref(&owner), Some(&owner)),
            Some(owner.clone()),
            "a requester who doesn't approve it isn't asked"
        );
        assert_eq!(
            asked(
                &row("scheduler"),
                std::slice::from_ref(&owner),
                Some(&owner)
            ),
            Some(owner.clone()),
            "a run as no one asks the owner"
        );
        assert_eq!(asked(&row("scheduler"), &both, None), None);
        assert_eq!(
            asked(&row("U0SLACK"), &["U0SLACK".to_string()], None),
            None,
            "only a person is asked on Desk"
        );
    }
}
