## Monitoring a zone for threats
When asked to watch Cloudflare for attacks or suspicious activity:
1. `cloudflare.zones_list {name}` → the zone id.
2. Call this tool once with that id and tell the person what it finds now: a monitor's first poll only records what is there, so it never alerts on an attack already under way.
3. `monitor` action `validate`, then `save`, with the TOML below: it polls this tool and alerts once per new finding.
   Fill in the zone id and names. Deliver as the monitor schema says: on Desk `surface = "desk"` and no target; otherwise `target` is the person's `@user` id or a channel id (with `surface` when the hub has several). For an explained alert use `type = "agent_task"` with a prompt.
   Keep `every_secs = minutes × 60` (`poll_every_secs` in the output). Slower than 4× that misses findings; faster only spends Cloudflare's quota of 300 queries per 5 minutes (8 a poll).
4. More zones: one monitor each.

## What it reports
Firewall events in the last whole window, ending 5 minutes ago, split by `outcome`: `passed` (a rule matched and the request went through, e.g. `log`) or `mitigated` (blocked or challenged). Skips, allows and solved or bypassed challenges are left out.
Each `findings` entry is an action, rule, IP or network (ASN) over its bar: max(floor, factor × its usual level in the previous 24 h: the busiest window for actions and rules, the average for IPs and networks). Passed floors are low (a new rule letting 30 through in 15 min); mitigated ones high (3,000), as Cloudflare already handled it. `sensitivity` low | medium | high moves both. Counts are sampled estimates.
A finding keeps its id while it is over the bar in any of the last 4 windows, so an attack alerts once; quiet for 4 windows, it is dropped. Its windows then count in its usual level for 24 h, so a long attack isn't alerted twice, and a return that day alerts only over the raised bar (an action or rule needs about twice its old peak). An action one rule explains is left to the rule. More than 5 of one kind become one `<kind>:<outcome>:many` finding.
Ask `cloudflare.analytics_query` for the paths, user agents and countries behind a finding.

## Symptoms
- Free zones have no grouped firewall events: the tool falls back to request analytics (`dataset` says so), with no rule ids or log matches.
- Any Cloudflare error fails the whole call; a monitor keeps what it had and tries again.
