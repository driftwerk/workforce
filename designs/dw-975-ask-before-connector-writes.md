# DW-975: ask before connector writes, off unless an admin turns it on

## Brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## History

#747 made every hub without `[desk]` ask before every connector write, by default. That was too strict for users, and #759 reverts it. This design keeps #747's machinery but **turns it off by default**: nothing changes for any hub or agent until an admin turns it on. The pieces of #747 that fix real problems whatever the default (unattended asks, WASM skill asks) stay on. local-mcp's asks, which would refuse calls from clients that can't ask, are opt-in too (§6).

## The decision

- **Off by default.** No hub asks before an agent's connector writes unless its policy file says so.
- **An admin turns it on in the policy file, in the existing rule grammar,** under a new `defaults:` list beside `rules:`. Each default is an ordinary `PolicyRule`:
  - the whole hub: `{ scope: global, tool: "@connector_write", action: ask }`;
  - one or more agents: `scope: { agent: "bookkeeper" }`, one rule each;
  - one or more connectors: `tool: "@connector_write:freeagent"`, one rule each. The pattern narrows #747's `@connector_write` class to one connector;
  - agent and connector together: an agent-scoped rule with a narrowed pattern.
- **Reads never ask.** Browsing and the agent's own setup never ask.
- **Asks travel the existing routes:** the agent's chat, the boss chat for work with no chat behind it (DW-968), Slack and the web UI. They show on the grouped cards (DW-970) with a plain-words reason.

### Why the policy file, not a new `workforce.toml` key

- The policy grammar already has every axis the setting needs. Scope covers hub, team, role and agent; the tool pattern covers connectors. A `[sentinel]` key with its own `agents`/`connectors` lists would be a second grammar for the same thing.
- Every replica reads the same policy file, so the setting can't differ between DW's two hubs.
- A default is a fallback that any naming rule overrides, so loosening it again (`linear.* allow`, an agent-scoped `@connector_write allow`) uses the same file.

### Why there is no toggle in the web UI

- The hub UI's policy page (`ui/src/pages/policy.tsx`) edits `/api/policy/rules`. Those rules live in one replica's memory and are lost on restart, so a toggle there would silently differ between DW's two hubs and vanish on deploy.
- The agent page's asks switch writes the agent's own `[sentinel]`. The policy engine doesn't read that.
- So the setting is config only. A durable UI needs a shared store for hub policy, which is a separate piece of work.

## Design

### 1. Grammar (`workforce_policy::rules`)

- `PolicyConfig` gains `#[serde(default)] defaults: Vec<PolicyRule>` and derives `Default`.
- **`connector_writes(pattern) -> Option<Option<&str>>`** parses the class:
  - `@connector_write` is `Some(None)`;
  - `@connector_write:<name>` is `Some(Some(name))`;
  - anything else is `None`.
- **`writes_to(connector, tool, said)`** is `connector::writes(tool, said)`, narrowed to tools whose prefix is `connector` when one is named.
- **One reader.** `tool_matches` (and so the cascade and approval routing) and the engine's per-call `matches` both read the class through these two helpers. The engine passes the call's own `writes` hint.
- **A rule naming an unknown connector is left out, and the rest hold.** `PolicyConfig::sifted` drops a rule, in `rules` or `defaults`, whose narrowed connector isn't a connector the hub knows (`workforce_core::connector::is_connector`: an adapter that doesn't browse), with a message that names the rule and lists the known connectors. `PolicyEngine::new` logs each at error level and keeps them (`refused()`); `GET /api/policy/rules` returns them and the hub UI's Policy page shows them. Such a rule could never match a call, so leaving it out changes no decision, and the hub never fails to boot over it. The runtime rules API refuses one with a 400.
- `cascade::pattern_specificity` ranks `@connector_write:<name>` with `prefix.*`, and the bare class with `*` and `@destructive`.

### 2. Engine

- `PolicyEngine::new(config)` takes the config's defaults as its defaults tier.
- `with_defaults(rules)` now **adds** to that tier, and `defaults()` reads it.
- `evaluate` is #747's:
  - a default decides only where the first match is the catch-all `*` and no rule names the call;
  - the most restrictive decision wins;
  - a default never opens a call no rule allows;
  - an ask from a default reads `DEFAULT_ASK` with no Always-Allow.

### 3. The hub (`load_policy`)

- `load_policy` parses the policy file (or the built-in allow-all, which has no defaults) and adds the built-in constitutional rules as before.
- It then adds `skill_holds(engine.defaults())`. For each default that asks or denies with a connector-write pattern, every compiled-in adapter's non-allow `default_policies` become further defaults, under that default's scope. Only adapters the narrowed connector covers are included; all are included for the bare class.
- **The skill defaults apply only when the setting is on,** and only for the agents and connectors it covers.
- The setting applies on any hub whose admin writes it, Desk included. #747's `desk.enabled` switch is gone: nothing is implied by the hub's kind.

### 4. Kept from #747, on whatever the setting says

- **Unattended asks are routed** (`HubApprovalRouter::routing_unattended_runs`, set from `!desk.enabled`). On a hub without Desk, unattended work (job, monitor, workflow, heartbeat, wake, skill) that hits any ask, from any rule, parks a durable request:
  - it goes to the person the run is for, else the agent's owner, else the active admins;
  - it shows on the grouped approval cards with "Don't ask again today";
  - it is kept reminded.
  Before, it errored unseen.
- **WASM skill writes ask.** The invoker routes a policy ask through `route_approval` under the turn's context, and the call runs on the agent's resumed turn once approved.
- **Workflow tool steps.** A workflow's tool step has no turn to resume, so its skill's held call is refused in plain words and logged to `sentinel.audit`, and the step fails with those words on the workflow's failure card. Parking and resuming a tool step would need workflow suspension tied to an approval, which is not small.
  - Not silent: where the hub runs Desk, the person also gets a Needs you item (`desk_crew::skill_call_refused`, deduped per agent, skill and tool) saying what didn't run and how to let it.
  - A server hub has no Needs you, so the failure card and audit line are the signal there, as for `data_volume`.
- **Board sync.** Desk's board sync lifts only the defaults, and only for its board's own tools under a paired device's token (`ToolGates.board_sync` → `DefaultsLifted::BoardSync`). The query mark lifts nothing. It only matters when the setting is on.
- **One `PolicyRequest` builder** (`dispatch::policy_request`) carries the call's own `writes` hint for every runtime path.

### 5. Dropped from #747

- **`approved_writes` and its machinery are gone:** the scheduler field, `RunSource.writes_approved_by` and `DefaultsLifted::ApprovedBy`.
  - Turning the setting on doesn't need them to be safe. An existing job that then writes parks a durable, reminded request to its person or owner, so nothing fails unseen.
  - This also removes the rolling-deploy hole, where a missing field read as approved.

### 6. local-mcp, off unless its person turns it on

- **Off by default.** local-mcp runs every call as before #747: nothing is asked and nothing is refused.
- **Turned on with `workforce-local-mcp config asks`,** for every connector, or `--connector <name>` (repeatable) for some; `--off` turns it off. The setting is stored with local-mcp's credentials as the hub's own patterns (`@connector_write`, `@connector_write:<name>`) and read through `connector_writes`, so there is one grammar and one parser. local-mcp has no agents, so the scope axis doesn't carry over. A name local-mcp has no adapter for is refused with the names it knows. `config show` says the setting; the server reads it at start.
- **Once on,** a call the tool holds for a person (its `approval_requirement`), on a covered connector, is asked through MCP elicitation, with a ten-minute give-up. A client that can't ask gets a plain refusal that names `config asks --off`. Only held calls are asked about, not every write.
- `config clear` removes credentials only, so it leaves the setting alone.

## Edge cases

- **No policy file:** the built-in allow-all has no defaults, so nothing asks. This is DW prod today.
- **A policy file without `defaults:`:** nothing asks.
- **`defaults` with an `allow` action:** it can't loosen anything (most restrictive wins), and it adds no skill holds.
- **A narrowed connector that's mistyped, or names a browser:** that rule alone is left out, logged and shown on the Policy page with the names the hub knows; the rest of the file holds.
- **An agent-scoped `*` allow:** it names no tool, so the defaults still apply. The per-agent lift is `@connector_write allow` scoped to the agent.
- **A deny catch-all:** it stays a deny.
- **Multiple replicas:** the defaults come from the shared file at boot. There's no state and no migration.
- **Existing jobs once the setting is turned on:** their writes are asked of their person or owner, durably.

## Code rules

- No todos or partial implementations.
- No comments beyond what is needed.
- One connector list, one classifier, one pattern parser, one `PolicyRequest` builder, one fold.

## Tests

- **policy-engine:**
  - an engine has no defaults unless its file has them; a write runs without;
  - per-agent and per-connector defaults ask only their agent's and connector's writes;
  - #747's fallback tests (naming rules win, a deny stays, no match stays denied, most restrictive, the `writes` hint, board sync);
  - the narrowed pattern;
  - `defaults:` parses;
  - a rule naming an unknown or browsing connector is left out by name, and the rest hold.
- **permissions:** narrowed pattern specificity.
- **hub `composed_tests`:**
  - **key regression:** with the default config, on hubs with and without Desk, every connector write and every skill-held tool is allowed and the engine has no defaults;
  - the whole hub on: writes ask, skill holds ask, reads and setup don't;
  - one agent on: only that agent asks, skill holds included;
  - two connectors on: only their writes ask, and only their skill holds are installed;
  - naming rules lift the ask.
- **dispatch:** with the ask on, an agent on its own is asked before a write, a read by method runs, and board sync is lifted only for its board's tools; with it off, the write runs.
- **wasm_tool_invoker:**
  - off: a skill's write runs;
  - on with nothing to ask: refused with the reason;
  - on in a turn: routed durably to the owner;
  - no turn: refused, with no row.
- **router:** unattended asks reach the person, owner or admins (from #747, unchanged).
- **remote MCP:** with the ask on, a paired device's token lifts the defaults for a board's write, and a marked plain token is asked.
- **local-mcp:**
  - by default, and where asks cover another connector, a held call runs without asking;
  - on, a held call is asked and runs only on a yes;
  - on, a client that can't ask is refused with the off command, and the call doesn't run;
  - the setting reads `@connector_write` as every connector and narrowed patterns as theirs; an unreadable one asks about every connector; the CLI refuses an unknown connector and `--off` with `--connector`;
  - `held` and the elicitation answer table (from #747).
