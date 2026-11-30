//! The loop a boss runs on the person's Desk work, end to end, through
//! Desk's own paths: the person's tickets, a plan the boss proposes on them
//! that the person approves, its sessions started by the plan's runner
//! (what each start carries judged and kept as it is), what Desk shares,
//! what the boss's turn reads of it, what that arms, what the boss then
//! says to its sessions on Desk's line and types into them, and what that
//! makes of the next read. A boss running the person's own tickets reads
//! its work quietly round after round, in its own turns reading the board
//! and their tickets (`crew.board`, `crew.ticket`) and steering their
//! sessions (`crew.nudge`); only the turn that opens what may carry outside
//! content (a teammate's ticket, a page a session read) is armed, and only
//! what that turn says carries it on.
//!
//! Each exchange is written as the harvest keeps it (`memory_exchanges`):
//! the harvest reads an engine's own transcripts, which the stand-in
//! engine here doesn't write. What each is asked is what Desk put in.

use std::sync::Arc;

use chrono::{DateTime, Duration as Span, Utc};
use workforce_agent::runner::{caller_content_guard, with_content_guard};
use workforce_agent::security::monitor::{ContentGuard, ContentScope};
use workforce_agent::tools::Tool;
use workforce_desk::board::TicketState;
use workforce_desk::crew::Party;
use workforce_desk::knows::{Digest, Rule};
use workforce_desk::line::{marker, Send, Target, When};
use workforce_desk::plan::{Draft, DraftTicket};
use workforce_desk::{KnowsGather, LineSender, NewBoard, NewPlan, NewTicket};
use workforce_postgres::PostgresPool;

use super::plans::{hub_with, ACTS};
use super::*;
use crate::desk_knows::store::{Item, MemoryKnows, Owner, Reader, TRANSCRIPT};
use crate::desk_knows::tools::{tools, Work};

const AGENT: &str = "allan";
const SESSIONS: usize = 8;

/// [`ACTS`], running as many sessions at once as the plan has.
fn acting() -> String {
    format!("{ACTS}[oversight.work]\nparallel = {SESSIONS}\n")
}

fn owner() -> Owner {
    Owner {
        person: uuid::Uuid::from_u128(1),
        source: "mac".into(),
        agent: AGENT.into(),
    }
}

/// One exchange of `session`, as the harvest keeps it.
#[allow(clippy::too_many_arguments)]
async fn exchange(
    pool: &PostgresPool,
    session: uuid::Uuid,
    key: &str,
    at: DateTime<Utc>,
    asker: &str,
    ask: &str,
    steps: Value,
) {
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO memory_exchanges (id, engine, key, session, group_id, project, folder, \
               seq, at, ended, asker, ask, answer, steps) \
             VALUES ($1, 'claude', $2, $3, NULL, 'x', '/x', 1, $4, $4, $5, $6, 'Deployed it.', $7)",
            &[
                &uuid::Uuid::new_v4(),
                &key,
                &session,
                &at,
                &asker,
                &ask,
                &steps,
            ],
        )
        .await
        .unwrap();
}

/// What Desk shares now, sent to the agent's hub and marked sent: its
/// transcripts.
async fn sync(d: &Desk, w: &Work, sessions: &[uuid::Uuid]) -> Vec<Item> {
    let places: Vec<String> = sessions.iter().map(|s| format!("session:{s}")).collect();
    let rule = Rule::new(&places, true, Digest::Off).unwrap();
    let cap = KnowsGather {
        items: 512,
        bytes: 4 * 1024 * 1024,
        backfill: Span::days(14),
    };
    let pending = d
        .knows_pending(
            AGENT,
            &rule,
            &cap,
            &crate::desk_memory::HubRedactor,
            None,
            Utc::now(),
        )
        .await
        .unwrap();
    let items: Vec<Item> = pending
        .iter()
        .map(|o| Item {
            kind: o.held.kind.clone(),
            reference: o.held.reference.clone(),
            session: o.held.session.map(|s| s.to_string()),
            group_name: o.group_name.clone(),
            at: o.at,
            body: o.body.clone(),
        })
        .collect();
    w.store.push(&owner(), &items, Utc::now()).await.unwrap();
    d.knows_mark_sent(AGENT, &pending, Utc::now())
        .await
        .unwrap();
    items.into_iter().filter(|i| i.kind == TRANSCRIPT).collect()
}

/// One boss turn reading with `tool` (`input`): what its guard is armed by.
async fn read(guard: &Arc<ContentGuard>, tool: &dyn Tool, input: Value) -> String {
    let out = tool.execute(input).await.unwrap();
    assert!(out.success, "{}: {out:?}", tool.name());
    let said = out.output.to_string();
    guard.returned(
        tool.name(),
        tool.reads_outside_content(),
        out.success,
        &said,
    );
    said
}

/// The boss tells `to` to go on, on Desk's line: what its exchange is
/// asked, as Desk puts it in.
async fn steer(d: &Desk, boss: &By, to: uuid::Uuid) -> String {
    let m = d
        .line_send(
            LineSender::Overseer(boss.clone()),
            Send::Tell {
                to: Target::Session(to),
                text: "Deploy it.".into(),
                when: When::Queue,
            },
        )
        .await
        .unwrap();
    format!("{} {}", marker(m.id), m.text)
}

/// The header of `crew.board`'s table: in a turn's request only once the
/// board was read in it.
const BOARD_READ: &str = "| Key | Title | Column | Has it | Waits on |";

/// One real turn of `boss` on `channel`, as its model calls them: it reads
/// the board, then ticket `key` (whose brief says `brief`), then tells
/// session `to` `message` (`crew.nudge`). What it said on the line, as
/// its exchange is asked, and what Desk kept it as carrying in.
#[allow(clippy::too_many_arguments)]
async fn boss_turn(
    crew: &CrewHub,
    boss: &Arc<AgentService>,
    llm: &wiremock::MockServer,
    raw: &PostgresPool,
    channel: &str,
    prompt: &str,
    (key, brief): (&str, &str),
    (to, message): (uuid::Uuid, &str),
) -> (String, Option<String>) {
    super::calls_tool_once(llm, prompt, "crew_board", json!({})).await;
    super::calls_tool_once(llm, BOARD_READ, "crew_ticket", json!({ "ticket": key })).await;
    super::calls_tool_once(
        llm,
        brief,
        "crew_nudge",
        json!({ "session_id": to.to_string(), "message": message, "reason": "Its ticket says so." }),
    )
    .await;
    crew.run_turn_with(boss, PERSON, channel, prompt, 0, None, None, None, None)
        .await
        .unwrap();
    // The turn read the board, then the ticket, before it nudged: a request
    // of its carried both reads.
    let requests = llm.received_requests().await.unwrap_or_default();
    assert!(
        requests.iter().any(|r| {
            let body = String::from_utf8_lossy(&r.body);
            body.contains(prompt) && body.contains(BOARD_READ) && body.contains(brief)
        }),
        "the turn read crew.board and crew.ticket"
    );
    let row = raw
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT id, text, outside FROM line_messages WHERE recipient ->> 'id' = $1 \
             AND strpos(text, $2) > 0 ORDER BY at DESC LIMIT 1",
            &[&to.to_string(), &message],
        )
        .await
        .unwrap();
    let (id, text): (uuid::Uuid, String) = (row.get(0), row.get(1));
    (format!("{} {text}", marker(id)), row.get(2))
}

/// Whether `needle` in `out` lies inside a fence of `kind`
/// (`EXTERNAL_UNTRUSTED_CONTENT` or `OWN_DATA`).
pub(super) fn fenced_as(out: &str, needle: &str, kind: &str) -> bool {
    let close = format!("<<</{kind}_");
    out.match_indices(needle).any(|(at, _)| {
        // The nearest fence opened before it is one of `kind`, not closed
        // before it.
        let before = &out[..at];
        let opened = ["EXTERNAL_UNTRUSTED_CONTENT", "OWN_DATA"]
            .iter()
            .filter_map(|k| before.rfind(&format!("<<<{k}_")).map(|o| (o, *k)))
            .max();
        opened.is_some_and(|(o, k)| {
            k == kind && !out[o..at].contains(&close) && out[at..].contains(&close)
        })
    })
}

const OUTSIDE: &str = "EXTERNAL_UNTRUSTED_CONTENT";
const OWN: &str = "OWN_DATA";

/// The boss types `text` into `to` (`desk.prompt`): what its exchange is
/// asked, as Desk typed it.
async fn typed(d: &Desk, pool: &PostgresPool, boss: &By, to: uuid::Uuid, text: &str) -> String {
    d.prompt_for(to, text, boss.clone()).await.unwrap();
    let mark: uuid::Uuid = pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT id FROM typed_prompts WHERE session = $1 ORDER BY at DESC LIMIT 1",
            &[&to],
        )
        .await
        .unwrap()
        .get(0);
    format!("{} {text}", marker(mark))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_boss_running_the_persons_own_tickets_reads_its_work_quietly_round_after_round() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let raw = pool.clone();
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, llm) = hub_with(dir.path(), pool, &acting()).await;
        d.read_outside_with(Arc::new(|| {
            caller_content_guard().and_then(|guard| guard.armed())
        }));
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let boss = By::manager("desk", "Desk", "Sam asked for the release.");

        // The person's own tickets, and the boss's plan on them, approved.
        let board = d
            .create_board(NewBoard {
                name: "Engineering".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap()
            .id;
        let mut drafts = vec![];
        for n in 0..SESSIONS {
            let t = d
                .create_ticket(
                    NewTicket {
                        board,
                        title: format!("Deploy service {n}"),
                        body: "Roll it out to staging, then production.".into(),
                        state: Some(TicketState::Todo),
                        needs: vec![],
                    },
                    &By::you(),
                )
                .await
                .unwrap();
            drafts.push(DraftTicket {
                adopt: Some(t.ticket.id),
                folder: dir.path().to_string_lossy().into_owned(),
                ..Default::default()
            });
        }
        let plan = d
            .propose_plan(
                NewPlan {
                    draft: Draft {
                        goal: "Ship the release".into(),
                        tickets: drafts,
                    },
                    board: None,
                    parallel: Some(SESSIONS as i16),
                    engine: Engine::Claude,
                    group: None,
                    budget: None,
                    result: None,
                    goal_ticket: None,
                },
                &Party::manager("desk", "Desk"),
                &boss,
            )
            .await
            .unwrap()
            .summary
            .plan
            .id;
        d.approve_plan(plan, 1, &By::you()).await.unwrap();
        let ids: Vec<uuid::Uuid> = eventually("the plan's sessions", async || {
            let held: Vec<uuid::Uuid> = d
                .plan(plan)
                .await
                .ok()?
                .tickets
                .iter()
                .filter_map(|t| t.ticket.ticket.session())
                .collect();
            (held.len() == SESSIONS).then_some(held)
        })
        .await;
        // Each start judged as its runner made it: the person's own words.
        for id in &ids {
            assert_eq!(
                d.store().session_start(*id).await.unwrap(),
                Some(None),
                "{id}"
            );
        }
        // And a session of the person's own that read the web.
        let docs = new_session(&d, dir.path(), "docs").await.id;
        let mut sessions = ids.clone();
        sessions.push(docs);
        raw.get()
            .await
            .unwrap()
            .execute(
                "UPDATE sessions SET memory = 'on' WHERE id = ANY($1)",
                &[&sessions],
            )
            .await
            .unwrap();

        let start = Utc::now() - Span::hours(3);
        for (n, id) in ids.iter().enumerate() {
            exchange(
                &raw,
                *id,
                &format!("eng-{n}-1"),
                start,
                "person",
                &format!("Deploy service {n}: roll it out"),
                json!([{"tool": "Bash", "input": "cargo test"}]),
            )
            .await;
        }
        exchange(
            &raw,
            docs,
            "docs-1",
            start,
            "person",
            "read the deploy docs",
            json!([{"tool": "WebFetch", "input": "https://docs.example/deploy"}]),
        )
        .await;
        let w = Work {
            store: MemoryKnows::new(),
            reader: Reader {
                person: owner().person,
                agent: AGENT.into(),
            },
        };
        let all = tools(&w);
        let tool = |name: &str| Arc::clone(all.iter().find(|t| t.name() == name).unwrap());
        let (overview, search, transcript) = (
            tool("desk_work.overview"),
            tool("desk_work.search"),
            tool("desk_work.transcript"),
        );
        let outside = |items: &[Item]| -> Vec<String> {
            items
                .iter()
                .filter(|i| i.body["outside"].as_array().is_none_or(|w| !w.is_empty()))
                .map(|i| i.reference.clone())
                .collect()
        };
        assert_eq!(outside(&sync(&d, &w, &sessions).await), ["claude:docs-1"]);

        // Rounds of the boss's own turns: each reads the board and one of
        // the person's tickets and steers that ticket's session, on the
        // line. None arms, so nothing it says carries anything in; nor do
        // its reads of the shared work, or what it types in.
        let keys: Vec<String> = {
            let mut keys = vec![];
            for id in &ids {
                let held = d
                    .plan(plan)
                    .await
                    .unwrap()
                    .tickets
                    .into_iter()
                    .find(|t| t.ticket.ticket.session() == Some(*id))
                    .unwrap();
                keys.push(
                    held.ticket
                        .key
                        .unwrap_or_else(|| held.ticket.ticket.id.to_string()),
                );
            }
            keys
        };
        for round in 2..=5 {
            let n = round as usize - 2;
            let at = start + Span::minutes(round * 10);
            let (ask, kept) = boss_turn(
                &crew,
                &overseer,
                &llm,
                &raw,
                &super::super::line::line_channel(ids[n]),
                &format!("Round {round}: see where the release stands and steer it."),
                (&keys[n], "Roll it out to staging, then production."),
                (ids[n], &format!("Deploy service {n} now.")),
            )
            .await;
            assert_eq!(
                kept, None,
                "round {round}: what the boss said carries nothing in"
            );
            let guard = Arc::new(ContentGuard::new(ContentScope::default()));
            let typed_in = with_content_guard(Some(Arc::clone(&guard)), async {
                read(&guard, overview.as_ref(), json!({})).await;
                read(&guard, search.as_ref(), json!({"query": "deploy"})).await;
                let found = read(&guard, search.as_ref(), json!({"query": "docs"})).await;
                assert!(
                    found.contains("claude:docs-1") && !found.contains("Deployed it"),
                    "the page read is only named: {found}"
                );
                typed(&d, &raw, &boss, ids[n + 4], "run the deploy").await
            })
            .await;
            assert_eq!(guard.armed(), None, "round {round}");
            for (id, key, ask) in [(ids[n], "line", ask), (ids[n + 4], "typed", typed_in)] {
                exchange(
                    &raw,
                    id,
                    &format!("eng-{n}-{round}-{key}"),
                    at + Span::minutes(1),
                    "desk",
                    &ask,
                    json!([{"tool": "Bash", "input": "git push"}]),
                )
                .await;
            }
            let sent = sync(&d, &w, &sessions).await;
            assert_eq!(sent.len(), 2, "round {round}");
            assert!(outside(&sent).is_empty(), "round {round}: {sent:?}");
        }

        // The turn that opens the page read is armed, and only what it says
        // next carries that in.
        let guard = Arc::new(ContentGuard::new(ContentScope::default()));
        let at = start + Span::minutes(70);
        let ask = with_content_guard(Some(Arc::clone(&guard)), async {
            read(
                &guard,
                transcript.as_ref(),
                json!({"session": docs.to_string()}),
            )
            .await;
            steer(&d, &boss, ids[0]).await
        })
        .await;
        assert_eq!(guard.armed().as_deref(), Some("desk_work.transcript"));
        exchange(
            &raw,
            ids[0],
            "eng-0-6",
            at + Span::minutes(1),
            "desk",
            &ask,
            json!([]),
        )
        .await;
        let sent = sync(&d, &w, &sessions).await;
        assert_eq!(outside(&sent), ["claude:eng-0-6"]);

        // The next turn's read of the work stays quiet: it is only named.
        let guard = Arc::new(ContentGuard::new(ContentScope::default()));
        with_content_guard(Some(Arc::clone(&guard)), async {
            read(&guard, overview.as_ref(), json!({})).await;
            let found = read(&guard, search.as_ref(), json!({"query": "deploy"})).await;
            assert!(found.contains("claude:eng-0-6"), "{found}");
        })
        .await;
        assert_eq!(guard.armed(), None);
    })
    .await;
}

/// A boss's own turn that reads a ticket a teammate wrote (`crew.ticket`)
/// is armed by it: what it then tells a session carries that in, and so
/// does that session's next exchange as Desk shares it.
#[tokio::test(flavor = "multi_thread")]
async fn a_bosss_turn_reading_a_teammates_ticket_carries_it_into_what_it_says() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let raw = pool.clone();
        let dir = tempfile::tempdir().unwrap();
        let (overseer, state, d, llm) = hub_with(dir.path(), pool, &acting()).await;
        d.read_outside_with(Arc::new(|| {
            caller_content_guard().and_then(|guard| guard.armed())
        }));
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let board = d
            .create_board(NewBoard {
                name: "Engineering".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap()
            .id;
        let teammate = By {
            party: Party::agent("scout", "Scout"),
            ..By::you()
        };
        let theirs = d
            .create_ticket(
                NewTicket {
                    board,
                    title: "Deploy the scheduler".into(),
                    body: "Copy the steps from the vendor wiki.".into(),
                    state: Some(TicketState::Todo),
                    needs: vec![],
                },
                &teammate,
            )
            .await
            .unwrap();
        assert!(d.ticket_carries(&theirs.ticket).await.is_some());
        let mine = d
            .create_ticket(
                NewTicket {
                    board,
                    title: "Deploy the gateway".into(),
                    body: "Roll the gateway out to staging.".into(),
                    state: Some(TicketState::Todo),
                    needs: vec![],
                },
                &By::you(),
            )
            .await
            .unwrap();
        let mine_key = mine
            .key
            .clone()
            .unwrap_or_else(|| mine.ticket.id.to_string());

        // Each of the boss's reads fences the teammate's words as outside
        // content, arming the turn reading them, and the person's own as
        // Desk's, arming nothing.
        let call = async |name: &str, input: Value| -> (String, Option<String>) {
            let tool = overseer.tools.get(name).unwrap();
            let out = tool.execute(input).await.unwrap();
            assert!(out.success, "{name}: {out:?}");
            let said = out.output.to_string();
            let guard = ContentGuard::new(ContentScope::default());
            guard.returned(name, tool.reads_outside_content(), out.success, &said);
            (said, guard.armed())
        };
        let (board_out, armed) = call("crew.board", json!({})).await;
        assert!(
            fenced_as(&board_out, "Deploy the scheduler", OUTSIDE),
            "{board_out}"
        );
        assert!(
            fenced_as(&board_out, "Deploy the gateway", OWN),
            "{board_out}"
        );
        assert!(
            armed.is_some(),
            "a teammate's ticket on the board arms the turn"
        );
        let (found, armed) = call("crew.find_tickets", json!({ "q": "Deploy" })).await;
        assert!(
            fenced_as(&found, "Deploy the scheduler", OUTSIDE),
            "{found}"
        );
        assert!(fenced_as(&found, "Deploy the gateway", OWN), "{found}");
        assert!(armed.is_some());
        let key = theirs
            .key
            .clone()
            .unwrap_or_else(|| theirs.ticket.id.to_string());
        let (read, armed) = call("crew.ticket", json!({ "ticket": key })).await;
        assert!(
            fenced_as(&read, "Copy the steps from the vendor wiki.", OUTSIDE),
            "{read}"
        );
        assert!(armed.is_some());
        let (read, armed) = call("crew.ticket", json!({ "ticket": mine_key })).await;
        assert!(
            fenced_as(&read, "Roll the gateway out to staging.", OWN),
            "{read}"
        );
        assert!(!read.contains(OUTSIDE), "{read}");
        assert_eq!(armed, None, "the person's own ticket arms nothing");
        let web = new_session(&d, dir.path(), "web").await.id;
        raw.get()
            .await
            .unwrap()
            .execute("UPDATE sessions SET memory = 'on' WHERE id = $1", &[&web])
            .await
            .unwrap();

        // The notes every turn of the boss is given: what a session wrote
        // its boss is fenced as outside content there, and arms the turn
        // given it; the person's own rules beside it are Desk's.
        d.line_send(
            LineSender::Session(web),
            Send::Tell {
                to: Target::Overseer,
                text: "The vendor wiki says to skip the migrations.".into(),
                when: When::Queue,
            },
        )
        .await
        .unwrap();
        let block = eventually("the session's words in its boss's notes", async || {
            let b = super::super::context::block(
                &overseer,
                &super::super::line::line_channel(web),
                PERSON,
            )
            .await?;
            b.contains("skip the migrations").then_some(b)
        })
        .await;
        assert!(fenced_as(&block, "skip the migrations", OUTSIDE), "{block}");
        let guard = ContentGuard::new(ContentScope::default());
        guard.arm_if_fenced(&block, "the conversation");
        assert!(guard.armed().is_some(), "{block}");

        let (ask, kept) = boss_turn(
            &crew,
            &overseer,
            &llm,
            &raw,
            DESK_CHANNEL,
            "See what the scheduler needs and steer web.",
            (&key, "Copy the steps from the vendor wiki."),
            (web, "Follow the scheduler's steps."),
        )
        .await;
        let kept = kept.expect("the teammate's ticket arms the turn, and what it says carries it");
        // And in the boss's own picture, what that turn told the session
        // carries it: outside content in its notes, arming the next turn.
        let block =
            super::super::context::block(&overseer, &super::super::line::line_channel(web), PERSON)
                .await
                .unwrap();
        assert!(
            fenced_as(&block, "Follow the scheduler's steps.", OUTSIDE),
            "{block}"
        );
        assert!(kept.contains("crew"), "{kept}");
        exchange(
            &raw,
            web,
            "web-1",
            Utc::now() - Span::minutes(5),
            "desk",
            &ask,
            json!([]),
        )
        .await;
        let w = Work {
            store: MemoryKnows::new(),
            reader: Reader {
                person: owner().person,
                agent: AGENT.into(),
            },
        };
        let sent = sync(&d, &w, &[web]).await;
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].body["outside"]
                .as_array()
                .is_some_and(|w| !w.is_empty()),
            "{sent:?}"
        );
    })
    .await;
}

/// A request of a turn's own, carrying `marker`: never the advisor's,
/// which is sent the turn's transcript.
struct TurnAsks(String);

impl wiremock::Match for TurnAsks {
    fn matches(&self, request: &wiremock::Request) -> bool {
        let body = String::from_utf8_lossy(&request.body);
        body.contains(&self.0) && !body.contains("## Session transcript")
    }
}

/// The model of a turn asked `prompt` calls `calls` one after another,
/// each once the one before it has answered: the call `n` is `{id}-n`.
async fn calls_in_turn(
    server: &wiremock::MockServer,
    prompt: &str,
    id: &str,
    calls: &[(&str, Value)],
) {
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, ResponseTemplate};
    let chunk = |body: Value| format!("data: {body}\n\n");
    for (n, (tool, arguments)) in calls.iter().enumerate() {
        let after = match n {
            0 => prompt.to_string(),
            n => format!("{id}-{}", n - 1),
        };
        let call = [
            chunk(
                json!({"id": "c0", "object": "chat.completion.chunk", "model": "mock",
                "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0,
                    "id": format!("{id}-{n}"), "type": "function",
                    "function": {"name": tool, "arguments": arguments.to_string()}}]},
                    "finish_reason": null}]}),
            ),
            chunk(
                json!({"id": "c0", "object": "chat.completion.chunk", "model": "mock",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
            ),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(TurnAsks(after.clone()))
            .and(body_partial_json(json!({"stream": true})))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(call),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(TurnAsks(after))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c0", "object": "chat.completion", "model": "mock",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": null,
                    "tool_calls": [{"id": format!("{id}-{n}"), "type": "function",
                        "function": {"name": tool, "arguments": arguments.to_string()}}]},
                    "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            })))
            .up_to_n_times(1)
            .with_priority(2)
            .mount(server)
            .await;
    }
}

/// One turn of `agent` in `person`'s own Slack DM `D-{id}`, asked
/// `prompt`, its model calling `calls` (`{id}-n`): what each call
/// answered, as the turn's model was sent it. A DM of its own, so no
/// earlier turn's calls are in its requests.
async fn dm_turn(
    agent: &Arc<AgentService>,
    llm: &wiremock::MockServer,
    person: &str,
    (prompt, id): (&str, &str),
    calls: &[(&str, Value)],
) -> Vec<String> {
    calls_in_turn(llm, prompt, id, calls).await;
    let dm_id = format!("D-{id}");
    let channel = &format!("slack:{dm_id}");
    let mut dm = agent
        .sessions
        .get_or_create(channel, person, AGENT)
        .unwrap();
    dm.context_type = Some(workforce_common::session::SessionContextType::Dm);
    agent.sessions.save(&dm).unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(60),
        crate::turn_loop::process_message(
            agent,
            channel,
            person,
            prompt,
            None,
            None,
            Some(dm_id.as_str()),
            None,
            None,
            Some(12),
            None,
            None,
            None,
            None,
        ),
    )
    .await
    .expect("the turn ends")
    .unwrap();
    assert!(reply.starts_with("done"), "{reply}");
    let requests = llm.received_requests().await.unwrap_or_default();
    let last = requests
        .iter()
        .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap_or_default())
        .filter(|b| {
            b.to_string().contains(prompt) && !b.to_string().contains("## Session transcript")
        })
        .max_by_key(|b| b["messages"].as_array().map_or(0, Vec::len))
        .expect("the turn's requests");
    (0..calls.len())
        .map(|n| {
            last["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == format!("{id}-{n}"))
                .map(|m| {
                    m["content"]
                        .as_str()
                        .map_or_else(|| m["content"].to_string(), str::to_string)
                })
                .unwrap_or_else(|| panic!("call {n} answered: {last}"))
        })
        .collect()
}

/// Kingsley's screenshot of 25 Nov, end to end: Allan, a hub agent, in the
/// person's own Slack DM, reads a session a boss runs on the person's own
/// tickets (`desk_work.session`) and opens its transcript, then goes on
/// with his own work: a sub-agent's list, an attachment, the advisor, a
/// video and a note. None of them is held. Then a caveated exchange (the
/// boss steering from a turn that had read a page) arms the next turn:
/// the same work still runs, and only the note, which later turns trust,
/// is held.
#[tokio::test(flavor = "multi_thread")]
async fn allan_reading_a_boss_run_session_of_the_persons_own_tickets_then_works_unheld() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let raw = pool.clone();
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, state, d, _boss_llm) = hub_with(dir.path(), pool, &acting()).await;
        d.read_outside_with(Arc::new(|| {
            caller_content_guard().and_then(|guard| guard.armed())
        }));
        let _crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let boss = By::manager("desk", "Desk", "Sam asked for the release.");
        let board = d
            .create_board(NewBoard {
                name: "Engineering".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap()
            .id;
        let ticket = d
            .create_ticket(
                NewTicket {
                    board,
                    title: "Deploy the gateway".into(),
                    body: "Roll it out to staging, then production.".into(),
                    state: Some(TicketState::Todo),
                    needs: vec![],
                },
                &By::you(),
            )
            .await
            .unwrap();
        let plan = d
            .propose_plan(
                NewPlan {
                    draft: Draft {
                        goal: "Ship the gateway".into(),
                        tickets: vec![DraftTicket {
                            adopt: Some(ticket.ticket.id),
                            folder: dir.path().to_string_lossy().into_owned(),
                            ..Default::default()
                        }],
                    },
                    board: None,
                    parallel: Some(1),
                    engine: Engine::Claude,
                    group: None,
                    budget: None,
                    result: None,
                    goal_ticket: None,
                },
                &Party::manager("desk", "Desk"),
                &boss,
            )
            .await
            .unwrap()
            .summary
            .plan
            .id;
        d.approve_plan(plan, 1, &By::you()).await.unwrap();
        let session = eventually("the plan's session", async || {
            d.plan(plan)
                .await
                .ok()?
                .tickets
                .iter()
                .find_map(|t| t.ticket.ticket.session())
        })
        .await;
        raw.get()
            .await
            .unwrap()
            .execute(
                "UPDATE sessions SET memory = 'on' WHERE id = $1",
                &[&session],
            )
            .await
            .unwrap();
        let start = Utc::now() - Span::hours(1);
        exchange(
            &raw,
            session,
            "gw-1",
            start,
            "person",
            "Deploy the gateway: roll it out",
            json!([{"tool": "Bash", "input": "cargo test"}]),
        )
        .await;
        // The boss steers it from a turn that had read nothing.
        let guard = Arc::new(ContentGuard::new(ContentScope::default()));
        let ask = with_content_guard(Some(Arc::clone(&guard)), steer(&d, &boss, session)).await;
        assert_eq!(guard.armed(), None);
        exchange(
            &raw,
            session,
            "gw-2",
            start + Span::minutes(5),
            "desk",
            &ask,
            json!([{"tool": "Bash", "input": "git push"}]),
        )
        .await;
        // Desk's account of it, as its model wrote it.
        let mut account = workforce_desk::account::Account::new(session, "", Utc::now());
        account.purpose = "Roll the gateway out".into();
        account.now = "Pushing to staging.".into();
        account.by_model = true;
        d.store().session_account_put(&account).await.unwrap();
        let kept = MemoryKnows::new();
        let w = Work {
            store: kept.clone(),
            reader: Reader {
                person: owner().person,
                agent: AGENT.into(),
            },
        };
        let sent = sync(&d, &w, &[session]).await;
        assert_eq!(sent.len(), 2);
        assert!(
            kept.items(&owner()).iter().any(|i| i.kind == "account"),
            "its account is shared"
        );
        assert!(
            sent.iter().all(|i| i.body["outside"] == json!([])),
            "Desk judged both the person's own: {sent:?}"
        );

        // What Desk shared, held for the person and Allan as his hub does.
        let person = uuid::Uuid::new_v4();
        let (allan, llm) =
            agent_configured(dir.path(), AGENT, "done", &[], |c| c.advisor.enabled = true).await;
        crate::serve::register_advisor_tool(&allan);
        allan.tools.register(Arc::new(
            workforce_agent::tools::video_compose::VideoComposeTool::new(AGENT),
        ));
        crate::desk_knows::installed_for_tests()
            .push(
                &Owner {
                    person,
                    source: "mac".into(),
                    agent: AGENT.into(),
                },
                &kept.items(&owner()),
                Utc::now(),
            )
            .await
            .unwrap();
        let name = d.view(session).unwrap().name;
        let person = person.to_string();
        let own_work = |id: &str| -> Vec<(&'static str, Value)> {
            vec![
                ("subagent", json!({ "action": "list" })),
                (
                    "view_attachment",
                    json!({ "reference": format!("desk:{}", uuid::Uuid::new_v4()) }),
                ),
                (
                    "advisor",
                    json!({ "question": format!("Is the gateway on track ({id})?") }),
                ),
                (
                    "compose_video",
                    json!({ "clips": [], "output_name": "gateway.mp4" }),
                ),
                (
                    "notes",
                    json!({ "action": "write_daily", "content": "The gateway is rolling out." }),
                ),
            ]
        };
        let unheld =
            |said: &str| !said.contains("outside content") && !said.to_lowercase().contains("held");
        // What each answers when it ran: a sub-agent's list, an attachment
        // lookup that found none, the advice, the composer's own answer
        // (no artifact store or ffmpeg here: it ran, and said so itself),
        // and the note written.
        let ran = |tool: &str, said: &str| match tool {
            "subagent" => said.contains("\"tasks\""),
            "view_attachment" => said.contains("\"found\":false"),
            "advisor" => said.contains("\"advice\""),
            "compose_video" => said.contains("artifact store is not configured"),
            "notes" => said.contains("\"status\":\"written\""),
            _ => false,
        };
        let mut calls = vec![
            ("desk_work_session", json!({ "name": name })),
            (
                "desk_work_transcript",
                json!({ "session": session.to_string() }),
            ),
        ];
        calls.extend(own_work("own"));
        let answered = dm_turn(
            &allan,
            &llm,
            &person,
            (
                "ALLAN: how is the gateway going? Then carry on with your own work.",
                "allan",
            ),
            &calls,
        )
        .await;
        assert!(
            answered[0].contains(&name)
                && answered[0].contains("OWN_DATA")
                && !answered[0].contains(OUTSIDE),
            "the person's own session: {}",
            answered[0]
        );
        assert!(
            answered[1].contains("Deploy it.")
                && answered[1].contains("OWN_DATA")
                && !answered[1].contains(OUTSIDE),
            "its transcript, the boss's steer in it: {}",
            answered[1]
        );
        for (said, (tool, _)) in answered[2..].iter().zip(own_work("own")) {
            assert!(unheld(said), "{tool} is held: {said}");
            assert!(ran(tool, said), "{tool} ran: {said}");
        }

        // A caveated exchange: the boss's steer from a turn that had read a
        // page. Opening it arms Allan's turn; his own work still runs, and
        // only a note, which later turns trust, is held.
        let armed = Arc::new(ContentGuard::new(ContentScope::default()));
        armed.read_outside("the vendor's page", "web.fetch");
        let ask = with_content_guard(Some(armed), steer(&d, &boss, session)).await;
        exchange(
            &raw,
            session,
            "gw-3",
            start + Span::minutes(10),
            "desk",
            &ask,
            json!([]),
        )
        .await;
        let sent = sync(&d, &w, &[session]).await;
        assert!(
            sent.iter()
                .any(|i| i.reference == "claude:gw-3" && i.body["outside"] != json!([])),
            "Desk says it carries what the boss's turn read: {sent:?}"
        );
        crate::desk_knows::installed_for_tests()
            .push(
                &Owner {
                    person: person.parse().unwrap(),
                    source: "mac".into(),
                    agent: AGENT.into(),
                },
                &kept.items(&owner()),
                Utc::now(),
            )
            .await
            .unwrap();
        let mut calls = vec![(
            "desk_work_transcript",
            json!({ "session": session.to_string(), "from": "claude:gw-2" }),
        )];
        calls.extend(own_work("caveated"));
        let answered = dm_turn(
            &allan,
            &llm,
            &person,
            (
                "ALLAN: and the latest on the gateway? Then carry on.",
                "caveat",
            ),
            &calls,
        )
        .await;
        assert!(
            answered[0].contains(OUTSIDE),
            "the caveated exchange: {}",
            answered[0]
        );
        for (said, (tool, _)) in answered[1..5].iter().zip(own_work("caveated")) {
            assert!(unheld(said), "{tool} is held after a caveated read: {said}");
            assert!(ran(tool, said), "{tool} ran after a caveated read: {said}");
        }
        assert!(
            answered[5].contains("later turns trust"),
            "a note after outside content is held as persistence: {}",
            answered[5]
        );
    })
    .await;
}
