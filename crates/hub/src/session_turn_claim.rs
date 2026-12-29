//! Fleet-wide per-session turn claim.
//!
//! Wraps [`SessionStore::try_claim_turn`] in an RAII guard so every ingress
//! path (Slack, gateway, Teams, NATS chat worker) that funnels through
//! `AgentService::process_message{,_with_progress}` holds exactly one live
//! turn per session across all hub instances. On the single-process stores the
//! underlying claim always grants, so this is free outside Postgres.

use std::sync::Arc;
use std::time::Duration;

use eyre::Result;
use tracing::warn;
use workforce_common::session::SessionStore;

/// How long a claim stays valid without renewal. Generous enough for a long
/// coding turn between renewals; short enough that a crashed holder's session
/// becomes claimable within minutes.
const TURN_CLAIM_TTL_SECS: u64 = 900;

/// How long a caller waits on a claim's release: a release a busy pool or a
/// lost connection held up goes on after its caller moved on, so a turn's
/// end is held up no longer than a write is.
const RELEASE_AWAITED: Duration = Duration::from_secs(30);

/// How long a claim's release is tried while it fails for a moment's reason
/// (a busy pool, a lost connection, a restart): given up, the claim holds
/// the session from every replica until its TTL, so it is tried for most
/// of that. The first wait between tries; each later one doubles, up to
/// [`RELEASE_WAIT_MOST`].
const RELEASE_FOR: Duration = Duration::from_secs(10 * 60);
const RELEASE_FIRST: Duration = Duration::from_secs(1);
const RELEASE_WAIT_MOST: Duration = Duration::from_secs(15);

use crate::hub_core::live_turns::TURN_STILL_RUNNING;

/// Refusal because another hub instance holds a live claim for the session.
/// Carries what the store knows about the holder so callers can render an
/// honest wait ("frees within ~Ns") or defer instead of failing.
#[derive(Debug, Clone)]
pub(crate) struct TurnClaimHeld {
    pub holder: Option<String>,
    pub expires_in_secs: Option<u64>,
}

impl std::fmt::Display for TurnClaimHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(TURN_STILL_RUNNING)?;
        if let Some(secs) = self.expires_in_secs {
            write!(f, " (frees within ~{secs}s)")?;
        }
        Ok(())
    }
}

impl std::error::Error for TurnClaimHeld {}

/// Whether `error` is another turn holding the session: live on this
/// instance, or claimed elsewhere in the fleet.
pub(crate) fn held(error: &eyre::Report) -> bool {
    error
        .chain()
        .any(|c| c.is::<crate::hub_core::live_turns::TurnBusy>() || c.is::<TurnClaimHeld>())
}

/// RAII holder of a session's fleet-wide turn claim. Renews in the background
/// (at TTL/3) for turns that outlive the TTL and releases on drop — covering
/// early returns, errors, and panics alike. A release with a superseded claim
/// id is a no-op at the store, so dropping late can never evict a successor.
pub(crate) struct SessionTurnClaim {
    sessions: Arc<dyn SessionStore>,
    session_id: String,
    claim_id: String,
    renewer: tokio::task::JoinHandle<()>,
    /// Whether it was released already, so its drop leaves it be.
    released: std::sync::atomic::AtomicBool,
}

impl SessionTurnClaim {
    /// Try to take the claim for `session_id`. `Ok(None)` means another hub
    /// instance holds a live claim — the caller must not run the turn.
    pub(crate) fn try_acquire(
        sessions: &Arc<dyn SessionStore>,
        session_id: &str,
    ) -> Result<Option<Self>> {
        // A draining process must not take new claims: the shutdown's bulk
        // release has to be the last word, and a turn started now could not
        // finish anyway.
        if crate::shutdown::in_progress() {
            eyre::bail!("hub is shutting down — turn not started");
        }
        let claim_id = uuid::Uuid::new_v4().to_string();
        if !sessions.try_claim_turn(session_id, &claim_id, TURN_CLAIM_TTL_SECS)? {
            return Ok(None);
        }
        Ok(Some(Self::spawn_renewer(sessions, session_id, claim_id)))
    }

    /// [`Self::try_acquire`], but refusal becomes a typed [`TurnClaimHeld`]
    /// error enriched with the holder read back from the store.
    pub(crate) fn acquire_or_held(
        sessions: &Arc<dyn SessionStore>,
        session_id: &str,
    ) -> Result<Self> {
        Self::try_acquire(sessions, session_id)?.ok_or_else(|| {
            let (holder, expires_in_secs) = sessions
                .turn_claim_holder(session_id)
                .ok()
                .flatten()
                .map(|(h, s)| (Some(h), Some(s)))
                .unwrap_or((None, None));
            eyre::Report::new(TurnClaimHeld {
                holder,
                expires_in_secs,
            })
        })
    }

    pub(crate) fn claim_id(&self) -> &str {
        &self.claim_id
    }

    /// Release the claim now and wait for the store to confirm, for a caller
    /// whose next step must not find the row (a stop the user is about to
    /// follow with a new message). The guard's own release on drop is then a
    /// no-op.
    pub(crate) async fn release(&self) {
        self.renewer.abort();
        if !self
            .released
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            release_claim(&self.sessions, &self.session_id, &self.claim_id).await;
        }
    }

    /// [`Self::release`] from blocking code off a runtime's workers: the
    /// claim let go, and the store waited on, now; tried once with no
    /// runtime.
    pub(crate) fn release_blocking(self) {
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime.block_on(self.release()),
            Err(_) => {
                self.renewer.abort();
                self.released
                    .store(true, std::sync::atomic::Ordering::Release);
                release_blocking(self.sessions.as_ref(), &self.session_id, &self.claim_id);
            }
        }
    }

    /// Fail a turn still in setup once `cancel` is set, releasing the claim
    /// first so the user's next message is not refused on its account.
    pub(crate) async fn unless_cancelled(
        &self,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            self.release().await;
            eyre::bail!("turn cancelled during setup");
        }
        Ok(())
    }

    fn spawn_renewer(sessions: &Arc<dyn SessionStore>, session_id: &str, claim_id: String) -> Self {
        let renewer = {
            let sessions = Arc::clone(sessions);
            let session_id = session_id.to_string();
            let claim_id = claim_id.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(TURN_CLAIM_TTL_SECS / 3));
                tick.tick().await;
                loop {
                    tick.tick().await;
                    // After the shutdown bulk release every renewal would
                    // only report the claim gone; the claim's remaining TTL
                    // outlives any drain window.
                    if crate::shutdown::in_progress() {
                        break;
                    }
                    let (s, sid, cid) =
                        (Arc::clone(&sessions), session_id.clone(), claim_id.clone());
                    match tokio::task::spawn_blocking(move || {
                        s.renew_turn_claim(&sid, &cid, TURN_CLAIM_TTL_SECS)
                    })
                    .await
                    {
                        Ok(Ok(true)) => {}
                        Ok(Ok(false)) => {
                            // Superseded by a newer turn's claim, or stolen after
                            // this process stalled past the TTL. The session
                            // save CAS still protects the transcript.
                            warn!(
                                session_id = %session_id,
                                "Session turn claim was superseded — a duplicate turn may be running elsewhere"
                            );
                            break;
                        }
                        Ok(Err(e)) => {
                            warn!(error = %e, session_id = %session_id, "Renewing session turn claim failed");
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            sessions: Arc::clone(sessions),
            session_id: session_id.to_string(),
            claim_id,
            renewer,
            released: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl Drop for SessionTurnClaim {
    fn drop(&mut self) {
        self.renewer.abort();
        if *self.released.get_mut() {
            return;
        }
        let sessions = Arc::clone(&self.sessions);
        let session_id = std::mem::take(&mut self.session_id);
        let claim_id = std::mem::take(&mut self.claim_id);
        // Drop can run on a runtime worker; the store call blocks, so it is
        // tried from the blocking pool when there is a runtime, once here
        // when there is none.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(released(sessions, session_id, claim_id));
            }
            Err(_) => release_blocking(sessions.as_ref(), &session_id, &claim_id),
        }
    }
}

fn release_blocking(sessions: &dyn SessionStore, session_id: &str, claim_id: &str) {
    if let Err(e) = sessions.release_turn_claim(session_id, claim_id) {
        warn!(error = %e, session_id = %session_id, "Releasing session turn claim failed");
    }
}

/// Release `claim_id` on `session_id` and wait for the store, for
/// [`RELEASE_AWAITED`] at most: a release still being tried then lands after
/// the caller moves on. A superseded or already-released id is a no-op, so
/// this is safe beside the guard's own release on drop.
pub(crate) async fn release_claim(
    sessions: &Arc<dyn SessionStore>,
    session_id: &str,
    claim_id: &str,
) {
    let releasing = tokio::spawn(released(
        Arc::clone(sessions),
        session_id.to_string(),
        claim_id.to_string(),
    ));
    match tokio::time::timeout(RELEASE_AWAITED, releasing).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!(error = %e, "Releasing session turn claim did not complete"),
        Err(_) => warn!(
            session_id = %session_id,
            "Releasing session turn claim goes on after its turn moved on"
        ),
    }
}

/// Releases `claim_id` on `session_id`, tried again while it fails in a way
/// that may pass; once the process begins shutting down, tried no more after
/// a failure, the drain's release of every claim the process holds having
/// the last word.
async fn released(sessions: Arc<dyn SessionStore>, session_id: String, claim_id: String) {
    let release = {
        let session_id = session_id.clone();
        move || sessions.release_turn_claim(&session_id, &claim_id)
    };
    match tried(
        release,
        RELEASE_FOR,
        RELEASE_FIRST,
        crate::shutdown::begun(),
    )
    .await
    {
        Tried::Done => {}
        Tried::Failed(e) => {
            warn!(error = %format!("{e:#}"), session_id = %session_id, "Releasing session turn claim failed");
        }
        Tried::Stopped => {
            tracing::info!(session_id = %session_id, "Releasing session turn claim is left to the shutdown's release of every claim");
        }
    }
}

/// How a write tried again while it failed for a moment's reason ended.
enum Tried {
    Done,
    /// It failed in a way that won't pass, or still failed once its time
    /// was spent, or its try came apart.
    Failed(eyre::Report),
    /// `stop` came, or the runtime went, before it landed.
    Stopped,
}

/// Tries `write` from the blocking pool until it lands, fails in a way that
/// won't pass, `budget` is spent waiting `first` and then twice as long each
/// time, or `stop` comes: always once, and none again once it has.
async fn tried(
    write: impl Fn() -> Result<()> + Clone + Send + 'static,
    budget: Duration,
    first: Duration,
    stop: impl std::future::Future<Output = ()>,
) -> Tried {
    let until = tokio::time::Instant::now() + budget;
    let mut wait = first;
    tokio::pin!(stop);
    loop {
        let error = match tokio::task::spawn_blocking(write.clone()).await {
            Ok(Ok(())) => return Tried::Done,
            Ok(Err(e)) => e,
            Err(e) if e.is_cancelled() => return Tried::Stopped,
            Err(e) => return Tried::Failed(e.into()),
        };
        if !workforce_postgres::passes(&error) || tokio::time::Instant::now() + wait > until {
            return Tried::Failed(error);
        }
        warn!(error = %format!("{error:#}"), retry_in = ?wait, "Releasing session turn claim failed for a moment's reason; trying again");
        tokio::select! {
            biased;
            () = &mut stop => return Tried::Stopped,
            () = tokio::time::sleep(wait) => {}
        }
        wait = (wait * 2).min(RELEASE_WAIT_MOST);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use workforce_postgres::PostgresError;

    use super::*;

    const BUDGET: Duration = Duration::from_secs(2);
    const FIRST: Duration = Duration::from_millis(10);

    /// The tries of a write that fails as `fails` says its `n`th try does.
    fn counted(
        fails: fn(u32) -> Option<PostgresError>,
    ) -> (
        Arc<AtomicU32>,
        impl Fn() -> Result<()> + Clone + Send + 'static,
    ) {
        let tries = Arc::new(AtomicU32::new(0));
        let counting = Arc::clone(&tries);
        let write = move || match fails(counting.fetch_add(1, Ordering::SeqCst)) {
            Some(e) => Err(e.into()),
            None => Ok(()),
        };
        (tries, write)
    }

    /// DW-1302: a release is tried again through a busy pool, a lost
    /// connection and a restart, and given up at once on what won't pass.
    #[tokio::test]
    async fn a_release_is_tried_again_through_what_passes_only() {
        let (tries, write) = counted(|n| match n {
            0 => Some(PostgresError::Starved("no slot".into())),
            1 => Some(PostgresError::Connection("reset".into())),
            2 => Some(PostgresError::Interrupted("shutting down".into())),
            _ => None,
        });
        let landed = tried(write, BUDGET, FIRST, std::future::pending()).await;
        assert!(matches!(landed, Tried::Done));
        assert_eq!(tries.load(Ordering::SeqCst), 4);

        let (tries, write) = counted(|_| Some(PostgresError::Pool("closed".into())));
        let refused = tried(write, BUDGET, FIRST, std::future::pending()).await;
        assert!(matches!(refused, Tried::Failed(_)));
        assert_eq!(tries.load(Ordering::SeqCst), 1);
    }

    /// DW-1302: a shutdown ends a release being tried again, cleanly, and
    /// one asked once it has is still tried, once.
    #[tokio::test]
    async fn a_shutdown_ends_a_release_being_tried_again() {
        let stop = tokio_util::sync::CancellationToken::new();
        let (tries, write) = counted(|_| Some(PostgresError::Starved("no slot".into())));
        let releasing = tokio::spawn({
            let stop = stop.clone();
            async move { tried(write, BUDGET, FIRST, stop.cancelled_owned()).await }
        });
        tokio::time::sleep(FIRST * 5).await;
        stop.cancel();
        let ended = tokio::time::timeout(BUDGET, releasing)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ended, Tried::Stopped));
        assert!(tries.load(Ordering::SeqCst) >= 1);

        let (tries, write) = counted(|_| None);
        let landed = tried(write, BUDGET, FIRST, std::future::ready(())).await;
        assert!(matches!(landed, Tried::Done));
        assert_eq!(tries.load(Ordering::SeqCst), 1);

        let (tries, write) = counted(|_| Some(PostgresError::Starved("no slot".into())));
        let stopped = tried(write, BUDGET, FIRST, std::future::ready(())).await;
        assert!(matches!(stopped, Tried::Stopped));
        assert_eq!(tries.load(Ordering::SeqCst), 1);
    }
}
