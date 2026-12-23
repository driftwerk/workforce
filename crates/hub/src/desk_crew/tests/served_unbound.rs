//! A boss on another hub at Act fully, as a local boss is since #279: each
//! request of a session it runs is decided by its own model, one decision
//! call made on its own hub (here, the link it goes up), and nothing is
//! allowed for it by default. What it decides is done as it, recorded with
//! its reason naming its hub; a call that fails is tried once more (unless
//! its hub's code says that changes nothing), then decided again after a
//! wait, and only one that keeps failing is the person's; and what it
//! decided is dropped once it is no longer its to decide. This engine
//! judges all of it, as it acts.

use super::served::native;
use super::*;
use workforce_desk::decision::{How, Need};

use super::super::served::{budget_of, ServedCall, ServedStatus};

const BOSS: &str = "driftwerk/allan";

fn act(budget: Option<f64>) -> Value {
    let mut a = json!({"nudge": true, "interrupt": true, "answer_sessions": true,
                       "hand_out_work": true, "resume_restart": true, "parallel": 2});
    if let Some(b) = budget {
        a["budget_usd_per_day"] = json!(b);
    }
    a
}

fn put_grant(folder: &Path, revision: i64, level: &str, sees: &str, act: Value) -> Value {
    json!({
        "grantVersion": 1, "revision": revision, "name": "Acme",
        "boss": "remote:driftwerk/allan", "level": level, "sees": sees,
        "members": [], "folders": [folder.to_string_lossy()], "act": act,
    })
}

#[test]
fn a_grant_gives_a_daily_budget_only_in_dollars_within_act_fullys_most() {
    assert_eq!(budget_of(&json!({"budget_usd_per_day": 50})), Some(5000));
    assert_eq!(budget_of(&json!({"budget_usd_per_day": 0.004})), Some(1));
    for bad in [
        json!({}),
        json!({"budget_usd_per_day": 0}),
        json!({"budget_usd_per_day": -5}),
        json!({"budget_usd_per_day": "50"}),
        json!({"budget_usd_per_day": 1e12}),
    ] {
        assert_eq!(budget_of(&bad), None, "{bad}");
    }
}

fn pre(command: &str) -> Value {
    pre_in("default", command)
}

/// A PreToolUse hook of a session running in permission `mode`.
fn pre_in(mode: &str, command: &str) -> Value {
    json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "permission_mode": mode,
        "tool_use_id": uuid::Uuid::new_v4().to_string(),
        "tool_input": {"command": command}})
}

fn ask(url: &str, command: &str) -> tokio::task::JoinHandle<Value> {
    let url = url.to_string();
    let body = json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash",
        "tool_input": {"command": command}});
    tokio::spawn(async move { hook(&url, body).await })
}

async fn pending(d: &Desk, s: uuid::Uuid, command: &str) -> uuid::Uuid {
    eventually(command, async || {
        d.view(s).unwrap().pending.filter(|p| p.detail == command)
    })
    .await
    .id
}

/// The next `decide` frame sent up, soon.
async fn decide_frame(rx: &mut tokio::sync::mpsc::Receiver<Value>) -> Value {
    loop {
        let f = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("a decide frame")
            .expect("open");
        if f["type"] == "decide" {
            return f;
        }
    }
}

/// The boss's decision `which` picks, once it is kept.
async fn decided(
    d: &Desk,
    which: impl Fn(&workforce_desk::decision::BossDecision) -> bool,
) -> workforce_desk::decision::BossDecision {
    let which = &which;
    eventually("the boss's decision, kept", async || {
        d.store()
            .decisions_since(BOSS, chrono::DateTime::UNIX_EPOCH, 50)
            .await
            .unwrap()
            .into_iter()
            .find(which)
    })
    .await
}

/// One decision call whose model fails, tried once more and failing again.
async fn fail_round(
    crew: &CrewHub,
    up: &crate::desk_crew::remote_decide::DecideUp,
    rx: &mut tokio::sync::mpsc::Receiver<Value>,
) {
    for _ in 0..2 {
        let f = decide_frame(rx).await;
        crew.decided(
            up,
            &json!({"type": "decided", "linkId": f["linkId"], "decideId": f["decideId"],
                    "error": "its model failed"}),
        );
    }
}

fn answer(frame: &Value, text: &str) -> Value {
    json!({"type": "decided", "linkId": frame["linkId"], "decideId": frame["decideId"], "text": text})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_boss_at_act_fully_decides_each_request_on_its_own_hub_and_nothing_by_default() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_desk, crew, d, llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"act\"\n",
            &[],
        )
        .await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: dir.path().to_path_buf(),
            ..Default::default()
        });
        let acme_api = dir.path().join("acme-api");
        std::fs::create_dir_all(&acme_api).unwrap();
        let mine = new_session(&d, dir.path(), "acme-web").await;
        let item = workforce_desk::session_item(mine.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        let put = |revision, level: &'static str, sees: &'static str, act: Value| {
            let d = d.clone();
            let body = put_grant(&acme_api, revision, level, sees, act);
            async move {
                let (code, out) = native(&d, "PUT", "/api/desk/grants/acme", body).await;
                assert_eq!(code, StatusCode::OK, "{out}");
            }
        };
        // At Act, Allan starts a session: it runs it.
        put(1, "act", "everything", act(Some(50.0))).await;
        let r = crew
            .serve_crew(
                ServedCall {
                    tool: "crew.start_session".into(),
                    input: json!({"folder": acme_api.to_string_lossy(), "goal": "Ship the fix",
                                  "engine": "claude", "reason": "Next up."}),
                    boss: super::served::allan(),
                    link_id: Some("link-acme".into()),
                    call_id: Some(uuid::Uuid::new_v4().to_string()),
                    ceiling: None,
                    outside: Some(crate::desk_crew::served::SERVED_UNSAID.to_string()),
                },
                "acme",
            )
            .await;
        assert_eq!(r.status, ServedStatus::Ok, "{:?}", r.body);
        let started = eventually("Allan's session", async || {
            d.charges()
                .into_iter()
                .find(|c| c.boss == BOSS)
                .map(|c| c.session)
        })
        .await;
        let url = hook_url(dir.path(), started).await;
        let decision = |v: &Value| v["hookSpecificOutput"]["permissionDecision"].clone();

        // Below Act fully nothing of it is unbound: a call Desk doesn't
        // judge safe is refused before it runs.
        crew.read_spent_today(&crew.overseers()).await;
        assert!(crew.served_full(BOSS).is_none());
        let said = hook(&url, pre("git push --force origin main")).await;
        assert_eq!(decision(&said), "deny", "{said}");

        // At Act fully, but no budget, or Sees that hide what it asks: not
        // in force.
        put(2, "full", "everything", act(None)).await;
        crew.read_spent_today(&crew.overseers()).await;
        assert!(crew.served_full(BOSS).is_none());
        put(3, "full", "status", act(Some(50.0))).await;
        crew.read_spent_today(&crew.overseers()).await;
        assert!(crew.served_full(BOSS).is_none());

        // In force: it names nowhere to ship, so Desk judges nothing safe on
        // its account; what isn't is asked, never allowed by Desk.
        put(4, "full", "everything", act(Some(50.0))).await;
        crew.read_spent_today(&crew.overseers()).await;
        let full = crew.served_full(BOSS).expect("unbound");
        assert!(full.unbound && !full.anywhere && full.repos.is_empty());
        assert!(d.boss_unbound(BOSS));
        let said = hook(&url, pre("git push --force origin main")).await;
        assert_eq!(decision(&said), "ask", "{said}");
        let said = hook(&url, pre_in("auto", "git push --force origin main")).await;
        assert_eq!(decision(&said), "ask", "{said}");
        // In a mode that asks nothing, an asked call might run unasked: it
        // is refused there, as below Act fully.
        for mode in ["bypassPermissions", "acceptEdits", "someNewMode"] {
            let said = hook(&url, pre_in(mode, "git push --force origin main")).await;
            assert_eq!(decision(&said), "deny", "{mode}: {said}");
        }
        // Nor in a hook that says no mode: the one its last said isn't taken.
        let mut unsaid = pre("git push --force origin main");
        unsaid.as_object_mut().unwrap().remove("permission_mode");
        let said = hook(&url, unsaid).await;
        assert_eq!(decision(&said), "deny", "{said}");
        let said = hook(&url, pre("git push --force origin main")).await;
        assert_eq!(decision(&said), "ask", "{said}");

        // Its hub not connected: its request can't be decided, and is the
        // person's, said in a decision row.
        let asked = ask(&url, "git push origin main");
        let a0 = pending(&d, started, "git push origin main").await;
        // Nor does a turn of its own allow it besides its decision call.
        let r = crew
            .serve_crew(
                ServedCall {
                    tool: "crew.approve".into(),
                    input: json!({"session_id": started, "approval_id": a0, "reason": "Ship."}),
                    boss: super::served::allan(),
                    link_id: Some("link-acme".into()),
                    call_id: Some(uuid::Uuid::new_v4().to_string()),
                    ceiling: None,
                    outside: Some(crate::desk_crew::served::SERVED_UNSAID.to_string()),
                },
                "acme",
            )
            .await;
        assert_eq!(r.status, ServedStatus::Refused, "{:?}", r.body);
        assert!(d.view(started).unwrap().pending.is_some_and(|p| p.id == a0));
        // Its decision call fails and the request is left to the person,
        // said in a row: waited on as such. The session reads as waiting on
        // the person sooner (its badge says the boss isn't connected), so
        // that says nothing of the row.
        let left = decided(&d, |r| r.need_ref == Some(a0.to_string())).await;
        assert!(d.view(started).unwrap().waits_on_you.is_some());
        assert_eq!(left.how, How::Escalated);
        assert!(left.why.contains("isn't connected"), "{}", left.why);
        assert!(
            left.what.contains("(by allan on driftwerk)"),
            "{}",
            left.what
        );
        d.decide(started, a0, workforce_desk::model::Decision::Deny, None)
            .unwrap();
        let _ = asked.await;

        // Its link up: the request goes up whole, fenced as the session's
        // words, and its model's ALLOW is done as Allan, recorded naming its
        // hub.
        let link = uuid::Uuid::new_v4();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let up = crew.decide_up(vec![(link, BOSS.into(), "acme".into())], tx);
        let _connected = crew.remote_up(vec![BOSS.into()]);
        let asked = ask(&url, "git push --force origin main");
        let a1 = pending(&d, started, "git push --force origin main").await;
        let f = decide_frame(&mut rx).await;
        assert_eq!(f["linkId"], json!(link));
        let prompt = f["prompt"].as_str().unwrap();
        assert!(prompt.starts_with(super::super::decide::MARK), "{prompt}");
        assert!(prompt.contains("git push --force origin main"), "{prompt}");
        assert!(prompt.contains("Ship the fix"), "{prompt}");
        crew.decided(&up, &answer(&f, "ALLOW: the fix is ready to ship"));
        let answered = asked.await.unwrap();
        assert_eq!(
            answered["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "{answered}"
        );
        // Kept once done: the session may hear its answer first.
        let row = decided(&d, |r| {
            r.need == Need::Approval && r.need_ref == Some(a1.to_string())
        })
        .await;
        assert!(row.what.contains("allan on driftwerk"), "{}", row.what);
        assert!(row.why.contains("the fix is ready to ship"), "{}", row.why);
        assert_eq!(row.session, Some(started));

        // DENY, with what to do instead: the session hears why.
        let asked = ask(&url, "rm -rf target");
        pending(&d, started, "rm -rf target").await;
        let f = decide_frame(&mut rx).await;
        crew.decided(
            &up,
            &answer(&f, "DENY: it isn't needed\nINSTEAD: run cargo clean"),
        );
        let answered = asked.await.unwrap();
        let behaviour = &answered["hookSpecificOutput"]["decision"];
        assert_eq!(behaviour["behavior"], "deny", "{answered}");
        assert!(
            behaviour["message"]
                .as_str()
                .unwrap_or_default()
                .contains("cargo clean"),
            "{answered}"
        );

        // Its model fails twice: tried once more, then decided again after
        // a wait, never the person's for that.
        let asked = ask(&url, "make release");
        let a3 = pending(&d, started, "make release").await;
        fail_round(&crew, &up, &mut rx).await;
        let f = decide_frame(&mut rx).await;
        assert_eq!(d.view(started).unwrap().waits_on_you, None);
        assert!(d.view(started).unwrap().pending.is_some_and(|p| p.id == a3));
        crew.decided(&up, &answer(&f, "ALLOW: release it"));
        let answered = asked.await.unwrap();
        assert_eq!(
            answered["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "{answered}"
        );

        // Its hub holds it for its pace, as its code says: not asked again
        // at once, whatever its words, and decided again after a wait.
        let asked = ask(&url, "make docs");
        let a5 = pending(&d, started, "make docs").await;
        let f = decide_frame(&mut rx).await;
        crew.decided(
            &up,
            &json!({"type": "decided", "linkId": f["linkId"], "decideId": f["decideId"],
                    "error": "words that say nothing of a pace", "code": "paced"}),
        );
        let f = decide_frame(&mut rx).await;
        assert!(d.view(started).unwrap().waits_on_you.is_none());
        assert!(d.view(started).unwrap().pending.is_some_and(|p| p.id == a5));
        crew.decided(&up, &answer(&f, "ALLOW: docs"));
        let answered = asked.await.unwrap();
        assert_eq!(
            answered["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "{answered}"
        );

        // Failing each time it is decided again, it is the person's at last:
        // on its boss's hub they hear of it only as their ask.
        let asked = ask(&url, "make bundle");
        let a6 = pending(&d, started, "make bundle").await;
        for _ in 0..crate::desk_crew::decide::RETRIES {
            fail_round(&crew, &up, &mut rx).await;
        }
        eventually("left to the person", async || {
            d.view(started)
                .unwrap()
                .waits_on_you
                .is_some()
                .then_some(())
        })
        .await;
        assert!(d.view(started).unwrap().pending.is_some_and(|p| p.id == a6));
        eventually(
            "no longer its decision call's, so it is raised",
            async || (!crew.undecided.lock().contains_key(&a6)).then_some(()),
        )
        .await;
        d.decide(started, a6, workforce_desk::model::Decision::Deny, None)
            .unwrap();
        let _ = asked.await;

        // Turned down to Act while its call is out: what it decided isn't
        // done, and the request stays the person's.
        let asked = ask(&url, "git tag v1");
        let a4 = pending(&d, started, "git tag v1").await;
        let f = decide_frame(&mut rx).await;
        put(5, "act", "everything", act(Some(50.0))).await;
        assert!(crew.served_full(BOSS).is_none());
        crew.decided(&up, &answer(&f, "ALLOW: tag it"));
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(d.view(started).unwrap().pending.is_some_and(|p| p.id == a4));
        assert!(!asked.is_finished());
        d.decide(started, a4, workforce_desk::model::Decision::Deny, None)
            .unwrap();
        let _ = asked.await;

        // Back at Act fully, then Stop while its decision call is out: its
        // ALLOW, come after, isn't done; the request stays the person's, and
        // nothing is its to decide.
        put(6, "full", "everything", act(Some(50.0))).await;
        crew.read_spent_today(&crew.overseers()).await;
        assert!(crew.served_full(BOSS).is_some());
        let asked = ask(&url, "git push origin v1");
        let a6 = pending(&d, started, "git push origin v1").await;
        let f = decide_frame(&mut rx).await;
        let (code, _) = native(
            &d,
            "POST",
            "/api/desk/bosses/stop",
            json!({"group": "acme", "from": "desk"}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert!(crew.served_full(BOSS).is_none());
        assert!(!d.boss_unbound(BOSS));
        // Stop let go of the session: no boss runs it, so what it waits on
        // is the person's.
        assert!(
            d.charge_of(started).is_none_or(|c| !c.live()),
            "Stop let go of it"
        );
        crew.decided(&up, &answer(&f, "ALLOW: push the tag"));
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(d.view(started).unwrap().pending.is_some_and(|p| p.id == a6));
        assert!(!asked.is_finished(), "nothing was done for it");
        let rows = d
            .store()
            .decisions_since(BOSS, chrono::DateTime::UNIX_EPOCH, 50)
            .await
            .unwrap();
        assert!(
            !rows.iter().any(|r| r.need_ref == Some(a6.to_string())),
            "no decision of the boss's for it: {rows:?}"
        );
        // Its answer, sent again, finds nothing waiting for it.
        crew.decided(&up, &answer(&f, "ALLOW: push the tag"));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(d.view(started).unwrap().pending.is_some_and(|p| p.id == a6));
        // Nor is anything asked of the boss while stopped, through a whole
        // sweep (this can't tell Stop from a request asked once only, but
        // no decide frame of any kind goes up).
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(2500),
                decide_frame(&mut rx)
            )
            .await
            .is_err(),
            "asked again while stopped"
        );
        d.decide(started, a6, workforce_desk::model::Decision::Deny, None)
            .unwrap();
        let _ = asked.await;

        // This hub's own boss's model was never asked to decide for Allan.
        let mine = llm
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| String::from_utf8_lossy(&r.body).contains(super::super::decide::MARK))
            .count();
        assert_eq!(mine, 0);
        drop(up);
    })
    .await;
}

/// The read after a decision of its overlaps the sync's: the one begun
/// before a call was counted ends last, and never puts it back at Act fully
/// past its budget.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_read_of_a_remote_bosss_spend_never_undoes_a_newer_one() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_desk, crew, d, _llm) = overseeing_at(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"act\"\n",
            &[],
            HOURLY,
        )
        .await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: dir.path().to_path_buf(),
            ..Default::default()
        });
        let acme_api = dir.path().join("acme-api");
        std::fs::create_dir_all(&acme_api).unwrap();
        let mine = new_session(&d, dir.path(), "acme-web").await;
        let item = workforce_desk::session_item(mine.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        let body = put_grant(&acme_api, 1, "full", "everything", act(Some(50.0)));
        let (code, out) = native(&d, "PUT", "/api/desk/grants/acme", body).await;
        assert_eq!(code, StatusCode::OK, "{out}");
        crew.read_spent_today(&crew.overseers()).await;
        assert!(crew.served_full(BOSS).is_some(), "nothing spent yet");

        let late = crew.served_spent_read(BOSS).await;
        super::act_fully_budget::spent(&d, mine.id, workforce_desk::ledger::Billing::Key, 60.0)
            .await;
        crew.read_served_spent(BOSS).await;
        assert!(crew.served_full(BOSS).is_none(), "spent");
        crew.keep_served_spent(BOSS, late);
        assert!(
            crew.served_full(BOSS).is_none(),
            "still spent once the older read ends"
        );
    })
    .await;
}

/// A request given to a remote boss below Act fully, still open past its
/// time once the boss acts fully, isn't left to the person: its decision
/// call has it now, and decides it.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_given_before_act_fully_isnt_left_to_the_person_once_it_is_in_force() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_desk, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"act\"\n",
            &[],
        )
        .await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: dir.path().to_path_buf(),
            ..Default::default()
        });
        let acme_api = dir.path().join("acme-api");
        std::fs::create_dir_all(&acme_api).unwrap();
        let mine = new_session(&d, dir.path(), "acme-web").await;
        let item = workforce_desk::session_item(mine.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        let put = |revision, level: &'static str| {
            let d = d.clone();
            let body = put_grant(&acme_api, revision, level, "everything", act(Some(50.0)));
            async move {
                let (code, out) = native(&d, "PUT", "/api/desk/grants/acme", body).await;
                assert_eq!(code, StatusCode::OK, "{out}");
            }
        };
        put(1, "act").await;
        let r = crew
            .serve_crew(
                ServedCall {
                    tool: "crew.start_session".into(),
                    input: json!({"folder": acme_api.to_string_lossy(), "goal": "Ship the fix",
                                  "engine": "claude", "reason": "Next up."}),
                    boss: super::served::allan(),
                    link_id: Some("link-acme".into()),
                    call_id: Some(uuid::Uuid::new_v4().to_string()),
                    ceiling: None,
                    outside: Some(crate::desk_crew::served::SERVED_UNSAID.to_string()),
                },
                "acme",
            )
            .await;
        assert_eq!(r.status, ServedStatus::Ok, "{:?}", r.body);
        let started = eventually("Allan's session", async || {
            d.charges()
                .into_iter()
                .find(|c| c.boss == BOSS)
                .map(|c| c.session)
        })
        .await;
        let url = hook_url(dir.path(), started).await;
        let asked = ask(&url, "cargo build --release");
        let a = pending(&d, started, "cargo build --release").await;
        let mut offered = HashMap::new();
        eventually("the request given to Allan", async || {
            let o = crew.owed_remote("acme", &super::served::allan(), &mut offered);
            (!o.is_empty()).then_some(())
        })
        .await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let up = crew.decide_up(vec![(uuid::Uuid::new_v4(), BOSS.into(), "acme".into())], tx);
        put(2, "full").await;
        crew.read_spent_today(&crew.overseers()).await;
        assert!(d.boss_unbound(BOSS));
        let _up = crew.remote_up(vec![BOSS.into()]);
        crew.overseers();
        for o in offered.values_mut() {
            o.at -= crate::desk_crew::served::LEFT_AFTER;
        }
        assert!(crew
            .owed_remote("acme", &super::served::allan(), &mut offered)
            .is_empty());
        assert!(offered.values().all(|o| !o.left), "{offered:?}");
        assert!(d.view(started).unwrap().pending.is_some_and(|p| p.id == a));
        let f = decide_frame(&mut rx).await;
        assert!(
            f["prompt"]
                .as_str()
                .unwrap()
                .contains("cargo build --release"),
            "{f}"
        );
        crew.decided(&up, &answer(&f, "ALLOW: build it"));
        let answered = asked.await.unwrap();
        assert_eq!(
            answered["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "{answered}"
        );
    })
    .await;
}
