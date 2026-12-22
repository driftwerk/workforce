//! The pending approvals the service holds for the surfaces that decide them.

use chrono::DateTime;
use chrono::Utc;
use eyre::Result;
use serde::{Deserialize, Serialize};
use workforce_agent::runner::{PendingApprovalCore, RunSource};
use workforce_common::channels::desk::DeskPlace;

/// Terminal status of a routed approval. `pending` is the implicit
/// starting state and never an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approved,
    Denied,
    Expired,
}

impl ApprovalOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
        }
    }

    pub fn from_str_lossy(s: &str) -> Option<Self> {
        match s {
            "approved" => Some(Self::Approved),
            "denied" => Some(Self::Denied),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

/// One persisted pending-approval row. The authoritative copy of
/// everything the resume turn needs — independent of any live runner.
#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub request_id: String,
    pub agent_id: String,
    pub session_key: String,
    pub workspace_id: Option<String>,
    pub channel_id: Option<String>,
    pub thread_ts: Option<String>,
    pub requester_id: String,
    pub tool_name: String,
    pub tool_input: serde_json::Value,
    pub reason: String,
    pub allow_self_approval: bool,
    pub status: String,
    pub resolved_by: Option<String>,
    pub channel_notice: Option<String>,
    pub channel_notice_ts: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// A person's message started the turn that asked: the turn resumed on
    /// its decision is a chat turn too (`serve::chat_turn`). False for rows
    /// written before this was recorded, which resume as they always did.
    pub chat: bool,
    /// The automated origin the turn that asked carried
    /// ([`workforce_agent::runner::CURRENT_AUTOMATED_ORIGIN`]), which the
    /// turn resumed on its decision carries too. `None` where it carried
    /// none, and for rows written before this was recorded.
    pub origin: Option<String>,
    /// The guard of the turn that asked, armed by outside content it read:
    /// the turn resumed on the decision runs under it. `None` when it read
    /// none, and for rows written before this was kept.
    pub content_scope: Option<serde_json::Value>,
    /// The unattended work the asking turn was part of; `None` for a
    /// person's own turn, and for rows written before this was kept.
    pub source: Option<RunSource>,
    /// The batch it was delivered in: the requests of one person, for one
    /// agent, action and connection, in one place, asked on one card. `None`
    /// until it is delivered, and for rows delivered before batches.
    pub batch: Option<String>,
    /// The Desk card its batch is asked on, when it has one.
    pub card: Option<ApprovalCard>,
    /// When it was resolved, if it has been.
    pub resolved_at: Option<DateTime<Utc>>,
}

impl PendingApproval {
    pub fn is_pending(&self) -> bool {
        self.status == "pending"
    }

    /// Whether the card whose message is `card`, standing since `since`,
    /// lists it: delivered on it, or asked since it stood and not yet
    /// delivered on another.
    pub fn on_card(&self, since: DateTime<Utc>, card: &str) -> bool {
        match &self.card {
            Some(on) => on.message_id == card,
            None => self.created_at >= since,
        }
    }
}

/// The Desk message a batch of requests is asked on: the conversation of
/// `owner` with `agent` it is in (`channel`, at `place`), its message, the
/// request that opened it and since when it stands, the time that request
/// was asked. It lists the batch's requests from `since` on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalCard {
    pub agent: String,
    pub owner: String,
    pub channel: String,
    pub place: DeskPlace,
    pub message_id: String,
    pub opener: String,
    pub since: DateTime<Utc>,
}

/// One DM we posted (or will post) to an eligible approver. The
/// `approver_id` / `slack_user_id` pair is also the authorisation ACL:
/// only a clicker whose Slack id is here may action the request.
#[derive(Debug, Clone)]
pub struct Target {
    pub request_id: String,
    pub approver_id: String,
    pub slack_user_id: String,
    pub dm_channel: Option<String>,
    pub message_ts: Option<String>,
}

/// What a person trusts an agent with for the day: its calls of one tool on
/// one connection (`None`, the one it uses by default), which then run
/// without asking them. It never reaches another person, agent, tool or
/// connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trust {
    pub person: String,
    pub agent: String,
    pub tool: String,
    pub connection: Option<String>,
}

impl Trust {
    /// The connection as it is kept: `""` for the default one.
    pub fn kept_connection(&self) -> &str {
        self.connection.as_deref().unwrap_or_default()
    }
}

/// How a request of an agent that acts on its own is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// Its approvers are reminded until it is answered, and it is declined,
    /// said, when it lapses.
    Reminded,
    /// A declined request offered again: approved, it is done now; lapsed,
    /// nothing more is said.
    Redo,
}

impl Kept {
    pub fn redo(self) -> bool {
        self == Self::Redo
    }
}

/// Persistence layer for routed approvals. Synchronous (matches the
/// runner's `defer` hot path and the permissions store) with SQLite +
/// Postgres impls behind one interface.
pub trait PendingApprovalStore: Send + Sync {
    /// Persist the core row. Idempotent on `request_id` — re-running the
    /// deferral (e.g. a runner retry) is a no-op. Called by the runner's
    /// `ApprovalRouter::defer` *before* the synthetic pending result is
    /// returned, so the row exists the instant deferral commits.
    fn insert_core(
        &self,
        core: &PendingApprovalCore,
        workspace_id: Option<&str>,
        thread_ts: Option<&str>,
        expires_at: DateTime<Utc>,
    ) -> Result<()>;

    /// Record one delivery target (the DM ACL). Idempotent on
    /// `(request_id, approver_id)`.
    fn add_target(&self, request_id: &str, approver_id: &str, slack_user_id: &str) -> Result<()>;

    /// Fill the DM coordinates after a target's DM is posted, so the
    /// fan-out rewrite can find every approver's message.
    fn set_target_message(
        &self,
        request_id: &str,
        approver_id: &str,
        dm_channel: &str,
        message_ts: &str,
    ) -> Result<()>;

    /// Record the origin-channel "⏳ waiting" notice coordinates.
    fn set_channel_notice(&self, request_id: &str, channel: &str, ts: &str) -> Result<()>;

    fn get(&self, request_id: &str) -> Result<Option<PendingApproval>>;
    fn targets(&self, request_id: &str) -> Result<Vec<Target>>;

    /// Atomic first-wins claim: transitions `pending` → resolved for
    /// exactly one caller. Returns `Ok(true)` iff this call performed the
    /// transition (`rows_affected == 1`).
    fn claim(&self, request_id: &str, outcome: ApprovalOutcome, resolver_id: &str) -> Result<bool>;

    /// Rows still `pending` whose `expires_at` is at or before `now`.
    fn due_for_expiry(&self, now: DateTime<Utc>) -> Result<Vec<PendingApproval>>;

    /// Resolved rows whose DMs may still show live buttons — used by the
    /// boot reconciliation pass. Bounded; ordered most-recent first.
    fn recently_resolved(&self, limit: usize) -> Result<Vec<PendingApproval>>;

    /// Requests still pending at `now` that name `approver` among their
    /// approvers, oldest first: what waits on them.
    fn pending_for(&self, approver: &str, now: DateTime<Utc>) -> Result<Vec<PendingApproval>>;

    /// Every request `requester` raised, resolved or not, newest first.
    fn requested_by(&self, requester: &str) -> Result<Vec<PendingApproval>>;

    /// How many requests name `approver` among their approvers.
    fn approver_targets(&self, approver: &str) -> Result<usize>;

    /// Hand `from`'s still-pending requests to `to`. Resolved ones are a
    /// record of who asked and stay as they are.
    fn reassign_requester(&self, from: &str, to: &str) -> Result<usize>;

    /// Delete every request `requester` raised, with its targets: each
    /// carries the tool call's full arguments.
    fn forget_requester(&self, requester: &str) -> Result<usize>;

    /// Take `approver` off every request's approvers, and drop every trust
    /// they gave. A pending request is left to whoever else may approve it,
    /// or to expire.
    fn drop_approver(&self, approver: &str) -> Result<usize>;

    /// Delete resolved or expired requests whose expiry fell before
    /// `before`, with their targets, one bounded pass at a time
    /// ([`workforce_common::telemetry::prune_in_batches`]); returns how many
    /// went. A pending request is never deleted. Trusts that have lapsed go
    /// too.
    fn prune_resolved(&self, before: DateTime<Utc>) -> Result<usize>;

    /// For everyone who raised a request or is one's approver, how many
    /// requests and approver slots name them.
    fn identity_holders(&self) -> Result<std::collections::BTreeMap<String, usize>>;

    /// Keep `request_id` as `kept`. Idempotent.
    fn keep(&self, request_id: &str, kept: Kept) -> Result<()>;

    /// How `request_id` is kept ([`Self::keep`]), if it is.
    fn kept(&self, request_id: &str) -> Result<Option<Kept>>;

    /// The requests kept reminded that are still pending at `now`, oldest
    /// first, each with how many reminders it has had.
    fn reminded_pending(&self, now: DateTime<Utc>) -> Result<Vec<(PendingApproval, u32)>>;

    /// First-wins, across replicas: count pending `request_id`'s notices
    /// sent as `to`, from the `had` read. Whether this call counted them.
    fn claim_reminder(&self, request_id: &str, had: u32, to: u32) -> Result<bool>;

    /// Record that `request_id` was delivered in `batch`, with no Desk card
    /// (the Floor alone groups it), unless it is on a card already.
    fn set_batch(&self, request_id: &str, batch: &str) -> Result<()>;

    /// First-wins, across replicas: the card `batch` is asked on now, which
    /// `request_id` is then delivered on. `proposed` stands when the batch
    /// has no card, or only one no pending request is on any more (it was
    /// answered and folded); otherwise the card that stands is kept. One
    /// transaction, so two requests of a batch never open two cards.
    fn claim_card(
        &self,
        request_id: &str,
        batch: &str,
        proposed: &ApprovalCard,
    ) -> Result<ApprovalCard>;

    /// The requests of `batch` that name `approver` among their approvers,
    /// pending or resolved, oldest first.
    fn in_batch(&self, batch: &str, approver: &str) -> Result<Vec<PendingApproval>>;

    /// Record that the message of `batch`'s card standing since `since` was
    /// posted.
    fn card_posted(&self, batch: &str, since: DateTime<Utc>) -> Result<()>;

    /// First-wins, across replicas: the cards left unposted whose posting
    /// was last tried before `stale`, each with its batch, that a pending
    /// request is still on; each is marked tried at `now`, so only the
    /// caller that took it posts it.
    fn unposted_cards(
        &self,
        stale: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Vec<(String, ApprovalCard)>>;

    /// What the card `card` (its message id) of `batch` lists for
    /// `approver`: those of [`Self::in_batch`] asked at or after `since`, or
    /// delivered on it.
    fn batch(
        &self,
        batch: &str,
        approver: &str,
        since: DateTime<Utc>,
        card: &str,
    ) -> Result<Vec<PendingApproval>> {
        Ok(self
            .in_batch(batch, approver)?
            .into_iter()
            .filter(|row| row.on_card(since, card))
            .collect())
    }

    /// Keep `trust` until `until`: a later grant extends it, an earlier one
    /// leaves it as it is.
    fn grant_trust(&self, trust: &Trust, until: DateTime<Utc>) -> Result<()>;

    /// Until when `trust` stands, if it still does at `now`.
    fn trusted_until(&self, trust: &Trust, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>>;
}
