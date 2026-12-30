//! The person's yes to a card that says a turn may be charged, carried to
//! what it starts.

use super::*;
use workforce_common::model_limit::ModelHold;
use workforce_desk::crew::Suggestion;

/// The boss suggests each start, and may suggest handoffs.
const SUGGESTS: &str =
    "[oversight]\nenabled = true\nlevel = \"suggest\"\n[oversight.act]\nhand_off = true\n[oversight.work]\nparallel = 6\n";

/// A stand-in Claude Code, installed and signed in with no account named.
fn signed_in_cli(dir: &Path) -> PathBuf {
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
