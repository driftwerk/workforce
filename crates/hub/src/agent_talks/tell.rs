//! Telling a talk's local agent and its person what happened in it: a boss
//! that asked is woken by a notice in its inbox, with the reply fenced as
//! outside data; any other agent gets a line in its Desk DM with the person
//! that points at the talk, never the remote words themselves, so nothing
//! from outside is ever saved as the agent's own.

use workforce_common::channels::desk::{DeliveryKind, DeskPlace, DeskTarget, DESK_CHANNEL};

use super::{fenced, Message, Speaker, Talk, TalkState};
use crate::boss::store::{NewNotice, NoticeKind};
use crate::desk_surface::{deliver, Delivery, Stamp};
use crate::gateway::GatewayState;
use crate::serve::AgentService;

/// What a boss's inbox says of `message`, kept in `talk`: none for the
/// agent's own words.
pub fn notice_text(talk: &Talk, message: &Message) -> Option<String> {
    let about = format!(
        "your talk {} with {} on {} about \"{}\"",
        talk.id, talk.peer, talk.hub, talk.purpose
    );
    match message.speaker {
        Speaker::Peer => Some(format!(
            "{} replied in {about}:\n{}\nAnswer with agents.talk say, or end it with agents.talk end.",
            talk.peer,
            fenced(&talk.peer, &talk.hub, &message.text)
        )),
        Speaker::Person => Some(format!(
            "The person stepped into {about}:\n{}",
            crate::desk_crew::own(&message.text, "the person")
        )),
        Speaker::Hub => Some(format!("In {about}: {}", message.text)),
        Speaker::Agent => None,
    }
}

/// The line in an agent's Desk DM for `message`, kept in `talk`.
pub fn dm_line(talk: &Talk, message: &Message) -> Option<String> {
    let about = format!(
        "your talk with {} on {} about \"{}\"",
        talk.peer, talk.hub, talk.purpose
    );
    match message.speaker {
        Speaker::Peer => Some(format!(
            "{} replied in {about}. Read it with agents.talk read (talk {}).",
            talk.peer, talk.id
        )),
        Speaker::Person => Some(format!(
            "The person stepped into {about}. Read it with agents.talk read (talk {}).",
            talk.id
        )),
        Speaker::Hub => Some(format!("In {about}: {}", message.text)),
        Speaker::Agent => None,
    }
}

/// The line in an agent's Desk DM when its talk starts, asking the person
/// or open at once.
pub fn started_line(talk: &Talk) -> String {
    match talk.state {
        TalkState::Open => format!(
            "Talking to {} on {} about \"{}\".",
            talk.peer, talk.hub, talk.purpose
        ),
        _ => format!(
            "Asking to talk to {} on {}: {}",
            talk.peer, talk.hub, talk.purpose
        ),
    }
}

/// Tells `talk`'s agent of `message`: its boss conversation when it has
/// one, else its Desk DM with the person.
pub async fn told(state: &GatewayState, talk: &Talk, message: &Message) {
    match (talk.boss, state.boss.as_ref()) {
        (Some(conversation), Some(bosses)) => {
            let Some(text) = notice_text(talk, message) else {
                return;
            };
            let notice = NewNotice {
                conversation,
                kind: NoticeKind::Talk,
                source: "talk".into(),
                about: Some(format!("talk:{}", talk.id)),
                dedupe: format!("talk:{}:{}", talk.id, message.seq),
                text,
                at: message.at,
                digest: None,
            };
            match bosses.store.record(&notice).await {
                Ok(Some(_)) => bosses.bus.kick(conversation).await,
                Ok(None) => {}
                Err(e) => tracing::warn!(talk = %talk.id, error = %e, "telling a boss of its talk"),
            }
        }
        _ => {
            if let Some(line) = dm_line(talk, message) {
                in_dm(state, talk, line).await;
            }
        }
    }
}

/// Puts `line` in `talk`'s agent's Desk DM with its person, marked with the
/// talk so Desk shows it live. A request's line is quiet while the
/// person's Needs you list carries it: its item's popup is the one alert.
pub async fn in_dm(state: &GatewayState, talk: &Talk, line: String) {
    let Some(agent) = state.registry.get(&talk.agent) else {
        return;
    };
    let dm = DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
    let delivery = Delivery::talk(DeliveryKind::Notice, line, talk.id);
    let delivery = match talk.state == TalkState::Asking && carried(&agent).await {
        true => delivery.stamped(Stamp::QUIET),
        false => delivery,
    };
    if let Err(e) = deliver(&agent, &talk.person, &dm, delivery).await {
        tracing::warn!(talk = %talk.id, error = %e, "telling an agent's DM of its talk");
    }
    if talk.state == TalkState::Asking {
        crate::desk_crew::approvals_moved();
    }
}

/// Whether `agent`'s person's Needs you list carries what waits on them
/// from agents.
async fn carried(agent: &AgentService) -> bool {
    match crate::desk_crew::for_agent(agent) {
        Some((crew, _)) => crew.carries_approvals().await,
        None => false,
    }
}
