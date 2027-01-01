//! What a message the person sends again (Desk's Retry, a phone's) is taken
//! as. Of one marked [`LEFT`](super::store::LEFT) or told of, it is a message
//! of its own, under an id worked out from the first's ([`again_id`]): the
//! same on every hub and each time it is sent, so it is heard once. The
//! first is closed once that one is kept.

use std::sync::Arc;

use eyre::{eyre, Result};
use uuid::Uuid;

use workforce_common::channels::desk::dm_thread_channel;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{asked_and_answered, Session, SessionStore};

use super::channels::own_key;
use super::conversation::{running, HANDED_BACK};
use super::person::{Via, UNKEPT};
use super::store::{Conversation, Notice, NoticeState};
use super::work::asks;
use super::{again_id, is_again, remote};
use crate::desk_crew::CrewHub;
use crate::serve::AgentService;
use crate::turn_loop::unanswered_question;

/// The note of words their person was told of.
pub(crate) const TOLD: &str = "its person was told of it";
/// The note of words their person had sent again.
pub(crate) const RESENT: &str = "sent again by its person since";

/// What its person is told of one a turn had and hasn't answered.
pub(crate) const MAY_HAVE: &str =
    "I had this before I was switched over, and may have acted on it. \
    Check first, then write it again if you still need it.";

/// The most times one message is followed as sent again.
const TIMES: usize = 100;

/// What the person's message is to its boss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resent {
    /// To be heard, as the message of this id.
    As(Uuid),
    /// Its boss had it, or may have: it isn't heard again.
    Had,
    /// A turn had it, with no answer kept since: it isn't heard again, and
    /// its person is told so ([`MAY_HAVE`]).
    Unanswered,
}

/// What the message `id` of `person`'s to the boss `service` is to be taken
/// as. One no round had, of a conversation its boss doesn't run, is marked
/// [`LEFT`](super::store::LEFT), and stays open until the one sent again is
/// kept or its person is told of it.
pub(crate) async fn resent(
    service: &Arc<AgentService>,
    person: &str,
    mut id: Uuid,
) -> Result<Resent> {
    let crew = crate::desk_crew::for_service(service);
    let here = crew.as_ref().and_then(|crew| Some((crew, crew.bosses()?)));
    let Some((crew, bosses)) = here else {
        return Ok(Resent::As(id));
    };
    let (store, agent) = (bosses.store.as_ref(), service.agent_id.as_str());
    let mut before: Option<(Conversation, String)> = None;
    for _ in 0..TIMES {
        let known = match store.words_known(agent, person, &id.to_string()).await {
            // Another agent's words are none of a boss's.
            Err(_) if !crew.may_oversee(agent) => return Ok(Resent::As(id)),
            known => known?,
        };
        // A child's copy of them in main comes after its own.
        let Some(n) = known.last() else {
            let Some((main, key)) = &before else {
                return Ok(Resent::As(id));
            };
            let taken = taken(service, crew, main, key, id)?;
            return Ok(taken.unwrap_or(Resent::As(id)));
        };
        let main = match store.conversation(n.notice.conversation).await? {
            Some(c) if c.child.is_some() => store.conversation(c.root()).await?,
            c => c,
        };
        // One run for a Desk elsewhere has no lines from here.
        let Some(main) = main.filter(|main| !remote::is_remote(service, main)) else {
            return Ok(Resent::As(id));
        };
        // The child's own row says whether a round of its had them.
        let had = known.iter().any(|n| n.gives > 0);
        let told = n.state == NoticeState::Done && to_send_again(n, had);
        if !told && !n.left() {
            // Its conversation has it, or takes it once.
            if running(crew, &main).is_some() {
                return Ok(match is_again(&id.to_string()) {
                    true => Resent::Had,
                    false => Resent::As(id),
                });
            }
            if !crew.oversight_read(agent) {
                return Err(eyre!("how the boss {agent} runs can't be read"));
            }
        }
        let key = own_key(&n.notice.dedupe).to_string();
        // A classic turn may have it under its own id too.
        if !had {
            if let Some(taken) = taken(service, crew, &main, &key, id)? {
                return Ok(taken);
            }
        }
        if !told {
            // Its line says so once it is told of, as it does of one a round
            // had.
            if n.state != NoticeState::Pending || had || asks::taken_up(store, &n.notice).await? {
                return Ok(Resent::Had);
            }
            // Given or told of since it was read: what it is now says.
            if !store.mark_left(n.seq).await? {
                continue;
            }
        }
        before = Some((main, key));
        id = again_id(id);
    }
    Err(eyre!("the message was sent again too often"))
}

/// Whether the boss of `service` runs as one conversation now, which alone
/// takes a message sent again then: no classic turn does.
pub(crate) fn conversing(service: &AgentService) -> bool {
    crate::desk_crew::for_service(service)
        .is_some_and(|crew| !crew.runs_classic(service.agent_id.as_str()))
}

/// Whether the message of `person`'s sent again as `id`, a phone's mark
/// before it or not, is for a conversation of the boss `service` and no
/// classic turn: one has it, or the boss runs as one now.
pub(crate) async fn conversations(service: &AgentService, person: &str, id: &str) -> Result<bool> {
    if conversing(service) {
        return Ok(true);
    }
    let crew = crate::desk_crew::for_service(service);
    let Some(bosses) = crew.as_ref().and_then(|crew| crew.bosses()) else {
        return Ok(false);
    };
    let id = id.rsplit(':').next().unwrap_or(id);
    let agent = service.agent_id.as_str();
    let known = bosses.store.words_known(agent, person, id).await?;
    Ok(!known.is_empty())
}

/// An error, which asks its person to send it again, when the message sent
/// again as `id` is for one of the boss `service`'s [`conversations`] and no
/// turn has it yet: it may have waited while its boss was switched. A round
/// of theirs takes it.
pub(crate) async fn for_a_classic_turn(
    service: &AgentService,
    person: &str,
    id: &str,
) -> Result<()> {
    if !super::hands::in_round() && conversations(service, person, id).await? {
        return Err(eyre!(UNKEPT));
    }
    Ok(())
}

/// Where a turn keeps the message `again`, the first's or one sent again,
/// the first's key being `key`: the channel of its DM or thread, and its
/// mark there.
fn kept_as(key: &str, again: Uuid) -> Option<(String, String)> {
    let (via, sent) = Via::of_dedupe(key)?;
    // A phone's has its mark before it.
    let mark = match sent.rsplit_once(':') {
        Some((phone, _)) => format!("{phone}:{again}"),
        None => again.to_string(),
    };
    let channel = via
        .thread()
        .map_or_else(|| DESK_CHANNEL.to_string(), dm_thread_channel);
    Some((channel, mark))
}

/// Whether a turn has the message `again`, the first's or one sent again,
/// the first's key in the family of `main` being `key`, and whether it was
/// answered ([`asked_and_answered`]): in the DM or thread its person has now,
/// in `main`'s own, or in the archive of any they had.
pub(crate) fn turn_has(
    sessions: &dyn SessionStore,
    main: &Conversation,
    key: &str,
    again: Uuid,
) -> Result<Option<bool>> {
    let Some((channel, mark)) = kept_as(key, again) else {
        return Ok(None);
    };
    let (agent, person) = (main.key.agent.as_str(), main.key.person.as_str());
    let answered = |dm: &Session| {
        let rows = dm.messages.iter();
        let rows = rows.map(|m| (&m.role, m.desk.as_ref(), m.external_id.as_deref()));
        asked_and_answered(rows, &mark)
    };
    // Found without its messages.
    let now = sessions.find(&channel, person)?.map(|dm| dm.id);
    if let Some(now) = &now {
        let dm = sessions.get(now)?;
        if let Some(answered) = dm.as_ref().and_then(answered) {
            return Ok(Some(answered));
        }
    }
    let own = main.id.to_string();
    if now.as_ref() != Some(&own) {
        match sessions.get(&own) {
            Ok(dm) => {
                if let Some(answered) = dm.as_ref().and_then(answered) {
                    return Ok(Some(answered));
                }
            }
            // One set aside holds nothing up: its archive says.
            Err(e) => {
                tracing::warn!(conversation = %main.id, error = %format!("{e:#}"), "a DM set aside couldn't be read: its archive alone is looked in");
            }
        }
    }
    sessions.archive_asks(agent, person, &channel, &mark)
}

/// Whether the DM `person` has now, or its thread, itself has the message of
/// [`turn_has`] for a turn, and nothing after it answers anything: a turn of
/// it can still take it up there.
fn waits_in(sessions: &dyn SessionStore, person: &str, key: &str, again: Uuid) -> Result<bool> {
    let Some((channel, mark)) = kept_as(key, again) else {
        return Ok(false);
    };
    // Found without its messages.
    let now = match sessions.find(&channel, person)? {
        Some(now) => sessions.get(&now.id)?,
        None => None,
    };
    Ok(now.is_some_and(|s| unanswered_question(&s, &mark).is_some()))
}

/// What the message `id` is to be taken as when a turn has it already, as
/// [`turn_has`] says.
fn taken(
    service: &AgentService,
    crew: &CrewHub,
    main: &Conversation,
    key: &str,
    id: Uuid,
) -> Result<Option<Resent>> {
    let sessions = service.sessions.as_ref();
    let Some(answered) = turn_has(sessions, main, key, id)? else {
        return Ok(None);
    };
    // A classic turn of the DM it is asked in answers it there.
    if crew.runs_classic(service.agent_id.as_str())
        && waits_in(sessions, &main.key.person, key, id)?
    {
        return Ok(Some(Resent::As(id)));
    }
    Ok(Some(match answered {
        true => Resent::Had,
        false => Resent::Unanswered,
    }))
}

/// Whether the words of `n`, done, are for their person to send again: they
/// were told of or sent again, or handed back, no round having `had` them.
fn to_send_again(n: &Notice, had: bool) -> bool {
    match n.note.as_deref() {
        Some(TOLD | RESENT) => true,
        Some(HANDED_BACK) => !had,
        _ => false,
    }
}
