//! A close the person asked for of a session on one of their machines
//! (DW-1100): their Desk's boss closes it through the relay, whoever runs
//! it there and at every level, and a cleanup with no names closes every
//! one it has there. The boss's own close keeps its rules, a boss on
//! another hub carries no ask of theirs, and nothing closes as the grant
//! settles.

use super::relayed_decide::post;
use super::served::{allan, native};
use super::*;
use workforce_desk::grant::{plan_key, BossRef};
use workforce_desk::model::SessionState;

use super::super::served::{ServedCall, ServedStatus};

fn plan_grant(level: &str, members: &[uuid::Uuid]) -> Value {
    json!({"grantVersion": 1, "revision": 1, "name": "Speed up recall",
           "boss": "local:desk", "level": level, "sees": "everything", "recall": false,
           "folders": [], "repos": [], "members": members,
           "act": {"nudge": false, "resume_restart": false, "parallel": 2,
                   "budget_usd_per_day": 50}})
}

fn home() -> BossRef {
    BossRef::Local {
        agent: "desk".into(),
    }
}

/// `input` of `crew.close_session` from `boss` on `link`, for `group`.
async fn close(
    crew: &Arc<CrewHub>,
    group: &str,
    boss: BossRef,
    link: &str,
    input: Value,
) -> (ServedStatus, Value) {
    served(crew, group, super::super::closing::TOOL, boss, link, input).await
}

/// `input` of `tool` from `boss` on `link`, for `group`.
async fn served(
    crew: &Arc<CrewHub>,
    group: &str,
    tool: &str,
    boss: BossRef,
    link: &str,
    input: Value,
) -> (ServedStatus, Value) {
    let r = crew
        .serve_crew(
            ServedCall {
                tool: tool.into(),
                input,
                boss,
                link_id: Some(link.into()),
                call_id: Some(uuid::Uuid::new_v4().to_string()),
                ceiling: None,
                outside: None,
            },
            group,
        )
        .await;
    (r.status, r.body)
}

fn one(s: uuid::Uuid, person_asked: bool) -> Value {
    json!({"session_id": s.to_string(), "person_asked": person_asked,
           "reason": "The person asked to clean up devbox."})
}

fn is_open(d: &Desk, s: uuid::Uuid) -> bool {
    d.view(s).is_ok_and(|v| v.state != SessionState::Closed)
}

/// On devbox, under a plan's grant at Act: the person's Desk's boss closes
/// what the person asked, whoever runs it, even at Watch; its own close of
/// one is still the person's; a boss on another hub can't carry the
/// person's ask; a cleanup with no names closes what the boss has there and
/// nothing else; and the grant settling closes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_person_asked_close_of_a_machine_session_closes_it_through_the_relay() {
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
        for name in ["vel-61", "vel-62", "vel-63", "vel-64", "elsewhere"] {
            let s = new_session(&d, dir.path(), name).await;
            d.stop(s.id, None).unwrap();
            eventually("it to stop", async || {
                (!d.view(s.id).unwrap().live).then_some(())
            })
            .await;
            ids.push(s.id);
        }
        let (taken_back, own, swept, also_swept, outside) =
            (ids[0], ids[1], ids[2], ids[3], ids[4]);
        let group = plan_key(uuid::Uuid::new_v4());
        let (code, out) = native(
            &d,
            "PUT",
            &format!("/api/desk/grants/{group}"),
            plan_grant("act", &ids[..4]),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{out}");
        d.release(taken_back, &By::you()).await.unwrap();

        // Settling the grant, and taking on again, close nothing.
        d.served_settle().await;
        crew.take_on_all().await;
        assert!(ids.iter().all(|s| is_open(&d, *s)), "nothing closed");

        // Its own close of one the person took back is refused, and of one
        // it runs below Act fully is theirs.
        let relay = super::super::relay::RELAY_LINK;
        let (status, body) = close(&crew, &group, home(), relay, one(taken_back, false)).await;
        assert_eq!(status, ServedStatus::Refused, "{body}");
        let (status, body) = close(&crew, &group, home(), relay, one(own, false)).await;
        assert_eq!(status, ServedStatus::Suggested, "{body}");
        assert!(is_open(&d, taken_back) && is_open(&d, own));

        // A boss on another hub can't carry the person's ask.
        let (status, body) = close(&crew, &group, allan(), "link-1", one(own, true)).await;
        assert_eq!(status, ServedStatus::Refused, "{body}");
        assert!(is_open(&d, own));

        // Asked by the person, the one they took back closes even with its
        // boss at Watch, sent as Desk's native side carries it from the
        // person's Mac.
        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let out = post(
            &app,
            &crew.state.auth_token,
            json!({"group": group, "tool": super::super::closing::TOOL, "boss": "local:desk",
                   "linkId": relay, "id": uuid::Uuid::new_v4().to_string(),
                   "level": "watch", "act": {}, "input": one(taken_back, true)}),
        )
        .await;
        assert_eq!(out["status"], "ok", "{out}");
        assert!(!is_open(&d, taken_back), "{out}");

        // A cleanup with no names closes every one the boss has there, and
        // none outside its grant.
        let (status, body) = close(
            &crew,
            &group,
            home(),
            relay,
            json!({"person_asked": true, "reason": "The person asked to clean up devbox."}),
        )
        .await;
        assert_eq!(status, ServedStatus::Ok, "{body}");
        assert_eq!(body["done"].as_array().map(Vec::len), Some(3), "{body}");
        assert_eq!(body["not_done"], json!([]), "{body}");
        let mut closing: Vec<String> = serde_json::from_value(body["closing"].clone()).unwrap();
        closing.sort();
        let mut swept_ids: Vec<String> = [own, swept, also_swept]
            .iter()
            .map(|s| s.to_string())
            .collect();
        swept_ids.sort();
        assert_eq!(closing, swept_ids, "{body}");
        for s in [own, swept, also_swept] {
            assert!(!is_open(&d, s), "{body}");
        }
        assert!(is_open(&d, outside), "outside the grant");

        // A cleanup the person didn't ask for names its sessions.
        let (status, body) = close(
            &crew,
            &group,
            home(),
            relay,
            json!({"reason": "Tidying up."}),
        )
        .await;
        assert_eq!(status, ServedStatus::Refused, "{body}");
    })
    .await;
}

/// On devbox, a session no grant holds for the person's Desk's boss, as one
/// they put in a group with no boss of its own: their ask to close it,
/// carried by their Desk's relay, closes it even at Watch. Nothing else
/// goes that way: not the boss's own close, not any other call, not a
/// session devbox doesn't have, and not a boss on another hub, on any link.
#[tokio::test(flavor = "multi_thread")]
async fn the_persons_close_of_a_machine_session_no_grant_holds_closes_it_and_nothing_else_goes_that_way(
) {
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
        let s = new_session(&d, dir.path(), "notes").await;
        d.stop(s.id, None).unwrap();
        eventually("it to stop", async || {
            (!d.view(s.id).unwrap().live).then_some(())
        })
        .await;
        let persons = super::super::relay::PERSONS_CLOSE;
        let relay = super::super::relay::RELAY_LINK;
        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let relayed = |input: Value| {
            json!({"group": persons, "tool": super::super::closing::TOOL, "boss": "local:desk",
                   "linkId": relay, "id": uuid::Uuid::new_v4().to_string(),
                   "level": "watch", "act": {}, "input": input})
        };

        let out = post(&app, &crew.state.auth_token, relayed(one(s.id, false))).await;
        assert_eq!(out["status"], "refused", "{out}");
        for tool in [
            "crew.stop",
            "crew.interrupt",
            "crew.history",
            "crew.take_on",
        ] {
            let (status, body) = served(&crew, persons, tool, home(), relay, one(s.id, true)).await;
            assert_eq!(status, ServedStatus::Refused, "{tool}: {body}");
        }
        for link in ["link-1", relay] {
            let (status, body) = close(&crew, persons, allan(), link, one(s.id, true)).await;
            assert_eq!(status, ServedStatus::Refused, "{link}: {body}");
        }
        let elsewhere = one(uuid::Uuid::new_v4(), true);
        let out = post(&app, &crew.state.auth_token, relayed(elsewhere)).await;
        assert_eq!(out["status"], "refused", "{out}");
        assert!(is_open(&d, s.id), "nothing else closed it");

        let out = post(&app, &crew.state.auth_token, relayed(one(s.id, true))).await;
        assert_eq!(out["status"], "ok", "{out}");
        assert!(!is_open(&d, s.id), "{out}");
    })
    .await;
}
