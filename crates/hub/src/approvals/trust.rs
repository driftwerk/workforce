//! "Don't ask again today when Robin explains bank transactions in FreeAgent":
//! a person's trust in one agent for one action on one connection, until
//! their next local midnight. It is offered only for the person's own asks
//! of a call whose tool declares its view undoable and that isn't asked
//! about every time ([`trustable_view`]), given with a batch's decision
//! (`POST /api/approvals/decisions`), and stands in for their say in the
//! router ([`super::router`]) while it lasts, only where they alone would be
//! asked. It is kept in the store, so every replica reads it; each grant and
//! each call it lets through is kept in the audit log.

use std::sync::Arc;

use chrono::{DateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use workforce_agent::tools::view::{trustable_view, ApprovalView};
use workforce_common::admin::AuditOutcome;
use workforce_common::telemetry::TelemetryStore;

use super::store::{PendingApproval, PendingApprovalStore, Trust};
use crate::agent_registry::AgentRegistry;

/// The audit action of a trust given.
pub const TRUST_TODAY: &str = "approvals.trust_today";

/// The audit action of a call a trust let run without asking.
pub const TRUSTED_CALL: &str = "approvals.trusted_call";

/// Why a trust wasn't given.
#[derive(Debug)]
pub(crate) enum Refused {
    /// No request of the batch asks them.
    NotAnApprover,
    /// It isn't one a person may trust for the day.
    NotOffered,
    /// The time zone isn't an IANA one.
    UnknownZone,
    Failed(eyre::Report),
}

/// How `row`'s call is shown, when its agent's own tool declares it undoable
/// ([`trustable_view`]); none for any other, or one that can't be told.
pub(crate) fn undoable(registry: &AgentRegistry, row: &PendingApproval) -> Option<ApprovalView> {
    if !super::resumes(row) {
        return None;
    }
    let service = registry.get(&row.agent_id)?;
    trustable_view(&service.tools, &row.tool_name, &row.tool_input)
}

/// The trust `person` may give for `rows`, the requests of one batch: its
/// agent's calls of its tool on its connection, when every one is the
/// person's own ask or a system job's, asked of them alone, and trustable
/// on the agent's own tools.
pub(crate) fn offered(
    registry: &AgentRegistry,
    store: &dyn PendingApprovalStore,
    person: &str,
    rows: &[PendingApproval],
) -> Option<Trust> {
    let first = rows.first()?;
    let theirs_alone = |row: &PendingApproval| {
        store.targets(&row.request_id).is_ok_and(|targets| {
            !targets.is_empty() && targets.iter().all(|t| t.approver_id == person)
        })
    };
    let connections = rows
        .iter()
        .map(|row| {
            (super::router::person(&row.requester_id).is_none_or(|requester| requester == person)
                && row.agent_id == first.agent_id
                && row.tool_name == first.tool_name
                && theirs_alone(row))
            .then(|| undoable(registry, row))
            .flatten()
            .map(|view| view.connection)
        })
        .collect::<Option<Vec<_>>>()?;
    let connection = connections.first()?.clone();
    connections.iter().all(|c| *c == connection).then(|| Trust {
        person: person.to_string(),
        agent: first.agent_id.clone(),
        tool: first.tool_name.clone(),
        connection,
    })
}

/// The requests still waiting that `trust`, given from batch `given`,
/// covers, by id: each its person's own or a system job's, asked of them
/// alone, that the same trust would be given for, on any card but
/// `given`'s, whose requests the person decided themselves. A trust given
/// settles them too, so what the person said not to be asked again today
/// no longer waits on them anywhere.
pub(crate) fn covered(
    registry: &AgentRegistry,
    store: &dyn PendingApprovalStore,
    trust: &Trust,
    given: &str,
    now: DateTime<Utc>,
) -> Vec<String> {
    store
        .pending_for(&trust.person, now)
        .inspect_err(|e| tracing::warn!(error = %e, agent = %trust.agent, tool = %trust.tool, "the requests a trust for the day covers couldn't be read"))
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.batch.as_deref() != Some(given))
        .filter(|row| {
            offered(registry, store, &trust.person, std::slice::from_ref(row)).as_ref()
                == Some(trust)
        })
        .map(|row| row.request_id)
        .collect()
}

/// The trust `person` may give for `batch`, and the zone named
/// `time_zone` its day ends in: checked before anything is decided, so a
/// refusal leaves everything as it was.
pub(crate) fn offer(
    registry: &AgentRegistry,
    store: &dyn PendingApprovalStore,
    person: &str,
    batch: &str,
    time_zone: &str,
) -> Result<(Trust, Tz), Refused> {
    let zone = time_zone.parse::<Tz>().map_err(|_| Refused::UnknownZone)?;
    let rows = store.in_batch(batch, person).map_err(Refused::Failed)?;
    if rows.is_empty() {
        return Err(Refused::NotAnApprover);
    }
    offered(registry, store, person, &rows)
        .map(|trust| (trust, zone))
        .ok_or(Refused::NotOffered)
}

/// Give `trust` until the next midnight in `zone` after `now`, kept in the
/// audit log: until when it stands.
pub(crate) fn grant(
    store: &dyn PendingApprovalStore,
    telemetry: &Arc<dyn TelemetryStore>,
    trust: &Trust,
    zone: Tz,
    now: DateTime<Utc>,
) -> eyre::Result<DateTime<Utc>> {
    let until = next_midnight(now, zone);
    store.grant_trust(trust, until)?;
    audit(telemetry, TRUST_TODAY, trust, until);
    Ok(until)
}

/// The first moment of the day after `now`'s in `zone`, as an instant: its
/// midnight, or the first time that day the clocks show where a change of
/// clocks skips midnight. `now` itself, so nothing is trusted, past the
/// last day there is.
pub(crate) fn next_midnight(now: DateTime<Utc>, zone: Tz) -> DateTime<Utc> {
    now.with_timezone(&zone)
        .date_naive()
        .succ_opt()
        .map(|day| day.and_time(NaiveTime::MIN))
        .into_iter()
        .flat_map(|midnight| (0..=24 * 60).map(move |m| midnight + chrono::Duration::minutes(m)))
        .find_map(|local| zone.from_local_datetime(&local).earliest())
        .map_or(now, |at| at.with_timezone(&Utc))
}

/// Keep `action` on `trust`, standing until `until`, in the audit log every
/// replica shares, off the caller's path.
pub(crate) fn audit(
    telemetry: &Arc<dyn TelemetryStore>,
    action: &'static str,
    trust: &Trust,
    until: DateTime<Utc>,
) {
    let detail = serde_json::json!({
        "agent": trust.agent,
        "tool": trust.tool,
        "connection": trust.connection,
        "until": until,
    })
    .to_string();
    let (telemetry, trust) = (Arc::clone(telemetry), trust.clone());
    tokio::task::spawn_blocking(move || {
        if let Err(e) = telemetry.record_audit(
            &trust.person,
            action,
            &trust.tool,
            Some(&detail),
            AuditOutcome::Success,
        ) {
            tracing::warn!(error = %e, action, agent = %trust.agent, tool = %trust.tool, "a trust for the day wasn't kept in the audit log");
        }
    });
}

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;

    use workforce_agent::tools::registry::ToolRegistry;
    use workforce_agent::tools::view::{ApprovalView, Undo, ViewSpec};
    use workforce_agent::tools::{Tool, ToolResult};

    /// The tool a trust is given for in tests.
    pub(crate) const EXPLAIN: &str = "books.explanation_create";

    /// A tool `name` declaring each call's view as `undo`, on the
    /// connection its input's `workspace` names.
    pub(crate) struct Books {
        pub name: &'static str,
        pub undo: Undo,
    }

    #[async_trait::async_trait]
    impl Tool for Books {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "Explains a bank transaction"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        async fn execute(&self, _input: serde_json::Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(serde_json::json!({}), 0))
        }
        fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
            Some(
                ViewSpec {
                    one: "explain a bank transaction",
                    many: "explain {n} bank transactions",
                    service: "Books",
                    connection: &["/workspace"],
                    fields: &[],
                    undo: self.undo,
                }
                .render(input),
            )
        }
    }

    /// [`EXPLAIN`] and `books.explanation_update`, each declared `undo`.
    pub(crate) fn books(undo: Undo) -> ToolRegistry {
        let tools = ToolRegistry::new();
        for name in [EXPLAIN, "books.explanation_update"] {
            tools.register(Arc::new(Books { name, undo }));
        }
        tools
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_trust_lapses_at_the_next_local_midnight() {
        let london: Tz = "Europe/London".parse().unwrap();
        let new_york: Tz = "America/New_York".parse().unwrap();
        let tokyo: Tz = "Asia/Tokyo".parse().unwrap();
        assert_eq!(
            next_midnight(at("2026-12-22T10:00:00Z"), chrono_tz::UTC),
            at("2026-12-23T00:00:00Z")
        );
        assert_eq!(
            next_midnight(at("2026-07-01T22:30:00Z"), london),
            at("2026-07-01T23:00:00Z"),
            "midnight in British Summer Time"
        );
        assert_eq!(
            next_midnight(at("2026-12-23T03:00:00Z"), new_york),
            at("2026-12-23T05:00:00Z"),
            "still the 22nd in New York"
        );
        assert_eq!(
            next_midnight(at("2026-12-22T16:00:00Z"), tokyo),
            at("2026-12-23T15:00:00Z"),
            "already the 23rd in Tokyo"
        );
    }

    #[test]
    fn where_the_clocks_skip_midnight_the_day_starts_when_they_resume() {
        let santiago: Tz = "America/Santiago".parse().unwrap();
        assert_eq!(
            next_midnight(at("2026-09-05T12:00:00Z"), santiago),
            at("2026-09-06T04:00:00Z"),
            "Chile's clocks go from 00:00 to 01:00 on 6 September 2026"
        );
    }

    /// A person may trust only their own asks, or a system job's asked of
    /// them alone, of an action its tool declares undoable, on its
    /// connection; the grant lasts till their midnight and is kept in the
    /// audit log.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_trust_is_given_only_for_a_persons_own_undoable_asks() {
        use super::testing::{Books, EXPLAIN};
        use workforce_agent::tools::view::Undo;
        let tmp = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        service.tools.register(Arc::new(Books {
            name: EXPLAIN,
            undo: Undo::Undoable,
        }));
        service.tools.register(Arc::new(Books {
            name: "books.explanation_remove",
            undo: Undo::Undoable,
        }));
        service.tools.register(Arc::new(Books {
            name: "books.explanation_unexplain",
            undo: Undo::Delete,
        }));
        let registry = AgentRegistry::single(Arc::clone(&service));
        let store = super::super::store::SqlitePendingApprovalStore::in_memory().unwrap();
        let agent = service.agent_id.to_string();
        let asked = |batch: &str, tool: &str, requester: &str| {
            let core = workforce_agent::runner::PendingApprovalCore {
                request_id: uuid::Uuid::new_v4().to_string(),
                agent_id: agent.clone(),
                session_key: "scheduler:j1".into(),
                tool_name: tool.into(),
                tool_input: serde_json::json!({ "workspace": "Acme" }),
                requester_user_id: requester.into(),
                ..super::super::store::asked_on_its_own()
            };
            store
                .insert_core(&core, None, None, Utc::now() + chrono::Duration::hours(1))
                .unwrap();
            store.add_target(&core.request_id, "p1", "").unwrap();
            store.set_batch(&core.request_id, batch).unwrap();
        };
        asked("books", EXPLAIN, "p1");
        asked("books", EXPLAIN, "p1");
        asked("notes", "notes.page_create", "p1");
        asked("remove", "books.explanation_remove", "p1");
        asked("unexplain", "books.explanation_unexplain", "p1");
        asked("theirs", EXPLAIN, &uuid::Uuid::new_v4().to_string());
        asked("job", EXPLAIN, "scheduler");
        asked("shared", EXPLAIN, "p1");
        asked("elsewhere", EXPLAIN, "p1");
        let shared = store.in_batch("shared", "p1").unwrap();
        store
            .add_target(&shared[0].request_id, "approver-2", "U2")
            .unwrap();
        let london: Tz = "Europe/London".parse().unwrap();
        let (trust, zone) = offer(&registry, &store, "p1", "books", "Europe/London").unwrap();
        assert_eq!(
            trust,
            Trust {
                person: "p1".into(),
                agent: agent.clone(),
                tool: EXPLAIN.into(),
                connection: Some("Acme".into()),
            }
        );
        assert_eq!(zone, london);
        assert_eq!(
            offer(&registry, &store, "p1", "job", "Europe/London")
                .unwrap()
                .0,
            trust,
            "a system job's ask of its owner alone is theirs to trust"
        );
        assert!(matches!(
            offer(&registry, &store, "p2", "books", "Europe/London"),
            Err(Refused::NotAnApprover)
        ));
        for batch in ["notes", "remove", "unexplain", "theirs", "shared"] {
            assert!(
                matches!(
                    offer(&registry, &store, "p1", batch, "Europe/London"),
                    Err(Refused::NotOffered)
                ),
                "{batch}"
            );
        }
        let now = Utc::now();
        let mut want: Vec<String> = ["job", "elsewhere"]
            .into_iter()
            .flat_map(|batch| store.in_batch(batch, "p1").unwrap())
            .map(|row| row.request_id)
            .collect();
        want.sort();
        let mut covers = covered(&registry, &store, &trust, "books", now);
        covers.sort();
        assert_eq!(
            covers, want,
            "a trust covers the asks of its action on other cards that are the person's alone, theirs or a system job's, not those of the card it was given from, another approver's or another person's"
        );
        let until = grant(&store, &service.telemetry_store, &trust, zone, now).unwrap();
        assert_eq!(until, next_midnight(now, london));
        assert_eq!(store.trusted_until(&trust, now).unwrap(), Some(until));
        assert_eq!(store.trusted_until(&trust, until).unwrap(), None);
        let kept = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let rows = service.telemetry_store.recent_audit(10).unwrap();
                if let Some(row) = rows.into_iter().find(|row| row.action == TRUST_TODAY) {
                    break row;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("kept within 5 s");
        assert_eq!(
            (kept.actor.as_str(), kept.resource.as_str()),
            ("p1", EXPLAIN)
        );
    }

    #[test]
    fn a_zone_that_isnt_iana_is_refused() {
        let store = super::super::store::SqlitePendingApprovalStore::in_memory().unwrap();
        let registry = AgentRegistry::from_parts(std::collections::HashMap::new(), "robin".into());
        assert!(matches!(
            offer(&registry, &store, "p1", "b1", "Mars/Olympus"),
            Err(Refused::UnknownZone)
        ));
        assert!(matches!(
            offer(&registry, &store, "p1", "b1", "Europe/London"),
            Err(Refused::NotAnApprover)
        ));
    }
}
