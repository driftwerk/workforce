//! A boss on this hub over a Desk group elsewhere that runs as one
//! conversation (DW-868 §9.3, H12): its agent's `[oversight] runtime =
//! "conversation"`, its conversation the group's boss conversation
//! (`desk:boss:<group key>`), keyed by the group.
//!
//! - **Notices in.** Each engine of the group says what happens in its
//!   `notice` frames ([`intake`]), kept in the conversation's inbox and
//!   acked once kept; `wake.rs` and its pace are off its path.
//! - **Its turns** run on whichever replica takes them ([`hands`]), as any
//!   conversation's do.
//! - **Its crew** is reached through the group's links ([`tools`]), from
//!   any replica to the one holding each engine's uplink
//!   ([`crate::boss_links::route`]); every call decided by the engine under
//!   its grant, as a classic remote boss's is.

pub(crate) mod hands;
pub mod intake;
pub(crate) mod tools;

#[cfg(test)]
mod tests;

use std::sync::{Arc, OnceLock};

use eyre::{eyre, Result};
use serde_json::json;
use uuid::Uuid;
use workforce_common::channels::desk::{DeliveryKind, DeskPlace, DeskTarget};
use workforce_common::session::{Session, BOSS_KEY};

use super::store::Conversation;
use super::{BossKey, Bosses};
use crate::boss_links::auth::LiveLink;
use crate::boss_links::conversation::{boss_channel, is_desk_boss_channel, BossConversation};
pub(crate) use crate::boss_links::links::{converses, takes_notices};
use crate::gateway::GatewayState;
use crate::serve::AgentService;

/// The key of the conversation `agent` has with `person` over the group
/// `group_key`.
pub(crate) fn key_of(person: Uuid, agent: &str, group_key: &str) -> BossKey {
    BossKey {
        agent: agent.to_string(),
        person: person.to_string(),
        scope: group_key.to_string(),
    }
}

/// Whether `c`, `service`'s, is a group's boss conversation for a Desk
/// elsewhere.
pub(crate) fn is_remote(service: &AgentService, c: &Conversation) -> bool {
    service
        .sessions
        .get(&c.id.to_string())
        .ok()
        .flatten()
        .is_some_and(|s| is_desk_boss_channel(&s.channel))
}

/// Whether `service`'s agent, here, runs `c` as the boss of its person's
/// Desk group elsewhere now: it runs each group as one conversation, `c` is
/// that group's boss conversation, and its person still has the agent boss
/// the group with a live link of theirs.
pub(crate) fn conversing(state: &GatewayState, service: &AgentService, c: &Conversation) -> bool {
    let its_group = |s: Session| {
        BossConversation::of(&s, &c.key.agent, &c.key.person)
            .is_some_and(|b| b.group_key == c.key.scope)
    };
    converses(state, service)
        && service
            .sessions
            .get(&c.id.to_string())
            .ok()
            .flatten()
            .is_some_and(its_group)
        && c.key.person.parse::<Uuid>().is_ok_and(|person| {
            crate::boss_links::links::still_bossed(state, person, &c.key.agent, &c.key.scope)
                .is_ok()
        })
}

/// The conversation of the boss of `live`'s group, opened (as the group's
/// boss conversation, marked as its boss's one) when there is none, or when
/// the one there lost its session.
pub(crate) async fn ensure(
    state: &GatewayState,
    bosses: &Bosses,
    live: &LiveLink,
) -> Result<Conversation> {
    let key = key_of(live.person.id, &live.link.agent_id, &live.link.group_key);
    let service = state
        .registry
        .get(&live.link.agent_id)
        .ok_or_else(|| eyre!("the boss {} isn't serving", live.link.agent_id))?;
    if let Some(c) = bosses.store.find(&key).await? {
        match service.sessions.get(&c.id.to_string())? {
            Some(s) if !s.is_sealed() => return Ok(c),
            _ => super::conversation::switched_off(bosses, &c, true).await?,
        }
    }
    let opened = crate::boss_links::conversation::ensure(
        state,
        live.person.id,
        &live.device_id,
        live.token.id,
        false,
    )
    .await
    .map_err(|(_, why)| eyre!("{why}"))?;
    let mark = json!({
        "agent": key.agent,
        "person": key.person,
        "scope": key.scope,
        "runtime": "conversation",
    });
    service.sessions.merge_metadata(
        &opened.session_id,
        serde_json::Map::from_iter([(BOSS_KEY.to_string(), mark)]),
        &[],
    )?;
    let c = bosses
        .store
        .ensure(opened.session_id.parse()?, &key)
        .await?;
    bosses.store.mark_imported(c.id).await?;
    Ok(c)
}

/// Posts `text`, the boss's own words, to the person of `c` in its group's
/// boss conversation, where their Desk shows it, and to their devices.
pub(crate) async fn post(service: &AgentService, c: &Conversation, text: &str) -> Result<()> {
    let target = DeskTarget {
        place: DeskPlace::Dm { thread: None },
        channel: boss_channel(&c.key.scope),
        device: None,
        spoken: false,
    };
    let delivery = crate::desk_surface::Delivery {
        told: true,
        ..crate::desk_surface::Delivery::text(DeliveryKind::Update, text)
    };
    crate::desk_surface::deliver(service, &c.key.person, &target, delivery).await?;
    Ok(())
}

/// What every turn of the boss of the group `group` is told, the same each
/// turn: whose crew it is, that each engine decides every call, and the loop.
pub(crate) fn system(group: &str) -> String {
    format!(
        "You are the boss of the Desk group \"{group}\" for the person this conversation is with. \
         You reach the group's sessions through its engines, the machines their Desk links you to, \
         and each engine decides every call you make under what the person lets you see and do \
         there: a refusal says why, and is theirs to change, never yours. Name a session as \
         <engine>/<id>, as crew.sessions names it. Your other tools ask the person first, call by \
         call.\n\n{}",
        super::prompt::LOOP
    )
}

static STARTED: OnceLock<()> = OnceLock::new();

/// Runs the turns of this hub's conversations with Desks elsewhere from now
/// on, on this replica: once a process.
pub fn start(state: &Arc<GatewayState>) {
    let Some(bosses) = state.boss.clone() else {
        return;
    };
    if tokio::runtime::Handle::try_current().is_err() || STARTED.set(()).is_err() {
        return;
    }
    let cancel = tokio_util::sync::CancellationToken::new();
    let on_shutdown = cancel.clone();
    tokio::spawn(async move {
        crate::shutdown::begun().await;
        on_shutdown.cancel();
    });
    let hands = hands::RemoteHands::new(state, bosses.clone());
    super::runner::Runner::new(Arc::new(hands), bosses, cancel).spawn();
}
