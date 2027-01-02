//! The relay (remote bosses, RB3): Sarah, Acme's boss on the Mac, reaches
//! Acme's sessions on devbox through Desk's native side (stood in for here
//! by a poller), and devbox decides each call under its own grant.

use super::*;
use workforce_desk::grant::BossRef;

use super::super::relay::{RelayAnswer, RelayCall};
use super::super::served::ServedStatus;

const SARAH: &str = "[oversight]\nenabled = true\ngroup = \"acme\"\nlevel = \"act\"\n\
    [oversight.act]\ninterrupt = true\n";

async fn post(app: &axum::Router, uri: &str, bearer: &str, body: Value) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The hub's own token, as Desk's native side holds it.
struct HubToken;

#[async_trait::async_trait]
impl Authorize for HubToken {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Ok(None)
    }
    fn is_hub_token(&self, _: &HeaderMap) -> bool {
        true
    }
}

async fn put_grant(d: &Desk, boss: &str, members: &[uuid::Uuid]) {
    let app = workforce_desk::sessions_router(d.clone(), Arc::new(HubToken));
    let res = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/desk/grants/acme")
                .header("authorization", "Bearer hub")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"grantVersion": 1, "revision": 1, "name": "Acme", "boss": boss,
                           "level": "act", "sees": "replies", "members": members,
                           "act": {"interrupt": true}})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

/// On devbox: what the home relays is decided under devbox's grant, for
/// the home's own boss alone, each call once.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_serves_the_homes_boss_its_grant_names_and_nothing_else() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        // devbox runs no agents of its own that oversee.
        let (_any, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = false\n",
            &[],
        )
        .await;
        let s = new_session(&d, dir.path(), "acme-api").await;
        let item = workforce_desk::session_item(s.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        put_grant(&d, "local:sarah", &[s.id]).await;
        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let token = crew.state.auth_token.clone();
        let call = |boss: &str, id: &str| {
            json!({"group": "acme", "tool": "crew.overview", "input": {}, "boss": boss,
                   "linkId": "home-relay", "id": id, "level": "act", "act": {"interrupt": true}})
        };

        let (code, out) = post(
            &app,
            "/api/desk/crew/served",
            &token,
            call("local:sarah", "c-1"),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{out}");
        assert_eq!(out["status"], "ok", "{out}");
        assert!(out["body"]["sessions"]
            .as_str()
            .unwrap()
            .contains(&s.id.to_string()));

        // Another boss than the grant's, or one on another hub, is not.
        let (_, out) = post(
            &app,
            "/api/desk/crew/served",
            &token,
            call("local:mia", "c-2"),
        )
        .await;
        assert_eq!(out["status"], "refused", "{out}");
        let (code, _) = post(
            &app,
            "/api/desk/crew/served",
            &token,
            call("remote:driftwerk/sarah", "c-3"),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        // Its link and id are always said.
        let mut no_id = call("local:sarah", "");
        no_id["id"] = json!(" ");
        let (code, _) = post(&app, "/api/desk/crew/served", &token, no_id).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        // Only with the hub's own token, from its header.
        let (code, _) = post(
            &app,
            "/api/desk/crew/served",
            "not-it",
            call("local:sarah", "c-4"),
        )
        .await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _) = post(
            &app,
            &format!("/api/desk/crew/relay/{}", uuid::Uuid::new_v4()),
            "not-it",
            json!({"ok": {}}),
        )
        .await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _) = post(
            &app,
            &format!("/api/desk/crew/served?token={token}"),
            &token,
            call("local:sarah", "c-5"),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);

        // The home's own level is the most it does there: at Watch it does
        // nothing, whatever the grant says.
        let mut watching = call("local:sarah", "c-6");
        watching["tool"] = json!("crew.interrupt");
        watching["input"] = json!({"session_id": s.id, "reason": "Loops."});
        watching["level"] = json!("watch");
        let (_, out) = post(&app, "/api/desk/crew/served", &token, watching).await;
        assert_eq!(out["status"], "refused", "{out}");
        // Only on the home's relay link, and only with the level said.
        let mut other_link = call("local:sarah", "c-7");
        other_link["linkId"] = json!("link-of-mine");
        let (code, _) = post(&app, "/api/desk/crew/served", &token, other_link).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let mut no_level = call("local:sarah", "c-8");
        no_level.as_object_mut().unwrap().remove("level");
        let (code, _) = post(&app, "/api/desk/crew/served", &token, no_level).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);

        // The same call sent again is never done twice.
        let (_, first) = post(
            &app,
            "/api/desk/crew/served",
            &token,
            call("local:sarah", "c-9"),
        )
        .await;
        let (_, again) = post(
            &app,
            "/api/desk/crew/served",
            &token,
            call("local:sarah", "c-9"),
        )
        .await;
        assert_eq!(first["status"], "ok");
        assert_eq!(again["body"]["again"], json!(true), "{again}");
    })
    .await;
}

/// On devbox: a relayed call may say what the home's boss's turn had read
/// (`outside`), and is taken with it as without; what it says is kept with
/// the boss's words (`tests/served.rs`).
#[tokio::test(flavor = "multi_thread")]
async fn a_relayed_call_is_taken_saying_what_the_homes_boss_had_read() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_any, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = false\n",
            &[],
        )
        .await;
        let s = new_session(&d, dir.path(), "acme-api").await;
        let item = workforce_desk::session_item(s.id);
        d.change_layout(|l| l.create("acme", "Acme", std::slice::from_ref(&item), None))
            .await
            .unwrap();
        put_grant(&d, "local:sarah", &[s.id]).await;
        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let token = crew.state.auth_token.clone();
        for (id, outside) in [("o-1", None), ("o-2", Some(json!("web.fetch")))] {
            let mut call = json!({"group": "acme", "tool": "crew.overview", "input": {},
                   "boss": "local:sarah", "linkId": "home-relay", "id": id,
                   "level": "act", "act": {"interrupt": true}});
            if let Some(o) = outside {
                call["outside"] = o;
            }
            let (code, out) = post(&app, "/api/desk/crew/served", &token, call).await;
            assert_eq!(code, StatusCode::OK, "{out}");
            assert_eq!(out["status"], "ok", "{out}");
        }
    })
    .await;
}

/// On the Mac: Sarah's calls on devbox's sessions go to Desk's native side
/// and come back as devbox answered them; nothing of them is done here,
/// and nothing outside Acme is sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_boss_reaches_its_groups_machine_sessions_through_desk() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (sarah, crew, d, _llm) = overseeing(dir.path(), pool, "ok", SARAH, &[]).await;
        let remote = uuid::Uuid::new_v4();
        let elsewhere = uuid::Uuid::new_v4();
        d.change_layout(|l| {
            l.create("acme", "Acme", &[format!("session:devbox/{remote}")], None)?
                .create(
                    "globex",
                    "Globex",
                    &[format!("session:devbox/{elsewhere}")],
                    None,
                )
        })
        .await
        .unwrap();
        eventually("Sarah's tools", async || {
            sarah.tools.get("crew.interrupt").map(drop)
        })
        .await;
        let tool = |name: &str| sarah.tools.get(name).unwrap();
        let interrupt = |id: String| json!({"session_id": id, "reason": "It loops."});

        // Desk isn't relaying: said at once, nothing queued.
        let r = tool("crew.interrupt")
            .execute(interrupt(format!("devbox/{remote}")))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(r.error.unwrap().contains("can't be reached"));

        // Desk's native side, standing by.
        let seen: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
        let poller = {
            let (crew, seen) = (Arc::clone(&crew), Arc::clone(&seen));
            tokio::spawn(async move {
                loop {
                    for c in crew.relay_take(Duration::from_millis(200)).await {
                        // The Mac's own takes aren't the calls this counts.
                        let takes = [
                            super::super::relayed_work::WORK_TAKE,
                            super::super::relayed_decide::TAKE,
                        ];
                        if !takes.contains(&c.tool.as_str()) {
                            seen.lock().push(c.clone());
                        }
                        let body = match c.tool.as_str() {
                            "crew.overview" => {
                                json!({"sessions": format!("[{{\"id\":\"{remote}\"}}]")})
                            }
                            _ => json!({"done": "interrupted acme-api"}),
                        };
                        assert!(crew.relay_answer(
                            c.id,
                            RelayAnswer {
                                status: ServedStatus::Ok,
                                body
                            }
                        ));
                        // Answered once: a second answer is dropped.
                        assert!(!crew.relay_answer(
                            c.id,
                            RelayAnswer {
                                status: ServedStatus::Refused,
                                body: json!({})
                            }
                        ));
                    }
                }
            })
        };
        eventually("Desk polling", async || {
            crew.relay.polled_ever().then_some(())
        })
        .await;

        let r = tool("crew.interrupt")
            .execute(interrupt(format!("devbox/{remote}")))
            .await
            .unwrap();
        assert!(r.success, "{r:?}");
        assert!(r.output["done"]
            .as_str()
            .unwrap()
            .contains("interrupted acme-api"));
        let sent = seen.lock().last().cloned().unwrap();
        assert_eq!(sent.machine, "devbox");
        assert_eq!(sent.group, "acme");
        assert_eq!(
            sent.boss,
            BossRef::Local {
                agent: "desk".into()
            }
            .key()
        );
        assert_eq!(sent.link_id, "home-relay");
        assert_eq!(sent.level, workforce_common::oversight::Level::Act);
        assert_eq!(sent.act["interrupt"], json!(true));
        assert_eq!(sent.input["session_id"], json!(remote.to_string()));
        // It says, as it is taken, how long the Mac still waits for it.
        assert!(
            (20_000..=30_000).contains(&sent.left_ms),
            "{}",
            sent.left_ms
        );
        let wire = serde_json::to_value(&sent).unwrap();
        assert_eq!(wire["leftMs"], json!(sent.left_ms), "{wire}");
        // A turn that read nothing outside says nothing of it, as a machine
        // older than saying it takes the call; one that read some says what.
        assert_eq!(sent.outside, None);
        assert!(wire.get("outside").is_none(), "{wire}");
        d.read_outside_with(Arc::new(|| {
            workforce_agent::runner::caller_content_guard().and_then(|g| g.armed())
        }));
        let guard = Arc::new(workforce_agent::security::monitor::ContentGuard::new(
            Default::default(),
        ));
        guard.returned("web.fetch", true, true, "the page");
        let r = workforce_agent::runner::with_content_guard(Some(Arc::clone(&guard)), async {
            tool("crew.interrupt")
                .execute(interrupt(format!("devbox/{remote}")))
                .await
                .unwrap()
        })
        .await;
        assert!(r.success, "{r:?}");
        let armed = seen.lock().last().cloned().unwrap();
        assert_eq!(armed.outside, guard.armed());
        assert!(armed.outside.is_some());

        // Too large to carry: refused here, nothing queued.
        let before = seen.lock().len();
        let r = tool("crew.interrupt")
            .execute(json!({"session_id": format!("devbox/{remote}"),
                            "reason": "x".repeat(300 * 1024)}))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(
            r.error.as_deref().unwrap_or_default().contains("too large"),
            "{r:?}"
        );
        // The whole call is measured, as Desk carries it: an input just under
        // the most, with the rest of the call, is over it.
        let r = tool("crew.interrupt")
            .execute(json!({"session_id": format!("devbox/{remote}"),
                            "reason": "x".repeat(256 * 1024 - 200)}))
            .await
            .unwrap();
        assert!(
            r.error.as_deref().unwrap_or_default().contains("too large"),
            "{r:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(seen.lock().len(), before);

        // The overview has devbox's part of Acme, said as devbox said it.
        let r = tool("crew.overview").execute(json!({})).await.unwrap();
        assert!(r.success, "{r:?}");
        assert_eq!(r.output["machines"][0]["machine"], "devbox", "{r:?}");
        assert!(!super::super::relay::machine_ok(".devbox"));
        let listed = r.output["machines"][0]["sessions"].as_str().unwrap();
        assert!(listed.contains(&remote.to_string()));

        // A session outside its group, or a tool not relayed, sends nothing.
        let before = seen.lock().len();
        let r = tool("crew.interrupt")
            .execute(interrupt(format!("devbox/{elsewhere}")))
            .await
            .unwrap();
        assert!(!r.success);
        let r = tool("crew.start_session")
            .execute(
                json!({"session_id": format!("devbox/{remote}"), "folder": "/x",
                            "goal": "g", "reason": "r"}),
            )
            .await
            .unwrap();
        assert!(!r.success);
        assert_eq!(seen.lock().len(), before);
        poller.abort();

        // Taken but never answered: said, in time.
        *crew.relay_wait.lock() = Duration::from_millis(300);
        let (taker, crew2) = (Arc::clone(&crew), Arc::clone(&crew));
        // Desk takes the interrupt; the Mac's own takes, queued meanwhile,
        // aren't what it waits for.
        let took = tokio::spawn(async move {
            loop {
                let got: Vec<RelayCall> = taker
                    .relay_take(Duration::from_secs(5))
                    .await
                    .into_iter()
                    .filter(|c| c.tool == "crew.interrupt")
                    .collect();
                if !got.is_empty() {
                    return got;
                }
            }
        });
        let r = tool("crew.interrupt")
            .execute(interrupt(format!("devbox/{remote}")))
            .await
            .unwrap();
        assert!(!r.success);
        // Desk took it: it may have been done, so it isn't said unreached.
        let said = r.error.unwrap();
        assert!(said.contains("outcome isn't known"), "{said}");
        // Its late answer goes nowhere.
        let late = took.await.unwrap();
        assert_eq!(late.len(), 1);
        assert!(!crew2.relay_answer(
            late[0].id,
            RelayAnswer {
                status: ServedStatus::Ok,
                body: json!({})
            }
        ));
    })
    .await;
}

async fn get(app: &axum::Router, uri: &str, bearer: &str) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// On the Mac: each machine is to hold, for Acme's boss here, a grant
/// naming it `local:<agent>` with exactly its level, switches and Sees
/// here and only that machine's Acme sessions; a group with no boss of
/// its own gets none, and nothing is ever wider than the boss's own.
#[tokio::test(flavor = "multi_thread")]
async fn each_machine_is_to_hold_its_own_sessions_of_the_group_at_the_bosss_own_settings() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (sarah, crew, d, _llm) = overseeing(dir.path(), pool, "ok", SARAH, &[]).await;
        let (a, b, c) = (
            uuid::Uuid::from_u128(1),
            uuid::Uuid::from_u128(2),
            uuid::Uuid::from_u128(3),
        );
        let (other, loose) = (uuid::Uuid::from_u128(4), uuid::Uuid::from_u128(5));
        let here = new_session(&d, dir.path(), "acme-web").await;
        d.change_layout(|l| {
            l.create(
                "acme",
                "Acme",
                &[
                    format!("session:devbox/{b}"),
                    format!("session:devbox/{a}"),
                    workforce_desk::session_item(here.id),
                    format!("session:atlas/{c}"),
                ],
                None,
            )?
            .create(
                "globex",
                "Globex",
                &[format!("session:devbox/{other}")],
                None,
            )
        })
        .await
        .unwrap();
        d.change_layout(|l| {
            let mut l = l.clone();
            l.ungrouped.items.push(format!("session:devbox/{loose}"));
            Ok(l)
        })
        .await
        .unwrap();
        eventually("Acme's boss", async || {
            crew.overseer_named("desk").map(drop)
        })
        .await;

        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let token = crew.state.auth_token.clone();
        eventually("the grants", async || {
            crew.machine_grants(true, false).map(drop)
        })
        .await;
        let (code, w) = get(&app, "/api/desk/machine-grants", &token).await;
        assert_eq!(code, StatusCode::OK, "{w}");
        assert_eq!(w["grantVersion"], 1);
        let devbox = &w["machines"]["devbox"];
        let grants = devbox["grants"].as_array().unwrap();
        assert_eq!(grants.len(), 1, "Globex has no boss of its own: {w}");
        assert_eq!(grants[0]["group"], "acme");
        assert_eq!(grants[0]["agent"], "desk");
        let g = &grants[0]["grant"];
        assert_eq!(g["boss"], "local:desk");
        assert_eq!(g["level"], "act");
        assert_eq!(g["sees"], "everything");
        assert_eq!(g["members"], json!([a, b]), "devbox's Acme sessions alone");
        assert_eq!(g["act"]["interrupt"], json!(true));
        assert_eq!(g["act"]["parallel"], json!(4));
        assert!(g["act"].get("budget_usd_per_day").is_none());
        assert_eq!(
            (&g["folders"], &g["repos"], &g["recall"]),
            (&json!([]), &json!([]), &json!(false))
        );
        for never in ["resume", "hours", "revision", "leaving"] {
            assert!(g.get(never).is_none(), "{never}: {g}");
        }
        assert_eq!(devbox["listed"], json!([a, b, other, loose]));
        assert_eq!(
            w["machines"]["atlas"]["grants"][0]["grant"]["members"],
            json!([c])
        );
        // What it says is a grant the machine takes, once given a revision.
        let mut put = g.clone();
        put["revision"] = json!(1);
        serde_json::from_value::<workforce_desk::grant::GrantPut>(put).unwrap();

        // The boss's own settings are the grant's: Watch here, Watch there.
        write_config(
            &sarah,
            "[oversight]\nenabled = true\ngroup = \"acme\"\nlevel = \"watch\"\n",
        );
        eventually("Acme's boss watching", async || {
            (crew.machine_grants(true, false).unwrap().machines["devbox"].grants[0].grant["level"]
                == "watch")
                .then_some(())
        })
        .await;
        // Taken off the group: no grant is wanted for it anywhere.
        write_config(&sarah, "[oversight]\nenabled = false\n");
        eventually("Acme without a boss", async || {
            crew.machine_grants(true, false)
                .is_some_and(|w| w.machines.values().all(|m| m.grants.is_empty()))
                .then_some(())
        })
        .await;

        // Only with the hub's own token, from its header.
        let (code, _) = get(&app, "/api/desk/machine-grants", "not-it").await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _) = get(
            &app,
            &format!("/api/desk/machine-grants?token={token}"),
            &token,
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
    })
    .await;
}

/// A group whose boss is on another hub is that boss's: no grant naming
/// a boss here is wanted for it, whoever oversees it here.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_bossed_from_another_hub_is_never_wanted_for_a_boss_here() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_sarah, crew, d, _llm) = overseeing(dir.path(), pool, "ok", SARAH, &[]).await;
        let remote = uuid::Uuid::new_v4();
        d.change_layout(|l| l.create("acme", "Acme", &[format!("session:devbox/{remote}")], None))
            .await
            .unwrap();
        eventually("Acme's boss", async || {
            crew.overseer_named("desk").map(drop)
        })
        .await;
        eventually("the grants", async || {
            crew.machine_grants(true, false).map(drop)
        })
        .await;
        assert_eq!(
            crew.machine_grants(true, false).unwrap().machines["devbox"]
                .grants
                .len(),
            1
        );
        put_grant(&d, "remote:driftwerk/allan", &[]).await;
        assert!(crew.machine_grants(true, false).unwrap().machines["devbox"]
            .grants
            .is_empty());
    })
    .await;
}

/// Act fully here is never carried to a machine yet: each machine would
/// count its own spend against the whole budget. The grant acts within
/// Desk, with no budget and nothing to ship from, in force here or not.
#[tokio::test(flavor = "multi_thread")]
async fn act_fully_here_is_act_fully_on_a_machine_with_its_one_budget() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let full = "[oversight]\nenabled = true\ngroup = \"acme\"\nlevel = \"full\"\n\
                    [oversight.full]\nrepos = [\"acme/acme-web\"]\nbudget_usd_per_day = 25\n";
        let (sarah, crew, d, _llm) = overseeing(dir.path(), pool, "ok", full, &[]).await;
        let remote = uuid::Uuid::new_v4();
        d.change_layout(|l| l.create("acme", "Acme", &[format!("session:devbox/{remote}")], None))
            .await
            .unwrap();
        eventually("Acme's boss", async || {
            crew.overseer_named("desk").map(drop)
        })
        .await;
        let wanted =
            async || eventually("the grants", async || crew.machine_grants(true, false)).await;
        // Act fully as chosen, even before today's spend is read: whether
        // it is in force is each take's to say, so the grant isn't
        // rewritten (and the person asked again) as that changes.
        let w = wanted().await;
        let g = &w.machines["devbox"].grants[0].grant;
        assert_eq!(g["level"], "full", "{g}");
        assert_eq!(g["act"]["budget_usd_per_day"], 25.0);
        // Read: Act fully, with its budget, which the machines count once
        // with this computer.
        crew.read_spent_today(&crew.overseers()).await;
        assert_eq!(
            crew.level_now("desk", &crew.overseer_named("desk").unwrap().1)
                .0,
            workforce_common::oversight::Level::Full,
            "in force here"
        );
        let w = wanted().await;
        let wg = &w.machines["devbox"].grants[0];
        assert_eq!(wg.grant["level"], "full", "{}", wg.grant);
        assert_eq!(wg.grant["act"]["budget_usd_per_day"], 25.0);
        assert_eq!(
            wg.grant["repos"],
            json!([]),
            "Act fully ships nowhere from a grant"
        );
        assert!(
            wg.agent_since.is_some(),
            "this computer says when Sarah was made"
        );
        assert!(serde_json::from_value::<workforce_desk::grant::GrantPut>({
            let mut g = wg.grant.clone();
            g["revision"] = json!(1);
            g
        })
        .is_ok());
        // With no budget set here, the most Act fully allows.
        let none = "[oversight]\nenabled = true\ngroup = \"acme\"\nlevel = \"full\"\n";
        write_config(&sarah, none);
        let w = eventually("no budget", async || {
            crew.machine_grants(true, false).filter(|w| {
                w.machines["devbox"].grants[0].grant["act"]["budget_usd_per_day"]
                    == workforce_common::oversight::MAX_FULL_BUDGET_USD
            })
        })
        .await;
        assert_eq!(w.machines["devbox"].grants[0].grant["level"], "full");
    })
    .await;
}

/// Before this hub has read its agents, it says nothing of what machines
/// should hold, so Desk takes nothing off them.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_said_of_machine_grants_before_the_bosses_are_read() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let state = hub(&[]);
        let d = desk(pool, dir.path()).await;
        let crew = CrewHub::start(state, d, FAST, CancellationToken::new());
        assert!(crew.machine_grants(true, false).is_none());
        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let token = crew.state.auth_token.clone();
        let (code, _) = get(&app, "/api/desk/machine-grants", &token).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    })
    .await;
}

/// At home: a job held by a session here or on a machine is one job, an
/// approval relayed to the machine carries the jobs held here, and a
/// relayed order is never settled as unsent for carrying no line message.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_held_here_or_on_a_machine_is_one_job_and_an_approval_there_carries_the_jobs() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let raw = pool.clone();
        let dir = tempfile::tempdir().unwrap();
        let nudges = "[oversight]\nenabled = true\ngroup = \"acme\"\nlevel = \"act\"\n\
            [oversight.act]\nnudge = true\nanswer_sessions = true\n";
        let (sarah, crew, d, _llm) = overseeing(dir.path(), pool, "ok", nudges, &[]).await;
        d.picture_load().await;
        let local = new_session(&d, dir.path(), "acme-api").await;
        let remote = uuid::Uuid::new_v4();
        d.change_layout(|l| {
            l.create(
                "acme",
                "Acme",
                &[
                    format!("session:devbox/{remote}"),
                    workforce_desk::session_item(local.id),
                ],
                None,
            )
        })
        .await
        .unwrap();
        eventually("Sarah's tools", async || {
            sarah.tools.get("crew.nudge").map(drop)
        })
        .await;
        let tool = |name: &str| sarah.tools.get(name).unwrap();
        let seen: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
        let poller = {
            let (crew, seen) = (Arc::clone(&crew), Arc::clone(&seen));
            tokio::spawn(async move {
                loop {
                    for c in crew.relay_take(Duration::from_millis(200)).await {
                        // The Mac's own takes aren't the calls this counts.
                        let takes = [
                            super::super::relayed_work::WORK_TAKE,
                            super::super::relayed_decide::TAKE,
                        ];
                        if !takes.contains(&c.tool.as_str()) {
                            seen.lock().push(c.clone());
                        }
                        // Devbox, without the jobs held here: the person's.
                        let answer = match c.tool == "crew.approve" && c.input.get("held_jobs").is_none() {
                            true => RelayAnswer {
                                status: ServedStatus::Refused,
                                body: json!({"error": "Not allowed: its home didn't say which jobs its sessions hold, and this looks like it can't be taken back."}),
                            },
                            false => RelayAnswer {
                                status: ServedStatus::Ok,
                                body: json!({"done": "told it"}),
                            },
                        };
                        crew.relay_answer(c.id, answer);
                    }
                }
            })
        };
        eventually("Desk polling", async || {
            crew.relay.polled_ever().then_some(())
        })
        .await;
        let release = |key: &str| json!({ "kind": "release", "target": "acme/api", "key": key });
        let nudge = |to: String, message: &str, key: &str| {
            json!({"session_id": to, "message": message, "reason": "Sam's order.",
                   "job": release(key), "irreversible": true})
        };

        // Held here: the machine's session isn't given it, and nothing goes.
        let r = tool("crew.nudge")
            .execute(nudge(
                local.id.to_string(),
                "Dispatch release 4 now.",
                "release-4",
            ))
            .await
            .unwrap();
        assert!(r.success, "{r:?}");
        let r = tool("crew.nudge")
            .execute(nudge(
                format!("devbox/{remote}"),
                "Start release 4 now.",
                "4",
            ))
            .await
            .unwrap();
        let why = r.error.unwrap_or_default();
        assert!(
            why.starts_with("Not sent: acme-api holds this job"),
            "{why}"
        );
        assert!(seen.lock().iter().all(|c| c.tool != "crew.nudge"));

        // Held on the machine: not given here.
        let r = tool("crew.nudge")
            .execute(nudge(
                format!("devbox/{remote}"),
                "Dispatch release 5 now.",
                "5",
            ))
            .await
            .unwrap();
        assert!(r.success, "{r:?}");
        let sent = seen
            .lock()
            .iter()
            .rfind(|c| c.tool == "crew.nudge")
            .cloned()
            .unwrap();
        assert!(
            sent.input.get("job").is_none(),
            "its order stays at home: {}",
            sent.input
        );
        let r = tool("crew.nudge")
            .execute(nudge(local.id.to_string(), "Start release 5 now.", "r5"))
            .await
            .unwrap();
        let why = r.error.unwrap_or_default();
        assert!(why.starts_with("Not sent: devbox's session"), "{why}");

        // An approval there carries the jobs held here and there.
        let r = tool("crew.approve")
            .execute(json!({"session_id": format!("devbox/{remote}"),
                            "approval_id": uuid::Uuid::new_v4().to_string(), "reason": "Ok."}))
            .await
            .unwrap();
        assert!(r.success, "{r:?}");
        let sent = seen
            .lock()
            .iter()
            .rfind(|c| c.tool == "crew.approve")
            .cloned()
            .unwrap();
        let held: Vec<String> = sent.input["held_jobs"]
            .as_array()
            .expect("the jobs held here")
            .iter()
            .filter_map(|a| a["jobKey"].as_str().map(str::to_string))
            .collect();
        assert!(held.contains(&"acme/api/release/4".to_string()), "{held:?}");
        assert!(held.contains(&"acme/api/release/5".to_string()), "{held:?}");
        let machine = d
            .store()
            .assignments_of("desk", true)
            .await
            .unwrap()
            .into_iter()
            .find(|a| a.machine.is_some())
            .unwrap();

        // More held here than the call carries: sent without them, and
        // devbox's refusal says why.
        let more = super::relayed_decide::holding(
            &d,
            sarah.agent_id.as_str(),
            500,
            "Dispatch release 6 now.",
            12,
        )
        .await;
        assert!(super::relayed_decide::too_many(&more));
        let r = tool("crew.approve")
            .execute(json!({"session_id": format!("devbox/{remote}"),
                            "approval_id": uuid::Uuid::new_v4().to_string(), "reason": "Ok."}))
            .await
            .unwrap();
        let why = r.error.unwrap_or_default();
        assert!(
            why.contains("Your sessions hold too many jobs that can't be undone to send with it, so devbox couldn't check it against them. It's the person's to answer."),
            "{why}"
        );
        let sent = seen
            .lock()
            .iter()
            .rfind(|c| c.tool == "crew.approve")
            .cloned()
            .unwrap();
        assert!(sent.input.get("held_jobs").is_none(), "{}", sent.input);
        poller.abort();

        // Left being sent: kept, as it carries no line message here.
        raw.get()
            .await
            .unwrap()
            .execute(
                "UPDATE boss_assignments SET state = 'sending', \
                 sent_at = now() - interval '10 minutes' WHERE id = $1",
                &[&machine.id],
            )
            .await
            .unwrap();
        eventually("the relayed order to be settled", async || {
            let a = d.store().assignment(machine.id).await.unwrap().unwrap();
            (a.state != workforce_desk::assignment::AssignmentState::Sending).then_some(a.state)
        })
        .await;
        assert_eq!(
            d.store()
                .assignment(machine.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            workforce_desk::assignment::AssignmentState::Open
        );
    })
    .await;
}

/// The main overseer: it runs no group, and messages its sessions.
const MAIN: &str = "[oversight]\nenabled = true\nlevel = \"act\"\n\
    [oversight.act]\nnudge = true\nhand_out_work = false\n";

/// The main overseer at Act fully, with a daily budget of $25.
const MAIN_FULL: &str = "[oversight]\nenabled = true\nlevel = \"full\"\n\
    [oversight.act]\nnudge = true\nhand_out_work = false\n\
    [oversight.full]\nrepos = []\nworkflows = []\nbudget_usd_per_day = 25\n";

/// `boss`'s tool `name` run with `input`, once its tools are registered:
/// a change of its config registers them again.
async fn run(boss: &AgentService, name: &str, input: Value) -> workforce_agent::tools::ToolResult {
    let tool = eventually(name, async || boss.tools.get(name)).await;
    tool.execute(input).await.unwrap()
}

/// Proposes a plan of one ticket on devbox, in `folder` there, as `boss`
/// does, and approves it.
async fn plan_on_devbox(boss: &AgentService, d: &Desk, goal: &str, folder: &str) -> uuid::Uuid {
    let tickets = json!([{"title": goal, "folder": folder}]);
    let r = run(
        boss,
        "crew.plan",
        json!({"result": super::plans::judged(), "goal": goal, "machine": "devbox", "tickets": tickets}),
    )
    .await;
    assert!(r.success, "{r:?}");
    let id: uuid::Uuid = r.output["proposed"]["plan_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    d.approve_plan(id, 1, &By::you()).await.unwrap();
    id
}

/// Plan `plan`'s ticket's session on devbox, once started.
async fn ticket_session(d: &Desk, plan: uuid::Uuid) -> String {
    eventually("its session on devbox", async || {
        let t = d.plan(plan).await.ok()?.tickets[0].ticket.ticket.clone();
        t.assignee
            .filter(|_| t.state == workforce_desk::board::TicketState::Doing)
            .map(|a| a.id)
    })
    .await
}

/// [`plan_on_devbox`], and its ticket's session there.
async fn planned_on_devbox(
    boss: &AgentService,
    d: &Desk,
    goal: &str,
    folder: &str,
) -> (uuid::Uuid, String) {
    let id = plan_on_devbox(boss, d, goal, folder).await;
    (id, ticket_session(d, id).await)
}

/// The grants the Mac says devbox should hold, once it holds `group`'s.
async fn wanted_with(crew: &CrewHub, group: &str) -> Vec<super::super::machine_grants::Wanted> {
    eventually("devbox's grants", async || {
        let w = crew.machine_grants(true, false)?;
        let g = w.machines.get("devbox")?.grants.clone();
        g.iter().any(|g| g.group == group).then_some(g)
    })
    .await
}

/// What New session's start says, as Desk carries a plan's start.
const START_FIELDS: [&str; 8] = [
    "engine", "name", "cwd", "goal", "prompt", "view", "worktree", "model",
];

/// devbox's whole listings as Desk carries them, which a test may hold.
#[derive(Default)]
struct Listings {
    shut: tokio::sync::Mutex<()>,
    /// One was asked for and waits until they aren't held.
    waiting: std::sync::atomic::AtomicBool,
}

impl Listings {
    /// Returns once they aren't held.
    async fn pass(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.waiting.store(true, SeqCst);
        let _open = self.shut.lock().await;
        self.waiting.store(false, SeqCst);
    }

    /// Holds them while what it returns is kept, one of them asked for by
    /// now: the hub asks for one only once it is through with the one before,
    /// so none answered earlier is still to be kept.
    async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
        let held = self.shut.lock().await;
        eventually("a listing held", async || {
            self.waiting
                .load(std::sync::atomic::Ordering::SeqCst)
                .then_some(())
        })
        .await;
        held
    }
}

/// [`carrying_held`], its listings never held.
fn carrying(
    crew: &Arc<CrewHub>,
    there: &Desk,
    served: &axum::Router,
    token: &str,
    carried: &Arc<parking_lot::Mutex<Vec<RelayCall>>>,
    older: bool,
) -> tokio::task::JoinHandle<()> {
    carrying_held(crew, there, served, token, carried, older, &Arc::default())
}

/// Desk's native side for devbox, as it carries each call: devbox's
/// sessions (each with the grant there that holds it, or none; none said at
/// all by an `older` Desk there), and each start as Desk sends it (its own
/// fields, a plan's start again freeing its worktree unless `older`, with
/// the session its ticket names, and a plan's grant and the call's boss when it is under one), to devbox's sessions
/// route; each crew call to devbox's served route, kept in `carried`. Its
/// listings wait while `listings` are held.
fn carrying_held(
    crew: &Arc<CrewHub>,
    there: &Desk,
    served: &axum::Router,
    token: &str,
    carried: &Arc<parking_lot::Mutex<Vec<RelayCall>>>,
    older: bool,
    listings: &Arc<Listings>,
) -> tokio::task::JoinHandle<()> {
    let listings = Arc::clone(listings);
    let (crew, there, served, token, carried) = (
        Arc::clone(crew),
        there.clone(),
        served.clone(),
        token.to_string(),
        Arc::clone(carried),
    );
    let native = super::served::native;
    tokio::spawn(async move {
        loop {
            for c in crew.relay_take(Duration::from_millis(200)).await {
                let (code, body) = match c.tool.as_str() {
                    "desk.sessions" => {
                        // Not one that asks of some sessions alone.
                        if c.input.get("ids").is_none() {
                            listings.pass().await;
                        }
                        let (code, mut listed) =
                            native(&there, "GET", "/api/desk/sessions", Value::Null).await;
                        for s in listed.as_array_mut().into_iter().flatten() {
                            if let Some(s) = s.as_object_mut().filter(|_| older) {
                                s.remove("grant");
                            }
                        }
                        (code, listed)
                    }
                    // Desk's own machines, as it answers them itself.
                    "desk.machines" => (
                        StatusCode::OK,
                        json!({"machines": [{"name": "devbox", "label": "devbox", "reached": true}]}),
                    ),
                    "desk.session_start" => {
                        let mut start: serde_json::Map<String, Value> = START_FIELDS
                            .iter()
                            .filter_map(|k| Some((k.to_string(), c.input.get(*k)?.clone())))
                            .collect();
                        if !older && c.input["free_resting"] == json!(true) {
                            start.insert("free_resting".into(), true.into());
                            if let Some(a) = c.input.get("assigned") {
                                start.insert("assigned".into(), a.clone());
                            }
                        }
                        if workforce_desk::grant::plan_of(&c.group).is_some() {
                            start.insert("group".into(), c.group.clone().into());
                            start.insert("boss".into(), c.boss.clone().into());
                        }
                        native(&there, "POST", "/api/desk/sessions", Value::Object(start)).await
                    }
                    // The Mac's own takes of their work and decisions aren't
                    // the calls a test counts.
                    t if t == super::super::relayed_work::WORK_TAKE
                        || t == super::super::relayed_decide::TAKE =>
                    {
                        let body = as_desk_posts(&c);
                        let (_, out) = post(&served, "/api/desk/crew/served", &token, body).await;
                        crew.relay_answer(c.id, serde_json::from_value(out).unwrap());
                        continue;
                    }
                    _ => {
                        carried.lock().push(c.clone());
                        let body = as_desk_posts(&c);
                        let (code, out) =
                            post(&served, "/api/desk/crew/served", &token, body).await;
                        assert_eq!(code, StatusCode::OK, "{out}");
                        crew.relay_answer(c.id, serde_json::from_value(out).unwrap());
                        continue;
                    }
                };
                let answer = match code.is_success() {
                    true => RelayAnswer {
                        status: ServedStatus::Ok,
                        body,
                    },
                    false => RelayAnswer {
                        status: ServedStatus::Refused,
                        body: match body.get("holder").filter(|h| !older && h.is_string()) {
                            Some(h) => {
                                json!({"error": body["error"], "code": body["code"], "holder": h})
                            }
                            None => json!({"error": body["error"], "code": body["code"]}),
                        },
                    },
                };
                crew.relay_answer(c.id, answer);
            }
        }
    })
}

/// Call `c` as Desk's native side posts it to the machine's served route.
fn as_desk_posts(c: &RelayCall) -> Value {
    let w = serde_json::to_value(c).unwrap();
    json!({"group": w["group"], "tool": w["tool"], "input": w["input"], "boss": w["boss"],
           "linkId": w["linkId"], "id": w["id"], "level": w["level"], "act": w["act"]})
}

/// Writes on `there` what the Mac says of the plan grant `key`, at
/// `revision`, as Desk carries it.
async fn carry(crew: &CrewHub, there: &Desk, key: &str, revision: i64) -> Value {
    let mut put = wanted_with(crew, key)
        .await
        .into_iter()
        .find(|g| g.group == key)
        .unwrap()
        .grant;
    put["revision"] = json!(revision);
    let uri = format!("/api/desk/grants/{key}");
    let (code, out) = super::served::native(there, "PUT", &uri, put.clone()).await;
    assert_eq!(code, StatusCode::OK, "{out}");
    put
}

/// A call on devbox's served route, as Desk posts one.
fn direct(group: &str, boss: &str, tool: &str, input: Value, n: usize) -> Value {
    json!({"group": group, "tool": tool, "input": input, "boss": boss,
           "linkId": "home-relay", "id": format!("d-{n}"), "level": "act", "act": {}})
}

/// A message from the main overseer to `to`.
fn nudge(to: &str) -> Value {
    json!({"session_id": to, "message": "Profile recall first.", "reason": "The plan says so."})
}

/// The main overseer runs its own plans' ticket sessions on devbox end to
/// end, from launch: the Mac says each plan's grant before its ticket
/// starts, Desk carries it there (stood in for here), and the plan's start
/// goes to devbox's own sessions route as Desk sends it, which starts it
/// run by the plan's boss. Its first message is delivered, with no
/// hand-over; it reaches no other boss's session, no peer's and none of no
/// plan, and starts nothing of its own there; the person can take it back.
/// At Watch it only reads; at Act fully devbox holds it there too, with
/// one budget whose spend across two plans' grants adds up, a plan gone
/// included; a plan's grant gone from devbox lets go of its session.
#[tokio::test(flavor = "multi_thread")]
async fn the_main_overseer_runs_its_plans_sessions_on_a_machine_from_launch_and_nothing_else() {
    with_test_pool(workforce_desk::store::build_pool, |mac_pool| async move {
        with_test_pool(
            workforce_desk::store::build_pool,
            |devbox_pool| async move {
                directs_from_launch(mac_pool, devbox_pool).await;
            },
        )
        .await;
    })
    .await;
}

async fn directs_from_launch(
    mac_pool: workforce_postgres::PostgresPool,
    devbox_pool: workforce_postgres::PostgresPool,
) {
    use workforce_common::oversight::Level;
    use workforce_desk::ledger::Billing;
    let native = super::served::native;
    let spent = super::act_fully_budget::spent;
    let (mac_dir, devbox_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (main, state, d, _llm) = super::plans::hub_with(mac_dir.path(), mac_pool, MAIN).await;
    let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
    // devbox, a machine whose groups are its grants, with a main overseer
    // of its own: its sessions route and its served route.
    let (theirs, _llm) = agent(devbox_dir.path(), "desk", "ok").await;
    write_config(&theirs, MAIN);
    let there_state = hub(std::slice::from_ref(&theirs));
    let there = machine_desk(devbox_pool, devbox_dir.path()).await;
    let cancel = CancellationToken::new();
    let there_crew = CrewHub::start(Arc::clone(&there_state), there.clone(), FAST, cancel);
    let served = super::super::relay::routes(Arc::clone(&there_state), Arc::clone(&there_crew));
    let token = there_state.auth_token.clone();
    let carried: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
    let poller = carrying(&crew, &there, &served, &token, &carried, false);
    let sessions = "/api/desk/sessions";

    // The plan is approved: its grant is said before its ticket starts,
    // with no session in it yet, and its ticket waits for it.
    let folder = devbox_dir.path().to_string_lossy().into_owned();
    let plan = plan_on_devbox(&main, &d, "Speed up recall", &folder).await;
    let key = workforce_desk::grant::plan_key(plan);
    let ahead = carry(&crew, &there, &key, 1).await;
    assert_eq!(ahead["boss"], "local:desk");
    assert_eq!(ahead["level"], "act");
    assert_eq!(ahead["name"], "Speed up recall");
    assert_eq!(ahead["members"], json!([]));
    assert_eq!(
        ahead["folders"],
        json!([]),
        "its boss starts nothing there itself"
    );
    let session = ticket_session(&d, plan).await;
    let (_, id) = super::super::relay::machine_session(&session).unwrap();
    // Started there in its plan's grant, run by its boss from launch.
    assert_eq!(
        there.view(id).unwrap().group.map(|g| g.id),
        Some(key.clone())
    );
    let held = there.charge_of(id).expect("its boss's from launch");
    assert!(held.live() && held.boss == "home/desk", "{held:?}");

    // It reads it once the Mac has read its plan's sessions there, and its
    // first message is delivered: no one handed it over.
    eventually("read under its plan's grant", async || {
        let r = run(&main, "crew.history", json!({"session_id": session})).await;
        r.success.then_some(())
    })
    .await;
    let sent = carried.lock().last().cloned().unwrap();
    assert_eq!(
        (sent.group.as_str(), sent.boss.as_str()),
        (key.as_str(), "local:desk")
    );
    let r = run(&main, "crew.nudge", nudge(&session)).await;
    assert!(r.success && r.output.get("done").is_some(), "{r:?}");
    // Desk writes it again once the Mac lists the session: still its
    // boss's.
    let now = carry(&crew, &there, &key, 2).await;
    assert_eq!(now["members"], json!([id]));
    assert!(there.charge_of(id).is_some_and(|c| c.live()));

    // Nothing else is reached. A session there of no plan is never sent
    // (this Desk carries no Ungrouped grant, and the boss is told so); on
    // devbox, the plan's grant serves its boss alone, for its session
    // alone: not another boss, not a peer's session (in Sarah's Acme
    // there), not one of no plan; and its boss starts nothing there itself.
    let loose = new_session(&there, devbox_dir.path(), "loose").await;
    let peer = new_session(&there, devbox_dir.path(), "acme's").await;
    put_grant(&there, "local:sarah", &[peer.id]).await;
    let before = carried.lock().len();
    for s in [loose.id, peer.id] {
        let r = run(
            &main,
            "crew.history",
            json!({"session_id": format!("devbox/{s}")}),
        )
        .await;
        let e = r.error.unwrap_or_default();
        assert!(
            e.contains("can't let you reach devbox's ungrouped sessions"),
            "{e}"
        );
    }
    assert_eq!(carried.lock().len(), before);
    let history = |s: uuid::Uuid| json!({"session_id": s});
    let anything = json!({"folder": folder, "goal": "Anything else"});
    for (n, body) in [
        direct(&key, "local:sarah", "crew.history", history(id), 1),
        direct(&key, "local:desk", "crew.history", history(loose.id), 2),
        direct(&key, "local:desk", "crew.history", history(peer.id), 3),
        direct("acme", "local:desk", "crew.history", history(peer.id), 4),
        direct(&key, "local:desk", "crew.start_session", anything, 5),
    ]
    .into_iter()
    .enumerate()
    {
        let (_, out) = post(&served, "/api/desk/crew/served", &token, body).await;
        assert_eq!(out["status"], "refused", "{n}: {out}");
    }
    // A start for a boss is only a plan's ticket in its plan's grant, for
    // the boss that grant names.
    let start = |group: Option<&str>, boss: &str| {
        let mut b = json!({"engine": "claude", "name": "VEL-9", "cwd": folder, "boss": boss});
        if let Some(g) = group {
            b["group"] = g.into();
        }
        b
    };
    for (group, boss, code) in [
        (Some(key.as_str()), "local:sarah", StatusCode::CONFLICT),
        (Some("acme"), "local:sarah", StatusCode::BAD_REQUEST),
        (None, "local:desk", StatusCode::BAD_REQUEST),
    ] {
        let (got, out) = native(&there, "POST", sessions, start(group, boss)).await;
        assert_eq!(got, code, "{group:?} {boss}: {out}");
    }
    let (_, out) = native(&there, "POST", sessions, start(Some(&key), "local:sarah")).await;
    assert_eq!(out["code"], workforce_desk::grant::NOT_HELD, "{out}");
    assert_eq!(there.list().len(), 3, "nothing more started there");

    // The person takes it back there: its boss is told to leave it alone,
    // and Desk writing the grant again doesn't give it back.
    let charge = format!("/api/desk/sessions/{id}/charge");
    let (code, out) = native(&there, "DELETE", &charge, json!({})).await;
    assert!(code.is_success(), "{out}");
    let r = run(&main, "crew.nudge", nudge(&session)).await;
    assert!(r.error.unwrap().contains("took"), "the person's now");
    carry(&crew, &there, &key, 3).await;
    assert!(there.charge_of(id).is_none_or(|c| !c.live()));
    // Its start sent again, under the id its plan gave it, is that session
    // as it is now, the person's: never a second, nor given back. Another
    // session's id there is never taken.
    let again = |with: uuid::Uuid| {
        let mut b = start(Some(&key), "local:desk");
        b["id"] = json!(with);
        b
    };
    let (code, out) = native(&there, "POST", sessions, again(id)).await;
    assert_eq!(code, StatusCode::OK, "{out}");
    assert_eq!(out["id"], json!(id));
    assert!(out.get("bossHas").is_none(), "{out}");
    assert!(there.charge_of(id).is_none_or(|c| !c.live()));
    let (code, out) = native(&there, "POST", sessions, again(loose.id)).await;
    assert_eq!(code, StatusCode::CONFLICT, "{out}");
    let mut named = start(None, "local:desk");
    (named["boss"], named["id"]) = (Value::Null, json!(uuid::Uuid::new_v4()));
    let (code, out) = native(&there, "POST", sessions, named).await;
    assert_eq!(
        code,
        StatusCode::BAD_REQUEST,
        "only a held start names its session: {out}"
    );
    assert_eq!(there.list().len(), 3, "nothing more started there");

    // At Watch it only reads: it has no tool to act with.
    write_config(&main, "[oversight]\nenabled = true\nlevel = \"watch\"\n");
    eventually("watching", async || {
        let watching = crew.overseer_named("desk")?.1.level == Level::Watch;
        (watching && !main.tools.has("crew.nudge")).then_some(())
    })
    .await;
    let r = run(&main, "crew.history", json!({"session_id": session})).await;
    assert!(r.success, "{r:?}");
    assert_eq!(carry(&crew, &there, &key, 4).await["level"], "watch");

    // At Act fully, with a second plan there: each plan's grant is at Act
    // fully with the one budget, and devbox holds its boss there only while
    // the Mac takes under both.
    write_config(&main, MAIN_FULL);
    eventually("at Act fully", async || {
        crew.read_spent_today(&crew.overseers()).await;
        let (_, o) = crew.overseer_named("desk")?;
        (crew.level_now("desk", &o).0 == Level::Full).then_some(())
    })
    .await;
    let other = plan_on_devbox(&main, &d, "Ship the docs", &folder).await;
    let other_key = workforce_desk::grant::plan_key(other);
    carry(&crew, &there, &other_key, 1).await;
    let second = ticket_session(&d, other).await;
    let (_, second_id) = super::super::relay::machine_session(&second).unwrap();
    let theirs = there.charge_of(second_id);
    assert!(theirs.is_some_and(|c| c.live() && c.boss == "home/desk"));
    for (k, revision) in [(&key, 5), (&other_key, 2)] {
        let g = carry(&crew, &there, k, revision).await;
        assert_eq!(g["level"], "full");
        assert_eq!(g["act"]["budget_usd_per_day"], json!(25.0));
    }
    eventually("devbox holds it at Act fully", async || {
        there_crew.served_full("home/desk").map(drop)
    })
    .await;

    // One budget: what each plan's sessions there spent adds up, not the
    // most of them, and a plan gone still counts.
    let from = crew
        .count_from(&crew.overseer_named("desk").unwrap().1)
        .unwrap();
    spent(&there, id, Billing::Key, 3.0).await;
    spent(&there, second_id, Billing::Key, 4.0).await;
    eventually("both plans counted", async || {
        (crew.machines_spent("desk", from) == Some(7.0)).then_some(())
    })
    .await;
    d.drop_plan(plan, workforce_desk::OnDrop::Leave, &By::you())
        .await
        .unwrap();
    eventually("the first plan's grant gone", async || {
        crew.machine_grants(true, false)?
            .machines
            .get("devbox")
            .is_none_or(|m| m.grants.iter().all(|g| g.group != key))
            .then_some(())
    })
    .await;
    let r = run(&main, "crew.history", json!({"session_id": session})).await;
    assert!(!r.success);
    let ungrant = async |k: &str| {
        let uri = format!("/api/desk/grants/{k}");
        let (code, out) = native(&there, "DELETE", &uri, json!({})).await;
        assert!(code.is_success(), "{out}");
    };
    ungrant(&key).await;
    spent(&there, second_id, Billing::Key, 2.0).await;
    eventually("the plan gone still counted", async || {
        (crew.machines_spent("desk", from) == Some(9.0)).then_some(())
    })
    .await;
    // A plan's grant taken off devbox lets go of the session it held there.
    assert!(there.charge_of(second_id).is_some_and(|c| c.live()));
    ungrant(&other_key).await;
    eventually("let go of", async || {
        there
            .charge_of(second_id)
            .is_none_or(|c| !c.live())
            .then_some(())
    })
    .await;
    poller.abort();
}

/// On the Mac: the main overseer's plan on devbox has a grant of its own
/// there, holding its ticket's session alone, said only to a Desk that
/// carries plans' grants; a group boss's plan session there is its
/// group's, as before. Each reaches only its own: the main overseer never
/// another boss's plan's session, nor one of no plan, nor its plan's
/// session on an engine Desk doesn't check every call of.
#[tokio::test(flavor = "multi_thread")]
async fn a_plans_grant_holds_its_bosss_own_ticket_sessions_and_a_group_bosss_are_its_groups() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        holds_its_own(pool).await;
    })
    .await;
}

async fn holds_its_own(pool: workforce_postgres::PostgresPool) {
    let dir = tempfile::tempdir().unwrap();
    let (main, _llm) = agent(dir.path(), "desk", "ok").await;
    write_config(&main, MAIN);
    let (sarah, _sarah_llm) = agent(dir.path(), "sarah", "ok").await;
    write_config(
        &sarah,
        "[oversight]\nenabled = true\ngroup = \"acme\"\nlevel = \"act\"\n\
         [oversight.act]\nnudge = true\nhand_out_work = false\n",
    );
    let state = hub(&[Arc::clone(&main), Arc::clone(&sarah)]);
    let d = desk_running(
        pool,
        dir.path(),
        Default::default(),
        installed_cli(dir.path()),
        not_installed(dir.path()),
    )
    .await;
    d.change_layout(|l| l.create("acme", "Acme", &[], None))
        .await
        .unwrap();
    let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
    // devbox: its sessions, each start made, each crew call done.
    let carried: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
    let listed: Arc<parking_lot::Mutex<Vec<Value>>> = Arc::default();
    let poller = {
        let (crew, carried, listed) =
            (Arc::clone(&crew), Arc::clone(&carried), Arc::clone(&listed));
        tokio::spawn(async move {
            loop {
                for c in crew.relay_take(Duration::from_millis(200)).await {
                    let body = match c.tool.as_str() {
                        "desk.sessions" => Value::Array(listed.lock().clone()),
                        "desk.session_start" => {
                            let s = json!({"id": uuid::Uuid::new_v4(), "name": c.input["name"],
                                           "cwd": c.input["cwd"], "state": "working"});
                            listed.lock().push(s.clone());
                            s
                        }
                        // The Mac's own takes, which aren't calls this counts.
                        super::super::relayed_work::WORK_TAKE
                        | super::super::relayed_decide::TAKE => json!({}),
                        _ => {
                            carried.lock().push(c.clone());
                            json!({"done": "read"})
                        }
                    };
                    let status = ServedStatus::Ok;
                    crew.relay_answer(c.id, RelayAnswer { status, body });
                }
            }
        })
    };
    let (mine_plan, mine) =
        planned_on_devbox(&main, &d, "Speed up recall", "/home/dev/vellev").await;
    let (_, hers) = planned_on_devbox(&sarah, &d, "Ship Acme's API", "/home/dev/acme").await;
    let (_, mine_id) = super::super::relay::machine_session(&mine).unwrap();
    let (_, hers_id) = super::super::relay::machine_session(&hers).unwrap();
    let key = workforce_desk::grant::plan_key(mine_plan);
    eventually("Sarah's session in Acme", async || {
        let group = d.group_of_member(&format!("session:{hers}"));
        (group.as_deref() == Some("acme")).then_some(())
    })
    .await;

    let grants = eventually("both grants", async || {
        let g = wanted_with(&crew, &key).await;
        g.iter().any(|g| g.group == "acme").then_some(g)
    })
    .await;
    assert_eq!(grants.len(), 2, "{grants:?}");
    let acme = grants.iter().find(|g| g.group == "acme").unwrap();
    assert_eq!((acme.agent.as_str(), acme.plan), ("sarah", None));
    assert_eq!(
        acme.grant["members"],
        json!([hers_id]),
        "the group's, as before"
    );
    assert!(serde_json::to_value(acme).unwrap().get("plan").is_none());
    let ours = grants.iter().find(|g| g.group == key).unwrap();
    assert_eq!((ours.agent.as_str(), ours.plan), ("desk", Some(mine_plan)));
    assert_eq!(
        ours.grant["members"],
        json!([mine_id]),
        "its own plan's alone"
    );
    assert!(workforce_desk::grant::group_id_ok(&key));
    assert_eq!(workforce_desk::grant::plan_of(&key), Some(mine_plan));
    assert_eq!(workforce_desk::grant::plan_of(&key.to_uppercase()), None);
    // A Desk that doesn't say it carries plans' grants (an older one, which
    // would ask about it as a group's) is told the groups' alone.
    let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
    let token = crew.state.auth_token.clone();
    for (uri, plans) in [
        ("/api/desk/machine-grants", false),
        ("/api/desk/machine-grants?plans=1", true),
    ] {
        let (code, w) = get(&app, uri, &token).await;
        assert_eq!(code, StatusCode::OK, "{w}");
        assert_eq!(w["plansKnown"], plans);
        let groups: Vec<&str> = w["machines"]["devbox"]["grants"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|g| g["group"].as_str())
            .collect();
        assert_eq!(groups.contains(&key.as_str()), plans, "{groups:?}");
        assert!(groups.contains(&"acme"));
    }
    // A session of its plan there on an engine Desk doesn't check every
    // call of never joins its plan's grant.
    let codex = uuid::Uuid::new_v4();
    let seen = crew.machine_seen.lock().get(&mine[..]).cloned().unwrap();
    crew.machine_seen.lock().insert(
        format!("devbox/{codex}"),
        super::super::plan::MachineSeen {
            engine: Some(workforce_desk::model::Engine::Codex),
            ..seen
        },
    );
    let members = crew.plan_sessions("desk", &crew.overseer_named("desk").unwrap().1);
    assert_eq!(
        members[&("devbox".to_string(), mine_plan)].1,
        [mine_id].into()
    );

    eventually("Desk polling", async || {
        crew.relay.polled_ever().then_some(())
    })
    .await;
    // Each reaches its own: the main overseer under its plan's grant, Sarah
    // under Acme's.
    // The bosses' histories alone: a group's machine glance lands whenever
    // its watcher's look asks it.
    let histories = || -> Vec<RelayCall> {
        carried
            .lock()
            .iter()
            .filter(|c| c.tool == "crew.history")
            .cloned()
            .collect()
    };
    let r = run(&main, "crew.history", json!({"session_id": mine})).await;
    assert!(r.success, "{r:?}");
    assert_eq!(histories().last().unwrap().group, key);
    let r = run(&sarah, "crew.history", json!({"session_id": hers})).await;
    assert!(r.success, "{r:?}");
    assert_eq!(histories().last().unwrap().group, "acme");
    // Nothing else is sent: another boss's plan's session, one of no plan,
    // the codex one, nor the main overseer's to Sarah.
    let before = histories().len();
    for (boss, s) in [
        (&main, hers.clone()),
        (&main, format!("devbox/{}", uuid::Uuid::new_v4())),
        (&main, format!("devbox/{codex}")),
        (&sarah, mine.clone()),
    ] {
        let r = run(boss, "crew.history", json!({"session_id": s})).await;
        assert!(!r.success, "{s}: {r:?}");
    }
    assert_eq!(histories().len(), before);
    // Every call carried, the glances too, went under its own boss's grant:
    // the main overseer's under its plan's, Sarah's under Acme's.
    for c in carried.lock().iter() {
        let own = match c.boss.as_str() {
            "local:desk" => key.as_str(),
            "local:sarah" => "acme",
            boss => panic!("{boss}: {c:?}"),
        };
        assert_eq!(c.group, own, "{c:?}");
    }
    poller.abort();
}

/// A boss's check on devbox, carried as Desk carries it, runs at devbox's
/// own run route; carried to its served route instead, as an older Desk
/// did, it is refused there for what it is, never as a group's call.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_check_runs_at_the_machines_own_route_and_is_never_a_groups_call() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"act\"\n",
            &[],
        )
        .await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: d.home_folder().unwrap(),
            ..Default::default()
        });
        // devbox: its own routes, its run route and its served route both.
        let devbox = workforce_desk::sessions_router(d.clone(), Arc::new(HubToken)).merge(
            super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew)),
        );
        let token = crew.state.auth_token.clone();
        use std::sync::atomic::{AtomicBool, Ordering};
        let older = Arc::new(AtomicBool::new(false));
        let poller = {
            let (crew, older) = (Arc::clone(&crew), Arc::clone(&older));
            tokio::spawn(async move {
                loop {
                    for c in crew.relay_take(Duration::from_millis(100)).await {
                        let (uri, body) = match older.load(Ordering::SeqCst) {
                            false => ("/api/desk/run", c.input.clone()),
                            true => (
                                "/api/desk/crew/served",
                                json!({"group": c.group, "tool": c.tool, "input": c.input,
                                       "boss": c.boss, "linkId": c.link_id, "id": c.id.to_string(),
                                       "level": "act", "act": {}}),
                            ),
                        };
                        let (code, out) = post(&devbox, uri, &token, body).await;
                        let answer = match code {
                            StatusCode::OK => RelayAnswer {
                                status: ServedStatus::Ok,
                                body: out,
                            },
                            _ => RelayAnswer {
                                status: ServedStatus::Refused,
                                body: json!({"error": out["error"]}),
                            },
                        };
                        crew.relay_answer(c.id, answer);
                    }
                }
            })
        };
        eventually("Desk polling", async || {
            crew.relay.polled_ever().then_some(())
        })
        .await;
        eventually("the run tool", async || boss.tools.get("crew.machine_run")).await;
        let run = boss.tools.get("crew.machine_run").unwrap();
        let check =
            json!({"machine": "devbox", "command": "echo devbox-ok", "reason": "Is it there?"});

        let r = run.execute(check.clone()).await.unwrap();
        assert!(r.success, "{r:?}");
        assert!(
            r.output["ran"].as_str().unwrap().contains("devbox-ok"),
            "{r:?}"
        );

        older.store(true, Ordering::SeqCst);
        let r = run.execute(check).await.unwrap();
        assert!(!r.success, "{r:?}");
        let said = r.error.unwrap_or_default();
        assert!(said.contains("goes to its own route"), "{said}");
        assert!(!said.contains("can't be a group"), "{said}");
        poller.abort();
    })
    .await;
}

/// On devbox: every machine call, carried to its served route, is refused
/// there by name, whatever group it says.
#[tokio::test(flavor = "multi_thread")]
async fn every_machine_call_is_refused_at_the_served_route() {
    use super::super::machines::MACHINE_CALLS;
    use super::super::relay::DESK_CALLS;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_any, crew, _d, _llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = false\n",
            &[],
        )
        .await;
        let app = super::super::relay::routes(Arc::clone(&crew.state), Arc::clone(&crew));
        let token = crew.state.auth_token.clone();
        for (i, (tool, group)) in DESK_CALLS
            .iter()
            .chain(MACHINE_CALLS.iter())
            .flat_map(|t| [(*t, ""), (*t, "acme")])
            .enumerate()
        {
            let (code, out) = post(
                &app,
                "/api/desk/crew/served",
                &token,
                json!({"group": group, "tool": tool, "input": {}, "boss": "local:sarah",
                       "linkId": "home-relay", "id": format!("m-{i}"), "level": "act", "act": {}}),
            )
            .await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{tool}: {out}");
            let said = out["error"].as_str().unwrap_or_default();
            assert!(
                said.starts_with(&format!("{tool} goes to its own route")),
                "{said}"
            );
        }
    })
    .await;
}

/// A glance as a machine gives it: waiting on a build slot since `since`,
/// in its call `toolu_1`.
fn machine_glance(id: uuid::Uuid, since: chrono::DateTime<chrono::Utc>) -> Value {
    use workforce_desk::sight::{Glance, Kind, Reading, Wait};
    let g = Glance {
        reading: Reading {
            kind: Kind::Waits(Wait::Queue),
            words: "waiting for a build slot".into(),
            since,
            by: Some("ssh".into()),
            on: None,
            pid: Some(4242),
            call: Some("toolu_1".into()),
        },
        open_call: None,
        transcript: None,
        cpu_active_at: Some(since),
        output_at: None,
        output: None,
        background: 0,
        settled: true,
        since,
        as_of: Some(chrono::Utc::now()),
        aged: false,
        workspace: None,
        stall: None,
    };
    json!({"id": id, "name": "acme-api", "state": "working", "glance": g, "sees": "everything", "pr_ref": null})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_sessions_inside_is_read_there_judged_here_and_an_older_desk_is_said_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (sarah, crew, d, _llm) = overseeing(dir.path(), pool, "ok", SARAH, &[]).await;
        let remote = uuid::Uuid::new_v4();
        let old = uuid::Uuid::new_v4();
        let on = |m: &str, id: uuid::Uuid| format!("session:{m}/{id}");
        d.change_layout(|l| l.create("acme", "Acme", &[on("devbox", remote), on("oldbox", old)], None))
            .await
            .unwrap();
        eventually("Sarah's tools", async || {
            sarah.tools.get(super::super::inside::NAME).map(drop)
        })
        .await;
        let inside = |input: Value| run(&sarah, super::super::inside::NAME, input);
        let session = format!("devbox/{remote}");

        // Desk isn't relaying: said as any relayed call is.
        let r = inside(json!({"session_id": session})).await;
        assert!(r.error.unwrap().contains("can't be reached"));

        let since = chrono::Utc::now() - chrono::Duration::hours(3);
        let seen: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
        // What was asked of `machine` for crew.inside: the relay carries
        // other calls on their own times too (its work taken, each minute).
        let asked_inside = |machine: &str| -> Vec<RelayCall> {
            seen.lock()
                .iter()
                .filter(|c| c.machine == machine && c.tool == super::super::inside::NAME)
                .cloned()
                .collect()
        };
        let _poller = {
            let (crew, seen) = (Arc::clone(&crew), Arc::clone(&seen));
            tokio::spawn(async move {
                loop {
                    for c in crew.relay_take(Duration::from_millis(200)).await {
                        seen.lock().push(c.clone());
                        let (status, body) = match (c.machine.as_str(), c.tool.as_str()) {
                            ("oldbox", tool) => (
                                ServedStatus::Refused,
                                json!({"error": super::super::served::not_served(tool)}),
                            ),
                            (_, "crew.history") => {
                                (ServedStatus::Ok, json!({"session": "its last reply"}))
                            }
                            _ => match c.input["facet"].as_str().unwrap_or("glance") {
                                "glance" => (ServedStatus::Ok, machine_glance(remote, since)),
                                _ => (
                                    ServedStatus::Ok,
                                    json!({"transcript": {"exchanges": [{"said": "<<<x \"y\""}], "before": null}}),
                                ),
                            },
                        };
                        assert!(crew.relay_answer(c.id, RelayAnswer { status, body }));
                    }
                }
            })
        };
        eventually("Desk polling", async || {
            crew.relay.polled_ever().then_some(())
        })
        .await;

        // Read there, judged here: its wait is the boss's stall.
        let r = inside(json!({"session_id": session})).await;
        assert!(r.success, "{r:?}");
        let said = r.output["glance"].as_str().unwrap();
        assert!(said.starts_with("<<<EXTERNAL_UNTRUSTED_CONTENT_"), "{said}");
        assert!(said.contains("Stall: has waited 3 h for a build slot"), "{said}");
        assert_eq!(
            asked_inside("devbox").last().unwrap().input["session_id"],
            json!(remote.to_string())
        );

        // A page is fenced field by field, and what is fenced is still JSON.
        let r = inside(json!({"session_id": session, "facet": "transcript"})).await;
        let fenced = r.output["transcript"].as_str().unwrap();
        let json = &fenced[fenced.find('{').unwrap()..=fenced.rfind('}').unwrap()];
        let page: Value = serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}: {fenced}"));
        assert_eq!(page["exchanges"][0]["said"], "‹‹‹x \"y\"");

        // Its account is its history and its glance, asked at once.
        let r = run(&sarah, "crew.account", json!({"session_id": session})).await;
        assert!(r.success, "{r:?}");
        assert!(r.output["session"].as_str().unwrap().contains("its last reply"), "{r:?}");
        assert!(r.output["inside"].as_str().unwrap().contains("waiting for a build slot"), "{r:?}");

        // An older Desk: said once, then not asked again for a while.
        let r = inside(json!({"session_id": format!("oldbox/{old}")})).await;
        let older = r.error.unwrap();
        assert!(older.starts_with("oldbox runs an older Desk"), "{older}");
        let asked = asked_inside("oldbox").len();
        assert!(asked >= 1, "its refusal came from asking it");
        let r = inside(json!({"session_id": format!("oldbox/{old}")})).await;
        assert_eq!(r.error.as_deref(), Some(older.as_str()));
        assert_eq!(asked_inside("oldbox").len(), asked, "not asked again");
    })
    .await;
}

/// A plan's ticket at work on a machine keeps its plan moving while what
/// Desk sees of its session there is unknown, past the plan's stall; once
/// its glance there shows it waiting hours on a build slot, the ticket is
/// stuck and the person is told the plan's stall once, naming the wait;
/// once it finishes there, that glance no longer stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_ticket_is_busy_while_its_evidence_is_unknown_and_stuck_once_it_shows_a_wait() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (main, _llm) = agent(dir.path(), "desk", "ok").await;
        write_config(
            &main,
            &format!(
                "{MAIN}[oversight.work]\nstall_minutes = 5\n[oversight.wake]\nquiet_minutes = 40\n"
            ),
        );
        let state = hub(std::slice::from_ref(&main));
        let d = desk_running(
            pool,
            dir.path(),
            Default::default(),
            installed_cli(dir.path()),
            not_installed(dir.path()),
        )
        .await;
        let dm = main
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        main.sessions.save(&dm).unwrap();
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        // devbox: its sessions, each start made, and their glances there.
        let listed: Arc<parking_lot::Mutex<Vec<Value>>> = Arc::default();
        let answered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let since = chrono::Utc::now() - chrono::Duration::hours(3);
        let _poller = {
            let (crew, listed, answered) = (
                Arc::clone(&crew),
                Arc::clone(&listed),
                Arc::clone(&answered),
            );
            tokio::spawn(async move {
                loop {
                    for c in crew.relay_take(Duration::from_millis(200)).await {
                        answered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = match c.tool.as_str() {
                            "desk.sessions" => Value::Array(listed.lock().clone()),
                            "desk.session_start" => {
                                let s = json!({"id": uuid::Uuid::new_v4(), "name": c.input["name"],
                                               "cwd": c.input["cwd"], "state": "working"});
                                listed.lock().push(s.clone());
                                s
                            }
                            _ if c.tool == super::super::inside::NAME => {
                                let glances: Vec<Value> = listed
                                    .lock()
                                    .iter()
                                    .filter_map(|s| s["id"].as_str()?.parse().ok())
                                    .map(|id| machine_glance(id, since))
                                    .collect();
                                json!({ "glances": glances })
                            }
                            _ => json!({"done": "read"}),
                        };
                        let status = ServedStatus::Ok;
                        crew.relay_answer(c.id, RelayAnswer { status, body });
                    }
                }
            })
        };
        planned_on_devbox(&main, &d, "Speed up recall", "/home/dev/vellev").await;
        let stalls = || {
            main.sessions
                .find(DESK_CHANNEL, PERSON)
                .unwrap()
                .map(|s| s.messages)
                .unwrap_or_default()
                .iter()
                .filter(|m| m.content.contains("hasn't moved in"))
                .map(|m| m.content.clone())
                .collect::<Vec<_>>()
        };
        // Past the plan's stall and short of its session's quiet nothing
        // is known of it there, so it is at work: the first stall said is
        // its wait's.
        let said = eventually("the plan's stall said", async || {
            let s = stalls();
            (!s.is_empty()).then_some(s)
        })
        .await;
        assert!(
            said[0].contains("has waited 3 h for a build slot"),
            "{said:?}"
        );
        let after = answered.load(std::sync::atomic::Ordering::SeqCst);
        eventually("the plan looked at again", async || {
            (answered.load(std::sync::atomic::Ordering::SeqCst) >= after + 10).then_some(())
        })
        .await;
        assert_eq!(stalls().len(), 1, "once");

        // Its session there finishes: what was seen inside it as it worked
        // no longer says what it does.
        let item = format!("devbox/{}", listed.lock()[0]["id"].as_str().unwrap());
        let (_, o) = crew.overseer_named("desk").unwrap();
        assert!(crew.seen_inside(&item, &o).is_some());
        {
            let mut l = listed.lock();
            l[0]["state"] = json!("idle");
            l[0]["last_reply"] = json!("The tests ran.");
        }
        eventually("its glance there let go", async || {
            crew.seen_inside(&item, &o).is_none().then_some(())
        })
        .await;
    })
    .await;
}

/// The main overseer at Act, taking on every session it may.
const MAIN_ALL: &str = "[oversight]\nenabled = true\nlevel = \"act\"\n\
    [oversight.act]\nnudge = true\nanswer_sessions = true\nhand_out_work = false\n\
    [oversight.work]\ntake_on = \"all\"\n";

/// The main overseer takes on a session the person started on devbox, in
/// no group here or there, and works it from the Mac: devbox's Ungrouped
/// grant is said only to a Desk that carries it, with that session alone
/// and the home's take-on switch; the boss takes it on through the relay,
/// hears its question by its take, and answers it there in a turn of its
/// own.
#[tokio::test(flavor = "multi_thread")]
async fn the_main_overseer_takes_on_and_works_a_session_the_person_started_on_a_machine() {
    with_test_pool(workforce_desk::store::build_pool, |mac_pool| async move {
        with_test_pool(
            workforce_desk::store::build_pool,
            |devbox_pool| async move {
                works_a_machine_session(mac_pool, devbox_pool).await;
            },
        )
        .await;
    })
    .await;
}

/// A dev server under a session reads as the same process however often
/// the session waits: each wait is told apart by its own call, so a later
/// one is said again, and the same one, its start read a second off, never.
#[test]
fn a_wait_is_keyed_by_its_own_call_not_a_process_that_outlives_it() {
    use workforce_desk::sight::{Glance, Stall, StallKind};
    let since = chrono::Utc::now() - chrono::Duration::hours(1);
    let g: Glance =
        serde_json::from_value(machine_glance(uuid::Uuid::new_v4(), since)["glance"].clone())
            .unwrap();
    let s = Stall {
        kind: StallKind::Queued,
        since,
        words: "has waited 1 h for a build slot".into(),
    };
    let key = |g: &Glance, s: &Stall| super::super::inside::evidence_key("devbox/s1", g, s);
    let mut later = g.clone();
    later.reading.call = Some("toolu_2".into());
    assert_eq!(later.reading.pid, g.reading.pid);
    assert_ne!(key(&g, &s), key(&later, &s));
    let read_again = Stall {
        since: since - chrono::Duration::seconds(1),
        ..s.clone()
    };
    assert_eq!(key(&g, &s), key(&g, &read_again));
}

async fn works_a_machine_session(
    mac_pool: workforce_postgres::PostgresPool,
    devbox_pool: workforce_postgres::PostgresPool,
) {
    let (mac_dir, devbox_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (main, crew, d, _llm) = overseeing(mac_dir.path(), mac_pool, "ok", MAIN_ALL, &[]).await;
    let (_any, there_crew, there, _there_llm) = overseeing(
        devbox_dir.path(),
        devbox_pool,
        "ok",
        "[oversight]\nenabled = false\n",
        &[],
    )
    .await;
    let started = super::relayed_work::person_started;
    let vel9 = started(&there, devbox_dir.path(), "VEL-9").await;
    let vel15 = started(&there, devbox_dir.path(), "VEL-15").await;
    // VEL-20 is held there by another home's grant: never asked for in
    // this one's, which devbox would refuse whole.
    let vel20 = started(&there, devbox_dir.path(), "VEL-20").await;
    let theirs = super::served::grant(&[vel20.id], devbox_dir.path(), "act", "status");
    let (code, out) =
        super::served::native(&there, "PUT", "/api/desk/grants/g-globex", theirs).await;
    assert_eq!(code, StatusCode::OK, "{out}");
    // devbox's list says which grant holds each of its sessions, none too.
    let (_, listed) = super::served::native(&there, "GET", "/api/desk/sessions", Value::Null).await;
    let grant_of = |id: uuid::Uuid| {
        listed
            .as_array()
            .and_then(|l| l.iter().find(|s| s["id"] == json!(id)))
            .and_then(|s| s.get("grant").cloned())
    };
    assert_eq!(grant_of(vel20.id), Some(json!("g-globex")));
    assert_eq!(grant_of(vel9.id), Some(Value::Null), "{listed}");
    // Said in that list alone: a session's view anywhere else never says
    // none for a grant it may be in.
    let view = serde_json::to_value(there.view(vel20.id).unwrap()).unwrap();
    assert!(
        view.get("grant").is_none() && view.get("bossAnswers").is_none(),
        "{view}"
    );
    let machine_id = format!("devbox/{}", vel9.id);
    // VEL-9 was never placed in the sidebar: it is in no group, as the
    // sidebar shows it. VEL-15 is in a group with no boss of its own.
    d.change_layout(|l| {
        l.create(
            "acme",
            "Acme",
            &[format!("session:devbox/{}", vel15.id)],
            None,
        )
    })
    .await
    .unwrap();
    eventually("the main overseer", async || {
        crew.overseer_named("desk").map(drop)
    })
    .await;
    let served =
        super::super::relay::routes(Arc::clone(&there_crew.state), Arc::clone(&there_crew));
    let carried: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
    let listings = Arc::<Listings>::default();
    let poller = carrying_held(
        &crew,
        &there,
        &served,
        &there_crew.state.auth_token,
        &carried,
        false,
        &listings,
    );
    eventually("Desk relaying", async || crew.relaying().then_some(())).await;

    // Said only to a Desk that carries it, and once plans' grants are.
    eventually("the grants", async || {
        crew.machine_grants(true, false).map(drop)
    })
    .await;
    let none = |w: super::super::machine_grants::MachineGrants| {
        w.machines.values().all(|m| m.grants.is_empty())
    };
    let known = |w: &super::super::machine_grants::MachineGrants| {
        w.machines.get("devbox").is_some_and(|m| m.ungrouped_known)
    };
    assert!(none(crew.machine_grants(true, false).unwrap()));
    // Asked for the first time: devbox isn't read since, so what it holds
    // in Ungrouped isn't said either way. The ask itself has it read, so that
    // is held until it is answered; none was read before.
    let held = listings.shut.lock().await;
    let cold = crew.machine_grants(true, true).unwrap();
    assert!(!known(&cold) && !cold.ungrouped_known, "{cold:?}");
    drop(held);
    assert!(none(crew.machine_grants(false, true).unwrap()));
    let w = eventually("devbox's sessions read", async || {
        crew.machine_grants(true, true).filter(|w| {
            w.machines
                .get("devbox")
                .is_some_and(|m| !m.grants.is_empty())
        })
    })
    .await;
    assert!(
        crew.machine_reached("devbox").is_some(),
        "its listing counts as reaching it, for the takes given up on"
    );
    let grants = &w.machines["devbox"].grants;
    assert_eq!(grants.len(), 1, "{grants:?}");
    assert_eq!(grants[0].group, workforce_desk::UNGROUPED);
    let mut put = grants[0].grant.clone();
    assert_eq!(put["boss"], "local:desk");
    assert_eq!(
        put["members"],
        json!([vel9.id]),
        "devbox's sessions in no group here alone, one never placed included"
    );
    assert_eq!(put["act"]["take_on_all"], json!(true));
    put["revision"] = json!(1);
    let (code, out) = super::served::native(&there, "PUT", "/api/desk/grants/ungrouped", put).await;
    assert_eq!(code, StatusCode::OK, "{out}");

    let r = run(
        &main,
        "crew.take_on",
        json!({"session_id": machine_id, "reason": "The person started it."}),
    )
    .await;
    assert!(r.success, "{r:?}");
    let c = there
        .charge_of(vel9.id)
        .expect("run there by the Mac's boss");
    assert!(c.live() && c.boss == "home/desk", "{c:?}");
    // Its glances there are asked for beside it: the take-on is the one
    // that says the home's switch.
    let sent = carried
        .lock()
        .iter()
        .rfind(|c| c.tool == "crew.take_on")
        .cloned()
        .expect("its take-on relayed");
    assert_eq!(sent.group, "ungrouped");
    assert_eq!(
        sent.act["take_on_all"],
        json!(true),
        "the home lets it take on every session"
    );
    // One devbox's grant doesn't hold is never sent.
    let before = carried.lock().len();
    let r = run(
        &main,
        "crew.take_on",
        json!({"session_id": format!("devbox/{}", vel15.id), "reason": "Mine?"}),
    )
    .await;
    assert!(
        r.error
            .as_deref()
            .is_some_and(|e| e.contains("the sessions in no group")),
        "{r:?}"
    );
    assert!(
        carried.lock()[before..]
            .iter()
            .all(|c| c.input["session_id"] != json!(vel15.id.to_string())),
        "never sent"
    );

    // VEL-9 asks Desk: the Mac's boss hears it by its take, and its turn's
    // reply answers it there.
    let asked = there
        .line_call(
            vel9.id,
            "ask",
            &json!({"to": "desk", "text": "Ship VEL-9 now?", "wait_seconds": 60}),
            Some(Duration::from_millis(10)),
        )
        .await
        .unwrap();
    let ask: uuid::Uuid = serde_json::from_value(asked["id"].clone()).unwrap();
    let q = eventually("answered there", async || {
        there
            .store()
            .line_message(ask)
            .await
            .unwrap()
            .filter(|q| q.asked != Some(workforce_desk::line::Asked::Open))
    })
    .await;
    assert_eq!(
        q.asked,
        Some(workforce_desk::line::Asked::Answered),
        "{q:?}"
    );
    let answer = carried
        .lock()
        .iter()
        .find(|c| c.tool == "crew.nudge" && c.input["reply_to"] == json!(ask.to_string()))
        .cloned()
        .expect("its answer relayed");
    assert_eq!(answer.input["session_id"], json!(vel9.id.to_string()));
    assert!(
        main.sessions
            .list(Some(&format!("desk:line:{machine_id}")), 1)
            .unwrap()
            .len()
            == 1,
        "its turn ran on the machine session's own line"
    );

    // Desk stopped asking a while and asks again: devbox counts as unread
    // until it is read again, so its Ungrouped grant isn't said gone. A
    // reading under way is held: kept as Desk asks, it would be one since.
    let held = listings.hold().await;
    crew.ungrouped_lapsed();
    let again = crew.machine_grants(true, true).unwrap();
    assert!(!known(&again));
    assert!(again.machines["devbox"].grants.is_empty(), "{again:?}");
    drop(held);
    eventually("devbox read again", async || {
        crew.machine_grants(true, true).filter(known).map(drop)
    })
    .await;
    assert!(there.charge_of(vel9.id).is_some_and(|c| c.live()));

    // The main overseer is gone a moment, then back: devbox's Ungrouped
    // grant isn't said either way meanwhile, so nothing is taken away.
    write_config(&main, "[oversight]\nenabled = false\n");
    let w = eventually("no main overseer", async || {
        crew.machine_grants(true, true)
            .filter(|_| crew.overseer_named("desk").is_none())
    })
    .await;
    assert!(!w.ungrouped_known && !known(&w), "{w:?}");
    write_config(&main, MAIN_ALL);
    eventually("the main overseer back", async || {
        crew.machine_grants(true, true).filter(known).map(drop)
    })
    .await;
    // Gone a while, over two asks: no machine should hold an Ungrouped
    // grant, each one listed or not, so Desk lets go of devbox's.
    write_config(&main, "[oversight]\nenabled = false\n");
    let w = eventually("no main overseer again", async || {
        crew.machine_grants(true, true)
            .filter(|_| crew.overseer_named("desk").is_none())
    })
    .await;
    assert!(!w.ungrouped_known, "not at once: {w:?}");
    crew.main_gone_long();
    let w = crew.machine_grants(true, true).unwrap();
    assert!(w.ungrouped_known, "{w:?}");
    assert!(none(w), "nothing is wanted in its place");
    poller.abort();
}

/// devbox's Desk is older and doesn't say which grant holds each of its
/// sessions: VEL-20, which another home's grant holds there, can't be told
/// from one in no group, so devbox is never written an Ungrouped grant and
/// none of its sessions is reached by it.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_whose_listing_doesnt_say_its_grants_is_never_written_ungrouped() {
    with_test_pool(workforce_desk::store::build_pool, |mac_pool| async move {
        with_test_pool(
            workforce_desk::store::build_pool,
            |devbox_pool| async move {
                let (mac_dir, devbox_dir) =
                    (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
                let (main, crew, d, _llm) =
                    overseeing(mac_dir.path(), mac_pool, "ok", MAIN_ALL, &[]).await;
                let (_any, there_crew, there, _there_llm) = overseeing(
                    devbox_dir.path(),
                    devbox_pool,
                    "ok",
                    "[oversight]\nenabled = false\n",
                    &[],
                )
                .await;
                let started = super::relayed_work::person_started;
                let vel20 = started(&there, devbox_dir.path(), "VEL-20").await;
                let theirs = super::served::grant(&[vel20.id], devbox_dir.path(), "act", "status");
                let (code, out) =
                    super::served::native(&there, "PUT", "/api/desk/grants/g-globex", theirs).await;
                assert_eq!(code, StatusCode::OK, "{out}");
                eventually("the main overseer", async || {
                    crew.overseer_named("desk").map(drop)
                })
                .await;
                let served = super::super::relay::routes(
                    Arc::clone(&there_crew.state),
                    Arc::clone(&there_crew),
                );
                let carried: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
                let poller = carrying(
                    &crew,
                    &there,
                    &served,
                    &there_crew.state.auth_token,
                    &carried,
                    true,
                );
                eventually("Desk relaying", async || crew.relaying().then_some(())).await;
                eventually("the grants", async || {
                    crew.machine_grants(true, true).map(drop)
                })
                .await;
                eventually("devbox's sessions read", async || {
                    crew.machine_known
                        .lock()
                        .contains_key("devbox")
                        .then_some(())
                })
                .await;
                let w = crew.machine_grants(true, true).unwrap();
                assert!(
                    w.machines.values().all(|m| m.grants.is_empty()),
                    "{:?}",
                    w.machines
                );
                let r = run(
                    &main,
                    "crew.take_on",
                    json!({"session_id": format!("devbox/{}", vel20.id), "reason": "Mine?"}),
                )
                .await;
                assert!(!r.success, "{r:?}");
                assert!(carried.lock().iter().all(|c| c.tool != "crew.take_on"));

                let unread = async || {
                    d.activity(workforce_desk::crew::Filter::All, None, 50)
                        .await
                        .unwrap()
                        .events
                        .into_iter()
                        .filter(|e| e.text.contains("can't read the sessions on devbox"))
                        .count()
                };
                // Desk has asked a good while, but devbox was first reached
                // unread only lately: not said yet, read after read.
                crew.ungrouped_carried_long();
                tokio::time::sleep(Duration::from_millis(500)).await;
                crew.machine_grants(true, true);
                assert_eq!(unread().await, 0);
                // Unread a good while itself: said once, on the Floor.
                crew.unread_long();
                eventually("devbox said unread", async || {
                    crew.machine_grants(true, true);
                    (unread().await > 0).then_some(())
                })
                .await;
                // Read again many times over, its gap a tick.
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert_eq!(unread().await, 1, "said once while it lasts");
                poller.abort();
            },
        )
        .await;
    })
    .await;
}

/// A repository at `dir` with one commit on `main`.
async fn git_repo(dir: &std::path::Path) {
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec![
            "-c",
            "user.email=d@e",
            "-c",
            "user.name=d",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    ] {
        let out = crate::git_hardening::hardened_git()
            .arg("-C")
            .arg(dir)
            .args(&args)
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

/// A plan's ticket on devbox, sent back to To do while its session rests
/// in its worktree there, starts again in that worktree: the start, as Desk
/// carries it, says it is its plan's start again, and devbox stops the
/// boss's own resting session for it. A Desk there older than that (it
/// carries no such word) leaves the session, and the plan pauses saying
/// the worktree is taken.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_ticket_started_again_frees_its_worktree_of_its_resting_session() {
    for older in [false, true] {
        with_test_pool(workforce_desk::store::build_pool, |mac_pool| async move {
            with_test_pool(
                workforce_desk::store::build_pool,
                |devbox_pool| async move {
                    started_again_on_devbox(mac_pool, devbox_pool, older).await;
                },
            )
            .await;
        })
        .await;
    }
}

async fn started_again_on_devbox(
    mac_pool: workforce_postgres::PostgresPool,
    devbox_pool: workforce_postgres::PostgresPool,
    older: bool,
) {
    use workforce_desk::board::TicketState;
    let (mac_dir, devbox_dir, repo) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    git_repo(repo.path()).await;
    let (main, state, d, _llm) = super::plans::hub_with(mac_dir.path(), mac_pool, MAIN).await;
    let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
    let (theirs, _llm) = agent(devbox_dir.path(), "desk", "ok").await;
    write_config(&theirs, MAIN);
    let there_state = hub(std::slice::from_ref(&theirs));
    let there = machine_desk(devbox_pool, devbox_dir.path()).await;
    let there_crew = CrewHub::start(
        Arc::clone(&there_state),
        there.clone(),
        FAST,
        CancellationToken::new(),
    );
    let served = super::super::relay::routes(Arc::clone(&there_state), Arc::clone(&there_crew));
    let token = there_state.auth_token.clone();
    let carried: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
    let poller = carrying(&crew, &there, &served, &token, &carried, older);

    // Two tickets in one folder there: the second works in its own
    // worktree beside the first.
    let folder = repo.path().to_string_lossy().into_owned();
    let tickets = json!([
        {"title": "Speed up recall", "folder": folder},
        {"title": "Cache the index", "folder": folder},
    ]);
    let r = run(
        &main,
        "crew.plan",
        json!({"result": super::plans::judged(), "goal": "Faster recall", "machine": "devbox", "tickets": tickets}),
    )
    .await;
    assert!(r.success, "{r:?}");
    let plan: uuid::Uuid = r.output["proposed"]["plan_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    d.approve_plan(plan, 1, &By::you()).await.unwrap();
    let key = workforce_desk::grant::plan_key(plan);
    carry(&crew, &there, &key, 1).await;
    let doing = |n: usize| {
        let d = d.clone();
        async move {
            let t = d
                .plan(plan)
                .await
                .ok()?
                .tickets
                .get(n)?
                .ticket
                .ticket
                .clone();
            t.assignee
                .filter(|_| t.state == TicketState::Doing)
                .map(|a| (t.id, a.id))
        }
    };
    eventually("the first started there", async || doing(0).await).await;
    let (ticket, first) = eventually("the second started there", async || doing(1).await).await;
    let (_, first) = super::super::relay::machine_session(&first).unwrap();
    let earlier = there.view(first).unwrap();
    assert!(earlier.cwd.contains("/.worktrees/"), "{}", earlier.cwd);
    assert!(there.charge_of(first).is_some_and(|c| c.live()));

    // Its turn ends and it rests there.
    super::plan_watch::turn_ends(&there, devbox_dir.path(), &earlier, "Done for now.").await;
    // A start again there naming it as its ticket's session leaves it be,
    // and is refused as taken by it (said by an `older` Desk without it).
    {
        use workforce_desk::crew::{Crew, MachineRefused};
        let start = json!({
            "engine": "claude", "name": earlier.name, "cwd": folder, "goal": "Again",
            "prompt": "Again", "worktree": earlier.branch, "free_resting": true,
            "assigned": first.to_string(), "id": uuid::Uuid::new_v4().to_string(),
        });
        let refused = crew
            .machine_call(
                "devbox",
                Some(&key),
                main.agent_id.as_str(),
                "desk.session_start",
                start,
            )
            .await
            .unwrap_err();
        let MachineRefused::WorktreeTaken(_, holder) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(holder, (!older).then_some(first));
        assert!(
            there.view(first).unwrap().state.is_running(),
            "still the ticket's"
        );
    }
    // The person sends its ticket back.
    d.move_ticket(
        ticket,
        workforce_desk::Move {
            state: TicketState::Todo,
            before: None,
            after: None,
        },
        &By::you(),
    )
    .await
    .unwrap();

    match older {
        false => {
            let (_, again) = eventually("started again there", async || {
                doing(1)
                    .await
                    .filter(|(_, s)| !s.ends_with(&first.to_string()))
            })
            .await;
            let (_, again) = super::super::relay::machine_session(&again).unwrap();
            let now = there.view(again).unwrap();
            assert_eq!(now.cwd, earlier.cwd, "in the same worktree");
            assert_eq!(
                there.view(first).unwrap().state,
                workforce_desk::model::SessionState::Stopped
            );
            assert!(there.view(first).unwrap().ended_as_started().is_none());
        }
        true => {
            let why = eventually("the plan paused", async || {
                let p = d.plan(plan).await.ok()?;
                (p.summary.plan.paused == Some(workforce_desk::plan::Paused::StartFailing))
                    .then_some(p.summary.paused_why)
                    .flatten()
            })
            .await;
            assert!(
                why.contains("can't start on devbox") && why.contains("is in use"),
                "{why}"
            );
            assert!(there.view(first).unwrap().state.is_running(), "left alone");
        }
    }
    poller.abort();
}

/// A plan's start on devbox whose worktree folder there holds another
/// branch's work: refused as taken while its boss acts within Desk; at Act
/// fully, as devbox itself judges it, started beside it in a folder of its
/// own on its own branch, what was there left as it was.
#[tokio::test(flavor = "multi_thread")]
async fn at_act_fully_a_machine_start_goes_around_a_worktree_held_there() {
    for full in [false, true] {
        with_test_pool(workforce_desk::store::build_pool, |mac_pool| async move {
            with_test_pool(
                workforce_desk::store::build_pool,
                |devbox_pool| async move {
                    beside_on_devbox(mac_pool, devbox_pool, full).await;
                },
            )
            .await;
        })
        .await;
    }
}

async fn beside_on_devbox(
    mac_pool: workforce_postgres::PostgresPool,
    devbox_pool: workforce_postgres::PostgresPool,
    full: bool,
) {
    use workforce_common::oversight::Level;
    use workforce_desk::crew::{Crew, MachineRefused};
    let (mac_dir, devbox_dir, repo) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    git_repo(repo.path()).await;
    let config = if full { MAIN_FULL } else { MAIN };
    let (main, state, d, _llm) = super::plans::hub_with(mac_dir.path(), mac_pool, config).await;
    let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
    let (theirs, _llm) = agent(devbox_dir.path(), "desk", "ok").await;
    write_config(&theirs, MAIN);
    let there_state = hub(std::slice::from_ref(&theirs));
    let there = machine_desk(devbox_pool, devbox_dir.path()).await;
    let there_crew = CrewHub::start(
        Arc::clone(&there_state),
        there.clone(),
        FAST,
        CancellationToken::new(),
    );
    let served = super::super::relay::routes(Arc::clone(&there_state), Arc::clone(&there_crew));
    let token = there_state.auth_token.clone();
    let carried: Arc<parking_lot::Mutex<Vec<RelayCall>>> = Arc::default();
    let poller = carrying(&crew, &there, &served, &token, &carried, false);
    let level = if full { Level::Full } else { Level::Act };
    eventually("its level", async || {
        crew.read_spent_today(&crew.overseers()).await;
        let (_, o) = crew.overseer_named("desk")?;
        (crew.level_now("desk", &o).0 == level).then_some(())
    })
    .await;

    let folder = repo.path().to_string_lossy().into_owned();
    let plan = plan_on_devbox(&main, &d, "Speed up recall", &folder).await;
    let key = workforce_desk::grant::plan_key(plan);
    carry(&crew, &there, &key, 1).await;
    ticket_session(&d, plan).await;
    if full {
        eventually("devbox holds it at Act fully", async || {
            there_crew.served_full("home/desk").map(drop)
        })
        .await;
    }

    let held = repo.path().join(".worktrees/des-9");
    let at = held.to_string_lossy().into_owned();
    let out = crate::git_hardening::hardened_git()
        .arg("-C")
        .arg(repo.path())
        .args(["worktree", "add", "-q", "-b", "someone-else", &at])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    std::fs::write(held.join("theirs.rs"), "fn theirs() {}").unwrap();
    let start = json!({
        "engine": "claude", "name": "DES-9", "cwd": folder, "goal": "Beside",
        "prompt": "Beside", "worktree": "des-9",
        "id": uuid::Uuid::new_v4().to_string(),
    });
    let made = crew
        .machine_call(
            "devbox",
            Some(&key),
            main.agent_id.as_str(),
            "desk.session_start",
            start,
        )
        .await;
    match (full, made) {
        (false, Err(MachineRefused::WorktreeTaken(why, _))) => {
            assert!(why.contains("on someone-else"), "{why}");
        }
        (true, Ok(s)) => {
            let cwd = s["cwd"].as_str().unwrap();
            assert!(cwd.ends_with("/.worktrees/des-9-2"), "{s}");
            assert_eq!(s["branch"], "des-9", "{s}");
        }
        (_, made) => panic!("{made:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(held.join("theirs.rs")).unwrap(),
        "fn theirs() {}"
    );
    poller.abort();
}

/// A machine's refusal of a start as its worktree taken says the session
/// holding it when it names one by its id; one that isn't an id, or none,
/// is no holder.
#[test]
fn a_machines_taken_refusal_carries_its_holder() {
    use workforce_desk::crew::MachineRefused;
    let h = uuid::Uuid::new_v4();
    let taken = |holder: Value| {
        super::super::machine_refusal(
            "devbox",
            &json!({"error": "In use.", "code": workforce_desk::worktree::TAKEN, "holder": holder}),
        )
    };
    assert!(
        matches!(taken(json!(h.to_string())), MachineRefused::WorktreeTaken(w, Some(x)) if w == "In use." && x == h)
    );
    assert!(matches!(
        taken(json!("nope")),
        MachineRefused::WorktreeTaken(_, None)
    ));
    assert!(matches!(
        taken(Value::Null),
        MachineRefused::WorktreeTaken(_, None)
    ));
    assert!(matches!(
        super::super::machine_refusal("devbox", &json!({"code": workforce_desk::grant::NOT_HELD})),
        MachineRefused::NotHeld(w) if w == "devbox refused it."
    ));
    // As every Desk that takes a start's id says it, with no code.
    let said = format!("the session {h} has started already");
    assert!(matches!(
        super::super::machine_refusal("devbox", &json!({ "error": said })),
        MachineRefused::StartedAlready(w) if w == said
    ));
}
