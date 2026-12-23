//! Expiry sweeper + boot reconciliation for routed approvals.
//!
//! Every `interval`, claims each lapsed-and-still-pending row as
//! `expired` (first-wins, so it never races a live button click),
//! rewrites its DMs + notice, and launches the expire resume directive;
//! and posts again each batch's Desk card left unposted.
//! On boot it additionally rewrites any already-resolved rows whose DMs
//! may still show buttons (restart reconciliation). Live pending rows
//! need no action — the button handler is fully DB-backed.

use std::sync::Arc;
use std::time::Duration;

use super::resume::{launch_resume, resume_service};
use super::slack::rewrite_all_targets;
use super::store::{ApprovalOutcome, Kept, PendingApproval, PendingApprovalStore};
use crate::agent_registry::AgentRegistry;

const RECONCILE_LIMIT: usize = 256;

/// Spawn the sweeper loop. Runs the boot reconciliation once, then ticks
/// every `interval`. Resolves the requesting agent's service per row.
pub fn spawn(
    registry: Arc<AgentRegistry>,
    store: Arc<dyn PendingApprovalStore>,
    interval: Duration,
) {
    tokio::spawn(async move {
        reconcile_on_boot(&registry, &store).await;
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            sweep_once(&registry, &store).await;
            super::remind::remind_once(&registry, &store).await;
            super::card::repost(&registry, &store, chrono::Utc::now()).await;
        }
    });
}

/// Claim and finalise every lapsed pending row.
pub(crate) async fn sweep_once(
    registry: &Arc<AgentRegistry>,
    store: &Arc<dyn PendingApprovalStore>,
) {
    let now = chrono::Utc::now();
    let due = match store.due_for_expiry(now) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "approval sweeper: due_for_expiry failed");
            return;
        }
    };
    for row in due {
        // First-wins: only the caller that flips pending→expired finalises.
        match store.claim(&row.request_id, ApprovalOutcome::Expired, "") {
            Ok(true) => {
                super::resolved(store.as_ref(), &row.request_id);
                finalise_expired(registry, store, &row).await
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %e, request = %row.request_id, "approval sweeper: claim failed")
            }
        }
    }
}

/// An ask of an agent that acts on its own, declined on silence, is
/// offered again to be done now; an offer again that lapses resumes
/// nothing.
async fn finalise_expired(
    registry: &Arc<AgentRegistry>,
    store: &Arc<dyn PendingApprovalStore>,
    row: &PendingApproval,
) {
    let kept = store.kept(&row.request_id).unwrap_or_else(|e| {
        tracing::warn!(error = %e, request = %row.request_id, "approval sweeper: reading how it is kept failed");
        None
    });
    // Any service shares the surface/identity registries used by the
    // rewrite; resolve the requesting agent so resume runs on the right one.
    if let Some(svc) = resume_service(registry, row) {
        if row.tool_name == crate::boss_links::asks::TOOL {
            crate::boss_links::asks::rewrite_expired(&svc, store, row).await;
            return;
        }
        if row.tool_name == super::grant::TOOL {
            super::grant::settled(&svc, row, None).await;
            return;
        }
        rewrite_all_targets(&svc, store, row, ApprovalOutcome::Expired, "").await;
        if kept == Some(Kept::Reminded) {
            if let Err(e) = super::remind::offer_again(&svc, store, row).await {
                tracing::warn!(error = %e, request = %row.request_id, "approval sweeper: offering a declined ask again failed");
            }
        }
    }
    launch_resume(registry, row, ApprovalOutcome::Expired, "the request").await;
}

/// On boot, rewrite DMs for rows resolved before the restart whose
/// messages may still carry live buttons. Idempotent — re-running a
/// rewrite over already-clean DMs is harmless.
async fn reconcile_on_boot(registry: &Arc<AgentRegistry>, store: &Arc<dyn PendingApprovalStore>) {
    let resolved = match store.recently_resolved(RECONCILE_LIMIT) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "approval sweeper: boot reconciliation read failed");
            return;
        }
    };
    for row in resolved {
        let Some(svc) = resume_service(registry, &row) else {
            continue;
        };
        let outcome =
            ApprovalOutcome::from_str_lossy(&row.status).unwrap_or(ApprovalOutcome::Denied);
        let resolver = row.resolved_by.clone().unwrap_or_default();
        rewrite_all_targets(&svc, store, &row, outcome, &resolver).await;
    }
}
