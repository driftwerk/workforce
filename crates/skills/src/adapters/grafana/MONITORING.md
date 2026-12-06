## Watching Grafana
When asked to watch Grafana for alerts or new errors:
1. Call this tool once and tell the person what it finds now: a monitor's first poll only records what is there, so it never alerts on something already under way.
2. `monitor` action `validate`, then `save`, with the TOML below: it polls this tool and alerts once per new finding, and again only after a finding has gone and come back.
   Fill in the instance, the selector and names. Deliver as the monitor schema says: on Desk `surface = "desk"` and no target; otherwise `target` is the person's `@user` id or a channel id (with `surface` when the hub has several). For an explained alert use `type = "agent_task"` with a prompt.
3. One monitor per Grafana instance, and for log patterns per selector.

## What each reports
- `grafana.alerts_list`: a finding per Grafana-managed alert firing now (`alert:<fingerprint>`), and per alert rule that can't be evaluated (`rule-error:<uid>`). A rule in error whose error state is "keep last state" or "OK" shows `Normal (Error)` and never fires: this is how it is caught. Silenced alerts are left out unless `include_silenced`.
- `grafana.log_patterns`: the newest `limit` error lines of the last `minutes`, grouped per service into patterns (ids, times, addresses and numbers become `<uuid>`, `<time>`, `<ip>`, `<email>`, `<hex>`, `<n>`). A finding per pattern (`pattern:<service>:<hash>`), the newest kinds first, at most 20 a service plus one `other` for its oldest. Keep `minutes` (60) wider than `every_secs` (900): a pattern stays a finding while it was seen in the window, so an intermittent error alerts once, not every time it returns.
- When `sampled_all` is false the window held more error lines than the sample: narrow `selector`, or drop a known noisy line with `filter` (e.g. `|~ "(?i)error" != "context canceled"`).
