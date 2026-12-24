# Policy Engine

The policy engine controls what tools agents are allowed to use. Every tool invocation is evaluated against a set of rules before execution. If no rule matches, the action is **denied by default** — this is a whitelist model.

## Decisions

Every policy evaluation results in one of three decisions:

- **Allow** — The tool call proceeds normally.
- **Deny** — The tool call is blocked. The agent receives an error message with the reason.
- **Require Approval** — The tool call runs only once a human approves it. It is refused if they deny it, nobody answers in time, or there is nobody to ask. This is the human-in-the-loop mechanism for sensitive operations.

## Rules

Rules are defined in YAML files. Each rule has:

| Field | Required | Description |
|---|---|---|
| `name` | Yes | Human-readable name for logging and debugging |
| `scope` | Yes | Who this rule applies to (see [Scopes](#scopes)) |
| `tool` | Yes | Tool name pattern to match (see [Tool Patterns](#tool-patterns)) |
| `action` | Yes | `allow`, `deny`, or `require_approval` |
| `conditions` | No | Fine-grained parameter checks (see [Conditions](#conditions)) |
| `priority` | No | Integer, higher = evaluated first. Default: `0` |

### Example

```yaml
rules:
  # Allow all filesystem operations globally
  - name: "allow-filesystem"
    scope: global
    tool: "filesystem.*"
    action: allow

  # Deny shell execution by default
  - name: "deny-exec"
    scope: global
    tool: "exec.*"
    action: deny

  # But allow exec for the trusted-dev agent
  - name: "allow-exec-for-trusted"
    scope:
      agent: "trusted-dev"
    tool: "exec.*"
    action: allow

  # Require human approval before sending email
  - name: "approve-email"
    scope: global
    tool: "email.send"
    action: require_approval
```

## Tool Patterns

Tool names follow a `category.action` convention. Patterns support:

| Pattern | Matches |
|---|---|
| `filesystem.read` | Exactly `filesystem.read` |
| `filesystem.*` | Any tool starting with `filesystem.` (read, write, edit, list) |
| `@destructive` | Any tool whose name deletes, removes or destroys |
| `@connector_write` | Any call that writes to a connected service (Linear, Jira, FreeAgent, HubSpot, GitHub, Slack, email, …): what the call's tool says it does, else what its name reads as. Browsing, reads and the agent's own setup never match |
| `@connector_write:freeagent` | The same, narrowed to one connector, named as its tools begin (`freeagent`, `email`, `linear`, …). A rule naming a connector the hub doesn't know is left out, said in the hub's log and on its Policy page with the names it knows, and the rest of the file holds |
| `*` | All tools |

## Asking Before Connector Writes (off by default)

Out of the box, no hub asks before an agent writes to a connected service. Agents create Linear issues, send email or raise FreeAgent invoices exactly as their rules and access levels allow. Nothing changes for any hub or agent until an admin turns the ask on.

### Turning it on

An admin turns it on in the hub's policy file, under `defaults:`. The file is the one `hub.policy_path` names, or `policies/default.yaml` from the hub's working directory, and every replica reads it. Each default is an ordinary rule. Scope it to the whole hub or to one agent, and pick every connector or one:

```yaml
rules:
  - { name: allow-all, scope: global, tool: "*", action: allow }
defaults:
  # The whole hub: every agent, every connector
  - { name: ask-writes, scope: global, tool: "@connector_write", action: ask }
  # One agent, every connector
  - { name: bookkeeper-asks, scope: { agent: "bookkeeper" }, tool: "@connector_write", action: ask }
  # Only FreeAgent and email, for every agent
  - { name: books-ask, scope: global, tool: "@connector_write:freeagent", action: ask }
  - { name: mail-asks, scope: global, tool: "@connector_write:email", action: ask }
  # One agent, one connector
  - { name: bot-books, scope: { agent: "bot" }, tool: "@connector_write:freeagent", action: ask }
```

A hub with no policy file allows everything except its built-in rules. To turn the ask on there, create a file like the one above, keeping the `allow-all` rule, and point `hub.policy_path` at it. Remove the defaults to turn the ask off again. The file is read when the hub starts.

### What it does

- **Asks before writes only.** Reads, browsing and the agent's own setup (`connections.*`, `vault.*`, a connector's setup tools) never ask.
- **Holds each connector's own suggested approvals.** Every built-in connector a default covers also holds the calls it suggests a person approve, for the same agents.
- **A default is a fallback.** It decides only a call that no rule names: when the first rule a call matches is the catch-all `*`, the stricter of that rule and the defaults decides. A default never opens a call that no rule allows. Any rule that names the call, an `allow` included, overrides the defaults, so an admin can still let one connector, tool or agent go ahead:

  ```yaml
  rules:
    - { name: allow-all, scope: global, tool: "*", action: allow }
    - { name: linear-free, scope: global, tool: "linear.*", action: allow }
    - { name: bot-free, scope: { agent: "bot" }, tool: "@connector_write", action: allow }
  ```

- **Says why in plain words.** The person reads: "This hub asks before an agent changes anything in a connected service. An admin can let it go ahead without asking." "Always allow" isn't offered, because the policy file decides.
- **Reaches the person on the usual routes:** the agent's chat, the boss chat for work with no chat behind it, Slack, or the web UI. An agent that acts on its own is asked too.
- **Leaves Desk's board sync alone.** Desk's board sync, calling its board's own tools under a paired device's token, is never held by the defaults. The `caller=desk-board-sync` query mark is no credential and lifts nothing. A board linked with a pasted personal token is asked like any other client, and Desk says the change is held for the person's approval.

## local-mcp Asks (off by default)

`workforce-local-mcp`, the Claude Code and Codex plugin server, runs every connector call it is given, as it always has. Nothing is asked and nothing is refused until the person running it turns its asks on:

```bash
workforce-local-mcp config asks                                        # every connector
workforce-local-mcp config asks --connector linear --connector xero    # only these
workforce-local-mcp config asks --off                                  # stop asking
```

The setting is kept with local-mcp's credentials, in the hub's own patterns (`@connector_write`, `@connector_write:linear`). `config show` says what it is, and the server reads it when it starts. It asks only about the calls a connector's tool holds for a person, such as a Linear delete, a bulk label change or some email-manage tools, not before every write the way the hub's `@connector_write` default does.

Once on, a held call is asked through MCP elicitation and runs only on a ticked yes within ten minutes. A client that can't ask is told so, with the command that turns the asks off, and the call doesn't run.

## Asks From Unattended Work and Skills

These hold for every ask, whether it comes from the defaults above or from any other rule, and whatever the defaults say.

**Unattended work asks a person, never refuses on the spot.** On a hub without `[desk]`, a job, monitor, workflow, heartbeat or other run nobody sits in on asks durably. It asks the person it runs as, else the agent's owner, else the hub's active admins. The ask shows on the grouped approval card in their boss chat, in Slack and in Desk's Needs you. It is kept reminded, and waits `[sentinel] ask_ttl_minutes` (240 by default) before it is declined and the run is told so. "Don't ask again today" is offered to the one person asked, including the owner of a system job, for calls whose connector declares them undoable. A Desk hub routes unattended work as before: its own unattended Desk runs go to their person, and an agent acting on its own asks its person or owner.

**WASM skills ask too.** When policy asks about a skill's call, it is asked the same way, as from "the skill “name”" when no job or monitor runs it, and the skill is told it waits. Once approved, the agent's turn resumes and runs that one call; the rest of the skill's logic does not run again. A workflow's tool step has no turn to resume, so there the call is refused in plain words and logged. The step fails with those words on the workflow's failure card, and where the hub runs Desk the person also gets a Needs you item saying what didn't run and how to let it. An admin's rule lifts it.

**Runtime rules.** A rule added through `/api/policy/rules` (or an approved proposal) holds only on the default agent of the hub process that took it, and only until that process restarts; the answer says so in `reach`. Use a policy file for any rule meant to last.

### Built-in Tools

Run `workforce tools` to list all available tools. The current built-in set:

| Tool | Description |
|---|---|
| `exec.run` | Execute shell commands |
| `filesystem.read` | Read file contents (with optional offset/limit) |
| `filesystem.write` | Create or overwrite files |
| `filesystem.edit` | Make precise edits to existing files |
| `filesystem.list` | List directory contents |
| `memory_search` | Search across memory files and vector store |
| `memory` | Store, recall, and manage memories (requires Weaviate) |
| `scheduler` | Create, list, and remove scheduled jobs (requires serve mode) |

Custom tools added via skills or plugins follow the same naming convention and are subject to the same policy rules.

## Scopes

Scopes determine who a rule applies to. There are four levels, from broadest to most specific:

| Scope | Specificity | YAML Syntax | Description |
|---|---|---|---|
| Global | 0 | `scope: global` | Applies to all agents |
| Team | 1 | `scope: { team: "backend-dev" }` | Applies to agents in a specific team |
| Role | 2 | `scope: { role: "developer" }` | Applies to agents with a specific role |
| Agent | 3 | `scope: { agent: "trusted-dev" }` | Applies to a single agent by ID |

### Scope Composition

Rules are evaluated in order of **priority first**, then **specificity**. The first matching rule wins.

This means:
- An agent-specific rule overrides a team rule, which overrides a global rule (when priorities are equal).
- A high-priority global rule can override an agent-specific rule (when the global rule has higher priority).

```yaml
rules:
  # Global: deny dangerous tools for everyone
  - name: "global-deny-dangerous"
    scope: global
    tool: "dangerous.*"
    action: deny

  # Agent-specific: allow dangerous tools for admin
  # (wins over global because higher specificity, same priority)
  - name: "admin-allow-dangerous"
    scope:
      agent: "admin"
    tool: "dangerous.*"
    action: allow
```

To make a global rule **override** more specific rules, give it a higher priority:

```yaml
rules:
  # This ALWAYS wins because priority 100 > default 0
  - name: "absolute-deny"
    scope: global
    tool: "nuclear.*"
    action: deny
    priority: 100

  # This won't help — the high-priority global rule is checked first
  - name: "admin-allow-nuclear"
    scope:
      agent: "admin"
    tool: "nuclear.*"
    action: allow
    priority: 0
```

## Conditions

Conditions allow rules to inspect the **parameters** of a tool call for fine-grained control. Each condition checks a field in the tool's input against a value using an operator.

| Field | Description |
|---|---|
| `field` | Path to the parameter (supports dot-notation for nested fields) |
| `operator` | Comparison operator (see below) |
| `value` | Value to compare against |
| `action` | Decision if this condition matches (`allow`, `deny`, `require_approval`) |

### Operators

| Operator | Description | Value Type |
|---|---|---|
| `equals` | Exact match | Any JSON value |
| `not_equals` | Not equal | Any JSON value |
| `starts_with` | String prefix match | String |
| `contains` | String substring match | String |
| `in` | Value is in a list | Array |
| `not_in` | Value is not in a list | Array |
| `less_than` | Numeric comparison | Number |
| `greater_than` | Numeric comparison | Number |

### How Conditions Work

1. The engine finds the first matching rule (by tool pattern, scope, priority).
2. If the rule has conditions, each condition is evaluated in order against the tool's parameters.
3. If a condition matches, **its** action is used (not the rule's default action).
4. If no condition matches, the **rule's default action** is used.

This lets you create rules where the default is restrictive but specific parameter values are allowed (or vice versa).

### Examples

**Allow filesystem writes only within the workspace:**

```yaml
rules:
  - name: "restrict-writes-to-workspace"
    scope: global
    tool: "filesystem.write"
    action: deny                          # Default: deny writes
    conditions:
      - field: "path"
        operator: starts_with
        value: "/workspace"
        action: allow                     # But allow if path is in /workspace
```

**Auto-approve small expenses, require approval for large ones:**

```yaml
rules:
  - name: "expense-approval"
    scope: global
    tool: "expenses.submit"
    action: require_approval              # Default: need approval
    conditions:
      - field: "amount"
        operator: less_than
        value: 50
        action: allow                     # Under $50: auto-approve
```

**Allow emails to known recipients, require approval for unknown:**

```yaml
rules:
  - name: "email-allowlist"
    scope: global
    tool: "email.send"
    action: require_approval              # Default: require approval
    conditions:
      - field: "recipient"
        operator: in
        value: ["alice@example.com", "bob@example.com"]
        action: allow                     # Known recipients: allow
```

**Nested field access (dot-notation):**

```yaml
rules:
  - name: "restrict-api-domain"
    scope: global
    tool: "api.call"
    action: deny
    conditions:
      - field: "target.domain"
        operator: equals
        value: "internal.example.com"
        action: allow
```

This would match parameters like `{"target": {"domain": "internal.example.com"}}`.

## Default Behaviour

If **no rule matches** a tool invocation, the policy engine returns **Deny** with the message:

> No policy rule matches tool '{tool}' for agent '{agent_id}'

This means every tool must be explicitly allowed by at least one rule. The `workforce init` command creates a default policy at `policies/default.yaml` that allows all tools:

```yaml
rules:
  - name: "allow-all"
    scope: global
    tool: "*"
    action: allow
```

Replace this with more specific rules as you lock things down.

## Loading Policies

Policies can be loaded from:

1. **CLI flag:** `workforce run --policy policies/strict.yaml "do something"`
2. **YAML string:** `PolicyEngine::from_yaml(yaml_str)`
3. **File path:** `PolicyConfig::from_file("policies/default.yaml")`

When no policy file is specified, the CLI defaults to allowing all tools.

## Evaluation Flow

```
Tool invocation
       │
       ▼
Sort rules by priority (desc), then specificity (desc)
       │
       ▼
Find first rule where:
  ├─ Tool pattern matches
  └─ Scope matches (global / team / role / agent)
       │
       ├─ No rule found → DENY (default)
       │
       ▼
  Rule has conditions?
       │
       ├─ No → Use rule's action
       │
       ▼
  Evaluate conditions in order:
       │
       ├─ Condition matches → Use condition's action
       │
       └─ No condition matches → Use rule's action
       │
       ▼
  Return: Allow / Deny / RequireApproval
```

## Logging

Every evaluation is logged via `tracing` with:
- Agent ID
- Tool name
- Matched rule name (or "default deny")
- Decision
- Evaluation time (microseconds)

This makes it easy to audit what happened and why.
