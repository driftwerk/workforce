//! A close the person asked their boss for happens (DW-868). What holds
//! the boss's own closes back ([`CrewHub::close_held`]: a turn just ended,
//! a question to the person still open, a hold on their directive, a
//! ticket or pull request still open) is the closer's judgement standing
//! in for the person's; once they ask, it doesn't apply:
//!
//! - **At rest**, it closes now: its review is settled, its hold ended and
//!   what it waits on the person for closed with it
//!   ([`CrewHub::clear_for_close`]). Work in its folder keeps it among the
//!   closed sessions instead of removed; nothing is lost.
//! - **Mid-turn**, it closes as soon as that turn ends, never in the middle
//!   of a tool call: kept in Postgres (`session_close_asked`), taken once
//!   by whichever hub sees the turn end, so the boss never asks again. The
//!   person typing into it after asking takes it back.
//! - **Only real limits stay**: a session in the person's own terminal,
//!   and one its boss neither started nor was handed.

use std::collections::HashSet;
use std::sync::Arc;

use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_desk::crew::By;
use workforce_desk::model::{DeskEvent, Origin, SessionState, SessionView};
use workforce_desk::open_item::ClosedBy;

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

/// Whether `v` is one a cleanup with no names closes: in Desk, its turn
/// over and asking nothing.
fn finished(v: &SessionView) -> bool {
    v.origin == Origin::Desk
        && v.terminal_id.is_none()
        && v.asked.is_none()
        && v.pending.is_none()
        && !v.state.busy()
        && !matches!(v.state, SessionState::Asking | SessionState::Closed)
}

/// Closes what waits for its turn to end, as each turn ends, and looks
/// again every crew minute for what another hub kept or an event missed.
pub(super) async fn close_asked_loop(crew: Arc<CrewHub>, cancel: CancellationToken) {
    let mut events = crew.desk.events();
    let mut every = tokio::time::interval(crew.timing.minute);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let sessions: Vec<Uuid> = tokio::select! {
            () = cancel.cancelled() => return,
            received = events.recv() => match received {
                Ok(DeskEvent::Session { session })
                    if !mid_turn(session.state) && crew.close_waits(session.id) =>
                {
                    vec![session.id]
                }
                Ok(DeskEvent::Removed { id }) if crew.close_waits(id) => vec![id],
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => crew.closes_waiting().await,
                Err(RecvError::Closed) => return,
            },
            _ = every.tick() => crew.closes_waiting().await,
        };
        for id in sessions {
            crew.close_when_turn_ended(id).await;
        }
    }
}

impl CrewHub {
    /// Clears what would hold `v` open, for a close the person asked
    /// `boss` for: its review settled, its hold ended, and what it waits on
    /// the person for closed with it.
    pub(super) async fn clear_for_close(&self, v: &SessionView, boss: &str) {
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
        let items = match store.items_not_closed(Some(boss)).await {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!(session = %v.id, error = %format!("{e:#}"), "what a closed session waited on the person for couldn't be read");
                return;
            }
        };
        let theirs = items
            .iter()
            .filter(|i| i.session == Some(v.id) && !persons_own(&i.dedupe_key));
        for i in theirs {
            if let Err(e) = store.item_close(i.id, ClosedBy::Boss, CLOSED_WITH_IT).await {
                tracing::warn!(session = %v.id, item = %i.id, error = %format!("{e:#}"), "what a closed session waited on the person for wasn't closed");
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

    /// The sessions a close the person asked for waits on, read again.
    async fn closes_waiting(&self) -> Vec<Uuid> {
        match self.desk.store().close_asked_all().await {
            Ok(all) => {
                let ids: Vec<Uuid> = all.iter().map(|a| a.session).collect();
                self.closing.lock().asked = ids.iter().copied().collect::<HashSet<_>>();
                ids
            }
            Err(e) => {
                tracing::info!(error = %format!("{e:#}"), "the closes waiting on a turn couldn't be read");
                Vec::new()
            }
        }
    }

    /// Closes `session` as the person asked, once its turn has ended:
    /// taken once, whichever hub gets it; dropped when the session is gone
    /// or closed, or the person typed into it since asking.
    async fn close_when_turn_ended(&self, session: Uuid) {
        let view = self.desk.view(session).ok();
        if view.as_ref().is_some_and(|v| mid_turn(v.state)) {
            return;
        }
        let taken = self.desk.store().close_asked_take(session).await;
        self.closing.lock().asked.remove(&session);
        let asked = match taken {
            Ok(Some(asked)) => asked,
            Ok(None) => return,
            Err(e) => {
                tracing::info!(%session, error = %format!("{e:#}"), "a close waiting on a turn couldn't be taken");
                return;
            }
        };
        let Some(v) = view.filter(|v| v.state != SessionState::Closed) else {
            return;
        };
        if self
            .desk
            .person_input_at(session)
            .is_some_and(|at| at > asked.asked_at)
        {
            tracing::info!(%session, boss = %asked.boss, "the person typed into a session after asking it closed; it stays open");
            return;
        }
        let Some((service, _)) = self.overseer_named(&asked.boss) else {
            tracing::info!(%session, boss = %asked.boss, "no boss runs a session asked closed; it stays open");
            return;
        };
        let by = By::manager(&asked.boss, &name_of(&service), &asked.why);
        let order = Order {
            person_asked: true,
            ..Order::default()
        };
        match self
            .perform_with(&Action::Close { session }, by, &order)
            .await
        {
            Ok(done) => {
                tracing::info!(%session, boss = %asked.boss, %done, "a session the person asked closed closed once its turn ended")
            }
            Err(refused) => {
                tracing::info!(session = %v.id, boss = %asked.boss, %refused, "a session the person asked closed couldn't be closed once its turn ended")
            }
        }
    }

    /// The sessions `boss` may close that have finished their turn: what a
    /// cleanup the person asked for with no names closes.
    pub(crate) fn finished_sessions(&self, boss: &str) -> Vec<Uuid> {
        self.desk
            .list()
            .into_iter()
            .filter(finished)
            .filter(|v| {
                self.desk
                    .charge_of(v.id)
                    .is_some_and(|c| c.boss == boss && c.closable_by_boss())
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
