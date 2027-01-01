//! A boss's holds on its sessions at Act fully, each on one of the
//! person's directives (`boss_holds`): kept in Postgres, so a hold lasts
//! until what ends it, whatever restarts in between.

use eyre::{eyre, Result};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::open_item::{ClosedBy, OpenState};
use crate::store::DeskStore;

/// What ends a hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Until {
    PersonAnswers,
    DirectiveWithdrawn,
    /// What the boss records as met, in words ("CI green at the head").
    Condition(String),
}

impl Until {
    /// What a boss said ends it: `person_answers`, `directive_withdrawn`,
    /// or a condition in its own words. None for nothing said.
    pub fn of(raw: &str) -> Option<Self> {
        match raw.trim() {
            "" => None,
            "person_answers" => Some(Self::PersonAnswers),
            "directive_withdrawn" => Some(Self::DirectiveWithdrawn),
            c => Some(Self::Condition(c.to_string())),
        }
    }

    fn columns(&self) -> (&'static str, Option<&str>) {
        match self {
            Self::PersonAnswers => ("person_answers", None),
            Self::DirectiveWithdrawn => ("directive_withdrawn", None),
            Self::Condition(c) => ("condition", Some(c)),
        }
    }

    fn read(until: &str, condition: Option<String>) -> Result<Self> {
        match (until, condition) {
            ("person_answers", _) => Ok(Self::PersonAnswers),
            ("directive_withdrawn", _) => Ok(Self::DirectiveWithdrawn),
            ("condition", Some(c)) => Ok(Self::Condition(c)),
            (other, _) => Err(eyre!("a hold kept as {other:?} isn't one")),
        }
    }
}

/// A session held on one of the person's directives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub session: Uuid,
    pub boss: String,
    /// The person whose directive it is.
    pub owner: String,
    pub directive_id: Uuid,
    /// The open item that asks them its question.
    pub question: Uuid,
    pub until: Until,
}

fn hold(r: &Row) -> Result<Hold> {
    Ok(Hold {
        session: r.try_get(0)?,
        boss: r.try_get(1)?,
        owner: r.try_get(2)?,
        directive_id: r.try_get(3)?,
        question: r.try_get(4)?,
        until: Until::read(r.try_get(5)?, r.try_get(6)?)?,
    })
}

impl DeskStore {
    /// Keeps `h`, in place of any hold its session was under.
    pub async fn hold_put(&self, h: &Hold) -> Result<()> {
        let (until, condition) = h.until.columns();
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO boss_holds \
                 (session_id, boss, owner, directive_id, question, until, condition) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT (session_id) DO UPDATE \
                 SET boss = EXCLUDED.boss, owner = EXCLUDED.owner, \
                 directive_id = EXCLUDED.directive_id, question = EXCLUDED.question, \
                 until = EXCLUDED.until, condition = EXCLUDED.condition",
                &[
                    &h.session,
                    &h.boss,
                    &h.owner,
                    &h.directive_id,
                    &h.question,
                    &until,
                    &condition,
                ],
            )
            .await?;
        Ok(())
    }

    /// The hold `session` is under, if any.
    pub async fn hold_of(&self, session: Uuid) -> Result<Option<Hold>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT session_id, boss, owner, directive_id, question, until, condition \
                 FROM boss_holds WHERE session_id = $1",
                &[&session],
            )
            .await?
            .as_ref()
            .map(hold)
            .transpose()
    }

    /// The hold `session` is under now, if any: one whose directive was
    /// withdrawn, or whose question the person answered when that ends it,
    /// is over. Read alone, it is dropped by neither: an answer that didn't
    /// reach its boss opens its question again, and the hold stands with it;
    /// a session is told of a directive withdrawn before its hold goes
    /// ([`Self::hold_over`]).
    pub async fn hold_standing(&self, session: Uuid) -> Result<Option<Hold>> {
        let Some(h) = self.hold_of(session).await? else {
            return Ok(None);
        };
        // What can't be read ends no hold.
        let over = matches!(self.hold_withdrawn(&h).await, Ok(true))
            || matches!(self.hold_answered(&h).await, Ok(true));
        Ok((!over).then_some(h))
    }

    /// Whether the directive `h` is on no longer stands.
    pub async fn hold_withdrawn(&self, h: &Hold) -> Result<bool> {
        Ok(self.directive_of(&h.owner, h.directive_id).await?.is_none())
    }

    /// Whether the person's answer ends `h`, and its question is closed now:
    /// by them, or by its boss for them. One closed any other way (its
    /// session ended or went on by itself, it lapsed), or that isn't there,
    /// was answered by nobody, and `h` stands.
    pub async fn hold_answered(&self, h: &Hold) -> Result<bool> {
        if h.until != Until::PersonAnswers {
            return Ok(false);
        }
        Ok(self.open_item(h.question).await?.is_some_and(|i| {
            i.state == OpenState::Closed
                && matches!(i.closed_by, Some(ClosedBy::Person | ClosedBy::Boss))
        }))
    }

    /// The hold kept on `session` that its answered question ended, its
    /// directive still standing. The answer may not have reached its boss
    /// yet, and may not reach it: it is never read as if no hold was.
    pub async fn hold_closed(&self, session: Uuid) -> Result<Option<Hold>> {
        let Some(h) = self.hold_of(session).await? else {
            return Ok(None);
        };
        let closed = !self.hold_withdrawn(&h).await? && self.hold_answered(&h).await?;
        Ok(closed.then_some(h))
    }

    /// Every hold kept, over or not; one that can't be read is passed over.
    pub async fn holds(&self) -> Result<Vec<Hold>> {
        let client = self.pool().get().await?;
        Ok(client
            .query(
                "SELECT session_id, boss, owner, directive_id, question, until, condition \
                 FROM boss_holds ORDER BY session_id",
                &[],
            )
            .await?
            .iter()
            .filter_map(|r| {
                hold(r)
                    .inspect_err(|e| {
                        let session = r.try_get::<_, Uuid>(0).ok();
                        tracing::warn!(?session, error = %format!("{e:#}"), "a kept hold couldn't be read");
                    })
                    .ok()
            })
            .collect())
    }

    /// Drops `h`, over, unless its session is held on another directive or
    /// question by now: whether it did.
    pub async fn hold_over(&self, h: &Hold) -> Result<bool> {
        let client = self.pool().get().await?;
        let dropped = client
            .execute(
                "DELETE FROM boss_holds \
                 WHERE session_id = $1 AND question = $2 AND directive_id = $3",
                &[&h.session, &h.question, &h.directive_id],
            )
            .await?;
        Ok(dropped > 0)
    }

    /// Ends `session`'s hold: the one it ended, if it was held.
    pub async fn hold_end(&self, session: Uuid) -> Result<Option<Hold>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "DELETE FROM boss_holds WHERE session_id = $1 \
                 RETURNING session_id, boss, owner, directive_id, question, until, condition",
                &[&session],
            )
            .await?
            .as_ref()
            .map(hold)
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::open_item::{NewItem, OpenKind, SETTLED_WHY};
    use crate::preference::{PrefState, MAIN};
    use crate::rooms::YOU;

    fn held(session: Uuid, until: Until) -> Hold {
        Hold {
            session,
            boss: "sarah".into(),
            owner: "you".into(),
            directive_id: Uuid::new_v4(),
            question: Uuid::new_v4(),
            until,
        }
    }

    #[tokio::test]
    async fn a_hold_is_kept_replaced_and_ended_with_what_ends_it() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let s = Uuid::new_v4();
            assert_eq!(store.hold_of(s).await.unwrap(), None);
            for until in [
                Until::PersonAnswers,
                Until::DirectiveWithdrawn,
                Until::Condition("CI green at the head".into()),
            ] {
                let h = held(s, until);
                store.hold_put(&h).await.unwrap();
                assert_eq!(store.hold_of(s).await.unwrap(), Some(h));
            }
            let last = store.hold_of(s).await.unwrap();
            assert_eq!(store.hold_end(s).await.unwrap(), last);
            assert_eq!(store.hold_of(s).await.unwrap(), None);
            assert_eq!(store.hold_end(s).await.unwrap(), None);
        })
        .await;
    }

    /// VEL-88: a hold the person's answer ends is over once they answered,
    /// and stands again when that answer didn't reach its boss and its
    /// question opens again: reading it in between never drops it.
    #[tokio::test]
    async fn a_hold_stands_again_when_the_answer_that_ended_it_is_taken_back() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let s = Uuid::new_v4();
            let directive = store
                .directive_own(YOU, MAIN, "Releases need my OK")
                .await
                .unwrap()
                .unwrap();
            let ask = NewItem::ask("sarah", OpenKind::Ask, Some(s), "Merge it now?");
            let question = store.item_open(&ask).await.unwrap().item().id;
            let h = Hold {
                owner: YOU.into(),
                directive_id: directive.id,
                question,
                ..held(s, Until::PersonAnswers)
            };
            store.hold_put(&h).await.unwrap();
            assert_eq!(store.hold_standing(s).await.unwrap(), Some(h.clone()));

            let answered = store.item_close(question, ClosedBy::Person, "You answered: Merge");
            assert!(answered.await.unwrap().is_some());
            assert_eq!(store.hold_standing(s).await.unwrap(), None);
            assert_eq!(store.hold_closed(s).await.unwrap(), Some(h.clone()));

            assert!(store.item_reopen(question).await.unwrap());
            assert_eq!(store.hold_standing(s).await.unwrap(), Some(h.clone()));
            assert_eq!(store.hold_closed(s).await.unwrap(), None);

            // Its directive withdrawn, it is over whatever its question.
            store
                .preference_set_state(directive.id, PrefState::Retired)
                .await
                .unwrap();
            assert_eq!(store.hold_standing(s).await.unwrap(), None);
            // One that can't be read hides none of the others.
            let client = store.pool().get().await.unwrap();
            client
                .execute(
                    "INSERT INTO boss_holds (session_id, boss, owner, directive_id, question, until) \
                     VALUES ($1, 'sarah', 'you', $1, $1, 'someday')",
                    &[&Uuid::new_v4()],
                )
                .await
                .unwrap();
            drop(client);
            assert_eq!(store.holds().await.unwrap(), vec![h]);
        })
        .await;
    }

    /// VEL-88: a session closed closes its question, which is nobody's
    /// answer: resumed, it is still held. One its boss closed for the
    /// person is answered.
    #[tokio::test]
    async fn a_hold_stands_when_its_question_closed_only_as_its_session_ended() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let s = Uuid::new_v4();
            let directive = store
                .directive_own(YOU, MAIN, "Releases need my OK")
                .await
                .unwrap()
                .unwrap();
            for (by, stands) in [(ClosedBy::Session, true), (ClosedBy::Boss, false)] {
                let ask = NewItem::ask("sarah", OpenKind::Ask, Some(s), "Merge it now?");
                let h = Hold {
                    owner: YOU.into(),
                    directive_id: directive.id,
                    question: store.item_open(&ask).await.unwrap().item().id,
                    ..held(s, Until::PersonAnswers)
                };
                store.hold_put(&h).await.unwrap();
                let closed = store.item_close(h.question, by, "web ended.");
                assert!(closed.await.unwrap().is_some());
                let standing = store.hold_standing(s).await.unwrap();
                assert_eq!(standing, stands.then(|| h.clone()), "{by:?}");
                let answered = store.hold_closed(s).await.unwrap();
                assert_eq!(answered, (!stands).then_some(h), "{by:?}");
            }
        })
        .await;
    }

    /// VEL-88: only the person's answer, or their boss's for them, ends a
    /// hold until they answer: settled in the session itself it is theirs
    /// too. A question that lapsed, or isn't there, was answered by nobody.
    #[tokio::test]
    async fn a_question_nobody_answered_ends_no_hold_and_one_settled_in_its_session_does() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let s = Uuid::new_v4();
            let directive = store
                .directive_own(YOU, MAIN, "Releases need my OK")
                .await
                .unwrap()
                .unwrap();
            let h = Hold {
                owner: YOU.into(),
                directive_id: directive.id,
                ..held(s, Until::PersonAnswers)
            };
            store.hold_put(&h).await.unwrap();
            assert_eq!(store.open_item(h.question).await.unwrap(), None);
            assert_eq!(store.hold_standing(s).await.unwrap(), Some(h.clone()));
            for (by, why, stands) in [
                (ClosedBy::Lapsed, "Its plan ended.", true),
                (ClosedBy::Superseded, "Asked again.", true),
                (ClosedBy::Person, SETTLED_WHY, false),
            ] {
                let ask = NewItem::ask("sarah", OpenKind::Ask, Some(s), "Merge it now?");
                let h = Hold {
                    question: store.item_open(&ask).await.unwrap().item().id,
                    ..h.clone()
                };
                store.hold_put(&h).await.unwrap();
                let closed = store.item_close(h.question, by, why);
                assert!(closed.await.unwrap().is_some());
                let standing = store.hold_standing(s).await.unwrap();
                assert_eq!(standing, stands.then_some(h), "{by:?}");
            }
        })
        .await;
    }

    /// A hold read as over is dropped by its own question and directive:
    /// one put in its place since it was read stays.
    #[tokio::test]
    async fn a_hold_that_is_over_never_takes_the_one_that_replaced_it_with_it() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let s = Uuid::new_v4();
            let old = held(s, Until::DirectiveWithdrawn);
            let new = held(s, Until::DirectiveWithdrawn);
            store.hold_put(&old).await.unwrap();
            store.hold_put(&new).await.unwrap();
            assert!(!store.hold_over(&old).await.unwrap());
            // On the same question, for another directive.
            let of_another = Hold {
                question: new.question,
                ..old
            };
            assert!(!store.hold_over(&of_another).await.unwrap());
            assert_eq!(store.hold_of(s).await.unwrap(), Some(new.clone()));
            assert!(store.hold_over(&new).await.unwrap());
            assert_eq!(store.hold_of(s).await.unwrap(), None);
        })
        .await;
    }

    #[test]
    fn what_ends_a_hold_is_read_as_said() {
        assert_eq!(Until::of(" "), None);
        assert_eq!(Until::of("person_answers"), Some(Until::PersonAnswers));
        assert_eq!(
            Until::of("directive_withdrawn"),
            Some(Until::DirectiveWithdrawn)
        );
        assert_eq!(
            Until::of(" CI green "),
            Some(Until::Condition("CI green".into()))
        );
        assert!(Until::read("later", None).is_err());
        assert!(Until::read("condition", None).is_err());
    }
}
