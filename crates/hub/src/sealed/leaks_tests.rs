//! Sealed memory through the memory and notes tools, place by place: it is
//! kept and recalled in the person's private place, across conversations,
//! and nowhere else (the design's threat model, DW-965).

use std::future::Future;
use std::sync::Arc;

use serde_json::{json, Value};
use workforce_agent::runner::{
    with_desk, with_tool_whitelist, ToolWhitelist, CURRENT_CHANNEL_ID, CURRENT_CHAT_ORIGIN,
    CURRENT_MEMORY_FENCE, CURRENT_USER_ID, CURRENT_VOICE_CHANNEL, CURRENT_WORKSPACE_ID,
};
use workforce_agent::tools::Tool;
use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
use workforce_common::seal::Scopes;
use workforce_core::types::AgentId;
use workforce_memory::in_memory::InMemoryStore;
use workforce_memory::store::MemoryStore;
use workforce_memory::types::MemoryFilter;

use super::memory_rows::sealed;
use super::turn::SEALED_UNKNOWN;
use super::SealedMemory;
use crate::memory_tool::MemoryTool;
use crate::notes_tool::NotesTool;

struct Robin {
    sealed: Arc<SealedMemory>,
    store: Arc<dyn MemoryStore>,
    dir: tempfile::TempDir,
}

impl Robin {
    fn new() -> Self {
        Self {
            sealed: sealed().0,
            store: Arc::new(InMemoryStore::new()),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn memory_as(&self, agent: &str) -> MemoryTool {
        MemoryTool::new(
            Arc::clone(&self.store),
            AgentId::new(agent),
            self.dir.path().to_path_buf(),
        )
        .with_sealed(Arc::clone(&self.sealed))
    }

    async fn memory(&self, input: Value) -> (bool, Value, Option<String>) {
        let got = self.memory_as("robin").execute(input).await.unwrap();
        (got.success, got.output, got.error)
    }

    async fn notes(&self, input: Value) -> (bool, Value) {
        let got = NotesTool::with_store(
            self.dir.path().to_path_buf(),
            Arc::clone(&self.store),
            AgentId::new("robin"),
        )
        .with_sealed(Arc::clone(&self.sealed))
        .execute(input)
        .await
        .unwrap();
        (got.success, got.output)
    }

    async fn remember(&self, content: &str, sealed: bool) -> (bool, Value, Option<String>) {
        self.memory(json!({ "action": "remember", "content": content, "sealed": sealed }))
            .await
    }

    async fn recalled(&self, query: &str) -> Vec<String> {
        let (ok, out, _) = self
            .memory(json!({ "action": "recall", "query": query }))
            .await;
        assert!(ok);
        contents(&out["sealed"])
    }

    async fn plain_memories(&self) -> usize {
        self.store
            .count(MemoryFilter::system_unscoped())
            .await
            .unwrap()
    }
}

fn contents(items: &Value) -> Vec<String> {
    items
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| i["content"].as_str().unwrap().to_string())
        .collect()
}

fn scopes(names: &[&str]) -> Scopes {
    names.iter().map(|n| n.to_string()).collect()
}

fn as_person<F: Future>(person: &str, fut: F) -> impl Future<Output = F::Output> {
    CURRENT_USER_ID.scope(person.to_string(), fut)
}

/// A conversation of its own: a run whose flag starts unread.
fn conversation<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    workforce_agent::personal::scoped(false, fut)
}

fn desk(place: DeskPlace, attended: bool, relayed: bool) -> Option<DeskScope> {
    Some(DeskScope {
        target: DeskTarget::of_turn(&place, "desk", None, false),
        owner: "ann".into(),
        attended,
        relayed,
        relayed_by: None,
    })
}

fn in_desk_dm<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    with_desk(desk(DeskPlace::Dm { thread: None }, true, false), fut)
}

/// A turn of a message Slack delivered in `channel`.
async fn in_slack<F: Future>(channel: &str, chat: bool, fut: F) -> F::Output {
    CURRENT_WORKSPACE_ID
        .scope("T1".into(), in_slack_command(channel, chat, fut))
        .await
}

/// A turn of a slash command typed in `channel`: no workspace.
async fn in_slack_command<F: Future>(channel: &str, chat: bool, fut: F) -> F::Output {
    CURRENT_CHANNEL_ID
        .scope(channel.to_string(), CURRENT_CHAT_ORIGIN.scope(chat, fut))
        .await
}

/// Ann keeps one item of each kind with Robin in her Desk DM: what her bank
/// said, and what she asked be kept between them.
async fn ann_keeps(robin: &Robin) {
    as_person(
        "ann",
        in_desk_dm(async {
            conversation(async {
                workforce_agent::personal::calling("bank.transactions");
                let (ok, out, _) = robin
                    .remember("rent leaves NatWest on the 3rd", false)
                    .await;
                assert!(ok);
                assert_eq!(out["scopes"], json!(["bank"]));
            })
            .await;
            conversation(async {
                let (ok, out, _) = robin
                    .remember("the dentist visit is about an abscess", true)
                    .await;
                assert!(ok);
                assert_eq!(out["scopes"], json!(["private"]));
            })
            .await;
        }),
    )
    .await;
}

#[tokio::test]
async fn a_bank_read_turn_keeps_sealed_never_in_the_memory_store_and_a_later_dm_recalls_it() {
    let robin = Robin::new();
    as_person(
        "ann",
        in_desk_dm(conversation(async {
            let (ok, _, _) = robin.remember("likes short answers", false).await;
            assert!(ok);
            workforce_agent::personal::calling("bank.balances");
            let (ok, out, _) = robin
                .memory(json!({
                    "action": "remember",
                    "content": "balance is £212 on the 20th",
                    "layer": "team",
                    "visibility": "global",
                }))
                .await;
            assert!(ok);
            assert_eq!(out["status"], "sealed");
            assert_eq!(out["personal_read"], true);
            assert_eq!(out["sealed_scopes"], json!(["bank"]));
        })),
    )
    .await;
    assert_eq!(
        robin.plain_memories().await,
        1,
        "only the plain keep reached memory"
    );

    let (recalled, read, kept) = as_person(
        "ann",
        in_desk_dm(conversation(async {
            let recalled = robin.recalled("balance on the 20th").await;
            let read = (
                workforce_agent::personal::read(),
                workforce_agent::personal::scopes(),
            );
            let (_, kept, _) = robin.remember("wants a cushion of £500", false).await;
            (recalled, read, kept)
        })),
    )
    .await;
    assert_eq!(recalled, ["balance is £212 on the 20th"]);
    assert_eq!(
        read,
        (true, scopes(&["bank"])),
        "a recall marks the conversation"
    );
    assert_eq!(
        kept["status"], "sealed",
        "what follows a recall is sealed too"
    );
    assert_eq!(kept["scopes"], json!(["bank"]));
    assert_eq!(robin.plain_memories().await, 1);
}

#[tokio::test]
async fn a_recall_marks_the_session_with_its_scopes() {
    use workforce_common::session::{InMemorySessionStore, Session, SessionStore};
    let robin = Robin::new();
    ann_keeps(&robin).await;
    let sessions: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
    let mut session = Session::new("desk", "ann", "robin");
    sessions.save(&session).unwrap();
    as_person(
        "ann",
        in_slack(
            "D42",
            true,
            conversation(async {
                assert_eq!(robin.recalled("dentist").await.len(), 1);
                crate::turn_loop::extraction::note_personal_read(&sessions, &mut session, &[]);
            }),
        ),
    )
    .await;
    let saved = sessions.get(&session.id).unwrap().unwrap();
    assert!(saved.read_personal());
    assert_eq!(saved.read_scopes(), scopes(&["private"]));
}

#[tokio::test]
async fn sealed_items_never_come_back_outside_the_private_place() {
    let robin = Robin::new();
    ann_keeps(&robin).await;
    let room = DeskPlace::Room {
        room: uuid::Uuid::nil(),
        name: "family".into(),
        thread: None,
    };
    let in_room = as_person(
        "ann",
        with_desk(desk(room, true, false), async {
            (
                robin.recalled("dentist rent").await,
                robin.remember("x", true).await.0,
            )
        }),
    )
    .await;
    assert_eq!(in_room, (Vec::<String>::new(), false));
    let legacy = as_person(
        "ann",
        with_desk(
            desk(DeskPlace::LegacyRoom { slug: "old".into() }, true, false),
            robin.recalled("dentist"),
        ),
    )
    .await;
    assert!(legacy.is_empty());

    for (channel, chat) in [("C123", true), ("G123", true), ("", true), ("D42", false)] {
        let seen = as_person(
            "ann",
            in_slack(channel, chat, robin.recalled("dentist rent")),
        )
        .await;
        assert!(seen.is_empty(), "{channel:?} chat={chat}");
    }
    let unscoped = as_person("ann", robin.recalled("dentist rent")).await;
    assert!(
        unscoped.is_empty(),
        "an MCP client, the CLI, a worker: no place at all"
    );
    let command = as_person(
        "ann",
        in_slack_command("D42", true, robin.recalled("dentist rent")),
    )
    .await;
    assert!(
        command.is_empty(),
        "a slash command, typed in anyone's DM, answers where others see it"
    );
    let spoken = as_person(
        "ann",
        in_slack(
            "D42",
            true,
            CURRENT_VOICE_CHANNEL.scope("voice-pe".into(), robin.recalled("dentist")),
        ),
    )
    .await;
    assert!(spoken.is_empty(), "a satellite speaker is in a room");
    let automated = as_person(
        "ann",
        in_slack(
            "D42",
            true,
            crate::hub_core::origins::descending_from(
                Some("monitor".into()),
                robin.recalled("dentist"),
            ),
        ),
    )
    .await;
    assert!(automated.is_empty());

    let slack_dm = as_person("ann", in_slack("D42", true, robin.recalled("dentist rent"))).await;
    assert_eq!(
        slack_dm,
        ["the dentist visit is about an abscess"],
        "the bank never off Desk"
    );
    let desk_dm = as_person("ann", in_desk_dm(robin.recalled("dentist rent"))).await;
    assert_eq!(desk_dm.len(), 2);
    let call = as_person(
        "ann",
        with_desk(desk(DeskPlace::Call, true, false), robin.recalled("rent")),
    )
    .await;
    assert_eq!(call, ["rent leaves NatWest on the 3rd"]);
}

#[tokio::test]
async fn unwatched_work_recalls_only_naming_the_scope_and_nothing_outward() {
    let robin = Robin::new();
    ann_keeps(&robin).await;
    let unwatched = |tools: Option<&[&str]>| {
        let whitelist = tools
            .map(|t| ToolWhitelist::for_turn(&t.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
        as_person(
            "ann",
            with_desk(
                desk(DeskPlace::Dm { thread: None }, false, false),
                with_tool_whitelist(whitelist, robin.recalled("dentist rent")),
            ),
        )
    };
    assert_eq!(
        unwatched(Some(&["bank", "memory"])).await,
        ["rent leaves NatWest on the 3rd"],
        "beside the bank's tools, only what is sealed to the bank"
    );
    assert_eq!(
        unwatched(Some(&["memory.recall"])).await,
        ["the dentist visit is about an abscess"]
    );
    assert!(unwatched(Some(&["memory", "slack.post_message"]))
        .await
        .is_empty());
    assert!(unwatched(Some(&["bank", "memory", "web.search"]))
        .await
        .is_empty());
    assert!(unwatched(None).await.is_empty());

    let heartbeat = as_person(
        "ann",
        crate::hub_core::origins::descending_from(
            Some("heartbeat".into()),
            in_desk_dm(robin.recalled("dentist")),
        ),
    )
    .await;
    assert!(
        heartbeat.is_empty(),
        "work descending from automation needs the scope named"
    );
    let relayed = as_person(
        "ann",
        with_desk(
            desk(DeskPlace::Dm { thread: None }, true, true),
            robin.recalled("dentist"),
        ),
    )
    .await;
    assert!(
        relayed.is_empty(),
        "the overseer's relay of a turn needs it named"
    );
}

#[tokio::test]
async fn the_overseer_s_own_conversation_never_keeps_or_recalls_them() {
    let robin = Robin::new();
    ann_keeps(&robin).await;
    let fence = format!(
        "robin\t{}family",
        workforce_memory::group_tagged::LINK_BOSS_TAG_PREFIX
    );
    let (seen, kept) = as_person(
        "ann",
        in_desk_dm(CURRENT_MEMORY_FENCE.scope(fence, async {
            (
                robin.recalled("dentist rent").await,
                robin.remember("y", true).await,
            )
        })),
    )
    .await;
    assert!(seen.is_empty());
    assert!(!kept.0);
}

#[tokio::test]
async fn another_person_or_agent_never_sees_or_forgets_them() {
    let robin = Robin::new();
    ann_keeps(&robin).await;
    let ann_id = as_person(
        "ann",
        in_desk_dm(async {
            let (_, out, _) = robin.memory(json!({ "action": "sealed" })).await;
            out["sealed"][0]["id"].as_str().unwrap().to_string()
        }),
    )
    .await;
    let (seen, forgot) = as_person(
        "bob",
        in_desk_dm(async {
            (
                robin.recalled("dentist rent").await,
                robin
                    .memory(json!({ "action": "forget", "memory_id": ann_id }))
                    .await,
            )
        }),
    )
    .await;
    assert!(seen.is_empty());
    assert_eq!(forgot.2.as_deref(), Some(SEALED_UNKNOWN));
    let lex = as_person(
        "ann",
        in_desk_dm(async {
            robin
                .memory_as("lex")
                .execute(json!({ "action": "recall", "query": "dentist rent" }))
                .await
                .unwrap()
                .output
        }),
    )
    .await;
    assert!(
        lex.get("sealed").is_none(),
        "another agent of the same person"
    );
    assert_eq!(
        as_person("ann", in_desk_dm(robin.recalled("dentist rent")))
            .await
            .len(),
        2
    );
}

#[tokio::test]
async fn a_bank_read_run_can_t_seal_below_the_bank() {
    let robin = Robin::new();
    let kept = as_person(
        "ann",
        in_desk_dm(conversation(async {
            workforce_agent::personal::calling("bank.transactions");
            robin
                .remember("the therapist is paid from the joint account", true)
                .await
        })),
    )
    .await;
    assert_eq!(kept.1["scopes"], json!(["bank", "private"]));
    assert!(
        as_person("ann", in_slack("D42", true, robin.recalled("therapist")))
            .await
            .is_empty()
    );
    assert_eq!(
        as_person("ann", in_desk_dm(robin.recalled("therapist")))
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn notes_written_after_a_bank_read_are_sealed_and_recalled_later() {
    let robin = Robin::new();
    let written = as_person(
        "ann",
        in_desk_dm(conversation(async {
            workforce_agent::personal::calling("bank.accounts");
            robin.notes(
                json!({ "action": "append_memory", "content": "the ISA allowance is nearly used" }),
            )
            .await
        })),
    )
    .await;
    assert!(written.0);
    assert_eq!(written.1["status"], "sealed");
    assert_eq!(robin.plain_memories().await, 0);
    let recalled = as_person(
        "ann",
        in_desk_dm(conversation(robin.recalled("ISA allowance"))),
    )
    .await;
    assert_eq!(recalled, ["the ISA allowance is nearly used"]);
}

#[tokio::test]
async fn forgetting_is_the_person_s_where_the_seal_may_be_read_and_forget_all_reaches_every_scope()
{
    let robin = Robin::new();
    ann_keeps(&robin).await;
    let ids = as_person(
        "ann",
        in_desk_dm(async {
            let (_, out, _) = robin.memory(json!({ "action": "sealed" })).await;
            out["sealed"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    (
                        i["content"].as_str().unwrap().to_string(),
                        i["id"].as_str().unwrap().to_string(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        }),
    )
    .await;
    let bank_id = ids["rent leaves NatWest on the 3rd"].clone();
    let off_desk = as_person(
        "ann",
        in_slack(
            "D42",
            true,
            robin.memory(json!({ "action": "forget", "memory_id": bank_id })),
        ),
    )
    .await;
    assert_eq!(
        off_desk.2.as_deref(),
        Some(SEALED_UNKNOWN),
        "the bank's seal isn't read in Slack"
    );
    let in_channel = as_person(
        "ann",
        in_slack(
            "C1",
            true,
            robin.memory(json!({ "action": "forget_sealed" })),
        ),
    )
    .await;
    assert!(!in_channel.0);
    let unwatched = as_person(
        "ann",
        with_desk(
            desk(DeskPlace::Dm { thread: None }, false, false),
            with_tool_whitelist(
                Some(ToolWhitelist::for_turn(&["memory".to_string()])),
                robin.memory(json!({ "action": "forget_sealed" })),
            ),
        ),
    )
    .await;
    assert!(!unwatched.0, "nothing is shredded with nobody watching");
    let all = as_person(
        "ann",
        in_slack(
            "D42",
            true,
            robin.memory(json!({ "action": "forget_sealed" })),
        ),
    )
    .await;
    assert_eq!(all.1["forgotten"], 2);
    assert!(as_person("ann", in_desk_dm(robin.recalled("dentist rent")))
        .await
        .is_empty());
}

#[tokio::test]
async fn a_recall_about_something_else_brings_nothing_sealed_and_marks_nothing() {
    let robin = Robin::new();
    ann_keeps(&robin).await;
    let (seen, read) = as_person(
        "ann",
        in_desk_dm(conversation(async {
            (
                robin.recalled("what's on the go for us?").await,
                workforce_agent::personal::read(),
            )
        })),
    )
    .await;
    assert!(seen.is_empty());
    assert!(!read, "nothing sealed came into the turn");
}

const IBAN: &str = "GB82 WEST 1234 5698 7654 32";

/// Every file the notes tool wrote under `dir`, read whole.
fn notes_written(dir: &std::path::Path) -> String {
    crate::financial_backfill::walk(dir)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect()
}

#[tokio::test]
async fn remembering_an_iban_keeps_it_sealed_and_a_new_conversation_recalls_it() {
    let robin = Robin::new();
    let content = format!("rent goes to {IBAN}");
    let (ok, out, _) = as_person(
        "ann",
        in_desk_dm(conversation(robin.remember(&content, false))),
    )
    .await;
    assert!(ok);
    assert_eq!(out["status"], "sealed");
    assert_eq!(out["scopes"], json!(["private"]));
    assert_eq!(robin.plain_memories().await, 0, "nothing plain was kept");
    let recalled = as_person(
        "ann",
        in_desk_dm(conversation(robin.recalled("rent goes to"))),
    )
    .await;
    assert_eq!(recalled, [content]);
}

#[tokio::test]
async fn where_it_can_t_be_sealed_it_is_kept_masked() {
    let robin = Robin::new();
    let (ok, out, _) = as_person(
        "ann",
        in_slack(
            "C1",
            true,
            conversation(robin.remember(&format!("supplier account {IBAN}"), false)),
        ),
    )
    .await;
    assert!(ok);
    assert!(out["masked"].is_string());
    let kept: Vec<String> = robin
        .store
        .list(MemoryFilter::system_unscoped())
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.content)
        .collect();
    assert_eq!(kept, ["supplier account •••• 5432"]);
}

#[tokio::test]
async fn notes_with_an_iban_are_sealed_in_the_dm_and_masked_elsewhere() {
    let robin = Robin::new();
    let (ok, out) = as_person(
        "ann",
        in_desk_dm(conversation(robin.notes(json!({
            "action": "write_daily",
            "content": format!("paid rent to {IBAN}"),
        })))),
    )
    .await;
    assert!(ok);
    assert_eq!(out["status"], "sealed");
    assert!(!notes_written(robin.dir.path()).contains("WEST"));

    let (ok, out) = as_person(
        "ann",
        in_slack(
            "C1",
            true,
            conversation(robin.notes(json!({
                "action": "write_daily",
                "content": format!("supplier paid from {IBAN}"),
            }))),
        ),
    )
    .await;
    assert!(ok);
    assert!(out["masked"].is_string());
    let kept: Vec<String> = robin
        .store
        .list(MemoryFilter::system_unscoped())
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.content)
        .collect();
    assert_eq!(kept, ["supplier paid from •••• 5432"]);
    assert!(!notes_written(robin.dir.path()).contains("WEST"));
}

#[tokio::test]
async fn a_read_run_writes_no_note_in_plain_text() {
    let robin = Robin::new();
    let (ok, out) = as_person(
        "ann",
        in_desk_dm(conversation(async {
            workforce_agent::personal::calling("bank.balances");
            robin
                .notes(json!({
                    "action": "append_memory",
                    "content": "balance is £212",
                }))
                .await
        })),
    )
    .await;
    assert!(ok);
    assert_eq!(out["status"], "sealed");
    assert!(!notes_written(robin.dir.path()).contains("£212"));
}

#[tokio::test]
async fn pinning_an_iban_keeps_it_sealed_and_a_read_run_s_pin_too() {
    let robin = Robin::new();
    let (ok, out, _) = as_person(
        "ann",
        in_desk_dm(conversation(robin.memory(json!({
            "action": "pin",
            "content": format!("rent goes to {IBAN}"),
        })))),
    )
    .await;
    assert!(ok);
    assert_eq!(out["status"], "sealed");
    let (ok, out, _) = as_person(
        "ann",
        in_desk_dm(conversation(async {
            workforce_agent::personal::calling("bank.balances");
            robin
                .memory(json!({ "action": "pin", "content": "balance is £212" }))
                .await
        })),
    )
    .await;
    assert!(ok);
    assert_eq!(out["status"], "sealed");
    assert_eq!(robin.plain_memories().await, 0, "nothing plain was kept");
}
