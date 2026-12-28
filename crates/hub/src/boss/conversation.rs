//! A boss's one conversation with the person it works for: found or made
//! on the boss's Desk DM, and given what the classic boss held.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use serde_json::json;
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::{Oversight, Runtime};
use workforce_common::session::{Session, SessionStore, BOSS_KEY};
use workforce_nats::chat::TurnControl;

use super::store::{Conversation, PauseWhy, Pausing};
use super::work::import::{self, Classic};
use super::{BossKey, Bosses};
use crate::desk_crew::CrewHub;
use crate::gateway::{steer, GatewayState};
use crate::serve::AgentService;
use crate::session_turn_claim::SessionTurnClaim;

/// How long after a conversation was first brought its classic boss's work
/// it is brought what more a classic turn running at the switch left.
const CLASSIC_SETTLES: Duration = Duration::from_secs(60);
/// What a notice handed back to the classic boss says.
const HANDED_BACK: &str = "handed back: its boss no longer runs this conversation";
/// What the scope of a conversation set aside is marked with.
pub(crate) const SET_ASIDE: &str = "#left-";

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
/// at once, it finds the same one. One whose DM went with a scope its boss
/// left is set aside, and a new one made.
pub(crate) async fn ensure(
    crew: &CrewHub,
    bosses: &Bosses,
    service: &Arc<AgentService>,
    o: &Oversight,
) -> Result<Option<Conversation>> {
    let Some(key) = key_of(crew, service, o) else {
        return Ok(None);
    };
    if let Some(c) = bosses.store.find(&key).await? {
        match service.sessions.get(&c.id.to_string())? {
            Some(dm) if !dm.is_sealed() => return Ok(Some(c)),
            _ => switched_off(bosses, &c, true).await?,
        }
    }
    let Some(session) = dm_for(bosses, service, &key).await? else {
        return Ok(None);
    };
    let id = id_of(&session)?;
    if !session.is_boss_conversation() {
        mark(service.sessions.as_ref(), &session.id, &key)?;
    }
    Ok(Some(bosses.store.ensure(id, &key).await?))
}

/// Marks `session` as the one conversation of `key` ([`BOSS_KEY`]), as a
/// thread or channel of a main is too: its turns are a boss's rounds, and
/// it is never rotated or rolled over.
pub(crate) fn mark(sessions: &dyn SessionStore, session: &str, key: &BossKey) -> Result<()> {
    let mark = json!({
        "agent": key.agent,
        "person": key.person,
        "scope": key.scope,
        "runtime": "conversation",
    });
    sessions.merge_metadata(
        session,
        serde_json::Map::from_iter([(BOSS_KEY.to_string(), mark)]),
        &[],
    )
}

/// The Desk DM a new conversation for `key` runs in: the boss's with the
/// person (whose conversation another sweep may have just made for `key`),
/// started afresh when a conversation of a scope its boss left still runs
/// in it. That one is set aside first, holding its turns'
/// claim, so no turn of it goes on there and no other replica starts the
/// DM afresh as well. `None` while a turn of it holds the claim.
async fn dm_for(
    bosses: &Bosses,
    service: &Arc<AgentService>,
    key: &BossKey,
) -> Result<Option<Session>> {
    let (person, agent) = (key.person.as_str(), service.agent_id.as_str());
    let dm = service
        .sessions
        .get_or_create(DESK_CHANNEL, person, agent)?;
    let left = match bosses.store.conversation(id_of(&dm)?).await? {
        Some(c) if c.key != *key || dm.is_sealed() => c,
        _ => return Ok(Some(dm)),
    };
    let Some(_claim) = SessionTurnClaim::try_acquire(&service.sessions, &claim_key(left.id))?
    else {
        return Ok(None);
    };
    switched_off(bosses, &left, true).await?;
    Ok(Some(match service.sessions.find(DESK_CHANNEL, person)? {
        Some(active) if active.id != dm.id && !active.is_sealed() => active,
        _ => service.sessions.start_fresh(DESK_CHANNEL, person, agent)?,
    }))
}

/// The conversation `session` runs, by its id.
fn id_of(session: &Session) -> Result<Uuid> {
    session.id.parse().map_err(|_| {
        eyre!(
            "the boss's Desk DM {} has no id a conversation can take",
            session.id
        )
    })
}

/// The claim a conversation's turns hold, apart from its session's own,
/// which the person's own turns in the DM take too.
pub(crate) fn claim_key(conversation: Uuid) -> String {
    format!("boss:{conversation}")
}

/// The claim a compaction of a conversation's context holds while it is
/// idle, apart from its turns', which go on meanwhile.
pub(crate) fn compaction_key(conversation: Uuid) -> String {
    format!("boss-compaction:{conversation}")
}

/// Readies `c`, which its boss runs as one conversation now: the pause a
/// switch to classic left is lifted, its children's too, and what its
/// classic boss held is
/// brought to it until [`CLASSIC_SETTLES`] after it first was, for what a
/// classic turn still running at the switch leaves.
pub(crate) async fn readied(crew: &CrewHub, bosses: &Bosses, c: &Conversation) -> Result<()> {
    let store = bosses.store.as_ref();
    for c in std::iter::once(c.clone()).chain(store.children(c.id, false).await?) {
        if c.pause.as_ref().is_some_and(|p| p.why == PauseWhy::Config) {
            store.resume(c.id, &[PauseWhy::Config]).await?;
        }
    }
    let settling = match c.imported_at {
        None => true,
        Some(at) => (store.now().await? - at).to_std().unwrap_or_default() < CLASSIC_SETTLES,
    };
    match settling {
        true => bring_classic(crew, bosses, c).await,
        false => Ok(()),
    }
}

/// Hands `c` back, its boss no longer running it as one conversation: what
/// waits for it is left done, it pauses, and what its classic boss holds is
/// owed to it again should it run so once more, and its children with it.
/// One of a scope its boss left is set aside, out of its key's way for the
/// scope's next one, its children moving with it.
pub(crate) async fn switched_off(bosses: &Bosses, c: &Conversation, left: bool) -> Result<()> {
    let store = bosses.store.as_ref();
    for child in store.children(c.id, false).await? {
        store.hand_back(child.id, HANDED_BACK).await?;
        if PauseWhy::Config.over(child.pause.as_ref().map(|p| p.why)) == Pausing::Paused {
            store.pause(child.id, PauseWhy::Config, None).await?;
        }
    }
    store.hand_back(c.id, HANDED_BACK).await?;
    let paused = PauseWhy::Config.over(c.pause.as_ref().map(|p| p.why)) != Pausing::Paused;
    if !paused || c.imported_at.is_some() {
        store.pause(c.id, PauseWhy::Config, None).await?;
        store.owe_import(c.id).await?;
    }
    if left && !set_aside(c) {
        store
            .rescope(
                c.id,
                &format!("{}{SET_ASIDE}{}", c.key.scope, c.id.simple()),
            )
            .await?;
    }
    Ok(())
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
            let mut classic = Classic::read(desk, &c.key.agent).await?;
            // A plan made since it began is its own, never the classic boss's.
            classic
                .plans
                .retain(|p| p.summary.plan.created_at < c.created_at);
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

/// The boss of `c` and how it oversees, while it runs `c` and its family
/// as one conversation each: as one conversation, over the scope `c`'s
/// family is of.
pub(crate) fn running(crew: &CrewHub, c: &Conversation) -> Option<(Arc<AgentService>, Oversight)> {
    crew.overseer_named(&c.key.agent).filter(|(_, o)| {
        o.runtime == Runtime::Conversation
            && BossKey::of(&c.key.agent, &c.key.person, &o.scope).scope == c.key.family()
    })
}

/// Whether `c` is a conversation set aside, its boss having left its scope.
pub(crate) fn set_aside(c: &Conversation) -> bool {
    c.key.scope.contains(SET_ASIDE)
}

/// The person wrote to the boss of `c`: their Stop is lifted, and a pause
/// for failing turns, as writing asks it to try now; and `c` is woken for
/// what waits.
pub(crate) async fn person_spoke(bosses: &Bosses, c: &Conversation) -> Result<()> {
    lifted(bosses, c, &[PauseWhy::Stop, PauseWhy::Failing], None).await
}

/// [`person_spoke`], in words that waited since the hub had them `at`: a
/// Stop put on after that stays, `c` being as it reads now.
pub(crate) async fn person_spoke_at(
    bosses: &Bosses,
    c: &Conversation,
    at: DateTime<Utc>,
) -> Result<()> {
    let whys: &[PauseWhy] = match stopped_since(c, at) {
        true => &[PauseWhy::Failing],
        false => &[PauseWhy::Stop, PauseWhy::Failing],
    };
    lifted(bosses, c, whys, Some(at)).await
}

/// Whether the person stopped `c` after `at`.
fn stopped_since(c: &Conversation, at: DateTime<Utc>) -> bool {
    [&c.pause, &c.beneath]
        .into_iter()
        .flatten()
        .any(|p| p.why == PauseWhy::Stop && p.at > at)
}

/// Lifts `c`'s pauses for `whys`, and wakes it, and its Watch with it; a
/// child's Stop lifted lifts its main's too ([`person_back`]), for words
/// the hub had `since`.
async fn lifted(
    bosses: &Bosses,
    c: &Conversation,
    whys: &[PauseWhy],
    since: Option<DateTime<Utc>>,
) -> Result<()> {
    let lifted = bosses.store.resume(c.id, whys).await?;
    bosses.bus.kick(c.id).await;
    match c.child {
        None => watch_follows(bosses, c.id, lifted.is_some_and(|p| p.why.stops())).await,
        Some(_) if whys.contains(&PauseWhy::Stop) => person_back(bosses, c.root(), since).await?,
        Some(_) => {}
    }
    Ok(())
}

/// Whether what the person does now lets their work go on, and so lifts
/// what holds it: anything of theirs, but a phone's only while that phone
/// may run things.
pub(crate) async fn lets(crew: Option<&CrewHub>) -> bool {
    match (workforce_desk::phone::speaker(), crew) {
        (None, _) => true,
        (Some(phone), Some(crew)) => crew.phone_runs(phone).await == Ok(true),
        (Some(_), None) => false,
    }
}

/// The person came back to `main`'s family other than by words in its DM,
/// with an answer on a card or words in a thread of it: their Stop of main
/// is lifted, as it holds Desk's own work only until they come back, and
/// Watch goes on with it; one they put on after the hub had what they did
/// (`since`), when it waited, stays. For one who may let work go on
/// ([`lets`]).
pub(crate) async fn person_back(
    bosses: &Bosses,
    main: Uuid,
    since: Option<DateTime<Utc>>,
) -> Result<()> {
    if let Some(at) = since {
        let now = bosses.store.conversation(main).await?;
        if now.is_none_or(|c| stopped_since(&c, at)) {
            return Ok(());
        }
    }
    let lifted = bosses.store.resume(main, &[PauseWhy::Stop]).await?;
    let stopped = lifted.is_some_and(|p| p.why.stops());
    if stopped {
        bosses.bus.kick(main).await;
    }
    watch_follows(bosses, main, stopped).await;
    Ok(())
}

/// `main`'s Watch as main goes on: woken when main's stop, which held it,
/// was lifted (`stopped`), and any Stop an earlier build put on it lifted,
/// as Watch follows main's Stop with none of its own (DW-1302 §3.3). Main
/// goes on all the same when Watch can't be had, the sweep that keeps
/// Watch up lifting it.
pub(crate) async fn watch_follows(bosses: &Bosses, main: Uuid, stopped: bool) {
    let followed = async {
        let Some(watch) = super::channels::watching(bosses.store.as_ref(), main).await? else {
            return eyre::Ok(());
        };
        let its_own = [&watch.pause, &watch.beneath]
            .into_iter()
            .flatten()
            .any(|p| p.why == PauseWhy::Stop);
        if its_own {
            bosses.store.resume(watch.id, &[PauseWhy::Stop]).await?;
        }
        if its_own || stopped {
            bosses.bus.kick(watch.id).await;
        }
        eyre::Ok(())
    };
    if let Err(e) = followed.await {
        tracing::warn!(conversation = %main, error = %format!("{e:#}"), "main's Watch wasn't woken as main went on: the sweep wakes it");
    }
}

/// Pauses the main conversation `main` with the person's Stop, whether or
/// not a turn of it runs, as their stop of main is of Desk's own work too
/// (DW-1302 §3.3): its Watch, held while main is stopped, whose turn is to
/// be cut. Main is stopped all the same when its Watch can't be read.
pub(crate) async fn stop_main(
    store: &dyn super::BossStore,
    main: Uuid,
) -> Result<Vec<Conversation>> {
    store.pause(main, PauseWhy::Stop, None).await?;
    Ok(match super::channels::watching(store, main).await {
        Ok(watch) => watch.into_iter().collect(),
        Err(e) => {
            tracing::warn!(conversation = %main, error = %format!("{e:#}"), "main's Watch couldn't be read as main stopped: its turn ends on its own, held while main is");
            Vec::new()
        }
    })
}

/// What the person's Stop of the turn in a session did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stopped {
    /// Whether a turn ran there to be cut.
    pub(crate) live: bool,
    /// Whether it was a boss's main conversation, paused with their Stop.
    pub(crate) paused: bool,
}

/// The person stops the turn in `session` of `service`, wherever it runs.
/// When it is a boss's main conversation, run as one here or for a group's
/// Desk elsewhere, as their words to it are ([`super::person::given`]), it
/// is paused first with their Stop when they may let work go on again
/// (`pauses`, and [`lets`]), whether or not a turn of its runs
/// ([`stop_main`]), and its Watch's turn is cut beside main's.
pub(crate) async fn person_stops(
    state: &GatewayState,
    service: &AgentService,
    session: &str,
    pauses: bool,
) -> Stopped {
    let crew = crate::desk_crew::for_state_ref(state);
    let watch = match session.parse::<Uuid>() {
        Ok(id) if pauses && lets(crew.as_deref()).await => {
            stopped_main(state, crew.as_deref(), service, id).await
        }
        _ => None,
    };
    let (applied, ()) = futures::join!(
        steer(state.nats.as_ref(), service, session, TurnControl::Cancel),
        super::hands::stopped_turns(Some(service), watch.as_deref().unwrap_or_default()),
    );
    Stopped {
        live: applied.applied(),
        paused: watch.is_some(),
    }
}

/// [`stop_main`] of `id`, when it is a main conversation of `service`'s
/// boss run as one, by `crew` or for a group: its Watch, none when it is no
/// such main or the Stop wasn't kept, which is said.
async fn stopped_main(
    state: &GatewayState,
    crew: Option<&CrewHub>,
    service: &AgentService,
    id: Uuid,
) -> Option<Vec<Conversation>> {
    let store = state.boss.as_ref()?.store.as_ref();
    let conversing = |c: &Conversation| {
        c.child.is_none()
            && (crew.is_some_and(|crew| running(crew, c).is_some())
                || super::remote::conversing(state, service, c))
    };
    let stopped = async {
        match store.conversation(id).await? {
            Some(c) if conversing(&c) => stop_main(store, id).await.map(Some),
            _ => Ok(None),
        }
    };
    stopped.await.unwrap_or_else(|e| {
        tracing::warn!(conversation = %id, error = %format!("{e:#}"), "the person's Stop of a boss conversation wasn't kept: only its turn is cut");
        None
    })
}

/// Stops all of `person`'s bosses' conversations, cutting each turn that
/// runs wherever it runs (over `nats` when the hub has a bus), or lets them
/// go on again, waking each no other pause holds: those it changed.
pub(crate) async fn stop_all(
    crew: &CrewHub,
    bosses: &Bosses,
    nats: Option<&async_nats::Client>,
    person: &str,
    stopped: bool,
) -> Result<Vec<Uuid>> {
    let changed = bosses.store.stop_person(person, stopped).await?;
    for c in &changed {
        match (stopped, running(crew, c), &c.pause) {
            (true, Some((service, _)), _) => {
                steer(nats, &service, &c.id.to_string(), TurnControl::Cancel).await;
            }
            (false, _, None) => bosses.bus.kick(c.id).await,
            _ => {}
        }
    }
    Ok(changed.iter().map(|c| c.id).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boss::store::{MemoryBossStore, NewNotice, NoticeKind};

    #[tokio::test]
    async fn a_conversation_handed_back_waits_owed_its_classic_work_and_once_left_is_set_aside() {
        let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
        let store = bosses.store.as_ref();
        let key = BossKey::main("desk", "kingsley");
        let made = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        store.mark_imported(made.id).await.unwrap();
        store
            .record(&NewNotice {
                conversation: made.id,
                kind: NoticeKind::TurnEnd,
                source: "desk".into(),
                about: None,
                dedupe: "a".into(),
                text: "Ticket 1 finished.".into(),
                at: chrono::Utc::now(),
                digest: None,
            })
            .await
            .unwrap();
        let on = store.conversation(made.id).await.unwrap().unwrap();

        switched_off(&bosses, &on, false).await.unwrap();
        let off = store.conversation(made.id).await.unwrap().unwrap();
        assert_eq!(off.pause.as_ref().map(|p| p.why), Some(PauseWhy::Config));
        assert!(off.imported_at.is_none(), "owed its classic work again");
        assert!(
            store.pending(made.id, 10).await.unwrap().is_empty(),
            "what waited is handed back"
        );
        assert_eq!(off.key, key, "kept for its boss's switch back");

        switched_off(&bosses, &off, true).await.unwrap();
        let aside = store.conversation(made.id).await.unwrap().unwrap();
        assert!(
            aside.key.scope.starts_with("main#left-"),
            "{}",
            aside.key.scope
        );
        assert_eq!(
            store.find(&key).await.unwrap(),
            None,
            "out of the next one's way"
        );
        switched_off(&bosses, &aside, true).await.unwrap();
        assert_eq!(
            store.conversation(made.id).await.unwrap().unwrap().key,
            aside.key,
            "set aside once"
        );
    }
    #[tokio::test]
    async fn a_conversations_children_pause_with_it_and_stay_its_own() {
        let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
        let store = bosses.store.as_ref();
        let main = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
            .await
            .unwrap();
        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();

        switched_off(&bosses, &main, true).await.unwrap();
        let off = store.conversation(thread.id).await.unwrap().unwrap();
        assert_eq!(off.pause.as_ref().map(|p| p.why), Some(PauseWhy::Config));
        let main = store.conversation(main.id).await.unwrap().unwrap();
        assert_eq!(
            off.key.family(),
            main.key.scope,
            "set aside with its main, never under the next one"
        );
    }
}
