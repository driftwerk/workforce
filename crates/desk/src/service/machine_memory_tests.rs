//! Desk memory for sessions on the person's machines: on the person's own
//! computer a machine's session in Acme recalls Acme's and never Globex's,
//! its project is this computer's, a machine running another group's
//! sessions gives none, and its brief is served; on a machine, its calls
//! are carried with what its hub knows of it. What a machine's sessions
//! said is kept on the person's own computer in their group alone, under
//! its switches, and carried from the machine once.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;

use super::memory_line_tests::{exchanges, refs, sessions_of, until, world_with, ACME, GLOBEX};
use crate::engine::Engine;
use crate::memory::carried::{Asker, Carried, Kept, KeptAnswer};
use crate::memory::reach::Reach;
use crate::memory::record::Exchange;
use crate::memory::Skip;
use crate::store::build_pool;

const MACHINE: &str = "devbox";

fn item(id: Uuid) -> String {
    format!("session:{MACHINE}/{id}")
}

#[tokio::test]
async fn a_machines_session_in_acme_recalls_acmes_and_never_globexs() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let on_it = Uuid::new_v4();
        let (d, store, w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Group,
            false,
            &[(item(on_it), ACME)],
        )
        .await;
        let answer = d
            .machine_memory(
                MACHINE,
                on_it,
                "/home/me/acme-web",
                "recall",
                &json!({ "query": "HttpOnly", "limit": 20 }),
            )
            .await
            .unwrap();
        let got = sessions_of(&store, &refs(&answer)).await;
        assert!(!got.is_empty(), "{answer}");
        assert!(got.is_subset(&[w.web, w.web2, w.api].into()), "{got:?}");
        assert!(!got.contains(&w.globex));
        // Globex's rows can't be read by their ref either.
        let globex = format!("x-{}", exchanges(&store, w.globex).await[0]);
        let err = d
            .machine_memory(
                MACHINE,
                on_it,
                "/home/me/acme-web",
                "recall_read",
                &json!({ "ref": globex }),
            )
            .await
            .unwrap_err();
        assert!(err.starts_with("Nothing you may read"), "{err}");
        // Acme's can.
        let acme = format!("x-{}", exchanges(&store, w.api).await[0]);
        let read = d
            .machine_memory(
                MACHINE,
                on_it,
                "/home/me/acme-web",
                "recall_read",
                &json!({ "ref": acme }),
            )
            .await
            .unwrap();
        assert!(read.to_string().contains(&acme[2..]), "{read}");
    })
    .await;
}

#[tokio::test]
async fn a_machines_project_is_the_same_repository_here() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let on_it = Uuid::new_v4();
        let (d, store, w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Project,
            false,
            &[(item(on_it), ACME)],
        )
        .await;
        let answer = d
            .machine_memory(
                MACHINE,
                on_it,
                "/home/me/code/acme-web",
                "recall",
                &json!({ "query": "HttpOnly", "limit": 20 }),
            )
            .await
            .unwrap();
        let got = sessions_of(&store, &refs(&answer)).await;
        assert_eq!(got, [w.web, w.web2].into(), "{answer}");
    })
    .await;
}

#[tokio::test]
async fn a_machine_with_another_groups_sessions_gives_none() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (acme, globex, loose) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (d, _store, _w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Group,
            false,
            &[(item(acme), ACME), (item(globex), GLOBEX)],
        )
        .await;
        for id in [acme, globex, loose] {
            let err = d
                .machine_memory(
                    MACHINE,
                    id,
                    "/home/me/acme-web",
                    "recall",
                    &json!({ "query": "HttpOnly" }),
                )
                .await
                .unwrap_err();
            assert!(err.contains("more than one group"), "{err}");
        }
        // Another machine's sessions are their own.
        let elsewhere = d
            .machine_memory(
                "laptop",
                loose,
                "/home/me/acme-web",
                "recall",
                &json!({ "query": "HttpOnly" }),
            )
            .await;
        assert!(elsewhere.is_ok(), "{elsewhere:?}");
    })
    .await;
}

#[tokio::test]
async fn an_unplaced_session_on_a_clients_machine_gets_none() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (acme, loose) = (Uuid::new_v4(), Uuid::new_v4());
        let (d, _store, _w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Group,
            false,
            &[(item(acme), ACME)],
        )
        .await;
        let err = d
            .machine_memory(
                MACHINE,
                loose,
                "/p",
                "recall",
                &json!({ "query": "HttpOnly" }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("another group's sessions"), "{err}");
    })
    .await;
}

/// A machine's session started from a board's ticket recalls and is kept
/// at once, before the page that started it places it: given a ticket of
/// Acme's board, it works in Acme, as its Linear and Jira calls do.
#[tokio::test]
async fn an_unplaced_session_works_in_its_tickets_group() {
    with_test_pool(build_pool, |pool| async move {
        use crate::board::TicketState;
        use crate::crew::By;
        use crate::service::{AssignTo, MachineSessionFor, NewBoard, NewTicket};
        let dir = tempfile::tempdir().unwrap();
        let (placed, on_it) = (Uuid::new_v4(), Uuid::new_v4());
        let (d, store, w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Group,
            false,
            &[(item(placed), ACME)],
        )
        .await;
        let query = json!({ "query": "HttpOnly", "limit": 20 });
        let recall = || d.machine_memory(MACHINE, on_it, "/home/me/acme-web", "recall", &query);
        let err = recall().await.unwrap_err();
        assert!(err.contains("another group's sessions"), "{err}");

        let board = d
            .create_board(NewBoard {
                name: "Acme".into(),
                group: Some(ACME.into()),
                prefix: None,
            })
            .await
            .unwrap();
        let t = d
            .create_ticket(
                NewTicket {
                    board: board.id,
                    title: "Referral inbox design".into(),
                    body: String::new(),
                    state: Some(TicketState::Todo),
                    needs: vec![],
                },
                &By::you(),
            )
            .await
            .unwrap();
        d.assign_ticket(
            t.ticket.id,
            Some(AssignTo::MachineSession(MachineSessionFor {
                machine: MACHINE.into(),
                id: on_it,
                name: "ACME-1".into(),
            })),
            &By::you(),
        )
        .await
        .unwrap();

        let got = sessions_of(&store, &refs(&recall().await.unwrap())).await;
        assert!(
            !got.is_empty() && got.is_subset(&[w.web, w.web2, w.api].into()),
            "{got:?}"
        );
        let kept = keep(&d, on_it, vec![said("k-1", "referral inbox")]).await;
        assert_eq!(kept.kept, 1, "{kept:?}");
        let client = store.pool().get().await.unwrap();
        let row = client
            .query_one(
                "SELECT group_id FROM memory_exchanges WHERE session = $1",
                &[&on_it],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, Option<String>>(0).as_deref(), Some(ACME));
    })
    .await;
}

#[tokio::test]
async fn a_machines_brief_is_served_and_other_tools_are_not_carried() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let on_it = Uuid::new_v4();
        let (d, _store, _w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Group,
            false,
            &[(item(on_it), ACME)],
        )
        .await;
        let brief = d
            .machine_memory(MACHINE, on_it, "/p", "brief", &json!({}))
            .await
            .unwrap();
        assert_eq!(brief["brief"], Value::Null);
        assert!(brief["note"]
            .as_str()
            .unwrap()
            .contains("No work was handed"));
        for tool in ["tell", "inbox", "linear"] {
            let err = d
                .machine_memory(MACHINE, on_it, "/p", tool, &json!({}))
                .await
                .unwrap_err();
            assert!(err.contains("carries no tool"), "{tool}: {err}");
        }
    })
    .await;
}

/// The person's own computer as a machine's hub reaches it: what it was
/// asked, and what it answers.
#[derive(Default)]
struct Home(Mutex<Vec<(Asker, String, Value)>>);

#[async_trait]
impl Carried for Home {
    async fn memory(&self, asker: &Asker, tool: &str, input: &Value) -> Result<Value, String> {
        self.0
            .lock()
            .push((asker.clone(), tool.to_string(), input.clone()));
        Ok(json!({ "found": 0, "from": "home" }))
    }
}

#[tokio::test]
async fn on_a_machine_memory_calls_are_carried_with_what_its_hub_knows() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _store, w, _index, _cancel) =
            world_with(&pool, dir.path(), Reach::Group, true, &[]).await;
        let home = Arc::new(Home::default());
        d.carried_with(Arc::clone(&home) as _);
        for (tool, input) in [
            ("recall", json!({ "query": "HttpOnly", "reach": "work" })),
            ("recall_read", json!({ "ref": "x-0" })),
            ("brief", json!({})),
        ] {
            let got = d.line_call(w.web, tool, &input, None).await.unwrap();
            assert_eq!(got["from"], "home", "{tool}");
        }
        // A call that doesn't parse is refused here, and never carried.
        assert!(d
            .line_call(w.web, "recall", &json!({ "reach": "everything" }), None)
            .await
            .is_err());
        let asked = home.0.lock().clone();
        assert_eq!(asked.len(), 3);
        for (asker, _, _) in &asked {
            assert_eq!(asker.session, w.web);
            assert!(asker.project.ends_with("acme-web"), "{}", asker.project);
        }
        assert_eq!(asked[0].2["reach"], "work");
    })
    .await;
}

// ── What a machine's sessions said, kept on the person's own computer ────

/// An exchange a machine's session had, its words `words`, with a secret
/// its machine didn't hide.
fn said(key: &str, words: &str) -> Exchange {
    let now = chrono::Utc::now();
    Exchange {
        key: key.into(),
        at: now - chrono::Duration::minutes(5),
        ended: Some(now),
        asker: crate::memory::record::Asker::Person,
        ask: format!("{words}, the token is SECRET-abc123"),
        answer: format!("Done: {words}."),
        steps: Vec::new(),
        files: Default::default(),
        commands: vec!["export KEY=SECRET-zz9".into()],
        errors: Vec::new(),
        compaction: false,
        redacted: 0,
        flagged: Default::default(),
    }
}

fn kept(exchanges: Vec<Exchange>) -> Kept {
    Kept {
        engine: Engine::Claude,
        cli_session_id: Some("cli-on-devbox".into()),
        source: Some("/home/me/.claude/projects/acme/cli-on-devbox.jsonl".into()),
        folder: "/home/me/code/acme-web".into(),
        exchanges,
    }
}

async fn keep(d: &super::Desk, id: Uuid, exchanges: Vec<Exchange>) -> KeptAnswer {
    d.machine_keep(
        MACHINE,
        id,
        "vel-15",
        "/home/me/code/acme-web",
        kept(exchanges),
    )
    .await
    .unwrap()
}

async fn recalled(answer: &Value, store: &crate::store::DeskStore) -> HashSet<Uuid> {
    sessions_of(store, &refs(answer)).await
}

#[tokio::test]
async fn a_machines_conversation_is_kept_in_its_group_and_recalled_there_alone() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (on_it, other) = (Uuid::new_v4(), Uuid::new_v4());
        let (d, store, w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Group,
            false,
            &[(item(on_it), ACME), (item(other), ACME)],
        )
        .await;
        let got = keep(&d, on_it, vec![said("k-1", "zebracorn migration")]).await;
        assert_eq!(got.kept, 1, "{got:?}");
        // Kept in Acme, in the same repository here, its secrets hidden as
        // this computer hides them.
        let client = store.pool().get().await.unwrap();
        let row = client
            .query_one(
                "SELECT group_id, project, ask, commands, redacted FROM memory_exchanges \
                 WHERE session = $1",
                &[&on_it],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, Option<String>>(0).as_deref(), Some(ACME));
        let project: String = row.get(1);
        assert!(
            project.ends_with("acme-web") && !project.starts_with("/home/me"),
            "{project}"
        );
        let (ask, commands): (String, Vec<String>) = (row.get(2), row.get(3));
        assert!(
            !ask.contains("abc123") && !commands[0].contains("zz9"),
            "{ask} {commands:?}"
        );
        assert_eq!(row.get::<_, i32>(4), 2);
        until(&d, "indexed", async || {
            let s = d.memory_index_status().await.unwrap();
            s.backlog == 0 && s.failing.is_none()
        })
        .await;

        let query = json!({ "query": "zebracorn", "reach": "group" });
        // Acme's sessions here recall it, and Globex's never.
        let acme = d.line_call(w.web, "recall", &query, None).await.unwrap();
        assert!(recalled(&acme, &store).await.contains(&on_it), "{acme}");
        let globex = d.line_call(w.globex, "recall", &query, None).await.unwrap();
        assert!(
            !recalled(&globex, &store).await.contains(&on_it),
            "{globex}"
        );
        // So does another of Acme's sessions on the machine.
        let there = d
            .machine_memory(MACHINE, other, "/home/me/code/acme-web", "recall", &query)
            .await
            .unwrap();
        assert!(recalled(&there, &store).await.contains(&on_it), "{there}");

        // Carried again, it is kept once.
        keep(&d, on_it, vec![said("k-1", "zebracorn migration")]).await;
        assert_eq!(exchanges(&store, on_it).await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_machine_running_another_groups_sessions_keeps_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (acme, globex, loose) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (d, store, _w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Group,
            false,
            &[(item(acme), ACME), (item(globex), GLOBEX)],
        )
        .await;
        for id in [acme, globex, loose] {
            let got = keep(&d, id, vec![said(&format!("k-{id}"), "mixed")]).await;
            assert_eq!(got.kept, 0);
            assert!(got.not_kept.unwrap().contains("group"));
            assert!(exchanges(&store, id).await.is_empty());
        }
    })
    .await;
}

#[tokio::test]
async fn the_persons_switches_keep_a_machines_conversation_out() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let on_it = Uuid::new_v4();
        let (d, store, _w, _index, _cancel) = world_with(
            &pool,
            dir.path(),
            Reach::Group,
            false,
            &[(item(on_it), ACME)],
        )
        .await;
        // Paused: nothing is kept.
        store
            .put_setting(crate::memory_store::PAUSED, &json!(true))
            .await
            .unwrap();
        let got = keep(&d, on_it, vec![said("k-p", "paused")]).await;
        assert_eq!(got.not_kept.as_deref(), Some(Skip::Paused.plain()));
        store
            .put_setting(crate::memory_store::PAUSED, &json!(false))
            .await
            .unwrap();
        // Its group's harvest off: nothing is kept.
        let off = crate::memory_store::group_key(ACME);
        store
            .put_setting(&off, &json!({ "harvest": false }))
            .await
            .unwrap();
        let got = keep(&d, on_it, vec![said("k-g", "group off")]).await;
        assert_eq!(got.not_kept.as_deref(), Some(Skip::GroupOff.plain()));
        store
            .put_setting(&off, &json!({ "harvest": true }))
            .await
            .unwrap();
        assert!(exchanges(&store, on_it).await.is_empty());
        // Forgotten: what was kept goes, and is never kept again.
        assert_eq!(
            keep(&d, on_it, vec![said("k-f", "forget me")]).await.kept,
            1
        );
        d.forget_memory(on_it).await.unwrap();
        assert!(exchanges(&store, on_it).await.is_empty());
        let got = keep(
            &d,
            on_it,
            vec![said("k-f", "forget me"), said("k-n", "and me")],
        )
        .await;
        assert_eq!(got.not_kept.as_deref(), Some(Skip::Forgotten.plain()));
        assert!(exchanges(&store, on_it).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_machines_hub_carries_each_ended_exchange_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _store, w, _index, _cancel) =
            world_with(&pool, dir.path(), Reach::Group, true, &[]).await;
        // Its own harvest's exchanges, each ended, a session at a time.
        let first = d.memory_to_carry(&[]).await.unwrap().unwrap();
        assert_eq!(first.kept.engine, Engine::Claude);
        assert!(!first.kept.exchanges.is_empty());
        assert!(first.kept.exchanges.iter().all(|x| x.ended.is_some()));
        assert!(!first.project.is_empty());
        let keys = |n: &crate::memory::carried::ToCarry| -> Vec<String> {
            n.kept.exchanges.iter().map(|x| x.key.clone()).collect()
        };
        d.memory_were_carried(first.session, first.kept.engine, &keys(&first))
            .await
            .unwrap();
        // Never carried again; a session passed over is skipped.
        let next = d.memory_to_carry(&[]).await.unwrap().unwrap();
        assert_ne!(next.session, first.session);
        let skipped = d.memory_to_carry(&[next.session]).await.unwrap();
        assert!(skipped.is_none_or(|s| s.session != next.session));
        let mut carried = vec![first.session];
        while let Some(n) = d.memory_to_carry(&[]).await.unwrap() {
            d.memory_were_carried(n.session, n.kept.engine, &keys(&n))
                .await
                .unwrap();
            carried.push(n.session);
            assert!(carried.len() < 64, "never done");
        }
        for s in [w.web, w.web2, w.api, w.globex] {
            assert!(carried.contains(&s), "{carried:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn the_persons_own_computer_carries_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (home, ..) = world_with(&pool, dir.path(), Reach::Group, false, &[]).await;
        assert!(home.memory_to_carry(&[]).await.unwrap().is_none());
    })
    .await;
}
