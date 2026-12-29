//! The person's Resume on a conversation (DW-979): every pause they may
//! lift is lifted, by what lifts it ([`PauseWhy::lifted_by`]), and one they
//! can't says why it stays. The same for a main conversation's banner and a
//! channel's pane, on whichever replica the person reaches.

use eyre::Result;

use super::limit::Limits;
use super::store::{Conversation, Lifter, PauseWhy};
use super::Bosses;

/// What the person's Resume did to a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resumed {
    /// Its pause for this lifted: it runs again.
    Lifted(PauseWhy),
    /// It stays paused: why, in words.
    Stays(String),
    /// Nothing paused it.
    Running,
}

/// What the person is told of a pause their Resume can't lift here.
const SET_ELSEWHERE: &str = "It stays paused until the setting that paused it changes back.";
/// What the person is told while they have stopped all of Desk's work.
const ALL_STOPPED: &str =
    "It stays paused: you stopped all of Desk's work. Let it go on again to bring it back.";
/// What the person is told of a conversation paused anew as they resumed it.
const PAUSED_AGAIN: &str = "It was paused again just now; look again for why.";
/// What the person is told where this hub weighs no limits.
const NO_LIMITS: &str = "It stays paused: this hub can't weigh its limits just now.";

/// The person resumes `c`, read again now: lifted, or why it stays, and
/// each conversation lifted woken. `limits` weighs a limit's pause, where
/// this hub has them.
pub(crate) async fn resume(
    bosses: &Bosses,
    limits: Option<&Limits>,
    c: &Conversation,
) -> Result<Resumed> {
    let store = bosses.store.as_ref();
    let Some(c) = store.conversation(c.id).await? else {
        return Ok(Resumed::Running);
    };
    let Some(why) = c.pause.as_ref().map(|p| p.why) else {
        return Ok(Resumed::Running);
    };
    let lifted = match (why.lifted_by(), limits) {
        (Lifter::Person, _) if why == PauseWhy::GlobalStop => {
            return Ok(Resumed::Stays(ALL_STOPPED.into()))
        }
        (Lifter::Setting, _) => return Ok(Resumed::Stays(SET_ELSEWHERE.into())),
        (Lifter::Person | Lifter::Retry, _) => match store.resume(c.id, &[why]).await? {
            Some(_) => vec![c.id],
            None => Vec::new(),
        },
        (Lifter::GoOn | Lifter::Recheck, None) => return Ok(Resumed::Stays(NO_LIMITS.into())),
        (Lifter::GoOn, Some(limits)) => {
            let said = limits.go_on(c.id).await?;
            if paused(bosses, &c).await? {
                return Ok(Resumed::Stays(said));
            }
            std::iter::once(c.id)
                .chain(limits.family_of(&c).await?.into_iter().map(|o| o.id))
                .collect()
        }
        (Lifter::Recheck, Some(limits)) => match limits.recheck(&c).await? {
            Some(said) => return Ok(Resumed::Stays(said)),
            None => vec![c.id],
        },
    };
    for id in &lifted {
        bosses.bus.kick(*id).await;
    }
    if c.child.is_none() && why.stops() && !lifted.is_empty() {
        super::conversation::watch_follows(bosses, c.id, true).await;
    }
    // Lifted by nobody here: another replica lifted it first, or it is paused
    // anew, which the person reads on their next look.
    Ok(match lifted.is_empty() {
        true if paused(bosses, &c).await? => Resumed::Stays(PAUSED_AGAIN.into()),
        _ => Resumed::Lifted(why),
    })
}

/// Whether `c` is paused now.
async fn paused(bosses: &Bosses, c: &Conversation) -> Result<bool> {
    Ok(bosses
        .store
        .conversation(c.id)
        .await?
        .is_some_and(|now| now.pause.is_some()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use uuid::Uuid;

    use super::*;
    use crate::boss::bus::LocalBus;
    use crate::boss::limit::tests::{memory, Install};

    fn bosses(install: &Install) -> Bosses {
        Bosses {
            store: install.store(),
            bus: Arc::new(LocalBus::default()),
        }
    }

    async fn paused(install: &Install, c: &Conversation, why: PauseWhy) -> Conversation {
        let store = install.store();
        store.pause(c.id, why, None).await.unwrap();
        store.conversation(c.id).await.unwrap().unwrap()
    }

    #[test]
    fn every_pause_but_a_stop_of_everything_and_a_setting_is_the_persons_to_resume() {
        let resumable: Vec<PauseWhy> = PauseWhy::ALL
            .into_iter()
            .filter(|w| w.resumable())
            .collect();
        assert_eq!(
            resumable,
            PauseWhy::ALL
                .into_iter()
                .filter(|w| !matches!(
                    w,
                    PauseWhy::GlobalStop | PauseWhy::Config | PauseWhy::Channels
                ))
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn resume_lifts_each_pause_the_person_may_lift_by_what_lifts_it() {
        for why in [
            PauseWhy::Stop,
            PauseWhy::Failing,
            PauseWhy::Runaway,
            PauseWhy::Plan,
        ] {
            let install = Install::new(memory(), Some((95.0, None)));
            let (_, limits) = install.replica();
            let b = bosses(&install);
            let c = paused(&install, &install.conversation().await, why).await;
            assert_eq!(
                resume(&b, Some(&limits), &c).await.unwrap(),
                Resumed::Lifted(why),
                "{why:?}"
            );
            let now = b.store.conversation(c.id).await.unwrap().unwrap();
            assert!(now.pause.is_none(), "{why:?}: {:?}", now.pause);
        }
        let install = Install::new(memory(), Some((95.0, None)));
        let (_, limits) = install.replica();
        let b = bosses(&install);
        let running = install.conversation().await;
        assert_eq!(
            resume(&b, Some(&limits), &running).await.unwrap(),
            Resumed::Running
        );
    }

    #[tokio::test]
    async fn a_pause_resume_cant_lift_says_why_it_stays() {
        for (why, said, weighed) in [
            (PauseWhy::Channels, SET_ELSEWHERE, true),
            (PauseWhy::Config, SET_ELSEWHERE, true),
            (PauseWhy::GlobalStop, ALL_STOPPED, true),
            (PauseWhy::Runaway, NO_LIMITS, false),
        ] {
            let install = Install::new(memory(), Some((95.0, None)));
            let (_, limits) = install.replica();
            let b = bosses(&install);
            let c = paused(&install, &install.conversation().await, why).await;
            let limits = weighed.then_some(limits.as_ref());
            assert_eq!(
                resume(&b, limits, &c).await.unwrap(),
                Resumed::Stays(said.into()),
                "{why:?}"
            );
            let now = b.store.conversation(c.id).await.unwrap().unwrap();
            assert_eq!(now.pause.map(|p| p.why), Some(why));
        }
    }

    /// Today's stuck channels: a runaway's pause left on a channel long after
    /// main's was lifted is the person's to resume, from the channel.
    #[tokio::test]
    async fn a_channel_left_paused_as_a_runaway_resumes_with_its_family() {
        let install = Install::new(memory(), Some((95.0, None)));
        let (_, limits) = install.replica();
        let b = bosses(&install);
        let main = install.conversation().await;
        let store = install.store();
        let child = store
            .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), "row-1")
            .await
            .unwrap();
        let other = store
            .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), "row-2")
            .await
            .unwrap();
        let child = paused(&install, &child, PauseWhy::Runaway).await;
        paused(&install, &other, PauseWhy::Runaway).await;

        assert_eq!(
            resume(&b, Some(&limits), &child).await.unwrap(),
            Resumed::Lifted(PauseWhy::Runaway)
        );
        for id in [child.id, other.id] {
            let now = store.conversation(id).await.unwrap().unwrap();
            assert!(now.pause.is_none(), "{:?}", now.pause);
        }
    }
}
