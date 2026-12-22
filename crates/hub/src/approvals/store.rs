//! Durable pending-approval store.
//!
//! Persists routed (designated-approver) approvals so they survive hub
//! restarts and resolve hours/days later. Mirrors the
//! `workforce-permissions` store shape exactly: a synchronous trait
//! behind `Arc<dyn>`, a SQLite backend (always compiled, `init_schema`)
//! and a Postgres backend (gated by the hub `postgres` feature, a real
//! refinery migration).
//!
//! Two tables: `pending_approvals` (one row per request, also carries
//! the origin-channel "⏳ waiting" notice) and `pending_approval_targets`
//! (one row per DM we posted — also the authorisation ACL).

#[cfg(test)]
use chrono::{DateTime, Utc};
#[cfg(test)]
use workforce_agent::runner::PendingApprovalCore;

/// Picks the rows a prune batch deletes; both backends bind the cutoff and
/// the batch size to it.
const PRUNABLE: &str = "status IN ('approved', 'denied', 'expired') AND expires_at < ";

/// The asking turn's guard is kept on its row, for the turn resumed on the
/// decision; a row asked with none reads as having none.
#[cfg(test)]
pub(crate) fn kept_scope_contract(store: &dyn PendingApprovalStore) {
    let expires = Utc::now() + chrono::Duration::hours(1);
    let scope = serde_json::json!({ "armed": "email.read", "seen": ["https://a.example/"] });
    let asked = |content_scope: Option<serde_json::Value>| {
        let core = PendingApprovalCore {
            request_id: uuid::Uuid::new_v4().to_string(),
            agent_id: "agent".into(),
            session_key: "web".into(),
            channel_id: String::new(),
            requester_user_id: "alice".into(),
            tool_name: "vault.delete".into(),
            tool_input: serde_json::json!({}),
            reason: "sensitive".into(),
            allow_self_approval: true,
            approver_user_ids: vec![],
            ttl: std::time::Duration::from_secs(3600),
            chat: false,
            origin: None,
            content_scope,
            source: None,
        };
        store.insert_core(&core, None, None, expires).unwrap();
        store.get(&core.request_id).unwrap().unwrap().content_scope
    };
    assert_eq!(asked(Some(scope.clone())), Some(scope));
    assert_eq!(asked(None), None);
}

/// What an agent acting on its own asks alice, under a new id.
#[cfg(test)]
pub(crate) fn asked_on_its_own() -> PendingApprovalCore {
    PendingApprovalCore {
        request_id: uuid::Uuid::new_v4().to_string(),
        agent_id: "agent".into(),
        session_key: "web".into(),
        channel_id: String::new(),
        requester_user_id: "alice".into(),
        tool_name: "vault.get".into(),
        tool_input: serde_json::json!({}),
        reason: "a secret".into(),
        allow_self_approval: true,
        approver_user_ids: vec!["alice".into()],
        ttl: std::time::Duration::from_secs(3600),
        chat: false,
        origin: None,
        content_scope: None,
        source: None,
    }
}

/// A pending request `request_id` of the agent `agent`, asked by `p1` to
/// run `slack.send`, as a read of the store returns it.
#[cfg(test)]
pub(crate) fn pending_fixture(request_id: &str) -> PendingApproval {
    let now = Utc::now();
    PendingApproval {
        request_id: request_id.into(),
        agent_id: "agent".into(),
        session_key: "scheduler:j1".into(),
        workspace_id: None,
        channel_id: None,
        thread_ts: None,
        requester_id: "p1".into(),
        tool_name: "slack.send".into(),
        tool_input: serde_json::json!({}),
        reason: String::new(),
        allow_self_approval: true,
        status: "pending".into(),
        resolved_by: None,
        channel_notice: None,
        channel_notice_ts: None,
        created_at: now,
        expires_at: now + chrono::Duration::hours(1),
        chat: false,
        origin: None,
        content_scope: None,
        source: None,
        batch: None,
        card: None,
        resolved_at: None,
    }
}

/// A card `opener` would open for `batch`, standing from when it was asked.
#[cfg(test)]
pub(crate) fn card_for(store: &dyn PendingApprovalStore, opener: &str) -> ApprovalCard {
    let since = store.get(opener).unwrap().unwrap().created_at;
    ApprovalCard {
        agent: "agent".into(),
        owner: "alice".into(),
        channel: "desk:dm-1".into(),
        place: workforce_common::channels::desk::DeskPlace::Dm { thread: None },
        message_id: format!("card-{opener}"),
        opener: opener.into(),
        since,
    }
}

/// A batch's requests are asked on one card, claimed first-wins: the first
/// opens it, the rest join it, and once none on it is pending the next
/// opens a new one. What a card lists is its batch's requests from when it
/// stood, and what was delivered on it; where each came from is kept.
#[cfg(test)]
pub(crate) fn batches_contract(store: &dyn PendingApprovalStore) {
    use workforce_agent::runner::{RunKind, RunSource};
    let expires = Utc::now() + chrono::Duration::hours(1);
    let job = RunSource::new(RunKind::Job, "j1", "Daily books");
    let asked = || {
        let core = PendingApprovalCore {
            source: Some(job.clone()),
            ..asked_on_its_own()
        };
        store.insert_core(&core, None, None, expires).unwrap();
        store.add_target(&core.request_id, "alice", "").unwrap();
        core.request_id
    };
    let (first, second, third) = (asked(), asked(), asked());
    let opened = card_for(store, &first);
    assert_eq!(store.claim_card(&first, "b1", &opened).unwrap(), opened);
    assert_eq!(
        store
            .claim_card(&second, "b1", &card_for(store, &second))
            .unwrap(),
        opened,
        "a later request joins the card that stands"
    );
    assert_eq!(
        store.claim_card(&first, "b1", &opened).unwrap(),
        opened,
        "delivered again, it is on the same card"
    );
    let row = store.get(&second).unwrap().unwrap();
    assert_eq!(row.batch.as_deref(), Some("b1"));
    assert_eq!(row.card.as_ref(), Some(&opened));
    assert_eq!(row.source.as_ref(), Some(&job));
    let listed = |since, card: &str| {
        store
            .batch("b1", "alice", since, card)
            .unwrap()
            .into_iter()
            .map(|row| row.request_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        listed(opened.since, &opened.message_id),
        [first.clone(), second.clone()]
    );
    assert!(store
        .batch("b1", "bob", opened.since, &opened.message_id)
        .unwrap()
        .is_empty());
    for id in [&first, &second] {
        assert!(store.claim(id, ApprovalOutcome::Approved, "alice").unwrap());
    }
    let reopened = card_for(store, &third);
    assert_eq!(
        store.claim_card(&third, "b1", &reopened).unwrap(),
        reopened,
        "once none on it waits, the next request opens a new card"
    );
    let resolved = store.get(&first).unwrap().unwrap();
    assert_eq!(resolved.status, "approved");
    assert!(resolved.resolved_at.is_some());
    assert_eq!(
        listed(reopened.since, &reopened.message_id),
        std::slice::from_ref(&third)
    );
    assert_eq!(
        listed(opened.since, &opened.message_id),
        [first.clone(), second.clone()],
        "a folded card keeps listing its own, not the next card's"
    );

    let later = Utc::now() + chrono::Duration::hours(1);
    assert_eq!(
        store.unposted_cards(later, later).unwrap(),
        [("b1".to_string(), reopened.clone())],
        "a card claimed and never posted is taken to be posted again"
    );
    assert!(
        store.unposted_cards(later, later).unwrap().is_empty(),
        "once taken, no one else takes it"
    );
    store.card_posted("b1", reopened.since).unwrap();
    let much_later = later + chrono::Duration::hours(1);
    assert!(
        store
            .unposted_cards(much_later, much_later)
            .unwrap()
            .is_empty(),
        "a posted card is never posted again"
    );
    store.set_batch(&third, "b9").unwrap();
    assert_eq!(
        store.get(&third).unwrap().unwrap().batch.as_deref(),
        Some("b1"),
        "a request on a card stays on it"
    );

    let floor = asked();
    store.set_batch(&floor, "b2").unwrap();
    let row = store.get(&floor).unwrap().unwrap();
    assert_eq!((row.batch.as_deref(), row.card), (Some("b2"), None));

    store.add_target(&floor, "bob", "U1").unwrap();
    store.add_target(&floor, "bob", "").unwrap();
    assert_eq!(
        store
            .targets(&floor)
            .unwrap()
            .into_iter()
            .find(|t| t.approver_id == "bob")
            .map(|t| t.slack_user_id),
        Some("U1".to_string()),
        "a Desk target never takes away a Slack approver's id"
    );
}

/// An ask kept reminded is counted notice by notice, each once whoever
/// claims it, and is no longer reminded once answered or lapsed; one not
/// kept reminded, or offered again, never is.
#[cfg(test)]
pub(crate) fn reminders_contract(store: &dyn PendingApprovalStore) {
    let now = Utc::now();
    let asked = |expires: DateTime<Utc>| {
        let core = asked_on_its_own();
        store.insert_core(&core, None, None, expires).unwrap();
        core.request_id
    };
    let later = now + chrono::Duration::hours(4);
    let reminded = asked(later);
    let answered = asked(later);
    let lapsed = asked(now - chrono::Duration::minutes(1));
    let unreminded = asked(later);
    let redo = asked(later);
    for id in [&reminded, &answered, &lapsed] {
        store.keep(id, Kept::Reminded).unwrap();
        store.keep(id, Kept::Redo).unwrap();
    }
    store.keep(&redo, Kept::Redo).unwrap();
    assert_eq!(
        store.kept(&reminded).unwrap(),
        Some(Kept::Reminded),
        "kept as first kept"
    );
    assert_eq!(store.kept(&redo).unwrap(), Some(Kept::Redo));
    assert_eq!(store.kept(&unreminded).unwrap(), None);
    assert!(
        !store.claim_reminder(&redo, 0, 1).unwrap(),
        "an offer again is never reminded"
    );
    assert!(store
        .claim(&answered, ApprovalOutcome::Approved, "alice")
        .unwrap());
    let pending = |store: &dyn PendingApprovalStore| {
        store
            .reminded_pending(now)
            .unwrap()
            .into_iter()
            .map(|(row, had)| (row.request_id, had))
            .collect::<Vec<_>>()
    };
    assert_eq!(pending(store), [(reminded.clone(), 0)]);
    assert!(store.claim_reminder(&reminded, 0, 1).unwrap());
    assert!(
        !store.claim_reminder(&reminded, 0, 1).unwrap(),
        "another replica sent it"
    );
    assert!(!store.claim_reminder(&answered, 0, 1).unwrap(), "answered");
    assert!(!store.claim_reminder(&unreminded, 0, 1).unwrap());
    assert_eq!(pending(store), [(reminded.clone(), 1)]);
    assert!(
        store.claim_reminder(&reminded, 1, 4).unwrap(),
        "caught up in one"
    );
    assert_eq!(pending(store), [(reminded, 4)]);
}

/// A trust stands until it lapses, for exactly its person, agent, tool and
/// connection; a later grant extends it and an earlier one doesn't shorten
/// it; dropping its person as an approver drops it.
#[cfg(test)]
pub(crate) fn trust_contract(store: &dyn PendingApprovalStore) {
    use chrono::{SubsecRound, TimeZone};
    let now = Utc::now().trunc_subsecs(0);
    let trust = Trust {
        person: "alice".into(),
        agent: "robin".into(),
        tool: "freeagent.bank_transaction_explanation_create".into(),
        connection: Some("Acme".into()),
    };
    let until = now + chrono::Duration::hours(2);
    assert_eq!(store.trusted_until(&trust, now).unwrap(), None);
    store.grant_trust(&trust, until).unwrap();
    assert_eq!(store.trusted_until(&trust, now).unwrap(), Some(until));
    assert_eq!(
        store.trusted_until(&trust, until).unwrap(),
        None,
        "it lapses when it ends"
    );
    store
        .grant_trust(&trust, now + chrono::Duration::hours(1))
        .unwrap();
    assert_eq!(store.trusted_until(&trust, now).unwrap(), Some(until));
    let later = Utc.with_ymd_and_hms(2100, 1, 1, 0, 0, 0).unwrap();
    store.grant_trust(&trust, later).unwrap();
    assert_eq!(store.trusted_until(&trust, until).unwrap(), Some(later));
    for other in [
        Trust {
            person: "bob".into(),
            ..trust.clone()
        },
        Trust {
            agent: "sam".into(),
            ..trust.clone()
        },
        Trust {
            tool: "freeagent.bank_transaction_explanation_update".into(),
            ..trust.clone()
        },
        Trust {
            connection: Some("Other".into()),
            ..trust.clone()
        },
        Trust {
            connection: None,
            ..trust.clone()
        },
    ] {
        assert_eq!(store.trusted_until(&other, now).unwrap(), None, "{other:?}");
    }
    assert_eq!(store.drop_approver("alice").unwrap(), 1);
    assert_eq!(store.trusted_until(&trust, now).unwrap(), None);
}

/// What every backend's prune must do alike.
#[cfg(test)]
pub(crate) fn prune_contract(store: &dyn PendingApprovalStore) {
    let now = Utc::now();
    let request = |requester: &str, expires_at: DateTime<Utc>| {
        let core = PendingApprovalCore {
            request_id: uuid::Uuid::new_v4().to_string(),
            agent_id: "agent".into(),
            session_key: "slack:ws:C1:T1".into(),
            channel_id: "C1".into(),
            requester_user_id: requester.into(),
            tool_name: "vault.delete".into(),
            tool_input: serde_json::json!({"path": "x"}),
            reason: "sensitive".into(),
            allow_self_approval: false,
            approver_user_ids: vec![],
            ttl: std::time::Duration::from_secs(3600),
            chat: false,
            origin: None,
            content_scope: None,
            source: None,
        };
        store.insert_core(&core, None, None, expires_at).unwrap();
        store.add_target(&core.request_id, "dave", "U1").unwrap();
        core.request_id
    };
    let long_ago = now - chrono::Duration::days(40);
    let approved = request("alice", now + chrono::Duration::hours(1));
    let expired = request("alice", long_ago);
    let lapsed_but_pending = request("alice", long_ago);
    let recent = request("alice", now + chrono::Duration::days(3));
    store
        .claim(&approved, ApprovalOutcome::Approved, "dave")
        .unwrap();
    store.claim(&expired, ApprovalOutcome::Expired, "").unwrap();
    store
        .claim(&recent, ApprovalOutcome::Denied, "dave")
        .unwrap();

    let cutoff = now + chrono::Duration::days(1);
    assert_eq!(
        store
            .prune_resolved(long_ago - chrono::Duration::days(1))
            .unwrap(),
        0
    );
    assert_eq!(store.prune_resolved(cutoff).unwrap(), 2);
    for gone in [&approved, &expired] {
        assert!(store.get(gone).unwrap().is_none());
        assert!(
            store.targets(gone).unwrap().is_empty(),
            "its targets go with it"
        );
    }
    assert!(
        store
            .get(&lapsed_but_pending)
            .unwrap()
            .unwrap()
            .is_pending(),
        "a pending request is never pruned"
    );
    assert!(store.get(&recent).unwrap().is_some());
    assert_eq!(store.approver_targets("dave").unwrap(), 2);
    assert_eq!(store.prune_resolved(cutoff).unwrap(), 0);
}

/// Sum per-name counts read as `(name, count)` rows.
fn sum_holders(
    rows: impl IntoIterator<Item = (String, i64)>,
) -> std::collections::BTreeMap<String, usize> {
    rows.into_iter()
        .fold(std::collections::BTreeMap::new(), |mut held, (name, n)| {
            *held.entry(name).or_default() += usize::try_from(n).unwrap_or_default();
            held
        })
}

/// Forgets the cards of batches none of whose requests are kept any more.
const UNHELD_CARDS: &str = "DELETE FROM approval_cards WHERE NOT EXISTS \
     (SELECT 1 FROM pending_approvals p WHERE p.batch = approval_cards.batch)";

/// One row per request raised and per approver slot, by who it names.
const HOLDER_ROWS: &str =
    "SELECT requester_id, COUNT(*) FROM pending_approvals GROUP BY requester_id \
     UNION ALL SELECT approver_id, COUNT(*) FROM pending_approval_targets GROUP BY approver_id";

/// Keeps a trust given, or extends the one kept to the later `until`; both
/// backends bind `(person, agent, tool, connection, until, created_at)`.
const GRANT_TRUST: &str = "INSERT INTO approval_trust (person, agent, tool, connection, until, created_at) \
     VALUES ($1, $2, $3, $4, $5, $6) \
     ON CONFLICT (person, agent, tool, connection) DO UPDATE SET \
     until = CASE WHEN excluded.until > approval_trust.until THEN excluded.until ELSE approval_trust.until END, \
     created_at = excluded.created_at";

/// What every backend's listing of an approver's requests must do alike:
/// only pending, unexpired requests naming them, each one they may decide,
/// and one past its expiry only expired.
#[cfg(test)]
pub(crate) fn pending_for_contract(store: &dyn PendingApprovalStore) {
    let core = |requester: &str| PendingApprovalCore {
        request_id: uuid::Uuid::new_v4().to_string(),
        agent_id: "agent".into(),
        session_key: "scheduler:j1".into(),
        channel_id: String::new(),
        requester_user_id: requester.into(),
        tool_name: "slack.send".into(),
        tool_input: serde_json::json!({"channel": "#ops"}),
        reason: "Posts outside Desk".into(),
        allow_self_approval: true,
        approver_user_ids: vec![],
        ttl: std::time::Duration::from_secs(3600),
        chat: false,
        origin: None,
        content_scope: None,
        source: None,
    };
    let now = Utc::now();
    let later = now + chrono::Duration::hours(1);
    let first = core("alice");
    let second = core("bob");
    let resolved = core("alice");
    let lapsed = core("alice");
    let theirs = core("carol");
    for (request, expires) in [
        (&first, later),
        (&second, later),
        (&resolved, later),
        (&lapsed, now - chrono::Duration::minutes(1)),
        (&theirs, later),
    ] {
        store.insert_core(request, None, None, expires).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    for request in [&first, &second, &resolved, &lapsed] {
        store.add_target(&request.request_id, "alice", "").unwrap();
    }
    store.add_target(&theirs.request_id, "carol", "U3").unwrap();
    store
        .claim(&resolved.request_id, ApprovalOutcome::Denied, "alice")
        .unwrap();

    let waiting = store.pending_for("alice", now).unwrap();
    assert_eq!(
        waiting
            .iter()
            .map(|r| r.request_id.as_str())
            .collect::<Vec<_>>(),
        [first.request_id.as_str(), second.request_id.as_str()],
        "pending and unexpired, oldest first"
    );
    for row in &waiting {
        let targets = store.targets(&row.request_id).unwrap();
        assert!(
            crate::approvals::decide::Decider::Person("alice").eligible(&targets),
            "every request listed is one they may decide"
        );
    }
    assert!(store.pending_for("dave", now).unwrap().is_empty());
    for decided in [ApprovalOutcome::Approved, ApprovalOutcome::Denied] {
        assert!(
            !store.claim(&lapsed.request_id, decided, "alice").unwrap(),
            "a request past its expiry is not decided"
        );
    }
    assert!(store
        .claim(&lapsed.request_id, ApprovalOutcome::Expired, "system")
        .unwrap());
}

/// What every backend's identity operations must do alike.
#[cfg(test)]
pub(crate) fn identity_operations_contract(store: &dyn PendingApprovalStore) {
    let core = |requester: &str| PendingApprovalCore {
        request_id: uuid::Uuid::new_v4().to_string(),
        agent_id: "agent".into(),
        session_key: "slack:ws:C1:T1".into(),
        channel_id: "C1".into(),
        requester_user_id: requester.into(),
        tool_name: "vault.delete".into(),
        tool_input: serde_json::json!({"path": "x"}),
        reason: "sensitive".into(),
        allow_self_approval: false,
        approver_user_ids: vec![],
        ttl: std::time::Duration::from_secs(3600),
        chat: false,
        origin: None,
        content_scope: None,
        source: None,
    };
    let expires = Utc::now() + chrono::Duration::hours(1);
    let pending = core("alice");
    let resolved = core("alice");
    let others = core("carol");
    for request in [&pending, &resolved, &others] {
        store.insert_core(request, None, None, expires).unwrap();
    }
    store
        .claim(&resolved.request_id, ApprovalOutcome::Approved, "dave")
        .unwrap();
    store.add_target(&others.request_id, "alice", "U1").unwrap();
    store.add_target(&others.request_id, "dave", "U2").unwrap();

    assert_eq!(store.requested_by("alice").unwrap().len(), 2);
    assert_eq!(store.approver_targets("alice").unwrap(), 1);
    assert_eq!(
        store.identity_holders().unwrap(),
        std::collections::BTreeMap::from([
            ("alice".to_string(), 3),
            ("carol".to_string(), 1),
            ("dave".to_string(), 1),
        ])
    );

    assert_eq!(store.reassign_requester("alice", "bob").unwrap(), 1);
    assert_eq!(
        store.requested_by("bob").unwrap()[0].request_id,
        pending.request_id
    );
    assert_eq!(
        store.requested_by("alice").unwrap()[0].request_id,
        resolved.request_id,
        "a resolved request stays a record of who asked"
    );

    assert_eq!(store.drop_approver("alice").unwrap(), 1);
    assert_eq!(store.approver_targets("alice").unwrap(), 0);
    assert_eq!(store.targets(&others.request_id).unwrap().len(), 1);

    assert_eq!(store.forget_requester("alice").unwrap(), 1);
    assert!(store.get(&resolved.request_id).unwrap().is_none());
    assert!(store.requested_by("alice").unwrap().is_empty());
    assert!(store.get(&others.request_id).unwrap().is_some());
}

pub mod sqlite;

#[cfg(feature = "postgres")]
pub mod postgres;

#[cfg(feature = "postgres")]
pub mod postgres_migrate;

pub use sqlite::SqlitePendingApprovalStore;

pub use crate::hub_core::approvals::{
    ApprovalCard, ApprovalOutcome, Kept, PendingApproval, PendingApprovalStore, Target, Trust,
};

/// How a request is kept, by its row's `redo`.
fn kept_as(redo: bool) -> Kept {
    match redo {
        true => Kept::Redo,
        false => Kept::Reminded,
    }
}
#[cfg(feature = "postgres")]
pub use postgres::PostgresPendingApprovalStore;
