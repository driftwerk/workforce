use crate::serve::Compose as _;
use std::sync::Arc;

use chrono::Utc;
use workforce_identity::lifecycle::{LifecycleOpStore, OpStatus};
use workforce_identity::sqlite::SqliteIdentityStore;
use workforce_identity::store::{IdentityAndTeamStore, IdentityStore};
use workforce_identity::team::TeamStore;
use workforce_identity::types::{Identity, IdentityRole};
use workforce_memory::types::{Memory, MemoryLayer};

use super::*;
use crate::agent_registry::AgentRegistry;
use crate::hub_core::schedules::{JobPayload, Schedule};

pub(super) struct Hub {
    pub(super) lifecycle: Arc<Lifecycle>,
    pub(super) service: Arc<AgentService>,
    jobs: Arc<crate::scheduler::Scheduler>,
    pub(super) identities: Arc<SqliteIdentityStore>,
    pub(super) _dir: tempfile::TempDir,
}

pub(super) async fn hub() -> Hub {
    let dir = tempfile::tempdir().unwrap();
    let mut config = workforce_common::settings::WorkforceConfig::default();
    config.hub.data_dir = dir.path().to_string_lossy().to_string();
    config.memory.db_path = dir.path().join("memory.db").to_string_lossy().into_owned();
    config.llm.api_key = Some("test-key".into());
    let (service, jobs) = AgentService::from_config_with_scheduler(config, None)
        .await
        .unwrap();
    let identities = Arc::new(SqliteIdentityStore::in_memory().unwrap());
    let lifecycle = Arc::new(Lifecycle {
        registry: Arc::new(AgentRegistry::single(Arc::clone(&service))),
        identities: Arc::clone(&identities) as Arc<dyn IdentityAndTeamStore>,
        devices: None,
        channels: None,
        defs: None,
        artifacts: None,
        pictures: None,
        desk_activity: None,
        desk_phones: None,
        notices: None,
        external_skills: crate::external_skills::ExternalSkills::shared(&dir.path().join("skills")),
        data_dir: dir.path().to_path_buf(),
        runs: Runs::default(),
    });
    Hub {
        lifecycle,
        service,
        jobs,
        identities,
        _dir: dir,
    }
}

impl Hub {
    pub(super) fn person(&self, name: &str, slack: &str) -> Identity {
        let identity = Identity::new(name, IdentityRole::Member).with_linked_id("slack", slack);
        self.identities.create(&identity).unwrap();
        identity
    }

    pub(super) fn admin(&self) -> Actor {
        let admin = Identity::new("Admin", IdentityRole::SystemAdmin);
        self.identities.create(&admin).unwrap();
        Actor(Some(admin.id))
    }

    pub(super) fn scheduler(&self) -> Arc<dyn crate::hosts::SchedulerHost> {
        self.service.scheduler.clone().expect("a scheduler")
    }

    pub(super) async fn job_for(&self, who: &Identity) -> String {
        let scheduler = self.scheduler();
        let id = scheduler
            .add_job_with_desc(
                "digest",
                None,
                Schedule::Every {
                    every_secs: 3600,
                    anchor: None,
                },
                JobPayload::Reminder {
                    text: "stretch".into(),
                    user_id: who.id.to_string(),
                },
            )
            .await
            .unwrap();
        scheduler
            .update_job_identity(&id, Some(who.id.to_string()))
            .await;
        id
    }

    pub(super) async fn memory_of(
        &self,
        who: &Identity,
        content: &str,
    ) -> workforce_memory::types::MemoryId {
        let mut memory = Memory::new(
            content,
            MemoryLayer::Episodic,
            self.service.agent_id.clone(),
        );
        memory.identity_id = Some(who.id.to_string());
        self.memories().remember(memory).await.unwrap()
    }

    pub(super) fn memories(&self) -> Arc<dyn workforce_memory::store::MemoryStore> {
        self.service.memory_store.clone().expect("a memory store")
    }

    pub(super) fn notes(&self, who: &Identity) -> std::path::PathBuf {
        self.service
            .workspace
            .join("memory")
            .join("users")
            .join(who.id.to_string())
    }

    pub(super) fn write_note(&self, who: &Identity, file: &str, body: &str) {
        let dir = self.notes(who);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), body).unwrap();
    }

    /// The lifecycle, before anything shares it.
    pub(super) fn lifecycle_mut(&mut self) -> &mut Lifecycle {
        Arc::get_mut(&mut self.lifecycle).expect("not shared yet")
    }

    /// A relationship event, a lesson event and a described cost row
    /// naming `name`, beside billing that pays for it.
    pub(super) fn signals_for(&self, name: &str) {
        let telemetry = &self.service.telemetry_store;
        let agent = self.service.agent_id.as_str().to_string();
        telemetry
            .record_relationship_event(&workforce_common::telemetry::RelationshipEvent {
                timestamp: Utc::now(),
                agent_id: agent.clone(),
                identity_id: name.into(),
                session_id: format!("s-{name}"),
                message_id: "m1".into(),
                valence: 0.5,
                intensity: 0.5,
                emotion_label: None,
                reaction: "praise".into(),
                is_key_moment: false,
                confidence: 0.9,
                source: "code".into(),
                signals: "{}".into(),
            })
            .unwrap();
        telemetry
            .record_lesson_event(
                &workforce_common::telemetry::LessonEvent::new(Utc::now(), &agent, "injected")
                    .with_identity(name),
            )
            .unwrap();
        telemetry
            .record_cost(&workforce_common::persistence::CostRecord {
                agent_id: agent,
                model: "m".into(),
                cost_usd: 1.0,
                identity_id: Some(name.into()),
                description: Some("summarise my letters".into()),
                payer: Some(name.into()),
                ..Default::default()
            })
            .unwrap();
    }

    pub(super) fn category(report: &Report, category: Category) -> &CategoryReport {
        report
            .categories
            .iter()
            .find(|c| c.category == category)
            .expect("every category reports")
    }
}

/// A delete of `subject` another replica runs, its lease live for minutes.
pub(super) fn running_elsewhere(subject: Uuid) -> workforce_identity::lifecycle::LifecycleOp {
    workforce_identity::lifecycle::LifecycleOp {
        id: Uuid::new_v4(),
        subject,
        kind: "delete".into(),
        target: None,
        actor: "elsewhere".into(),
        names: vec![],
        status: OpStatus::Running,
        report: serde_json::json!({}),
        started_at: Utc::now(),
        lease_until: Utc::now() + Duration::minutes(5),
        finished_at: None,
    }
}

#[test]
fn every_category_is_visited_once_and_named_as_it_serialises() {
    let mut seen = std::collections::HashSet::new();
    for category in Category::ALL {
        assert!(seen.insert(category), "{category:?} twice");
        assert_eq!(
            serde_json::to_value(category).unwrap(),
            serde_json::json!(category.name())
        );
        let _ = holding(category);
    }
    assert_eq!(
        Category::ALL[0],
        Category::IdentityRecord,
        "the identity's links move first"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_merge_reports_everything_and_writes_nothing() {
    let hub = hub().await;
    let (alice, bob) = (hub.person("Alice", "U-A"), hub.person("Bob", "U-B"));
    let admin = hub.admin();
    let job = hub.job_for(&alice).await;
    hub.memory_of(&alice, "alice likes tea").await;
    hub.service
        .sessions
        .get_or_create("dm", &alice.id.to_string(), hub.service.agent_id.as_str())
        .unwrap();

    let report = hub
        .lifecycle
        .merge(alice.id, bob.id, &admin, true)
        .await
        .unwrap();

    assert!(report.dry_run && !report.complete);
    for category in [
        Category::ScheduledJobs,
        Category::Memories,
        Category::Sessions,
    ] {
        assert_eq!(
            Hub::category(&report, category).tally.count,
            1,
            "{category:?}"
        );
    }
    assert!(hub.identities.get_by_id(alice.id).unwrap().is_some());
    assert_eq!(
        hub.scheduler()
            .get_job(&job)
            .await
            .unwrap()
            .creator_identity_id,
        Some(alice.id.to_string())
    );
    assert!(hub
        .lifecycle
        .operations(Some(alice.id), 10)
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_moves_everything_unions_notes_and_retires_the_source() {
    let hub = hub().await;
    let (alice, bob) = (hub.person("Alice", "U-A"), hub.person("Bob", "U-B"));
    let admin = hub.admin();
    let job = hub.job_for(&alice).await;
    let memory = hub.memory_of(&alice, "alice likes tea").await;
    let forgotten = hub.memory_of(&alice, "alice moved").await;
    hub.memories().forget(&forgotten).await.unwrap();
    let agent = hub.service.agent_id.as_str().to_string();
    let sessions = &hub.service.sessions;
    let alices = sessions
        .get_or_create("dm", &alice.id.to_string(), &agent)
        .unwrap();
    let bobs = sessions
        .get_or_create("dm", &bob.id.to_string(), &agent)
        .unwrap();
    hub.write_note(&alice, "2026-10-01.md", "alice's day");
    hub.write_note(&bob, "2026-10-01.md", "bob's day");
    hub.write_note(&alice, "profile.md", "alice's profile");
    hub.write_note(&alice, "active-task.meta.json", "{}");
    hub.write_note(&bob, "active-task.meta.json", "{\"bob\": true}");
    let team = workforce_identity::team::Team::new("Ops", alice.id);
    hub.identities.create_team(&team).unwrap();

    let report = hub
        .lifecycle
        .merge(alice.id, bob.id, &admin, false)
        .await
        .unwrap();

    assert!(report.complete, "{report:#?}");
    for category in [
        Category::ScheduledJobs,
        Category::Memories,
        Category::Sessions,
    ] {
        assert!(
            Hub::category(&report, category).tally.count > 0,
            "{category:?} reports what moved"
        );
    }
    assert!(
        hub.identities.get_by_id(alice.id).unwrap().is_none(),
        "retired"
    );
    let bob_now = hub.identities.get_by_id(bob.id).unwrap().unwrap();
    assert_eq!(
        bob_now.linked_ids.get("slack").map(String::as_str),
        Some("U-B")
    );
    assert!(Hub::category(&report, Category::IdentityRecord)
        .tally
        .conflicts
        .iter()
        .any(|c| c.starts_with("slack")));

    let ops = hub.identities.get_team(team.id).unwrap().unwrap();
    assert_eq!(
        (ops.creator_id, ops.members),
        (bob.id, vec![bob.id]),
        "the team they made is the target's to manage"
    );

    let moved = hub.scheduler().get_job(&job).await.unwrap();
    assert_eq!(moved.creator_identity_id, Some(bob.id.to_string()));
    let mine = hub
        .memories()
        .identity_memories(&hub.service.agent_id, &bob.id.to_string())
        .await
        .unwrap();
    assert!(
        mine.contains(&memory) && mine.contains(&forgotten),
        "memories union"
    );

    assert_eq!(sessions.get(&bobs.id).unwrap().unwrap().channel, "dm");
    let kept = sessions.get(&alices.id).unwrap().unwrap();
    assert_eq!(kept.owner, bob.id.to_string());
    assert_eq!(
        kept.channel,
        workforce_common::session::reassigned_channel("dm", &Person::of(&alice).tag()),
        "both conversations are kept, the merged one renamed"
    );

    let notes = hub.notes(&bob);
    let day = std::fs::read_to_string(notes.join("2026-10-01.md")).unwrap();
    assert!(
        day.starts_with("bob's day") && day.contains("alice's day"),
        "{day}"
    );
    assert_eq!(
        std::fs::read_to_string(notes.join("profile.md")).unwrap(),
        "alice's profile"
    );
    assert_eq!(
        std::fs::read_to_string(notes.join("active-task.meta.json")).unwrap(),
        "{\"bob\": true}",
        "a structured file both have keeps the target's"
    );
    assert!(!hub.notes(&alice).exists());

    let ops = hub.lifecycle.operations(Some(alice.id), 10).unwrap();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].status, OpStatus::Complete);
    assert_eq!(ops[0].target, Some(bob.id));
    assert_eq!(ops[0].actor, admin.name());
    assert_eq!(
        ops[0].report["categories"].as_array().unwrap().len(),
        Category::ALL.len()
    );
}

/// What the signals category counts is what a merge changes, and the
/// person's billing goes with them: nothing is left under any name of the
/// merged identity, and the amounts are unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_moves_every_signal_it_counts_and_leaves_none_behind() {
    let hub = hub().await;
    let (alice, bob) = (hub.person("Alice", "U-A"), hub.person("Bob", "U-B"));
    let admin = hub.admin();
    let names = Person::of(&alice).names;
    for name in &names {
        hub.signals_for(name);
    }
    hub.service
        .telemetry_store
        .record_cost(&workforce_common::persistence::CostRecord {
            agent_id: hub.service.agent_id.as_str().to_string(),
            model: "m".into(),
            cost_usd: 0.5,
            identity_id: Some(alice.id.to_string()),
            payer: Some(alice.id.to_string()),
            ..Default::default()
        })
        .unwrap();
    let cx = hub.lifecycle.context(&admin);
    let held = holding(Category::Signals)
        .held(&cx, &Person::of(&alice))
        .await
        .unwrap()
        .count;
    assert_eq!(held, 3 * names.len());

    let report = hub
        .lifecycle
        .merge(alice.id, bob.id, &admin, false)
        .await
        .unwrap();

    assert!(report.complete, "{report:#?}");
    assert_eq!(
        Hub::category(&report, Category::Signals).tally.count,
        held,
        "the report counts the rows changed"
    );
    let owners = holding(Category::Signals).owners(&cx).await.unwrap();
    assert_eq!(
        owners.held,
        BTreeMap::from([(bob.id.to_string(), held)]),
        "everything counted is bob's, nothing left under alice's names"
    );
    let spent = hub
        .service
        .telemetry_store
        .cost_by_identity(chrono::DateTime::<Utc>::UNIX_EPOCH, Utc::now())
        .unwrap();
    assert_eq!(
        spent,
        [(bob.id.to_string(), names.len() as f64 + 0.5)],
        "alice's spend is bob's now, every cent of it"
    );
    let payers: BTreeSet<_> = hub
        .service
        .telemetry_store
        .cost_split(
            chrono::DateTime::<Utc>::UNIX_EPOCH,
            Utc::now(),
            Default::default(),
        )
        .unwrap()
        .into_iter()
        .map(|row| row.payer)
        .collect();
    assert_eq!(payers, BTreeSet::from([Some(bob.id.to_string())]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_a_run_that_changed_meanwhile_is_left_for_the_next_pass() {
    let hub = hub().await;
    let telemetry = Arc::clone(&hub.service.telemetry_store);
    let alice = uuid::Uuid::new_v4().to_string();
    let bob = uuid::Uuid::new_v4().to_string();
    telemetry
        .save_workflow_instance(&run(
            "run-1",
            &format!("{alice}/digest"),
            "running",
            serde_json::json!({ "_run_as": alice }),
        ))
        .unwrap();
    let read = telemetry.get_workflow_instance("run-1").unwrap().unwrap();
    telemetry
        .update_workflow_instance_status("run-1", "paused", Some("review"))
        .unwrap();

    let left = automation::merge_run(telemetry.as_ref(), read, std::slice::from_ref(&alice), &bob)
        .unwrap();

    assert_eq!(left.as_deref(), Some("run run-1 changed; try again"));
    let kept = telemetry.get_workflow_instance("run-1").unwrap().unwrap();
    assert_eq!(
        (kept.status.as_str(), kept.workflow_id),
        ("paused", format!("{alice}/digest"))
    );
    assert_eq!(kept.owner_instance, None, "its lease is let go");

    let fresh = telemetry.get_workflow_instance("run-1").unwrap().unwrap();
    assert_eq!(
        automation::merge_run(telemetry.as_ref(), fresh, &[alice], &bob).unwrap(),
        None
    );
    assert_eq!(
        telemetry
            .get_workflow_instance("run-1")
            .unwrap()
            .unwrap()
            .workflow_id,
        format!("{bob}/digest")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_merge_resumes_with_the_names_it_recorded() {
    let hub = hub().await;
    let (alice, bob) = (hub.person("Alice", "U-A"), hub.person("Bob", "U-B2"));
    let admin = hub.admin();
    let telemetry = Arc::clone(&hub.service.telemetry_store);
    let now = Utc::now().to_rfc3339();
    telemetry
        .save_workflow_instance(&workforce_common::persistence::WorkflowInstanceRow {
            id: "run-1".into(),
            workflow_id: format!("{}/digest", alice.id),
            status: "running".into(),
            step_history: "[]".into(),
            variables: serde_json::json!({ "_run_as": alice.id.to_string() }).to_string(),
            trigger_json: "{}".into(),
            created_at: now.clone(),
            updated_at: now,
            ..Default::default()
        })
        .unwrap();
    assert!(telemetry
        .try_claim_workflow_instance("run-1", "another-replica", 600)
        .unwrap());
    hub.service
        .sessions
        .get_or_create("slack-dm", "U-A", hub.service.agent_id.as_str())
        .unwrap();

    let first = hub
        .lifecycle
        .merge(alice.id, bob.id, &admin, false)
        .await
        .unwrap();
    assert!(!first.complete);
    assert_eq!(
        Hub::category(&first, Category::WorkflowRuns)
            .tally
            .blocking
            .len(),
        1,
        "a run another replica is executing is left for the next pass"
    );
    let source = hub
        .identities
        .get_by_id(alice.id)
        .unwrap()
        .expect("kept to resume");
    assert!(source.linked_ids.is_empty(), "its links moved first");
    assert_eq!(
        hub.identities
            .get_by_id(bob.id)
            .unwrap()
            .unwrap()
            .linked_ids["slack"],
        "U-B2",
        "the target keeps its own link on a clash"
    );

    telemetry
        .release_workflow_instance("run-1", "another-replica")
        .unwrap();
    let second = hub
        .lifecycle
        .merge(alice.id, bob.id, &admin, false)
        .await
        .unwrap();

    assert!(second.complete, "{second:#?}");
    let run = telemetry.get_workflow_instance("run-1").unwrap().unwrap();
    assert_eq!(run.workflow_id, format!("{}/digest", bob.id));
    assert!(run.variables.contains(&bob.id.to_string()));
    assert!(
        hub.service
            .sessions
            .list_for_owner("U-A", 10)
            .unwrap()
            .is_empty(),
        "the bare platform id it was recorded under before is still reached"
    );
    let ops = hub.lifecycle.operations(Some(alice.id), 10).unwrap();
    assert_eq!(
        ops.iter().map(|op| op.status).collect::<Vec<_>>(),
        [OpStatus::Complete, OpStatus::Incomplete]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_lease_refuses_a_second_operation_on_the_same_identity() {
    let hub = hub().await;
    let (alice, bob) = (hub.person("Alice", "U-A"), hub.person("Bob", "U-B"));
    let admin = hub.admin();
    let mut held = running_elsewhere(alice.id);
    assert!(hub.identities.claim_op(&held, Utc::now()).unwrap());

    let refused = hub.lifecycle.merge(alice.id, bob.id, &admin, false).await;
    assert!(
        matches!(refused, Err(LifecycleError::Busy(_))),
        "{refused:?}"
    );
    assert!(hub.identities.get_by_id(alice.id).unwrap().is_some());

    held.lease_until = Utc::now();
    hub.identities
        .renew_op(held.id, held.lease_until, &held.report)
        .unwrap();
    assert!(
        hub.lifecycle
            .merge(alice.id, bob.id, &admin, false)
            .await
            .unwrap()
            .complete
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_erases_everything_personal_and_keeps_billing() {
    let hub = hub().await;
    let alice = hub.person("Alice", "U-A");
    let admin = hub.admin();
    let job = hub.job_for(&alice).await;
    hub.memory_of(&alice, "alice likes tea").await;
    let forgotten = hub.memory_of(&alice, "alice moved").await;
    hub.memories().forget(&forgotten).await.unwrap();
    hub.write_note(&alice, "2026-10-01.md", "alice's day");
    let session = hub
        .service
        .sessions
        .get_or_create("dm", &alice.id.to_string(), hub.service.agent_id.as_str())
        .unwrap();
    let telemetry = Arc::clone(&hub.service.telemetry_store);
    telemetry
        .record_cost(&workforce_common::persistence::CostRecord {
            agent_id: "a".into(),
            model: "m".into(),
            cost_usd: 2.0,
            identity_id: Some(alice.id.to_string()),
            description: Some("summarise my letters".into()),
            ..Default::default()
        })
        .unwrap();

    let preview = hub
        .lifecycle
        .delete(alice.id, &DeletePlan::default(), &admin, true)
        .await
        .unwrap();
    assert_eq!(Hub::category(&preview, Category::Sessions).tally.count, 1);
    assert_eq!(
        Hub::category(&preview, Category::ScheduledJobs).choice,
        Some(Choice::Erase)
    );
    assert!(
        hub.scheduler().get_job(&job).await.is_some(),
        "a dry run writes nothing"
    );

    let report = hub
        .lifecycle
        .delete(alice.id, &DeletePlan::default(), &admin, false)
        .await
        .unwrap();

    assert!(report.complete, "{report:#?}");
    assert!(hub.identities.get_by_id(alice.id).unwrap().is_none());
    assert!(hub.scheduler().get_job(&job).await.is_none());
    assert!(hub.service.sessions.get(&session.id).unwrap().is_none());
    assert!(hub
        .memories()
        .identity_memories(&hub.service.agent_id, &alice.id.to_string())
        .await
        .unwrap()
        .is_empty());
    assert!(!hub.notes(&alice).exists());
    assert_eq!(
        telemetry
            .identity_signals(&alice.id.to_string())
            .unwrap()
            .total(),
        0
    );
    let spent = telemetry
        .cost_by_identity(chrono::DateTime::<Utc>::UNIX_EPOCH, Utc::now())
        .unwrap();
    assert!(
        spent.contains(&(alice.id.to_string(), 2.0)),
        "billing is kept: {spent:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_refuses_to_strand_shared_items_without_a_recipient() {
    use workforce_orchestrator::artifact_store::{
        Artifact, ArtifactBackend, ArtifactType, Caller, FsArtifactBackend, Visibility,
    };
    let hub = hub().await;
    let (alice, carol) = (hub.person("Alice", "U-A"), hub.person("Carol", "U-C"));
    let admin = hub.admin();
    let artifacts = FsArtifactBackend::create_at(&hub.service.workspace).unwrap();
    for (id, visibility) in [
        ("shared", Visibility::Public),
        ("private", Visibility::Private),
    ] {
        artifacts
            .create(&Artifact::new(
                id,
                ArtifactType::Snippet,
                id,
                "content",
                alice.id.to_string(),
                alice.id.to_string(),
                visibility,
                vec![],
            ))
            .await
            .unwrap();
    }

    let refused = hub
        .lifecycle
        .delete(alice.id, &DeletePlan::default(), &admin, true)
        .await;
    assert!(
        matches!(&refused, Err(LifecycleError::Refused(why)) if why.contains("artifacts (1)")),
        "{refused:?}"
    );

    let plan = DeletePlan {
        recipient: Some(carol.id),
        choices: BTreeMap::new(),
    };
    let report = hub
        .lifecycle
        .delete(alice.id, &plan, &admin, false)
        .await
        .unwrap();
    assert!(report.complete, "{report:#?}");
    let shared = artifacts
        .read("shared", &Caller::admin())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shared.owner_id, carol.id.to_string());
    assert!(
        artifacts
            .read("private", &Caller::admin())
            .await
            .unwrap()
            .is_none(),
        "a private item is erased, never handed to someone else"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transferred_job_counts_as_edited_by_the_admin_who_moved_it() {
    let hub = hub().await;
    let (alice, carol) = (hub.person("Alice", "U-A"), hub.person("Carol", "U-C"));
    let admin = hub.admin();
    let job = hub.job_for(&alice).await;
    let item = Item::Job {
        agent: hub.service.agent_id.as_str().to_string(),
        id: job.clone(),
    };

    let report = hub
        .lifecycle
        .transfer(alice.id, &item, carol.id, &admin)
        .await
        .unwrap();

    assert!(report.complete);
    let moved = hub.scheduler().get_job(&job).await.unwrap();
    assert_eq!(moved.creator_identity_id, Some(carol.id.to_string()));
    assert_eq!(moved.edited_by, Some(admin.name()));
    assert!(
        !crate::scheduler::is_own(&moved),
        "it runs without the new owner's private context until they save it"
    );
    assert_eq!(
        hub.lifecycle.operations(Some(alice.id), 1).unwrap()[0].kind,
        "transfer"
    );
    let missing = Item::Job {
        agent: hub.service.agent_id.as_str().to_string(),
        id: "nope".into(),
    };
    assert!(matches!(
        hub.lifecycle
            .transfer(alice.id, &missing, carol.id, &admin)
            .await,
        Err(LifecycleError::NotFound(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_cannot_merge_away_or_delete_themselves_or_merge_into_themselves() {
    let hub = hub().await;
    let alice = hub.person("Alice", "U-A");
    let admin = hub.admin();
    let me = admin.0.unwrap();
    for refused in [
        hub.lifecycle.merge(me, alice.id, &admin, true).await,
        hub.lifecycle
            .delete(me, &DeletePlan::default(), &admin, true)
            .await,
        hub.lifecycle.merge(alice.id, alice.id, &admin, true).await,
    ] {
        assert!(
            matches!(refused, Err(LifecycleError::Refused(_))),
            "{refused:?}"
        );
    }
}

#[test]
fn a_vault_merge_moves_entries_keeps_the_targets_on_a_clash_and_drops_sign_ins() {
    let dir = tempfile::tempdir().unwrap();
    let vault = crate::vault::Vault::open(
        &dir.path().join("vault.enc"),
        &crate::vault::Vault::generate_master_key(),
    )
    .unwrap();
    let alice = Identity::new("Alice", IdentityRole::Member).with_linked_id("slack", "U-A");
    let bob = Identity::new("Bob", IdentityRole::Member);
    let (a, b) = (alice.id.to_string(), bob.id.to_string());
    for (path, value) in [
        (format!("users/{a}/github/token"), "a-gh"),
        (format!("users/{a}/codex/auth_json"), "a-codex"),
        (format!("users/{b}/codex/auth_json"), "b-codex"),
        (
            format!("wasm-skills/notes/grants/users/{a}/_tools"),
            "granted",
        ),
        (format!("subscription/device_login/{a}"), "in-flight"),
        ("shared/key".to_string(), "shared"),
    ] {
        vault.set(&path, value).unwrap();
    }
    let (from, into) = (Person::of(&alice), Person::of(&bob));

    let preview = super::records::merge_in(&vault, "global", &from, &into, false).unwrap();
    assert_eq!(preview.count, 4);
    assert_eq!(vault.list(None).len(), 6, "a dry run writes nothing");

    let tally = super::records::merge_in(&vault, "global", &from, &into, true).unwrap();
    assert_eq!(
        tally.conflicts,
        [format!(
            "global: users/{b}/codex/auth_json kept; the merged copy was dropped"
        )]
    );
    assert_eq!(
        vault.get(&format!("users/{b}/github/token")).as_deref(),
        Some("a-gh")
    );
    assert_eq!(
        vault.get(&format!("users/{b}/codex/auth_json")).as_deref(),
        Some("b-codex")
    );
    assert_eq!(
        vault
            .get(&format!("wasm-skills/notes/grants/users/{b}/_tools"))
            .as_deref(),
        Some("granted")
    );
    assert!(vault.list(Some(&format!("users/{a}/"))).is_empty());
    assert!(vault
        .get(&format!("subscription/device_login/{a}"))
        .is_none());
    assert_eq!(vault.get("shared/key").as_deref(), Some("shared"));

    let erased = super::records::delete_in(&vault, "global", &into, true).unwrap();
    assert_eq!(erased.count, 3);
    assert_eq!(vault.list(None), ["shared/key"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_moves_only_the_persons_own_jobs_and_releases_others_that_name_them() {
    let hub = hub().await;
    let (alice, bob, carol, dave) = (
        hub.person("Alice", "U-A"),
        hub.person("Bob", "U-B"),
        hub.person("Carol", "U-C"),
        hub.person("Dave", "U-D"),
    );
    let admin = hub.admin();
    let scheduler = hub.scheduler();
    let alices = hub.job_for(&alice).await;
    let carols = hub.job_for(&carol).await;
    scheduler
        .update_job_bill_to(&carols, Some(alice.id.to_string()))
        .await;
    let daves = hub.job_for(&dave).await;
    let plan = DeletePlan {
        recipient: Some(bob.id),
        choices: BTreeMap::from([(Category::ScheduledJobs, Choice::Transfer)]),
    };

    let preview = hub
        .lifecycle
        .delete(alice.id, &plan, &admin, true)
        .await
        .unwrap();
    let jobs = &Hub::category(&preview, Category::ScheduledJobs).tally;
    assert_eq!(
        jobs.count, 2,
        "their own job, and one of another's that bills them"
    );
    assert_eq!(
        jobs.movable.len(),
        1,
        "only their own job is theirs to hand over"
    );

    assert!(
        hub.lifecycle
            .delete(alice.id, &plan, &admin, false)
            .await
            .unwrap()
            .complete
    );

    let moved = scheduler.get_job(&alices).await.unwrap();
    assert_eq!(moved.creator_identity_id, Some(bob.id.to_string()));
    assert_eq!(moved.edited_by, Some(admin.name()));
    let kept = scheduler
        .get_job(&carols)
        .await
        .expect("another's job survives");
    assert_eq!(kept.creator_identity_id, Some(carol.id.to_string()));
    assert_eq!(kept.bill_to_identity_id, None, "it bills its owner again");
    assert_eq!(kept.edited_by, None);
    let untouched = scheduler.get_job(&daves).await.unwrap();
    assert_eq!(
        untouched.edited_by, None,
        "a job naming nobody deleted is not stamped"
    );
    assert!(crate::scheduler::is_own(&untouched));
}

/// A run is its owner's: moving the job deletes none, and deleting the person
/// takes theirs with them unless their jobs go to a recipient.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_without_a_recipient_takes_the_persons_runs_of_jobs_that_moved_on() {
    use crate::scheduler::{tests::run_under, RunsOf};
    for handed_over in [false, true] {
        let hub = hub().await;
        let (alice, bob, carol) = (
            hub.person("Alice", "U-A"),
            hub.person("Bob", "U-B"),
            hub.person("Carol", "U-C"),
        );
        let admin = hub.admin();
        let job = hub.job_for(&alice).await;
        let history = || async {
            let runs = hub.jobs.job_run_history(&RunsOf::every(&job)).await;
            runs.unwrap()
                .into_iter()
                .map(|run| run.output)
                .collect::<Vec<_>>()
        };
        hub.jobs
            .push_history(run_under(None, &job, "an earlier build's"))
            .await;
        hub.jobs
            .push_history(run_under(Some(&alice.id.to_string()), &job, "alice's"))
            .await;
        let item = Item::Job {
            agent: hub.service.agent_id.to_string(),
            id: job.clone(),
        };
        hub.lifecycle
            .transfer(alice.id, &item, bob.id, &admin)
            .await
            .unwrap();
        hub.jobs
            .push_history(run_under(Some(&bob.id.to_string()), &job, "bob's"))
            .await;
        let all = ["an earlier build's", "alice's", "bob's"];
        assert_eq!(history().await, all, "a transfer deletes none");

        let plan = match handed_over {
            true => DeletePlan {
                recipient: Some(carol.id),
                choices: BTreeMap::from([(Category::ScheduledJobs, Choice::Transfer)]),
            },
            false => DeletePlan::default(),
        };
        let preview = hub
            .lifecycle
            .delete(alice.id, &plan, &admin, true)
            .await
            .unwrap();
        let jobs = &Hub::category(&preview, Category::ScheduledJobs).tally;
        assert_eq!(jobs.count, usize::from(!handed_over));
        let (said, expected) = match handed_over {
            true => (&jobs.notes, "1 of their runs stay"),
            false => (&jobs.items, "1 of their runs, of jobs not theirs now"),
        };
        assert!(said[0].contains(expected), "{jobs:?}");
        assert_eq!(history().await, all, "a dry run deletes none");

        let report = hub
            .lifecycle
            .delete(alice.id, &plan, &admin, false)
            .await
            .unwrap();
        assert!(report.complete, "{report:#?}");
        let left: &[&str] = match handed_over {
            true => &all,
            false => &["an earlier build's", "bob's"],
        };
        assert_eq!(history().await, left);
        let kept = hub.scheduler().get_job(&job).await.unwrap();
        assert_eq!(kept.creator_identity_id, Some(bob.id.to_string()));

        let scan = hub.lifecycle.orphans(&admin).await.unwrap();
        let left_behind: Vec<_> = scan.orphans.iter().map(|orphan| orphan.id).collect();
        if !handed_over {
            assert!(left_behind.is_empty(), "{scan:#?}");
            continue;
        }
        assert_eq!(left_behind, [alice.id], "what stayed can still be erased");
        assert_eq!(scan.orphans[0].held[&Category::ScheduledJobs], 1);
        let report = hub
            .lifecycle
            .delete_orphan(alice.id, &DeletePlan::default(), &admin, false)
            .await
            .unwrap();
        assert!(report.complete, "{report:#?}");
        assert_eq!(history().await, ["an earlier build's", "bob's"]);
    }
}

/// The install's paired devices, and how to pair one more.
fn pairing() -> (
    Arc<workforce_pairing::DevicePairingService>,
    impl Fn(&str) -> workforce_pairing::ApprovedDevice,
) {
    use workforce_pairing::{DevicePairingService, PairingConfig, SqlitePairingStore};
    let devices = Arc::new(DevicePairingService::new(
        Arc::new(SqlitePairingStore::in_memory().unwrap()),
        PairingConfig {
            device_pairing_enabled: true,
            ..PairingConfig::default()
        },
    ));
    let pairs = Arc::clone(&devices);
    let pair = move |name: &str| {
        let request = pairs
            .initiate(name, vec![], None, None, None, None)
            .unwrap();
        pairs.approve(&request.code, "admin").unwrap().0
    };
    (devices, pair)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_revokes_a_device_the_target_already_has_one_of() {
    let mut hub = hub().await;
    let (devices, pair) = pairing();
    let (phone, theirs) = (pair("alice's phone"), pair("bob's phone"));
    hub.lifecycle_mut().devices = Some(Arc::clone(&devices));
    let alice =
        Identity::new("Alice", IdentityRole::Member).with_linked_id("ios_device", &phone.id);
    let bob = Identity::new("Bob", IdentityRole::Member).with_linked_id("ios_device", &theirs.id);
    hub.identities.create(&alice).unwrap();
    hub.identities.create(&bob).unwrap();
    let admin = hub.admin();

    let report = hub
        .lifecycle
        .merge(alice.id, bob.id, &admin, false)
        .await
        .unwrap();

    assert!(report.complete, "{report:#?}");
    assert_eq!(
        Hub::category(&report, Category::Devices)
            .tally
            .conflicts
            .len(),
        1
    );
    let left: Vec<String> = devices
        .list_devices()
        .unwrap()
        .into_iter()
        .filter(|d| !d.revoked)
        .map(|d| d.id)
        .collect();
    assert_eq!(left, [theirs.id], "the displaced device's token is revoked");
}

#[test]
fn a_linked_id_holding_a_colon_is_never_read_as_a_platform() {
    let teams = Identity::new("Tea", IdentityRole::Member).with_linked_id("teams", "29:1abc");
    let person = Person::of(&teams);
    assert_eq!(person.linked(), [("teams", "29:1abc")]);

    let recorded = person.names.clone();
    let retired = Identity::new("Tea", IdentityRole::Member);
    let resumed = Person {
        id: teams.id,
        ..Person::of(&retired)
    }
    .with_names(&recorded);
    assert_eq!(resumed.linked(), [("teams", "29:1abc")]);
    assert!(resumed.names.contains(&"29:1abc".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_carries_a_colon_bearing_link_whole() {
    let hub = hub().await;
    let alice = Identity::new("Alice", IdentityRole::Member).with_linked_id("teams", "29:1abc");
    hub.identities.create(&alice).unwrap();
    let bob = hub.person("Bob", "U-B");
    let admin = hub.admin();

    assert!(
        hub.lifecycle
            .merge(alice.id, bob.id, &admin, false)
            .await
            .unwrap()
            .complete
    );

    let links = hub
        .identities
        .get_by_id(bob.id)
        .unwrap()
        .unwrap()
        .linked_ids;
    assert_eq!(links.get("teams").map(String::as_str), Some("29:1abc"));
    assert_eq!(links.len(), 2, "no fake platform was invented: {links:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transfer_while_another_operation_runs_moves_nothing() {
    let hub = hub().await;
    let (alice, carol) = (hub.person("Alice", "U-A"), hub.person("Carol", "U-C"));
    let admin = hub.admin();
    let job = hub.job_for(&alice).await;
    let running = workforce_identity::lifecycle::LifecycleOp {
        id: Uuid::new_v4(),
        subject: alice.id,
        kind: "delete".into(),
        target: None,
        actor: "elsewhere".into(),
        names: vec![],
        status: OpStatus::Running,
        report: serde_json::json!({}),
        started_at: Utc::now(),
        lease_until: Utc::now() + Duration::minutes(5),
        finished_at: None,
    };
    assert!(hub.identities.claim_op(&running, Utc::now()).unwrap());
    let item = Item::Job {
        agent: hub.service.agent_id.as_str().to_string(),
        id: job.clone(),
    };

    let refused = hub
        .lifecycle
        .transfer(alice.id, &item, carol.id, &admin)
        .await;

    assert!(
        matches!(refused, Err(LifecycleError::Busy(_))),
        "{refused:?}"
    );
    assert_eq!(
        hub.scheduler()
            .get_job(&job)
            .await
            .unwrap()
            .creator_identity_id,
        Some(alice.id.to_string())
    );
}

/// A workflow run of `workflow_id` with `variables`.
pub(super) fn run(
    id: &str,
    workflow_id: &str,
    status: &str,
    variables: serde_json::Value,
) -> workforce_common::persistence::WorkflowInstanceRow {
    workforce_common::persistence::WorkflowInstanceRow {
        id: id.into(),
        workflow_id: workflow_id.into(),
        status: status.into(),
        step_history: "[]".into(),
        variables: variables.to_string(),
        trigger_json: "{}".into(),
        created_at: Utc::now().to_rfc3339(),
        updated_at: Utc::now().to_rfc3339(),
        ..Default::default()
    }
}

/// Alice's neighbour shares the start of her identity id and of her Slack
/// id, a shared room, a team and a workflow of hers; deleting Alice takes
/// only what is hers.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_takes_nothing_of_a_neighbour_whose_names_start_like_theirs() {
    use workforce_identity::team::Team;
    let hub = hub().await;
    let alice = hub.person("Alice", "U-A");
    let mut near = Identity::new("Near", IdentityRole::Member).with_linked_id("slack", "U-AB");
    let mut id = alice.id.to_string();
    id.replace_range(35.., if id.ends_with('0') { "1" } else { "0" });
    near.id = Uuid::parse_str(&id).unwrap();
    hub.identities.create(&near).unwrap();
    let admin = hub.admin();
    let agent = hub.service.agent_id.as_str().to_string();
    let sessions = &hub.service.sessions;

    let alices_dm = sessions.get_or_create("dm", "U-A", &agent).unwrap();
    let nears_dm = sessions.get_or_create("dm", "U-AB", &agent).unwrap();
    let nears_own = sessions
        .get_or_create("web", &near.id.to_string(), &agent)
        .unwrap();
    let mut room = sessions
        .get_or_create("slack:C1", "shared:1700.1", &agent)
        .unwrap();
    room.add_user_message("alice says hello", None);
    sessions.save(&room).unwrap();
    hub.memory_of(&alice, "alice likes tea").await;
    let nears_memory = hub.memory_of(&near, "near likes coffee").await;
    hub.write_note(&near, "2026-10-01.md", "near's day");
    let alices_job = hub.job_for(&alice).await;
    let nears_job = hub.job_for(&near).await;
    let mut team = Team::new("Ops", near.id);
    team.add_member(alice.id);
    team.add_member(near.id);
    hub.identities.create_team(&team).unwrap();

    let telemetry = Arc::clone(&hub.service.telemetry_store);
    let (a, n) = (alice.id.to_string(), near.id.to_string());
    for row in [
        run(
            "alices",
            &format!("{a}/digest"),
            "running",
            serde_json::json!({"_run_as": a}),
        ),
        run(
            "nears-of-alices",
            &format!("{a}/digest"),
            "running",
            serde_json::json!({"_run_as": n}),
        ),
        run(
            "nears",
            &format!("{n}/digest"),
            "completed",
            serde_json::json!({"_run_as": n}),
        ),
        run(
            "billed",
            &format!("{n}/report"),
            "completed",
            serde_json::json!({"_run_as": n, "_bill_to": a}),
        ),
    ] {
        telemetry.save_workflow_instance(&row).unwrap();
    }

    let report = hub
        .lifecycle
        .delete(alice.id, &DeletePlan::default(), &admin, false)
        .await
        .unwrap();
    assert!(report.complete, "{report:#?}");

    assert!(sessions.get(&alices_dm.id).unwrap().is_none());
    for kept in [&nears_dm.id, &nears_own.id, &room.id] {
        assert!(
            sessions.get(kept).unwrap().is_some(),
            "{kept} is not theirs"
        );
    }
    assert_eq!(
        sessions.get(&room.id).unwrap().unwrap().messages.len(),
        1,
        "a shared room keeps what everyone said in it"
    );
    assert!(hub.memories().get(&nears_memory).await.unwrap().is_some());
    assert!(hub.notes(&near).exists());
    assert!(hub.scheduler().get_job(&alices_job).await.is_none());
    assert!(hub.scheduler().get_job(&nears_job).await.is_some());
    let team = hub.identities.get_team(team.id).unwrap().unwrap();
    assert!(!team.has_member(alice.id) && team.has_member(near.id));
    assert!(telemetry.get_workflow_instance("alices").unwrap().is_none());
    let started_by_near = telemetry
        .get_workflow_instance("nears-of-alices")
        .unwrap()
        .expect("a run acting as someone else is theirs");
    assert_eq!(started_by_near.status, "cancelled", "its workflow is gone");
    assert!(telemetry.get_workflow_instance("nears").unwrap().is_some());
    assert!(
        telemetry.get_workflow_instance("billed").unwrap().is_some(),
        "a run that only bills them is a billing record"
    );
}

#[test]
fn a_vault_delete_takes_only_paths_the_person_is_a_segment_of() {
    let dir = tempfile::tempdir().unwrap();
    let vault = crate::vault::Vault::open(
        &dir.path().join("vault.enc"),
        &crate::vault::Vault::generate_master_key(),
    )
    .unwrap();
    let alice = Identity::new("Alice", IdentityRole::Member).with_linked_id("slack", "U-A");
    let a = alice.id.to_string();
    let others = [
        "users/U-AB/github/token".to_string(),
        format!("users/{a}x/github/token"),
        format!("notes/{a}/github/token"),
        format!("shared/users-{a}/key"),
    ];
    for path in others.iter().chain(
        [
            format!("users/{a}/github/token"),
            "users/U-A/slack/token".to_string(),
        ]
        .iter(),
    ) {
        vault.set(path, "v").unwrap();
    }

    let erased = super::records::delete_in(&vault, "global", &Person::of(&alice), true).unwrap();

    assert_eq!(erased.count, 2);
    let mut left = vault.list(None);
    left.sort();
    let mut expected = others.to_vec();
    expected.sort();
    assert_eq!(left, expected);
}

/// A rule that only Alice could approve keeps refusing once she is merged
/// away: emptied, it would stop routing and fall to self-approval.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_never_turns_a_gated_tool_into_self_approval() {
    use workforce_permissions::types::{ApproverRef, PermissionRule, PermissionScope};
    let hub = hub().await;
    let (alice, bob, carol) = (
        hub.person("Alice", "U-A"),
        hub.person("Bob", "U-B"),
        hub.person("Carol", "U-C"),
    );
    let admin = hub.admin();
    let store: Arc<dyn workforce_permissions::store::PermissionStore> =
        Arc::new(workforce_permissions::sqlite::SqlitePermissionStore::in_memory().unwrap());
    hub.service.set_permission_evaluator(Arc::new(
        workforce_permissions::cache::PermissionEvaluator::new(Arc::clone(&store)),
    ));
    let gate = |tool: &str, approvers: Vec<ApproverRef>| {
        PermissionRule::new(
            PermissionScope::Agent,
            "main",
            tool,
            workforce_permissions::types::PermissionState::Ask,
            workforce_permissions::types::PermissionOrigin::Admin,
        )
        .with_approvers(approvers)
        .with_allow_self_approval(false)
    };
    let only = gate(
        "vault.delete",
        vec![ApproverRef::User {
            id: alice.id.to_string(),
        }],
    );
    let shared = gate(
        "agent.delete",
        vec![
            ApproverRef::User {
                id: alice.id.to_string(),
            },
            ApproverRef::User {
                id: carol.id.to_string(),
            },
        ],
    );
    store.upsert_rule(&only).unwrap();
    store.upsert_rule(&shared).unwrap();

    let report = hub
        .lifecycle
        .merge(alice.id, bob.id, &admin, false)
        .await
        .unwrap();

    assert!(report.complete, "{report:#?}");
    assert_eq!(
        store.get_rule(only.id).unwrap().unwrap().approvers,
        only.approvers,
        "a rule left with no approver would let the requester approve themselves"
    );
    assert_eq!(
        store.get_rule(shared.id).unwrap().unwrap().approvers,
        [ApproverRef::User {
            id: carol.id.to_string()
        }],
        "authority is not carried to the identity merged into"
    );
    assert_eq!(
        Hub::category(&report, Category::ApproverSlots)
            .tally
            .conflicts
            .len(),
        1
    );
}

/// Every file and directory under `root` with a hash of its content.
/// SQLite files are left out: each store kept in one is dumped by what it
/// holds instead, since a read may touch its journal without changing it.
fn tree(root: &std::path::Path) -> BTreeMap<std::path::PathBuf, Option<u64>> {
    use std::hash::{Hash, Hasher};
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let name = path.to_string_lossy().to_string();
            if [".db", "-wal", "-shm", "-journal"]
                .iter()
                .any(|s| name.ends_with(s))
            {
                continue;
            }
            if path.is_dir() {
                found.insert(path.clone(), None);
                pending.push(path);
            } else {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                std::fs::read(&path).unwrap().hash(&mut hasher);
                found.insert(path, Some(hasher.finish()));
            }
        }
    }
    found
}

/// What every store the test hub has holds, as text: compared before and
/// after a dry run.
async fn snapshot(hub: &Hub, people: &[&Identity]) -> String {
    let agent = hub.service.agent_id.clone();
    let mut out = format!("{:?}\n", tree(hub._dir.path()));
    let identities = hub
        .identities
        .list(&workforce_identity::store::IdentityFilter::default())
        .unwrap();
    out += &format!(
        "{identities:?}\n{:?}\n",
        hub.identities.list_teams().unwrap()
    );
    out += &format!("{:?}\n", hub.identities.list_ops(None, 100).unwrap());
    out += &serde_json::to_string(&hub.scheduler().list_jobs().await).unwrap();
    let telemetry = &hub.service.telemetry_store;
    out += &format!(
        "{:?}\n",
        telemetry
            .workflow_instances_after(chrono::DateTime::<Utc>::UNIX_EPOCH, "", 1000)
            .unwrap()
    );
    for who in people {
        let id = who.id.to_string();
        out += &format!(
            "{:?} {:?} {:?}\n",
            hub.memories().identity_memories(&agent, &id).await.unwrap(),
            hub.service.sessions.list_for_owner(&id, 100).unwrap(),
            telemetry.identity_signals(&id).unwrap(),
        );
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_merge_or_delete_changes_no_store() {
    use workforce_identity::team::Team;
    let hub = hub().await;
    let (alice, bob) = (hub.person("Alice", "U-A"), hub.person("Bob", "U-B"));
    let admin = hub.admin();
    let a = alice.id.to_string();
    hub.job_for(&alice).await;
    hub.memory_of(&alice, "alice likes tea").await;
    hub.write_note(&alice, "2026-10-01.md", "alice's day");
    hub.write_note(&bob, "2026-10-01.md", "bob's day");
    let profile = hub.service.workspace.join("users");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(format!("{a}.md")), "alice").unwrap();
    let agent = hub.service.agent_id.as_str().to_string();
    for (channel, owner) in [("dm", a.as_str()), ("dm", "U-A")] {
        let mut session = hub
            .service
            .sessions
            .get_or_create(channel, owner, &agent)
            .unwrap();
        session.add_user_message("hi", None);
        hub.service.sessions.save(&session).unwrap();
    }
    hub.service
        .sessions
        .get_or_create("dm", &bob.id.to_string(), &agent)
        .unwrap();
    let mut team = Team::new("Ops", alice.id);
    team.add_member(alice.id);
    hub.identities.create_team(&team).unwrap();
    let telemetry = Arc::clone(&hub.service.telemetry_store);
    telemetry
        .save_workflow_instance(&run(
            "r1",
            &format!("{a}/digest"),
            "running",
            serde_json::json!({"_run_as": a}),
        ))
        .unwrap();
    telemetry
        .record_cost(&workforce_common::persistence::CostRecord {
            agent_id: agent.clone(),
            model: "m".into(),
            cost_usd: 1.0,
            identity_id: Some(a.clone()),
            description: Some("summarise my letters".into()),
            ..Default::default()
        })
        .unwrap();
    let check = workforce_common::heartbeat_check::parse_heartbeat_check(
        "inbox",
        &format!("+++\nname = \"Inbox\"\ncreator = \"{a}\"\n+++\nRead my inbox."),
    )
    .unwrap();
    workforce_common::heartbeat_check::save_heartbeat_check(&hub.service.workspace, &check)
        .unwrap();
    let before = snapshot(&hub, &[&alice, &bob]).await;

    let merge = hub
        .lifecycle
        .merge(alice.id, bob.id, &admin, true)
        .await
        .unwrap();
    let delete = hub
        .lifecycle
        .delete(alice.id, &DeletePlan::default(), &admin, true)
        .await
        .unwrap();

    for report in [&merge, &delete] {
        assert!(report.dry_run && !report.complete);
        let held: usize = report.categories.iter().map(|c| c.tally.count).sum();
        assert!(held >= 8, "the dry run saw what is there: {report:#?}");
    }
    assert_eq!(snapshot(&hub, &[&alice, &bob]).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transfer_moves_only_a_job_the_subject_owns() {
    let hub = hub().await;
    let (alice, carol, dave) = (
        hub.person("Alice", "U-A"),
        hub.person("Carol", "U-C"),
        hub.person("Dave", "U-D"),
    );
    let admin = hub.admin();
    let carols = hub.job_for(&carol).await;
    hub.scheduler()
        .update_job_bill_to(&carols, Some(alice.id.to_string()))
        .await;
    let item = Item::Job {
        agent: hub.service.agent_id.as_str().to_string(),
        id: carols.clone(),
    };

    let refused = hub
        .lifecycle
        .transfer(alice.id, &item, dave.id, &admin)
        .await;

    assert!(
        matches!(refused, Err(LifecycleError::NotFound(_))),
        "{refused:?}"
    );
    let job = hub.scheduler().get_job(&carols).await.unwrap();
    assert_eq!(job.creator_identity_id, Some(carol.id.to_string()));
    assert_eq!(job.bill_to_identity_id, Some(alice.id.to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_persons_check_is_paused_and_a_merged_ones_keeps_running() {
    let hub = hub().await;
    let (alice, bob, carol) = (
        hub.person("Alice", "U-A"),
        hub.person("Bob", "U-B"),
        hub.person("Carol", "U-C"),
    );
    let admin = hub.admin();
    let workspace = &hub.service.workspace;
    for (id, who) in [("alices", &alice), ("carols", &carol)] {
        let check = workforce_common::heartbeat_check::parse_heartbeat_check(
            id,
            &format!(
                "+++\nname = \"{id}\"\ncreator = \"{}\"\n+++\nRead my inbox.",
                who.id
            ),
        )
        .unwrap();
        workforce_common::heartbeat_check::save_heartbeat_check(workspace, &check).unwrap();
    }
    let check = |id: &str| {
        workforce_common::heartbeat_check::list_heartbeat_checks(workspace)
            .unwrap()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap()
    };

    assert!(
        hub.lifecycle
            .merge(carol.id, bob.id, &admin, false)
            .await
            .unwrap()
            .complete
    );
    assert!(
        hub.lifecycle
            .delete(alice.id, &DeletePlan::default(), &admin, false)
            .await
            .unwrap()
            .complete
    );

    let released = check("alices");
    assert_eq!(released.meta.creator, None);
    assert!(
        !released.meta.enabled,
        "it must not start running as the agent"
    );
    let merged = check("carols");
    assert_eq!(merged.meta.creator, Some(bob.id.to_string()));
    assert!(merged.meta.enabled);
}

/// Desk's activity store on `pool`, given to the lifecycle, with the folder
/// its browser screenshots are kept in.
#[cfg(feature = "postgres")]
pub(super) async fn with_desk(
    hub: &mut Hub,
    pool: workforce_postgres::PostgresPool,
) -> (Arc<workforce_desk::DeskStore>, std::path::PathBuf) {
    let store = Arc::new(workforce_desk::DeskStore::with_pool(pool).await.unwrap());
    let shots = hub._dir.path().join("shots");
    std::fs::create_dir_all(&shots).unwrap();
    hub.lifecycle_mut().desk_activity = Some(Arc::new(crate::desk_browser::LifecycleActivity::of(
        workforce_desk::computer::Computer::new(Arc::clone(&store)),
        shots.clone(),
    )));
    (store, shots)
}

/// A row of Desk's activity on `person`'s turn, naming `screenshot` when
/// it was the browser's.
#[cfg(feature = "postgres")]
pub(super) fn desk_row(
    person: &str,
    screenshot: Option<&str>,
) -> workforce_desk::computer::Activity {
    workforce_desk::computer::Activity {
        hub: "local".into(),
        agent: "allan".into(),
        person: Some(person.into()),
        session_id: None,
        request_id: None,
        kind: if screenshot.is_some() {
            "browser"
        } else {
            "exec"
        }
        .into(),
        doing: "Clicked #save on shop.example".into(),
        folder: None,
        connector: None,
        tool: "browser.click".into(),
        vault_source: None,
        decided_by: "rule".into(),
        outcome: serde_json::json!({"outcome": "ran"}),
        reason: None,
        exit_code: None,
        duration_ms: None,
        arguments: match screenshot {
            Some(shot) => serde_json::json!({"tool": "browser.click", "screenshot": shot}),
            None => serde_json::json!({}),
        },
        device: None,
    }
}

/// A screenshot kept under `shots`, by the name the browser gives one.
#[cfg(feature = "postgres")]
pub(super) fn desk_shot(shots: &std::path::Path) -> String {
    let shot = format!("{}.png", Uuid::new_v4());
    std::fs::write(shots.join(&shot), b"png").unwrap();
    shot
}

/// What agents did on a person's computer through Desk follows a merge, and
/// a delete erases it with the browser screenshots it names at once, not at
/// the 90 days it is otherwise kept; a dry run touches neither.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_delete_erases_desks_activity_and_its_screenshots_at_once() {
    workforce_postgres::test_support::with_test_pool(
        workforce_desk::store::build_pool,
        |pool| async move {
            let mut hub = hub().await;
            let (store, shots) = with_desk(&mut hub, pool).await;
            let (alice, bob, carol) = (
                hub.person("Alice", "U-A"),
                hub.person("Bob", "U-B"),
                hub.person("Carol", "U-C"),
            );
            let admin = hub.admin();
            let shot = desk_shot(&shots);
            for a in [
                desk_row(&alice.id.to_string(), Some(&shot)),
                desk_row("U-A", None),
                desk_row(&bob.id.to_string(), None),
                desk_row(&carol.id.to_string(), None),
            ] {
                store.record_activity(&a).await.unwrap();
            }
            store
                .add_grant(&workforce_desk::computer::NewGrant {
                    hub: "local".into(),
                    agent: "allan".into(),
                    person: alice.id.to_string(),
                    ability: workforce_core::computer::Ability::Run,
                    folder: None,
                    connector: None,
                    session_id: None,
                    expires_at: None,
                    run: None,
                    run_name: None,
                })
                .await
                .unwrap();

            let merged = hub
                .lifecycle
                .merge(carol.id, bob.id, &admin, false)
                .await
                .unwrap();
            assert!(merged.complete, "{merged:#?}");
            assert_eq!(
                Hub::category(&merged, Category::DeskActivity).tally.count,
                1
            );
            assert_eq!(store.activity_of(&bob.id.to_string()).await.unwrap(), 2);
            assert_eq!(store.activity_of(&carol.id.to_string()).await.unwrap(), 0);

            let preview = hub
                .lifecycle
                .delete(alice.id, &DeletePlan::default(), &admin, true)
                .await
                .unwrap();
            assert_eq!(
                Hub::category(&preview, Category::DeskActivity).tally.count,
                3,
                "the dry run counts the grant the erase takes too"
            );
            assert!(shots.join(&shot).exists(), "a dry run erases nothing");
            assert_eq!(store.activity_of(&alice.id.to_string()).await.unwrap(), 1);

            let report = hub
                .lifecycle
                .delete(alice.id, &DeletePlan::default(), &admin, false)
                .await
                .unwrap();
            assert!(report.complete, "{report:#?}");
            assert_eq!(
                Hub::category(&report, Category::DeskActivity).rules.delete,
                DeleteRule::Erase
            );
            assert!(!shots.join(&shot).exists(), "the screenshot goes with it");
            assert_eq!(store.activity_of(&alice.id.to_string()).await.unwrap(), 0);
            assert_eq!(store.activity_of("U-A").await.unwrap(), 0);
            assert_eq!(
                store.access_people().await.unwrap(),
                [(bob.id.to_string(), 2)],
                "another person's activity stays"
            );
        },
    )
    .await;
}

/// Phones paired with Desk follow a merge with their keys, and a delete
/// erases them, removed ones too, and nobody else's; a dry run touches
/// neither.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_merge_moves_a_persons_phones_and_a_delete_erases_them() {
    use workforce_desk::phone_store::{testing, Known};
    workforce_postgres::test_support::with_test_pool(
        workforce_desk::store::build_pool,
        |pool| async move {
            let mut hub = hub().await;
            let desk = crate::desk_crew::tests::desk(pool, hub._dir.path()).await;
            crate::desk_driver::install_desk_for_test(desk.clone());
            let store = desk.store();
            hub.lifecycle_mut().desk_phones = Some(Arc::new(crate::desk_phones::LifecyclePhones));
            let (alice, bob, carol) = (
                hub.person("Alice", "U-A"),
                hub.person("Bob", "U-B"),
                hub.person("Carol", "U-C"),
            );
            let admin = hub.admin();
            let paired = async |person: &Identity| {
                testing::paired(store, &person.id.to_string(), false).await
            };
            let removed = paired(&alice).await;
            assert!(store
                .phone_remove(&removed.person, removed.id)
                .await
                .unwrap());
            let phone = paired(&alice).await;
            let carols = paired(&carol).await;
            let phones = |report: &Report| Hub::category(report, Category::DeskPhones).tally.count;

            let merged = hub
                .lifecycle
                .merge(alice.id, bob.id, &admin, false)
                .await
                .unwrap();
            assert!(merged.complete, "{merged:#?}");
            assert_eq!(phones(&merged), 1, "only the phone still paired is counted");
            let person = bob.id.to_string();
            assert_eq!(
                store.phone(removed.id).await.unwrap(),
                Some(Known::Removed {
                    person: person.clone(),
                    link_key: removed.link_key
                })
            );
            let moved = workforce_desk::phone_store::Phone {
                person,
                ..phone.clone()
            };
            assert_eq!(
                store.phone(phone.id).await.unwrap(),
                Some(Known::Paired(moved))
            );

            for (dry_run, left) in [(true, true), (false, false)] {
                let report = hub
                    .lifecycle
                    .delete(bob.id, &DeletePlan::default(), &admin, dry_run)
                    .await
                    .unwrap();
                assert_eq!(phones(&report), 1);
                for id in [phone.id, removed.id] {
                    assert_eq!(store.phone(id).await.unwrap().is_some(), left);
                }
            }
            assert_eq!(
                store.phone(carols.id).await.unwrap(),
                Some(Known::Paired(carols))
            );
        },
    )
    .await;
}

/// While Desk isn't up, a delete still revokes the person's own devices,
/// and says their phones are left to do.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_desk_not_up_yet_leaves_only_the_phones_of_a_delete_undone() {
    let mut hub = hub().await;
    let (devices, pair) = pairing();
    let phone = pair("alice's phone");
    let lifecycle = hub.lifecycle_mut();
    lifecycle.devices = Some(Arc::clone(&devices));
    lifecycle.desk_phones = Some(Arc::new(crate::desk_phones::LifecyclePhones));
    let alice =
        Identity::new("Alice", IdentityRole::Member).with_linked_id("ios_device", &phone.id);
    hub.identities.create(&alice).unwrap();
    let admin = hub.admin();
    let report = hub
        .lifecycle
        .delete(alice.id, &DeletePlan::default(), &admin, false)
        .await
        .unwrap();
    assert!(!report.complete);
    assert!(Hub::category(&report, Category::DeskPhones).error.is_some());
    assert!(Hub::category(&report, Category::Devices).error.is_none());
    assert!(devices.list_devices().unwrap().iter().all(|d| d.revoked));
}

/// A merge moves a verified email only together with the sign-in it came
/// from; suspending someone forgets theirs.
#[tokio::test(flavor = "multi_thread")]
async fn a_verified_email_moves_only_with_its_sign_in_and_dies_with_suspension() {
    use crate::verified_email::{
        OIDC_LINKED_ID_KEY, OIDC_VERIFIED_AT_KEY, OIDC_VERIFIED_EMAIL_KEY,
    };
    let hub = hub().await;
    let admin = hub.admin();
    let at = chrono::Utc::now().to_rfc3339();
    let signed_in = |name: &str, sub: Option<&str>, email: &str| {
        let mut who = Identity::new(name, IdentityRole::Member)
            .with_linked_id(OIDC_VERIFIED_EMAIL_KEY, email)
            .with_linked_id(OIDC_VERIFIED_AT_KEY, &at);
        if let Some(sub) = sub {
            who = who.with_linked_id(OIDC_LINKED_ID_KEY, sub);
        }
        hub.identities.create(&who).unwrap();
        who
    };
    // Into someone with no sign-in of their own: it moves with the sign-in.
    let ada = signed_in("Ada", Some("sub-ada"), "ada@example.com");
    let bo = hub.person("Bo", "U-BO");
    hub.lifecycle
        .merge(ada.id, bo.id, &admin, false)
        .await
        .unwrap();
    let bo = hub.identities.get_by_id(bo.id).unwrap().unwrap();
    assert_eq!(
        bo.linked_ids.get(OIDC_LINKED_ID_KEY).map(String::as_str),
        Some("sub-ada")
    );
    assert_eq!(
        crate::verified_email::verified_email(&bo).as_deref(),
        Some("ada@example.com")
    );
    // Into someone with their own sign-in: theirs stands, and the source's
    // verified email doesn't come with nothing to vouch for it.
    let cy = signed_in("Cy", Some("sub-cy"), "cy@example.com");
    let di = signed_in("Di", None, "di@example.com");
    let ed = hub.person("Ed", "U-ED");
    hub.lifecycle
        .merge(di.id, ed.id, &admin, false)
        .await
        .unwrap();
    let ed = hub.identities.get_by_id(ed.id).unwrap().unwrap();
    assert_eq!(
        crate::verified_email::verified_email(&ed),
        None,
        "no sign-in moved, so no email"
    );
    // Slack's goes with the Slack link, and only with it.
    let slack_vouched = |name: &str, slack: &str, email: &str| {
        let who = Identity::new(name, IdentityRole::Member)
            .with_linked_id("slack", slack)
            .with_linked_id("slack_email", email)
            .with_linked_id("slack_email_at", &at);
        hub.identities.create(&who).unwrap();
        who
    };
    let fay = slack_vouched("Fay", "U-FAY", "fay@example.com");
    let gus = hub.person("Gus", "U-GUS");
    hub.lifecycle
        .merge(fay.id, gus.id, &admin, false)
        .await
        .unwrap();
    let gus = hub.identities.get_by_id(gus.id).unwrap().unwrap();
    assert!(
        !gus.linked_ids.contains_key("slack_email"),
        "Gus keeps his own Slack"
    );
    let hal = slack_vouched("Hal", "U-HAL", "hal@example.com");
    let ivy = Identity::new("Ivy", IdentityRole::Member);
    hub.identities.create(&ivy).unwrap();
    hub.lifecycle
        .merge(hal.id, ivy.id, &admin, false)
        .await
        .unwrap();
    let ivy = hub.identities.get_by_id(ivy.id).unwrap().unwrap();
    assert_eq!(
        crate::verified_email::verified(&ivy),
        Some((
            "hal@example.com".to_string(),
            crate::verified_email::Source::Slack
        ))
    );
    // Whom someone chose to be on a shared key never moves: the target
    // chooses for itself.
    let chose = "chosen.jira:acme.atlassian.net";
    let jo = Identity::new("Jo", IdentityRole::Member)
        .with_linked_id(chose, r#"{"id":"557058:jo","name":"Jo"}"#);
    hub.identities.create(&jo).unwrap();
    let kit = Identity::new("Kit", IdentityRole::Member);
    hub.identities.create(&kit).unwrap();
    hub.lifecycle
        .merge(jo.id, kit.id, &admin, false)
        .await
        .unwrap();
    let kit = hub.identities.get_by_id(kit.id).unwrap().unwrap();
    assert!(!kit.linked_ids.contains_key(chose), "Kit didn't choose");
    // Suspending forgets it, and the choice too.
    let mut cy = hub.identities.get_by_id(cy.id).unwrap().unwrap();
    cy.linked_ids
        .insert(chose.into(), r#"{"id":"557058:cy","name":"Cy"}"#.into());
    hub.identities.update(&cy).unwrap();
    hub.lifecycle.suspend(cy.id, &admin).await.unwrap();
    let cy = hub.identities.get_by_id(cy.id).unwrap().unwrap();
    assert!(!cy
        .linked_ids
        .keys()
        .any(|k| crate::verified_email::is_verified_key(k) || crate::chosen_me::is_chosen_key(k)));
}

/// `from` as they were when a merge began, who has another phone by now.
#[test]
fn a_merge_takes_the_links_there_are_now() {
    let before = Identity::new("From", IdentityRole::Member)
        .with_linked_id("slack", "U1")
        .with_linked_id("ios_device:old", "old");
    let into = Identity::new("Into", IdentityRole::Member);
    let took = |source: &Identity| {
        let mut target = into.clone();
        let (from, to) = (Person::of(&before), Person::of(&into));
        super::access::take_links(&from, source, &to, &mut target);
        let mut keys: Vec<_> = target.linked_ids.into_keys().collect();
        keys.sort_unstable();
        keys
    };

    let mut now = before.clone();
    now.linked_ids.remove("ios_device:old");
    now.link_id("ios_device:new", "new");
    assert_eq!(took(&now), ["ios_device:new", "slack"]);

    now.linked_ids.clear();
    assert!(took(&now).is_empty());
    now.status = IdentityStatus::Suspended;
    let resumed = took(&now);
    assert_eq!(
        resumed,
        ["ios_device:old", "slack"],
        "taken by an earlier run"
    );
}

/// People changed by one hub while another links to them.
#[tokio::test(flavor = "multi_thread")]
async fn people_changed_beside_new_links() {
    const LINKS: usize = 300;
    let hub = hub().await;
    let admin = hub.admin();
    let linking = |who: &Identity| {
        let (store, id) = (Arc::clone(&hub.identities), who.id);
        tokio::task::spawn_blocking(move || {
            for n in 0..LINKS {
                let linked = store.change_links(id, &|links| {
                    links.insert(format!("k{n}"), "d".into());
                });
                assert!(linked.unwrap());
            }
        })
    };
    let added = |who: &Identity| {
        let now = hub.identities.get_by_id(who.id).unwrap().unwrap();
        now.linked_ids.keys().filter(|k| k.starts_with('k')).count()
    };

    let sam = hub.person("Sam", "U-SAM");
    let links = linking(&sam);
    while !links.is_finished() {
        hub.lifecycle
            .set_status(sam.id, IdentityStatus::Suspended)
            .unwrap();
        hub.lifecycle
            .set_status(sam.id, IdentityStatus::Active)
            .unwrap();
    }
    links.await.unwrap();
    assert_eq!(added(&sam), LINKS);

    let into = hub.person("Into", "U-INTO");
    let links = linking(&into);
    let mut merged = 0;
    while !links.is_finished() {
        let from = Identity::new("From", IdentityRole::Member)
            .with_linked_id(format!("other{merged}"), "o");
        hub.identities.create(&from).unwrap();
        hub.lifecycle
            .merge(from.id, into.id, &admin, false)
            .await
            .unwrap();
        merged += 1;
    }
    links.await.unwrap();
    assert_eq!(added(&into), LINKS);
    let now = hub.identities.get_by_id(into.id).unwrap().unwrap();
    assert_eq!(now.linked_ids.len(), LINKS + merged + 1);
}

/// Suspending and resuming Sam, while another hub changes their devices.
async fn a_status_set_beside_devices(hubs: crate::meanwhile::Hubs) {
    let sam = Identity::new("Sam", IdentityRole::Member);
    let save = async |store: Arc<dyn IdentityStore>, sam: Identity| {
        let saved = save_status(store.as_ref(), sam.id, IdentityStatus::Suspended);
        assert_eq!(saved.unwrap(), Some(true));
    };
    let now = crate::meanwhile::saved_beside_devices(&hubs, sam, save).await;
    assert_eq!(now.status, IdentityStatus::Suspended);
    assert_eq!(now.linked_ids.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspension_beside_devices() {
    crate::meanwhile::with_sqlite(a_status_set_beside_devices).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_suspension_beside_devices_in_postgres() {
    crate::meanwhile::with_postgres(a_status_set_beside_devices).await;
}

/// Sam merged into Bea, while another hub pairs Sam a device and moves one of
/// theirs to Alex.
async fn merging_beside_devices([here, there]: crate::meanwhile::Hubs) {
    use crate::device_link::link_to_identity;

    let store = &here.people;
    let sam = Identity::new("Sam", IdentityRole::Member).with_linked_id("ios_device:old", "old");
    let bea = Identity::new("Bea", IdentityRole::Member);
    let alex = Identity::new("Alex", IdentityRole::Member);
    for who in [&sam, &bea, &alex] {
        store.create(who).unwrap();
    }
    let (id, to, other) = (sam.id, alex.id, Arc::clone(&there.people));
    let meanwhile = crate::meanwhile::Meanwhile::new(Arc::clone(store), move |_| {
        link_to_identity(other.as_ref(), id, "new", "ios_device").unwrap();
        link_to_identity(other.as_ref(), to, "old", "ios_device").unwrap();
    });
    let (from, into) = (Person::of(&sam), Person::of(&bea));
    super::access::move_links(&meanwhile, &from, &into, true).unwrap();

    for (who, devices) in [(&sam, vec![]), (&bea, vec!["new"]), (&alex, vec!["old"])] {
        let now = store.get_by_id(who.id).unwrap().unwrap();
        let held: Vec<_> = now.linked_ids.values().map(String::as_str).collect();
        assert_eq!(held, devices, "{}", who.display_name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_beside_devices() {
    crate::meanwhile::with_sqlite(merging_beside_devices).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_beside_devices_in_postgres() {
    crate::meanwhile::with_postgres(merging_beside_devices).await;
}
