//! The person's yes to a card that says a turn may be charged, carried to
//! what it starts.

use super::*;
use workforce_common::model_limit::ModelHold;
use workforce_desk::crew::Suggestion;

/// The boss suggests each start, and may suggest handoffs.
const SUGGESTS: &str =
    "[oversight]\nenabled = true\nlevel = \"suggest\"\n[oversight.act]\nhand_off = true\n[oversight.work]\nparallel = 6\n";

/// A stand-in Claude Code, installed and signed in with no account named.
pub(super) fn signed_in_cli(dir: &Path) -> PathBuf {
    let path = dir.join("signed-in-claude");
    workforce_common::executable::write(
        &path,
        "#!/bin/sh\ncase \"$1\" in --version) echo '2.1.300 (Claude Code)'; exit 0;; auth) echo '{\"loggedIn\":true,\"authMethod\":\"api_key\"}'; exit 0;; esac\nexec sleep 600\n",
    )
    .unwrap();
    path
}

/// A desk on that CLI that keeps no accounts, with its boss.
async fn overseen(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
) -> (Arc<AgentService>, Arc<CrewHub>, Desk, wiremock::MockServer) {
    let floor = workforce_desk::Floor {
        redactor: Some(Arc::new(crate::desk_memory::HubRedactor)),
        ..Default::default()
    };
    let d = desk_running(pool, dir, floor, signed_in_cli(dir), not_installed(dir)).await;
    eventually("Desk to read its engines", async || {
        let e = d.engines();
        e.iter()
            .any(|v| v.engine == Engine::Claude && v.installed == Some(true))
            .then_some(())
    })
    .await;
    overseeing_on(dir, d, "ok", SUGGESTS, &[], FAST).await
}

fn fable_held() -> ModelHold {
    let now = chrono::Utc::now();
    ModelHold {
        model: "fable".into(),
        window: None,
        until: now + chrono::Duration::days(2),
        said: true,
        at: now,
        over_at: None,
    }
}

/// The card `tool` makes, called with `input`.
async fn card(boss: &AgentService, d: &Desk, tool: &str, input: Value) -> Suggestion {
    eventually("the boss's tools", async || {
        boss.tools.has(tool).then_some(())
    })
    .await;
    let made = boss.tools.get(tool).unwrap().execute(input).await.unwrap();
    let id = made.output["suggestion_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{made:?}"));
    d.store().suggestion(id).await.unwrap().unwrap()
}

/// The person accepts `card`, which is then done, as their answer leaves it:
/// one still open counts against what the boss may suggest.
async fn accepted(crew: &CrewHub, d: &Desk, mut card: Suggestion) {
    crew.accept(&card).await.unwrap();
    card.state = SuggestionState::Done;
    d.store().put_suggestion(&card).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_yes_to_a_handoffs_card_that_warned_starts_it_on_the_held_login() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, d, _llm) = overseen(dir.path(), pool).await;
        let s = new_session(&d, dir.path(), "acme-api").await;
        let input = json!({"session_id": s.id.to_string(), "engine": "claude",
            "reason": "It needs a fresh start."});
        let silent = card(&boss, &d, "crew.handoff", input.clone()).await;
        d.hold_own_sign_in(fable_held());

        // Made before the hold: the person wasn't told, and nothing starts.
        assert!(!silent.text.contains(Desk::MAY_CHARGE), "{}", silent.text);
        let refused = crew.accept(&silent).await.unwrap_err();
        assert!(refused.contains("didn't say so"), "{refused}");
        assert_eq!(d.list().len(), 1);

        let warned = card(&boss, &d, "crew.handoff", input).await;
        assert!(warned.text.ends_with(Desk::MAY_CHARGE), "{}", warned.text);
        crew.accept(&warned).await.unwrap();
        assert_eq!(d.list().len(), 2, "started on their yes");
    })
    .await;
}

/// The warning on a card is Desk's alone: words of a boss's own that read as
/// one, in a goal or a session's name, make no card, and its boss is told.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_whose_warning_isnt_desks_isnt_made() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, d, _llm) = overseen(dir.path(), pool).await;
        let named = format!("acme {}", Desk::MAY_CHARGE);
        let s = new_session(&d, dir.path(), &named).await;
        let folder = dir.path().to_string_lossy().into_owned();
        let goal = format!("Fix it. {}", Desk::MAY_CHARGE);
        let asked = [
            (
                "crew.start_session",
                json!({"folder": &folder, "goal": goal, "reason": "It is next.", "new": true}),
            ),
            (
                "crew.handoff",
                json!({"session_id": s.id.to_string(), "engine": "claude",
                    "reason": "It needs a fresh start."}),
            ),
        ];
        let open = async |tool: &str| {
            let agent = boss.agent_id.as_str();
            d.store().open_suggestions(agent, tool).await.unwrap()
        };
        for (tool, input) in &asked {
            eventually("the boss's tools", async || {
                boss.tools.has(tool).then_some(())
            })
            .await;
            let made = boss.tools.get(tool).unwrap().execute(input.clone()).await;
            let made = made.unwrap();
            assert!(!made.success, "{tool}: {made:?}");
            let why = made.error.unwrap_or_default();
            assert!(
                why.contains("The card wasn't made") && why.contains("only Desk says"),
                "{tool}: {why}"
            );
            assert_eq!(open(tool).await, 0, "{tool}");
        }
        // Where the login is held the warning is Desk's own: made as ever.
        d.hold_own_sign_in(fable_held());
        for (tool, input) in asked {
            let warned = card(&boss, &d, tool, input).await;
            assert!(warned.text.ends_with(Desk::MAY_CHARGE), "{}", warned.text);
            assert_eq!(open(tool).await, 1, "{tool}");
        }
    })
    .await;
}

/// Each card that starts a session says what the held login may cost, and
/// starts it on the person's yes to that alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_to_a_starts_card_counts_only_where_the_card_warned() {
    use workforce_desk::board::TicketState;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, d, _llm) = overseen(dir.path(), pool).await;
        let board = d
            .create_board(workforce_desk::NewBoard {
                name: "Web".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap();
        let mut tickets = Vec::new();
        for title in ["Not held", "Held"] {
            let new = workforce_desk::NewTicket {
                board: board.id,
                title: title.into(),
                body: String::new(),
                state: Some(TicketState::Todo),
                needs: vec![],
            };
            tickets.push(d.create_ticket(new, &By::you()).await.unwrap());
        }
        let folder = dir.path().to_string_lossy().into_owned();
        let start = |goal: &str, model: Option<&str>| {
            let mut input = json!({"folder": &folder, "goal": goal, "reason": "It is next.",
                "new": true});
            if let Some(model) = model {
                input["model"] = json!(model);
            }
            input
        };
        let give = |n: usize| {
            json!({"ticket": tickets[n].key.as_deref().unwrap(), "reason": "It is next.",
                "to": {"newSession": {"folder": &folder}}})
        };
        let warns = |s: &Suggestion| s.text.contains(Desk::MAY_CHARGE);

        // Not held: said and started as before.
        for (tool, input) in [
            ("crew.start_session", start("Look around", None)),
            ("crew.assign_ticket", give(0)),
        ] {
            let had = d.list().len();
            let plain = card(&boss, &d, tool, input).await;
            assert!(!warns(&plain), "{}", plain.text);
            accepted(&crew, &d, plain).await;
            assert_eq!(d.list().len(), had + 1, "{tool}");
        }

        for (tool, input) in [
            ("crew.start_session", start("Fix the picker", None)),
            ("crew.assign_ticket", give(1)),
        ] {
            let had = d.list().len();
            d.hold_own_sign_in(fable_held());
            let warned = card(&boss, &d, tool, input).await;
            assert!(warned.text.ends_with(Desk::MAY_CHARGE), "{}", warned.text);
            assert!(workforce_desk::crew::may_charge(&warned), "{tool}");
            // As one made before the hold: they weren't told of it.
            let silent = Suggestion {
                text: "Start a session?".into(),
                ..warned.clone()
            };
            let refused = crew.accept(&silent).await.unwrap_err();
            assert!(refused.contains("didn't say so"), "{tool}: {refused}");
            assert_eq!(d.list().len(), had, "{tool}: nothing was started");
            accepted(&crew, &d, warned).await;
            assert_eq!(d.list().len(), had + 1, "{tool}: on their yes");
        }
        let given = d.ticket(tickets[1].ticket.id).await.unwrap().ticket;
        assert_eq!(given.state, TicketState::Doing);

        // Known to run another model: nothing to warn of.
        d.hold_own_sign_in(fable_held());
        let opus = start("Tidy up", Some("opus"));
        let opus = card(&boss, &d, "crew.start_session", opus).await;
        assert!(!warns(&opus), "{}", opus.text);
        accepted(&crew, &d, opus).await;
    })
    .await;
}

/// The hub's own answer to who asks, with the bearers of the person who holds
/// it: their Desk, each other kind of device paired with them, and their own
/// sign-in.
struct Bearers {
    state: Arc<GatewayState>,
    desk: String,
    others: Vec<(&'static str, String)>,
    sign_in: String,
}

fn bearers() -> Bearers {
    use crate::remote_mcp::testing::{fixture_with_devices, pair_device, pair_device_as};
    use workforce_identity::store::IdentityStore as _;
    use workforce_identity::types::{Identity, IdentityRole};
    let (fixture, devices) = fixture_with_devices(false);
    let mut holder = Identity::new("Sam", IdentityRole::SystemAdmin);
    fixture.identities.create(&holder).unwrap();
    let (_, desk) = pair_device(&fixture, &devices, &mut holder, "Desk");
    let others = ["ios_device", "voice_device"]
        .into_iter()
        .map(|kind| {
            let (_, token) = pair_device_as(&fixture, &devices, &mut holder, kind, kind);
            (kind, token)
        })
        .collect();
    let jwt =
        crate::jwt::JwtConfig::new("a-test-secret-of-at-least-32-bytes!!".into(), 3600).unwrap();
    let sign_in = crate::jwt::generate_token_with_identity(
        &jwt,
        &holder.display_name,
        holder.role,
        Some(holder.id.to_string()),
    )
    .unwrap();
    let state = Arc::try_unwrap(fixture.state)
        .ok()
        .expect("the fixture's only handle");
    Bearers {
        state: Arc::new(GatewayState {
            jwt_config: Some(jwt),
            ..state
        }),
        desk,
        others,
        sign_in,
    }
}

/// `body` sent to `uri` with `token`, and the answer.
async fn sent(app: &axum::Router, token: &str, uri: &str, body: &Value) -> (StatusCode, Value) {
    let request = Request::post(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let read = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&read).unwrap_or_default())
}

/// Every route of `d` as this hub serves it, to whom `state` lets in.
fn served(state: &Arc<GatewayState>, d: &Desk, crew: &Arc<CrewHub>) -> axum::Router {
    let crew: Arc<dyn Crew> = crew.clone();
    let config = Default::default();
    crate::desk_driver::served_with(state, &config, d.clone(), crew, None)
        .desk_routes(crate::desk_driver::admins(state))
}

/// A yes to a charge comes from the person's own Desk or their own sign-in:
/// any other device paired with them is told to go ahead from Desk.
#[tokio::test(flavor = "multi_thread")]
async fn no_other_device_of_the_persons_gives_their_yes_to_a_start() {
    use workforce_desk::board::TicketState;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, d, _llm) = overseen(dir.path(), pool).await;
        let who = bearers();
        let app = served(&who.state, &d, &crew);
        let s = new_session(&d, dir.path(), "acme-api").await;
        let worked = new_session(&d, dir.path(), "acme-web").await;
        let board = d
            .create_board(workforce_desk::NewBoard {
                name: "Web".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap();
        let ticket = workforce_desk::NewTicket {
            board: board.id,
            title: "Held".into(),
            body: String::new(),
            state: Some(TicketState::Todo),
            needs: vec![],
        };
        let ticket = d.create_ticket(ticket, &By::you()).await.unwrap().ticket.id;
        d.hold_own_sign_in(fable_held());
        let input = json!({"session_id": worked.id.to_string(), "engine": "claude",
            "reason": "It needs a fresh start."});
        let warned = card(&boss, &d, "crew.handoff", input).await;
        assert!(workforce_desk::crew::may_charge(&warned), "{}", warned.text);

        let folder = dir.path().to_string_lossy().into_owned();
        let handoff = json!({"engine": "claude", "source": "keep", "goalOnly": true,
            "mayCost": true});
        // Of a session this computer knows nothing of: refused once let in.
        let here = json!({"engine": "claude", "egressConfirmed": true,
            "folder": &folder, "goal": "Go on", "mayCost": true});
        let start = json!({"engine": "claude", "name": "web", "cwd": &folder,
            "goal": "Fix it", "mayCost": true});
        let asked = [
            ("/api/desk/sessions".to_string(), start.clone()),
            (
                format!("/api/desk/tickets/{ticket}/assign"),
                json!({"to": {"newSession": {"path": &folder, "engine": "claude"}},
                    "mayCost": true}),
            ),
            (format!("/api/desk/sessions/{}/handoff", s.id), handoff),
            (
                format!(
                    "/api/desk/machines/devbox/sessions/{}/handoff",
                    uuid::Uuid::new_v4()
                ),
                here,
            ),
            (
                format!("/api/desk/suggestions/{}/accept", warned.id),
                Value::Null,
            ),
        ];
        let had = d.list().len();
        // The same of a move to another login, and of a read of one.
        let none = uuid::Uuid::new_v4();
        let moves = [
            (
                format!("/api/desk/sessions/{}/account", s.id),
                json!({"account": none, "mayCost": true, "warnsOfCost": true}),
            ),
            (
                "/api/desk/accounts/switch-all".to_string(),
                json!({"from": null, "to": none, "mayCost": true}),
            ),
            (
                "/api/desk/accounts/check".to_string(),
                json!({"account": none, "mayCost": true}),
            ),
        ];
        for (kind, token) in &who.others {
            for (uri, body) in asked.iter().chain(&moves) {
                let (status, said) = sent(&app, token, uri, body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{kind} {uri}: {said}");
                let why = said["error"].as_str().unwrap_or_default();
                assert!(
                    why.contains("Desk on your computer"),
                    "{kind} {uri}: {said}"
                );
            }
        }
        assert_eq!(d.list().len(), had, "nothing was started");
        let kept = d.store().suggestion(&warned.id).await.unwrap().unwrap();
        assert_eq!(kept.state, SuggestionState::Open);

        // Their Desk is let in on each, and so is their own sign-in.
        for (uri, body) in asked.iter().chain(&moves) {
            d.hold_own_sign_in(fable_held());
            let (status, said) = sent(&app, &who.desk, uri, body).await;
            assert!(
                !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                "{uri}: {status} {said}"
            );
            assert!(
                !said.to_string().contains("no longer held"),
                "{uri}: {said}"
            );
        }
        assert_eq!(
            d.list().len(),
            had + 4,
            "all but the machine's, which isn't known here"
        );
        d.hold_own_sign_in(fable_held());
        let (status, said) = sent(&app, &who.sign_in, "/api/desk/sessions", &start).await;
        assert_eq!(status, StatusCode::OK, "{said}");
    })
    .await;
}

/// A card that warned of a charge is a yes to that very card: accepted from
/// the person's Desk once its login is no longer held, it goes ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_that_warned_goes_ahead_once_its_login_is_no_longer_held() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, d, _llm) = overseen(dir.path(), pool).await;
        let who = bearers();
        let app = served(&who.state, &d, &crew);
        d.hold_own_sign_in(fable_held());
        let folder = dir.path().to_string_lossy().into_owned();
        let input = json!({"folder": &folder, "goal": "Fix the picker",
            "reason": "It is next.", "new": true});
        let warned = card(&boss, &d, "crew.start_session", input).await;
        assert!(workforce_desk::crew::may_charge(&warned), "{}", warned.text);

        d.hold_own_sign_in(ModelHold {
            until: chrono::Utc::now() - chrono::Duration::minutes(1),
            ..fable_held()
        });
        assert_eq!(d.start_may_charge(Engine::Claude, None, None), None);
        let uri = format!("/api/desk/suggestions/{}/accept", warned.id);
        let (status, said) = sent(&app, &who.desk, &uri, &Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        assert_eq!(d.list().len(), 1, "started on their yes");
        let kept = d.store().suggestion(&warned.id).await.unwrap().unwrap();
        assert_eq!(kept.state, SuggestionState::Done);
    })
    .await;
}
