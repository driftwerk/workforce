//! What a conversation boss's prompt and catch-up send it to crew.read for:
//! the rich blocks' syntax and its own Desk DM further back, read from its
//! own tools and through the MCP a Claude Code boss calls them by.

use super::conversing::{conversing, with_stores, Boss};
use super::*;
use crate::boss::BossStore;
use crate::mcp_turn::{ClientTimeout, McpExposure, RoundTools};
use workforce_agent::runner::{SessionContext, CURRENT_SESSION_ID};
use workforce_common::rich::RichFeatures;
use workforce_common::session::{Session, BOSS_KEY};
use workforce_postgres::PostgresPool;

/// `boss`'s crew.read of `input` in a turn of `session`, from its own tools
/// and then over MCP, each as text.
async fn read_both_ways(boss: &Arc<AgentService>, session: &str, input: Value) -> [String; 2] {
    let tool = boss
        .tools
        .get("crew.read")
        .expect("a conversation boss reads with crew.read");
    let own = CURRENT_SESSION_ID
        .scope(session.to_string(), tool.execute(input.clone()))
        .await
        .unwrap();
    assert!(own.success, "{:?}", own.error);
    let round = SessionContext {
        id: Some(session.to_string()),
        user_id: Some(PERSON.to_string()),
        ..SessionContext::default()
    }
    .scope(async {
        RoundTools::bind(
            boss,
            PERSON,
            McpExposure::Patterns(Arc::from(["crew.*".to_string()])),
            None,
            ClientTimeout::CLAUDE_CODE,
        )
        .expect("the boss's crew tools are served")
    })
    .await;
    let called = crate::mcp_turn::testing::call(round.endpoint(), "crew_read", input).await;
    let (is_error, served) = crate::mcp_turn::testing::text_of(&called);
    assert!(!is_error, "{served}");
    let own = match own.output {
        Value::String(text) => text,
        other => other.to_string(),
    };
    [own, served]
}

async fn main_of(dir: &std::path::Path, pool: PostgresPool, store: Arc<dyn BossStore>) -> Boss {
    Boss::new(dir, pool, store, &conversing("act", "nudge = true")).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_boss_reads_the_rich_blocks_its_chat_draws_on_either_engine() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = main_of(dir.path(), pool, store).await;
        let config = b.overseer.workspace.join("config.toml");
        let kept = std::fs::read_to_string(&config).unwrap_or_default();
        std::fs::write(
            &config,
            format!("{kept}\n[rich]\ntables = true\ncharts = true\n"),
        )
        .unwrap();
        b.overseer.reload_config().await.unwrap();
        let mut main = Session::new(DESK_CHANNEL, PERSON, b.overseer.agent_id.as_str());
        main.set_rendered_rich(RichFeatures::from_names(["tables"]));
        b.overseer.sessions.save(&main).unwrap();

        for read in read_both_ways(&b.overseer, &main.id, json!({ "rich_output": true })).await {
            assert!(
                read.contains("```wf-table") && !read.contains("wf-chart"),
                "{read}"
            );
        }
    })
    .await;
}

/// The catch-up of main leaves its older lines out and says crew.read with
/// the boss's own agent_id reads them: that read is the boss's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_boss_reads_its_own_desk_dm_further_back_than_its_catch_up() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = main_of(dir.path(), pool, store).await;
        let own = b.overseer.agent_id.as_str().to_string();
        let mut main = Session::new(DESK_CHANNEL, PERSON, &own);
        main.metadata = json!({ (BOSS_KEY): { "runtime": "conversation" } });
        for n in 0..12 {
            main.add_user_message(&format!("asked {n}: {}", "w".repeat(2_000)), None);
            main.add_assistant_message(&format!("answered {n}."), 1);
        }
        b.overseer.sessions.save(&main).unwrap();
        let caught_up =
            crate::agent_turn::catch_up(&main, None, None, &Default::default()).unwrap();
        assert!(
            !caught_up.contains("asked 0: ")
                && caught_up
                    .contains("crew.read with agent_id set to your own and limit up to 100"),
            "the oldest is left out, and where it is read is said"
        );

        let read = json!({ "agent_id": own, "limit": 100 });
        for read in read_both_ways(&b.overseer, &main.id, read).await {
            assert!(
                read.contains("asked 0: ") && read.contains("answered 11."),
                "{read}"
            );
        }
    })
    .await;
}
