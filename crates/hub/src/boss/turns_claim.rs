//! The claim on a conversation's turns ([`TurnsClaim`]), which keeps out
//! this hub's own work as well as other replicas'.

use std::sync::Arc;

use eyre::Result;
use uuid::Uuid;
use workforce_common::session::SessionStore;

use super::conversation::claim_key;
use super::Bosses;
use crate::coding_session_tool::InFlightGuard;
use crate::session_turn_claim::SessionTurnClaim;

/// A conversation's turns, held: no round of it runs, here or on another
/// replica. The fleet's claim is this hub's to take again, so a guard of the
/// hub's own goes with it.
pub(crate) struct TurnsClaim {
    /// Let go of first, so it is never still held as another here takes it.
    fleet: SessionTurnClaim,
    _here: InFlightGuard,
}

impl TurnsClaim {
    /// The turns of `conversation`, one of `bosses`', among `sessions`;
    /// `None` while anything holds them.
    pub(crate) fn take(
        bosses: &Bosses,
        sessions: &Arc<dyn SessionStore>,
        conversation: Uuid,
    ) -> Result<Option<Self>> {
        Self::of_key(bosses, sessions, claim_key(conversation))
    }

    /// The telling of the person's words left in the family of `main`: one
    /// hub's at a time.
    pub(crate) fn to_tell(
        bosses: &Bosses,
        sessions: &Arc<dyn SessionStore>,
        main: Uuid,
    ) -> Result<Option<Self>> {
        Self::of_key(bosses, sessions, format!("boss-left:{main}"))
    }

    fn of_key(
        bosses: &Bosses,
        sessions: &Arc<dyn SessionStore>,
        key: String,
    ) -> Result<Option<Self>> {
        let Some(here) = InFlightGuard::claim(&bosses.here, key.clone()) else {
            return Ok(None);
        };
        let fleet = SessionTurnClaim::try_acquire(sessions, &key)?;
        Ok(fleet.map(|fleet| Self { fleet, _here: here }))
    }

    /// Lets go of them, and waits for the fleet to know.
    pub(crate) async fn release(self) {
        self.fleet.release().await;
    }
}
