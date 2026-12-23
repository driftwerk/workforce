//! Approval routing & designated approvers (hub orchestration).
//!
//! Once the policy + cascade layers settle a tool call on
//! `RequireApproval`, [`router::HubApprovalRouter`] decides *who* is
//! asked and *how*. Routed approvals are persisted in
//! [`store::PendingApprovalStore`], delivered as Slack DMs ([`slack`]) or
//! on a card in the Desk conversation a run was made in, one card a batch
//! ([`card`]), resolved first-wins ([`decide`]), and the approved actions
//! are re-executed deterministically by a fresh turn ([`resume`]). A background
//! [`sweeper`] expires lapsed requests. A person may trust an agent with an
//! undoable action for the rest of their day ([`trust`]). A person's grant
//! of a skill's tools is asked the same way ([`grant`]), and one letting a
//! skill of theirs read their bank is allowed only on its card ([`bank`]).

pub(crate) mod bank;
pub(crate) mod card;
pub mod decide;
pub mod grant;
pub mod grant_tool;
pub(crate) mod place;
pub(crate) mod remind;
pub mod resume;
pub mod router;
pub mod slack;
pub mod store;
pub mod sweeper;
pub mod trust;

pub use router::HubApprovalRouter;
pub use store::{
    ApprovalOutcome, PendingApproval, PendingApprovalStore, SqlitePendingApprovalStore, Target,
};

#[cfg(feature = "postgres")]
pub use store::PostgresPendingApprovalStore;

/// Whether deciding `row` carries on the run that asked it: not a linked
/// engine's ask, nor a person's grant of a skill's tools, which nothing
/// here ran and whose decision is all there is to it.
pub(crate) fn resumes(row: &PendingApproval) -> bool {
    ![crate::boss_links::asks::TOOL, grant::TOOL].contains(&row.tool_name.as_str())
}

/// What needs each of `approvers` changed: a request now asks them, or one
/// that did is resolved. Their Desk floors are told, and their Needs you
/// lists synced.
pub(crate) fn approvers_changed<'a>(approvers: impl IntoIterator<Item = &'a str>) {
    #[cfg(feature = "postgres")]
    {
        approvers.into_iter().for_each(|approver| {
            crate::floor::signal::changed(
                workforce_common::channels::desk::DeskSignal::Floor,
                Some(approver),
            )
        });
        crate::desk_crew::approvals_moved();
    }
    #[cfg(not(feature = "postgres"))]
    let _ = approvers.into_iter();
}

/// `request_id` was resolved: its approvers are told.
pub(crate) fn resolved(store: &dyn PendingApprovalStore, request_id: &str) {
    match store.targets(request_id) {
        Ok(targets) => approvers_changed(targets.iter().map(|t| t.approver_id.as_str())),
        Err(e) => {
            tracing::warn!(error = %e, request = %request_id, "reading a resolved request's approvers")
        }
    }
}
