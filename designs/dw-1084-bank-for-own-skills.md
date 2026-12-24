# A skill the person owns reads their bank, once they allow it with one click (DW-1084)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Rules for the implementation

- No TODOs and no partial implementations: the hub and Desk halves ship whole, with their tests.
- No comments but the ones a reader truly needs. Doc comments follow the codebase's plain-words style.
- No duplicated logic:
  - one pure rule says whether a skill may hold a bank grant (`skill_bank::standing`);
  - one gate says whether a skill's bank read may run now (`skill_bank::authorize`);
  - one task-local scope in the bank adapter refuses unticked accounts;
  - one taint in the WASM host stops what a skill read from leaving the invocation.
- Functional style, as the code around it: pure rules (`standing`, `Granted::keeps`, `skill_refusal`), with effects at the edges (the Postgres store, the HTTP routes, the invoker).
- Grants live in Postgres, per person, in their own schema (`skill_bank`). Every call reads them, with no cache, so a revoke holds at once on every replica. The migration is a new directory, additive only. It takes no library number: library V004 and V005 are pending elsewhere.

## Today

Two checks keep `bank.*` away from every skill (DW-719):
- `workforce_wasm_runtime::manifest::is_denied_tool` refuses a `[[permissions]]` entry naming `bank.*`, at parse time and again at invoke time.
- The hub invoker refuses it a third time.

So no unattended skill of the person's own can read their bank. A monthly expenses CSV is the case in hand.

## What changes, in one picture

```
agent ── wasm_skill.ask_grant{skill} ──▶ grant::raise ──▶ approval row "skill_grant.ask" (reads_bank)
                                                               │ (no account names in it)
Desk card ── GET  /api/approvals/{id}/bank ──▶ the person's accounts, live (paired Desk only)
          └─ POST /api/approvals/{id}/bank {accounts} ──▶ claim first-wins ─▶ tools grant (vault)
                                                                          └▶ bank grant (Postgres)
skill ── wf_tool_invoke bank.transactions ──▶ host (taint) ──▶ HubSkillToolInvoker
           ──▶ skill_bank::authorize (place, standing, grant, build)
           ──▶ bank::scope::within(granted) ──▶ bank tool refuses unticked accounts before the call
           ──▶ audit (metadata) ──▶ host marks the run sealed {bank}
Settings → Connections → Bank ── GET/DELETE /api/desk/bank/skills ──▶ list / revoke
```

## 1. Who may ask: `skill_bank::standing`

A pure function over the installed record and the person:

```rust
pub enum Unfit { NotTheirs, Reaches, Transferred, FromElsewhere }
pub fn standing(skill: &InstalledWasmSkill, person: &str) -> Result<(), Unfit>
```

It holds only when all of these hold:

- `owner == Some(person)`;
- `visibility == Private` and `shares` is empty;
- `!transferred`;
- `source` does not start with `github:`, `catalog:` or `import:`.

That last rule means the skill was built or installed from the person's own workspace, not from a catalog, a repository or someone's export.

`InstalledWasmSkill` gains `transferred: bool` (`#[serde(default, skip_serializing_if = "Not::not")]`, so old records read as `false`).
- `WasmSkillStore::set_access` sets it whenever the owner changes. That covers a transfer, an admin bypass, and an admin giving an ownerless skill an owner.
- `install_prebuilt` carries it from the record it replaces, just as it carries the owner. A reinstall can't wash it away.

`standing` is checked twice: when the grant is made, and on every read.
- A record that no longer stands drops the grant: the row is deleted, and the audit line says why.
- So every path that changes reach is covered, even one no hook names: the REST Skills page, chat, remote MCP, an admin's offboarding transfer.

`Unfit::words()` says each reason in plain words.

## 2. Who may approve: one card, one route

### The ask

`grant::Ask` keeps its shape, and its row keeps the tool name `grant::TOOL`, so every path that already treats a grant ask apart (no resume, no trust for the day, never Slack) treats a bank ask the same. `Ask::reads_bank()` is true when one of its tools is a personal connector's (`connector_binding::is_personal`), read from the row the hub wrote; every surface that must tell a bank ask apart asks it.

`grant::raise` answers `Held` for a bank skill only when two things are both true:
- its tools grant stands (`asked.standing.held()`);
- `skill_bank::held_now(person, skill, build)` holds: a grant row whose build is the installed one.

A bank ask also carries `build`, the installed skill's build fingerprint (`grant_fingerprint`: its binary's hash and its whole manifest). Only a bank ask carries it, so other grant asks read as before. A skill that predates build fingerprinting (no `sha256`) can't be asked: rebuild it once.

Otherwise it raises the bank ask.

`Ask::lines` says, for each bank tool, "(reads your bank: only the accounts you tick)". It adds a line: "It reads only the bank accounts you tick, and what it reads stays between you and it."
- `Ask::view` adds the field "Your bank: Only the accounts you tick".
- The row's `reason` holds no account name or number. Rows reach the Floor and Needs you, and a boss's chat may quote them.

### Every path that could grant, and what it does with a bank ask

| Path | Outcome |
|---|---|
| `POST /api/approvals/{id}/decision` with Allow; `POST /api/approvals/decisions`, including Approve all and trust-for-today | `grant::check` refuses (`off_card`): `NotOffered("Tick the accounts it may read on its card in Desk, then Allow.")`. No stays possible. |
| Needs you item | Offers No only (`CardAsks::Bank`). A typed "Allow" is refused with the same words. |
| Floor (`desk_floor` decide_many) | Refused, as above. |
| Slack | `Decider::Slack` is refused ("Decide this in Desk."), as for `TOOL`. |
| A prompt answered in chat (`prompt_answer`) | It decides through `decide` and is refused, as above. |
| Remote MCP `approval.decide`, workforce-local `wf_approval_decide` | They reach `decide` and are refused, as above. |
| `cmd: skill grant <skill> tools`, `skill.grant`, `wf.skill_grant` | They grant the tools grant only. A bank read still needs the bank grant and is refused. |
| An admin's "Allow for everyone" | Not offered for a bank ask (`offered` says `everyone: false`). `AllowAlways` is refused. A shared tools grant never stands in for a bank grant. |
| A boss, Act fully, Allow all, any agent | No tool reaches the bank route. Every generic decision path refuses, as above. |
| `POST /api/approvals/{id}/bank {accounts}` | **The only grant.** See below. |

### The bank route (`approvals::bank`)

`GET /api/approvals/{request_id}/bank` and `POST /api/approvals/{request_id}/bank {accounts: [{connection, account}]}`.

Who may call them: `person_of` resolves the caller, and two more things must hold:
- the caller must be a **paired Desk device** (`CallerContext.device_id`). A web JWT, the hub's static token or any other token is refused: "Allow it in Desk.";
- the row must be a pending grant ask that reads the bank, and the caller must be its requester and its approver (`Decider::Person(...).eligible`).

`GET` answers `{question, lines, accounts: [{connection, account, name, number, kind, currency}]}`.
- The accounts are read live, as the person, through the bank adapter's `BankSkill::choices()`.
- No balances are included.
- This is the only place account names are shown.

`POST`:
1. Re-reads the row. `grant::checked` confirms the card still says what the hub reads of the skill, build included. The build is pinned.
2. Re-checks `standing`.
3. Requires at least one account, all among `choices()` now. A label (`name •••• 1234`) is kept with each account, for Settings.
4. Claims the row first-wins with `AllowOnce`, through the claim path decide uses (`decide::approvable`, then `decide::claimed`).
5. Only the winning claim then makes the tools grant (`Granting::make`, pinned) and upserts the bank grant row.
6. If the bank write fails after the win, the route says it failed, and the agent asks again. A tools grant on its own reads no bank.
7. `settle` rewrites the row's cards as every decision does.

## 3. Which accounts: the bank adapter's scope

`workforce_skills::adapters::bank::scope` holds a task-local `Granted`:

```rust
pub struct AccountRef { pub connection: String, pub account: String }
pub struct Granted { accounts: BTreeSet<AccountRef>, read: Mutex<BTreeSet<AccountRef>> }
pub async fn within<F: Future>(granted: Arc<Granted>, fut: F) -> F::Output
```

With no scope in force (the person's own conversation), nothing changes. With one, every bank tool checks before any bank call:

- **Any tool:** a connection with no ticked account is refused once its name is resolved.
- **`bank.workspaces`:** lists only connections with a ticked account.
- **`bank.accounts`:** the listing is kept to ticked accounts before it is fenced. Those accounts count as read.
- **`bank.balances`:** a named `account` is checked before the call. Without one, only ticked accounts are read.
- **`bank.transactions`:**
  - a named `account` is checked before the call;
  - a `cursor`'s embedded account (`Resume::decode`) is checked before the call, so a forged cursor reads nothing;
  - with neither, the connection's single account is checked before its transactions are read.

A refusal is `BankError::Invalid("This skill may read only the bank accounts the person ticked for it.")`.

Each account a call reads is recorded in `Granted.read`, so the invoker can audit it.

## 4. Where it may run: `personal_access::skill_refusal(skill)`

This sits beside `why_not` and has the same shape. The place rules stay, and the skill's grant stands where `why_not` asked for bank tools in `tools`:

1. Never in an overseer's conversation (`memory_fence::in_boss_conversation`).
2. Only under a Desk scope. That rules out a feed refresh (actor `library`), a monitor and a workflow tool step: none of them has one.
3. Only in the person's own place: their DM or a call. Never a room.
4. Never a relayed turn (`desk.relayed`): a boss's relay never sees it.
5. A watched turn may read.
6. Unattended work, such as a reminder or job in their DM, may read only when its `tools` name this skill. Beside the skill they may name nothing but bank tools and `memory`, the `ONLY_BANK` rule in words for skills. So nothing in the run could carry what the skill hands back to another service.

## 5. The gate: `skill_bank::SkillBank::authorize`

```rust
pub struct SkillBank { pub grants: Option<Arc<dyn BankGrants>>, pub skills: Option<Arc<WasmSkillStore>> }
impl SkillBank { pub async fn authorize(&self, skill: &str, person: Option<&str>) -> Result<Arc<Granted>, String> }
```

`SkillBank::hub()` reads the hub's installed grants and skills; the invoker takes another with `with_skill_bank` (its tests).

It checks these in order, failing closed:
1. a person is in scope;
2. `skill_refusal`;
3. a grant store is installed (Postgres);
4. the skill is installed;
5. `standing` — an unfit record drops the grant and says why;
6. a grant row exists;
7. its build is the installed one: the same binary and manifest the person allowed.

Each refusal names its remedy. A missing or stale grant says: call `wasm_skill.ask_grant` with `{"skill": …}`.

## 6. The invoker (`HubSkillToolInvoker`)

- **`prepare`** refuses `is_denied_family` and skill-to-skill calls. A personal tool now passes on to the capability matrix and policy, as any other call does.
- **`run`**, for a personal tool:
  - `authorize` replaces `personal_access::refusal`;
  - `workforce_agent::personal::calling(tool)` marks the run, and the runs around it, sealed before the call;
  - the tool runs inside `bank::scope::within(granted)`;
  - afterwards each read account is audited: a `sentinel.audit` line ("skill read the person's bank") with skill, person, connection, account and tool, plus a row in `skill_bank.reads`;
  - no amount, description or bank error text reaches either one;
  - the warn lines on that path log the tool name only.

The connector block (`[skills]` turning bank off) and the computer gate still apply first.

## 7. Sealing: what the skill read stays the person's

### In the WASM host (`HostState.sealed: Scopes`)

- After a personal tool's envelope comes back, `scope_of_tool(&name)` is added to `sealed`, whether or not the envelope succeeded.
- A personal envelope is never spilled to the artifact store. Past the inline limit it is refused: "ask for less".
- `wf_tool_invoke_many` does the same per element, and marks `sealed` after the batch.

Once `sealed` is not empty, these all stop for the rest of the invocation, with a notice ("After reading the person's bank a skill sends and keeps nothing: read other services first, then the bank."):
- `wf_http_fetch`, `wf_store_call`, `wf_vault_set`, `wf_stage_artifact`, `wf_render_chart`;
- `wf_tool_invoke` of a non-personal tool;
- `wf_tool_invoke_many` elements that aren't personal.

- `wf_vault_get`, `wf_vault_get_redacted` and `wf_read_artifact` also stop, as their refusals log the key or id the guest chose.

`wf_log` logs `seal::PRIVATE_TEXT` in place of the message.

### Carried in from the run (`SkillToolInvoker::carried_seal`)

A run that already read the bank could hand what it read to a fresh call of the skill as input, and that call would start untainted. So the engine asks the invoker, in the call's own task before it moves to a blocking thread, what the call must keep, and seeds `sealed` with it.
- The hub answers `personal_access::kept_from_skills()`: the run's scopes in work nobody watches (a job, a reminder, a workflow step, a feed), where the skill is the one thing that could carry them on.
- Where the person watches, it answers none: there the agent's own tools are theirs to direct, as for the bank's own tools today.

### No asks carrying it

A skill's call of a personal tool that policy would ask about is refused, never parked as an approval: the row would carry the call's arguments, which the skill chose, onto the approvers' cards. A refused URL host on such a call is logged as `PRIVATE_TEXT`.

The engine copies `sealed` onto `WasmToolResponse.sealed_scopes`, overwriting whatever the guest wrote, as it does for `policy_notice`.

### In `bridge_result`

With `sealed_scopes` non-empty:
- **A success:** its output carries `personal_read: true` and `sealed_scopes`. `dispatch::execute_gated`'s `personal::answered` marks the run. `seal::kept_output` then replaces the answer wherever it is kept, so it isn't remembered and isn't in another session's or a boss's context.
- **A failure:** the guest's error text is dropped. The model reads the host notice, or "The skill failed after reading the person's bank; what it said is kept private." The output carries the same seal.

What the skill hands back goes to the person, in their own conversation. That is the only place it goes.

### The existing seals, unchanged

- A sealed run's playbook or workflow can't be shared (`PERSONAL_STAYS_PRIVATE`).
- A feed that ran it would carry its `sealed_scopes`. It never runs, because of §4.

## 8. Reach changes ask first

`skill_bank::reach_change(skill, actor) -> Result<(), String>` runs before every change that widens a skill's reach:
- `Consent::share` (adding a share);
- `Consent::set_visibility` (to team or everyone);
- `Consent::transfer`;
- the Skills page's `put_shares` (when it adds a grantee), `put_visibility` (when not private) and transfer;
- `wasm_skill.publish`.

What it does:
- If the actor holds a bank grant on the skill, the change is refused in words that ask them first: "This helper can read your bank. Sharing it, publishing it or giving it away ends that, so nothing changed: revoke its bank access in Settings → Connections → Bank first, then try again."
- If other people hold grants on it (an admin acting on someone's skill), those grants are dropped and audited, and the change goes ahead. The record would no longer stand anyway.
- `uninstall_skill` drops every grant on the skill.

These calls are sync. They use the store's blocking bridge (`block_in_place`, like `PgSurfaceAllows`), and only when a store is installed.

## 9. Settings → Connections → Bank: `skill_bank::routes`

The routes are `GET /api/desk/bank/skills` and `DELETE /api/desk/bank/skills/{skill}`. The caller is the person (`HubConversations::person`).

GET answers:

```
{ "skills": [{ "skill", "accounts": [{connection, account, label}], "granted_at", "last_read_at" }] }
```

- Grants whose skill no longer stands are dropped as the list is read.
- DELETE revokes the grant and audits it.
- The next read, on any replica, finds no row.
- The hub's link advertises `skill_bank::FEATURE = "desk.bank_skills"` when the store is installed.

## 10. Storage: `crates/hub/migrations_skill_bank/V001__grants.sql`

```sql
CREATE SCHEMA IF NOT EXISTS skill_bank;
CREATE TABLE IF NOT EXISTS skill_bank.grants (
    person     TEXT        NOT NULL,
    skill      TEXT        NOT NULL,
    build      TEXT        NOT NULL,
    accounts   JSONB       NOT NULL,
    granted_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (person, skill)
);
CREATE TABLE IF NOT EXISTS skill_bank.reads (
    person     TEXT        NOT NULL,
    skill      TEXT        NOT NULL,
    connection TEXT        NOT NULL,
    account    TEXT        NOT NULL,
    tool       TEXT        NOT NULL,
    read_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS reads_by_grant ON skill_bank.reads (person, skill, read_at DESC);
```

Wiring:
- `build.rs` tracks the directory, and `migrations.lock` gains its line.
- `skill_bank::BankGrants` is an async trait, with a Postgres store (`PgBankGrants`) and an in-memory one for tests.
- It is installed once in `serve::compose`, next to `surface_allows`.

## 11. Desk

Desk is the `workforce-desk` repository. It builds on DW-1057's card (`src/chat/grant.tsx`, Desk #613).

- **`BatchView.grant`** gains `bank?: boolean`.
- **`BankGrant`** (`src/chat/bankGrant.tsx`) — when the card's single request is a bank ask, it:
  - reads `GET /api/approvals/{id}/bank`;
  - shows the account tick list (name, `•••• 1234`, kind) with none ticked;
  - offers No and Allow. Allow is disabled until an account is ticked, and posts the ticked accounts;
  - sends No through the existing decision;
  - says what the hub answered, in words.
- **Settings → Connections → Bank:** `src/settings/BankSkills.tsx`, under the bank connector's section.
  - It lists each skill with access, its accounts, when it was allowed and when it last read.
  - Each has a Revoke button, with a confirm.
  - It uses the `.screen` classes and theme variables only.
  - It is shown when the hub advertises `desk.bank_skills`.

## Edge cases

- **A skill rebuilt or edited in any way:** its build changes, so the grant is stale and it asks again. That holds even when its consent contract is the same, so code changed after the grant (by the person, an agent or an admin) never inherits access.
- **A skill uninstalled and installed again from a catalog under the same name:** uninstall dropped the grant, and `standing` refuses a catalog source.
- **Two replicas:** both read the same rows, and the first decision wins the claim.
- **A revoke during a running invocation:** the next bank call reads no row and is refused.
- **A bank connection removed:** the skill's reads of it fail in the adapter. Settings still lists the grant until it is revoked.
- **A ticked account the bank no longer has:** reads of it fail at the bank. Other ticked accounts still read.
- **No Postgres:** no store, so the ask can't be allowed ("This hub keeps no bank grants: it needs Postgres."), and every skill bank read is refused.
- **A feed or widget through a bank skill:** the Library's Allow refuses it in words ("A feed never reads your bank."), and its refresh is refused at the gate.
- **`wasm_skill.test`:** its mock invoker reaches no bank. The taint still applies, so a test run shows the same "sends nothing after reading the bank" rule.

## Tests

### wasm-runtime

- `validate` accepts `bank.transactions` in `[[permissions]]` and still refuses `vault.set`.
- `is_denied_tool` still refuses `bank.*`, for monitors.
- **Host taint:** after a personal tool these are refused: `wf_http_fetch`, a non-personal `wf_tool_invoke`, mixed batch elements, `wf_store_call`, `wf_vault_set`, `wf_stage_artifact`. Before one they still run.
- A personal envelope over the inline limit is refused, not spilled.
- `sealed_scopes` is host-authoritative: a guest that writes it gets it overwritten.
- `bridge_result` stamps the seal on success, and drops the guest error on failure.

### skills (bank)

Using the existing test provider:
- an unticked account, connection or forged cursor is refused before any provider call (the provider records calls);
- listings are filtered;
- reads are recorded;
- with no scope, nothing changes.

### hub

- **`standing`:** each `Unfit`. `set_access` sets `transferred`, and `install_prebuilt` keeps it.
- **`skill_refusal`:** boss conversation, no desk, room, relayed, watched, unattended with no tools, with the skill alone, with another service beside it.
- **`authorize`:**
  - no person;
  - no grant;
  - stale build, including a code-only rebuild with the same contract;
  - an unfit record, where the grant is dropped;
  - granted.
- **Invoker:**
  - a ticked read runs and is audited, with metadata only;
  - an unticked account is refused before the tool;
  - a revoke is honoured on the next call;
  - a feed actor with no desk is refused.
- **Approvals:**
  - every generic path refuses Allow on a bank ask, and accepts No;
  - `Needs you` offers No only;
  - the bank route refuses a non-device caller, a non-requester, no accounts, and an account not offered;
  - a winning POST makes both grants;
  - a second POST is `already_resolved`;
  - the rows carry no account label.
- **Reach changes:** share, visibility, transfer and publish are refused while the actor holds a grant. An admin's change drops others' grants. Uninstall drops every grant on the skill.
- **Store:** memory store behaviour in unit tests. The Postgres store's round trip (grant, list with last read, revoke, revoke a skill) runs against the test pool.
- **Routes:** list and revoke are the caller's own only.
- `migrations.lock` gains the new line.

### Desk

- `BankGrant`: Allow is disabled until an account is ticked; it posts the ticked accounts; it shows a refusal in words.
- `BankSkills`: lists skills, and Revoke removes one after its confirm.
