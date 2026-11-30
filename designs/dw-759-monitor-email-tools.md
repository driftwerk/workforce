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

### 1. The alert turn loads what its job reads, as its owner

`MonitorTurn` works out, once in `new`, which tools it must find loaded: the tools on its whitelist that belong to the skill of the monitor's source tool, and to each skill the action's `tools` name.

```rust
pub(crate) struct MonitorTurn {
    guard: Arc<ContentGuard>,
    tools: Vec<String>,
    needs: Vec<&'static str>,
}
```

`needs` is computed by one pure function in scope.rs:

```rust
fn needs(source: Option<&str>, named: &[String], offered: &[String]) -> Vec<&'static str>
```

- skills: `source.and_then(skill_of_tool)`, chained with every built-in skill whose static tool names any `named` entry names (`names_tool`, which covers namespaces such as `"email"`), deduplicated;
- for each skill, its `static_skill_tool_names` that the whitelist `offered` names (`names_tool`). A skill whose tools are all off the whitelist adds nothing. Writes the action didn't name stay off, as the scope intends.

`run` makes these present before the turn starts, through a `GovernedInvoker::for_service(Arc::clone(service))`. This is the poll's own path, so every behaviour comes with it:

- it loads only when a needed tool is missing (`ToolInvoke::has`), so the common case costs nothing;
- per skill, it calls `resolve` for the first missing tool. That enables the skill **as the owner**: `system.enable_skill` goes through the same gates a turn of theirs would (their skill grants, the capability gate, the access snapshot), and the result is added to the agent's tools (`merge_loaded`), never replacing another person's view;
- a monitor no person owns loads as no person, as its poll does;
- a refused or failed load is logged with its reason (`warn!`, the monitor and the skill). The turn still runs with what it has. Its answer says what it could not read, as before. Within one run the invoker's `failed_loads` keeps a failed skill from being loaded twice.

Each turn builds its own invoker from the `service` it runs on. The loads therefore land on the registry the turn reads, even when the action's agent differs from the one that polls. Nothing in the engine or in `desk::deliver` changes. `engine::actor_name` becomes `pub(super)` so the load is recorded under the same actor as the monitor's polls.

The whitelist, the guard and its `named` list are unchanged. The turn is offered exactly what it was meant to be offered; the change makes those tools actually present.

The general `ensure_adapters_loaded` stays as it is, for its other callers (MCP turns, the board sync, worker reads, remote MCP). Making it reload every turn on a partial skill would reload a misconfigured skill on every turn, with no memory of failures. The monitor turn needs the invoker's gated, owner-scoped, additive, failure-remembering load, and has it.

The WIP commit's `principal` threading through `turn_tools_in` is reverted. The turn's identity is already in scope there, and its test-only `""` principal would have overridden the outer scope with an empty user.

### 2. The turn is told what it is reading about

For an observation, `build_agent_task_prompt` gives the item itself as data:

```text
Source: email.inbox
Key: 2
Item: {"uid":2,"account":"default","folder":"INBOX","sender":"…","subject":"…",…}
```

- `Item:` is the item's compact JSON, left out when it is larger than `observe::MAX_KEPT_VALUE_BYTES`. That is the bound the engine already keeps an item's value to, so a large item never floods the turn.
- When the operator's prompt inlines the body (`{{text}}`/`{{value}}`), the item's lines are still given: quoted inside the same kind of fence, before the single `FENCED_DATA_NOTICE`, with no second copy of the text. A message event keeps its shape exactly.

One private fn, `observed_header(&Observation) -> String`, builds those lines for both paths.

### Security

- Email bodies stay outside content. `email.read` fences the body (`fenced_body`); the monitor's guard is armed from the start and refuses rather than asks. Reads were always on the whitelist, and nothing new is whitelisted.
- The item in the prompt is inside the external-content fence: it is what the mail says, and it is treated as data.
- Loading goes through the owner's own gates. A person who may not enable email gets no email tools, and the reason is logged.

## Tests

- **scope.rs**: `an_alert_turn_is_offered_its_sources_reads_from_the_owners_own_account`. Start with Bob's account at `users/bob/skills/email/accounts/default/*` and email loaded outside any scope (only `email.setup`), which is the incident's state. A monitor on `email.inbox` runs its turn as Bob. The tools offered to the model, read from the mock LLM's requests, include every `email::READ_TOOLS` and none of the email writes. Before the turn the registry held only `email.setup`.
- **scope.rs**: `needs` unit test. The source's skill's whitelisted tools; a named namespace's skill; a channel monitor naming nothing needs nothing; a tool no skill has needs nothing; writes the action didn't name are not needed.
- **engine.rs**: `an_observations_item_is_given_as_fenced_data`. Without placeholders, the trigger block has `Item:` with the uid, inside the fence. With `{{text}}` inlined, the item lines are still fenced and the text appears once. An item over the bound is left out. Existing prompt tests keep passing unchanged.
- **desk_crew/tests/monitors.rs**: `an_inbox_alert_reads_the_mail_it_is_about_and_tells_its_gist`, the lifecycle test. It runs the real engine, a real poll and the real Desk delivery. The person's inbox is the existing `Mailbox` fake (`email.inbox`), next to a `MailReader` fake (`email.read`) that fences the body as the tool does. Both are fakes because the adapter's `email.read` only runs over TLS, and a fake IMAP server would need a trusted certificate. Loading from the incident's state is covered by the scope.rs test above, against the real adapter. In this test, an `agent_task` monitor on `email.inbox` (told in Desk) baselines, then fires on a new invoice email. The scripted model calls `email.read` with the `account`, `uid` and `folder` given in the item. A second scripted reply, matched on the body reaching the model, is the gist. Asserted:
  - the reader was asked for exactly that message;
  - the body reached the model inside a fence;
  - the person's Desk DM was told the gist, once.
- Test helpers, to avoid duplication:
  - `offered_tools` moves from `serve/composed_tests.rs` to `serve::testing`, so both tests use one copy;
  - `calls_tool_once` becomes a call to one `answers_once` (with a `tool_call` message) in `desk_crew/tests.rs`; `answers_once` answers a streamed or a whole request, since a monitor's turn asks for a whole one;
  - the inbox monitor's setup (saving it as the person's, and Scout's engine on a hub with or without Desk) is shared by the existing inbox test and the new one;
  - `scout_under` gains a `scout_and_llm_under` form that hands back Scout's model to script.

Targeted runs only (`-p workforce-hub monitor::`, `desk_crew::tests::monitors`, `serve::composed_tests::a_pinned_job`), plus fmt and clippy. CI is the full gate.
