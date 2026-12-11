//! A boss's one conversation with the person it works for: found or made
//! on the boss's Desk DM, and given what the classic boss held.

use std::sync::Arc;

use eyre::{eyre, Result};
use serde_json::json;
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::Oversight;
use workforce_common::session::BOSS_KEY;

use super::store::{Conversation, PauseWhy};
use super::work::import::{self, Classic};
use super::{BossKey, Bosses};
use crate::desk_crew::CrewHub;
use crate::serve::AgentService;

/// The key of the conversation the boss `service`, overseeing as `o`, has
/// with the person whose Desk this hub's is: the one resolver every source
/// of its notices and its runner share. `None` while no one has a Desk
/// conversation with it.
pub(crate) fn key_of(crew: &CrewHub, service: &AgentService, o: &Oversight) -> Option<BossKey> {
    crew.person(Some(service))
        .map(|person| BossKey::of(service.agent_id.as_str(), person, &o.scope))
}

/// The conversation of the boss `service` overseeing as `o` for the person
/// it works for, made on its Desk DM when there is none: `None` while no
/// one has a Desk conversation with it. Run again, or on another replica
/// at once, it finds the same one.
pub(crate) async fn ensure(
    crew: &CrewHub,
    bosses: &Bosses,
    service: &Arc<AgentService>,
    o: &Oversight,
) -> Result<Option<Conversation>> {
    let Some(key) = key_of(crew, service, o) else {
        return Ok(None);
    };
    let agent = service.agent_id.as_str();
    let person = key.person.as_str();
    if let Some(c) = bosses.store.find(&key).await? {
        return Ok(Some(c));
    }
    let session = service
        .sessions
        .get_or_create(DESK_CHANNEL, person, agent)?;
    let id: Uuid = session.id.parse().map_err(|_| {
        eyre!(
            "the boss's Desk DM {} has no id a conversation can take",
            session.id
        )
    })?;
    if !session.is_boss_conversation() {
        let mark = json!({
            "agent": key.agent,
            "person": key.person,
            "scope": key.scope,
            "runtime": "conversation",
        });
        service.sessions.merge_metadata(
            &session.id,
            serde_json::Map::from_iter([(BOSS_KEY.to_string(), mark)]),
            &[],
        )?;
    }
    Ok(Some(bosses.store.ensure(id, &key).await?))
}

/// Brings what the classic boss still holds into `c`: its open watches and
/// what it owes, for the main conversation of a boss on the person's own
/// Desk (a group's conversation, or one for a Desk elsewhere, has nothing
/// of its own to bring). Run again, as a classic turn still going when the
/// boss was switched can leave more, it never brings anything twice. Marks
/// `c` imported the first time, and owes its next round the whole list
/// when anything came across.
pub(crate) async fn bring_classic(crew: &CrewHub, bosses: &Bosses, c: &Conversation) -> Result<()> {
    let store = bosses.store.as_ref();
    let (moved, imported) = match c.key.scope == BossKey::MAIN {
        true => {
            let desk = crew.desk();
            let moved = super::watch::adopt(store, desk.store(), c).await?;
            let classic = Classic::read(desk, &c.key.agent).await?;
            let again = Conversation {
                imported_at: None,
                ..c.clone()
            };
            (moved, import::import(store, &again, &classic).await?)
        }
        false => (0, 0),
    };
    if c.imported_at.is_none() {
        store.mark_imported(c.id).await?;
    }
    if moved > 0 {
        store.set_reseed(c.id, true).await?;
    }
    if moved + imported > 0 {
        tracing::info!(conversation = %c.id, watches = moved, items = imported, "the classic boss's work was brought into its conversation");
    }
    Ok(())
}

/// Lifts the pause the boss's switch to classic left on `c`, now it runs as
/// one conversation again; whether there was one.
pub(crate) async fn switched_on(bosses: &Bosses, c: &Conversation) -> Result<bool> {
    Ok(
        match c.pause.as_ref().is_some_and(|p| p.why == PauseWhy::Config) {
            true => bosses
                .store
                .resume(c.id, &[PauseWhy::Config])
                .await?
                .is_some(),
            false => false,
        },
    )
}

/// The person wrote to the boss of `key`: their Stop is lifted, and its
/// conversation woken for what waited.
pub(crate) async fn person_spoke(bosses: &Bosses, key: &BossKey) -> Result<()> {
    let Some(c) = bosses.store.find(key).await? else {
        return Ok(());
    };
    if bosses
        .store
        .resume(c.id, &[PauseWhy::Stop])
        .await?
        .is_some()
    {
        bosses.bus.kick(c.id).await;
    }
    Ok(())
}
