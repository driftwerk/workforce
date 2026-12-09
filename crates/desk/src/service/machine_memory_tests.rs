//! Desk memory for sessions on the person's machines: on the person's own
//! computer a machine's session in Acme recalls Acme's and never Globex's,
//! its project is this computer's, a machine running another group's
//! sessions gives none, and its brief is served; on a machine, its calls
//! are carried with what its hub knows of it.

use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;

use super::memory_line_tests::{exchanges, refs, sessions_of, world_with, ACME, GLOBEX};
use crate::memory::carried::{Asker, Carried};
use crate::memory::reach::Reach;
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
