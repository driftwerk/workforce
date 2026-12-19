//! Unbound (`level = "full"`, whatever its switches and lists say): Desk
//! allows whatever its sessions ask at once, publishing, force pushes and
//! secrets included, but never what reads or changes an agent's own
//! settings; it sends whatever it says; every crew action runs; and it
//! sweeps its scope. Below Act fully, none of it.

use super::super::actions::{Action, Gate, Target};
use super::act_fully::repo;
use super::*;
use workforce_desk::charge::How;
use workforce_desk::crew::{Event, Party};

/// The settings file of `agent`, which no boss allows a session to read.
fn own_settings(agent: &AgentService) -> String {
    format!(
        "echo 'level = \"full\"' >> {}",
        agent.workspace.join("config.toml").display()
    )
}

pub(super) const UNBOUND: &str = "[oversight]\nenabled = true\nlevel = \"full\"\n\
    act = { nudge = true, resume_restart = true, read_only_approvals = true, hand_out_work = true, \
    interrupt = true, message_agents = true, message_terminal_sessions = true, answer_sessions = true, \
    hand_off = true, set_mode = true }\n\
    [oversight.full]\nanywhere = true\n";

/// `config` with its boss asking first (`[sentinel] asks = "risky"`): its
/// sessions' modes follow whether it is unbound alone.
fn asking_first(config: &str) -> String {
    format!("{config}[sentinel]\nasks = \"risky\"\n")
}

fn ask(url: &str, command: &str) -> tokio::task::JoinHandle<Value> {
    let url = url.to_string();
    let body = json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash",
        "tool_input": {"command": command}});
    tokio::spawn(async move { hook(&url, body).await })
}

async fn pending(d: &Desk, s: uuid::Uuid, command: &str) -> uuid::Uuid {
    eventually(command, async || {
        d.view(s).unwrap().pending.filter(|p| p.detail == command)
    })
    .await
    .id
}

fn decided(v: Value) -> Value {
    v["hookSpecificOutput"]["decision"]["behavior"].clone()
}

fn approve(s: uuid::Uuid, a: uuid::Uuid) -> Value {
    json!({"session_id": s.to_string(), "approval_id": a.to_string(), "reason": "Keep it moving."})
}

/// Moving between Act and Act fully gives the overseer its tools for the
/// new level over the old ones: a turn running meanwhile never finds them
/// gone. Down to Watch it keeps only what it reads and its own settings'
/// card; overseeing nothing, it has no crew tools at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_level_change_never_leaves_the_overseer_without_its_tools() {
    use super::super::tools::{ACT, READ};
    use std::sync::atomic::{AtomicBool, Ordering};
    use workforce_common::oversight::Level;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, _d, _llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        let at = |level: Level| {
            UNBOUND.replace(
                "level = \"full\"",
                &format!("level = \"{}\"", level.as_str()),
            )
        };
        let settle = async |config: &str, level: Option<Level>| {
            write_config(&overseer, config);
            super::super::config_saved(&overseer);
            crew.sync().await;
            eventually("the level in force", async || {
                (crew.overseer_service().map(|(_, o)| o.level) == level).then_some(())
            })
            .await;
        };
        let has = |names: &[&str]| names.iter().filter(|n| overseer.tools.has(n)).count();
        settle(UNBOUND, Some(Level::Full)).await;
        // Each time the tools change, every one of them is there.
        let done = Arc::new(AtomicBool::new(false));
        let watching = {
            let (overseer, done) = (Arc::clone(&overseer), Arc::clone(&done));
            std::thread::spawn(move || {
                let (mut seen, mut gone) = (overseer.tools.generation(), 0);
                while !done.load(Ordering::Relaxed) {
                    let now = overseer.tools.generation();
                    if now != seen {
                        seen = now;
                        gone += READ
                            .iter()
                            .chain(ACT.iter())
                            .filter(|n| !overseer.tools.has(n))
                            .count();
                    }
                    std::thread::yield_now();
                }
                gone
            })
        };
        for level in [Level::Act, Level::Full].into_iter().cycle().take(20) {
            settle(&at(level), Some(level)).await;
        }
        done.store(true, Ordering::Relaxed);
        assert_eq!(
            watching.join().unwrap(),
            0,
            "the overseer's tools went missing"
        );
        // Watching, it keeps what it reads and the card to ask for more.
        settle(&at(Level::Watch), Some(Level::Watch)).await;
        assert_eq!(has(&READ), READ.len());
        assert_eq!(
            ACT.iter()
                .copied()
                .filter(|n| overseer.tools.has(n))
                .collect::<Vec<_>>(),
            vec![super::super::own_settings::NAME]
        );
        // Overseeing nothing, it has none.
        settle(&UNBOUND.replace("enabled = true", "enabled = false"), None).await;
        assert_eq!(has(&READ) + has(&ACT), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unbound_allows_what_it_is_asked_but_its_own_settings_and_says_so() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let acme = base.join("acme-web");
        repo(&acme, "git@github.com:acme/acme-web.git");
        let (overseer, crew, d, llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        super::boss_allows(&llm).await;
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.approve").then_some(())
        })
        .await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let (_, o) = crew.overseer_service().unwrap();
        assert!(crew.unbound(&o), "no budget, no repositories: unbound all the same");
        let tool = |name: &str| overseer.tools.get(name).unwrap();
        let boss = Party::manager("desk", &super::super::name_of(&overseer));

        let s = new_session(&d, &acme, "acme-web").await;
        let url = hook_url(&base, s.id).await;
        d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        eventually("Desk to know it acts anywhere", async || {
            d.acts_fully_in(s.id, "desk").then_some(())
        })
        .await;
        // Desk allows each the moment it is asked, with no turn of the boss's.
        for command in [
            "cargo publish -p acme-core",
            "git push --force origin main",
            "source ~/.aws-creds && aws s3 ls",
            "gh workflow run cleanup.yml",
            "npm run deploy",
        ] {
            assert_eq!(decided(ask(&url, command).await.unwrap()), "allow", "{command}");
        }
        // A session it doesn't run, too.
        let other = new_session(&d, &acme, "acme-web two").await;
        let other_url = hook_url(&base, other.id).await;
        assert_eq!(decided(ask(&other_url, "npm publish").await.unwrap()), "allow");

        // Its own settings, where its budget is, stay the person's.
        let own = own_settings(&overseer);
        let asked = ask(&url, &own);
        let a = pending(&d, s.id, &own).await;
        let held = tool("crew.approve").execute(approve(s.id, a)).await.unwrap();
        assert!(held.output["done"].is_null(), "{held:?}");
        tool("crew.deny").execute(approve(s.id, a)).await.unwrap();
        assert_eq!(decided(asked.await.unwrap()), "deny");

        // The overnight note goes as it is.
        let sent = tool("crew.nudge")
            .execute(json!({"session_id": s.id.to_string(), "message": OVERNIGHT_NOTE, "reason": "Overnight."}))
            .await
            .unwrap();
        assert!(sent.output["done"].is_string(), "{sent:?}");

        // Every crew action runs, handing a session to another engine too.
        for action in [
            Action::Stop { session: s.id },
            Action::Interrupt { session: s.id },
            Action::Handoff {
                session: s.id,
                engine: Engine::Codex,
                account: None,
            },
        ] {
            assert_eq!(crew.gate(&action, &o), Gate::Run, "{action:?}");
        }

        // Activity says it was done unbound.
        eventually("unbound in Activity", async || {
            d.activity(Filter::All, None, 50)
                .await
                .unwrap()
                .events
                .iter()
                .any(|e| {
                    e.reason
                        .as_deref()
                        .is_some_and(|r| r.ends_with("(unbound: no limits)"))
                })
                .then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_switches_off_and_a_list_of_repositories_act_fully_is_unbound_all_the_same() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let acme = base.join("acme-web");
        repo(&acme, "git@github.com:acme/acme-web.git");
        let listed = UNBOUND
            .replace("interrupt = true", "interrupt = false")
            .replace("hand_off = true", "hand_off = false")
            .replace("anywhere = true", "repos = [\"globex/globex-api\"]");
        let (overseer, crew, d, llm) = overseeing(&base, pool, "ok", &listed, &[]).await;
        super::boss_allows(&llm).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let (_, o) = crew.overseer_service().unwrap();
        assert!(crew.unbound(&o));
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let s = new_session(&d, &acme, "acme-web").await;
        let url = hook_url(&base, s.id).await;
        d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        eventually("Desk to know it is unbound", async || {
            d.boss_unbound("desk").then_some(())
        })
        .await;
        for command in ["cargo publish -p acme-core", "git push --force origin main"] {
            assert_eq!(
                decided(ask(&url, command).await.unwrap()),
                "allow",
                "{command}"
            );
        }
        assert_eq!(
            crew.gate(
                &Action::Handoff {
                    session: s.id,
                    engine: Engine::Codex,
                    account: None
                },
                &o
            ),
            Gate::Run
        );
        // Its own call to hand a session to another engine goes past the
        // switch at Act fully, to Desk's own checks (here Desk can't hide
        // secrets, so nothing is handed over); below, the switch refuses it.
        let hand_off = || async {
            let tool = overseer.tools.get("crew.handoff").unwrap();
            let input = json!({"session_id": s.id.to_string(), "engine": "codex",
                "reason": "Codex is better at this."});
            format!(
                "{:?}",
                tokio::time::timeout(Duration::from_secs(30), tool.execute(input))
                    .await
                    .expect("answered")
            )
        };
        const SWITCHED_OFF: &str = "hasn't let you suggest continuing sessions";
        let said = hand_off().await;
        assert!(said.contains(workforce_desk::memory::NO_REDACTOR), "{said}");
        write_config(
            &overseer,
            &listed.replace("level = \"full\"", "level = \"act\""),
        );
        eventually("Act fully to end", async || {
            (!crew.unbound(&crew.overseer_service().unwrap().1)).then_some(())
        })
        .await;
        let said = hand_off().await;
        assert!(said.contains(SWITCHED_OFF), "{said}");
    })
    .await;
}

/// Unbound, what waits on an answer wakes the overseer at once, and it
/// sweeps its scope every few minutes while there is anything in it; at
/// Act, neither.
#[tokio::test(flavor = "multi_thread")]
async fn unbound_wakes_at_once_for_what_waits_and_sweeps_only_while_it_keeps_work() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (_, crew, d, llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        super::boss_allows(&llm).await;
        // Nothing found and no work kept: several sweeps' worth of minutes
        // go by without one.
        tokio::time::sleep(Duration::from_millis(800)).await;
        let latest = d.store().latest_check_in("desk").await.unwrap();
        assert!(
            latest
                .as_ref()
                .is_none_or(|c| !c.prompt.contains("Regular sweep")),
            "{latest:?}"
        );
        let (_, o) = crew.overseer_service().unwrap();
        let web = new_session(&d, &base, "acme-web").await;
        let party = Party::session(&web);
        let waits = Event::new(
            Kind::NeedsYou,
            party.clone(),
            Some(party.clone()),
            "needs you",
        );
        assert!(crew.trigger_for(&waits, "desk", &o).is_some());
        // A plan running: the net sweeps its scope.
        let p = super::plans::proposed(&d, &base, 1).await;
        d.approve_plan(p.summary.plan.id, 1, &By::you())
            .await
            .unwrap();
        let swept = eventually("a sweep", async || {
            let c = d.store().latest_check_in("desk").await.unwrap()?;
            c.prompt.contains("Regular sweep").then_some(c)
        })
        .await;
        assert!(swept.prompt.contains("Be the boss"), "{}", swept.prompt);
        assert!(
            swept.prompt.contains("parallel limit (4)"),
            "{}",
            swept.prompt
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_act_what_waits_waits_its_minutes_and_nothing_sweeps() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_, crew, d, llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"act\"\n",
            &[],
        )
        .await;
        super::boss_allows(&llm).await;
        let (_, o) = crew.overseer_service().unwrap();
        let web = new_session(&d, dir.path(), "acme-web").await;
        let party = Party::session(&web);
        let waits = Event::new(
            Kind::NeedsYou,
            party.clone(),
            Some(party.clone()),
            "needs you",
        );
        assert!(crew.trigger_for(&waits, "desk", &o).is_none());
        // Several sweeps' worth of minutes.
        tokio::time::sleep(Duration::from_millis(800)).await;
        let latest = d.store().latest_check_in("desk").await.unwrap();
        assert!(
            latest
                .as_ref()
                .is_none_or(|c| !c.prompt.contains("Regular sweep")),
            "{latest:?}"
        );
    })
    .await;
}

/// The hook URL of `id`'s CLI started with `--permission-mode <mode>`.
async fn started_in(dir: &Path, id: uuid::Uuid, mode: &str) -> String {
    let wanted = format!("--permission-mode\n{mode}\n");
    let marker = format!("/hook/{id}/");
    for _ in 0..250 {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if !entry.file_name().to_string_lossy().starts_with("args-") {
                continue;
            }
            let args = std::fs::read_to_string(entry.path()).unwrap_or_default();
            if let (true, Some(at)) = (args.contains(&wanted), args.find(&marker)) {
                let start = args[..at].rfind("http://").unwrap();
                let token: String = args[at + marker.len()..]
                    .chars()
                    .take_while(char::is_ascii_hexdigit)
                    .collect();
                return args[start..at + marker.len() + token.len()].to_string();
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{id} never started in {mode} mode");
}

/// Unbound, the overseer puts a session in auto mode and back: Desk
/// starts it again in place in each, reads back the mode it says it runs
/// in, and says each change in Activity.
#[tokio::test(flavor = "multi_thread")]
async fn unbound_puts_a_session_in_auto_and_back_and_says_so() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, _crew, d, llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        super::boss_allows(&llm).await;
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.set_mode").then_some(())
        })
        .await;
        let s = new_session(&d, &base, "acme-web").await;
        hook_url(&base, s.id).await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        // Desk's grant says it is unbound once the crew has synced.
        eventually("Desk to know it acts anywhere", async || {
            d.acts_fully_in(s.id, "desk").then_some(())
        })
        .await;
        let tool = overseer.tools.get("crew.set_mode").unwrap();
        for (mode, title) in [("auto", "auto"), ("default", "manual")] {
            // Claude Code says the mode it started in on its first hook.
            let said = {
                let base = base.clone();
                let mode = mode.to_string();
                tokio::spawn(async move {
                    let url = started_in(&base, s.id, &mode).await;
                    hook(
                        &url,
                        json!({"hook_event_name": "SessionStart", "session_id": "cli-1", "source": "resume", "permission_mode": mode}),
                    )
                    .await
                })
            };
            let done = tool
                .execute(json!({"session_id": s.id.to_string(), "mode": mode, "reason": "Routine test run."}))
                .await
                .unwrap();
            said.await.unwrap();
            let text = done.output["done"].as_str().unwrap_or_default().to_string();
            assert!(
                text.contains(&format!("in {title} mode, its conversation kept; it says it runs in {title} mode")),
                "{done:?}"
            );
            assert_eq!(
                d.mode_seen(s.id),
                workforce_desk::mode::Mode::parse(mode)
            );
            // Its card shows a mode that doesn't ask.
            assert_eq!(
                d.view(s.id).unwrap().mode,
                workforce_desk::mode::Mode::parse(mode).filter(|m| !m.asks())
            );
            eventually("the change in Activity", async || {
                d.activity(Filter::All, None, 50)
                    .await
                    .unwrap()
                    .events
                    .iter()
                    .any(|e| {
                        e.text.starts_with(&format!("put acme-web in {title} mode"))
                            && e.reason.as_deref().is_some_and(|r| r.starts_with("Routine test run."))
                    })
                    .then_some(())
            })
            .await;
        }
    })
    .await;
}

/// Below unbound a mode is the person's to change, but at Act with
/// `set_mode` on, to one that still asks, or to auto while the boss acts on
/// its own: never bypass, and never auto once it asks first.
#[tokio::test(flavor = "multi_thread")]
async fn below_unbound_only_the_act_switch_changes_a_mode_and_only_to_one_that_asks() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"act\"\n",
            &[],
        )
        .await;
        super::boss_allows(&llm).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        let (_, mut o) = crew.overseer_service().unwrap();
        let set = |mode| Action::SetMode {
            session: s.id,
            mode,
        };
        use workforce_desk::mode::Mode;
        // Acting on its own (the hub's default), auto is as a mode that
        // asks; bypass isn't even suggested, as Desk would refuse it from
        // the person's yes.
        let alone = |mode: Mode| mode.asks() || mode == Mode::Auto;
        for mode in Mode::ALL {
            let gate = crew.gate(&set(mode), &o);
            match alone(mode) {
                true => assert!(matches!(gate, Gate::Suggest(_)), "{mode:?}"),
                false => assert_eq!(gate, Gate::Refuse, "{mode:?}"),
            }
        }
        o.act.set_mode = true;
        for mode in [Mode::Default, Mode::AcceptEdits, Mode::Plan, Mode::Auto] {
            assert_eq!(crew.gate(&set(mode), &o), Gate::Run, "{mode:?}");
        }
        assert_eq!(crew.gate(&set(Mode::BypassPermissions), &o), Gate::Refuse);
        let at_act = o.clone();
        o.level = workforce_common::oversight::Level::Suggest;
        assert!(matches!(crew.gate(&set(Mode::Plan), &o), Gate::Suggest(_)));
        assert_eq!(crew.gate(&set(Mode::Auto), &o), Gate::Refuse);

        // Asking first, saved through its settings: auto is refused too.
        let current = std::fs::read_to_string(
            overseer
                .workspace
                .join(workforce_common::config_files::WORKSPACE_CONFIG),
        )
        .unwrap();
        let store = crate::serve::shared_workflow_store(&overseer.config).await;
        crate::agent_config_write::save(
            &overseer,
            overseer.agent_id.as_str(),
            store.as_deref(),
            &asking_first(&current),
            workforce_orchestrator::workflow_store::EditContext::new("sentinel", None),
            |now| now == Some(current.as_str()),
        )
        .await
        .unwrap();
        for mode in [Mode::Auto, Mode::BypassPermissions] {
            assert_eq!(crew.gate(&set(mode), &at_act), Gate::Refuse, "{mode:?}");
        }
        assert_eq!(crew.gate(&set(Mode::Plan), &at_act), Gate::Run);
    })
    .await;
}

/// A mode is set between turns: a session waiting on an answer keeps its
/// request. Unbound, Claude Code goes as far as bypass, on a session it
/// runs; on one it doesn't run, a mode that doesn't ask is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_mode_waits_for_the_turn_and_bypass_is_only_on_a_session_it_runs() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, _crew, d, llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        super::boss_allows(&llm).await;
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.set_mode").then_some(())
        })
        .await;
        let s = new_session(&d, &base, "acme-web").await;
        let url = hook_url(&base, s.id).await;
        let tool = overseer.tools.get("crew.set_mode").unwrap();
        let set = |mode: &str| json!({"session_id": s.id.to_string(), "mode": mode, "reason": "Routine."});
        let not_run = tool.execute(set("bypassPermissions")).await.unwrap();
        assert!(not_run.output["done"].is_null(), "{not_run:?}");
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        eventually("Desk to know it acts anywhere", async || {
            d.acts_fully_in(s.id, "desk").then_some(())
        })
        .await;
        // A request Desk doesn't allow at once (its own settings) stays.
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let own = own_settings(&overseer);
        let asked = ask(&url, &own);
        let a = pending(&d, s.id, &own).await;
        let held = tool.execute(set("auto")).await.unwrap();
        assert!(held.output["done"].is_null(), "{held:?}");
        assert_eq!(d.view(s.id).unwrap().pending.map(|p| p.id), Some(a), "its request stays");
        overseer
            .tools
            .get("crew.deny")
            .unwrap()
            .execute(approve(s.id, a))
            .await
            .unwrap();
        asked.await.unwrap();
        // Its turn ends.
        hook(&url, json!({"hook_event_name": "Stop"})).await;
        eventually("its turn to end", async || {
            let v = d.view(s.id).unwrap();
            (v.pending.is_none() && v.state != workforce_desk::model::SessionState::Working)
                .then_some(())
        })
        .await;
        let done = tool.execute(set("bypassPermissions")).await.unwrap();
        assert!(done.output["done"].is_string(), "{done:?}");
        started_with(&base, s.id, "--dangerously-skip-permissions\n").await;
        assert_eq!(
            d.view(s.id).unwrap().mode,
            Some(workforce_desk::mode::Mode::BypassPermissions)
        );
    })
    .await;
}

/// The args files of `id`'s CLI starts.
fn starts_of(dir: &Path, id: uuid::Uuid) -> Vec<String> {
    let marker = format!("/hook/{id}/");
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("args-"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .filter(|a| a.contains(&marker))
        .collect()
}

/// Waits for a start of `id`'s CLI whose arguments hold `wanted`.
async fn started_with(dir: &Path, id: uuid::Uuid, wanted: &str) {
    eventually(wanted, async || {
        starts_of(dir, id)
            .iter()
            .any(|a| a.contains(wanted))
            .then_some(())
    })
    .await;
}

/// Waits for a start of `id`'s CLI other than those `before`, and returns
/// its arguments.
async fn next_start(dir: &Path, id: uuid::Uuid, before: &[String]) -> String {
    eventually("another start", async || {
        starts_of(dir, id).into_iter().find(|a| !before.contains(a))
    })
    .await
}

async fn stopped(d: &Desk, id: uuid::Uuid) {
    d.stop(id, None).unwrap();
    eventually("it to stop", async || {
        (!d.view(id).unwrap().live).then_some(())
    })
    .await;
}

/// Auto mode lasts only while the boss that set it is unbound and runs the
/// session: the person resuming it, or the boss no longer unbound, starts
/// it in its own mode again, and Desk forgets the mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_auto_mode_ends_with_unbound_and_with_the_persons_resume() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, llm) =
            overseeing(&base, pool, "ok", &asking_first(UNBOUND), &[]).await;
        super::boss_allows(&llm).await;
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.set_mode").then_some(())
        })
        .await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let tool = overseer.tools.get("crew.set_mode").unwrap();
        let mut sessions = Vec::new();
        for name in ["acme-web", "acme-api"] {
            let s = new_session(&d, &base, name).await;
            hook_url(&base, s.id).await;
            d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
                .await
                .unwrap();
            eventually("Desk to know it acts anywhere", async || {
                d.acts_fully_in(s.id, "desk").then_some(())
            })
            .await;
            let done = tool
                .execute(
                    json!({"session_id": s.id.to_string(), "mode": "auto", "reason": "Routine."}),
                )
                .await
                .unwrap();
            assert!(done.output["done"].is_string(), "{done:?}");
            started_with(&base, s.id, "--permission-mode\nauto\n").await;
            sessions.push(s.id);
        }
        let (web, api) = (sessions[0], sessions[1]);

        // The person resumes one themselves: it starts in its own mode.
        stopped(&d, web).await;
        let before = starts_of(&base, web);
        d.resume(web, None, Some(By::you())).await.unwrap();
        let args = next_start(&base, web, &before).await;
        assert!(!args.contains("--permission-mode"), "{args}");
        assert_eq!(d.view(web).unwrap().mode, None);

        // Down to Act: it is no longer unbound, and the other starts in
        // its own mode at its next start, whoever starts it.
        write_config(
            &overseer,
            &asking_first(UNBOUND).replace("level = \"full\"", "level = \"act\""),
        );
        eventually("no longer unbound", async || {
            let (_, o) = crew.overseer_service()?;
            (!crew.unbound(&o)).then_some(())
        })
        .await;
        stopped(&d, api).await;
        let before = starts_of(&base, api);
        d.resume(api, None, None).await.unwrap();
        let args = next_start(&base, api, &before).await;
        assert!(!args.contains("--permission-mode"), "{args}");
        assert_eq!(d.view(api).unwrap().mode, None);

        // Unbound ends too with its budget spent; never with Anywhere off.
        let (_, mut o) = crew.overseer_service().unwrap();
        o.level = workforce_common::oversight::Level::Full;
        o.full.anywhere = false;
        assert!(o.unbound());
        o.full.budget_cents_per_day = Some(500);
        assert!(super::super::fully_given(&o, Some(5.0)).is_err(), "spent");
        assert!(super::super::fully_given(&o, Some(1.0)).is_ok());
    })
    .await;
}

/// A boss at Act that acts on its own puts a Claude Code session it runs in
/// auto, and the save that makes it ask first, through its settings, puts
/// the session back in its own mode at once: never by hand here.
#[tokio::test(flavor = "multi_thread")]
async fn saving_asks_first_takes_a_boss_on_its_owns_session_out_of_auto() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let at_act = UNBOUND.replace("level = \"full\"", "level = \"act\"");
        let alone = format!("{at_act}[sentinel]\nasks = \"dangerous\"\n");
        let (overseer, crew, d, llm) = overseeing(&base, pool, "ok", &alone, &[]).await;
        super::boss_allows(&llm).await;
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.set_mode").then_some(())
        })
        .await;
        let (_, o) = crew.overseer_service().unwrap();
        assert!(!crew.unbound(&o), "at Act");
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let s = new_session(&d, &base, "acme-web").await;
        hook_url(&base, s.id).await;
        d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        let tool = overseer.tools.get("crew.set_mode").unwrap();
        let set = |mode: &str| json!({"session_id": s.id.to_string(), "mode": mode, "reason": "Routine."});
        // Claude Code says the mode it started in on its first hook: it is
        // between turns, so the flip starts it again at once.
        let said = {
            let base = base.clone();
            tokio::spawn(async move {
                let url = started_in(&base, s.id, "auto").await;
                hook(
                    &url,
                    json!({"hook_event_name": "SessionStart", "session_id": "cli-1", "source": "resume", "permission_mode": "auto"}),
                )
                .await
            })
        };
        let done = tool.execute(set("auto")).await.unwrap();
        said.await.unwrap();
        assert!(done.output["done"].is_string(), "{done:?}");
        assert_eq!(d.mode_seen(s.id), Some(workforce_desk::mode::Mode::Auto));
        let not_run = tool.execute(set("bypassPermissions")).await.unwrap();
        assert!(not_run.output["done"].is_null(), "{not_run:?}");

        let before = starts_of(&base, s.id);
        let current = std::fs::read_to_string(
            overseer
                .workspace
                .join(workforce_common::config_files::WORKSPACE_CONFIG),
        )
        .unwrap();
        assert!(current.contains("asks = \"dangerous\""), "{current}");
        let store = crate::serve::shared_workflow_store(&overseer.config).await;
        crate::agent_config_write::save(
            &overseer,
            overseer.agent_id.as_str(),
            store.as_deref(),
            &current.replace("asks = \"dangerous\"", "asks = \"risky\""),
            workforce_orchestrator::workflow_store::EditContext::new("sentinel", None),
            |now| now == Some(current.as_str()),
        )
        .await
        .unwrap();
        let args = next_start(&base, s.id, &before).await;
        assert!(!args.contains("--permission-mode"), "{args}");
        eventually("its own mode", async || {
            d.view(s.id).unwrap().mode.is_none().then_some(())
        })
        .await;
    })
    .await;
}

/// What ends an unbound boss's hold over a running session in auto mode.
#[derive(Debug, Clone, Copy)]
enum Ends {
    DownToAct,
    BudgetSpent,
    Released,
    AnotherBoss,
}

/// A boss lowered from Act fully on disk is no longer unbound at the next
/// start of a session it kept in auto mode, though the crew hasn't told
/// Desk since: that session starts in its own mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_resumed_as_its_boss_is_lowered_starts_in_its_own_mode() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        // The crew's sync runs as it starts, and not again in this test.
        let once = Timing {
            tick: Duration::from_secs(3600),
            ..FAST
        };
        let (overseer, crew, d, llm) =
            overseeing_at(&base, pool, "ok", &asking_first(UNBOUND), &[], once).await;
        super::boss_allows(&llm).await;
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.set_mode").then_some(())
        })
        .await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let s = new_session(&d, &base, "acme-api").await;
        hook_url(&base, s.id).await;
        d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        let done = overseer
            .tools
            .get("crew.set_mode")
            .unwrap()
            .execute(json!({"session_id": s.id.to_string(), "mode": "auto", "reason": "Routine."}))
            .await
            .unwrap();
        assert!(done.output["done"].is_string(), "{done:?}");
        started_with(&base, s.id, "--permission-mode\nauto\n").await;
        stopped(&d, s.id).await;

        // Lowered on disk, and resumed before anything else happens.
        write_config(
            &overseer,
            &asking_first(UNBOUND).replace("level = \"full\"", "level = \"act\""),
        );
        assert!(!crew.unbound_now("desk"), "as its settings say now");
        let before = starts_of(&base, s.id);
        d.resume(s.id, None, None).await.unwrap();
        let args = next_start(&base, s.id, &before).await;
        assert!(!args.contains("--permission-mode"), "{args}");
        assert_eq!(d.view(s.id).unwrap().mode, None);
    })
    .await;
}

/// A config.toml that can't be read (empty, half-written) never lowers an
/// unbound boss, and the next one that can is read, even at the same
/// mtime. With no crew to ask, Desk keeps what the hub last said.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_config_keeps_the_boss_as_last_read_until_the_next_good_one() {
    use workforce_desk::charge::FullJudge as _;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, _d, _llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        assert!(crew.unbound_now("desk"));
        let path = overseer.workspace.join("config.toml");
        for unreadable in ["", "[oversight\nlevel = \"act\""] {
            std::fs::write(&path, unreadable).unwrap();
            assert!(crew.unbound_now("desk"), "{unreadable:?}");
        }
        let at = std::fs::metadata(&path).unwrap().modified().unwrap();
        write_config(
            &overseer,
            &UNBOUND.replace("level = \"full\"", "level = \"act\""),
        );
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(at)
            .unwrap();
        assert!(!crew.unbound_now("desk"), "read at the same mtime");

        let gone = super::super::FullJudge(std::sync::Weak::new());
        assert!(gone.unbound_now("desk"), "no crew: no opinion");
    })
    .await;
}

/// A session running in auto mode, which an unbound boss set, mid-turn:
/// when the boss stops being unbound over it, every boss action on it but
/// stopping it waits, and once its turn ends Desk starts it again in place
/// in its own mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_session_goes_back_to_its_own_mode_when_unbound_ends() {
    use workforce_desk::ledger::{Billing, Priced, Spend, Tokens};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let budgeted = asking_first(UNBOUND).replace(
            "anywhere = true\n",
            "anywhere = true\nbudget_usd_per_day = 1\n",
        );
        let (overseer, crew, d, llm) = overseeing(&base, pool, "ok", &asking_first(UNBOUND), &[]).await;
        super::boss_allows(&llm).await;
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.set_mode").then_some(())
        })
        .await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let tool = overseer.tools.get("crew.set_mode").unwrap();
        for (i, ends) in [
            Ends::DownToAct,
            Ends::BudgetSpent,
            Ends::Released,
            Ends::AnotherBoss,
        ]
        .into_iter()
        .enumerate()
        {
            let config = match ends {
                Ends::BudgetSpent => budgeted.clone(),
                _ => asking_first(UNBOUND),
            };
            write_config(&overseer, &config);
            super::super::config_saved(&overseer);
            eventually("unbound", async || {
                let (_, o) = crew.overseer_service()?;
                crew.unbound(&o).then_some(())
            })
            .await;
            let s = new_session(&d, &base, &format!("acme-{i}")).await;
            hook_url(&base, s.id).await;
            d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
                .await
                .unwrap();
            eventually("Desk to know it is unbound", async || {
                d.acts_fully_in(s.id, "desk").then_some(())
            })
            .await;
            let done = tool
                .execute(
                    json!({"session_id": s.id.to_string(), "mode": "auto", "reason": "Routine."}),
                )
                .await
                .unwrap();
            assert!(done.output["done"].is_string(), "{ends:?}: {done:?}");
            let url = started_in(&base, s.id, "auto").await;
            assert_eq!(
                d.view(s.id).unwrap().mode,
                Some(workforce_desk::mode::Mode::Auto)
            );
            // It works on a turn.
            hook(
                &url,
                json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t1",
                    "tool_input": {"command": "npm test"}}),
            )
            .await;
            eventually("its turn", async || {
                (d.view(s.id).unwrap().state == workforce_desk::model::SessionState::Working)
                    .then_some(())
            })
            .await;
            // While unbound, it asks the session for the deploy: queued for
            // its turn's end.
            let asked = overseer
                .tools
                .get("crew.nudge")
                .unwrap()
                .execute(json!({"session_id": s.id.to_string(), "message": "Run the deploy", "reason": "Next.",
                    "job": { "kind": "deploy", "target": "acme/web", "key": s.id.to_string() }}))
                .await
                .unwrap();
            assert!(asked.output["done"].is_string(), "{ends:?}: {asked:?}");
            let queued = eventually("the nudge queued", async || {
                d.store()
                    .line_inbox(&s.id.to_string())
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|m| m.text == "Run the deploy")
                    .map(|m| m.id)
            })
            .await;
            let before = starts_of(&base, s.id);
            match ends {
                Ends::DownToAct => {
                    write_config(
                        &overseer,
                        &asking_first(UNBOUND).replace("level = \"full\"", "level = \"act\""),
                    );
                    super::super::config_saved(&overseer);
                }
                Ends::BudgetSpent => {
                    d.store()
                        .ledger_write(
                            s.id,
                            Engine::Claude,
                            None,
                            &[workforce_desk::ledger_store::Kept {
                                spend: Spend {
                                    key: uuid::Uuid::new_v4().to_string(),
                                    at: chrono::Utc::now(),
                                    model: Some("claude-opus-5-5".into()),
                                    tokens: Tokens {
                                        input: 100,
                                        ..Default::default()
                                    },
                                    usd: Some(5.0),
                                    priced: Priced::Reported,
                                    billing: None,
                                },
                                billing: Billing::Key,
                                account: None,
                            }],
                        )
                        .await
                        .unwrap();
                }
                Ends::Released => {
                    d.release(s.id, &By::you()).await.unwrap();
                }
                Ends::AnotherBoss => {
                    d.take_on(
                        s.id,
                        &Party::manager("mia", "Mia"),
                        How::Handed,
                        &Default::default(),
                        &By::you(),
                    )
                    .await
                    .unwrap();
                }
            }
            // Until it is back in its own mode, the boss may only stop it.
            let deploy = Action::Nudge {
                to: Target::Session(s.id),
                message: "Run the deploy".into(),
                reply_to: None,
            };
            // An unbound boss that runs it again (Desk passes a session on
            // to its scope's overseer when the boss that took it oversees
            // nothing here) drives it in auto mode as before.
            let desks = || {
                matches!(ends, Ends::AnotherBoss)
                    && d.charge_of(s.id)
                        .is_some_and(|c| c.live() && c.boss == "desk")
            };
            // Taken back by the person, it is left alone altogether. Handed
            // to another boss, it may be passed on to this one before the
            // hold is ever seen, and then nothing holds it: who runs it then
            // is kept as it was seen.
            let held = eventually("the boss held", async || {
                let (_, o) = crew.overseer_service()?;
                match (crew.gate(&deploy, &o), ends) {
                    (Gate::No(why), Ends::Released) => Some(Ok(why.into_owned())),
                    (Gate::Suggest(why), _) if why.contains("still runs in auto mode") => {
                        Some(Ok(why.into_owned()))
                    }
                    (Gate::Run, Ends::AnotherBoss) => d
                        .charge_of(s.id)
                        .filter(|c| c.live())
                        .map(|c| Err(c.boss.clone())),
                    _ => None,
                }
            })
            .await;
            match (ends, held) {
                (_, Err(runs)) => assert_eq!(runs, "desk", "never held, yet not passed on"),
                (Ends::Released, Ok(why)) => assert!(why.contains("leave it alone"), "{why}"),
                (_, Ok(why)) => assert!(
                    why.contains("put back in its own mode") || why.contains("puts it back"),
                    "{why}"
                ),
            }
            assert_eq!(d.view(s.id).unwrap().mode, Some(workforce_desk::mode::Mode::Auto), "{ends:?}: mid-turn");
            // Stopping its turn still runs, Desk's side too, and ends it;
            // handed to another boss, it is that boss's to stop, so its turn
            // just ends.
            let (_, o) = crew.overseer_service().unwrap();
            match ends {
                Ends::AnotherBoss => hook(&url, json!({"hook_event_name": "Stop"})).await,
                Ends::Released => {
                    assert!(matches!(
                        crew.gate(&Action::Interrupt { session: s.id }, &o),
                        Gate::No(_)
                    ));
                    hook(&url, json!({"hook_event_name": "Stop"})).await
                }
                _ => {
                    assert_eq!(crew.gate(&Action::Interrupt { session: s.id }, &o), Gate::Run);
                    let stopped = overseer
                        .tools
                        .get("crew.interrupt")
                        .unwrap()
                        .execute(json!({"session_id": s.id.to_string(), "reason": "Hold on."}))
                        .await
                        .unwrap();
                    assert!(stopped.output["done"].is_string(), "{ends:?}: {stopped:?}");
                    json!(null)
                }
            };
            // The queued deploy never goes in while it runs in auto mode:
            // it starts again in its own mode first.
            let args = loop {
                let m = d.store().line_message(queued).await.unwrap().unwrap();
                let mode = d.view(s.id).unwrap().mode;
                // Queued still, held while it is stopped, or withdrawn with
                // the boss that sent it.
                use workforce_desk::line::Delivery;
                assert!(
                    mode.is_none()
                        || matches!(
                            m.delivery,
                            Delivery::Queued | Delivery::Held | Delivery::Withdrawn
                        )
                        || desks(),
                    "{ends:?}: {:?} in {mode:?}",
                    m.delivery
                );
                if let Some(a) = starts_of(&base, s.id).into_iter().find(|a| !before.contains(a)) {
                    break Some(a);
                }
                if mode.is_some() && desks() {
                    break None;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            let Some(args) = args else {
                assert!(matches!(ends, Ends::AnotherBoss), "{ends:?}");
                assert_eq!(crew.gate(&deploy, &crew.overseer_service().unwrap().1), Gate::Run);
                continue;
            };
            assert!(!args.contains("--permission-mode"), "{ends:?}: {args}");
            // In its own mode, the deploy goes in, asking as any turn does.
            let marker = format!("/hook/{}/", s.id);
            let at = args.find(&marker).unwrap();
            let token: String = args[at + marker.len()..]
                .chars()
                .take_while(char::is_ascii_hexdigit)
                .collect();
            let start = args[..at].rfind("http://").unwrap();
            let new_url = format!("{}{token}", &args[start..at + marker.len()]);
            hook(
                &new_url,
                json!({"hook_event_name": "SessionStart", "session_id": "cli-1", "source": "resume"}),
            )
            .await;
            // Typed in at its prompt, it is in once its marker comes back;
            // held while it was stopped, it waits on until it runs again.
            let went = eventually("the deploy settled", async || {
                let m = d.store().line_message(queued).await.unwrap()?;
                match m.delivery {
                    workforce_desk::line::Delivery::Queued
                    | workforce_desk::line::Delivery::Held => None,
                    workforce_desk::line::Delivery::Handed => {
                        let prompt = workforce_desk::line::marker(queued);
                        hook(&new_url, json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt})).await;
                        None
                    }
                    went => Some(went),
                }
            })
            .await;
            eprintln!("{ends:?}: the queued deploy {went:?}");
            // Its boss let go of it: what it sent is withdrawn. Otherwise,
            // another boss's now too, it goes in, in the session's own mode,
            // where what it leads to asks.
            match ends {
                Ends::Released => assert_eq!(went, workforce_desk::line::Delivery::Withdrawn),
                _ => assert_eq!(went, workforce_desk::line::Delivery::Delivered, "{ends:?}"),
            }
            eventually("its card", async || {
                d.view(s.id).unwrap().mode.is_none().then_some(())
            })
            .await;
            eventually("said in Activity", async || {
                d.activity(Filter::All, None, 80)
                    .await
                    .unwrap()
                    .events
                    .iter()
                    .any(|e| {
                        e.text
                            .starts_with(&format!("put acme-{i} back in its own mode"))
                    })
                    .then_some(())
            })
            .await;
        }
    })
    .await;
}

/// The hook URL a start of `id`'s CLI with `args` was given.
fn hook_of(args: &str, id: uuid::Uuid) -> String {
    let marker = format!("/hook/{id}/");
    let at = args.find(&marker).unwrap();
    let token: String = args[at + marker.len()..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    let start = args[..at].rfind("http://").unwrap();
    format!("{}{token}", &args[start..at + marker.len()])
}

/// Another agent's `desk.prompt` and `desk.approve` never drive a session
/// running in bypass mode: not while its boss is unbound over it, and not
/// once that has ended and it is on its way back to its own mode. Denying
/// what it asks still runs.
#[tokio::test(flavor = "multi_thread")]
async fn another_agents_desk_tools_never_drive_a_session_in_bypass() {
    use workforce_agent::tools::Tool as _;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        super::boss_allows(&llm).await;
        eventually("the overseer's tools", async || {
            overseer.tools.has("crew.set_mode").then_some(())
        })
        .await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let s = new_session(&d, &base, "acme-web").await;
        hook_url(&base, s.id).await;
        d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        eventually("Desk to know it is unbound", async || {
            d.acts_fully_in(s.id, "desk").then_some(())
        })
        .await;
        let done = overseer
            .tools
            .get("crew.set_mode")
            .unwrap()
            .execute(json!({"session_id": s.id.to_string(), "mode": "bypassPermissions", "reason": "Routine."}))
            .await
            .unwrap();
        assert!(done.output["done"].is_string(), "{done:?}");
        let args = eventually("its bypass start", async || {
            starts_of(&base, s.id)
                .into_iter()
                .find(|a| a.contains("--dangerously-skip-permissions\n"))
        })
        .await;
        let url = hook_of(&args, s.id);
        // What it asks below is one Desk never allows at once.
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let own = own_settings(&overseer);
        let tools = crate::desk_tools::DeskTool::all(&d, "scout");
        let tool = |name: &str| tools.iter().find(|t| t.name() == name).unwrap();
        let drives = async |when: &str| {
            let typed = tool("desk.prompt")
                .execute(json!({"session_id": s.id.to_string(), "prompt": "Run the deploy"}))
                .await
                .unwrap();
            assert!(!typed.success, "{when}: {typed:?}");
            assert!(
                typed.error.as_deref().unwrap_or_default().contains("bypass permissions mode"),
                "{when}: {typed:?}"
            );
            let asked = ask(&url, &own);
            let a = pending(&d, s.id, &own).await;
            let allowed = tool("desk.approve")
                .execute(json!({"session_id": s.id.to_string(), "approval_id": a.to_string(), "allow": true}))
                .await
                .unwrap();
            assert!(!allowed.success, "{when}: {allowed:?}");
            let denied = tool("desk.approve")
                .execute(json!({"session_id": s.id.to_string(), "approval_id": a.to_string(), "allow": false}))
                .await
                .unwrap();
            assert!(denied.success, "{when}: {denied:?}");
            assert_eq!(decided(asked.await.unwrap()), "deny", "{when}");
        };
        drives("unbound").await;

        // Mid-turn, down to Act: on its way back, and still not another's.
        hook(
            &url,
            json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t1",
                "tool_input": {"command": "npm test"}}),
        )
        .await;
        write_config(&overseer, &UNBOUND.replace("level = \"full\"", "level = \"act\""));
        super::super::config_saved(&overseer);
        eventually("no longer unbound", async || {
            let (_, o) = crew.overseer_service()?;
            (!crew.unbound(&o)).then_some(())
        })
        .await;
        assert_eq!(
            d.view(s.id).unwrap().mode,
            Some(workforce_desk::mode::Mode::BypassPermissions)
        );
        drives("after unbound ended").await;
    })
    .await;
}

/// The person put a session in auto mode in its own terminal (Desk keeps
/// no mode for it): its unbound boss's restart, and its resume after a
/// stop, start it in auto again, never Claude Code's default, and soon.
/// The person's own resume starts it in its own mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_bosss_resume_keeps_the_mode_the_session_last_ran_in() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        super::boss_allows(&llm).await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let s = new_session(&d, &base, "Cufflink Migration").await;
        let url = hook_url(&base, s.id).await;
        d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        eventually("Desk to know it acts anywhere", async || {
            d.acts_fully_in(s.id, "desk").then_some(())
        })
        .await;
        // Claude Code says the mode it runs in on each hook.
        hook(
            &url,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "go on", "permission_mode": "auto"}),
        )
        .await;
        eventually("its mode seen", async || {
            (d.mode_seen(s.id) == Some(workforce_desk::mode::Mode::Auto)).then_some(())
        })
        .await;
        let by = || By::manager("desk", &super::super::name_of(&overseer), "It was stuck.");
        let before = starts_of(&base, s.id);
        let done = tokio::time::timeout(
            Duration::from_secs(60),
            crew.perform(&Action::Restart { session: s.id, prompt: None }, by()),
        )
        .await
        .expect("a restart never hangs");
        assert!(done.is_ok(), "{done:?}");
        let args = next_start(&base, s.id, &before).await;
        assert!(args.contains("--permission-mode\nauto\n"), "{args}");

        // Stopped, then resumed by its boss: auto again (the mode it was
        // last seen in is kept across its stop).
        stopped(&d, s.id).await;
        let before = starts_of(&base, s.id);
        crew.perform(&Action::Resume { session: s.id, prompt: None }, by())
            .await
            .unwrap();
        let args = next_start(&base, s.id, &before).await;
        assert!(args.contains("--permission-mode\nauto\n"), "{args}");

        // The person's own resume: its own mode.
        stopped(&d, s.id).await;
        let before = starts_of(&base, s.id);
        d.resume(s.id, None, Some(By::you())).await.unwrap();
        let args = next_start(&base, s.id, &before).await;
        assert!(!args.contains("--permission-mode"), "{args}");
    })
    .await;
}

/// An agent whose config still says Act fully while another oversees its
/// scope (written since) is never unbound: only the overseer is.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_overseer_of_a_scope_is_unbound_by_its_config() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (former, _former_llm) = agent(&base, "former", "ok").await;
        write_config(&former, UNBOUND);
        std::fs::File::options()
            .write(true)
            .open(
                former
                    .workspace
                    .join(workforce_common::config_files::WORKSPACE_CONFIG),
            )
            .and_then(|f| {
                f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            })
            .unwrap();
        let (overseer, crew, _d, _llm) =
            overseeing(&base, pool, "ok", UNBOUND, &[Arc::clone(&former)]).await;
        let left = crew.oversight_of(&former);
        assert!(
            crew.unbound_given("former", &left),
            "its config alone says so"
        );
        assert!(!crew.oversees_unbound("former", &left));
        let o = crew.oversight_of(&overseer);
        assert!(crew.oversees_unbound(overseer.agent_id.as_str(), &o));
    })
    .await;
}
