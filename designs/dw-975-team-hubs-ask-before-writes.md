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
- **Desk's board sync is never held by the defaults.** It carries a change the person just made on their own board. `ToolGates.board_sync` is set for a remote MCP program caller: a paired device's token, or a linked hub's sync marked `BOARD_SYNC_CALLER`. `gate_with` turns it into `PolicyContext.board_sync`, but only for the board's own tools (`workforce_core::desk::syncs_a_board`, built over the `BOARD_SYNC_*` lists that also make the device surface). The engine skips its defaults for such a call, and the admin's rules still decide it. Because the mark is not a credential, its reach stops at those ticket tools.
- **WASM skills and workflow tool steps can't ask.** Their connector writes are refused on a team hub, in the invoker's existing words ("…which a skill cannot prompt for"), and the reason says an admin can allow them. This is what any ask already does there. A test pins it.

### 7. local-mcp applies `approval_requirement`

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
- **wasm_tool_invoker:** a skill's connector write on a team hub is refused with the plain reason.
- **skills:** every `definitions()` policy parses into a `RuleAction`.
- **local-mcp:**
  - `held` on stub tools;
  - the passthrough refuses a held call for a client without elicitation, and runs one with no requirement.
  - Stub tools only, so no real service is called.
- **desk:** `namespace()` still classes every former `NAMESPACES` entry the same.
