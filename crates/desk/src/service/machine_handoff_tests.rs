//! Handing work to and from the person's machines: a handoff to a machine
//! keeps its brief here for the session Desk starts there, whose `brief`,
//! carried here, returns it; one that didn't start leaves nothing; a
//! machine's session's work continues here from what was kept of it; and
//! work never goes to, or comes from, a machine running another group's
//! sessions.

use serde_json::{json, Value};
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;

use super::accounts_tests::api;
use super::handoff_tests::{started_with, to, world, ACME, GLOBEX};
use super::Desk;
use crate::crew::By;
use crate::engine::Engine;
use crate::handoff::{After, Ask};
use crate::memory::carried::Kept;
use crate::memory::record::{Asker, Exchange};
use crate::store::build_pool;

const MACHINE: &str = "devbox";

fn on_machine(ask: Ask) -> Ask {
    Ask {
        egress_confirmed: true,
        machine: Some(MACHINE.into()),
        folder: Some("/home/me/acme-api".into()),
        source: Some(After::Keep),
        ..ask
    }
}

/// The brief the machine's session `id` reads, carried here.
async fn brief_there(d: &super::Desk, id: Uuid) -> Value {
    d.machine_memory(MACHINE, id, "/home/me/acme-api", "brief", &json!({}))
        .await
        .unwrap()
}

#[tokio::test]
async fn work_handed_to_a_machine_is_briefed_there_in_its_group() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let w = world(&pool, dir.path(), false).await;
        // This computer's sign-in is held for a model: what is said of it is
        // of work started here.
        {
            let now = chrono::Utc::now();
            let mut st = w.d.0.state.lock();
            let own = Desk::raw_of(&st, None);
            Desk::standing_mut(&mut st, &own).model_holds =
                vec![workforce_common::model_limit::ModelHold {
                    model: "fable".into(),
                    window: None,
                    until: now + chrono::Duration::days(2),
                    said: true,
                    at: now,
                    over_at: None,
                }];
        }
        for (ask, warned) in [
            (to(Engine::Claude), true),
            (on_machine(to(Engine::Claude)), false),
        ] {
            let preview = w.d.handoff_preview(w.acme, &ask, false).await.unwrap();
            assert_eq!(preview.may_charge.is_some(), warned, "{:?}", ask.machine);
        }
        let done =
            w.d.handoff_to_machine(w.acme, &on_machine(to(Engine::Claude)), By::you())
                .await
                .unwrap();
        let s = &done.start;
        assert_eq!(done.machine, MACHINE);
        assert_eq!(s.engine, Engine::Claude);
        assert_eq!(s.cwd, "/home/me/acme-api");
        assert_eq!(s.group.as_deref(), Some(ACME));
        assert!(
            s.prompt.contains("Call Desk's `brief` tool first"),
            "{}",
            s.prompt
        );
        assert!(done.said.starts_with("Handed over: "));
        // Nothing starts here: Desk starts it there.
        assert!(w.d.view(s.id).is_err());
        assert!(started_with(dir.path(), "claude").is_empty());
        // Placed in Acme before it runs, so its first `brief` reads it.
        let item = format!("session:{MACHINE}/{}", s.id);
        assert_eq!(
            w.d.layout()
                .group_of(&item)
                .map(|g| g.id.clone())
                .as_deref(),
            Some(ACME)
        );
        let read = brief_there(&w.d, s.id).await;
        let text = read["brief"].as_str().unwrap_or_default();
        assert!(text.contains("acme-api"), "{read}");

        // Started: one piece of work from then.
        w.d.handoff_started(w.acme, s.id, true).await.unwrap();
        assert_eq!(w.d.work_sessions(s.id), vec![w.acme, s.id]);
        let lineage = w.d.session_lineage(w.acme).await;
        assert_eq!(lineage.handed_to.map(|h| h.session), Some(s.id));
        // Said once.
        assert!(w.d.handoff_started(w.acme, s.id, true).await.is_err());

        // Globex's work never goes where Acme's runs.
        let e =
            w.d.handoff_to_machine(w.globex, &on_machine(to(Engine::Claude)), By::you())
                .await
                .unwrap_err();
        assert!(e.to_string().contains("another group's sessions"), "{e}");
    })
    .await;
}

#[tokio::test]
async fn a_handoff_to_a_machine_that_didnt_start_leaves_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let w = world(&pool, dir.path(), false).await;
        let done =
            w.d.handoff_to_machine(w.acme, &on_machine(to(Engine::Claude)), By::you())
                .await
                .unwrap();
        let id = done.start.id;
        assert!(
            w.d.handoff_started(w.globex, id, false).await.is_err(),
            "another's"
        );
        w.d.handoff_started(w.acme, id, false).await.unwrap();
        let read = brief_there(&w.d, id).await;
        assert_eq!(read["brief"], Value::Null, "{read}");
        let item = format!("session:{MACHINE}/{id}");
        assert!(w.d.layout().group_of(&item).is_none_or(|g| g.id != ACME));
        assert!(w.d.session_lineage(w.acme).await.handed_to.is_none());
        // And it can be handed on again.
        w.d.handoff_to_machine(w.acme, &on_machine(to(Engine::Claude)), By::you())
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn only_a_folder_and_a_new_session_go_to_a_machine() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let w = world(&pool, dir.path(), false).await;
        for (ask, says) in [
            (
                Ask {
                    folder: None,
                    ..on_machine(to(Engine::Claude))
                },
                "Say which folder",
            ),
            (
                Ask {
                    machine: Some("../x".into()),
                    ..on_machine(to(Engine::Claude))
                },
                "no machine called",
            ),
            (
                Ask {
                    account: Some(None),
                    ..on_machine(to(Engine::Claude))
                },
                "own sign-in",
            ),
        ] {
            let e =
                w.d.handoff_to_machine(w.acme, &ask, By::you())
                    .await
                    .unwrap_err();
            assert!(e.to_string().contains(says), "{e}");
        }
        // The usual handoff never starts one on a machine.
        let e =
            w.d.handoff(w.acme, &on_machine(to(Engine::Claude)), By::you())
                .await
                .unwrap_err();
        assert!(e.to_string().contains("on the machine"), "{e}");
        // A machine running Globex's sessions takes no Acme work.
        let globex = format!("session:laptop/{}", Uuid::new_v4());
        w.d.change_layout(|l| l.put(&globex, GLOBEX, None))
            .await
            .unwrap();
        let e =
            w.d.handoff_to_machine(
                w.acme,
                &Ask {
                    machine: Some("laptop".into()),
                    ..on_machine(to(Engine::Claude))
                },
                By::you(),
            )
            .await
            .unwrap_err();
        assert!(e.to_string().contains("another group's sessions"), "{e}");
    })
    .await;
}

/// What a machine's session said, as its machine carried it.
fn said(words: &str) -> Kept {
    let now = chrono::Utc::now();
    Kept {
        engine: Engine::Claude,
        cli_session_id: Some("cli-on-devbox".into()),
        source: None,
        folder: "/home/me/acme-api".into(),
        exchanges: vec![Exchange {
            key: format!("k-{}", Uuid::new_v4()),
            at: now - chrono::Duration::minutes(5),
            ended: Some(now),
            asker: Asker::Person,
            ask: words.into(),
            answer: "Done.".into(),
            steps: Vec::new(),
            files: Default::default(),
            commands: Vec::new(),
            errors: Vec::new(),
            compaction: false,
            redacted: 0,
            flagged: Default::default(),
        }],
    }
}

#[tokio::test]
async fn a_machines_sessions_work_continues_here_from_what_was_kept() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        // Its sign-in is read at once, as a held one is before a start.
        std::fs::write(dir.path().join("claude-signs-in"), "").unwrap();
        let w = world(&pool, dir.path(), false).await;
        w.d.read_engine_now(Engine::Claude).await;
        let there = Uuid::new_v4();
        let item = format!("session:{MACHINE}/{there}");
        w.d.change_layout(|l| l.put(&item, ACME, None))
            .await
            .unwrap();
        // Nothing kept yet: nothing to hand over but the goal.
        let e =
            w.d.machine_handoff_preview(MACHINE, there, &to(Engine::Claude))
                .await
                .unwrap_err();
        assert!(e.to_string().contains("remembers nothing"), "{e}");
        let kept =
            w.d.machine_keep(
                MACHINE,
                there,
                "vel-15",
                "/home/me/acme-api",
                said("Move the zebracorn job to the queue."),
            )
            .await
            .unwrap();
        assert_eq!(kept.kept, 1);

        let preview =
            w.d.machine_handoff_preview(MACHINE, there, &to(Engine::Claude))
                .await
                .unwrap();
        assert!(preview.brief.contains("zebracorn"), "{}", preview.brief);
        // The login it names is held for a model: it says so first.
        let named = Ask {
            account: Some(None),
            ..to(Engine::Claude)
        };
        let warned = async || {
            w.d.machine_handoff_preview(MACHINE, there, &named)
                .await
                .unwrap()
                .may_charge
        };
        assert_eq!(warned().await, None);
        let hold = |holds| {
            let mut st = w.d.0.state.lock();
            let own = Desk::raw_of(&st, None);
            Desk::standing_mut(&mut st, &own).model_holds = holds;
        };
        let now = chrono::Utc::now();
        hold(vec![workforce_common::model_limit::ModelHold {
            model: "fable".into(),
            window: None,
            until: now + chrono::Duration::days(2),
            said: true,
            at: now,
            over_at: None,
        }]);
        let warning = warned().await.unwrap();
        assert!(
            warning.contains("held for Fable") && warning.ends_with(Desk::MAY_CHARGE),
            "{warning}"
        );
        let folder = dir.path().join("acme-api").to_string_lossy().into_owned();
        let ask = Ask {
            egress_confirmed: true,
            folder: Some(folder.clone()),
            goal: Some("Queue the zebracorn job".into()),
            ..to(Engine::Claude)
        };
        // Naming no login says so too, as this hub keeps no accounts, and
        // nothing starts here without the person's yes to it.
        let unnamed = w.d.machine_handoff_preview(MACHINE, there, &ask).await;
        assert_eq!(unnamed.unwrap().may_charge, Some(warning));
        let had = w.d.list().len();
        let refused =
            w.d.handoff_from_machine(MACHINE, there, &ask, By::you())
                .await
                .unwrap_err();
        assert!(
            matches!(refused, crate::service::DeskError::AtLimit(_)),
            "{refused:?}"
        );
        assert_eq!(w.d.list().len(), had, "nothing was started");
        // Nor on a yes from anyone but the person's own Desk.
        let app = crate::api::sessions_router(w.d.clone(), crate::testing::hub_token_alone());
        let uri = format!("/api/desk/machines/{MACHINE}/sessions/{there}/handoff");
        let sent = |yes: bool| {
            json!({
                "engine": "claude", "egressConfirmed": true, "folder": &folder,
                "goal": "Queue the zebracorn job", "mayCost": yes,
            })
        };
        let (code, said) = api(&app, "POST", &uri, Some(sent(false))).await;
        assert_eq!((code, &said["code"]), (409, &json!("at_limit")), "{said}");
        let (code, said) = api(&app, "POST", &uri, Some(sent(true))).await;
        assert_eq!(code, 401, "{said}");
        assert_eq!(w.d.list().len(), had, "nothing was started");
        // That Desk is no administrator: let in with the yes alone.
        let paired = crate::api::sessions_router(w.d.clone(), crate::testing::paired_desk());
        let (code, said) = api(&paired, "POST", &uri, Some(sent(false))).await;
        assert_eq!(code, 403, "{said}");
        let gone = format!(
            "/api/desk/machines/{MACHINE}/sessions/{}/handoff",
            Uuid::new_v4()
        );
        let (code, said) = api(&paired, "POST", &gone, Some(sent(true))).await;
        assert!(code != 401 && code != 403, "let in: {code} {said}");
        assert_eq!(w.d.list().len(), had, "nothing was started");
        let ask = Ask {
            may_cost: true,
            ..ask
        };
        let done =
            w.d.handoff_from_machine(MACHINE, there, &ask, By::you())
                .await
                .unwrap();
        let here = done.session.id;
        assert_eq!(done.session.cwd, folder);
        assert_eq!(
            done.session.group.as_ref().map(|g| g.id.as_str()),
            Some(ACME)
        );
        assert!(done
            .notes
            .iter()
            .any(|n| n.contains("keeps running on devbox")));
        let brief =
            w.d.line_call(here, "brief", &json!({}), None)
                .await
                .unwrap();
        assert!(
            brief["brief"].as_str().unwrap().contains("zebracorn"),
            "{brief}"
        );
        assert_eq!(w.d.work_sessions(here), vec![there, here]);

        // Once the machine runs another group's session too, its sessions'
        // work isn't handed on from it.
        let globex = format!("session:{MACHINE}/{}", Uuid::new_v4());
        w.d.change_layout(|l| l.put(&globex, GLOBEX, None))
            .await
            .unwrap();
        let e =
            w.d.machine_handoff_preview(MACHINE, there, &to(Engine::Claude))
                .await
                .unwrap_err();
        assert!(e.to_string().contains("more than one group"), "{e}");
    })
    .await;
}
