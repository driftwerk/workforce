//! The person's yes to a card that says a turn may be charged, carried to
//! what it starts.

use super::*;
use workforce_common::model_limit::ModelHold;
use workforce_desk::crew::Suggestion;

/// The boss suggests each start, and may suggest handoffs.
const SUGGESTS: &str =
    "[oversight]\nenabled = true\nlevel = \"suggest\"\n[oversight.act]\nhand_off = true\n";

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
    let made = boss.tools.get(tool).unwrap().execute(input).await.unwrap();
    let id = made.output["suggestion_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{made:?}"));
    d.store().suggestion(id).await.unwrap().unwrap()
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
