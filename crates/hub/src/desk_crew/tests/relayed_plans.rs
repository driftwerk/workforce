//! A plan's sessions on one of the person's machines (DW-1008): the
//! person's approval of the plan hands them to its boss there, whichever
//! of its grants holds them, and at Act fully that boss starts a stopped
//! one again itself, as it does at home.

use super::relayed_decide::post;
use super::served::native;
use super::*;
use workforce_desk::charge::ReleasedBy;
use workforce_desk::grant::{plan_key, BossRef};

use super::super::relayed_decide::TAKE;
use super::super::served::{ServedCall, ServedStatus};

const HOME: &str = "home/desk";

fn plan_grant(revision: i64, level: &str, members: &[uuid::Uuid]) -> Value {
    json!({"grantVersion": 1, "revision": revision, "name": "Speed up recall",
           "boss": "local:desk", "level": level, "sees": "everything", "recall": false,
           "folders": [], "repos": [], "members": members,
           "act": {"nudge": false, "resume_restart": false, "parallel": 2,
                   "budget_usd_per_day": 50}})
}

async fn put(d: &Desk, group: &str, grant: Value) {
    let (code, out) = native(d, "PUT", &format!("/api/desk/grants/{group}"), grant).await;
    assert_eq!(code, StatusCode::OK, "{out}");
}

async fn resume(crew: &Arc<CrewHub>, group: &str, s: uuid::Uuid) -> (ServedStatus, Value) {
    let r = crew
        .serve_crew(
            ServedCall {
                tool: "crew.resume".into(),
                input: json!({"session_id": s.to_string(), "reason": "Its ticket is in Doing."}),
                boss: BossRef::Local {
                    agent: "desk".into(),
                },
                link_id: Some(super::super::relay::RELAY_LINK.into()),
                call_id: Some(uuid::Uuid::new_v4().to_string()),
                ceiling: None,
                outside: None,
            },
            group,
        )
        .await;
    (r.status, r.body)
}

fn runs(d: &Desk, s: uuid::Uuid) -> bool {
    d.charge_of(s).is_some_and(|c| c.live() && c.boss == HOME)
}

/// On devbox: a session of an earlier plan, let go as that plan's grant
/// went, is the boss's again under the new plan's grant, and so is one its
/// boss let go once it asks for it; one the person took back stays theirs.
/// Bound, starting one again is the person's; with Act fully in force at
/// home, whatever its switches say, the boss starts it again itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_plans_sessions_on_a_machine_are_its_bosss_and_started_again_at_act_fully() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (theirs, _llm) = agent(dir.path(), "desk", "ok").await;
        write_config(&theirs, "[oversight]\nenabled = false\n");
        let state = hub(std::slice::from_ref(&theirs));
        let d = machine_desk(pool, dir.path()).await;
        let crew = CrewHub::start(
            Arc::clone(&state),
            d.clone(),
            FAST,
            CancellationToken::new(),
        );
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: dir.path().to_path_buf(),
            ..Default::default()
        });
        eventually("Desk to know who runs what", async || {
            d.charges_loaded().then_some(())
        })
        .await;
        let mut ids = Vec::new();
        for name in ["vel-61", "vel-62", "vel-10"] {
            let s = new_session(&d, dir.path(), name).await;
            d.stop(s.id, None).unwrap();
            eventually("it to stop", async || {
                (!d.view(s.id).unwrap().live).then_some(())
            })
            .await;
            ids.push(s.id);
        }
        let (lapsed, kept, let_go) = (ids[0], ids[1], ids[2]);

        // The earlier plan's grant hands its sessions to its boss.
        let old = plan_key(uuid::Uuid::new_v4());
        put(&d, &old, plan_grant(1, "act", &ids)).await;
        for s in &ids {
            assert!(runs(&d, *s), "handed by the plan's approval");
            assert_eq!(d.view(*s).unwrap().group.map(|g| g.id), Some(old.clone()));
        }
        d.release(kept, &By::you()).await.unwrap();
        d.release(let_go, &By::manager(HOME, "Desk", "Done with it for now."))
            .await
            .unwrap();
        d.served_settle().await;
        assert!(!runs(&d, kept) && !runs(&d, let_go), "neither taken again");

        // It ends: let go, as its grant lapsed.
        let (code, out) = native(&d, "DELETE", &format!("/api/desk/grants/{old}"), json!({})).await;
        assert!(code.is_success(), "{out}");
        let c = d.charge_of(lapsed).unwrap();
        assert!(!c.live());
        assert_eq!(c.released_by, Some(ReleasedBy::Grant));

        // The new plan's grant holds them: the lapsed one is its boss's
        // again at once; the person's stays theirs.
        let new = plan_key(uuid::Uuid::new_v4());
        put(&d, &new, plan_grant(1, "full", &ids)).await;
        assert!(runs(&d, lapsed), "the new plan's");
        assert_eq!(
            d.charge_of(kept).and_then(|c| c.released_by),
            Some(ReleasedBy::Person)
        );
        assert!(!runs(&d, let_go));
        crew.take_on_all().await;
        assert!(runs(&d, lapsed) && !runs(&d, kept) && !runs(&d, let_go));

        // Bound (its home hasn't said Act fully is in force): the person's.
        let (status, body) = resume(&crew, &new, lapsed).await;
        assert_eq!(status, ServedStatus::Suggested, "{body}");
        assert!(body.to_string().contains("starting it again"), "{body}");

        // Act fully in force at home: it starts it again itself, though its
        // grant's switches are off.
        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let now = chrono::Utc::now();
        let take = json!({"group": new, "tool": TAKE, "boss": "local:desk",
            "linkId": super::super::relay::RELAY_LINK, "id": uuid::Uuid::new_v4().to_string(),
            "level": "full", "act": {},
            "input": {"inForce": true, "sentAt": now.timestamp_millis(),
                      "countFrom": (now - chrono::Duration::hours(1)).timestamp_millis(),
                      "spentElsewhereUsd": 0.0, "takes": ["question", "plan"]}});
        let out = post(&app, &crew.state.auth_token, take).await;
        assert_eq!(out["body"]["full"], true, "{out}");
        let (status, body) = resume(&crew, &new, lapsed).await;
        assert_eq!(status, ServedStatus::Ok, "{body}");
        eventually("it to run again", async || {
            d.view(lapsed).unwrap().live.then_some(())
        })
        .await;

        // One its boss let go is its again once it asks for it.
        let (status, body) = resume(&crew, &new, let_go).await;
        assert_eq!(status, ServedStatus::Ok, "{body}");
        assert!(runs(&d, let_go));

        // The person's is left alone.
        let (status, body) = resume(&crew, &new, kept).await;
        assert_eq!(status, ServedStatus::Refused, "{body}");
        assert!(body.to_string().contains("took"), "{body}");
        assert!(!runs(&d, kept) && !d.view(kept).unwrap().live);
    })
    .await;
}
