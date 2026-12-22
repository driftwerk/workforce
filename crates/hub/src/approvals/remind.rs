//! What an agent that acts on its own still asks can't be missed: its
//! person is told at once wherever they are (Desk's floor and their phone,
//! and a Slack DM with its buttons when the turn wasn't in Slack), then
//! reminded on the reminders' gaps (10 minutes, 30, then hourly), never in
//! their quiet hours, until it is answered or, unanswered, declined
//! ([`super::sweeper`]). Declined, it is offered again for a day: approved,
//! it is done then ("Do it now"); lapsed, nothing more is said.
//!
//! Each notice is counted on its row and claimed first-wins, so whichever
//! replica's sweeper reaches it first sends it, and only that one.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use workforce_agent::runner::PendingApprovalCore;
use workforce_common::channels::OutboundMessage;
use workforce_common::oversight::WAITING_REMIND_MINUTES;
use workforce_core::policy::PermissionPromptOptions;

use super::resume::resume_service;
use super::store::{Kept, PendingApproval, PendingApprovalStore};
use crate::agent_registry::AgentRegistry;
use crate::serve::AgentService;

/// Minutes after an ask is made that its `n`th notice is due: the first
/// at once, then each reminder after the one before by the reminders'
/// gaps, the last gap repeating.
pub(crate) fn due_after(n: u32) -> u64 {
    (0..n)
        .map(|i| {
            u64::from(WAITING_REMIND_MINUTES[(i as usize).min(WAITING_REMIND_MINUTES.len() - 1)])
        })
        .sum()
}

/// How many notices are due `waited` minutes after an ask was made.
fn due_count(waited: u64) -> u32 {
    (0..).take_while(|&n| due_after(n) <= waited).count() as u32
}

/// Send the notice now due of every ask kept reminded: one, however many
/// came due while the hub was down or its person's hours were quiet.
pub(crate) async fn remind_once(
    registry: &Arc<AgentRegistry>,
    store: &Arc<dyn PendingApprovalStore>,
) {
    let now = Utc::now();
    let kept = match store.reminded_pending(now) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "approval reminders: reading the asks kept reminded failed");
            return;
        }
    };
    for (row, had) in kept {
        let waited = now
            .signed_duration_since(row.created_at)
            .num_minutes()
            .max(0) as u64;
        let due = due_count(waited);
        if due <= had {
            continue;
        }
        let Some(svc) = resume_service(registry, &row) else {
            continue;
        };
        if had > 0 && quiet(&svc, now) {
            continue;
        }
        match store.claim_reminder(&row.request_id, had, due) {
            Ok(true) if had == 0 => first_notice(&svc, store, &row).await,
            Ok(true) => remind(&svc, store, &row, waited).await,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %e, request = %row.request_id, "approval reminders: claim failed")
            }
        }
    }
}

/// Whether it is the quiet hours of the person `svc`'s agent answers to,
/// as Desk's cadence for them says; with no Desk, never.
fn quiet(svc: &AgentService, now: DateTime<Utc>) -> bool {
    #[cfg(feature = "postgres")]
    {
        crate::desk_crew::for_service(svc).is_some_and(|crew| crew.needs_you_held(svc, now))
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = (svc, now);
        false
    }
}

/// The ask's card in a Slack DM to each approver it hasn't reached in
/// Slack: an ask made in Slack, or one a run without a conversation made,
/// already went there ([`super::slack`]). Desk's floor already shows it.
async fn first_notice(
    svc: &Arc<AgentService>,
    store: &Arc<dyn PendingApprovalStore>,
    row: &PendingApproval,
) {
    if row.session_key.starts_with("slack:") {
        return;
    }
    let Some(surface) = svc
        .surface_registry
        .read()
        .await
        .all_for("slack")
        .into_iter()
        .next()
    else {
        return;
    };
    let unreached: Vec<String> = match store.targets(&row.request_id) {
        Ok(targets) => targets
            .into_iter()
            .filter(|t| t.message_ts.is_none())
            .map(|t| t.approver_id)
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, request = %row.request_id, "approval reminders: reading the approvers failed");
            return;
        }
    };
    if unreached.is_empty() {
        return;
    }
    let detail =
        workforce_agent::runner::approval_detail(&svc.tools, &row.tool_name, &row.tool_input);
    super::slack::deliver_routed_approval(
        svc,
        &surface,
        store,
        &row.request_id,
        &row.agent_id,
        &row.tool_name,
        &detail,
        &row.reason,
        &PermissionPromptOptions::ask(false),
        &unreached,
        &row.requester_id,
        "",
        None,
    )
    .await;
}

/// Remind the ask's approvers: Desk's floor and their phone again, and a
/// line in the Slack DM its card went to.
async fn remind(
    svc: &Arc<AgentService>,
    store: &Arc<dyn PendingApprovalStore>,
    row: &PendingApproval,
    waited: u64,
) {
    let targets = match store.targets(&row.request_id) {
        Ok(targets) => targets,
        Err(e) => {
            tracing::warn!(error = %e, request = %row.request_id, "approval reminders: reading the approvers failed");
            return;
        }
    };
    super::approvers_changed(targets.iter().map(|t| t.approver_id.as_str()));
    let Some(surface) = svc
        .surface_registry
        .read()
        .await
        .all_for("slack")
        .into_iter()
        .next()
    else {
        return;
    };
    let text = reminder(row, waited, Utc::now());
    for target in targets.iter().filter(|t| !t.slack_user_id.is_empty()) {
        // Under the card when its DM is known; a card elsewhere (a channel)
        // has no thread in the DM, so the line starts one.
        let (channel, thread) = match target.dm_channel.clone() {
            Some(dm) => (dm, target.message_ts.clone()),
            None => match surface.open_conversation(&target.slack_user_id).await {
                Ok(dm) => (dm, None),
                Err(e) => {
                    tracing::warn!(error = %e, request = %row.request_id, "approval reminders: opening the DM failed");
                    continue;
                }
            },
        };
        let message = OutboundMessage {
            thread_id: thread,
            ..OutboundMessage::text(channel, text.clone())
        };
        if let Err(e) = surface.send_message(&message).await {
            tracing::warn!(error = %e, request = %row.request_id, "approval reminders: the DM failed");
        }
    }
}

/// How long a declined ask is offered again to be done now.
const REDO_FOR: chrono::Duration = chrono::Duration::hours(24);

/// Offer declined `row` again to its approvers: a request for the same
/// call, on Desk's floor and in their Slack DM, that approved does it now
/// and lapsed resumes nothing.
pub(crate) async fn offer_again(
    svc: &Arc<AgentService>,
    store: &Arc<dyn PendingApprovalStore>,
    row: &PendingApproval,
) -> eyre::Result<()> {
    let targets = store.targets(&row.request_id)?;
    let waited = row
        .expires_at
        .signed_duration_since(row.created_at)
        .num_minutes()
        .max(0) as u64;
    let core = PendingApprovalCore {
        request_id: uuid::Uuid::new_v4().to_string(),
        agent_id: row.agent_id.clone(),
        session_key: row.session_key.clone(),
        channel_id: row.channel_id.clone().unwrap_or_default(),
        requester_user_id: row.requester_id.clone(),
        tool_name: row.tool_name.clone(),
        tool_input: row.tool_input.clone(),
        reason: format!(
            "Declined: nobody answered in {}. Approve to do it now. {}",
            minutes(waited),
            row.reason.trim()
        ),
        allow_self_approval: row.allow_self_approval,
        approver_user_ids: targets.iter().map(|t| t.approver_id.clone()).collect(),
        ttl: REDO_FOR.to_std().unwrap_or_default(),
        chat: row.chat,
        origin: row.origin.clone(),
        content_scope: row.content_scope.clone(),
        source: row.source.clone(),
    };
    store.insert_core(
        &core,
        row.workspace_id.as_deref(),
        row.thread_ts.as_deref(),
        Utc::now() + REDO_FOR,
    )?;
    store.keep(&core.request_id, Kept::Redo)?;
    for target in &targets {
        store.add_target(&core.request_id, &target.approver_id, &target.slack_user_id)?;
    }
    super::approvers_changed(core.approver_user_ids.iter().map(String::as_str));
    let in_slack: Vec<String> = targets
        .into_iter()
        .filter(|t| !t.slack_user_id.is_empty())
        .map(|t| t.approver_id)
        .collect();
    let surface = svc
        .surface_registry
        .read()
        .await
        .all_for("slack")
        .into_iter()
        .next();
    if let (Some(surface), false) = (surface, in_slack.is_empty()) {
        let detail =
            workforce_agent::runner::approval_detail(&svc.tools, &row.tool_name, &row.tool_input);
        super::slack::deliver_routed_approval(
            svc,
            &surface,
            store,
            &core.request_id,
            &core.agent_id,
            &core.tool_name,
            &detail,
            &core.reason,
            &PermissionPromptOptions::ask(false),
            &in_slack,
            &core.requester_user_id,
            "",
            None,
        )
        .await;
    }
    Ok(())
}

/// What a reminder says: what waits, for how long, and when silence
/// declines it.
fn reminder(row: &PendingApproval, waited: u64, now: DateTime<Utc>) -> String {
    let left = row
        .expires_at
        .signed_duration_since(now)
        .num_minutes()
        .max(0);
    format!(
        "Still waiting for you ({}): `{}` wants to run `{}`. {} Nothing is done without your answer; \
         in {} it is declined.",
        minutes(waited),
        row.agent_id,
        row.tool_name,
        row.reason.trim(),
        minutes(left as u64),
    )
}

/// `n` minutes in words: "45 min", "2 h", "2 h 5 min".
fn minutes(n: u64) -> String {
    match (n / 60, n % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_person_is_told_at_once_then_after_10_30_and_hourly() {
        assert_eq!(
            (0..6).map(due_after).collect::<Vec<_>>(),
            [0, 10, 40, 100, 160, 220]
        );
        assert_eq!(
            [0, 9, 10, 39, 40, 100, 239].map(due_count),
            [1, 1, 2, 2, 3, 4, 6]
        );
    }

    #[test]
    fn a_reminder_says_how_long_it_waited_and_when_it_is_declined() {
        let now = Utc::now();
        let row = PendingApproval {
            request_id: "r1".into(),
            agent_id: "allan".into(),
            session_key: "desk:s1".into(),
            workspace_id: None,
            channel_id: None,
            thread_ts: None,
            requester_id: "p1".into(),
            tool_name: "vault.get".into(),
            tool_input: serde_json::json!({}),
            reason: "It reads a secret after reading a web page.".into(),
            allow_self_approval: true,
            status: "pending".into(),
            resolved_by: None,
            channel_notice: None,
            channel_notice_ts: None,
            created_at: now - chrono::Duration::minutes(40),
            expires_at: now + chrono::Duration::minutes(200),
            chat: false,
            origin: None,
            content_scope: None,
            source: None,
            batch: None,
            card: None,
            resolved_at: None,
        };
        assert_eq!(
            reminder(&row, 40, now),
            "Still waiting for you (40 min): `allan` wants to run `vault.get`. It reads a secret \
             after reading a web page. Nothing is done without your answer; in 3 h 20 min it is declined."
        );
    }
}
