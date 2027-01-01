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
//! - **Its cards.** A call an engine leaves to the person is a card kept
//!   there, which the engine sends up to be put before them here
//!   ([`card`]); their answer comes back as a notice.

pub(crate) mod hands;
pub mod intake;
pub(crate) mod tools;

#[cfg(test)]
mod tests;

use std::sync::{Arc, OnceLock};

use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{DeskCard, DeskPlace, DeskTarget};
use workforce_common::session::Session;
use workforce_identity::remote_mcp_token::DeskLink;

use super::deliver::{Delivered, Word};
use super::store::{BossStore, Conversation};
use super::{BossKey, Bosses};
use crate::boss_links::conversation::{boss_channel, is_desk_boss_channel, BossConversation};
pub(crate) use crate::boss_links::links::{converses, takes_notices};
use crate::desk_crew::conversing::cards::{has_row, put_card};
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

/// The conversation of the boss of `person`'s group that `link`, a live
/// link of theirs, links: opened (as the group's boss conversation, marked
/// as its boss's one) when there is none, or when the one there lost its
/// session.
pub(crate) async fn ensure(
    state: &GatewayState,
    bosses: &Bosses,
    person: Uuid,
    link: &DeskLink,
) -> Result<Conversation> {
    let key = key_of(person, &link.agent_id, &link.group_key);
    let service = state
        .registry
        .get(&link.agent_id)
        .ok_or_else(|| eyre!("the boss {} isn't serving", link.agent_id))?;
    if let Some(c) = bosses.store.find(&key).await? {
        match service.sessions.get(&c.id.to_string())? {
            Some(s) if !s.is_sealed() => return Ok(c),
            _ => super::conversation::switched_off_elsewhere(bosses, &c, true).await?,
        }
    }
    let opened = crate::boss_links::conversation::ensure_for(state, person, link, false)
        .await
        .map_err(|(_, why)| eyre!("{why}"))?;
    super::conversation::mark(service.sessions.as_ref(), &opened.session_id, &key)?;
    let c = bosses
        .store
        .ensure(opened.session_id.parse()?, &key)
        .await?;
    bosses.store.mark_imported(c.id).await?;
    Ok(c)
}

/// Where the person of `c` reads it: its group's boss conversation, as
/// their Desk shows it.
pub(crate) fn target(c: &Conversation) -> DeskTarget {
    DeskTarget {
        place: DeskPlace::Dm { thread: None },
        channel: boss_channel(&c.key.scope),
        device: None,
        spoken: false,
    }
}

/// Tells `word`, the boss's own, to the person of `c` in its group's boss
/// conversation, where their Desk shows it, and to their devices, as their
/// update settings let it, or at their roundup when `at_roundup`
/// ([`super::deliver::deliver_at_roundup`]): told in its turn `turn`, when
/// a turn told it.
pub(crate) async fn told(
    state: &GatewayState,
    store: &dyn BossStore,
    service: &AgentService,
    c: &Conversation,
    (word, at_roundup): (&Word, bool),
    turn: Option<String>,
    once: Option<crate::desk_surface::Once<'_>>,
) -> Result<Delivered> {
    let posted = match once {
        Some(once) => crate::desk_surface::posted(service, &c.key.person, &target(c), once)?,
        None => None,
    };
    if posted.is_some() {
        return Ok(Delivered::Now);
    }
    let cadence = super::updates::of(
        store,
        c,
        state.uplinks.oversight.of(service).updates.cadence,
    )
    .await;
    let tz = service.config.user_timezone();
    match at_roundup {
        true => super::deliver::deliver_at_roundup(store, c, &cadence, tz, word).await,
        false => {
            super::deliver::deliver(store, c, &cadence, tz, word, |stamp| async move {
                let delivery = crate::desk_surface::Delivery::told(&word.text, turn)
                    .stamped(stamp)
                    .once(once);
                let id = crate::desk_surface::post_id(once.map(|o| o.id));
                crate::desk_surface::deliver_as(service, &c.key.person, &target(c), delivery, id)
                    .await?;
                Ok(())
            })
            .await
        }
    }
}

/// [`told`], by no turn, once for the word's event however often it is
/// tried.
pub(crate) async fn told_once(
    state: &GatewayState,
    store: &dyn BossStore,
    service: &AgentService,
    c: &Conversation,
    word: &Word,
) -> Result<()> {
    let cadence = super::updates::of(
        store,
        c,
        state.uplinks.oversight.of(service).updates.cadence,
    )
    .await;
    let to = target(c);
    super::deliver::deliver_once(
        store,
        c,
        &cadence,
        service.config.user_timezone(),
        word,
        |row| has_row(service.sessions.as_ref(), &to.channel, &c.key.person, row),
        |stamp, row| {
            let delivery = crate::desk_surface::Delivery::told(&word.text, None).stamped(stamp);
            let row = row.to_string();
            let to = &to;
            async move {
                crate::desk_surface::deliver_as(service, &c.key.person, to, delivery, row)
                    .await
                    .map(drop)
            }
        },
    )
    .await
}

/// Puts `card`, one an engine of the group made for the person of `c` on
/// the boss's call, before them in its group's boss conversation, where
/// their Desk draws its buttons: in a row of its own, once however often
/// it comes.
pub(crate) async fn card(service: &AgentService, c: &Conversation, card: DeskCard) -> Result<()> {
    put_card(service, c, &target(c), card, None).await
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
         call.\n\n{} {} {}",
        its_loop(),
        super::prompt::NOTICES,
        super::prompt::UPDATES
    )
}

/// What the loop says of what only a boss here can do, and what it says
/// instead to one of a Desk elsewhere: it closes no session, moves no
/// ticket, waits only on a time, reacts to nothing, and has no turn's card
/// to read back.
const SAID_THERE: [(&str, &str); 7] = [
    (
        "start a watch with crew.watch, with a note of what you will do when it ends.",
        "you hear how that goes only when that session says so. To look again, start a wait with \
         crew.watch (minutes), with a note of what you will do then.",
    ),
    (
        "When a watch ends green on a pull request the person's directives let you merge, merge it \
         as they direct; then move its ticket to Done, close the finished session, start the next \
         ticket, and tell the person in plain words.",
        "When the checks of a pull request the person's directives let you merge are green, merge \
         it as they direct, and tell the person in plain words.",
    ),
    (
        "close them with person_asked: true; never ask them to do it.",
        "tell them you can't from here: they close them in their Desk.",
    ),
    (
        "keep it for them with crew.ask_person, kind promise, with a check_in at that time;",
        "keep it for them with crew.work, kind promise, with due_at that time;",
    ),
    (
        "A session's turn reaches you as a short card: crew.read with its digest_id gives its \
         whole reply, and crew.read with a session_id and turns gives that session's last cards.",
        "crew.read with a session_id gives a session's last reply.",
    ),
    (" or a reaction (rule 9)", ""),
    (", and settle the ask once they answered it anywhere", ""),
];

/// The loop of a boss of a Desk elsewhere: a local one's, but for what it
/// has no tool for.
fn its_loop() -> String {
    let local = super::prompt::LOOP.to_string();
    SAID_THERE
        .iter()
        .fold(local, |said, (here, there)| said.replace(here, there))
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
