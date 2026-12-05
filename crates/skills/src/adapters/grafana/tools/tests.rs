use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use workforce_agent::runner::CURRENT_AGENT_ID;
use workforce_agent::tools::image_gen::GENERATED_IMAGES_KEY;

use super::*;
use crate::adapters::grafana::client::MAX_BODY_BYTES;
use crate::adapters::grafana::{GrafanaSkill, READ_TOOLS, WRITE_TOOLS};
use crate::adapters::test_support::{assert_read_write_partition, fresh_agent_id, InMem};

const TOKEN: &str = "glsa_not-a-real-token";
const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
const LOKI: &str = "/api/datasources/proxy/uid/loki-1/";
const PROM: &str = "/api/datasources/proxy/uid/prom-1/";
const TEMPO: &str = "/api/datasources/proxy/uid/tempo-1/";

fn tool(server: &MockServer, name: &str) -> Arc<dyn Tool> {
    let site = server.uri();
    GrafanaSkill::with_store(
        InMem::from(&[
            ("skills/grafana/api_token", TOKEN),
            ("skills/grafana/site_url", site.as_str()),
        ]),
        None,
    )
    .tools()
    .into_iter()
    .find(|t| t.name() == name)
    .unwrap()
}

fn datasource(id: i64, uid: &str, kind: &str, name: &str) -> (String, Value) {
    (
        name.to_string(),
        json!({ "id": id, "uid": uid, "type": kind, "name": name }),
    )
}

async fn grafana(listed: Vec<(String, Value)>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/frontend/settings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "buildInfo": { "version": "12.1.0" },
            "datasources": listed.into_iter().collect::<Map<_, _>>(),
        })))
        .mount(&server)
        .await;
    server
}

async fn stack() -> MockServer {
    grafana(vec![
        datasource(1, "loki-1", "loki", "Logs"),
        datasource(2, "prom-1", "prometheus", "Metrics"),
        datasource(3, "tempo-1", "tempo", "Traces"),
    ])
    .await
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

async fn seen(server: &MockServer, at: &str) -> Request {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .rfind(|r| r.url.path() == at)
        .unwrap()
}

fn params(request: &Request, key: &str) -> Vec<String> {
    request
        .url
        .query_pairs()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .collect()
}

fn fenced_data(result: &ToolResult) -> String {
    result.output["data"].as_str().unwrap().to_string()
}

#[test]
fn reads_and_the_one_write_partition_the_tools() {
    assert_read_write_partition(GrafanaSkill::tool_names(), READ_TOOLS, WRITE_TOOLS);
    assert!(OUTSIDE_READS.iter().all(|t| READ_TOOLS.contains(t)));
    assert!(!OUTSIDE_READS.contains(&"grafana.datasources_list"));
}

#[tokio::test]
async fn every_tool_takes_an_instance_and_only_the_api_is_held() {
    let server = stack().await;
    for name in GrafanaSkill::tool_names() {
        let tool = tool(&server, name);
        assert!(
            tool.input_schema()["properties"]["instance"].is_object(),
            "{name}"
        );
        let reach = tool.reach(&json!({}));
        assert_eq!(reach.is_none(), name == "grafana.api", "{name}");
        assert_eq!(
            tool.reads_outside_content(),
            OUTSIDE_READS.contains(&name),
            "{name}"
        );
    }
}

#[tokio::test]
async fn an_unknown_instance_lists_the_callers() {
    let server = stack().await;
    let ran = tool(&server, "grafana.datasources_list")
        .execute(json!({ "instance": "staging" }))
        .await
        .unwrap();
    assert!(!ran.success);
    assert!(ran.error.unwrap_or_default().contains("default"));
}

#[tokio::test]
async fn datasources_are_listed_without_the_builtins() {
    let server = grafana(vec![
        datasource(-1, "grafana", "datasource", "-- Grafana --"),
        datasource(1, "loki-1", "loki", "Logs"),
        datasource(2, "prom-1", "prometheus", "Metrics"),
    ])
    .await;
    let ran = tool(&server, "grafana.datasources_list")
        .execute(json!({}))
        .await
        .unwrap();
    assert_eq!(ran.output["grafana_version"], "12.1.0");
    assert_eq!(ran.output["datasources"].as_array().unwrap().len(), 2);
    let only = tool(&server, "grafana.datasources_list")
        .execute(json!({ "type": "loki" }))
        .await
        .unwrap();
    assert_eq!(only.output["datasources"][0]["uid"], "loki-1");
    let seen = seen(&server, "/api/frontend/settings").await;
    assert_eq!(
        seen.headers.get("authorization").unwrap(),
        &format!("Bearer {TOKEN}")
    );
}

#[tokio::test]
async fn logs_lead_to_their_trace() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param("query", "{service_name=\"checkout\"} |= \"error\""))
        .and(query_param("start", "1700000000000000000"))
        .and(query_param("end", "1700003600000000000"))
        .and(query_param("limit", "100"))
        .and(query_param("direction", "backward"))
        .respond_with(ok(json!({ "status": "success", "data": {
            "resultType": "streams",
            "result": [{ "stream": { "service_name": "checkout" }, "values": [
                ["1700000100000000000", format!("level=error msg=\"charge failed\" trace_id={TRACE}")]
            ]}],
            "stats": { "summary": { "totalBytesProcessed": 1024 } }
        }})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{TEMPO}api/traces/{TRACE}")))
        .respond_with(ok(json!({ "batches": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "checkout" } }] },
            "scopeSpans": [{ "spans": [{
                "spanId": "AAAAAAAAAAE=", "name": "POST /charge", "kind": "SPAN_KIND_SERVER",
                "startTimeUnixNano": "1700000100000000000", "endTimeUnixNano": "1700000100500000000",
                "status": { "code": "STATUS_CODE_ERROR", "message": "card declined" }
            }]}]
        }]})))
        .mount(&server)
        .await;
    let logs = tool(&server, "grafana.loki_query")
        .execute(json!({
            "query": "{service_name=\"checkout\"} |= \"error\"",
            "from": 1_700_000_000,
            "to": "2023-11-14T23:13:20Z",
        }))
        .await
        .unwrap();
    assert!(logs.success, "{:?}", logs.error);
    assert_eq!(logs.output["lines_returned"], 1);
    assert_eq!(logs.output["bytes_processed"], 1024);
    let data = fenced_data(&logs);
    assert!(
        data.contains(&format!("\"trace_id\":\"{TRACE}\"")),
        "{data}"
    );
    let trace = tool(&server, "grafana.tempo_trace_get")
        .execute(json!({ "trace_id": TRACE }))
        .await
        .unwrap();
    assert!(trace.success, "{:?}", trace.error);
    assert_eq!(trace.output["error_spans"], 1);
    assert_eq!(trace.output["duration_ms"], 500.0);
    assert!(fenced_data(&trace).contains("card declined"));
}

#[tokio::test]
async fn a_missing_trace_says_how_to_find_an_older_one() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{TEMPO}api/traces/{TRACE}")))
        .respond_with(ResponseTemplate::new(404).set_body_string("trace not found"))
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.tempo_trace_get")
        .execute(json!({ "trace_id": TRACE, "from": "now-7d" }))
        .await
        .unwrap();
    assert!(!ran.success);
    assert!(ran.error.unwrap_or_default().contains("give from and to"));
    let request = seen(&server, &format!("{TEMPO}api/traces/{TRACE}")).await;
    assert_eq!(params(&request, "start").len(), 1);
}

#[tokio::test]
async fn several_lokis_without_a_default_must_be_named() {
    let server = grafana(vec![
        datasource(1, "loki-1", "loki", "Logs"),
        datasource(2, "loki-2", "loki", "Audit"),
    ])
    .await;
    Mock::given(method("GET"))
        .and(path(
            "/api/datasources/proxy/uid/loki-2/loki/api/v1/query_range",
        ))
        .respond_with(ok(
            json!({ "data": { "resultType": "streams", "result": [] } }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let loki = tool(&server, "grafana.loki_query");
    let unnamed = loki
        .execute(json!({ "query": "{app=\"api\"}" }))
        .await
        .unwrap();
    assert!(!unnamed.success);
    assert!(unnamed.error.unwrap_or_default().contains("Audit (loki-2)"));
    let named = loki
        .execute(json!({ "query": "{app=\"api\"}", "datasource": "audit" }))
        .await
        .unwrap();
    assert!(named.success);
}

#[tokio::test]
async fn a_metric_log_query_and_a_promql_range_answer_series() {
    let server = stack().await;
    let matrix = json!({ "status": "success", "data": { "resultType": "matrix", "result": [
        { "metric": { "code": "500" }, "values": [[1_700_000_000, "4"], [1_700_000_014, "6"]] }
    ]}});
    Mock::given(method("GET"))
        .and(path(format!("{PROM}api/v1/query_range")))
        .and(query_param("step", "14"))
        .and(query_param("start", "1700000000"))
        .and(query_param("end", "1700003600"))
        .respond_with(ok(matrix.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query")))
        .respond_with(ok(matrix))
        .mount(&server)
        .await;
    let prom = tool(&server, "grafana.prometheus_query")
        .execute(json!({ "query": "sum by (code) (rate(http_requests_total[5m]))", "from": 1_700_000_000, "to": 1_700_003_600 }))
        .await
        .unwrap();
    assert!(prom.success, "{:?}", prom.error);
    assert_eq!(prom.output["step_seconds"], 14);
    assert_eq!(prom.output["series_total"], 1);
    assert!(fenced_data(&prom).contains("\"max\":6.0"));
    let logql = tool(&server, "grafana.loki_query")
        .execute(json!({ "query": "sum(count_over_time({app=\"api\"}[5m]))", "instant": true }))
        .await
        .unwrap();
    assert!(logql.success, "{:?}", logql.error);
    assert_eq!(logql.output["result_type"], "matrix");
}

#[tokio::test]
async fn too_fine_a_step_is_refused_before_any_query() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROM}api/v1/query_range")))
        .respond_with(ok(json!({})))
        .expect(0)
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.prometheus_query")
        .execute(json!({ "query": "up", "from": "now-30d", "step": "1s" }))
        .await
        .unwrap();
    assert!(!ran.success);
    assert!(ran.error.unwrap_or_default().contains("at least"));
}

#[tokio::test]
async fn series_and_labels_pass_their_selectors() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROM}api/v1/series")))
        .respond_with(ok(json!({ "status": "success", "data": [
            { "__name__": "up", "job": "api" }, { "__name__": "up", "job": "web" }
        ]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{PROM}api/v1/label/job/values")))
        .respond_with(ok(
            json!({ "status": "success", "data": ["web", "api", "api"] }),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/labels")))
        .respond_with(ok(
            json!({ "status": "success", "data": ["app", "namespace"] }),
        ))
        .mount(&server)
        .await;
    let series = tool(&server, "grafana.prometheus_series_list")
        .execute(json!({ "match": ["up{job=\"api\"}", "up{job=\"web\"}"], "limit": 1 }))
        .await
        .unwrap();
    assert_eq!(
        (
            series.output["returned"].as_u64(),
            series.output["more"].as_bool()
        ),
        (Some(1), Some(true))
    );
    let request = seen(&server, &format!("{PROM}api/v1/series")).await;
    assert_eq!(
        params(&request, "match[]"),
        ["up{job=\"api\"}", "up{job=\"web\"}"]
    );
    assert_eq!(params(&request, "limit"), ["2"]);
    let values = tool(&server, "grafana.prometheus_labels_list")
        .execute(json!({ "label": "job", "match": ["up", "down"] }))
        .await
        .unwrap();
    assert_eq!(
        (
            values.output["returned"].as_u64(),
            values.output["more"].as_bool()
        ),
        (Some(2), Some(false))
    );
    assert!(fenced_data(&values).contains("[\"api\",\"web\"]"));
    let request = seen(&server, &format!("{PROM}api/v1/label/job/values")).await;
    assert_eq!(params(&request, "match[]"), ["up", "down"]);
    assert_eq!(params(&request, "limit"), ["1001"]);
    let too_many = tool(&server, "grafana.prometheus_series_list")
        .execute(
            json!({ "match": (0..21).map(|i| format!("up{{n=\"{i}\"}}")).collect::<Vec<_>>() }),
        )
        .await
        .unwrap();
    assert!(!too_many.success);
    let names = tool(&server, "grafana.loki_labels_list")
        .execute(json!({ "query": "{namespace=\"prod\"}" }))
        .await
        .unwrap();
    assert_eq!(names.output["label"], Value::Null);
    let request = seen(&server, &format!("{LOKI}loki/api/v1/labels")).await;
    assert_eq!(params(&request, "query"), ["{namespace=\"prod\"}"]);
    assert!(params(&request, "limit").is_empty());
    let refused = tool(&server, "grafana.prometheus_series_list")
        .execute(json!({}))
        .await
        .unwrap();
    assert!(!refused.success);
    let bad_label = tool(&server, "grafana.loki_labels_list")
        .execute(json!({ "label": "../x" }))
        .await
        .unwrap();
    assert!(!bad_label.success);
}

#[tokio::test]
async fn a_tempo_search_sends_traceql_and_its_caps() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{TEMPO}api/search")))
        .and(query_param("q", "{status=error}"))
        .and(query_param("limit", "100"))
        .and(query_param("spss", "3"))
        .respond_with(ok(json!({ "traces": [{ "traceID": TRACE, "rootServiceName": "checkout", "durationMs": 40 }] })))
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.tempo_search")
        .execute(json!({ "query": "{status=error}", "limit": 5000 }))
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    assert_eq!(ran.output["traces_returned"], 1);
}

#[tokio::test]
async fn alert_rules_are_filtered_and_paged() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path("/api/prometheus/grafana/api/v1/rules"))
        .respond_with(ok(json!({ "status": "success", "data": {
            "groups": [{ "name": "payments", "file": "Payments", "folderUid": "f1", "rules": [
                { "uid": "r1", "name": "Errors", "state": "firing", "health": "ok", "alerts": [] }
            ]}],
            "groupNextToken": "next-1"
        }})))
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.alert_rules_list")
        .execute(json!({ "state": ["firing", "pending"], "health": "ok", "rule_name": "Err", "page_token": "t0" }))
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    assert_eq!(ran.output["next_page_token"], "next-1");
    let request = seen(&server, "/api/prometheus/grafana/api/v1/rules").await;
    assert_eq!(params(&request, "state"), ["firing", "pending"]);
    assert_eq!(params(&request, "search.rule_name"), ["Err"]);
    assert_eq!(params(&request, "group_next_token"), ["t0"]);
    assert_eq!(params(&request, "limit_alerts"), ["5"]);
    let bad = tool(&server, "grafana.alert_rules_list")
        .execute(json!({ "state": "burning" }))
        .await
        .unwrap();
    assert!(!bad.success);
}

#[tokio::test]
async fn firing_alerts_and_broken_rules_are_findings() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path("/api/alertmanager/grafana/api/v2/alerts"))
        .and(query_param("active", "true"))
        .and(query_param("silenced", "false"))
        .and(query_param("inhibited", "false"))
        .and(query_param("filter", "severity=\"critical\""))
        .respond_with(ok(json!([{
            "fingerprint": "fp1", "startsAt": "2026-12-01T10:00:00Z",
            "labels": { "alertname": "HighErrorRate", "severity": "critical" }, "annotations": {}
        }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/prometheus/grafana/api/v1/rules"))
        .and(query_param("health", "error"))
        .respond_with(ok(json!({ "data": {
            "groups": [{ "name": "g", "file": "Ops", "rules": [
                { "uid": "bad", "name": "Disk", "health": "error", "lastError": "datasource not found" }
            ]}],
            "groupNextToken": "same"
        }})))
        .expect(2)
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.alerts_list")
        .execute(json!({ "filter": "severity=\"critical\"" }))
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    let ids: Vec<&str> = ran.output["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["alert:fp1", "rule-error:bad"]);
}

#[tokio::test]
async fn log_patterns_sample_the_newest_error_lines() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param(
            "query",
            "{namespace=\"prod\"} |~ \"(?i)(error|exception|panic|fatal|critical)\"",
        ))
        .and(query_param("limit", "2000"))
        .respond_with(ok(json!({ "data": { "resultType": "streams", "result": [
            { "stream": { "service_name": "api" }, "values": [
                ["1700000100000000000", "error: timeout after 30 s"],
                ["1700000000000000000", "error: timeout after 12 s"]
            ]}
        ]}})))
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.log_patterns")
        .execute(json!({ "selector": "{namespace=\"prod\"}" }))
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    assert_eq!(ran.output["sampled_all"], true);
    assert_eq!(
        ran.output["findings"][0]["pattern"],
        "error: timeout after <n> s"
    );
    assert_eq!(ran.output["findings"][0]["count"], 2);
    let missing = tool(&server, "grafana.log_patterns")
        .execute(json!({}))
        .await
        .unwrap();
    assert!(!missing.success);
}

fn too_large() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string("x".repeat(MAX_BODY_BYTES + 1))
}

#[tokio::test]
async fn a_sample_too_large_for_one_answer_is_halved_until_it_fits() {
    let server = stack().await;
    for limit in ["2000", "1000"] {
        Mock::given(method("GET"))
            .and(path(format!("{LOKI}loki/api/v1/query_range")))
            .and(query_param("limit", limit))
            .respond_with(too_large())
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param("limit", "500"))
        .respond_with(ok(json!({ "data": { "resultType": "streams", "result": [
            { "stream": { "service_name": "api" }, "values": [["1700000100000000000", "error: boom"]] }
        ]}})))
        .expect(1)
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.log_patterns")
        .execute(json!({ "selector": "{namespace=\"prod\"}" }))
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    assert_eq!(ran.output["sample_limit"], 500);
    assert_eq!(ran.output["sampled_all"], true);
}

#[tokio::test]
async fn a_query_too_large_for_one_answer_asks_for_fewer_lines() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param("limit", "1000"))
        .respond_with(too_large())
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param("limit", "500"))
        .and(query_param("direction", "forward"))
        .respond_with(ok(json!({ "data": { "resultType": "streams", "result": [
            { "stream": { "service_name": "api" }, "values": [
                ["1700000200000000000", "error: two"],
                ["1700000100000000000", "error: one"]
            ] }
        ]}})))
        .expect(1)
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.loki_query")
        .execute(json!({ "query": "{app=\"api\"}", "limit": 1000, "direction": "forward" }))
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    assert_eq!(ran.output["lines_returned"], 2);
    assert_eq!(ran.output["limit_reached"], false);
}

#[tokio::test]
async fn an_export_page_too_large_is_halved_and_later_pages_keep_the_smaller_size() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param("limit", "5000"))
        .respond_with(too_large())
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param("limit", "2500"))
        .and(query_param("end", "1700003600000000000"))
        .respond_with(ok(json!({ "data": { "resultType": "streams", "result": [
            { "stream": { "service_name": "api" }, "values": (0..2500)
                .map(|i| json!([(1_700_003_000_000_000_000_i64 - i).to_string(), format!("line {i}")]))
                .collect::<Vec<_>>() }
        ]}})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param("limit", "2500"))
        .and(query_param("end", "1700002999999997502"))
        .respond_with(ok(json!({ "data": { "resultType": "streams", "result": [
            { "stream": { "service_name": "api" }, "values": [["1700000000000000000", "oldest"]] }
        ]}})))
        .expect(1)
        .mount(&server)
        .await;
    let ran = CURRENT_AGENT_ID
        .scope(
            fresh_agent_id("grafana-export-halved"),
            tool(&server, "grafana.loki_export").execute(json!({
                "query": "{service_name=\"api\"}",
                "from": 1_700_000_000,
                "to": 1_700_003_600,
            })),
        )
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    assert_eq!(ran.output["rows"], 2501);
}

#[tokio::test]
async fn dashboards_and_annotations_are_found() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .and(query_param("type", "dash-db"))
        .respond_with(ok(json!([{ "uid": "abc", "title": "Checkout", "folderTitle": "Payments", "url": "/d/abc" }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/dashboards/uid/abc"))
        .respond_with(ok(
            json!({ "dashboard": { "uid": "abc", "title": "Checkout", "panels": [] }, "meta": {} }),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/annotations"))
        .and(query_param("from", "1700000000000"))
        .and(query_param("to", "1700086400000"))
        .respond_with(ok(json!([{ "id": 9, "time": 1_700_000_500_000_i64, "text": "deploy v42", "tags": ["deploy"] }])))
        .mount(&server)
        .await;
    let search = tool(&server, "grafana.dashboards_search")
        .execute(json!({ "query": "check", "tag": ["prod", "payments"] }))
        .await
        .unwrap();
    assert_eq!(search.output["returned"], 1);
    let request = seen(&server, "/api/search").await;
    assert_eq!(params(&request, "tag"), ["prod", "payments"]);
    let dashboard = tool(&server, "grafana.dashboard_get")
        .execute(json!({ "uid": "abc" }))
        .await
        .unwrap();
    assert!(fenced_data(&dashboard).contains("Checkout"));
    let annotations = tool(&server, "grafana.annotations_list")
        .execute(json!({ "to": 1_700_086_400 }))
        .await
        .unwrap();
    assert!(fenced_data(&annotations).contains("deploy v42"));
}

#[test]
fn the_api_takes_only_paths_under_api() {
    let call = ApiCall::read(
        &json!({ "method": "get", "path": "/api/health", "query": { "a": 1, "b": [true, "x"] } }),
    )
    .unwrap();
    assert_eq!(call.method, Method::GET);
    assert_eq!(
        call.query,
        [
            ("a".into(), "1".into()),
            ("b".into(), "true".into()),
            ("b".into(), "x".into())
        ]
    );
    for path in [
        "https://example.com/api/health",
        "//example.com/api",
        "/api/../admin",
        "/api/x?y=1",
        "/api/x#y",
        "/public/x",
        "/api/a b",
        "/api/%2e%2e/%2e%2e/x",
        "/api/%2E%2e/admin",
        "/api/.%2e/admin",
        "/api/x%2f..%2fadmin",
    ] {
        assert!(
            ApiCall::read(&json!({ "method": "GET", "path": path })).is_err(),
            "{path}"
        );
    }
    assert!(ApiCall::read(&json!({ "path": "/api/health" })).is_err());
    assert!(ApiCall::read(&json!({ "method": "TRACE", "path": "/api/health" })).is_err());
    assert!(
        ApiCall::read(&json!({ "method": "GET", "path": "/api/x", "query": { "a": {} } })).is_err()
    );
}

#[tokio::test]
async fn the_api_sends_the_call_and_fences_the_answer() {
    let server = stack().await;
    Mock::given(method("POST"))
        .and(path("/api/annotations"))
        .and(header("content-type", "application/json"))
        .respond_with(ok(json!({ "id": 7, "message": "Annotation added" })))
        .expect(1)
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.api")
        .execute(
            json!({ "method": "POST", "path": "/api/annotations", "body": { "text": "deploy" } }),
        )
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    assert_eq!(ran.output["method"], "POST");
    assert!(fenced_data(&ran).contains("Annotation added"));
}

#[tokio::test]
async fn an_export_delivers_every_line_as_a_spreadsheet() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{LOKI}loki/api/v1/query_range")))
        .and(query_param("end", "1700003600000000000"))
        .respond_with(ok(json!({ "data": { "resultType": "streams", "result": [
            { "stream": { "service_name": "api" }, "values": [["1700000200000000000", "b"], ["1700000100000000000", "a"]] }
        ]}})))
        .expect(1)
        .mount(&server)
        .await;
    let agent = fresh_agent_id("grafana-export");
    let ran = CURRENT_AGENT_ID
        .scope(
            agent,
            tool(&server, "grafana.loki_export").execute(json!({
                "query": "{service_name=\"api\"}",
                "from": 1_700_000_000,
                "to": 1_700_003_600,
            })),
        )
        .await
        .unwrap();
    assert!(ran.success, "{:?}", ran.error);
    assert_eq!(
        ran.output[GENERATED_IMAGES_KEY][0]["filename"]
            .as_str()
            .map(|f| f.contains("grafana-logs")),
        Some(true)
    );
    assert_eq!(ran.output["rows"], 2);
    let without_from = tool(&server, "grafana.loki_export")
        .execute(json!({ "query": "{app=\"api\"}" }))
        .await
        .unwrap();
    assert!(!without_from.success);
}

#[tokio::test]
async fn a_rate_limit_is_said_with_its_wait() {
    let server = stack().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROM}api/v1/query")))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "12")
                .set_body_string("too many"),
        )
        .mount(&server)
        .await;
    let ran = tool(&server, "grafana.prometheus_query")
        .execute(json!({ "query": "up", "instant": true }))
        .await
        .unwrap();
    assert!(!ran.success);
    assert_eq!(ran.rate_limited.unwrap().retry_after_secs, Some(12));
}
