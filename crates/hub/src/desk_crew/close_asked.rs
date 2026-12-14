//! A close the person asked their boss for happens (DW-868). What holds
//! the boss's own closes back ([`CrewHub::close_held`]: a turn just ended,
//! a question to the person still open, a hold on their directive, a
//! ticket or pull request still open) and whose the session is (one it
//! took on, or never ran) are the closer's judgement standing in for the
//! person's; once they ask, neither applies:
//!
//! - **At rest**, it closes now: its review is settled, its hold ended,
//!   and what it waits on the person for closed with it, and any card to
//!   close it withdrawn ([`CrewHub::clear_for_close`]). Work in its folder
//!   keeps it among the closed sessions instead of removed; nothing is
//!   lost.
//! - **Mid-turn**, it closes as soon as that turn ends, never in the middle
//!   of a tool call: kept in Postgres (`session_close_asked`), taken once
//!   by whichever hub sees the turn end, so the boss never asks again. The
//!   person typing into it after asking takes it back.
//! - **Only real limits stay** ([`kept_open`]): a session in the person's
//!   own Desk terminal, or running in another terminal, where closing it
//!   would cut off what they are typing into.

use std::collections::HashSet;
use std::sync::Arc;

use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_desk::close_asked_store::CloseAsked;
use workforce_desk::crew::By;
use workforce_desk::model::{DeskEvent, Origin, SessionState, SessionView};
use workforce_desk::open_item::{ClosedBy, OpenKind};

use super::actions::Action;
use super::assignments::Order;
use super::items::persons_own;
use super::{name_of, CrewHub};

/// Why what a session waited on the person for closes with it.
const CLOSED_WITH_IT: &str = "Its session was closed, as the person asked.";

/// In the middle of a turn: closed only once it ends.
pub(super) fn mid_turn(state: SessionState) -> bool {
    matches!(state, SessionState::Starting | SessionState::Working)
}

/// Why `v` stays open even though the person asked it closed: closing it
/// would cut off the terminal they may be typing into.
pub(super) fn kept_open(v: &SessionView) -> Option<&'static str> {
    if v.terminal_id.is_some() {
        return Some("Not closed: it runs in the person's own Desk terminal, and closing it would close the shell they may be typing into. Tell them it stays open there.");
    }
    (v.origin == Origin::External && v.state.is_running()).then_some(
        "Not closed: it is running in another terminal, outside Desk, and closing it would cut off what the person may be typing there. Tell them it stays open there.",
    )
}

/// Whether `v` is one a cleanup with no names closes: in Desk, its turn
/// over and asking nothing of its own.
fn finished(v: &SessionView) -> bool {
    v.origin == Origin::Desk
        && v.terminal_id.is_none()
        && v.asked.is_none()
        && v.pending.is_none()
        && !v.state.busy()
        && !matches!(v.state, SessionState::Asking | SessionState::Closed)
}

/// Closes what waits for its turn to end, as each turn ends, and looks
/// again every crew minute for what another hub kept or an event missed:
/// once Desk knows whose sessions are whose.
pub(super) async fn close_asked_loop(crew: Arc<CrewHub>, cancel: CancellationToken) {
    while !crew.desk.charges_loaded() {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
        }
    }
    let mut events = crew.desk.events();
    let mut every = tokio::time::interval(crew.timing.minute);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let only = tokio::select! {
            () = cancel.cancelled() => return,
            received = events.recv() => match received {
                Ok(DeskEvent::Session { session })
                    if !mid_turn(session.state) && crew.close_waits(session.id) =>
                {
                    Some(session.id)
                }
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => return,
            },
            _ = every.tick() => None,
        };
        let waiting = crew.closes_waiting().await;
        for asked in waiting
            .into_iter()
            .filter(|a| only.is_none_or(|id| a.session == id))
        {
            crew.close_when_turn_ended(asked).await;
        }
    }
}

impl CrewHub {
    /// Clears what would hold `v` open, for a close the person asked for:
    /// its review settled, its hold ended, what it waits on the person for
    /// closed with it, and any card to close it withdrawn.
    pub(super) async fn clear_for_close(&self, v: &SessionView) {
        let unsettled = matches!(
            self.started_for(v.id).await,
            Ok(Some(ref of)) if of.review().is_some_and(|l| !l.settled)
        );
        if unsettled {
            self.settle_review(v.id).await;
        }
        let store = self.desk.store();
        if let Err(e) = store.hold_end(v.id).await {
            tracing::warn!(session = %v.id, error = %format!("{e:#}"), "a closed session's hold wasn't ended");
        }
        if let Err(e) = store
            .suggestions_of_session_dismiss(super::closing::TOOL, v.id)
            .await
        {
            tracing::warn!(session = %v.id, error = %format!("{e:#}"), "a card to close a closed session wasn't withdrawn");
        }
        match store.items_not_closed(None).await {
            Ok(items) => {
                let waiting = items.iter().filter(|i| {
                    i.session == Some(v.id)
                        && matches!(i.kind, OpenKind::Ask | OpenKind::Confirm | OpenKind::Todo)
                        && !persons_own(&i.dedupe_key)
                });
                for i in waiting {
                    if let Err(e) = store.item_close(i.id, ClosedBy::Boss, CLOSED_WITH_IT).await {
                        tracing::warn!(session = %v.id, item = %i.id, error = %format!("{e:#}"), "what a closed session waited on the person for wasn't closed");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(session = %v.id, error = %format!("{e:#}"), "what a closed session waited on the person for couldn't be read");
            }
        }
        self.show_asks().await;
    }

    /// Keeps the close the person asked `by` for of `v`, in the middle of
    /// a turn, for when that turn ends: what the boss is told.
    pub(super) async fn close_after_turn(
        &self,
        v: &SessionView,
        by: &By,
    ) -> Result<String, String> {
        let why = by.reason.as_deref().unwrap_or("The person asked.");
        self.desk
            .store()
            .close_asked_put(v.id, &by.party.id, why)
            .await
            .map_err(|e| {
                tracing::warn!(session = %v.id, error = %format!("{e:#}"), "a close for after a turn wasn't kept");
                "Not done: the close couldn't be kept for when its turn ends; try again in a moment."
                    .to_string()
            })?;
        self.closing.lock().asked.insert(v.id);
        Ok(format!(
            "{} is in the middle of a turn: it closes by itself as soon as that turn ends. Nothing more to do; don't close it again.",
            v.label()
        ))
    }

    /// Whether a close the person asked for waits on `session`'s turn, as
    /// this hub last read them.
    fn close_waits(&self, session: Uuid) -> bool {
        self.closing.lock().asked.contains(&session)
    }

    /// The closes the person asked for that wait on a turn, read again.
    async fn closes_waiting(&self) -> Vec<CloseAsked> {
        match self.desk.store().close_asked_all().await {
            Ok(all) => {
                self.closing.lock().asked = all.iter().map(|a| a.session).collect::<HashSet<_>>();
                all
            }
            Err(e) => {
                tracing::info!(error = %format!("{e:#}"), "the closes waiting on a turn couldn't be read");
                Vec::new()
            }
        }
    }

    /// Closes `asked`'s session as the person asked, once its turn has
    /// ended: left for later while this hub doesn't know the session or
    /// its boss, then taken once, whichever hub gets it; dropped when it is
    /// closed already or the person typed into it since asking. A close
    /// refused then is told to its boss, to tell the person.
    async fn close_when_turn_ended(&self, asked: CloseAsked) {
        let session = asked.session;
        let Ok(v) = self.desk.view(session) else {
            return;
        };
        if mid_turn(v.state) {
            return;
        }
        let Some((service, _)) = self.overseer_named(&asked.boss) else {
            return;
        };
        match self.desk.store().close_asked_take(session).await {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(e) => {
                tracing::info!(%session, error = %format!("{e:#}"), "a close waiting on a turn couldn't be taken");
                return;
            }
        }
        self.closing.lock().asked.remove(&session);
        if v.state == SessionState::Closed {
            return;
        }
        if self
            .desk
            .person_input_at(session)
            .is_some_and(|at| at > asked.asked_at)
        {
            tracing::info!(%session, boss = %asked.boss, "the person typed into a session after asking it closed; it stays open");
            return;
        }
        let by = By::manager(&asked.boss, &name_of(&service), &asked.why);
        let close = Action::Close {
            session,
            asked: true,
        };
        match self.perform_with(&close, by, &Order::default()).await {
            Ok(done) => {
                tracing::info!(%session, boss = %asked.boss, %done, "a session the person asked closed closed once its turn ended");
            }
            Err(refused) => {
                tracing::info!(%session, boss = %asked.boss, %refused, "a session the person asked closed couldn't be closed once its turn ended");
                self.wake_on(
                    &asked.boss,
                    session,
                    format!(
                        "{} didn't close once its turn ended, as the person asked: {refused} Tell the person in plain words.",
                        v.label()
                    ),
                    format!("close-asked:{session}"),
                    "a close the person asked for",
                );
            }
        }
    }

    /// The sessions `boss` has that have finished their turn: what a
    /// cleanup the person asked for with no names closes.
    pub(crate) fn finished_sessions(&self, boss: &str) -> Vec<Uuid> {
        self.desk
            .list()
            .into_iter()
            .filter(finished)
            .filter(|v| {
                self.desk
                    .charge_of(v.id)
                    .is_some_and(|c| c.boss == boss && c.kept_by_boss())
            })
            .map(|v| v.id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_turn_under_way_holds_a_close_the_person_asked_for() {
        assert!(mid_turn(SessionState::Starting));
        assert!(mid_turn(SessionState::Working));
        for at_rest in [
            SessionState::Blocked,
            SessionState::Asking,
            SessionState::Done,
            SessionState::Idle,
            SessionState::Interrupted,
            SessionState::Stopped,
        ] {
            assert!(!mid_turn(at_rest), "{at_rest:?}");
        }
    }
}
