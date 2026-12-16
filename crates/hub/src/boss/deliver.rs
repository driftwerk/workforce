//! Every word a boss puts before the person asks their update settings
//! first ([`gate`]): it goes right away, is held for the next roundup, or
//! is kept for when they ask. What is held or kept is in the store, once
//! however often it is said, for the roundup to fold in.

use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use eyre::Result;
use uuid::Uuid;
use workforce_common::channels::desk::DeliveryKind;
use workforce_common::oversight::Cadence;
use workforce_desk::update_cadence::{gate, next_roundup, quiet_now, Gate, Saying};
use workforce_desk::update_write::EventKind;

use super::store::{BossStore, Conversation, Held, HeldKind, Keeping};
use crate::desk_surface::Stamp;
use crate::serve::AgentService;

/// How long after the person's words a word of the boss's about them is
/// still its answer to them: past it, it is a problem it reports.
const ANSWER_WITHIN: Duration = Duration::minutes(30);

/// A word of the boss's for the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Word {
    pub text: String,
    /// The thread of their DM it goes in, if any.
    pub thread: Option<String>,
    pub saying: Saying,
    /// The event it tells of: said again, it is the one held row.
    pub event: String,
}

/// What became of a word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivered {
    Now,
    /// Held for the roundup at this time, if one is to come.
    Held(Option<DateTime<Utc>>),
    Kept,
}

impl Delivered {
    /// What the boss is told of a word that wasn't delivered now, the
    /// roundup's time in `tz`.
    pub(crate) fn unsent(self, tz: Tz) -> Option<String> {
        match self {
            Self::Now => None,
            Self::Held(at) => Some(format!(
                "Held for the {} roundup, as the person's settings say. It is kept: don't send it again.",
                at.map_or("next".into(), |at| at.with_timezone(&tz).format("%H:%M").to_string())
            )),
            Self::Kept => Some(
                "Kept for when they ask, as the person's settings say. It is counted in the next roundup."
                    .into(),
            ),
        }
    }
}

/// How a hub's word about the person's words of `heard_at` is weighed at
/// `now`: their answer while they are likely still there, a problem after.
pub(crate) fn answering(heard_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Saying {
    match heard_at {
        Some(at) if now - at <= ANSWER_WITHIN => Saying::Answer,
        _ => Saying::Report(EventKind::Problem),
    }
}

/// How a boss's word to the person is weighed: its answer to them when
/// its turn was given their words where it tells them (`answers`), else a
/// report of `kind`, progress when unsaid.
pub(crate) fn telling(answers: bool, kind: Option<EventKind>) -> Saying {
    match answers {
        true => Saying::Answer,
        false => Saying::Report(kind.unwrap_or(EventKind::Progress)),
    }
}

/// What a word is kept as when it is held: none for an answer, which never
/// is.
fn kind_of(saying: Saying) -> Option<HeldKind> {
    Some(match saying {
        Saying::Answer => return None,
        Saying::NeedsYou | Saying::Report(EventKind::NeedsYou) => HeldKind::NeedsYou,
        Saying::Stopped | Saying::Report(EventKind::Stopped) => HeldKind::Stopped,
        Saying::Report(EventKind::Problem) => HeldKind::Problem,
        Saying::Report(EventKind::Finished) => HeldKind::Finished,
        Saying::Report(EventKind::Progress) => HeldKind::Progress,
        Saying::Report(EventKind::Routine) => HeldKind::Routine,
        Saying::Decision { .. } => HeldKind::Decision,
    })
}

/// The id of `c`'s held row of `text` telling of `event`.
fn held_id(c: Uuid, event: &str, text: &str) -> Uuid {
    Uuid::new_v5(&c, format!("{event}\n{text}").as_bytes())
}

/// Posts `word`, the hub's own, in `c`'s person's DM or its thread the
/// word names, as a notice weighed as `stamp` says.
pub(crate) async fn notice(
    service: &AgentService,
    c: &Conversation,
    word: &Word,
    stamp: Stamp,
) -> Result<()> {
    crate::desk_surface::deliver(
        service,
        &c.key.person,
        &super::person::told_target(word.thread.clone()),
        crate::desk_surface::Delivery::text(DeliveryKind::Notice, &word.text).stamped(stamp),
    )
    .await
    .map(drop)
}

/// Delivers `word` to `c`'s person as `cadence` lets it, its times in
/// `tz`: posted by `post` with how it was weighed, or kept in `store`.
pub(crate) async fn deliver<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    cadence: &Cadence,
    tz: Tz,
    word: &Word,
    post: F,
) -> Result<Delivered>
where
    F: FnOnce(Stamp) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let now = Utc::now();
    let Some(kind) = kind_of(word.saying) else {
        post(Stamp::ANSWER).await?;
        return Ok(Delivered::Now);
    };
    let keeping = match gate(word.saying, cadence, quiet_now(cadence, now, &tz)) {
        Gate::Now { notify } => {
            post(Stamp {
                notify,
                said: Some(kind.as_str()),
            })
            .await?;
            return Ok(Delivered::Now);
        }
        Gate::Hold => Keeping::Hold,
        Gate::Keep => Keeping::Keep,
    };
    store
        .hold(&Held {
            id: held_id(c.id, &word.event, &word.text),
            conversation: c.id,
            kind,
            keeping,
            about: None,
            text: word.text.clone(),
            card: None,
            at: now,
            roundup: None,
            settled_at: None,
        })
        .await?;
    Ok(match keeping {
        Keeping::Hold => Delivered::Held(next_roundup(cadence, now, &tz)),
        Keeping::Keep => Delivered::Kept,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boss::store::MemoryBossStore;
    use crate::boss::BossKey;
    use workforce_common::oversight::{Route, WorkingNotes};

    fn word(saying: Saying, text: &str) -> Word {
        Word {
            text: text.into(),
            thread: None,
            saying,
            event: "turn-1".into(),
        }
    }

    async fn conversation(store: &MemoryBossStore) -> Conversation {
        store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "the-person"))
            .await
            .unwrap()
    }

    fn quiet_hours_off(c: Cadence) -> Cadence {
        Cadence {
            quiet_hours: None,
            ..c
        }
    }

    /// Delivers `word` by `cadence`, and what `post` was given.
    async fn delivered(
        store: &MemoryBossStore,
        c: &Conversation,
        cadence: &Cadence,
        word: &Word,
    ) -> (Delivered, Option<Stamp>) {
        let posted = parking_lot::Mutex::new(None);
        let d = deliver(store, c, cadence, chrono_tz::UTC, word, |stamp| {
            *posted.lock() = Some(stamp);
            async { Ok(()) }
        })
        .await
        .unwrap();
        (d, posted.into_inner())
    }

    #[tokio::test]
    async fn an_answer_always_goes_and_notifies() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let quiet = Cadence::preset("very_quiet").unwrap();
        let (d, stamp) = delivered(&store, &c, &quiet, &word(Saying::Answer, "Yes, merged.")).await;
        assert_eq!(d, Delivered::Now);
        assert_eq!(stamp, Some(Stamp::ANSWER));
        assert!(store.held(c.id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_report_goes_held_or_kept_by_its_row_and_once() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let balanced = Cadence {
            also_to: workforce_common::oversight::AlsoTo {
                desk: false,
                ..Cadence::default().also_to
            },
            ..quiet_hours_off(Cadence::default())
        };
        let problem = word(Saying::Report(EventKind::Problem), "CI is red on lint.");
        let (d, stamp) = delivered(&store, &c, &balanced, &problem).await;
        assert_eq!(d, Delivered::Now);
        assert_eq!(
            stamp,
            Some(Stamp {
                notify: false,
                said: Some("problem")
            })
        );

        let finished = word(Saying::Report(EventKind::Finished), "PR #620 merged.");
        let (d, stamp) = delivered(&store, &c, &balanced, &finished).await;
        assert!(matches!(d, Delivered::Held(Some(_))), "{d:?}");
        assert_eq!(stamp, None, "nothing posted");
        delivered(&store, &c, &balanced, &finished).await;
        let held = store.held(c.id).await.unwrap();
        assert_eq!(held.len(), 1, "said twice, held once");
        assert_eq!(
            (held[0].kind, held[0].keeping, held[0].text.as_str()),
            (HeldKind::Finished, Keeping::Hold, "PR #620 merged.")
        );
        let again = Word {
            event: "turn-2".into(),
            ..finished
        };
        delivered(&store, &c, &balanced, &again).await;
        assert_eq!(
            store.held(c.id).await.unwrap().len(),
            2,
            "another event's word is its own"
        );

        let routine = word(Saying::Report(EventKind::Routine), "Nudged session 3.");
        let (d, stamp) = delivered(&store, &c, &balanced, &routine).await;
        assert_eq!((d, stamp), (Delivered::Kept, None));
        assert_eq!(store.held(c.id).await.unwrap()[2].keeping, Keeping::Keep);
    }

    #[tokio::test]
    async fn the_boss_stopping_follows_its_own_row() {
        let store = MemoryBossStore::default();
        let c = conversation(&store).await;
        let held = Cadence {
            stopped: Route::Roundup,
            working_notes: WorkingNotes::Off,
            ..quiet_hours_off(Cadence::default())
        };
        let (d, _) = delivered(&store, &c, &held, &word(Saying::Stopped, "Back.")).await;
        assert!(matches!(d, Delivered::Held(_)));
        assert_eq!(store.held(c.id).await.unwrap()[0].kind, HeldKind::Stopped);
        let now = quiet_hours_off(Cadence::default());
        let (d, stamp) = delivered(&store, &c, &now, &word(Saying::Stopped, "Failing.")).await;
        assert_eq!(d, Delivered::Now);
        assert_eq!(stamp.and_then(|s| s.said), Some("stopped"));
    }

    #[test]
    fn a_hub_word_answers_the_person_only_while_they_are_likely_there() {
        let now = Utc::now();
        assert_eq!(
            answering(Some(now - Duration::minutes(5)), now),
            Saying::Answer
        );
        assert_eq!(
            answering(Some(now - Duration::minutes(31)), now),
            Saying::Report(EventKind::Problem)
        );
        assert_eq!(answering(None, now), Saying::Report(EventKind::Problem));
    }

    #[test]
    fn what_the_boss_is_told_of_a_word_not_sent() {
        let at = DateTime::parse_from_rfc3339("2026-12-16T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(Delivered::Now.unsent(chrono_tz::UTC), None);
        assert_eq!(
            Delivered::Held(Some(at)).unsent(chrono_tz::Europe::London).as_deref(),
            Some("Held for the 14:00 roundup, as the person's settings say. It is kept: don't send it again.")
        );
        assert!(Delivered::Held(None)
            .unsent(chrono_tz::UTC)
            .is_some_and(|s| s.starts_with("Held for the next roundup")));
        assert!(Delivered::Kept
            .unsent(chrono_tz::UTC)
            .is_some_and(|s| s.contains("counted in the next roundup")));
    }
}
