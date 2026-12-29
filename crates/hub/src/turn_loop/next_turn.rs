//! A follow-up a Desk DM turn took in after its run last looked: the person
//! was told it was taken in, but the run never read it. It is kept after the
//! turn's answer, under the client's id and stamped when it arrived, and the
//! hub answers it itself as the conversation's next turn, whether or not any
//! Desk is there to ask again. A Desk reconciles both by that id.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use workforce_agent::tools::approval::SelfServe;
use workforce_common::channels::desk::{DeskPlace, DeskSpeaker, DeskTurn, DeskTurnContext};
use workforce_common::session::{Session, SessionStore};
use workforce_common::trust::TrustLevel;

use crate::hub_core::live_turns::{Ending, Heard, HeardLog, LiveTurn, TurnBusy};
use crate::serve::AgentService;
use crate::session_turn_claim::{held, SessionTurnClaim};
use crate::shutdown::Settling;
use crate::turn_loop::kept_if::{kept_if, Look};

/// How long the next turn waits for the turns before it to let the session
/// go.
const WAIT: Duration = Duration::from_secs(20 * 60);

/// How often a DM another copy of the hub holds is looked at again.
const RECHECK: Duration = Duration::from_millis(500);

/// How long a refused turn's sender waits for its follow-ups to be kept:
/// past it, another copy has the DM, and they are kept once that one lets it
/// go.
const KEPT_WITHIN: Duration = Duration::from_secs(2);

/// What a turn does with the follow-ups its run never read: those to keep
/// with the ones it read (before its answer), and those to keep after its
/// answer and answer as the next turn.
#[derive(Debug, Default)]
pub(crate) struct Unread {
    pub now: Vec<Heard>,
    pub after: Vec<Heard>,
}

/// [`Unread`] for a turn asked in `desk`. In the person's DM they are the
/// next turn's, each under an id a Desk can know it by (the client's, else
/// one of the hub's); anywhere else (a room, a chat that isn't Desk's) they
/// are kept as the turn always kept them. Notices a boss's runner gave the
/// turn are neither, nor is what the person said from a phone: whoever gave
/// them to the turn gives them again.
pub(crate) fn unread_plan(desk: Option<&DeskTurnContext>, unread: Vec<Heard>) -> Unread {
    let unread = unread.into_iter().filter(|heard| {
        !heard.external_id.as_deref().is_some_and(|id| {
            crate::boss::inbox::is_given(id) || crate::desk_crew::deliver::phone_of(id).is_some()
        })
    });
    match desk {
        Some(desk) if matches!(desk.turn.place, DeskPlace::Dm { .. }) => Unread {
            now: Vec::new(),
            after: unread
                .map(|heard| Heard {
                    external_id: Some(asked_as(heard.external_id.as_deref()).to_string()),
                    ..heard
                })
                .collect(),
        },
        _ => Unread {
            now: unread.collect(),
            after: Vec::new(),
        },
    }
}

/// The Desk turn the follow-ups a turn took in are heard in, and the trust
/// they are kept at: its own, at the turn's `trust`, or, for a turn of the
/// person's DM that came from no Desk (the crew's own), the person's turn
/// there, at theirs.
pub(crate) fn heard_in(
    desk: Option<&DeskTurnContext>,
    channel: &str,
    trust: Option<TrustLevel>,
) -> (Option<DeskTurnContext>, Option<TrustLevel>) {
    match desk {
        Some(desk) => (Some(desk.clone()), trust),
        None if channel == workforce_common::channels::DESK_CHANNEL => {
            (Some(persons_dm_turn(channel)), None)
        }
        None => (None, trust),
    }
}

/// The person's own turn in their DM on `channel`.
fn persons_dm_turn(channel: &str) -> DeskTurnContext {
    DeskTurnContext::new(
        DeskTurn {
            place: DeskPlace::Dm { thread: None },
            speaker: DeskSpeaker::Person,
            hop: 0,
            context: Vec::new(),
            message: None,
            spoken: false,
            voice: None,
            members: Vec::new(),
            edit: None,
            starts_thread: false,
        },
        channel,
        None,
        false,
        None,
        uuid::Uuid::new_v4().to_string(),
    )
}

/// The id a follow-up is known by as the next turn's question.
fn asked_as(id: Option<&str>) -> uuid::Uuid {
    id.and_then(|id| uuid::Uuid::parse_str(id).ok())
        .unwrap_or_else(uuid::Uuid::new_v4)
}

/// The next turn of `desk`'s conversation, asked with the follow-up kept
/// last of `after`: its question is that message, already in the session.
pub(crate) fn next_of(
    desk: &DeskTurnContext,
    after: &[Heard],
) -> Option<(DeskTurnContext, String)> {
    let last = after.last()?;
    let asked = asked_as(last.external_id.as_deref());
    Some((
        DeskTurnContext {
            turn: DeskTurn {
                message: Some(asked),
                ..desk.turn.clone()
            },
            target: desk.target.clone(),
            turn_ref: None,
            reply_id: uuid::Uuid::new_v4().to_string(),
        },
        last.text.clone(),
    ))
}

tokio::task_local! {
    /// Set around a turn [`answer_left`] runs: it answers the question the
    /// conversation holds under its id, or nothing.
    static HELD_ONLY: ();
}

/// Whether the turn being set up may answer only a question the
/// conversation already holds, never one it adds.
pub(crate) fn held_only() -> bool {
    HELD_ONLY.try_with(|_| ()).is_ok()
}

/// What a turn [`answer_left`] runs comes to when the question it was to
/// answer is no longer held: answered since (the person asked again), or
/// left behind in a session a rollover sealed.
#[derive(Debug)]
pub(crate) struct NothingHeld;

impl std::fmt::Display for NothingHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the follow-up is no longer waiting for an answer")
    }
}

impl std::error::Error for NothingHeld {}

/// Who asks, and where, for [`answer_left`].
pub(crate) struct NextTurn {
    pub session_id: String,
    pub channel: String,
    pub user: String,
    pub run_as: String,
    pub trust_level: Option<TrustLevel>,
    pub desk: DeskTurnContext,
    pub prompt: String,
    /// The ids of all the follow-ups kept for it, its question's last.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub kept: Vec<String>,
}

/// The ids the follow-ups `of` are kept under, each once.
pub(crate) fn ids_of(of: &[Heard]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in of.iter().filter_map(|h| h.external_id.as_ref()) {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids
}

/// Has the follow-ups `heard` holds of a turn of `owner`'s DM that ended
/// before its own message was kept answered as the DM's next turn: kept
/// there, each once, as a turn's unread ones are ([`unread_plan`]), while no
/// other turn has the DM on any copy of the hub ([`keep_left`]). `looks`
/// gives the look at those with some ids: they are neither kept nor answered
/// when it refuses them, and not answered when it does by the time that turn
/// runs. The turn, `live` until they are kept, has its inbox closed, so none
/// is taken in after these and no other turn begins here before them.
pub(crate) async fn answer_heard(
    service: &Arc<AgentService>,
    owner: &str,
    heard: &HeardLog,
    live: LiveTurn,
    looks: impl Fn(Vec<String>) -> Look + Send,
) -> eyre::Result<()> {
    let channel = workforce_common::channels::DESK_CHANNEL;
    let (desk, trust_level) = heard_in(None, channel, None);
    let after = unread_plan(desk.as_ref(), heard.take()).after;
    let Some((next, prompt)) = desk.as_ref().and_then(|desk| next_of(desk, &after)) else {
        return Ok(());
    };
    let kept = ids_of(&after);
    let (look, last) = (
        looks(kept.clone()),
        looks(ids_of(&after[after.len() - 1..])),
    );
    let left = LeftInDm {
        agent: service.agent_id.as_str().to_string(),
        owner: owner.to_string(),
        after,
        trust_level,
        desk,
    };
    let (service, owner) = (Arc::clone(service), owner.to_string());
    let settling = Settling::begin();
    let mut answers = Box::pin(async move {
        let _held = (live, settling);
        let next = NextTurn {
            session_id: keep_left(&service.sessions, left, &look).await?,
            channel: channel.to_string(),
            user: owner.clone(),
            run_as: owner,
            trust_level,
            desk: next,
            prompt,
            kept,
        };
        tokio::spawn(kept_if(Some(last), answer_left(service, next)));
        eyre::Ok(())
    });
    tokio::select! {
        biased;
        kept = &mut answers => kept,
        () = tokio::time::sleep(KEPT_WITHIN) => {
            tokio::spawn(async move {
                if let Err(e) = answers.await {
                    tracing::warn!(error = %format!("{e:#}"), "a refused turn's follow-ups weren't answered");
                }
            });
            Ok(())
        }
    }
}

/// The follow-ups a turn of `owner`'s DM with `agent` left (`after`), and
/// the Desk turn they are heard in.
pub(crate) struct LeftInDm {
    pub agent: String,
    pub owner: String,
    pub after: Vec<Heard>,
    pub trust_level: Option<TrustLevel>,
    pub desk: Option<DeskTurnContext>,
}

/// Keeps what `left` says after all the DM holds, unless `look` refuses it:
/// the session it is in. The DM is claimed from before it is read until they
/// are saved, waiting out the turn another copy of the hub has there: kept
/// ahead of that turn's answer, they would pass for answered by it. A claim
/// is no bar to a turn of this copy's: its live turn there must be the
/// caller's.
pub(crate) async fn keep_left(
    sessions: &Arc<dyn SessionStore>,
    left: LeftInDm,
    look: &Look,
) -> eyre::Result<String> {
    let LeftInDm {
        agent,
        owner,
        after,
        trust_level,
        desk,
    } = left;
    let claimed = claimed_dm(sessions, &agent, &owner).await;
    // Never dropped for want of the claim: a hub that stops keeps them as
    // the DM stands.
    let (mut dm, claim) = match claimed {
        Some((dm, claim)) => (dm, Some(claim)),
        None => (dm_of(sessions, &agent, &owner)?, None),
    };
    let kept = async {
        look().await?;
        let from = dm.messages.len();
        super::records::keep_heard(&mut dm, after, trust_level, desk.as_ref());
        let said = crate::serve::save_left_archiving(sessions, &mut dm, from..)?;
        // Kept in the conversation, they are answered archived or not.
        crate::serve::archive_answered(sessions.as_ref(), &dm.id, &said);
        eyre::Ok(dm.id.clone())
    }
    .await;
    if let Some(claim) = claim {
        claim.release().await;
    }
    kept
}

fn dm_of(sessions: &Arc<dyn SessionStore>, agent: &str, owner: &str) -> eyre::Result<Session> {
    sessions.get_or_create(workforce_common::channels::DESK_CHANNEL, owner, agent)
}

/// Whether a DM that couldn't be claimed for `error` is tried again: another
/// turn has it, or the store failed in a way that may pass (a busy pool, a
/// lost connection, a restart).
pub(crate) fn may_come(error: &eyre::Report) -> bool {
    held(error) || workforce_postgres::passes(error)
}

/// `owner`'s DM with `agent` as it stands once claimed. None when it can't
/// be within [`WAIT`], or the hub stops first.
async fn claimed_dm(
    sessions: &Arc<dyn SessionStore>,
    agent: &str,
    owner: &str,
) -> Option<(Session, SessionTurnClaim)> {
    let claim = || -> eyre::Result<(Session, SessionTurnClaim)> {
        let dm = dm_of(sessions, agent, owner)?;
        let claim = SessionTurnClaim::acquire_or_held(sessions, &dm.id)?;
        let now = dm_of(sessions, agent, owner)?;
        match now.id == dm.id {
            true => Ok((now, claim)),
            // It went on in another session meanwhile.
            false => Err(TurnBusy.into()),
        }
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        match claim() {
            Ok(claimed) => return Some(claimed),
            Err(e) if may_come(&e) => {}
            Err(e) => {
                tracing::warn!(agent, error = %format!("{e:#}"), "a DM couldn't be claimed for its follow-ups");
                return None;
            }
        }
        tokio::select! {
            () = crate::shutdown::begun() => return None,
            () = tokio::time::sleep_until(deadline) => return None,
            () = tokio::time::sleep(RECHECK) => {}
        }
    }
}

/// Answers the follow-up `next` names as the session's next turn, once the
/// turn before it has let the session go, and tells the person's Desks of
/// the answer. No client is needed: a Desk that is there reads it by its
/// ids, and one that comes later reads it from the conversation. When no turn
/// could take it up and its conversation is over, the person is told
/// (`CrewHub::tell_unread`).
pub(crate) async fn answer_left(service: Arc<AgentService>, next: NextTurn) {
    let (service, next) = (&service, &next);
    let settled = &AtomicBool::new(false);
    match crate::live_turns::when_free(
        service,
        || Some(next.session_id.clone()),
        WAIT,
        crate::shutdown::begun(),
        move || attempt(service, next, settled),
    )
    .await
    {
        Ok(answer) => announce(service, next, &answer).await,
        Err(e) if e.downcast_ref::<NothingHeld>().is_some() => {
            tracing::info!(session = %next.session_id, "a follow-up its turn never read was answered meanwhile; nothing to run");
        }
        Err(e) => {
            tracing::warn!(session = %next.session_id, error = %e, "answering a follow-up its turn never read failed");
        }
    }
    #[cfg(feature = "postgres")]
    if !settled.load(Ordering::SeqCst) {
        if let Some(crew) = crate::desk_crew::for_service(service) {
            crew.tell_unread(service, &next.session_id, &next.channel, &next.kept)
                .await;
        }
    }
}

/// Runs the turn `next` once. `settled` says that a turn took the follow-ups
/// up, or its look refused them, which tells the person itself.
async fn attempt(
    service: &Arc<AgentService>,
    next: &NextTurn,
    settled: &AtomicBool,
) -> eyre::Result<String> {
    let (mut live, inbox) = service
        .begin_live_turn(&next.session_id, SelfServe::Unanswerable, Some(&next.desk))
        .await?;
    // Before a command in it runs.
    if let Err(refused) = super::kept_if::looked().await {
        settled.store(true, Ordering::SeqCst);
        return Err(refused);
    }
    let progress = HELD_ONLY
        .scope(
            (),
            crate::serve::chat_turn(service.process_message_with_progress(
                &next.channel,
                &next.user,
                Some(&next.run_as),
                &next.prompt,
                None,
                Some(&next.session_id),
                None,
                None,
                None,
                None,
                Some(inbox),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                next.trust_level,
                Some(live.cancel_token()),
                None,
                Some(&next.desk),
            )),
        )
        .await?;
    settled.store(true, Ordering::SeqCst);
    let quick =
        crate::quick_reply::QuickTo::at(Arc::clone(service), &next.user, next.desk.target.clone());
    let conducted = crate::live_turns::conduct(
        &mut live,
        service,
        progress,
        |mut rx| async move { while rx.recv().await.is_some() {} },
        Some(quick),
    )
    .await;
    match conducted.ending {
        Ending::Finished(result) => Ok(result?.response),
        Ending::Stopped => Err(crate::hub_core::live_turns::TurnStopped.into()),
        Ending::Failed(e) => Err(eyre::eyre!("the next turn did not finish: {e}")),
    }
}

async fn announce(service: &AgentService, next: &NextTurn, answer: &str) {
    let session = match service.sessions.get(&next.session_id) {
        Ok(Some(session)) => session,
        _ => return,
    };
    let owner = session.owner.clone();
    if let Err(e) = crate::desk_surface::resumed(service, &session, &owner, answer).await {
        tracing::warn!(session = %next.session_id, error = %e, "telling Desk of a follow-up's answer failed");
    }
}
