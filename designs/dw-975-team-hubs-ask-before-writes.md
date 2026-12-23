# DW-975: hubs other than Desk ask before a connector writes

## Brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## The decision

- On a hub without `[desk]` (a team or server hub, such as the Driftwerk team hub), an agent's connector **writes** ask first by default. That covers FreeAgent, Linear, Jira, HubSpot, GitHub, Slack posts, email sends and every other built-in adapter.
- **Reads** never ask.
- The local Desk hub keeps its behaviour. There, Desk's computer gate and each agent's access level decide connector calls, and Chrome stays open to all of the hub's users.
- An admin loosens the ask with the existing policy grammar: per connector, per tool, per agent, or for the hub as a whole.
- Asks go through the existing routes: the agent's chat, the boss chat for work with no chat behind it (DW-968), and Slack or the web UI. They show on the grouped cards (DW-970) with a plain-words reason.

## Facts the design rests on

1. **Agents act on their own by default.** `[sentinel] asks` defaults to `dangerous`, and DW prod doesn't set it.
   - Such an agent skips a tool's own `Requirement::Default`.
   - `apply_cascade_gate` drops the hub's system rules (`@destructive`) for such an agent.
   - So the ask can't be built on either of those. A **policy** decision does hold for an agent on its own.
2. **`approval_requirement` can only tighten.** `combine_with_tool_requirement` has no Allow arm, so an admin could never lift an ask built on it.
3. **The cascade can't lift a system rule.** It folds admin rules most-restrictively. It is also skipped when no person is in scope.
4. **Constitutional rules shadow the operator's YAML.** The built-in `*` allow is one of them (`PolicyEngine::new` marks every file rule constitutional). So a constitutional ask could not be overridden.
5. **Runtime policy rules aren't shared.** Rules added through `/api/policy/rules` live in one replica's memory and are lost on restart. The policy file is the same on every replica.
6. **The hub's kind comes from config.** Some paths (`monitor/invoke.rs`, `remote_mcp`) build gates with no computer gate even on a Desk hub. So `computer_gate.is_none()` can't tell the hub's kind.

## Design

### 1. A defaults tier in the policy engine

`PolicyEngine` gains a third tier, `defaults: Vec<PolicyRule>`, set at construction with `with_defaults(rules)`. Its rules are **fallbacks**: they decide a call only where no rule names it.

`evaluate` keeps its first-match order (constitutional rules, then mutable ones) and changes in exactly one case:

- **The case:** the first match is the catch-all `*`, and no rule in any tier whose scope matches names the call. A rule "names" a call when its pattern isn't `*`: an exact tool, a `prefix.*`, or a class such as `@destructive` or `@connector_write`.
- **What happens:** the decision becomes the most restrictive of the catch-all's own decision and every default that matches, ordered Allow < Ask < AlwaysAsk < Deny.
- **What follows from that:**
  - A catch-all deny stays a deny.
  - Defaults can never open a tool, since a call no rule matches is still denied.
  - Any rule that names the call, an Allow included, takes the call out of the defaults' hands.
- **The response:** when a default tightens the decision, `matched_rule` names that default. An Ask from defaults reads `PolicyDecision::RequireApproval { reason: DEFAULT_ASK, allow_save_allow: false }`, where `DEFAULT_ASK` is plain words:

  > "This hub asks before an agent changes anything in a connected service. An admin can let it go ahead without asking."

  `allow_save_allow` is false because a person's saved "Always allow" doesn't reach the policy engine, so offering it would promise something the hub can't keep.

Private helpers keep `evaluate` a single expression over iterators: `matches(rule, request)` for the pattern (with `@connector_write` read per call) and the scope, `names(rule)`, and `restrictiveness(decision)`, which orders Allow, an ask that offers Always-Allow, one that doesn't, and Deny.

### 2. One classifier for connector writes, in `workforce-core`

New module `workforce_core::connector`:

- `ADAPTERS`: every built-in adapter's `tool_prefix`. It moves here from the connector half of Desk's `NAMESPACES`.
- `reaches_a_service(tool)`: an adapter's tool, other than a browser's and the adapters' own setup and state tools (`OWN`: `google.setup`, `slack.connect`, `slack.user_token_set`, `email.sort_rule_save`, `github.clone` and the like), which never change the service.
- `is_read` and `reads_only`, with their word lists (`WRITES`, `READS`, `NAMED`), move here unchanged from `workforce_common::connector_binding`. `connector_binding` re-exports them, so no caller changes.
- `pub fn writes(tool: &str, said: Option<bool>) -> bool`:
  - `false` unless `reaches_a_service(tool)`. Browsing (`browser`, `obscura`) is automation's tool, and Chrome on Desk is decided by Desk;
  - otherwise the call's own word (`said`) when it gave one, else `!is_read(tool)`.

Desk's `namespace()` reads `ADAPTERS`, plus its own `connections` setup namespace, in place of the connector half of `NAMESPACES`. Then there is one list. `NAMESPACES` becomes `COMPUTER` (the computer namespaces) and stays private.

The agent's own setup and state never fall in the class: `connections.*`, `vault.*`, `mcp.*`, `skill.*`, `system.*` and the rest aren't adapters.

### 3. `@connector_write`, a pattern in the existing grammar

- `workforce_policy::rules::CONNECTOR_WRITE_PATTERN = "@connector_write"`.
- `tool_matches` matches it by name: `connector::writes(tool, None)`. The cascade and approval routing share that matcher, so the pattern means the same there.
- The engine matches it per call: `connector::writes(tool, request.context.writes)`.
- `cascade::pattern_specificity` ranks it with `@destructive`.

`PolicyContext` gains `#[serde(default)] pub writes: Option<bool>`: what this call does, as its tool says. One helper, `dispatch::policy_request(agent, team, role, tools, tool_name, input)`, builds every `PolicyRequest` the runtime makes. That covers `gate_with`, `chat.rs`, `Runner::denied_now` and the WASM tool invoker, so none of them duplicates the construction. It fills `writes` from the live tool:

- `approval_requirement_for(input)` is set: the call writes;
- else `effect(input)` is `Effect::Connector { write }`: as it says. This is how `freeagent.api` and `linear.api` tell a `GET` from a write;
- else `reach(input)` is `Reads` or `Stays`: the call doesn't write to the service;
- else `None`: decided by name.

### 4. The hub installs the defaults off Desk

`load_policy(config)` ends in `.with_defaults(hub_defaults(config))`. `hub_defaults` is empty when `config.desk.enabled`, so Desk's decisions are unchanged byte for byte. Otherwise it holds:

1. **Every compiled-in adapter's `default_policies`**, from a new `workforce_skills::adapters::definitions()`, made global-scope `PolicyRule`s named `skill:<skill>:<tool>`.
   - They are loaded without conditions, as `worker_read`'s rules are, because the engine is built once at boot and isn't rebuilt on hot reload.
   - A policy whose action doesn't parse is a bug in the adapter. A test over `definitions()` pins that every one parses.
2. **`{ name: "connector-writes-ask", scope: global, tool: "@connector_write", action: ask }`**.

Skill `allow` entries are harmless under the most-restrictive fold. Their `require_approval` entries add asks the class may not cover, for example a named read that an adapter holds.

### 5. What admins write

All of these go in the operator's policy file (`hub.policy_path` or `policies/default.yaml`). Every replica reads the same file:

```yaml
- { name: linear-free, scope: global, tool: "linear.*", action: allow }            # one connector
- { name: comments-free, scope: global, tool: "jira.add_comment", action: allow }   # one tool
- { name: bot-free, scope: { agent: "bot" }, tool: "@connector_write", action: allow }  # one agent
- { name: hub-free, scope: global, tool: "@connector_write", action: allow }        # the whole hub
```

A runtime `/api/policy/rules` allow also names the call and lifts the default, but only on the replica that took it until a restart, as for every runtime rule today (fact 5). The docs say the file is the durable route. `docs/POLICY_ENGINE.md` documents the defaults tier and `@connector_write`.

### 6. Who is asked, and what stays as it is

- **Routes are unchanged.** A `RequireApproval` from policy already travels each existing route: the turn's prompt, mcp_gate's routed ask, the boss chat for unattended work (DW-968), Slack and the web UI. It is parked for a remote caller.
- **An agent on its own is still asked,** because policy decisions aren't lifted by `on_its_own`.
- **Act fully:** an agent at Act fully keeps its own rules. Act fully exists only with a computer gate, which only a Desk hub has, and a Desk hub has no defaults. Nothing more is needed.
- **Desk's board sync is never held by the defaults.** It carries a change the person just made on their own board. `ToolGates.board_sync` is set only for a remote MCP caller under a **paired device's token** (`caller.as_member`, an authenticated fact: Desk mints its sync tokens through `/api/me/remote-mcp-tokens/desk`). The `BOARD_SYNC_CALLER` query mark is no credential: it still only offers a program the file-byte readers and lifts nothing. `gate_with` turns the flag into `PolicyContext.defaults_lifted = BoardSync`, only for the board's own tools (`workforce_core::desk::syncs_a_board`). A board linked with a pasted personal token is asked like any client; Desk already reads the parked answer as `RemoteError::Waiting` and says the change is held for the person's approval.
- **Unattended work always reaches a person.** On a hub without Desk (`HubApprovalRouter::routing_unattended_runs`, set from `!desk.enabled`), `route` treats a turn as unattended when the agent acts on its own *or* a run source is set (job, monitor, workflow, heartbeat, wake, resume, skill); a Desk hub keeps only the first, as before. Such a turn's self-serve ask, which before was an instant "Approval required" error nobody saw, is routed durably to the person it runs as, else the agent's owner, else the hub's active admins (logged when there is nobody), on `[sentinel] ask_ttl_minutes`, kept reminded and on the floor at once. Delivery is DW-968's: the boss chat through a boss link, Slack, Desk's floor. This applies to every unattended ask on such a hub, not only the defaults': no ask of unattended work there is refused unseen. Desk hubs are untouched.
- **Don't ask again today for a system job.** The router's trust lookup keys on the one person the decision asks (`asked_alone`), and `trust::offered` lets the sole approver trust a system requester's asks, so a job running as no one can be trusted by its owner.
- **WASM skills ask through the same route.** The invoker's policy ask goes through `route_approval` under the turn's carried context (the WASM engine re-applies it across `spawn_blocking`), with a `RunKind::Skill` source when no job or monitor is in scope. A person's trust runs it; a routed ask is handed to delivery (`Approvals { router, registry }`) and the skill is told it waits; on approval the agent's turn resumes and pre-executes that one call (the skill's own remaining logic doesn't run again). A workflow's tool step has no session to resume, so `route_approval` self-serves and the call is refused in plain words with its remedy, logged in `sentinel.audit`, and shown on the workflow's failure card. A post off Desk the surface gate asks about stays refused as before.

#### Existing setups

Rule: **work that already carries a person's say keeps running; anything set up after the hub began asking first asks.**

- A scheduled job's record gains `approved_writes`, serde-defaulted to `true` when absent, so every job stored before this change reads as approved by its creator. Every job made since is written `false`; an edit to its tools sets it `false`. A cadence the hub's code registers (`upsert_job`, `ensure_job`) is written `true`. `ScheduledJob::writes_approved_by()` is, for an approved job, its creator, else `scheduler`; `None` for any other. No migration and no date: the record itself says whether it predates the change, on every replica.
- The scheduler carries it on the run's `RunSource.writes_approved_by` (also copied onto approval rows and resumes); `dispatch::policy_request` maps it to `PolicyContext.defaults_lifted = ApprovedBy(who)`.
- The engine skips only its defaults for a lifted call and keeps an audit line; an admin's naming rule (an `@connector_write ask` included) still decides, so the standing is revocable.
- Monitors, workflows and heartbeat checks record no creator: they ask the owner as above until an admin names them in the policy file.

### Runtime rules

Rules from `/api/policy/rules` and approved proposals reach only the default agent of the process that took them, until it restarts. Replicating them means a shared store and a per-service sync, out of scope; the answers carry `reach` saying so, and the docs send admins to a policy file named by `hub.policy_path` (the prod image ships no `policies/default.yaml`).

## 7. local-mcp applies `approval_requirement`

local-mcp ran adapter tools straight through. Now:

- **A pure check.** `fn held(tool: &dyn Tool, input: &Value) -> Option<String>` returns `tool.approval_requirement_for(input)`.
- **Ask the person.** When a call is held, the passthrough asks them through MCP elicitation (rmcp's `elicitation` feature, taking `Peer<RoleServer>`). The message gives the reason and the call in words: `approval_view(...).one_line()` if that exists, else the tool name and its key arguments. The form is a single "approve" checkbox:
  - accepted and ticked: the call runs;
  - declined, cancelled, unticked or timed out: refused with "You didn't approve …";
  - a client that doesn't support elicitation: refused with a plain sentence that the tool needs a person's approval and this client can't ask for it.
- **Never silent.** Nothing held ever runs without that answer.

`skill default_policies` are wired by section 4.

## Edge cases

- **No policy file:** the built-in `*` allow is the catch-all, so the defaults apply. This is DW prod.
- **An operator file without `*`:** a call no rule matches stays denied, and defaults never open it.
- **A file with `* deny priority 100` and `linear.* allow`:** `linear.*` names the call, so the catch-all deny decides it. That is today's order.
- **An agent-scoped `*` allow:** it names no tool, so the defaults still apply. The per-agent switch is `@connector_write`.
- **A tool's own `approval_requirement` together with a default ask:** policy's reason is kept and Always-Allow stays withdrawn (`combine_with_tool_requirement`).
- **Money tools:** `moves_money` still asks independently. A default ask only adds the same prompt.
- **`freeagent.api` with GET on a team hub:** it runs, because its effect says it reads. With POST, it asks.
- **A board sync that calls a tool outside its board's lists** (`freeagent.api`, `jira.delete_issue`): it is asked, like any other caller.
- **Two or more replicas:** the defaults are built from config at boot. There is no state and no migration.

## Code rules

- No todos or partial implementations. Every path above ships complete, with its tests.
- No comments beyond what is absolutely needed. No duplicated code: one connector list, one classifier, one `PolicyRequest` builder, one fold.

## Tests

- **policy-engine:**
  - defaults decide only under a catch-all;
  - a naming rule (exact, prefix, class, agent-scoped class), an Allow included, wins over them;
  - a catch-all deny stays;
  - no match stays denied;
  - the fold is most-restrictive;
  - the per-call `writes` hint flips `@connector_write` both ways;
  - the default ask's reason is `DEFAULT_ASK` with no Always-Allow.
- **core::connector:** `writes` across adapters, reads, browsing, setup namespaces and the `said` override. Moved `is_read` tests stay green.
- **hub (`composed_tests`):**
  - a team-hub `load_policy` asks for `linear.issue_create`, `freeagent.invoice_create` and `slack.post_message`, and lets `linear.issue_get` run;
  - a Desk-hub `load_policy` decides a sample (Linear delete, Datadog write, Postmark send, Linear create) exactly as an engine without defaults does;
  - an admin file's `linear.*`, per-tool and agent-scoped `@connector_write` allows each lift the ask;
  - setup tools (`connections.*`, `vault.set`) never ask.
- **agent-runtime dispatch:**
  - on a team-hub engine, an agent acting on its own is asked before a connector write;
  - `freeagent.api`-style per-call reads run.
- **wasm_tool_invoker:** in a turn, a skill's connector write is routed to the agent's owner as a durable row from the skill; where nothing can resume it, it is refused with the plain reason.
- **approvals router:** a job's ask reaches its person, the agent's owner, else the active admins, whatever the agent asks about first; only with nobody is it asked as before; the runner writes the row kept reminded with the job as its source; an owner's trust stands in on a system job's call; `trust::offered` offers it for a system job's ask.
- **remote MCP:** a paired device's token lifts the defaults for a board's own write; a plain token with the board-sync mark is still asked.
- **scheduler:** a job record from before the change carries its creator's say, one made since doesn't, a code cadence carries the scheduler's, and a tools edit drops it; dispatch runs such a job's write and asks for a new job's.
- **skills:** every `definitions()` policy parses into a `RuleAction`.
- **local-mcp:**
  - `held` on stub tools;
  - the passthrough refuses a held call for a client without elicitation, and runs one with no requirement.
  - Stub tools only, so no real service is called.
- **desk:** `namespace()` still classes every former `NAMESPACES` entry the same.
