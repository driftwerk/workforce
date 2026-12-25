//! The rich blocks' whole syntax, read when the boss is about to write one:
//! from its own tools in a turn it runs itself, and through the MCP a Claude
//! Code boss calls them by, each in the conversation the call is made in.

use super::super::rich::NAME;
use super::*;
use crate::mcp_turn::{ClientTimeout, McpExposure, RoundTools};
use workforce_agent::runner::{SessionContext, CURRENT_SESSION_ID};
use workforce_agent::tools::Tool as _;
use workforce_common::rich::RichFeatures;

const WATCH: &str = "[oversight]\nenabled = true\nlevel = \"watch\"\n";

/// A conversation of `boss` whose client draws `rendered`.
fn drawing(boss: &AgentService, rendered: &str) -> String {
    let mut session =
        workforce_common::session::Session::new(DESK_CHANNEL, PERSON, boss.agent_id.as_str());
    session.set_rendered_rich(RichFeatures::from_names([rendered]));
    boss.sessions.save(&session).unwrap();
    session.id
}

fn guide_of(output: &Value) -> String {
    output["rich_output"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_reads_the_rich_blocks_its_chat_draws_on_either_engine() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) = overseeing(dir.path(), pool, "ok", WATCH, &[]).await;
        let config = boss.workspace.join("config.toml");
        let kept = std::fs::read_to_string(&config).unwrap_or_default();
        std::fs::write(
            &config,
            format!("{kept}\n[rich]\ntables = true\ncharts = true\n"),
        )
        .unwrap();
        boss.reload_config().await.unwrap();
        let tables = drawing(&boss, "tables");
        let nothing = drawing(&boss, "maps");
        let whole = RichFeatures::from_names(["tables"]).system_block().unwrap();

        let tool = boss.tools.get(NAME).expect("the boss has the guide");
        let run_in = |sid: String| {
            let tool = Arc::clone(&tool);
            CURRENT_SESSION_ID.scope(sid, async move { tool.execute(json!({})).await.unwrap() })
        };
        let own = run_in(tables.clone()).await;
        assert!(own.success, "{:?}", own.error);
        assert_eq!(guide_of(&own.output), whole.trim_start());
        assert!(guide_of(&own.output).contains("```wf-table"));
        assert!(
            !guide_of(&own.output).contains("wf-chart"),
            "the client draws no charts"
        );
        let none = run_in(nothing.clone()).await;
        assert!(
            guide_of(&none.output).contains("draws no rich blocks"),
            "{}",
            none.output
        );

        let bound = |sid: String| {
            SessionContext {
                id: Some(sid),
                user_id: Some(PERSON.to_string()),
                ..SessionContext::default()
            }
            .scope(async {
                RoundTools::bind(
                    &boss,
                    PERSON,
                    McpExposure::Patterns(Arc::from(["crew.*".to_string()])),
                    None,
                    ClientTimeout::CLAUDE_CODE,
                )
                .expect("the boss's crew tools are served")
            })
        };
        let round = bound(tables).await;
        let called =
            crate::mcp_turn::testing::call(round.endpoint(), &NAME.replace('.', "_"), json!({}))
                .await;
        let (is_error, text) = crate::mcp_turn::testing::text_of(&called);
        assert!(!is_error, "{text}");
        let served: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(guide_of(&served), whole.trim_start());
    })
    .await;
}
