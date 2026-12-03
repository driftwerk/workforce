use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::adapters::cloudflare::CloudflareSkill;
use crate::adapters::test_support::{InMem, LayeredInMem, Logs};

const USER_TOKEN: &str = "cfut_0aB1cD2eF3gH4iJ5kL6mN7oP8qR9sT0uV1wX2yZ3";
const ACCOUNT_TOKEN: &str = "cfat_9zY8xW7vU6tS5rQ4pO3nM2lK1jI0hG9fE8dC7bA6";
const LEGACY_TOKEN: &str = "Ab3dEf6hIj9lMn2pQr5tUv8xYz1bCd4fGh7jKl0n";
const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";
const OTHER_ACCOUNT: &str = "fedcba9876543210fedcba9876543210";

fn session(server: &MockServer, token: &str, account: Option<&str>) -> Session {
    Session::new(reqwest::Client::new(), &server.uri(), token, account).unwrap()
}

fn ok(result: Value) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({ "success": true, "errors": [], "messages": [], "result": result }))
}

fn active() -> ResponseTemplate {
    ok(json!({ "id": "tok-1", "status": "active", "expires_on": "2027-01-01T00:00:00Z" }))
}

fn invalid_token() -> ResponseTemplate {
    ResponseTemplate::new(401).set_body_json(json!({
        "success": false,
        "errors": [{ "code": 1000, "message": "Invalid API Token" }],
        "messages": [],
        "result": null
    }))
}

async fn bearer_seen(server: &MockServer, connection: &Connection, token: &str) {
    Mock::given(method("GET"))
        .and(path("/accounts"))
        .and(header("authorization", format!("Bearer {token}").as_str()))
        .respond_with(ok(json!([])))
        .expect(1)
        .mount(server)
        .await;
    connection
        .session()
        .unwrap()
        .list("/accounts", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn a_flat_agent_tier_token_is_the_default_connection_and_sent_as_bearer() {
    let server = MockServer::start().await;
    let store = LayeredInMem::new(&[("skills/cloudflare/api_token", USER_TOKEN)], &[]);
    assert_eq!(
        CloudflareSkill::instance_paths().names(store.as_ref()),
        ["default"]
    );
    let connection = Connection::new(store, "default", &server.uri()).unwrap();
    bearer_seen(&server, &connection, USER_TOKEN).await;
}

#[tokio::test]
async fn a_persons_own_token_wins_over_the_agents_and_brings_its_own_account_id() {
    let server = MockServer::start().await;
    let agent = [
        ("skills/cloudflare/api_token", LEGACY_TOKEN),
        ("skills/cloudflare/account_id", OTHER_ACCOUNT),
    ];
    let store = LayeredInMem::new(
        &agent,
        &[
            ("skills/cloudflare/api_token", USER_TOKEN),
            ("skills/cloudflare/account_id", ACCOUNT),
        ],
    );
    let connection = Connection::new(store, "default", &server.uri()).unwrap();
    assert_eq!(connection.session().unwrap().account_id(), Some(ACCOUNT));
    bearer_seen(&server, &connection, USER_TOKEN).await;

    let store = LayeredInMem::new(&agent, &[("skills/cloudflare/api_token", USER_TOKEN)]);
    let connection = Connection::new(store, "default", &server.uri()).unwrap();
    assert_eq!(
        connection.session().unwrap().account_id(),
        Some(OTHER_ACCOUNT)
    );
}

#[tokio::test]
async fn a_named_connection_reads_its_own_keys_before_the_flat_ones() {
    let server = MockServer::start().await;
    let store = InMem::from(&[
        ("skills/cloudflare/api_token", LEGACY_TOKEN),
        ("skills/cloudflare/account_id", OTHER_ACCOUNT),
        ("skills/cloudflare/accounts/prod/api_token", ACCOUNT_TOKEN),
        ("skills/cloudflare/accounts/prod/account_id", ACCOUNT),
    ]);
    let connection = Connection::new(store, "prod", &server.uri()).unwrap();
    assert_eq!(connection.session().unwrap().account_id(), Some(ACCOUNT));
    bearer_seen(&server, &connection, ACCOUNT_TOKEN).await;
}

#[test]
fn no_token_is_an_invalid_session_that_names_the_path_and_not_a_value() {
    let store = InMem::from(&[("skills/cloudflare/accounts/prod/account_id", ACCOUNT)]);
    let Err(Invalid(message)) = Connection::new(store, "prod", API).unwrap().session() else {
        panic!("a session without a token")
    };
    assert!(
        message.contains("skills/cloudflare/accounts/prod/api_token"),
        "{message}"
    );
    assert!(!message.contains(ACCOUNT), "{message}");
}

#[test]
fn account_tag_accepts_32_hex_any_case_and_refuses_anything_else() {
    assert_eq!(account_tag(ACCOUNT).unwrap(), ACCOUNT);
    assert_eq!(
        account_tag(&format!(" {} ", ACCOUNT.to_uppercase())).unwrap(),
        ACCOUNT
    );
    for bad in [
        &ACCOUNT[..31],
        &format!("{ACCOUNT}0"),
        "0123456789abcdef0123456789abcdeg",
        "0123456789abcdef/123456789abcdef",
        "",
    ] {
        assert!(matches!(account_tag(bad), Err(Invalid(_))), "{bad}");
    }
}

#[test]
fn clamp_per_page_defaults_to_20_and_keeps_within_5_to_50() {
    assert_eq!(clamp_per_page(None), 20);
    assert_eq!(clamp_per_page(Some(0)), 20);
    assert_eq!(clamp_per_page(Some(1)), MIN_PER_PAGE);
    assert_eq!(clamp_per_page(Some(7)), 7);
    assert_eq!(clamp_per_page(Some(500)), MAX_PER_PAGE);
}

#[test]
fn outcome_maps_status_and_envelope() {
    let envelope = |success: bool, code: i64| {
        json!({ "success": success, "errors": [{ "code": code, "message": "said so" }], "result": [] })
            .to_string()
    };
    assert_eq!(
        outcome(200, None, r#"{"success":true,"errors":[],"result":[1]}"#),
        Ok(json!({ "success": true, "errors": [], "result": [1] }))
    );
    assert_eq!(
        outcome(200, None, &envelope(false, 1001)),
        Err(Failed("Cloudflare answered 200: [1001] said so".into()))
    );
    assert!(matches!(outcome(401, None, ""), Err(Refused(_))));
    assert_eq!(
        outcome(403, None, &envelope(false, 10000)),
        Err(Refused("[10000] said so".into()))
    );
    assert_eq!(
        outcome(400, None, &envelope(false, 1000)),
        Err(Refused("[1000] said so".into()))
    );
    let Err(Failed(missing)) = outcome(404, None, &envelope(false, 7003)) else {
        panic!("a 404 fails")
    };
    assert!(missing.contains("[7003]"), "{missing}");
    let html = format!("<html>{}</html>", "x".repeat(500));
    let Err(Failed(down)) = outcome(500, None, &html) else {
        panic!("a 500 fails")
    };
    let excerpt = down.trim_start_matches("Cloudflare answered 500: ");
    assert!(excerpt.starts_with("<html>"), "{down}");
    assert!(excerpt.chars().count() <= 200, "{down}");
    assert_eq!(
        outcome(429, Some(30), &envelope(false, 971)),
        Err(RateLimited {
            message: "Cloudflare rate limit: [971] said so".into(),
            retry_after: Some(30)
        })
    );
}

#[tokio::test]
async fn a_429_reaches_the_tool_as_a_typed_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/zones"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "30")
                .set_body_json(json!({ "success": false, "errors": [{ "code": 971, "message": "Please wait and consider throttling your request speed" }] })),
        )
        .mount(&server)
        .await;
    let store = InMem::from(&[("skills/cloudflare/api_token", USER_TOKEN)]);
    let skill = CloudflareSkill::with_store(store, None, &server.uri());
    let zones = skill
        .tools()
        .into_iter()
        .find(|t| t.name() == "cloudflare.zones_list")
        .unwrap();
    let ran = zones.execute(json!({})).await.unwrap();
    assert!(!ran.success);
    assert_eq!(ran.rate_limited.unwrap().retry_after_secs, Some(30));
}

#[test]
fn list_reads_result_info_and_survives_its_absence() {
    assert_eq!(
        page(json!({
            "result": [{ "id": "a" }, { "id": "b" }],
            "result_info": { "page": 2, "per_page": 2, "total_pages": 3, "total_count": 6 }
        })),
        Ok(Page {
            result: vec![json!({ "id": "a" }), json!({ "id": "b" })],
            page: 2,
            total_pages: 3,
            total_count: 6
        })
    );
    assert_eq!(
        page(json!({ "result": [{ "id": "a" }] })),
        Ok(Page {
            result: vec![json!({ "id": "a" })],
            page: 1,
            total_pages: 1,
            total_count: 1
        })
    );
    assert!(matches!(page(json!({ "result": {} })), Err(Failed(_))));
    assert!(matches!(page(json!([1, 2])), Err(Failed(_))));
}

#[test]
fn verify_order_follows_the_token_kind() {
    let only = |first| VerifyOrder {
        first,
        fallback: None,
        ask_for_account: false,
    };
    let account = || Endpoint::Account(ACCOUNT.into());
    assert_eq!(verify_order(USER_TOKEN, None), only(Endpoint::User));
    assert_eq!(
        verify_order(USER_TOKEN, Some(ACCOUNT)),
        only(Endpoint::User)
    );
    assert_eq!(verify_order(ACCOUNT_TOKEN, Some(ACCOUNT)), only(account()));
    assert_eq!(
        verify_order(ACCOUNT_TOKEN, None),
        only(Endpoint::DiscoverAccount)
    );
    assert_eq!(
        verify_order(LEGACY_TOKEN, Some(ACCOUNT)),
        VerifyOrder {
            first: account(),
            fallback: Some(Endpoint::User),
            ask_for_account: true
        }
    );
    assert_eq!(
        verify_order(LEGACY_TOKEN, None),
        VerifyOrder {
            first: Endpoint::User,
            fallback: None,
            ask_for_account: true
        }
    );
}

#[tokio::test]
async fn an_account_token_without_an_id_is_verified_at_its_only_account() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/accounts"))
        .and(query_param("per_page", "5"))
        .respond_with(ok(json!([{ "id": ACCOUNT, "name": "Acme" }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/accounts/{ACCOUNT}/tokens/verify")))
        .respond_with(active())
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user/tokens/verify"))
        .respond_with(invalid_token())
        .expect(0)
        .mount(&server)
        .await;
    let status = session(&server, ACCOUNT_TOKEN, None)
        .verify()
        .await
        .unwrap();
    assert_eq!(status.owner, Owner::Account(ACCOUNT.into()));
    assert_eq!(status.expires_on.as_deref(), Some("2027-01-01T00:00:00Z"));
}

#[tokio::test]
async fn an_account_token_seeing_several_accounts_asks_for_the_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/accounts"))
        .respond_with(ok(
            json!([{ "id": ACCOUNT, "name": "Acme" }, { "id": OTHER_ACCOUNT, "name": "Example" }]),
        ))
        .mount(&server)
        .await;
    let refused = session(&server, ACCOUNT_TOKEN, None).verify().await;
    assert_eq!(
        refused,
        Err(Invalid(
            "This is an account token: set account_id for the connection".into()
        ))
    );
}

#[tokio::test]
async fn a_legacy_token_refused_at_its_account_is_verified_as_a_users() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/accounts/{ACCOUNT}/tokens/verify")))
        .respond_with(invalid_token())
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user/tokens/verify"))
        .respond_with(active())
        .expect(1)
        .mount(&server)
        .await;
    let status = session(&server, LEGACY_TOKEN, Some(ACCOUNT))
        .verify()
        .await
        .unwrap();
    assert_eq!(status.owner, Owner::User);
}

#[tokio::test]
async fn a_legacy_token_refused_everywhere_says_to_set_the_account_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(invalid_token())
        .mount(&server)
        .await;
    let Err(Refused(message)) = session(&server, LEGACY_TOKEN, Some(ACCOUNT)).verify().await else {
        panic!("refused")
    };
    assert_eq!(
        message,
        "[1000] Invalid API Token. If this is an account-owned token, set the connection's account_id."
    );
    let Err(Refused(user)) = session(&server, USER_TOKEN, None).verify().await else {
        panic!("refused")
    };
    assert_eq!(user, "[1000] Invalid API Token");
}

#[tokio::test]
async fn a_token_that_is_not_active_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/tokens/verify"))
        .respond_with(ok(json!({ "id": "tok-1", "status": "expired" })))
        .mount(&server)
        .await;
    assert_eq!(
        session(&server, USER_TOKEN, None).verify().await,
        Err(Refused("The Cloudflare token is expired".into()))
    );
}

#[tokio::test]
async fn an_inactive_legacy_token_is_not_retried_as_a_users() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/accounts/{ACCOUNT}/tokens/verify")))
        .respond_with(ok(json!({ "id": "tok-1", "status": "disabled" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user/tokens/verify"))
        .respond_with(active())
        .expect(0)
        .mount(&server)
        .await;
    assert_eq!(
        session(&server, LEGACY_TOKEN, Some(ACCOUNT)).verify().await,
        Err(Refused("The Cloudflare token is disabled".into()))
    );
}

#[tokio::test]
async fn an_account_token_refused_its_accounts_is_told_to_set_the_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/accounts"))
        .respond_with(invalid_token())
        .mount(&server)
        .await;
    assert_eq!(
        session(&server, ACCOUNT_TOKEN, None).verify().await,
        Err(Refused(
            "[1000] Invalid API Token. If this is an account-owned token, set the connection's account_id."
                .into()
        ))
    );
}

#[tokio::test]
async fn no_error_or_log_ever_contains_the_token() {
    let (logs, _guard) = Logs::capture();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(invalid_token())
        .mount(&server)
        .await;
    let store = InMem::from(&[("skills/cloudflare/api_token", USER_TOKEN)]);
    let skill = CloudflareSkill::with_store(store, None, &server.uri());
    let verify = skill
        .tools()
        .into_iter()
        .find(|t| t.name() == "cloudflare.token_verify")
        .unwrap();
    let ran = verify.execute(json!({})).await.unwrap();
    let error = ran.error.unwrap_or_default();
    assert!(error.contains("Invalid API Token"), "{error}");
    let past_the_tag = &USER_TOKEN[..="cfut_".len()];
    let auth = format!("{:?}", session(&server, USER_TOKEN, None).auth);
    for text in [error, logs.text(), auth] {
        assert!(!text.contains(past_the_tag), "{text}");
        assert!(!text.contains(&USER_TOKEN["cfut_".len()..]), "{text}");
    }
}
