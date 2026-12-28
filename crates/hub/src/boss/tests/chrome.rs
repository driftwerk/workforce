//! DW-964: a boss's rounds in the person's own Desk (its Watch, a thread
//! of its DM, a work channel) are the person's to use their Chrome in,
//! though no card can be put to them there; main's front hands it to a
//! helper (DW-1302 §4).

use std::sync::Mutex as StdMutex;

use workforce_agent::tools::computer::{decide_unattended, ComputerGate};
use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_core::computer::Verdict;

use super::*;
use crate::boss::store::{Holder, ItemKind};
use crate::desk_computer::testing::{sarah_holds, Elsewhere, UNBOUND};
use crate::desk_computer::HubComputerGate;

/// Decides, in each round that calls it, opening a page in the person's
/// Chrome as that round's own calls are decided: by the boss's gate, and
/// with no card to put when the round has none.
struct Opens {
    gate: HubComputerGate,
    tools: ToolRegistry,
    decided: StdMutex<Vec<(bool, Verdict)>>,
}

#[async_trait]
impl Tool for Opens {
    fn name(&self) -> &str {
        "chrome.opens"
    }
    fn description(&self) -> &str {
        "opens a page in the person's Chrome"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn execute(&self, _input: Value) -> eyre::Result<ToolResult> {
        let cardless = workforce_agent::runner::current_turn_approvals().is_none();
        let verdict = decide_unattended(
            Some(&self.gate as &dyn ComputerGate),
            &self.tools,
            "browser.navigate",
            &json!({}),
        )
        .map(|d| d.verdict)
        .unwrap_or_else(|| panic!("the gate decides the browser"));
        self.decided.lock().unwrap().push((cardless, verdict));
        Ok(ToolResult::success(json!({"ok": true}), 0))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_boss_acting_fully_uses_the_persons_chrome_in_its_watch_and_helpers_never_in_main() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let oversight =
            format!("{UNBOUND}runtime = \"conversation\"\nwake = {{ settle_seconds = 0 }}\n");
        let hub = Hub::start(dir.path(), pool, &kept, &oversight).await;
        sarah_holds();
        crate::desk_computer::judge_unbound_with(Box::new(|_| true));
        let tools = ToolRegistry::new();
        tools.register(Arc::new(Elsewhere("browser.navigate")));
        let opens = Arc::new(Opens {
            gate: HubComputerGate::for_agent(
                hub.d.computer(),
                &hub.overseer.config,
                &crate::serve::ComputerSubject {
                    agent: BOSS.into(),
                    name: None,
                    workspace: hub.overseer.workspace.clone(),
                },
            ),
            tools,
            decided: StdMutex::default(),
        });
        hub.overseer
            .tools
            .register(Arc::clone(&opens) as Arc<dyn Tool>);
        let sessions = hub.overseer.sessions.as_ref();
        let main = hub.conversation().await;
        crate::boss::channels::shows(sessions, &main.id.to_string()).unwrap();
        let watch = crate::boss::channels::keep_watch(&hub.bosses, sessions, &main)
            .await
            .unwrap();
        let now = Utc::now();
        let item = kept
            .store
            .add_item(&WorkItem {
                id: Uuid::new_v4(),
                conversation: main.id,
                parent: None,
                position: 0,
                kind: ItemKind::Task,
                title: "The mockup".into(),
                detail: String::new(),
                state: ItemState::Doing,
                holder: Holder::Boss,
                ticket: None,
                pr: None,
                watch: None,
                waits_on: None,
                due_at: None,
                due_told_at: None,
                evidence: None,
                source: None,
                carries: 0,
                carry_at: None,
                replied_at: None,
                created_at: now,
                updated_at: now,
                done_at: None,
                held_by: None,
            })
            .await
            .unwrap();
        let (helper, _) = crate::boss::helpers::start(
            &hub.bosses,
            sessions,
            &main,
            &item,
            "",
            chrono_tz::Tz::UTC,
        )
        .await
        .unwrap();

        let in_main = "Open the mockup from main";
        hub.calls(in_main, "chrome.opens", json!({})).await;
        hub.tell(&main, NoticeKind::Person, in_main).await;
        eventually("main's front refuses it", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(crate::boss::front::NOT_RUN))
                .then_some(())
        })
        .await;
        assert!(opens.decided.lock().unwrap().is_empty(), "never in main");

        for (c, marker) in [
            (&watch, "Open the mockup from the Watch"),
            (&helper, "Open the mockup from the helper"),
        ] {
            hub.calls(marker, "chrome.opens", json!({})).await;
            hub.tell(c, NoticeKind::TurnEnd, marker).await;
            let (cardless, verdict) =
                eventually(marker, async || opens.decided.lock().unwrap().pop()).await;
            assert!(
                cardless,
                "{marker}: a boss's round puts no card to the person"
            );
            assert!(
                matches!(verdict, Verdict::Run { .. }),
                "{marker}: {verdict:?}"
            );
        }
    })
    .await;
}
