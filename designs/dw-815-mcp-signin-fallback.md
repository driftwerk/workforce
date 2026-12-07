# A per-person MCP sign-in falls back to the shared built-in tools, and the agent is told who is signed in (DW-815)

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

Code rules:
- No TODOs and no partial implementations.
- No comment that isn't strictly needed.
- No duplicated code.
- Every behaviour below has a test.

H = `crates/hub/src`.

## What happened

Patchwork installs HubSpot's MCP server (`mcp.hubspot.*`) with per-person OAuth: `binding: user`, `shadows: []`, `fallback_to_builtin: false`. Some staff sign in to it for more sensitive data. Everyone else is meant to use Patchwork's shared private-app access through the built-in `hubspot.*` tools.

From 27 Nov the agent started calling `mcp.hubspot.search_conversations` to read a ticket's email chain. For everyone who isn't signed in, that call fails with `no refresh token at vault path mcp/v1/hubspot/refresh_token`. The agent then often stops and tells the person the conversations tool "isn't authenticated", instead of reading the chain with the shared tools that work.

Four gaps let this happen.

1. **No routing.** `McpServerRegistry::shadow_plans` skips any server with no shadow patterns. The HubSpot preset has `shadows: &[]`, so its tools are offered to everyone, signed in or not.
2. **A lapsed sign-in counts as a sign-in.** When a refresh is refused with `invalid_grant`, `TokenStore::wrap_refresh_error` reports it, but the refresh token stays in the vault. `VaultCtx::token_present` only checks the token is there, so the person keeps being routed to a server that will always refuse them.
3. **The model isn't told the state.** A hidden tool's reason only reaches the model if it calls that tool. Nothing in the turn says who is signed in. So the model guesses, and misstates it.
4. **The warning doesn't say whose sign-in it was.** `MCP auth expired — operator should re-authorize` (H/mcp_servers/tool.rs) has no user, so operators can't tell who has lapsed.

## Decisions

### 1. One sign-in state, computed once per turn, from the same probe that decides visibility

Add to H/mcp_servers/access.rs:

```rust
pub enum SignIn { Active, Missing, Lapsed { since: DateTime<Utc> }, NoPerson }
```

`VaultCtx::sign_in(&probe, server_id) -> SignIn` replaces `token_present`:
- `NoPerson`: a `User` OAuth binding with no current identity (monitors, workflows, scheduler runs).
- `Lapsed { since }`: the binding's `lapsed_at` entry is present. See decision 3.
- `Active`: the refresh token is present.
- `Missing`: anything else.
- A `Pat` probe gives `Active` or `Missing` (`NoPerson` when the PAT path is per-user and there is no identity).
- A `Shared` OAuth binding never gives `NoPerson`.

`apply_plan` takes the `SignIn` value, and routes to the MCP only when it is `Active`. Both visibility and the per-turn note (decision 4) come from one function, `McpToolAccess::sign_ins() -> Vec<ServerSignIn>`, so the tool list and the note can never disagree. Each `ServerSignIn` holds `{ server_id, label, plan, state }`. `snapshot()` is `sign_ins()` folded through `apply_plan`.

Never fall back to a shared OAuth token for a `User` binding. A shared token carries the scopes of whoever consented, so layering it under the per-person lookup would give everyone that person's access. "Shared access" always means the built-in tools on the install's own key. Keep `UserAwareVault::for_user_strict` in `TokenStoreAuth` as it is, and add a test that a `User` binding with only `mcp/v1/<id>/refresh_token` present gives `Missing`.

### 2. Signed-in people keep the shared tools: `builtin_when_signed_in`

Extend the existing shadow grammar. Don't add a parallel one.
- `McpServerConfig` and `ShadowPlan` gain `builtin_when_signed_in: bool`, with `#[serde(default)]` = `false`. That keeps today's table for every persisted install.
- When it is `true`, an `Active` person keeps both sets of tools. Only the no-sign-in fallback hides anything, and what it hides is the MCP tools.

The table in the access.rs header becomes:

| sign-in | `fallback_to_builtin` | built-in registered | `builtin_when_signed_in` | result |
|---|---|---|---|---|
| Active | — | — | false | hide built-ins |
| Active | — | — | true | hide nothing |
| Missing / Lapsed / NoPerson | true | yes | — | hide MCP |
| Missing / Lapsed / NoPerson | true | no | — | hide built-ins (no fallback possible) |
| Missing / Lapsed / NoPerson | false | — | — | hide built-ins |

Each block reason is rendered from the `SignIn` value by one function, `block_reason(&ServerSignIn)`. Lapsed reasons include the date. No reason ever says a person is signed in unless the state is `Active`.

The HubSpot preset (H/mcp_servers/presets.rs) gets these settings:
- `shadows: &["hubspot_*"]`. Because `canon` maps dots and not hyphens, this matches `hubspot.api`, `hubspot.ticket_get` and the other built-ins, but not the `hubspot-triage.*` or `hubspot-login.*` skills.
- `fallback_to_builtin: true`
- `builtin_when_signed_in: true`

`Preset` carries the two booleans so that installs seeded from it copy them.

### 3. A refused refresh marks the sign-in as lapsed, and signing in again clears it

`TokenStore` gains a `lapsed_at` suffix through its `PathLayout`, giving `.../mcp/v1/<id>/lapsed_at` (Unix seconds).
- In `refresh_now`, a terminal `invalid_grant` (`OAuthError::Provider { code == "invalid_grant" }`) writes `lapsed_at` before returning the existing wrapped error.
- Transport failures and other provider errors don't mark the sign-in lapsed. They can recur and aren't the person's sign-in.
- A successful token save clears `lapsed_at`, both in `persist_tokens` (H/mcp_servers/manager.rs, the authorise callback) and in `TokenStore`'s rotation write. Signing in again therefore restores `Active` at once.
- Add `lapsed_at` to `purge_oauth_tokens`'s `TOKEN_SUFFIXES`.

The tokens themselves are not deleted. The record of who was signed in, and when it lapsed, stays for the note and for operators.

### 4. The turn tells the agent the real state

H/turn_loop/mod.rs adds a `## Sign-ins` section to `turn_context`. That is the per-turn block that leads the task message, not the cached prefix, so a per-person line never breaks the prompt cache. There is one line per server that has a shadow plan, rendered from `sign_ins()` by `render_sign_ins(&[ServerSignIn], person: Option<&str>) -> Option<String>`:
- **Active:** "`<Label>` MCP (`mcp.<id>.*`): <person> is signed in; these tools use their own `<Label>` access." With `builtin_when_signed_in`, add: "The shared `<patterns>` tools are also available."
- **Missing:** "`<Label>` MCP: <person> is not signed in, so `mcp.<id>.*` are not available this turn. Use the shared `<patterns>` tools (the organisation's shared access). They can sign in from Settings → MCP Servers."
- **Lapsed:** the same as Missing, except "their sign-in lapsed on <date>".
- **NoPerson:** "`<Label>` MCP: no person is on this turn, so only the shared `<patterns>` tools are available."

The section ends with one sentence: "State only what is listed here about who is signed in."

There is no section when no server has a shadow plan. The person's name comes from the identity already resolved for the turn. A missing name renders as "this person", never as an id.

### 5. A call refused mid-turn says the same thing

A sign-in can lapse between the snapshot and the call. In H/mcp_servers/tool.rs, when an auth error comes back from a server that has a shadow plan, the tool result is the `block_reason` for the state the error implies:
- `Lapsed` when the error is an `invalid_grant`.
- `Missing` otherwise.

It names the shared tools to use instead. The next round's snapshot then hides the MCP tools, through decision 3. Servers with no shadow plan keep the current error text.

The warning becomes `MCP sign-in not active — person must sign in again`, with fields:
- `server`
- `user` (the identity id; never a token or path value)
- `state` (`missing` | `lapsed`)

### 6. Existing installs

The preset change only seeds new installs. Patchwork's three installs (`bernard`, `lattice`, `candy`) are moved to the new settings with `mcp.update` after the release: given `shadows`, `fallback_to_builtin` or `builtin_when_signed_in`, it runs `McpServerManager::set_shadow_settings`, which patches only those fields of the stored config and swaps the running server's plan in place. Nothing respawns, so the server stays up with no person in scope, its `tools_allow`/`tools_deny` are kept, and every token stays: only `uninstall(.., purge_tokens = true)` purges. No migration rewrites persisted configs, because an operator who chose `fallback_to_builtin = false` keeps it.

## Not changed

- `TokenStoreAuth` stays strict per person (decision 1).
- `hubspot-triage` and `hubspot-login` are skills on the shared key and aren't shadowed.
- `failed_tools` notices are unchanged.

## Tests

H/mcp_servers/access.rs:
- `sign_in` gives `Active`, `Missing`, `Lapsed` and `NoPerson` for a `User` binding. It gives `Active` and `Missing` for a `Shared` binding and for a PAT.
- A `User` binding with only the shared token present is `Missing`.
- Every row of the table above, including `builtin_when_signed_in` both ways.
- `hubspot_*` hides `hubspot.api` and `hubspot.ticket_get` but not `hubspot-triage.fetch_ticket`.
- A lapsed reason contains the date, and no reason other than `Active` says "signed in".

`crates/oauth-client/src/token_store.rs`:
- `invalid_grant` writes `lapsed_at` and still returns the wrapped error.
- A transport error and a non-`invalid_grant` provider error write nothing.
- A rotation write clears `lapsed_at`.

H/mcp_servers/manager.rs:
- `persist_tokens` clears `lapsed_at`.
- `purge_oauth_tokens` removes it.
- `update` with new shadow fields keeps every `users/*/mcp/v1/<id>/*` entry.

H/turn_loop: `render_sign_ins`:
- One line per state.
- The person's name is used, and "this person" when there is no name.
- `None` when there are no plans.
- A turn's `turn_context` carries the section, and the stable prompt is byte-identical for two people with different states. That is the cache guard.

H/mcp_servers/tool.rs: an auth error on a server with a plan returns the state's reason naming the shared tools, and logs `user` and `state`. An auth error on a server with no plan keeps today's text.

Presets: the HubSpot preset carries the three settings, and an install seeded from it persists them.
