use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::adapters::access::{ACCESS_ID_HEADER, ACCESS_SECRET_HEADER};
use crate::adapters::test_support::{InMem, LayeredInMem};

const TOKEN: &str = "glsa_not-a-real-token";
const ACCESS_ID: &str = "test-client-id.access";
const ACCESS_SECRET: &str = "not-a-real-access-secret";

fn session(server: &MockServer) -> Session {
    Session::new(http().unwrap(), &server.uri(), TOKEN, AccessPair::Unset).unwrap()
}

fn settings() -> Value {
    json!({
        "defaultDatasource": "Prom A",
        "buildInfo": { "version": "12.1.0" },
        "datasources": {
            "-- Grafana --": { "id": -1, "uid": "grafana", "type": "datasource", "name": "-- Grafana --" },
            "Logs": { "id": 1, "uid": "loki-1", "type": "loki", "name": "Logs" },
            "Prom A": { "id": 2, "uid": "prom-a", "type": "prometheus", "name": "Prom A" },
            "Prom B": { "id": 3, "uid": "prom-b", "type": "prometheus", "name": "Prom B" },
            "Traces": { "id": 4, "uid": "tempo-1", "type": "tempo", "name": "Traces" },
            "Tempo old": { "id": 5, "uid": "tempo-2", "type": "tempo", "name": "Tempo old" }
        }
    })
}

#[test]
fn a_site_is_an_http_origin_with_an_optional_path() {
    assert_eq!(
        site_address(" https://grafana.example.com/ ").unwrap(),
        "https://grafana.example.com"
    );
    assert_eq!(
        site_address("http://example.com:3000/grafana/").unwrap(),
        "http://example.com:3000/grafana"
    );
    for bad in [
        "grafana.example.com",
        "ftp://example.com",
        "https://user:pw@example.com",
        "https://example.com/?orgId=1",
        "https://example.com/#x",
        "",
    ] {
        assert!(site_address(bad).is_err(), "{bad}");
    }
}

#[test]
fn identifiers_are_checked_before_a_path_holds_them() {
    assert_eq!(
        checked_uid(" P8E80F9AEF21F6940 ").unwrap(),
        "P8E80F9AEF21F6940"
    );
    for bad in ["", "a/b", "../x", &"a".repeat(41)] {
        assert!(checked_uid(bad).is_err(), "{bad}");
    }
    assert_eq!(checked_label(" service_name ").unwrap(), "service_name");
    for bad in ["1x", "a-b", "", "a b", "service.name"] {
        assert!(checked_label(bad).is_err(), "{bad}");
    }
    assert_eq!(checked_trace_id("ABC").unwrap(), format!("{:0>32}", "abc"));
    for bad in ["xyz", "", &"a".repeat(33)] {
        assert!(checked_trace_id(bad).is_err(), "{bad}");
    }
    assert!(checked_query(" ").is_err());
    assert!(checked_query(&"x".repeat(MAX_QUERY_CHARS + 1)).is_err());
}

#[test]
fn datasources_from_settings_drop_the_builtins() {
    let listed = Datasources::from_settings(&settings());
    assert_eq!(listed.version.as_deref(), Some("12.1.0"));
    assert_eq!(listed.all.len(), 5);
    assert!(listed.all.iter().all(|ds| ds.uid != "grafana"));
    assert!(
        listed
            .all
            .iter()
            .find(|ds| ds.uid == "prom-a")
            .unwrap()
            .is_default
    );
}

#[test]
fn a_datasource_is_picked_by_uid_name_the_only_one_or_the_default() {
    let listed = Datasources::from_settings(&settings());
    assert_eq!(listed.pick(None, Kind::Loki).unwrap().uid, "loki-1");
    assert_eq!(listed.pick(None, Kind::Prometheus).unwrap().uid, "prom-a");
    assert_eq!(
        listed.pick(Some("prom b"), Kind::Prometheus).unwrap().uid,
        "prom-b"
    );
    assert_eq!(
        listed.pick(Some("tempo-2"), Kind::Tempo).unwrap().uid,
        "tempo-2"
    );
    let several = listed.pick(None, Kind::Tempo).unwrap_err();
    assert!(
        matches!(&several, Invalid(m) if m.contains("Traces (tempo-1)")),
        "{several}"
    );
    assert!(
        matches!(listed.pick(Some("Logs"), Kind::Tempo), Err(Invalid(m)) if m.contains("a loki datasource"))
    );
    assert!(matches!(
        listed.pick(Some("nope"), Kind::Loki),
        Err(NotFound(_))
    ));
    let none = Datasources::default();
    assert!(
        matches!(none.pick(None, Kind::Loki), Err(NotFound(m)) if m.contains("No Loki datasource"))
    );
}

fn answer(status: u16, body: &str, html: bool) -> Result<Body, GrafanaError> {
    answer_from(status, body, html, Front::Other)
}

fn answer_from(status: u16, body: &str, html: bool, front: Front) -> Result<Body, GrafanaError> {
    outcome(
        Answer {
            status,
            retry_after: Some(7),
            html,
            front,
            body: body.as_bytes(),
        },
        "https://grafana.example.com",
        "datasources:query",
    )
}

#[test]
fn statuses_map_to_what_a_caller_can_do() {
    assert_eq!(
        answer(200, r#"{"a":1}"#, false).unwrap(),
        Body::Json(json!({ "a": 1 }))
    );
    assert_eq!(answer(204, "", false).unwrap(), Body::Empty);
    assert_eq!(answer(200, "ok", false).unwrap(), Body::Text("ok".into()));
    assert_eq!(
        answer(
            400,
            r#"{"status":"error","errorType":"bad_data","error":"parse error at char 5"}"#,
            false
        ),
        Err(Invalid("parse error at char 5".into()))
    );
    assert_eq!(
        answer(400, "parse error : syntax error", false),
        Err(Invalid("parse error : syntax error".into()))
    );
    assert_eq!(
        answer(422, r#"{"message":"bad dashboard"}"#, false),
        Err(Invalid("bad dashboard".into()))
    );
    assert!(
        matches!(answer(401, r#"{"message":"invalid API key"}"#, false), Err(Refused(m)) if m.contains("rejected the token"))
    );
    assert!(
        matches!(answer(403, r#"{"message":"forbidden"}"#, false), Err(Refused(m)) if m.ends_with("needs datasources:query"))
    );
    assert!(
        matches!(answer(404, "", false), Err(NotFound(m)) if m == "Not found: no reason given")
    );
    assert_eq!(
        answer(429, "slow down", false),
        Err(RateLimited {
            message: "Grafana rate limit: slow down".into(),
            retry_after: Some(7)
        })
    );
    assert!(
        matches!(answer(502, "bad gateway", false), Err(Failed(m)) if m.contains("didn't answer (502)"))
    );
    assert!(matches!(answer(500, &"e".repeat(5000), false), Err(Failed(m)) if m.len() < 1100));
}

#[test]
fn a_page_in_grafanas_stead_names_what_answered() {
    for (status, html) in [(200, true), (302, false), (403, true)] {
        for (front, says) in [
            (Front::Access, "Cloudflare Access's sign-in"),
            (Front::Cloudflare, "Cloudflare in front of Grafana"),
            (Front::Other, "A proxy in front of Grafana"),
        ] {
            let refused = answer_from(status, "<!DOCTYPE html><html>", html, front).unwrap_err();
            assert!(
                matches!(&refused, Refused(m) if m.contains(says) && m.contains(&format!("({status})"))),
                "{status} {front:?}: {refused}"
            );
        }
    }
    assert!(answer(200, "  <html><body>login</body></html>", false).is_err());
    assert!(
        matches!(answer(403, r#"{"message":"forbidden"}"#, false), Err(Refused(m)) if m.contains("needs"))
    );
}

#[test]
fn only_an_access_mark_is_the_access_sign_in() {
    let headers = |pairs: &[(&'static str, &str)]| {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    reqwest::header::HeaderName::from_static(k),
                    HeaderValue::from_str(v).unwrap(),
                )
            })
            .collect::<HeaderMap>()
    };
    assert_eq!(
        Front::of(
            &headers(&[(
                "location",
                "https://acme.cloudflareaccess.com/cdn-cgi/access/login/x"
            )]),
            b""
        ),
        Front::Access
    );
    assert_eq!(
        Front::of(
            &headers(&[("cf-ray", "8a1b")]),
            b"<html><form action=\"/cdn-cgi/access/authorized\">"
        ),
        Front::Access
    );
    assert_eq!(
        Front::of(
            &headers(&[("cf-ray", "8a1b")]),
            b"<html>Sorry, you have been blocked"
        ),
        Front::Cloudflare
    );
    assert_eq!(
        Front::of(&headers(&[("server", "Cloudflare")]), b""),
        Front::Cloudflare
    );
    assert_eq!(
        Front::of(&headers(&[("server", "nginx")]), b"<html>403 Forbidden"),
        Front::Other
    );
}

#[tokio::test]
async fn a_path_that_resolves_outside_api_is_refused_before_it_is_sent() {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(0)
        .mount(&server)
        .await;
    let session = session(&server);
    for path in [
        "/api/%2e%2e/%2e%2e/x",
        "/api/%2E%2e/admin",
        "/api/.%2e/admin",
        "/api/%2e./admin",
        "/api/../admin",
    ] {
        let refused = session
            .call(Method::GET, path, &[] as &[(String, String)], None)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, Invalid(m) if m.contains("outside Grafana's /api/")),
            "{path}: {refused}"
        );
    }
    let below = Session::new(
        http().unwrap(),
        &format!("{}/grafana", server.uri()),
        TOKEN,
        AccessPair::Unset,
    )
    .unwrap();
    assert!(below
        .target("/api/%2e%2e/x", &[] as &[(&str, &str)])
        .is_err());
    assert_eq!(
        below.target("/api/health", &[("a", "1")]).unwrap().as_str(),
        format!("{}/grafana/api/health?a=1", server.uri())
    );
}

#[test]
fn a_request_longer_than_a_proxy_takes_is_refused() {
    let session = Session::new(
        http().unwrap(),
        "https://grafana.example.com",
        TOKEN,
        AccessPair::Unset,
    )
    .unwrap();
    assert!(session
        .target("/api/search", &[("query", "x".repeat(4_000))])
        .is_ok());
    let refused = session
        .target("/api/search", &[("query", "\u{e9}".repeat(4_000))])
        .unwrap_err();
    assert!(
        matches!(&refused, Invalid(m) if m.contains("once encoded")),
        "{refused}"
    );
}

#[tokio::test]
async fn an_answer_past_the_cap_fails() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/big"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(MAX_BODY_BYTES + 1)))
        .mount(&server)
        .await;
    let error = session(&server)
        .get("/api/big", &[], "signed in")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("larger than 8 MiB"), "{error}");
}

#[tokio::test]
async fn a_redirect_to_another_origin_is_not_followed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/org"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", "https://example.cloudflareaccess.com/login"),
        )
        .mount(&server)
        .await;
    let error = session(&server)
        .get("/api/org", &[], "orgs:read")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Refused(m) if m.contains("Cloudflare Access")),
        "{error}"
    );
}

#[tokio::test]
async fn no_redirect_is_followed_even_on_grafanas_own_origin() {
    let server = MockServer::start().await;
    for (asked, to) in [
        ("/grafana/api/org", "/other-app/api/org"),
        ("/api/org", "/login"),
    ] {
        Mock::given(method("GET"))
            .and(path(asked))
            .respond_with(ResponseTemplate::new(302).insert_header("location", to))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(to))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "name": "Elsewhere" })))
            .expect(0)
            .mount(&server)
            .await;
    }
    let below = Session::new(
        http().unwrap(),
        &format!("{}/grafana", server.uri()),
        TOKEN,
        AccessPair::Unset,
    )
    .unwrap();
    for session in [below, session(&server)] {
        let error = session.get("/api/org", &[], "orgs:read").await.unwrap_err();
        assert!(
            matches!(&error, Refused(m) if m.contains("A proxy in front of Grafana") && m.contains("302")),
            "{error}"
        );
    }
}

#[tokio::test]
async fn proxied_calls_go_to_the_datasource_by_uid_with_the_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/datasources/proxy/uid/loki-1/loki/api/v1/labels"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(header("accept", "application/json"))
        .and(query_param("start", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "status": "success", "data": ["app"] })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let body = session(&server)
        .proxy(
            "loki-1",
            "loki/api/v1/labels",
            &[("start", "1".to_string())],
        )
        .await
        .unwrap();
    assert_eq!(body["data"][0], "app");
    assert!(session(&server).proxy("../admin", "x", &[]).await.is_err());
}

#[tokio::test]
async fn the_datasource_list_is_cached_per_site_and_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/frontend/settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(settings()))
        .expect(1)
        .mount(&server)
        .await;
    let connection = Connection::fixed(GrafanaInstanceConfig {
        api_token: Secret::from(TOKEN.to_string()),
        site_url: server.uri(),
        access_client_id: None,
        access_client_secret: None,
    })
    .unwrap();
    for _ in 0..3 {
        let uid = connection
            .session()
            .unwrap()
            .datasource(None, Kind::Loki)
            .await
            .unwrap();
        assert_eq!(uid, "loki-1");
    }
}

async fn headers_seen(server: &MockServer, connection: &Connection) -> HeaderMap {
    Mock::given(method("GET"))
        .and(path("/api/org"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "name": "Main Org." })))
        .mount(server)
        .await;
    connection
        .session()
        .unwrap()
        .get("/api/org", &[], "orgs:read")
        .await
        .unwrap();
    let requests: Vec<Request> = server.received_requests().await.unwrap();
    requests.last().unwrap().headers.clone()
}

#[tokio::test]
async fn a_fixed_and_a_vault_instance_send_the_same_headers() {
    let server = MockServer::start().await;
    let fixed = Connection::fixed(GrafanaInstanceConfig {
        api_token: Secret::from(TOKEN.to_string()),
        site_url: server.uri(),
        access_client_id: Some(ACCESS_ID.into()),
        access_client_secret: Some(Secret::from(ACCESS_SECRET.to_string())),
    })
    .unwrap();
    let site = server.uri();
    let store = InMem::from(&[
        ("skills/grafana/instances/prod/api_token", TOKEN),
        ("skills/grafana/instances/prod/site_url", site.as_str()),
        ("skills/grafana/instances/prod/access_client_id", ACCESS_ID),
        (
            "skills/grafana/instances/prod/access_client_secret",
            ACCESS_SECRET,
        ),
    ]);
    let vault = Connection::vault(store, "prod").unwrap();
    for connection in [&fixed, &vault] {
        let headers = headers_seen(&server, connection).await;
        assert_eq!(
            headers.get("authorization").unwrap(),
            &format!("Bearer {TOKEN}")
        );
        assert_eq!(headers.get(ACCESS_ID_HEADER).unwrap(), ACCESS_ID);
        assert_eq!(headers.get(ACCESS_SECRET_HEADER).unwrap(), ACCESS_SECRET);
    }
}

#[test]
fn a_vault_instance_needs_its_token_and_site() {
    let no_token = Connection::vault(InMem::from(&[]), "prod").unwrap();
    assert!(
        matches!(no_token.session(), Err(Invalid(m)) if m.contains("skills/grafana/instances/prod/api_token"))
    );
    let no_site = Connection::vault(
        InMem::from(&[("skills/grafana/api_token", TOKEN)]),
        "default",
    )
    .unwrap();
    assert!(matches!(no_site.session(), Err(Invalid(m)) if m.contains("site_url")));
    let flat = Connection::vault(
        InMem::from(&[
            ("skills/grafana/api_token", TOKEN),
            ("skills/grafana/site_url", "https://grafana.example.com/"),
        ]),
        "default",
    )
    .unwrap();
    assert_eq!(
        flat.session().unwrap().site(),
        "https://grafana.example.com"
    );
}

#[test]
fn half_an_access_pair_or_an_unpaired_one_is_refused() {
    let half = Connection::vault(
        InMem::from(&[
            ("skills/grafana/api_token", TOKEN),
            ("skills/grafana/site_url", "https://grafana.example.com"),
            ("skills/grafana/access_client_id", ACCESS_ID),
        ]),
        "default",
    )
    .unwrap();
    assert!(
        matches!(half.session(), Err(Invalid(m)) if m.contains("Set access_client_secret too"))
    );
    let unpaired = Connection::vault(
        LayeredInMem::new(
            &[
                ("skills/grafana/api_token", TOKEN),
                ("skills/grafana/site_url", "https://shared.example.com"),
                ("skills/grafana/access_client_id", ACCESS_ID),
                ("skills/grafana/access_client_secret", ACCESS_SECRET),
            ],
            &[
                ("skills/grafana/instances/mine/api_token", TOKEN),
                (
                    "skills/grafana/instances/mine/site_url",
                    "https://mine.example.com",
                ),
            ],
        ),
        "mine",
    )
    .unwrap();
    assert!(
        matches!(unpaired.session(), Err(Invalid(m)) if m.contains("isn't kept with this instance's site_url"))
    );
}
