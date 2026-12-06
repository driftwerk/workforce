# A Grafana skill: logs, metrics, traces and alerts through one token (DW-806)

## Brief

Design brief, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

Implementation brief, verbatim:

> Please implement all changes correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please implement robust, elegant, production quality idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to implement the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you do not introduce todos or partial implementations and make sure to implement appropriate tests that all pass and the code all compiles and there are no fmt or linting/format/build issues.
> Please do not add any comments that are not absolutely needed and please make sure to not create excess code duplication.

Code rules: no TODOs, no partial implementations, no comment that isn't strictly needed, no duplicated code. Every behaviour below has a test.

S = `crates/skills/src/adapters`, G = `S/grafana`, H = `crates/hub/src`.

## What is wanted

The Datadog skill lets an agent investigate a production problem, and watch for one, from one key. A team on the open-source Grafana stack (Grafana, Loki, Prometheus, Tempo) has no Datadog; it has a Grafana and a service-account token. A `grafana` adapter gives an agent, on a hub and in Claude Code through workforce-local-mcp, the same reach: the datasources the token can query, Loki logs, Prometheus metrics, Tempo traces, Grafana-managed alerts and their rules, dashboards and annotations, a bulk log export, and two tools built for monitors (newly firing alerts, new error patterns in logs). Every read is allowed; a write goes only through `grafana.api`.

The question it must answer end to end: "what errors did service X log in the last hour, and what trace do they belong to" against Grafana 12, Loki 3, Tempo 2 and Prometheus 2, behind Cloudflare Access.

## Decisions

### 1. One token, through Grafana: the datasource proxy, GET only

Every datasource call goes to `{site}/api/datasources/proxy/uid/{uid}/{native path}` with `Authorization: Bearer {token}`, and every call is a `GET`. Evidence, from Grafana's source and docs:

- `pkg/api/api.go` registers `datasourceRoute.Any("/proxy/uid/:uid/*", …, authorize(ac.EvalPermission(datasources.ActionQuery)), hs.ProxyDataSourceRequestWithUID)`. The proxy needs only `datasources:query`, the same permission as `POST /api/ds/query` and `/api/datasources/uid/:uid/resources/*`.
- Grafana's data source docs: "By default, any user in an organization can query the data sources in that organization", a Viewer included. A Viewer service account therefore reaches every datasource through the proxy.
- `pkg/api/pluginproxy/ds_proxy.go` `validateRequest`: on Prometheus and Loki datasources, a DELETE, PUT or POST to a path no plugin route matches is refused ("non allow-listed …s not allowed on proxied … datasource"). So every Loki and Prometheus call is a GET, with its parameters in the query string; the query text is capped at 16 KiB (`MAX_QUERY_CHARS`) so a URL stays well under proxy and Cloudflare limits, and a longer one is refused before it is sent.
- Grafana's own MCP server (`grafana/mcp-grafana`, `tools/loki.go`, `tools/fallback_transport.go`) uses the uid proxy path as its primary for Loki and Prometheus, with every request a GET.

`POST /api/ds/query` is not used. It answers in data frames, shaped per datasource type and verbose; it has no labels, series, label-values, TraceQL search or trace-by-id calls, which would then need the resources path as well. The proxy gives each backend's native API, compact and documented, for every tool here.

Datasources are listed from `GET /api/frontend/settings`, never `GET /api/datasources`. The list API needs `datasources:read`, which the basic Viewer role does not have (Grafana's RBAC fixed-role table grants it a Viewer only for the built-in `grafana` datasource), so a Viewer token is refused there. `/api/frontend/settings` is served to every signed-in role and carries each datasource the caller can use by name: `id`, `uid`, `name`, `type`, `isDefault`, plus `defaultDatasource`. Grafana's MCP server resolves datasources the same way when the list API is refused (`internal/datasource/fallback.go`). The built-in pseudo datasources (`-- Grafana --`, `-- Mixed --`, `-- Dashboard --`) have no positive `id` and are dropped.

What a Viewer service account can do, by endpoint:

| Call | Permission | Basic Viewer |
|---|---|---|
| `/api/frontend/settings` | signed in | yes |
| `/api/datasources/proxy/uid/{uid}/*` (Loki, Prometheus, Tempo) | `datasources:query` | yes (default datasource permissions) |
| `/api/prometheus/grafana/api/v1/rules` | `alert.rules:read` (per folder) | yes (`fixed:alerting.rules:reader`, folders it can view) |
| `/api/alertmanager/grafana/api/v2/alerts` | `alert.instances:read` | yes (`fixed:alerting.instances:reader`) |
| `/api/search`, `/api/dashboards/uid/{uid}` | `dashboards:read` | yes, for dashboards in folders it can view |
| `/api/annotations` | `annotations:read` | yes (`fixed:annotations:reader`) |
| `/api/org` | `orgs:read` | yes (`fixed:organization:reader`) |

The SKILL.md says this: a Viewer service account is enough for every read, and a folder or datasource the account can't see is simply missing from answers.

### 2. Connections: named instances, the site travelling with the token

Vault layout, as Metabase's instances:

- `skills/grafana/instances/<name>/api_token`: the service-account token (`glsa_…`). It is the credential and the instance marker.
- `skills/grafana/instances/<name>/site_url`: Grafana's origin, e.g. `https://grafana.example.com` (a sub-path deployment keeps its path).
- `skills/grafana/instances/<name>/access_client_id` and `access_client_secret`: a Cloudflare Access service token, optional.
- The flat forms `skills/grafana/{api_token,site_url,access_client_id,access_client_secret}` are the instance `default`.
- `skills/grafana/default_instance`: which instance a call naming none uses.

Every tool takes an optional `instance` (staging, prod). A hub reads instances per caller (`LiveInstances::live`, as Cloudflare does), so each person's own connections and the shared ones are listed for them alone.

The token resolves with `resolve_credential`, its site with `host_for` (`companion_for`, normalised): a shared token is never sent to a site one person wrote, and on a pinned store (Desk) the site is read only from the token's own tier or the administrator's `Global` tier. No token: `Invalid("No Grafana token for instance `x`: set skills/grafana/instances/x/api_token")`; no site: `Invalid("… set …/site_url")`. A site must be an `http` or `https` origin with an optional path, no query or fragment; anything else is refused before a request.

local-mcp has no layered vault and lists nothing; it reads its keychain into a static config. So `GrafanaSkill` has two constructors, as Datadog does: `with_store(store, selector)` (hub, live) and `new(GrafanaSkillConfig)` (fixed instances: `token`, `site_url`, `access_client_id`, `access_client_secret` per name, plus `default_instance`). Both build the same `Connection`, whose credential source is an enum: `Credentials::Vault { store, name }` resolves per call, `Credentials::Fixed(GrafanaInstanceConfig)` holds the values. `Connection::session()` turns either into a `Session` (HTTP client, site, headers, pacer); tools only ever see a `Session`.

### 3. Cloudflare Access: lifted from Metabase, not copied

Metabase's Access code (`AccessToken`, `AccessPair`, `access_pair`, `access_headers`, and the vault rule in `MetabaseClient::vault_access`) moves to `S/access.rs`, gated `any(feature = "metabase", feature = "grafana")`:

- `access_pair(id, secret) -> Result<AccessPair>` and `access_headers(id, secret) -> Result<HeaderMap>` unchanged.
- `AccessPair` gains `Unpaired`: a secret whose paired site is not the site this request goes to.
- `vault_pair(store, paths, site_field, sent_to, loader_site, normalise) -> Result<AccessPair>` is Metabase's `vault_access` rule as a function: the secret is the credential; its id and its site are read beside it (`companion_for`); the site falls back to the loader's; the pair is a `Token` only when that site, normalised, is `sent_to`.

Metabase keeps its behaviour exactly: `vault_access` becomes `self.usable(vault_pair(…)?)`, where `usable` warns once for `Missing` (as now) and for `Unpaired` ("the token is not paired with this site", as now). Its tests pass unchanged; `H/desk_connections/check.rs` imports `access_headers` from the new module.

Grafana is stricter, as a new adapter can be: `Missing(field)` is `Invalid("Set {field} too: a Cloudflare Access token is sent only as a pair")`, and `Unpaired` is `Invalid("The Cloudflare Access token isn't kept with this instance's site_url …")`. A fixed (local-mcp) instance uses `access_pair` on its own two values.

A Grafana behind Access that rejects the request answers with a redirect to `*.cloudflareaccess.com` or a login page. The client follows no redirect (`Policy::none()`: reqwest keeps the token and the `CF-Access-Client-*` headers on a same-origin hop, which could leave `{site path}/api/` for another app on the site, and Grafana's API answers without one); a 3xx, or a 2xx, 401 or 403 whose body is HTML, is `Refused`, naming what answered instead of Grafana: Cloudflare Access's sign-in when the redirect's `Location` or the page names `cloudflareaccess.com` or `/cdn-cgi/access/` ("set access_client_id and access_client_secret"), Cloudflare itself when only `cf-ray` or `server: cloudflare` marks it, and otherwise "a proxy in front of Grafana … check site_url", each with the status.

### 4. The client

`G/client.rs`, modelled on Cloudflare's:

- One `reqwest::Client` per `Connection`: `connect_timeout(10 s)`, `timeout(60 s)` (Grafana's own data proxy times out at 30 s by default, so its answer arrives first), no redirects followed, `user_agent("workforce")`.
- `GrafanaError { Invalid, Refused, NotFound, RateLimited { message, retry_after }, TooLarge, Failed }`, mapped to `ToolResult` as Cloudflare does (`NotFound` is a failure that says what wasn't found).
- A body is read in chunks up to 8 MiB (`MAX_BODY_BYTES`); past that the call fails with `TooLarge` ("the answer is larger than 8 MiB: narrow the query or the time range"). A Loki sample or export page that meets it is asked again with half the lines, down to one, and an export keeps the smaller page for the pages after.
- Every address is built by `Session::target`, which parses it as a browser would (so `%2e%2e` and `.%2e` are dot segments) and refuses one whose resolved path leaves the site's `/api/`, and one longer than 8 KiB once encoded (a proxy in front of Grafana, such as nginx with its default 8 KiB header buffers, refuses more). A query is at most 6 KiB, and at most 20 selectors are sent.
- Status mapping: 401 `Refused("Grafana rejected the token")`; 403 `Refused` naming the permission the call needs (each call site passes it: `datasources:query`, `alert.rules:read`, …); 404 `NotFound`; 429 `RateLimited` with `Retry-After`; 400/422 `Invalid` with the backend's own words (Prometheus `{"error": …}`, Loki's plain text, Grafana's `{"message": …}`), capped at 1000 characters; 502/503/504 `Failed("the datasource behind Grafana didn't answer (…)")`; anything else `Failed`.
- Datasource calls are paced per connection: at most 10 in any 10 s (`Pacer`), so an agent fanning out queries or an export paging through a day cannot flood Loki. Datadog's private `Pacer` moves to `S/pacer.rs` (gated `any(datadog, grafana)`), its test with it; Datadog's log queries keep their process-wide 3 per 10 s.
- Identifiers that go into a path are checked first: a datasource or dashboard uid `[A-Za-z0-9_-]{1,40}`, a label name `[A-Za-z_][A-Za-z0-9_]*` (what Prometheus and Loki accept, and what a proxy in front of Grafana may allow in a `label/{name}/values` path), a trace id 1 to 32 hex digits (left-padded to 32). Nothing is percent-encoded by hand.

### 5. Time

Every tool takes `from` and `to` as epoch seconds, RFC 3339, or `now`, `now-15m`, `now+1h` (`s m h d w`). Datadog's private `parse_duration_seconds` and relative-time parsing move to `S/time.rs` as `relative(s, now)` and `duration_secs(s)`; Datadog calls them, keeping its behaviour (its parsing of epoch and numeric strings is unchanged). `time::instant(value, now) -> Result<DateTime<Utc>, String>` adds RFC 3339 and is what Grafana uses; `now` is passed in, so tests are deterministic. A window with `from >= to` is `Invalid`. Each backend gets its own rendering: Loki nanoseconds, Prometheus and Tempo seconds, Grafana's annotations milliseconds.

### 6. Datasource choice

Each datasource tool takes `datasource` (a uid, or a name as `datasources_list` shows it). Without one, the tool lists datasources (`/api/frontend/settings`) and uses the only one of its type (`loki`, `prometheus`, `tempo`), or Grafana's default when that is of the type; several and none default is `Invalid` naming them, none is `Invalid("no Loki datasource this token can query")`. A value is always resolved through the same list, by uid and then by name, so a datasource the token can't query is named as missing before any query. The listing is cached on the `Connection` for 5 minutes, keyed by the site and a SHA-256 of the token (a connection's keys resolve per call and may change), so a turn of several queries lists once.

### 7. Tools

Reads (Reach::Reads, `allow`):

| Tool | Calls | Caps and shape |
|---|---|---|
| `grafana.datasources_list` | `/api/frontend/settings` | `{grafana_version, default, datasources: [{name, uid, type, is_default}]}`; optional `type` filter |
| `grafana.loki_query` | `loki/api/v1/query_range`, or `query` when `instant` | LogQL. `limit` default 100, max 1000; `direction` backward (default) or forward; window default the last hour. Log results become lines `{time, labels, trace_id, line}` (a line cut at 2000 characters, `truncated: true`); metric results become series as `prometheus_query`'s. Also `limit_reached`, `bytes_processed`. Lines come in the order asked, and at most 256 KiB of them: past that `limit_reached` is set too |
| `grafana.loki_labels_list` | `loki/api/v1/labels`, `label/{name}/values` | `label` for its values; `query` (a stream selector) narrows; window default 6 h; at most 1000 values, sorted, each cut at 300 characters, with `returned` and `more` |
| `grafana.loki_export` | `query_range`, paged | Every line of a log query in an explicit window, staged as a `tabular_artifact` or delivered as .xlsx, as `datadog.logs_export` |
| `grafana.prometheus_query` | `api/v1/query_range`, or `query` when `instant` | PromQL. Range default the last hour; `step` (seconds or `30s`/`5m`) defaults to range/250, at least 1 s, and a step giving more than 11,000 points is `Invalid` naming the smallest allowed. `max_series` default 50, max 200; each series `{labels, stats {min, max, avg, last}, values}`; values are left out (`values_omitted: true`) once series × points passes 5,000 |
| `grafana.prometheus_series_list` | `api/v1/series` | `match` (one to 20 selectors, required); window default 1 h; at most `limit` (default 100, max 1000) label sets, sent to Prometheus as `limit` + 1, with `returned` and `more` |
| `grafana.prometheus_labels_list` | `api/v1/labels`, `label/{name}/values` | as Loki's, with optional `match` (one to 20 selectors, each a `match[]`), and `limit` sent to Prometheus |
| `grafana.tempo_search` | `api/search` | TraceQL `query` (default `{}`); window default 1 h; `limit` default 20, max 100; `spans_per_set` default 3, max 10. Each trace `{trace_id, root_service, root_name, start, duration_ms, spans}` |
| `grafana.tempo_trace_get` | `api/traces/{id}` with `Accept: application/json` | Spans flattened from `batches` (Tempo before 2.x JSON) or `resourceSpans` (OTLP), ids base64 or hex to hex: `{span_id, parent_span_id, service, name, kind, start, duration_ms, status, error, attributes}`; attributes kept are the error, exception, http, url, db, rpc, messaging and server ones, values cut at 300 characters, at most 20 a span; exception events folded into `exception`. `max_spans` default 200, max 1000, every error span kept first, then by start time. Summary: `span_count`, `services`, `error_spans`, `duration_ms`, `root` |
| `grafana.alert_rules_list` | `/api/prometheus/grafana/api/v1/rules` | Filters `state` (firing, pending, inactive, nodata, error, recovering), `health` (ok, error, nodata), `rule_name`, `folder_uid`; `limit_alerts` default 5, max 50; `group_limit` default 50, max 200 with `page_token` (`groupNextToken`). Each rule `{uid, name, folder, group, state, health, last_error, last_evaluation, labels, summary, instances: [{state, labels, active_at, value}], instance_totals}`; an instance's state is Grafana's own (`Alerting`, `Normal (Error)`, `NoData`, …) |
| `grafana.alerts_list` | `/api/alertmanager/grafana/api/v2/alerts` and the rules above with `health=error` | Built for a monitor: `findings` (section 9) |
| `grafana.log_patterns` | `loki/api/v1/query_range` | Built for a monitor: `findings` (section 9) |
| `grafana.dashboards_search` | `/api/search?type=dash-db` | `query`, `tag` (one or more), `folder_uid`; `limit` default 50, max 500, `page`. `{uid, title, folder, tags, url}` |
| `grafana.dashboard_get` | `/api/dashboards/uid/{uid}` | Slim: `{uid, title, folder, tags, version, url, variables: [{name, type, query}], panels: [{id, title, type, datasource, targets: [{ref_id, expr}]}]}`, nested and row panels flattened, at most 200 panels, an expression cut at 1000 characters |
| `grafana.annotations_list` | `/api/annotations` | Window default 24 h; `dashboard_uid`, `tags`, `type` (alert or annotation); `limit` default 100, max 1000. `{id, time, time_end, text, tags, dashboard_uid, panel_id, alert_id}` |

Write (`require_approval`): `grafana.api`, the escape hatch. `method` (GET, POST, PUT, PATCH, DELETE: required, so the turn guard always sees it), `path` (must begin `/api/`; no scheme, host, percent-encoding, `..`, `//`, `?` or `#`, and refused again by `Session::target` if it resolves outside `/api/`), `query` (an object of strings, numbers, booleans or arrays of them), `body` (JSON). The answer is `{method, path, source, data}`, fenced. It is a write by its name (`connector_binding::is_read` is false for `api`), so a read-only connection refuses it, and the content guard holds every non-GET call for the person's approval, as `datadog.api`. No other write is added: a silence or annotation through `grafana.api` is already approval-held, and the skill's purpose is to investigate.

Names: every read is named so `connector_binding::is_read` reads it as one (`_list`, `_get`, `_query`, `_search`, `_export`), except `grafana.log_patterns`, which joins `NAMED` as a read. A test checks `is_read` for every read and not for `grafana.api`.

Outside content: every read except `datasources_list` returns text someone else wrote (log lines, label values an application chose, alert annotations, dashboard titles, span attributes), so `OUTSIDE_READS` lists them all and a turn that reads them is guarded. The query tools return their facts (counts, time range, flags) as plain fields and the outside text once, fenced, under `data` (`wrap_external_content`, as Cloudflare's `fenced`). The two monitor tools keep their `findings` structured, as `cloudflare.security_events` does: a monitor needs `/findings`, and the monitor engine fences a finding's text before an agent task reads it. All of it is cut, by one `clipped`: names, titles, tags, label values and span attributes at 300 characters and 50 entries an object or list; rule errors, exception and status messages, annotation text and dashboard variable queries at 1000.

### 8. The log export

`grafana.loki_export`: `query` (a log query, required), `from` (required), `to` (default now), `max_records` (default 20,000, max 100,000), `format` (`xlsx` default, or `artifact`). It pages backward with at most 5,000 lines a page (Loki's default `max_entries_limit_per_query`). The next page ends at the oldest timestamp seen plus one nanosecond, and lines already taken at that boundary timestamp (same nanosecond, labels and text) are skipped, since several streams can share a nanosecond and Loki's end is exclusive. A page that adds nothing new moves the end to the boundary itself, so the export always progresses. It stops at the window's start, at `max_records`, or past `MAX_RESULT_BYTES` (then `capped`). Rows are `{time, service, level, trace_id, labels, line}`, raw (a fence inside a spreadsheet cell is noise).

Datadog's xlsx-or-artifact delivery (agent and artifact store checks, `stage_table`, `build_xlsx`, the generated-file envelope and its notes) moves to `S/export.rs` (`any(datadog, grafana)`) as one value, `Export { tool, columns, sheet, file_stem, noun }`, whose `deliver(destination, format, rows, cap_note)` writes the spreadsheet or stages the artifact; `datadog.logs_export` calls it and answers exactly as before.

### 9. Watching: two tools built for monitors, two recipes

As `cloudflare.security_events`, each returns `findings`, whose `id` names the thing found and never a time or a count, so the monitor engine (which fires once per new id, forgets an id once it is gone, and records only on its first poll) alerts once per thing.

`grafana.alerts_list`: Grafana-managed alerts firing now.

- `GET /api/alertmanager/grafana/api/v2/alerts?active=true&silenced={include_silenced}&inhibited=false` (+ each `filter` matcher, e.g. `severity="critical"`). Each alert is a finding `alert:{fingerprint}`: `{kind: "alert", alertname, rule_uid, folder, severity, labels (without `__…__`), summary_annotation, starts_at, summary}`. Grafana's own `DatasourceError` and `DatasourceNoData` alerts are alerts like any other.
- With `include_rule_errors` (default true), `GET /api/prometheus/grafana/api/v1/rules?health=error&limit_alerts=0&group_limit=100`, paged by `groupNextToken` up to 10 pages, also filtered on `health == "error"` (a Grafana older than the `health` filter returns every rule). Each is a finding `rule-error:{uid}`: a rule that can't evaluate, whose instances Grafana shows as `Normal (Error)` when its error state is "keep last state" or "OK", so nothing fires: exactly the silent failure worth an alert. `summary`: "Alert rule {name} ({folder}) can't be evaluated: {last_error}".
- `summary` for an alert: "{alertname} firing since {starts_at}: {summary or description annotation} ({severity, service/job/instance labels})", at most 300 characters.
- At most 100 alerts, newest first, then at most 50 rule errors, so an outage that breaks every rule hides no firing alert, with `total`.

`grafana.log_patterns`: kinds of error line new to a service.

- Inputs: `selector` (a stream selector, required, e.g. `{namespace="prod"}`), `filter` (a LogQL pipeline; default `|~ "(?i)(error|exception|panic|fatal|critical)"`, `""` for none when the selector already picks errors), `group_by` (default `service_name`, falling back on each stream to `service`, `app`, `job`, then `unknown`), `minutes` (window, default 60, 5 to 1440), `limit` (lines sampled, default 2000, max 5000), `datasource`.
- One query: the newest `limit` lines in the window. Each line's message (the `msg`, `message`, `error` or `err` field of a JSON line, else the line) is normalised: UUIDs, ISO timestamps, IPv4 and IPv6 addresses, emails, hex runs of 8 or more and numbers become `<uuid>`, `<time>`, `<ip>`, `<email>`, `<hex>`, `<n>`; whitespace collapses; the result is cut at 200 characters. Quoted text is kept, as it usually names the thing ("relation \"users\" does not exist").
- A finding per (group, pattern): `pattern:{group}:{first 12 hex of sha256(group, pattern)}`, with `{service, pattern, count, first_seen, last_seen, example (cut at 300), summary}`, the newest first seen first, so a new rare kind is never crowded out by older frequent ones. At most 20 patterns a service; the rest of that service, its oldest kinds, become one finding, `pattern:{group}:other:{first 12 hex of sha256(group, its patterns sorted)}` ("and N older kinds"), whose id changes with the kinds it holds, so the monitor tells of a new one. At most 100 findings. `sampled_all` says whether the window held fewer lines than `limit`.
- Its window is wider than the poll interval on purpose: the recipe polls every 15 minutes over the last 60, so a pattern seen once stays a finding for an hour and an intermittent one is not forgotten and alerted again; one quiet for an hour that returns alerts again, which is worth knowing. A first poll only records, so patterns already there never alert.
- Cost: one Loki query of at most `limit` lines per poll. When a service logs more errors in the window than the sample holds, the oldest are not seen: the description says to narrow `selector` or exclude a known noisy pattern in `filter` (`!= "…"`).

`G/alerts.monitor.toml` and `G/log_patterns.monitor.toml` are their recipes (`source.tool`, `items = "/findings"`, `item_id = "/id"`, `text = "/summary"`, `every_secs = 900`, a `notify` action with placeholders), exported as `ALERTS_MONITOR_RECIPE` and `LOG_PATTERNS_MONITOR_RECIPE`, and carried in their tools' descriptions with `G/MONITORING.md`, which says how to set one up (call the tool once and tell the person what is there now, then `monitor` validate and save, one monitor per Grafana instance or selector).

### 10. Wiring

Skills crate: feature `grafana = ["reqwest", "tokio", "sha2"]`; `S/mod.rs` module, both `messaging` feature lists, `read_only_adapter_tools` (READ_TOOLS), `outside_reads` (OUTSIDE_READS); `S/access.rs`, `S/pacer.rs`, `S/time.rs`, `S/export.rs` as above.

Common: `redact.rs` gains `GRAFANA_SERVICE_ACCOUNT_TOKEN`, `\bglsa_[A-Za-z0-9]{32}_[0-9a-f]{8}\b` (Grafana's `satokengen`: `gl` + `sa` + `_` + 32 random characters + `_` + an 8-hex CRC32), with a test whose token is split by `concat!`; `connector_binding.rs` `CONNECTORS`, `INSTANCE_PREFIXES` (`skills/grafana/instances/`), `READ_ONLY_EACH`, `NAMED` (`grafana.log_patterns`) and its read test; `settings.rs` `DEFAULT_CHAT_EXPOSED_TOOLS` (`grafana.*`).

Hub: Cargo feature; `skill_loader.rs` `BuiltinSkillMeta` (credentials, setup hint, `workspace_vault_prefix` `skills/grafana/instances/` with `api_token`, `site_url`, `access_client_id`, `access_client_secret`), `DEFAULT_SELECTORS`, `static_skill_tool_names`, `load_skill_from_vault`, `load_grafana_from_vault` (as Cloudflare's, with a context hint: find datasources with `grafana.datasources_list`, logs then `trace_id` then `grafana.tempo_trace_get`, monitors); `my_settings.rs` `ALLOWED_PREFIXES` and `SCOPE_PROBES`; `vault_policy.rs` `ADDRESS_FIELDS` (`("grafana", &["site_url"])`, so an agent can't repoint where a token goes) and `CONNECTION_CONNECTORS`; `connector_access.rs` and `connector_pins.rs` (`skills/grafana/api_token`); `turn_loop/{mod,worker,tests}.rs` (Grafana is a read-only service adapter a worker preloads); `serve/composed_tests.rs`; `monitor/tool.rs` recipe tests. Desk: `computer/policy.rs` `NAMESPACES`; a connection card in `desk_connections` modelled on Metabase's (fields `site_url`, `api_token`, optional `access_client_id` and `access_client_secret`, kept at the skill's instance paths; `site_address` for the address, an https origin on a public name that may keep one path segment, as Grafana served below a site does, and `site_origin` for where the key is read and sent; a check that calls `GET /api/org` for the organisation's name, then lists datasources, answering "{org}, {n} datasources" and saying what is refused; a setup recipe that opens `{site_url}/org/serviceaccounts`, explains making a Viewer service account and its token, and reads a `glsa_` token off the page, while the Access pair is set in Settings → Connections, since a setup never takes a secret beside the page's; the key page registered on any origin as Metabase's), and its tests.

local-mcp: Cargo feature; `adapters.rs` `load_grafana`, `build_grafana_config`, workspace and legacy readers (the CLI's `workspaces/` layout translated to the skill's instances at the boundary, as Metabase); `tools/adapters.rs` router and passthrough; `cli.rs` `GRAFANA` spec (`site_url`, `api_token`, `access_client_id`, `access_client_secret`; secrets `api_token`, `access_client_secret`), `ConfigCommand::Grafana { site_url, access_client_id, access_client_secret, workspace, set_default }`, `configure_grafana`, `ClearTarget::Grafana`; Metabase's access-flag handling becomes `AccessFlags`, shared by both commands; README, `install.sh`, `skills/local-mcp/adapter-integrations/SKILL.md`.

Docs: `G/SKILL.md` (setup, permissions, LogQL/PromQL/TraceQL shapes, the logs-to-trace path), `docs/SKILLS.md`, `end-user-docs/adapters/grafana.mdx`, `meta.json`, `docs-watch.toml`, `end-user-docs/concepts/monitors.mdx` (the two recipes beside Cloudflare's).

No client is named anywhere: hosts are `example.com`, services `checkout`, `api`.

## Edge cases

- A token that only lists (a datasource it can't query): 403 from the proxy names `datasources:query`.
- A Loki answer of `resultType` `streams`, `matrix` or `vector`, and a Prometheus `scalar` or `string`, each have their shape; an unknown one is `Failed` naming it.
- Loki `limit` reached is said (`limit_reached`), with how to narrow.
- An empty answer is `ToolResult::empty` with what was asked ("no lines matched {query} between … and …").
- A Prometheus `warnings` array, and Loki's, is passed on as `warnings`.
- A trace id that isn't found: Tempo answers 404, `NotFound("trace {id} not found between … ; give from/to if it is older than Tempo's search window")`.
- Tempo's JSON with neither `batches` nor `resourceSpans` (an empty trace) is `NotFound`.
- Span and trace ids in base64 or hex; `startTimeUnixNano` as a string or number; a status code as `STATUS_CODE_ERROR` or `2`.
- A rule group page that repeats its token stops paging.
- A dashboard whose panels are under rows (`panels[].panels`), or a v2 dashboard without `panels`, both slim.
- Annotations with `timeEnd == time` are points (`time_end` null).
- `instance` naming none of the caller's: the shared "unknown instance" error listing theirs.
- Rate-limited (429) with `Retry-After` becomes `ToolResult::rate_limited`.

## Not changed

- Metabase's behaviour (its headers, warnings and pairing) and Datadog's (its pacing, export answers and time parsing) are unchanged; their tests pass as they are.
- Cloudflare's adapter is untouched.

## Tests

Unit (no network):

- `S/access.rs`: Metabase's access tests move with the code; `vault_pair` returns `Unpaired` for a shared secret with a per-user site and `Token` for a pair kept with its site; a pinned store reads only the secret's tier.
- `S/time.rs`: epoch, RFC 3339, `now`, `now-15m`, `now+1h`, each unit, bad units and numbers; Datadog's existing tests keep passing.
- `S/pacer.rs`: Datadog's pacer test, moved.
- `G/client`: site validation; uid, label and trace-id checks; status mapping for 400 (Prometheus JSON, Loki text, Grafana JSON), 401, 403 (naming the permission), 404, 429 with `Retry-After`, 502; HTML on 200 and a cross-origin 302 are the Access refusal; an oversized body fails at the cap; half an Access pair and an unpaired one are `Invalid`; a fixed instance and a vault instance build the same headers.
- Loki: streams flattened newest first, `trace_id` from a label (`trace_id`, `traceID`, `traceId`) or the line (`trace_id=…`, `"traceId":"…"`), long lines cut, matrix to series; export paging over a boundary nanosecond shared by two streams loses and repeats nothing; a page of only boundary duplicates still progresses.
- Prometheus: auto step, the 11,000-point refusal, series cap, stats, values omitted past the budget, scalar.
- Tempo: a fixture in OTLP `resourceSpans` with base64 ids and one in `batches` with hex ids flatten to the same spans; error spans first under the cap; exception events folded; attribute filtering.
- Alerts: fingerprint ids, internal labels dropped, summary text, rule-error findings from `health: error` rules only, paging stops on a repeated token, order and cap.
- Patterns: normalisation of each placeholder kind, JSON message extraction, group fallback, stable ids across runs and argument order, the per-service cap and `other`, `sampled_all`.
- Dashboards: nested row panels flattened, targets slimmed.
- `grafana.api`: path rules (scheme, host, `..`, `//`, `?`, not `/api/`), method required.
- `mod.rs`: `assert_read_write_partition`; every read `is_read`, `grafana.api` not; every read but `datasources_list` is an outside read.

HTTP (wiremock, as `cloudflare/client/tests.rs` and `tools/tests.rs`): every tool end to end against a mock Grafana, asserting the exact path, query and headers (`Authorization`, the Access pair only when set); the datasource default (one Loki, several with a default, several without, none, by name); the logs-to-trace path (`loki_query` gives a `trace_id`, `tempo_trace_get` on it); the export as an artifact; `alerts_list` and `log_patterns` outputs observed through two polls give one fire per new id.

Hub: `skill_loader` loads from the agent tier alone and refuses without a token, `static_skill_tool_names`; `monitor/tool.rs` validates both recipes and observes a new alert and a new pattern firing once; `vault_policy` treats `skills/grafana/instances/x/site_url` as an address; Desk card catalog, check (org name and datasource count, a refusal, Access headers sent when set), setup recipe and key shape; worker preload; composed allowlist. Common: the `glsa_` redaction; `is_read`. local-mcp: config building for named and legacy instances with the Access pair, `ClearTarget` exhaustiveness, the `GRAFANA` spec's secrets, the shared `AccessFlags`.
