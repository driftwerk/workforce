//! §3.3 on a Claude Code turn: the conversation's transcript is put back
//! from the store in a home that lost it, and resumed; when the kept copy
//! is damaged, a fresh transcript is given what the conversation is owed
//! whole in that same turn.

use sha2::{Digest, Sha256};
use workforce_common::session::{CompactionKind, EngineSlot, Session, BOSS_KEY};

use super::*;
use crate::agent_turn::tests::{claude_first, hub, Hub as Claude, ALICE};
use crate::agent_turn::AgentTurnRig;
use crate::boss::store::{Holder, ItemKind, Transcript};
use crate::boss::transcript::KeptTranscripts;
use crate::boss::work::INDEX;
use crate::hub_core::subscriptions::CliKind;

/// A boss's conversation with Alice on Claude Code, one turn in, kept in
/// `store`: its transcript `slot`, kept as `body` unless the copy is
/// `damaged`, and "Ticket B" on its work list.
async fn conversing_on_claude(
    store: &Arc<dyn BossStore>,
    body: &[u8],
    damaged: bool,
) -> (Claude, EngineSlot) {
    let claude = hub(claude_first).await;
    claude.claude_login(ALICE);
    claude
        .service
        .turn_rig
        .get::<AgentTurnRig>()
        .expect("a CLI rig")
        .keep_transcripts_with(Arc::new(KeptTranscripts {
            store: Arc::clone(store),
            tz: chrono_tz::UTC,
        }));
    claude.ask(ALICE, "Start on the export.").await.unwrap();
    let agent = claude.service.agent_id.as_str().to_string();
    let dm = boss_main(&claude);
    let slot = dm
        .engine_slot(CliKind::ClaudeCode.slot_key())
        .expect("its first turn's transcript");
    let c = store
        .ensure(dm.id.parse().unwrap(), &BossKey::main(&agent, ALICE))
        .await
        .unwrap();
    let turn = store.begin_turn(c.id).await.unwrap();
    let now = Utc::now();
    store
        .add_item(&WorkItem {
            id: Uuid::new_v4(),
            conversation: c.id,
            parent: None,
            position: 0,
            kind: ItemKind::Task,
            title: "Ticket B".into(),
            name: None,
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
            work: Vec::new(),
            work_rev: 0,
            created_at: now,
            updated_at: now,
            done_at: None,
            held_by: None,
        })
        .await
        .unwrap();
    let sha256 = match damaged {
        true => Sha256::digest(b"another transcript").to_vec(),
        false => Sha256::digest(body).to_vec(),
    };
    store
        .keep_transcript(&Transcript {
            conversation: c.id,
            engine: CliKind::ClaudeCode,
            thread: slot.id.to_string(),
            body: zstd::encode_all(body, 0).unwrap(),
            sha256,
            size: i64::try_from(body.len()).unwrap(),
            turn,
            kept_at: now,
        })
        .await
        .unwrap();
    (claude, slot)
}

/// Alice's web session with the boss, marked its main conversation.
fn boss_main(claude: &Claude) -> Session {
    let agent = claude.service.agent_id.as_str();
    let sessions = &claude.service.sessions;
    let dm = sessions.get_or_create("web", ALICE, agent).unwrap();
    sessions
        .merge_metadata(
            &dm.id,
            serde_json::Map::from_iter([(
                BOSS_KEY.to_string(),
                json!({ "agent": agent, "person": ALICE, "scope": BossKey::MAIN, "runtime": "conversation" }),
            )]),
            &[],
        )
        .unwrap();
    sessions.get(&dm.id).unwrap().expect("its session")
}

/// Alice's next word to the boss, answered.
async fn turn(claude: &Claude) {
    claude.ask(ALICE, "What's next?").await.unwrap();
}

/// Where a local round's Claude Code reads the transcript `name`: in one of
/// its projects under the hub's own home.
fn put_back(name: &str) -> Option<std::path::PathBuf> {
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    std::fs::read_dir(crate::coding_sandbox::claude_projects(&home))
        .ok()?
        .flatten()
        .map(|project| project.path().join(name))
        .find(|path| path.is_file())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_home_that_lost_the_transcript_is_given_it_back_and_the_turn_resumes_it() {
    on_postgres(|_, kept| async move {
        let body = b"{\"type\":\"user\"}\n".repeat(200);
        let (claude, slot) = conversing_on_claude(&kept.store, &body, false).await;

        turn(&claude).await;

        let call = &claude.claude.calls()[1];
        assert_eq!(call.flag("--resume"), Some(slot.id.to_string().as_str()));
        let file =
            put_back(&format!("{}.jsonl", slot.id)).expect("put back where Claude Code reads it");
        let restored = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(restored, body);
        assert!(!call.text().contains(INDEX), "it holds its list");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_copy_starts_a_fresh_transcript_given_what_it_is_owed_in_that_turn() {
    on_postgres(|_, kept| async move {
        let (claude, slot) =
            conversing_on_claude(&kept.store, b"{\"type\":\"user\"}\n", true).await;
        claude.claude.script(
            Some(2),
            "echo 'No conversation found with session ID: gone' >&2\nexit 1\n",
        );

        turn(&claude).await;

        let calls = claude.claude.calls();
        assert_eq!(calls.len(), 3, "tried, then started afresh");
        assert_eq!(
            calls[1].flag("--resume"),
            Some(slot.id.to_string().as_str())
        );
        assert!(!calls[1].text().contains(INDEX));
        assert!(!calls[2].has("--resume"));
        let fresh = calls[2].text();
        assert!(
            fresh.contains(INDEX) && fresh.contains("Ticket B"),
            "{fresh}"
        );
    })
    .await;
}

/// A transcript that starts afresh is given the person's earlier asks in
/// their own words, beside the work list, on the Claude Code path: once,
/// the round that gave them saying so in its catch-up.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_transcript_is_given_the_person_s_earlier_asks_in_their_own_words() {
    on_postgres(|_, kept| async move {
        let (claude, _) = conversing_on_claude(&kept.store, b"{\"type\":\"user\"}\n", true).await;
        let store = kept.store.as_ref();
        let c = store
            .find(&BossKey::main(claude.service.agent_id.as_str(), ALICE))
            .await
            .unwrap()
            .expect("main");
        let ask = store
            .record(&crate::boss::store::NewNotice {
                conversation: c.id,
                kind: NoticeKind::Person,
                source: "desk".into(),
                about: None,
                dedupe: "dm:m0".into(),
                text: ASKED.into(),
                at: Utc::now(),
                digest: None,
            })
            .await
            .unwrap()
            .expect("recorded");
        store.give(c.id, &[ask], "c:0").await.unwrap();
        let given = store
            .person_words(c.id, Utc::now() - chrono::Duration::hours(1))
            .await
            .unwrap();
        let (round, laid) = crate::boss::inbox::laid_out(None, &given, chrono_tz::UTC);
        let round_of = crate::boss::closing::BossTurn::new("c:0".into(), &given);
        round_of.lays_out(None, laid);
        let mut dm = boss_main(&claude);
        let dm = crate::boss::hands::within_boss_turn(Some(round_of), async move {
            let row = dm.add_user_message(&round, None);
            crate::boss::closing::mark_round(&mut dm, &row, None);
            dm.add_assistant_message("On the export.", 1);
            dm
        })
        .await;
        claude.service.sessions.save(&dm).unwrap();
        claude.claude.script(
            Some(2),
            "echo 'No conversation found with session ID: gone' >&2\nexit 1\n",
        );

        turn(&claude).await;

        let fresh = claude.claude.calls()[2].text();
        assert!(
            fresh.contains(crate::boss::runner::OWN_AGAIN_HEAD) && fresh.contains("Ticket B"),
            "{fresh}"
        );
        assert_eq!(fresh.matches(ASKED).count(), 1, "{fresh}");
        assert!(
            fresh.contains("[their words: given whole again with what the person said")
                && fresh.contains("On the export."),
            "{fresh}"
        );
    })
    .await;
}

/// The person's ask a fresh transcript is given again.
const ASKED: &str =
    "Ship the export by Friday, keep the old CSV columns, and send finance the new \
                     layout before you merge it, so their month-end report still reads it.";

/// One of a Claude Code round's model calls, on a model it runs in a
/// million tokens, reading `read` tokens.
fn call(id: &str, read: u64) -> serde_json::Value {
    json!({
        "type": "assistant",
        "message": {
            "id": id,
            "model": "claude-opus-5-6",
            "content": [{ "type": "text", "text": "On it." }],
            "usage": { "input_tokens": 0, "cache_read_input_tokens": read, "output_tokens": 50 },
        },
    })
}

#[tokio::test]
async fn mains_claude_code_transcript_starts_afresh_past_its_front_budget_in_a_million_tokens() {
    let claude = hub(claude_first).await;
    claude.claude_login(ALICE);
    claude.claude.reply(
        None,
        &[
            call("msg_1", 30_000),
            call("msg_2", 64_000),
            json!({
                "type": "result",
                "subtype": "success",
                "is_error": false,
                "num_turns": 2,
                "result": "On it.",
                "usage": { "input_tokens": 0, "cache_read_input_tokens": 64_000, "output_tokens": 100 },
                "modelUsage": { "claude-opus-5-6": { "contextWindow": 1_000_000 } },
            }),
        ],
    );

    claude.ask(ALICE, "Start on the export.").await.unwrap();

    let mut session = boss_main(&claude);
    let slot = session
        .engine_slot(CliKind::ClaudeCode.slot_key())
        .expect("its transcript");
    assert_eq!(
        (slot.opened_tokens, slot.context_tokens, slot.window),
        (30_000, 64_000, 1_000_000),
        "as its CLI read it"
    );
    let restarting = crate::boss::hands::outgrown(&session, "sonnet", 80, true);
    assert_eq!(
        restarting,
        [slot.id],
        "main starts afresh past its budget, however wide the window"
    );
    assert!(
        crate::boss::hands::outgrown(&session, "sonnet", 80, false).is_empty(),
        "a channel keeps its share of the window"
    );
    session.compact_with_summary("Started on the export.", 0, CompactionKind::Summarisation);
    session.restart_from_summary(None, &restarting);
    claude.service.sessions.save(&session).unwrap();

    turn(&claude).await;

    assert!(
        !claude.claude.calls()[1].has("--resume"),
        "the next turn starts its transcript afresh"
    );
}
