# A monitor's alert turn can read what it is alerting about (DW-759)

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

Code rules: no TODOs, no partial implementations, no comment that isn't strictly needed, no duplicated code. Idiomatic, functional-style Rust in the crates' own patterns. Every behaviour below has a test in "Tests".

H = `crates/hub/src`.

## What happened

Kingsley's inbox monitor polls `email.inbox` and runs an `agent_task` when mail arrives. On 25 Nov the alert turn said it had no tool to read a message, so alerts gave only sender and subject. On 20 Nov the poll itself failed with "no tool named 'email.inbox' is registered".

### 20 Nov: the poll

That error text is the monitor invoker from before `fd372ead6` (PR #464, merged 20 Nov 09:52). That invoker only looked the tool up in the agent's registry. Email is a per-person skill (`CredScope::PerUser`), so it never loads at boot (`auto_load_configured_skills` skips per-user skills). When it loads outside the person's scope, it registers only the `email.setup` wizard (`load_email_from_vault` finds no account). Either way `email.inbox` was missing. Since `fd372ead6`, `GovernedInvoker::resolve_for` checks for the exact tool. When it's missing, it enables the tool's skill as the monitor's owner, through the same gates a turn faces, and adds what that load registers (`merge_loaded`). The current error text ("… is registered for agent '…', and no skill provides one") can't come up for `email.inbox`. The poll is fixed and stays as it is.

### 25 Nov: the alert turn

`MonitorTurn::run` (H/monitor/scope.rs) runs `process_turn` under a whitelist: the reads `reads()` lists (which include every `email::READ_TOOLS`), its delivery, and what the action names. `turn_tools_in` (H/turn_loop/tools.rs) loads adapters before it narrows the registry, through `skill_loader::ensure_adapters_loaded`. That call:

- runs as the owner already. `process_turn` scopes `CURRENT_USER_ID` to the principal (`SessionContext::scope`) before `process_admitted` calls `turn_tools_in`, so scope isn't the gap;
- skips any skill with **any** tool registered (`skill_tools_registered`).

The email adapter on an agent's shared registry has whatever its last load saw. Four loads leave it holding only `email.setup`:

- a reload with no person in scope: `connector_pins` reloads a connector whose pin changed;
- `system.enable_skill`'s unload-then-reload, by someone with no email account;
- `desk_connections::reload_skill`, run as another person;
- a load before the owner's first poll.

After any of these, `ensure_adapters_loaded` sees `email.setup` and treats email as loaded. `exclusive_registry` then drops `email.setup`, which isn't on the whitelist. The alert turn is left with no email tool at all. The poll recovers on its own because it checks the exact tool. The alert turn never does, and it doesn't have to run where or when the poll did: a retried dispatch after a `Transient`, a dispatch after a restart, or a reload between the poll and the turn all hit the gap.

Which of these left the registry setup-only on 25 Nov only the prod logs can tell. The tell is the warning "Tool whitelist entries match no tool this turn is offered" on a `monitor:<id>:<dispatch>` session listing `email.*`, next to a "Pre-loaded configured adapter" line or an `enable_skill` reload. The code defect is the same whichever event it was.

A second gap shows once the tools are there. `email.read` needs `account` and `uid` (and `folder`). The turn's trigger block (`build_agent_task_prompt`) gives only `Source`, `Key` and the item's text (the subject). The item that has `uid`, `account` and `folder` never reaches the turn unless the operator wrote `{{json:/…}}` placeholders. So even with `email.read` the turn could only guess which message to open.

## Design

### 1. A turn loads the tools it wants, not just some tool of their skill

The defect is in `ensure_adapters_loaded`, so it is fixed there, for every caller: the monitor's alert turn, a whitelisted job's turn (`turn_tools_in`), an MCP turn, remote MCP, the board sync and a worker's reads.

```rust
pub(crate) fn ensure_adapters_loaded(service: &AgentService, wanted: impl Fn(&str) -> bool)
```

- `wanted` is a predicate over **tool** names, not skills. A skill is loaded when one of its static tools is wanted and missing from the registry (`static_skill_tool_names`, `ToolRegistry::has`). A skill holding only `email.setup` no longer counts as loaded for a turn that wants `email.read`.
- Nothing missing costs no vault read and no lock: the check is first.
- Only configured skills load (`agent_configured_builtin_skills`), as before, as the person in scope (`CURRENT_USER_ID`), and additively (`load_skill_from_vault` + `merge_loaded`), so one person's load never takes away another's tools.

Each caller states the tools it wants: the whitelist (`names_tool`), the MCP patterns, remote MCP's exposed patterns minus `obscura`, `board_sync::callable`, and `read_only_adapter_tools()` for a worker. The skill-level `adapter_contributes_worker_reads` and the callers' `skill_tools_registered` prechecks go.

#### Loads are remembered, per agent and person

A wanted tool may never register: `google.setup` is not registered on a Desk hub, `browser` lists both its Chrome and headless tools and registers one, and a person with no account gets only a wizard. Without memory, every turn would reload such a skill and log a warning.

A new hub-core type, `SkillLoads` (`hub_core/skill_loads.rs`), is held once per agent on `AgentService` (`skill_loads: Arc<SkillLoads>`):

```rust
pub fn settle(&self, skill: &str, owner: &str,
              missing: impl Fn() -> Vec<String>,   // the wanted tools not registered
              load: impl FnOnce() -> Outcome) -> Settled  // Present | Tried(Outcome) | Remembered(Outcome)
pub fn remembered(&self, skill: &str, owner: &str, missing: &[String]) -> Option<Outcome>
pub fn remember(&self, skill: &str, owner: &str, outcome: Outcome, left: Vec<String>)
```

- Each load as a person is remembered for `REMEMBERED_FOR` (300 s), with its outcome (its hint, or why it failed) and the wanted tools it **left missing**. A later call is answered from memory only when every tool missing now was also left missing by that load: loading again would add none. So "loaded, but `google.setup` is still absent" is settled silently, while `email.read`, which the load did register, going missing since (another person's reload) loads again at once. That keeps the incident from coming back inside the window.
- After the window the load is tried again: what fixes a failure (an account added, a capability granted) may register nothing itself.
- One lock is held across the check and the load, so two turns, or a turn and a poll, never load one skill at once; the second finds what the first loaded (`missing` is checked again under the lock).
- A warning is logged only for a load tried now that failed, never for a remembered one.

#### The poll shares it

`GovernedInvoker::for_service` uses the service's `SkillLoads`, replacing its own per-invoker `failed_loads`. The poll keeps its gate: `system.enable_skill` is admitted as the owner before a load; a refusal is remembered as that load's outcome, leaving the tool missing. A turn's load and a poll's load as the same owner therefore answer each other. `with_load_retry` gives an invoker its own memory with another window, for tests.

#### The monitor turn needs nothing of its own

With the root fixed, `MonitorTurn` drops its `needs` and `load_needs`: its whitelist (`reads()`, which includes `email::READ_TOOLS`, its delivery and what the action names) is what `turn_tools_in` loads, as the owner, since `process_turn` scopes `CURRENT_USER_ID` to the principal. `engine::actor_name` stays private.

The WIP commit's `principal` threading through `turn_tools_in` is reverted. The turn's identity is already in scope there, and its test-only `""` principal would have overridden the outer scope with an empty user.

### 2. The turn is told what it is reading about

For an observation, `build_agent_task_prompt` gives the item itself as data:

```text
Source: email.inbox
Key: 2
Item: {"uid":2,"account":"default","folder":"INBOX","sender":"…","subject":"…",…}
```

- `Item:` is the item's compact JSON, without the field whose value is the observation's text (the subject, for an inbox), so the text is never said twice.
- An item larger than `observe::MAX_KEPT_VALUE_BYTES` (the bound the engine already keeps an item's value to) is given by its scalar fields of at most 256 bytes, so `uid`, `account` and `folder` survive a long preview; nested and long fields are left out. Nothing left means no `Item:` line.
- When the operator's prompt inlines the body (`{{text}}`/`{{value}}`), the item's lines are still given: quoted inside the same kind of fence, before the single `FENCED_DATA_NOTICE`. A message event keeps its shape exactly.

One private fn, `observed_header(&Observation) -> String`, builds those lines for both paths.

### Security

- Email bodies stay outside content. `email.read` fences the body (`fenced_body`); the monitor's guard is armed from the start and refuses rather than asks. Reads were always on the whitelist, and nothing new is whitelisted.
- The item in the prompt is inside the external-content fence: it is what the mail says, and it is treated as data.
- A poll's load goes through the owner's own gates. A turn's load is what it was: configured skills, as the person in scope, additively; the whitelist still decides what the turn is offered.

## Tests

- **scope.rs**: `an_alert_turn_is_offered_its_sources_reads_from_the_owners_own_account`. Start with Bob's account at `users/bob/skills/email/accounts/default/*` and email loaded outside any scope (only `email.setup`), which is the incident's state. A monitor on `email.inbox` runs its turn as Bob. The tools offered to the model, read from the mock LLM's requests, include every `email::READ_TOOLS` and none of the email writes. Before the turn the registry held only `email.setup`.
- **skill_loads.rs**: a load is tried once per person while remembered and again after; another person's load is their own; a load is remembered only for what it left missing; what is present is never loaded.
- **turn_loop/tools.rs**: `a_whitelisted_turn_loads_the_tools_it_names_that_a_partial_skill_lacks`: a non-monitor job turn, whitelisting `email.read` and `email.search`, run as Bob from the setup-only state, is offered both. `a_tool_a_load_never_registers_is_not_loaded_for_on_every_turn`: on a Desk config, a turn whitelisting `google` as Bob loads google once; `google.setup`, which never registers on Desk, does not load it again on the next turn; a google tool that load did register going missing loads it again at once.
- **monitor/invoke.rs**: the existing failed-load tests run on the shared memory.
- **engine.rs**: `an_observations_item_is_given_as_fenced_data`. A realistic `email.inbox` item. Without placeholders, the trigger block has `Item:` with the uid, account, folder and preview, inside the fence. With `{{text}}` inlined, the item lines are still fenced. Either way the subject appears once. An item over the bound keeps `uid`, `account` and `folder`, and leaves out the long preview and the nested parts. Existing prompt tests keep passing unchanged.
- **desk_crew/tests/monitors.rs**: `an_inbox_alert_reads_the_mail_it_is_about_and_tells_its_gist`, the lifecycle test. It runs the real engine, a real poll and the real Desk delivery. The person's inbox is the existing `Mailbox` fake (`email.inbox`), next to a `MailReader` fake (`email.read`) that fences the body as the tool does. Both are fakes because the adapter's `email.read` only runs over TLS, and a fake IMAP server would need a trusted certificate. Loading from the incident's state is covered by the scope.rs test above, against the real adapter. In this test, an `agent_task` monitor on `email.inbox` (told in Desk) baselines, then fires on a new invoice email. The scripted model calls `email.read` with the `account`, `uid` and `folder` given in the item. A second scripted reply, matched on the body reaching the model, is the gist. Asserted:
  - the reader was asked for exactly that message;
  - the body reached the model inside a fence;
  - the person's Desk DM was told the gist, once.
- Test helpers, to avoid duplication:
  - `offered_tools` moves from `serve/composed_tests.rs` to `serve::testing`, so both tests use one copy;
  - `calls_tool_once` becomes a call to one `answers_once` (with a `tool_call` message) in `desk_crew/tests.rs`; `answers_once` answers a streamed or a whole request, since a monitor's turn asks for a whole one;
  - the inbox monitor's setup (saving it as the person's, and Scout's engine on a hub with or without Desk) is shared by the existing inbox test and the new one;
  - `scout_under` gains a `scout_and_llm_under` form that hands back Scout's model to script.

Targeted runs only (`-p workforce-hub-core skill_loads`, `-p workforce-hub monitor::`, `desk_crew::tests::monitors`, `turn_loop::`, `skill_loader::`, `remote_mcp::`, `mcp_turn`, `desk_board_sync`, `serve::composed_tests::a_pinned_job`), plus fmt and clippy. CI is the full gate.
