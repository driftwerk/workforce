//! A share that can't go says why on "What they see", until it goes again
//! (DW-937): the token the person's Desk linked an agent with ended on the
//! agent's hub (a Desk paired again as a new device), and every push since
//! was refused there with nothing said.

use std::sync::atomic::{AtomicU16, Ordering};

use workforce_desk::knows::{Digest, Rule};
use workforce_postgres::test_support::with_test_pool;

use super::*;

/// An agent's hub answering every push with what `status` holds then.
async fn hub_answering_pushes(status: Arc<AtomicU16>) -> String {
    let app = Router::new().route(
        "/api/desk-knows/push",
        axum::routing::post(move || {
            let status = StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap();
            async move {
                let words = (status == StatusCode::UNAUTHORIZED)
                    .then(
                        || json!({ "error": "This hub doesn't know that token, or it has ended." }),
                    )
                    .unwrap_or_else(|| json!({}));
                (status, Json(words))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn a_share_whose_token_ended_says_so_until_it_goes_and_one_with_no_link_asks_for_one() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = crate::desk_crew::tests::desk(pool, dir.path()).await;
        let status = Arc::new(AtomicU16::new(401));
        let url = hub_answering_pushes(Arc::clone(&status)).await;
        let hub = workforce_desk::hub_id_for_url(&url).unwrap();
        let person = Uuid::from_u128(7).to_string();
        let vault = crate::vault::Vault::open(
            &dir.path().join("links.json"),
            &crate::vault::Vault::generate_master_key(),
        )
        .unwrap();
        vault
            .set(
                &link_key(&hub, "allan"),
                &json!({ "url": url, "token": format!("wfk_{}", "a".repeat(40)), "person": person })
                    .to_string(),
            )
            .unwrap();
        vault
            .set(
                &link_key("elsewhere", "dee"),
                &json!({ "url": url, "token": format!("wfk_{}", "b".repeat(40)), "person": person })
                    .to_string(),
            )
            .unwrap();
        let state = Arc::new(GatewayState {
            vault: Some(Arc::new(vault)),
            ..Arc::try_unwrap(crate::remote_mcp::testing::fixture(false).state)
                .ok()
                .expect("the fixture's only handle")
        });
        let everything = Rule::new(&["all".to_string()], false, Digest::Live).unwrap();
        let now = Utc::now();
        let allan = format!("{hub}/allan");
        let store = d.store();
        store
            .knows_rule_put(&allan, &everything, now)
            .await
            .unwrap();
        store
            .knows_rule_put("elsewhere/bea", &everything, now)
            .await
            .unwrap();
        store
            .knows_rule_put("elsewhere/dee", &everything, now)
            .await
            .unwrap();
        store
            .knows_rule_put("elsewhere/cy", &Rule::default(), now)
            .await
            .unwrap();
        let sync = KnowsSync::new(
            state,
            d.clone(),
            DeskKnowsSyncConfig::default(),
            Arc::new(move || Some(person.clone())),
        );

        sync.pass().await;
        let ended = store
            .knows_stuck(&allan)
            .await
            .unwrap()
            .expect("allan's share can't go");
        assert_eq!(
            ended.why,
            "This hub doesn't know that token, or it has ended."
        );
        assert!(ended.relink, "a fresh link lets it go again");
        let unlinked = store
            .knows_stuck("elsewhere/bea")
            .await
            .unwrap()
            .expect("bea is never linked");
        assert!(unlinked.relink);
        let astray = store
            .knows_stuck("elsewhere/dee")
            .await
            .unwrap()
            .expect("dee's link names another hub");
        assert!(
            !astray.relink,
            "a fresh link can't mend a link at another address"
        );
        assert_eq!(
            store.knows_stuck("elsewhere/cy").await.unwrap(),
            None,
            "a rule that shares nothing needs no link"
        );

        // Waiting out its back-off, it is still said, from when it began.
        sync.pass().await;
        assert_eq!(store.knows_stuck(&allan).await.unwrap(), Some(ended));

        // Linked again: it goes, and nothing is said any more.
        status.store(200, Ordering::SeqCst);
        sync.spent.lock().clear();
        sync.pass().await;
        assert_eq!(store.knows_stuck(&allan).await.unwrap(), None);
    })
    .await;
}
