# Grafana (logs, metrics, traces, alerts)

Reads Loki, Prometheus and Tempo through Grafana's datasource proxy with one service-account token, plus Grafana's alerts, dashboards and annotations. Every tool only reads, except `grafana.api`: a GET reads, any other method changes Grafana and waits for approval once the turn has read outside content.

## Setup
A Grafana service account with the Viewer role is enough for every read; its token starts `glsa_`. A folder or datasource the account can't see is simply missing from answers. Behind Cloudflare Access, a service token (`access_client_id`, `access_client_secret`) is sent with every call. Several Grafanas: pass `instance`.

## Flow: what went wrong, and where
1. `grafana.datasources_list`: the Loki, Prometheus and Tempo datasources. With one of a kind, tools use it; with several, pass `datasource`.
2. Labels first: `grafana.loki_labels_list` (then with `label` for its values) tells which labels select a service, e.g. `service_name`, `app`, `namespace`.
3. Errors: `grafana.loki_query {query: "{service_name=\"checkout\"} |~ \"(?i)error\""}`. Counts: `sum by (service_name) (count_over_time({namespace="prod"} |~ "(?i)error" [5m]))`.
4. A line's `trace_id` → `grafana.tempo_trace_get`: the spans, errors first, with services, durations and exceptions. No trace id: `grafana.tempo_search {query: "{resource.service.name=\"checkout\" && status=error}"}`.
5. Metrics around it: `grafana.prometheus_query`, e.g. `sum by (code) (rate(http_requests_total{job="checkout"}[5m]))`. Metric names: `grafana.prometheus_labels_list {label: "__name__"}`.
6. Alerts: `grafana.alert_rules_list {state: "firing"}`, and `{health: "error"}` for rules that can't run. Deploys and incidents: `grafana.annotations_list`.
7. A team's own queries: `grafana.dashboards_search`, then `grafana.dashboard_get`.

## Queries
- LogQL: a stream selector `{app="api", namespace="prod"}` then filters `|= "text"`, `!= "text"`, `|~ "regex"`, parsers `| json`, `| logfmt`, then `| level="error"`. Metrics: `count_over_time(...[5m])`, `rate(...[5m])`, `sum by (label) (...)`, `topk(10, ...)`.
- PromQL: `rate(counter[5m])` for counters, `histogram_quantile(0.99, sum by (le) (rate(x_bucket[5m])))` for latency, `up == 0` for what is down.
- TraceQL: `{resource.service.name="api" && span.http.response.status_code >= 500}`, `{status=error}`, `{duration > 2s}`.
- Times: `from` and `to` take epoch seconds, RFC 3339, or `now-15m`, `now-2h`, `now-1d`.

## Limits
- At most 10 datasource queries in 10 s per instance; each answer at most 8 MiB.
- `loki_query` returns at most 1000 lines and 256 KiB (`limit_reached` says when more matched): narrow it, or `grafana.loki_export` for every line, out of context.
- At most 20 selectors a call, and a request at most 8 KiB once encoded.
- `prometheus_query` keeps 200 series at most, ranked by peak, and leaves out the values past 5000 points.
- Long lines, attributes and expressions are cut and say so.
