//! At Act fully the boss runs as an orchestrator (`super::super::orchestrator`):
//! a plan of chained tickets runs to its end with no word from the person,
//! on stand-in sessions and a stand-in GitHub. Each session's turn end and
//! each watch's end is a notice in the boss's one running conversation,
//! where it acts at once: a CI wait it started itself resolves, tickets
//! move to done, the next starts, and finished sessions close.

use super::*;
use workforce_desk::board::TicketState;
use workforce_desk::crew::Party;
use workforce_desk::plan::{Draft, DraftTicket, PlanState};
use workforce_desk::NewPlan;

use super::super::orchestrator::Notice;
use super::super::watcher::check_in_channel;

const FULL: &str =
    "[oversight]\nenabled = true\nlevel = \"full\"\n[oversight.work]\ntake_on = \"all\"\n";

/// What only a notices turn's prompt says.
const NOTICES: &str = "Notices for you, at Act fully";

/// What the boss says at the end of each of its turns: its own notes.
const OWN_WORDS: &str = "BOSS-OWN-NOTES on what I did";

/// The boss at Act fully on a hub whose Claude Code is installed, its GitHub
/// `gh` with the person's own key; its DM open, its crew started.
async fn hub_on(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    gh: &wiremock::MockServer,
    timing: Timing,
) -> (Arc<AgentService>, Arc<CrewHub>, Desk, wiremock::MockServer) {
    let uri = gh.uri();
    let (overseer, llm) = agent_configured(dir, "desk", OWN_WORDS, &[], |c| {
        c.github.base_url = uri;
    })
    .await;
    overseer
        .vault
        .as_ref()
        .expect("the agent's vault")
        .set(
            &format!("users/{PERSON}/skills/github/token"),
            "their-token",
        )
        .unwrap();
    write_config(&overseer, FULL);
    let state = hub(std::slice::from_ref(&overseer));
    let d = desk_running(
        pool,
        dir,
        Default::default(),
        installed_cli(dir),
        not_installed(dir),
    )
    .await;
    let dm = overseer
        .sessions
        .get_or_create(DESK_CHANNEL, PERSON, "desk")
        .unwrap();
    overseer.sessions.save(&dm).unwrap();
    eventually("Desk to read its engines", async || {
        d.engines()
            .iter()
            .any(|v| v.engine == Engine::Claude && v.installed == Some(true))
            .then_some(())
    })
    .await;
    d.boss_bounds_with(workforce_desk::charge::Bounds {
        home: dir.to_path_buf(),
        ..Default::default()
    });
    let crew = CrewHub::start(state, d.clone(), timing, CancellationToken::new());
    *crew.close_settle.lock() = chrono::Duration::zero();
    eventually("Desk to know it is unbound", async || {
        d.boss_unbound("desk").then_some(())
    })
    .await;
    eventually("its watch tool", async || {
        overseer.tools.has("crew.watch").then_some(())
    })
    .await;
    (overseer, crew, d, llm)
}

/// The boss's notices turn that has `marker` makes `calls`, one a round in
/// order (each round's request carries the turn, so each next call answers
/// the round after the last).
async fn acts_on(llm: &wiremock::MockServer, marker: &str, calls: &[(&str, Value)]) {
    use wiremock::matchers::{body_partial_json, body_string_contains, method, path};
    use wiremock::{Mock, ResponseTemplate};
    let chunk = |body: Value| format!("data: {body}\n\n");
    for (i, (tool, args)) in calls.iter().enumerate() {
        let sse = [
            chunk(json!({"id": "c0", "object": "chat.completion.chunk", "model": "mock",
                "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [
                    {"index": 0, "id": format!("call_{i}_{}", uuid::Uuid::new_v4().simple()), "type": "function",
                        "function": {"name": tool, "arguments": args.to_string()}}
                ]}, "finish_reason": null}]})),
            chunk(json!({"id": "c0", "object": "chat.completion.chunk", "model": "mock",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        // Mounted in order at one priority: the first not used up answers.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(NOTICES))
            .and(body_string_contains(marker))
            .and(body_partial_json(json!({"stream": true})))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(llm)
            .await;
    }
}

/// GitHub as the person's key reads it: pull request 5 in acme/web, its
/// checks running for the first `pending` reads and green after.
async fn github(pending: u64) -> wiremock::MockServer {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let gh = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/web/pulls/5"))
        .and(header("authorization", "Bearer their-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "number": 5, "title": "Login page", "state": "open", "merged": false,
            "mergeable": true, "mergeable_state": "clean",
            "head": {"ref": "login-page", "sha": "5ha"}, "base": {"ref": "main"},
            "html_url": "https://github.com/acme/web/pull/5"
        })))
        .mount(&gh)
        .await;
    if pending > 0 {
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/commits/5ha/check-runs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"check_runs": [
                    {"name": "Test", "status": "in_progress", "conclusion": null},
                ]})),
            )
            .up_to_n_times(pending)
            .with_priority(1)
            .mount(&gh)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/repos/acme/web/commits/5ha/check-runs"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"check_runs": [
                {"name": "Test", "status": "completed", "conclusion": "success"},
            ]})),
        )
        .with_priority(2)
        .mount(&gh)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(5)
        .mount(&gh)
        .await;
    gh
}

/// The plan's tickets' sessions, by ticket title.
fn session_of(d: &Desk, title: &str) -> Option<workforce_desk::model::SessionView> {
    d.list().into_iter().find(|v| v.goal.contains(title))
}

/// `url`'s session takes a turn and ends it saying `said`.
async fn turn_ends(url: &str, said: &str) {
    hook(
        url,
        json!({"hook_event_name": "SessionStart", "session_id": format!("cc-{}", uuid::Uuid::new_v4())}),
    )
    .await;
    hook(
        url,
        json!({"hook_event_name": "Stop", "last_assistant_message": said}),
    )
    .await;
}

/// The prompts of the boss's notices turns, in order.
async fn notices_turns(llm: &wiremock::MockServer) -> Vec<String> {
    llm.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).to_string())
        .filter(|b| b.contains(NOTICES))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_of_chained_tickets_runs_to_its_end_with_no_word_from_the_person() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let gh = github(2).await;
        let (overseer, crew, d, llm) = hub_on(&base, pool, &gh, FAST).await;

        // The person's plan: the logout page needs the login page done.
        let folder = base.to_string_lossy().into_owned();
        let plan = d
            .propose_plan(
                NewPlan {
                    draft: Draft {
                        goal: "Ship sign-in".into(),
                        tickets: vec![
                            DraftTicket {
                                title: "Build the login page".into(),
                                folder: folder.clone(),
                                ..Default::default()
                            },
                            DraftTicket {
                                title: "Build the logout page".into(),
                                folder,
                                needs: vec![0],
                                ..Default::default()
                            },
                        ],
                    },
                    board: None,
                    parallel: None,
                    engine: Engine::Claude,
                    group: None,
                    budget: None,
                    result: None,
                    goal_ticket: None,
                },
                &Party::manager("desk", "Desk"),
                &By::manager("desk", "Desk", "Sam asked for sign-in."),
            )
            .await
            .unwrap();
        let key = |i: usize| plan.tickets[i].ticket.key.clone().unwrap();
        let (login_key, logout_key) = (key(0), key(1));
        d.approve_plan(plan.summary.plan.id, 1, &By::you())
            .await
            .unwrap();

        // Its first ticket starts; the second waits on it.
        let login = eventually("the login ticket's session", async || {
            session_of(&d, "Build the login page")
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            session_of(&d, "Build the logout page").is_none(),
            "it waits"
        );

        // The session opens a pull request: the boss watches its CI itself.
        acts_on(
            &llm,
            "opened PR #5 on acme/web",
            &[(
                "crew_watch",
                json!({"repo": "acme/web", "number": 5, "session_id": login.id.to_string(),
                    "plan_id": plan.summary.plan.id.to_string(),
                    "note": "When green, move the login ticket to done and close its session."}),
            )],
        )
        .await;
        // Its checks go green: the ticket moves to done and the session closes.
        acts_on(
            &llm,
            "its checks are done: success",
            &[
                (
                    "crew_move_ticket",
                    json!({"ticket": login_key, "state": "done", "reason": "PR 5 is green."}),
                ),
                (
                    "crew_close_session",
                    json!({"session_id": login.id.to_string(), "reason": "Its work is done."}),
                ),
            ],
        )
        .await;
        let url = hook_url(&base, login.id).await;
        turn_ends(
            &url,
            "I opened PR #5 on acme/web for the login page; CI is running.",
        )
        .await;

        let watch = eventually("the boss's watch on its CI", async || {
            d.store()
                .watches_open("desk", PERSON)
                .await
                .ok()
                .and_then(|w| w.into_iter().next())
        })
        .await;
        assert_eq!(watch.number, Some(5));
        assert_eq!(watch.session, Some(login.id));

        // The CI wait resolves on its own: no one told the boss.
        eventually("the login ticket done", async || {
            let p = d.plan(plan.summary.plan.id).await.ok()?;
            p.tickets
                .iter()
                .any(|t| {
                    t.ticket.key.as_deref() == Some(login_key.as_str())
                        && t.ticket.ticket.state == TicketState::Done
                })
                .then_some(())
        })
        .await;
        eventually("the finished login session closed", async || {
            d.view(login.id)
                .map_or(true, |v| {
                    v.state == workforce_desk::model::SessionState::Closed
                })
                .then_some(())
        })
        .await;
        assert!(
            d.store()
                .watches_open("desk", PERSON)
                .await
                .unwrap()
                .is_empty(),
            "the watch ended"
        );

        // What it needed is done: the logout ticket starts by itself.
        let logout = eventually("the logout ticket's session", async || {
            session_of(&d, "Build the logout page")
        })
        .await;
        acts_on(
            &llm,
            "logout page is built and merged",
            &[
                (
                    "crew_move_ticket",
                    json!({"ticket": logout_key, "state": "done", "reason": "PR 6 merged."}),
                ),
                (
                    "crew_close_session",
                    json!({"session_id": logout.id.to_string(), "reason": "Its work is done."}),
                ),
            ],
        )
        .await;
        let url = hook_url(&base, logout.id).await;
        turn_ends(&url, "The logout page is built and merged as PR #6.").await;
        eventually("the plan done", async || {
            let p = d.plan(plan.summary.plan.id).await.ok()?;
            (p.summary.plan.state == PlanState::Done
                || p.summary.progress.done == p.summary.progress.total)
                .then_some(())
        })
        .await;
        eventually("the finished logout session closed", async || {
            d.view(logout.id)
                .map_or(true, |v| {
                    v.state == workforce_desk::model::SessionState::Closed
                })
                .then_some(())
        })
        .await;

        // One running conversation, apart from the DM: every notice is in it,
        // nothing of it posted to the person, and nothing asked of them.
        let conversation = overseer
            .sessions
            .find(&check_in_channel("desk"), PERSON)
            .unwrap()
            .expect("its oversight conversation");
        let all: String = conversation
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for said in [
            "opened PR #5 on acme/web",
            "its checks are done: success",
            "logout page is built and merged",
        ] {
            assert!(all.contains(said), "{said:?} in its conversation");
        }
        assert!(
            all.contains(OWN_WORDS),
            "its own words are in its conversation"
        );
        assert_eq!(
            super::decides_at_once::said(&overseer, &[OWN_WORDS]),
            0,
            "and never posted to the person's DM"
        );
        assert_eq!(
            super::decides_at_once::said(&overseer, &[NOTICES]),
            0,
            "nor its notices"
        );
        // This hub's own boss at Act fully runs on notices (who else never
        // does is `orchestrator`'s unit test).
        assert!(crew.orchestrates("desk"));
        let asked: Vec<_> = d
            .store()
            .items_not_closed(Some("desk"))
            .await
            .unwrap()
            .into_iter()
            .filter(|i| {
                matches!(
                    i.kind,
                    workforce_desk::open_item::OpenKind::Ask
                        | workforce_desk::open_item::OpenKind::Confirm
                        | workforce_desk::open_item::OpenKind::Todo
                )
            })
            .collect();
        assert!(asked.is_empty(), "nothing asked of the person: {asked:?}");
        assert!(d.plan_needs().is_empty(), "no plan waits on the person");
        // Its second and third turns resumed the same conversation: what
        // came before is in what they were given.
        let turns = notices_turns(&llm).await;
        let last = turns
            .iter()
            .rev()
            .find(|t| t.contains("logout page is built and merged"))
            .unwrap();
        assert!(
            last.contains("opened PR #5 on acme/web"),
            "the conversation carried on"
        );
        drop(crew);
    })
    .await;
}

/// A notice that comes while the boss's turn runs waits for it and goes in
/// the next, never dropped; and every turn has the person's own DM words.
#[tokio::test(flavor = "multi_thread")]
async fn notices_wait_their_turn_and_the_persons_dm_words_come_with_them() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let gh = github(0).await;
        let (overseer, crew, _d, llm) = hub_on(&base, pool, &gh, FAST).await;
        // The person answered in the DM (after the boss's own first words
        // there, its ask for their directives): the next turn has it.
        eventually("the boss's first words in its DM", async || {
            (super::decides_at_once::said(&overseer, &["Before I run on my own"]) > 0).then_some(())
        })
        .await;
        let mut dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        dm.add_user_message("Use the blue button, and merge when green.", None);
        overseer.sessions.save(&dm).unwrap();
        overseer
            .sessions
            .append_to_archive(&dm.id, dm.messages.last().unwrap())
            .unwrap();

        super::one_picture::slow_once(
            &llm,
            "FIRST-NOTICE",
            Duration::from_millis(1200),
            super::one_picture::Answer::Tool("crew_watches", json!({})),
        )
        .await;
        crew.notify("desk", PERSON, Notice::new("FIRST-NOTICE"));
        eventually("the first turn", async || {
            notices_turns(&llm)
                .await
                .iter()
                .any(|t| t.contains("FIRST-NOTICE"))
                .then_some(())
        })
        .await;
        crew.notify("desk", PERSON, Notice::new("SECOND-NOTICE"));
        crew.notify("desk", PERSON, Notice::new("THIRD-NOTICE"));
        let next = eventually("the next turn, with both", async || {
            notices_turns(&llm).await.into_iter().find(|t| {
                t.contains("SECOND-NOTICE")
                    && !t
                        .rsplit(NOTICES)
                        .next()
                        .unwrap_or("")
                        .contains("FIRST-NOTICE")
            })
        })
        .await;
        assert!(next.contains("THIRD-NOTICE"), "folded into one turn");
        let first = notices_turns(&llm)
            .await
            .into_iter()
            .find(|t| t.contains("FIRST-NOTICE"))
            .unwrap();
        assert!(
            first.contains("Use the blue button, and merge when green."),
            "the person's DM words come with it"
        );
        // Never told twice, nor out of order: no turn has the first with the
        // ones that came while it ran.
        assert!(!notices_turns(&llm).await.iter().any(|t| {
            let given = t.rsplit(NOTICES).next().unwrap_or("");
            given.contains("FIRST-NOTICE") && given.contains("SECOND-NOTICE")
        }));
    })
    .await;
}

/// A notices turn that runs past its time is cut off, and its notices are
/// given again, in front of those that came meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_notices_turn_that_runs_too_long_is_cut_off_and_its_notices_given_again() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let gh = github(0).await;
        let short = Timing {
            turn: Duration::from_secs(3),
            ..FAST
        };
        let (_overseer, crew, _d, llm) = hub_on(&base, pool, &gh, short).await;
        super::one_picture::slow_once(
            &llm,
            "FIRST-NOTICE",
            short.turn * 2,
            super::one_picture::Answer::Tool("crew_watches", json!({})),
        )
        .await;
        // The second comes while the first's turn runs, before its cut: that
        // turn waits for the boss's mind, held here until both are in.
        let free = Arc::new(tokio::sync::Notify::new());
        let busy = {
            let (crew, free) = (Arc::clone(&crew), Arc::clone(&free));
            tokio::spawn(async move { crew.with_mind("desk", "a test", free.notified()).await })
        };
        eventually("the mind busy", async || {
            crew.mind_holder("desk")
                .is_some_and(|h| h.what == "a test")
                .then_some(())
        })
        .await;
        crew.notify("desk", PERSON, Notice::new("FIRST-NOTICE"));
        eventually("the first turn waiting for the mind", async || {
            crew.mind_waited_for("desk").then_some(())
        })
        .await;
        crew.notify("desk", PERSON, Notice::new("SECOND-NOTICE"));
        // Next for the mind once the first turn ends, so its notices can't be
        // tried again, which clears why it failed, before that is read.
        let why = crew.with_mind("desk", "a test", async {
            eventually("why the first turn ended", async || {
                let failing = crew.turns_failing.lock();
                failing.get("desk").map(|(_, why, _)| why.clone())
            })
            .await
        });
        let mut why = std::pin::pin!(why);
        assert!(
            futures::poll!(why.as_mut()).is_pending(),
            "the mind is held"
        );
        free.notify_one();
        busy.await.unwrap();
        assert_eq!(why.await, "it ran past its time and was stopped");
        let again = eventually("the turn that tries them again", async || {
            notices_turns(&llm)
                .await
                .into_iter()
                .find(|t| t.contains(super::super::watcher::UNFINISHED))
        })
        .await;
        let given = again.rsplit(NOTICES).next().unwrap_or("");
        let (first, second) = (given.find("FIRST-NOTICE"), given.find("SECOND-NOTICE"));
        assert!(
            first.is_some() && first < second,
            "the cut-off turn's notice comes first, then the one that came meanwhile: {given}"
        );
    })
    .await;
}

/// News that waited for a boss gone for a moment is a notice in its running
/// conversation when it is back at Act fully.
#[tokio::test(flavor = "multi_thread")]
async fn news_that_waited_is_a_notice_at_act_fully() {
    use super::directives::set_level;
    const NEWS: &str = "a held assignment wasn't sent";
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let gh = github(0).await;
        // It is let go of after the fifth of these.
        let timing = Timing {
            minute: Duration::from_secs(1),
            ..FAST
        };
        let (overseer, crew, _d, llm) = hub_on(dir.path(), pool, &gh, timing).await;
        set_level(&overseer, "[oversight]\nenabled = false\n");
        eventually("the boss gone", async || {
            crew.overseer_named("desk").is_none().then_some(())
        })
        .await;
        let about = format!("assignment:{}", uuid::Uuid::new_v4());
        crew.wake_about("desk", uuid::Uuid::nil(), about, NEWS.into());
        set_level(&overseer, FULL);
        eventually("the news a notice", async || {
            llm.received_requests()
                .await?
                .iter()
                .map(|r| String::from_utf8_lossy(&r.body).into_owned())
                .any(|b| b.contains(NOTICES) && b.contains(NEWS))
                .then_some(())
        })
        .await;
    })
    .await;
}

/// A promise closed while the notice that it is due waits for the boss, busy
/// with another turn, isn't said to be due, and with nothing else to say no
/// turn starts.
#[tokio::test(flavor = "multi_thread")]
async fn a_promise_closed_while_its_notice_waits_is_not_told() {
    use super::super::orchestrator::HEAD;
    use super::updates::check_ins_with;
    use workforce_desk::open_item::{ClosedBy, NewItem, OpenKind};
    use workforce_desk::open_item_store::Opened;
    const DUE: &str = "a promise is due and not kept";
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let gh = github(0).await;
        let (overseer, crew, d, _llm) = hub_on(dir.path(), pool.clone(), &gh, FAST).await;
        // Its own first words there wait for its mind too.
        eventually("the boss's first words in its DM", async || {
            (super::decides_at_once::said(&overseer, &["Before I run on my own"]) > 0).then_some(())
        })
        .await;
        let store = d.store();
        let promise = NewItem::ask("desk", OpenKind::Promise, None, "Report the release");
        let Opened::New(promise) = store.item_open(&promise).await.unwrap() else {
            panic!("a new promise");
        };
        // The boss is busy, and the notice waits for its mind.
        let (free, busy) = tokio::sync::oneshot::channel::<()>();
        let mind = {
            let crew = Arc::clone(&crew);
            tokio::spawn(async move { crew.with_mind("desk", "a test", busy).await })
        };
        eventually("its mind busy", async || {
            crew.mind_holder("desk")
                .is_some_and(|h| h.what == "a test")
                .then_some(())
        })
        .await;
        let about = format!("owed:{}", promise.id);
        crew.wake_on(
            "desk",
            uuid::Uuid::nil(),
            DUE.into(),
            about,
            "a promise due",
        );
        eventually("its notice waiting", async || {
            crew.mind_waited_for("desk").then_some(())
        })
        .await;
        let closed = store.item_close(promise.id, ClosedBy::Boss, "brought in the DM");
        assert!(closed.await.unwrap().is_some());
        free.send(()).unwrap();
        mind.await.unwrap().unwrap();
        // The queue goes on after it.
        crew.notify("desk", PERSON, Notice::new("NEXT-NOTICE"));
        eventually("the next told", async || {
            (check_ins_with(&pool, "NEXT-NOTICE", true).await > 0).then_some(())
        })
        .await;
        assert_eq!(check_ins_with(&pool, DUE, false).await, 0, "told as due");
        let client = pool.get().await.unwrap();
        let sql = "SELECT count(*) FROM check_ins \
                   WHERE strpos(prompt, $1) > 0 AND strpos(prompt, $2) = 0";
        let some = format!("{HEAD}\n- ");
        let row = client.query_one(sql, &[&HEAD, &some]).await.unwrap();
        assert_eq!(row.get::<_, i64>(0), 0, "a turn on nothing");
    })
    .await;
}

/// The person's Stop on the turn that runs in the boss's check-in channel.
async fn stop_its_turn(overseer: &AgentService, crew: &CrewHub) {
    let own = overseer
        .sessions
        .find(&check_in_channel("desk"), PERSON)
        .unwrap()
        .expect("its check-in channel");
    assert!(crate::session_handlers::stop_turn(&crew.state, overseer, &own.id).await);
}

/// News told as Act fully ends, too late to be a notice, is a check-in: the
/// person's Stop on that is a Stop, and it isn't told again.
#[tokio::test(flavor = "multi_thread")]
async fn news_stopped_in_a_check_in_as_act_fully_ends_is_not_told_again() {
    use super::updates::check_ins_with;
    use workforce_postgres::{PostgresConfig, PostgresPool};
    const NEWS: &str = "a held assignment wasn't sent";
    // Room for what else waits for the table held below.
    let build_pool = |c: &PostgresConfig| {
        let c = PostgresConfig {
            pool_size: 16,
            ..c.clone()
        };
        PostgresPool::from_config_with_session_init(&c, &["SET search_path TO desk, public"])
    };
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let gh = github(0).await;
        let (overseer, crew, _d, llm) = hub_on(dir.path(), pool.clone(), &gh, FAST).await;
        super::answers_after(&llm, NEWS, Duration::from_secs(60)).await;
        // Whether the news still holds is asked once it is to be a notice,
        // and waits for the test.
        let (held, looks) = (pool.get().await.unwrap(), pool.get().await.unwrap());
        held.batch_execute("BEGIN; LOCK TABLE boss_assignments IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let about = format!("assignment:{}", uuid::Uuid::new_v4());
        crew.wake_about("desk", uuid::Uuid::nil(), about, NEWS.into());
        eventually("the news asked after", async || {
            let sql = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                       WHERE datname = current_database() AND wait_event_type = 'Lock' \
                       AND strpos(query, 'FROM boss_assignments a') > 0 \
                       AND query LIKE '%WHERE a.id = $1')";
            let waits: bool = looks.query_one(sql, &[]).await.unwrap().get(0);
            waits.then_some(())
        })
        .await;
        crew.focused_turn_ends();
        held.batch_execute("COMMIT").await.unwrap();
        eventually("its turn asks the model", async || {
            let asked = llm.received_requests().await.unwrap_or_default();
            let mut asked = asked.iter().map(|r| String::from_utf8_lossy(&r.body));
            asked.any(|b| b.contains(NEWS)).then_some(())
        })
        .await;
        let sql = "SELECT count(*) FROM check_ins \
                   WHERE strpos(prompt, $1) > 0 AND strpos(prompt, $2) > 0";
        let row = looks.query_one(sql, &[&NEWS, &NOTICES]).await.unwrap();
        assert_eq!(row.get::<_, i64>(0), 0, "a notice after all");
        stop_its_turn(&overseer, &crew).await;
        // Past when it would have been told again.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(check_ins_with(&pool, NEWS, false).await, 1, "told again");
    })
    .await;
}

/// A promise's notice, held by the person's Stop for over a day, isn't told
/// as due once the promise is closed, though other news came meanwhile:
/// while it was still held, or, `taken`, once a turn had it that waited for
/// the boss.
async fn held_over_a_day_then_closed(taken: bool) {
    use super::updates::check_ins_with;
    use workforce_desk::open_item::{ClosedBy, NewItem, OpenKind};
    use workforce_desk::open_item_store::Opened;
    const DUE: &str = "a promise is due and not kept";
    const NEXT: &str = "a held assignment wasn't sent";
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let gh = github(0).await;
        let (overseer, crew, d, llm) = hub_on(dir.path(), pool.clone(), &gh, FAST).await;
        super::answers_after(&llm, DUE, Duration::from_secs(60)).await;
        let store = d.store();
        let promise = NewItem::ask("desk", OpenKind::Promise, None, "Report the release");
        let Opened::New(promise) = store.item_open(&promise).await.unwrap() else {
            panic!("a new promise");
        };
        let about = format!("owed:{}", promise.id);
        crew.wake_on(
            "desk",
            uuid::Uuid::nil(),
            DUE.into(),
            about.clone(),
            "a promise due",
        );
        eventually("its turn asks the model", async || {
            let turns = notices_turns(&llm).await;
            turns.iter().any(|t| t.contains(DUE)).then_some(())
        })
        .await;
        stop_its_turn(&overseer, &crew).await;
        eventually("its notice held", async || {
            crew.notices_queued("desk").contains(&about).then_some(())
        })
        .await;
        crew.news_aged("desk", chrono::Duration::hours(25));

        // The boss is busy, so a turn that takes the notice waits.
        let (free, busy) = tokio::sync::oneshot::channel::<()>();
        let mind = {
            let crew = Arc::clone(&crew);
            tokio::spawn(async move { crew.with_mind("desk", "a test", busy).await })
        };
        eventually("its mind busy", async || {
            crew.mind_holder("desk")
                .is_some_and(|h| h.what == "a test")
                .then_some(())
        })
        .await;
        if taken {
            crew.notify("desk", PERSON, Notice::new("LIFTS-THE-STOP"));
            eventually("a turn with the notice", async || {
                (!crew.notices_queued("desk").contains(&about)).then_some(())
            })
            .await;
        }
        let closed = store.item_close(promise.id, ClosedBy::Boss, "brought in the DM");
        assert!(closed.await.unwrap().is_some());
        let other = format!("assignment:{}", uuid::Uuid::new_v4());
        crew.wake_about("desk", uuid::Uuid::nil(), other, NEXT.into());
        free.send(()).unwrap();
        mind.await.unwrap().unwrap();
        let next = if taken { "LIFTS-THE-STOP" } else { NEXT };
        eventually("the next told", async || {
            (check_ins_with(&pool, next, false).await > 0).then_some(())
        })
        .await;
        let told = check_ins_with(&pool, DUE, false).await;
        assert_eq!(told, 1, "told as due after it was closed");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_promise_closed_after_its_notice_was_held_for_a_day_is_not_told() {
    held_over_a_day_then_closed(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_promise_closed_as_a_turn_takes_its_day_old_notice_is_not_told() {
    held_over_a_day_then_closed(true).await;
}

/// Notices given again say whether the turn they were in began: one that
/// found the conversation busy didn't run, one the model failed may have
/// acted.
#[tokio::test(flavor = "multi_thread")]
async fn notices_given_again_say_whether_their_turn_began() {
    use super::super::watcher::UNFINISHED;
    use super::slow_bosses::failing;
    use super::updates::check_ins_with;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let gh = github(0).await;
        let (overseer, crew, _d, llm) = hub_on(dir.path(), pool.clone(), &gh, FAST).await;
        let own = overseer
            .sessions
            .get_or_create(&check_in_channel("desk"), PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&own).unwrap();
        let busy = hold_session(&overseer, &own.id).await;
        crew.notify("desk", PERSON, Notice::new("HELD-NOTICE"));
        eventually("the held one given again", async || {
            let again = "(again, as the last turn didn't run) HELD-NOTICE";
            (check_ins_with(&pool, again, false).await > 0).then_some(())
        })
        .await;
        drop(busy);
        eventually("the held one told", async || {
            (check_ins_with(&pool, "HELD-NOTICE", true).await > 0).then_some(())
        })
        .await;

        failing(&llm, "FAILED-NOTICE", 1).await;
        crew.notify("desk", PERSON, Notice::new("FAILED-NOTICE"));
        eventually("the failed one given again", async || {
            let again = format!("{UNFINISHED}FAILED-NOTICE");
            (check_ins_with(&pool, &again, false).await > 0).then_some(())
        })
        .await;
    })
    .await;
}
