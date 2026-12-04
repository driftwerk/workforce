//! crew.inside: the boss reads inside its own sessions itself, refused in
//! one sentence for any id it can't see, every facet fenced as data and no
//! secret in any of it; ask_session is its last resort in every text.

use super::*;
use std::borrow::Cow;
use workforce_desk::memory::{Redacted, Redactor};

const SECRET: &str = "SECRET-abc";

/// Hides [`SECRET`], as the hub's patterns would.
pub(super) struct Hides;

impl Redactor for Hides {
    fn stored<'a>(&self, text: &'a str) -> Redacted<'a> {
        match text.contains(SECRET) {
            true => Redacted {
                text: Cow::Owned(text.replace(SECRET, "[secret]")),
                count: 1,
            },
            false => Redacted {
                text: Cow::Borrowed(text),
                count: 0,
            },
        }
    }
}

/// An overseer at Act over a Desk that hides [`SECRET`], beside `crew`.
async fn overseeing_hidden(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    crew: &[Arc<AgentService>],
) -> (Arc<AgentService>, Desk, wiremock::MockServer) {
    let (overseer, llm) = agent(dir, "desk", "ok").await;
    write_config(&overseer, "[oversight]\nenabled = true\nlevel = \"act\"\n");
    let floor = workforce_desk::Floor {
        redactor: Some(Arc::new(Hides)),
        ..Default::default()
    };
    let d = desk_with(pool, dir, floor).await;
    let all: Vec<Arc<AgentService>> = std::iter::once(Arc::clone(&overseer))
        .chain(crew.iter().cloned())
        .collect();
    CrewHub::start(hub(&all), d.clone(), FAST, CancellationToken::new());
    eventually("the overseer's tools", async || {
        overseer.tools.has(super::super::inside::NAME).then_some(())
    })
    .await;
    (overseer, d, llm)
}

/// A repository in `dir` with a commit and an uncommitted file that both
/// name [`SECRET`].
fn repo_with_secrets(dir: &Path) {
    let git = |args: &[&str]| {
        let out = crate::git_hardening::hardened_git()
            .as_std_mut()
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["init", "-q", "-b", "dw-1"]);
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    git(&["add", "a.txt"]);
    git(&[
        "commit",
        "-q",
        "-m",
        &format!("Keep the token {SECRET} out"),
    ]);
    std::fs::write(dir.join(format!("{SECRET}.txt")), "b").unwrap();
}

async fn inside(overseer: &AgentService, input: Value) -> workforce_agent::tools::ToolResult {
    overseer
        .tools
        .get(super::super::inside::NAME)
        .unwrap()
        .execute(input)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_id_it_cant_see_is_refused_as_none_and_an_agents_id_points_at_its_history() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (uuid_named, _) = agent(dir.path(), &uuid::Uuid::new_v4().to_string(), "ok").await;
        let (overseer, _d, _llm) =
            overseeing_hidden(dir.path(), pool, std::slice::from_ref(&uuid_named)).await;
        let made_up = inside(
            &overseer,
            json!({"session_id": uuid::Uuid::new_v4().to_string()}),
        )
        .await;
        assert!(!made_up.success);
        assert_eq!(made_up.error.as_deref(), Some("That isn't one of yours."));
        let agent = inside(&overseer, json!({"session_id": "scout"})).await;
        assert!(agent.error.unwrap().contains("crew.history (agent_id)"));
        let named = inside(
            &overseer,
            json!({"session_id": uuid_named.agent_id.as_str()}),
        )
        .await;
        assert!(named.error.unwrap().contains("crew.history (agent_id)"));
        let every = inside(&overseer, json!({"session_id": "*", "facet": "logs"})).await;
        assert!(every.error.unwrap().contains("facet glance only"));
        let facet = inside(
            &overseer,
            json!({"session_id": uuid::Uuid::new_v4().to_string(), "facet": "screen"}),
        )
        .await;
        assert!(facet.error.unwrap().starts_with("facet is one of glance,"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_facet_is_fenced_and_names_no_secret() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, d, _llm) = overseeing_hidden(dir.path(), pool, &[]).await;
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        repo_with_secrets(&work);
        let s = new_session(&d, &work, "acme-web").await;
        let id = s.id.to_string();
        for facet in ["glance", "processes", "workspace"] {
            let r = inside(&overseer, json!({"session_id": id, "facet": facet})).await;
            assert!(r.success, "{facet}: {r:?}");
            let out = r.output.to_string();
            assert!(!out.contains(SECRET), "{facet}: {out}");
            let said = r.output[facet].as_str().unwrap();
            assert!(
                said.starts_with("<<<EXTERNAL_UNTRUSTED_CONTENT_")
                    || facet == "processes" && !said.contains('<'),
                "{facet}: {said}"
            );
        }
        let ws = inside(&overseer, json!({"session_id": id, "facet": "workspace"})).await;
        let said = ws.output["workspace"].as_str().unwrap();
        for seen in [
            "\"branch\":\"dw-1\"",
            "Keep the token [secret] out",
            "[secret].txt",
            "Not a GitHub repository.",
        ] {
            assert!(said.contains(seen), "{seen}: {said}");
        }
        let glance = inside(&overseer, json!({"session_id": id})).await;
        let said = glance.output["glance"].as_str().unwrap();
        assert!(
            said.contains("Workspace: branch dw-1, 1 not pushed, 1 uncommitted"),
            "{said}"
        );
        let logs = inside(&overseer, json!({"session_id": id, "facet": "logs"})).await;
        assert!(logs.error.unwrap().contains("no Desk logs"));
        let account = overseer
            .tools
            .get("crew.account")
            .unwrap()
            .execute(json!({"session_id": id}))
            .await
            .unwrap()
            .output;
        let seen = account["inside"].as_str().unwrap_or_default();
        assert!(!account.to_string().contains(SECRET), "{account}");
        assert!(
            !d.view(s.id).unwrap().live || seen.contains("Workspace: branch dw-1"),
            "{account}"
        );
    })
    .await;
}

/// crew.history and crew.inside read a session's own transcript: its
/// prompt, the call it made and its reply, fenced, newest first. Where
/// Desk can't read one, or it has nothing in it yet, crew.history gives
/// its screen instead, saying why.
#[tokio::test(flavor = "multi_thread")]
async fn crew_history_and_inside_read_its_transcript_and_its_screen_only_without_one() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (overseer, llm) = agent(home, "desk", "ok").await;
        write_config(&overseer, "[oversight]\nenabled = true\nlevel = \"act\"\n");
        let cli = fake_cli(home);
        let mut opts = options(home, cli.clone(), cli);
        opts.env
            .insert("HOME".into(), home.to_string_lossy().into_owned());
        let floor = workforce_desk::Floor {
            redactor: Some(Arc::new(Hides)),
            ..Default::default()
        };
        let d = desk_on(pool, opts, floor).await;
        CrewHub::start(
            hub(&[Arc::clone(&overseer)]),
            d.clone(),
            FAST,
            CancellationToken::new(),
        );
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.history").then_some(())
        })
        .await;
        let history = async |id: uuid::Uuid| {
            let r = overseer
                .tools
                .get("crew.history")
                .unwrap()
                .execute(json!({"session_id": id.to_string()}))
                .await
                .unwrap();
            assert!(r.success, "{r:?}");
            r.output["session"].as_str().unwrap().to_string()
        };

        let unread = new_session(&d, home, "acme-api").await;
        let said = history(unread.id).await;
        assert!(said.starts_with("<<<EXTERNAL_UNTRUSTED_CONTENT_"), "{said}");
        assert!(said.contains("\"transcript_unread\""), "{said}");
        assert!(said.contains("\"terminal\""), "{said}");

        let s = new_session(&d, home, "acme-web").await;
        let project = home.join(".claude/projects/-acme-web");
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join("cc-acme-web.jsonl");
        std::fs::write(&transcript, "").unwrap();
        hook(
            &hook_url(home, s.id).await,
            json!({"hook_event_name": "SessionStart", "session_id": "cc-acme-web",
                "transcript_path": transcript}),
        )
        .await;
        eventually("its transcript", async || {
            d.view(s.id)
                .ok()
                .filter(|v| v.cli_session_id.as_deref() == Some("cc-acme-web"))
        })
        .await;
        // Nothing in it yet: its screen, and why.
        let said = history(s.id).await;
        assert!(said.contains("\"transcript_unread\""), "{said}");
        assert!(said.contains("\"terminal\""), "{said}");
        std::fs::write(
            &transcript,
            include_str!("../../../../desk/fixtures/ledger/claude.jsonl"),
        )
        .unwrap();
        let said = history(s.id).await;
        assert!(said.contains("\"transcript_newest_first\""), "{said}");
        for seen in [
            "Fix the login race in acme-web",
            "cargo test",
            "The race is fixed and the tests pass.",
        ] {
            assert!(said.contains(seen), "{seen}: {said}");
        }
        assert!(!said.contains("\"terminal\""), "{said}");
        let inside = inside(
            &overseer,
            json!({"session_id": s.id.to_string(), "facet": "transcript"}),
        )
        .await;
        let page = inside.output["transcript"].as_str().unwrap();
        assert!(
            page.contains("cargo test") && page.contains("The race is fixed"),
            "{page}"
        );
        drop(llm);
    })
    .await;
}

/// A wait said in output Desk found no process of the session's writing
/// is never stuck: once nothing moves under it, the boss is only told to
/// look, as for a remote command.
#[test]
fn a_wait_in_no_process_desk_sees_only_has_the_boss_look() {
    use workforce_desk::sight::{self, Glance, Kind, Reading, StallKind, Thresholds, Wait};
    let since = chrono::Utc::now() - chrono::Duration::hours(2);
    let g = |pid| Glance {
        reading: Reading {
            kind: Kind::Waits(Wait::Queue),
            words: "waiting for a build slot".into(),
            since,
            by: None,
            on: None,
            pid,
            call: Some("b1".into()),
        },
        open_call: None,
        transcript: None,
        cpu_active_at: Some(since),
        output_at: None,
        output: None,
        background: 1,
        settled: true,
        since,
        as_of: Some(chrono::Utc::now()),
        aged: false,
        workspace: None,
        stall: None,
    };
    let t = Thresholds {
        quiet: chrono::Duration::minutes(30),
        stall: chrono::Duration::minutes(60),
        fresh: chrono::Duration::seconds(90),
    };
    let stall = |g: &Glance| {
        sight::verdict(
            g,
            workforce_desk::model::SessionState::Done,
            chrono::Utc::now(),
            t,
        )
        .unwrap()
    };
    let placed = g(Some(4242));
    assert_eq!(stall(&placed).kind, StallKind::Queued);
    assert!(!super::super::inside::only_looks(&placed, &stall(&placed)));
    let unplaced = g(None);
    let s = stall(&unplaced);
    assert_eq!(s.kind, StallKind::Still);
    assert!(super::super::inside::only_looks(&unplaced, &s));
    assert!(
        super::super::inside::evidence_line("tests", &unplaced, &s)
            .ends_with("Look inside (crew.inside) to see whether it still works there."),
        "{s:?}"
    );
}

/// A machine's glance is judged in its own clock, however far this hub's
/// is off: still only once it has been kept past fresh without a newer
/// one, and for as long as that.
#[test]
fn a_machines_glance_kept_without_a_newer_one_is_judged_on_in_its_own_clock() {
    use super::super::inside::machine_now;
    use workforce_desk::sight::{self, Glance, Kind, Reading, StallKind, Thresholds};
    let skewed = chrono::Utc::now() - chrono::Duration::days(1);
    let g = Glance {
        reading: Reading {
            kind: Kind::Remote,
            words: "connected to devbox over ssh".into(),
            since: skewed,
            by: None,
            on: Some("devbox".into()),
            pid: Some(7),
            call: None,
        },
        open_call: None,
        transcript: None,
        cpu_active_at: Some(skewed),
        output_at: Some(skewed),
        output: None,
        background: 0,
        settled: true,
        since: skewed,
        as_of: Some(skewed),
        aged: false,
        workspace: None,
        stall: None,
    };
    let t = Thresholds {
        quiet: chrono::Duration::minutes(5),
        stall: chrono::Duration::minutes(60),
        fresh: chrono::Duration::seconds(90),
    };
    let kept = |secs| {
        sight::verdict(
            &g,
            workforce_desk::model::SessionState::Working,
            machine_now(&g, Duration::from_secs(secs)),
            t,
        )
    };
    assert_eq!(kept(0), None, "moving as it was given");
    assert_eq!(kept(60), None, "late within fresh");
    let s = kept(20 * 60).unwrap();
    assert_eq!((s.kind, s.since), (StallKind::Still, skewed));
    assert!(
        s.words.starts_with("nothing has moved for 18 min: "),
        "{}",
        s.words
    );
    let unsampled = Glance { as_of: None, ..g };
    let now = machine_now(&unsampled, Duration::from_secs(60));
    assert!((chrono::Utc::now() - now).num_seconds().abs() < 5);
}

#[test]
fn ask_session_is_the_last_resort_and_every_text_names_crew_inside_first() {
    use super::super::{context, items, picture, tools, watcher};
    let ask = tools::describe("crew.ask_session");
    assert!(
        ask.starts_with("Last resort") && ask.contains("crew.inside"),
        "{ask}"
    );
    let named_first = |text: &str| match (text.find("crew.inside"), text.find("crew.ask_session")) {
        (_, None) => true,
        (Some(i), Some(a)) => i < a,
        (None, Some(_)) => false,
    };
    for text in [
        watcher::CHECK_FIRST,
        context::CHECK_FIRST,
        picture::NOTES_SPENT,
        items::PROMISE_DESCRIPTION,
        tools::NOT_IN_RECORD,
        ask,
    ] {
        assert!(text.contains("crew.inside"), "{text}");
        assert!(named_first(text), "{text}");
    }
    let others = tools::READ.iter().chain(tools::ACT.iter());
    for name in others.filter(|n| **n != super::super::inside::NAME) {
        assert!(named_first(tools::describe(name)), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_glance_at_everything_working_says_each_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, d, _llm) = overseeing_hidden(dir.path(), pool, &[]).await;
        let mut ids = Vec::new();
        for name in ["one", "two", "three"] {
            let s = new_session(&d, dir.path(), name).await;
            let url = hook_url(dir.path(), s.id).await;
            hook(
                &url,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "Build it."}),
            )
            .await;
            ids.push(s.id.to_string());
        }
        let said = eventually("every one working", async || {
            let r = inside(&overseer, json!({"session_id": "*"})).await;
            let said = r.output["sessions"].as_str()?.to_string();
            ids.iter()
                .all(|id| said.contains(id.as_str()))
                .then_some(said)
        })
        .await;
        assert!(
            ids.iter().all(|id| said.matches(id.as_str()).count() == 1),
            "{said}"
        );
    })
    .await;
}
