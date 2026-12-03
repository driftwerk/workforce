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

- `wanted` is a predicate over **tool** names, not skills. A skill is loaded when one of the tools it can register on this hub is wanted and missing from the registry (`skill_tool_names_here`, `ToolRegistry::has`). A skill holding only `email.setup` no longer counts as loaded for a turn that wants `email.read`.
- `skill_tool_names_here(skill, config)` is the skill's static names less what this configuration never registers: the browser variant the hub does not run, and `google.setup`/`freeagent.setup` on Desk. A unit test pins it to what loading each of those skills registers on Desk and on a server. So a skill already registered is never rebuilt, and its live tools replaced, for a tool it cannot register here.
- The check runs in order of cost. First, for each skill, which wanted tools are missing (a registry lookup). Next, whether a remembered load as this person already left exactly those missing (one short map lock). Only a skill that still needs a load reads the vault, to list the configured skills (`agent_configured_builtin_skills`). When nothing is missing, or every gap is remembered, nothing is read and no load lock is taken.
- Only configured skills load (`agent_configured_builtin_skills`), as before, as the person in scope (`CURRENT_USER_ID`), and additively (`load_skill_from_vault` + `merge_loaded`), so one person's load never takes away another's tools.

Each caller states the tools it wants: the whitelist (`names_tool`), the MCP patterns, remote MCP's exposed patterns minus `obscura`, `board_sync::callable`, and `read_only_adapter_tools()` for a worker. The skill-level `adapter_contributes_worker_reads` and the callers' `skill_tools_registered` prechecks go.

#### Loads are remembered, per agent and person

A wanted tool may still be missing after a load: a person with no email account gets only its wizard. Without memory, every turn of theirs would reload the skill and log a warning.

A new hub-core type, `SkillLoads` (`hub_core/skill_loads.rs`), is held once per agent on `AgentService` (`skill_loads: Arc<SkillLoads>`):

```rust
pub fn settle(&self, skill: &str, owner: &str,
              missing: impl Fn() -> Vec<String>,    // the wanted tools not registered
              absent: impl FnOnce() -> Vec<String>, // all of the skill's tools not registered
              load: impl FnOnce() -> Outcome) -> Settled  // Present | Tried(Outcome) | Remembered(Outcome)
pub fn remembered(&self, skill: &str, owner: &str, missing: &[String]) -> Option<Outcome>
pub fn remember(&self, skill: &str, owner: &str, outcome: Outcome, left: Vec<String>)
```

- Each load as a person is remembered with its outcome (its hint, or why it failed) and **all of the skill's tools it left absent**, not just the ones its caller wanted. A later call is answered from memory only when every tool it is missing now was also left absent by that load: loading again would add none. So callers wanting different tools of one skill answer each other: Bob's poll (wanting `email.inbox`) and his turn (wanting `email.read`) share one load instead of reloading over each other. "Loaded, but the reads are still absent" (no account) is settled silently, while `email.read`, which the load did register, going missing since (another person's reload) loads again at once. That keeps the incident from coming back inside the window.
- A successful load is remembered for `REMEMBERED_FOR` (300 s). A failed one is remembered for `FAILURE_REMEMBERED_FOR` (30 s) only: a vault read or a network blip may well not fail again, so its tools aren't hidden for long, and a failure that persists is logged again each time it is tried.
- After either window the load is tried again: what fixes a gap (an account added) may register nothing itself.
- The map of outcomes is locked only to look one up or record one. Loads are serialised per (skill, person) by their own lock (`Arc<Mutex<()>>` from a second map, from which locks no one holds are dropped as a new one is taken). A slow load holds up only callers loading the same skill as the same person, and they then find what it came to: `missing` and the memory are checked again under that lock. Any other skill, or the same skill as someone else, goes ahead.
- The wait and the load block their thread, so `settle` runs them in `block_in_place` on a multi-threaded runtime's worker, the codebase's pattern for synchronous work there (the vault's Postgres store does the same). The monitor's poll already calls it from `spawn_blocking`.
- A warning is logged for each load tried now that failed (at most once per 30 s per skill and person), never for a remembered one.
- The load and merge (`load_skill_from_vault`, then `merge_loaded`, returning the hint) is one helper, `skill_loader::load_onto`, used by both the turn path and the poll.

#### The poll shares it

`GovernedInvoker::for_service` uses the service's `SkillLoads`, replacing its own per-invoker `failed_loads`. The poll computes what a load left absent with the same `missing_tools` as turns, so both agree, per-hub filter included. The poll keeps its gate: `system.enable_skill` is admitted as the owner before a load. A refusal is remembered in the invoker's own `refusals` (a `SkillLoads` of its own), not the shared one. It is this path's alone, so the owner's ungated turns still load the skill, while the monitor is not put through the gauntlet on every poll. The shared memory records only what an actual load came to, so a turn's load and a poll's load as the same owner answer each other. `with_load_retry` (test-only) gives an invoker both memories with another window.

#### The monitor turn needs nothing of its own

With the root fixed, `MonitorTurn` needs no load path of its own: its whitelist (`reads()`, which includes `email::READ_TOOLS`, its delivery and what the action names) is what `turn_tools_in` loads, as the owner, since `process_turn` scopes `CURRENT_USER_ID` to the principal. `engine::actor_name` stays private.

The WIP commit's `principal` threading through `turn_tools_in` is reverted. The turn's identity is already in scope there, and its test-only `""` principal would have overridden the outer scope with an empty user.

### 2. The turn is told what it is reading about

For an observation, `build_agent_task_prompt` gives the item itself as data:

```text
Source: email.inbox
Key: 2
Item: {"uid":2,"account":"default","folder":"INBOX","sender":"…","subject":"…",…}
```

- `Item:` is the item's compact JSON. When the text is said beside it (the prompt inlines nothing, or inlines `{{text}}`), the field whose value is the text (the subject, for an inbox) is left out, so it is not said twice. A prompt that inlines only `{{value}}` keeps it, so the subject is never lost.
- An item larger than `observe::MAX_KEPT_VALUE_BYTES` (the bound the engine already keeps an item's value to) is given by its scalar fields of at most 256 bytes, so `uid`, `account` and `folder` survive a long preview; nested and long fields are left out. Nothing left means no `Item:` line.
- When the operator's prompt inlines the body (`{{text}}`/`{{value}}`), the item's lines are still given: quoted inside the same kind of fence, before the single `FENCED_DATA_NOTICE`. A message event keeps its shape exactly.

One private fn, `observed_header(&Observation, told: bool) -> String`, builds those lines for both paths; `MonitorEvent::inlines_text` says whether the prompt inlines the text.

### Security

- Email bodies stay outside content. `email.read` fences the body (`fenced_body`); the monitor's guard is armed from the start and refuses rather than asks. Reads were always on the whitelist, and nothing new is whitelisted.
- The item in the prompt is inside the external-content fence: it is what the mail says, and it is treated as data.
- A poll's load goes through the owner's own gates (`system.enable_skill`, admitted as them).
- A load is onto the agent's one shared registry, but no adapter's tools are bound to the person who loaded them. Every per-person adapter (email, google, jira, linear, notion, hubspot, …) is built `with_store` over the layered vault and resolves the calling person's credentials when it is called, under their `CURRENT_USER_ID`. So after Bob's load, Ann's call to `email.read` reads her own accounts and never his. Two gaps in email are closed:
  - Its IMAP session cache was keyed by account name and username. A person whose vault named the same account and username, with any password, would have been lent the session another person's credentials opened. Sessions, and the lanes calls queue on, are now keyed by account name and the **exact** resolved config (`EmailAccountConfig` is `Eq + Hash`). A session is lent only for the exact config it was made for, so a vault naming someone else's account and username with any other credentials is never lent their session. One mailbox (account name, username and IMAP host) keeps one session: when a session for a newer config of it is kept (a rotated password, a changed port), the older one is logged out (`disconnect`) and forgotten, and so is a session put back where one is already kept. A session put back is kept only while its config is still what the account resolves to for the caller. One lent out before a rotation and put back after it is logged out instead, so it never puts out a session made under the new password. One accepted trade-off: two people who genuinely share one mailbox with different credentials put out each other's session as each calls, which costs reconnects and leaks nothing. Lanes no call holds are pruned. A wrong password never connects, so it never puts out the right one's session. `EmailAccountConfig`'s `Debug` is written by hand and redacts the password, since the config is now a map key.
  - The default account a call naming none uses was fixed at load, from the shared selector. Only a default the agent pins is now fixed. Otherwise the connector resolves it for the caller when they call, as it does their accounts: their own `skills/email/default_account` over the shared one, else `default`. The skill's context hint marks a shared account "(default)" only when it is the pinned one, to match.
- The monitor's alert turn now loads through the ungated `ensure_adapters_loaded`, like any whitelisted turn: configured skills, as the person in scope, additively. No `system.enable_skill` gate runs for that load. This is accepted and is no widening: the turn is still offered only its whitelist, each call it makes still goes through the per-call gates (capability, policy, access snapshot, outside-content guard), and the gated poll is unchanged.

## Tests

- **scope.rs**: `an_alert_turn_is_offered_its_sources_reads_from_the_owners_own_account`. Start with Bob's account at `users/bob/skills/email/accounts/work/*` and email loaded outside any scope (only `email.setup`), which is the incident's state. A monitor on `email.inbox` runs its turn as Bob. The tools offered to the model, read from the mock LLM's requests, include every `email::READ_TOOLS` and none of the email writes. Before the turn the registry held only `email.setup`.
- **skill_loads.rs**: a load is tried once per person while remembered and again after; another person's load is their own; `callers_wanting_different_tools_of_a_skill_answer_each_other` (a load is remembered for all of the skill it left absent); `a_tool_the_load_registered_going_missing_loads_again`; a failure is remembered for less long than a success; a slow load of (google, Ann) holds up neither (email, Bob) nor (google, Bob), and idle load locks are dropped; a second load of the same skill and person waits and is answered by the first; what is present is never loaded.
- **skill_loader.rs**: `the_tools_a_skill_registers_here_are_what_its_load_registers`, for google, freeagent and browser, on Desk and on a server.
- **monitor/invoke.rs**: `a_refusal_is_not_remembered_for_the_owners_other_loads`: a gate refusal is in the invoker's memory and not in the shared one.
- **skill_loader.rs**: `a_persons_email_load_never_shows_another_their_account`: email loaded as Bob with his account; Ann's `email.accounts` and `email.read` show nothing of his account or credentials.
- **email/connector.rs**: `a_session_is_lent_only_for_the_config_it_was_made_for`: Bob's cached session is not lent to a vault naming the same account and username with another password, and stays; with his lent out, the other config's lane isn't held up. `a_rotated_password_s_session_replaces_the_old_one`: the old session and its idle lane are gone. `a_session_lent_before_a_rotation_never_puts_out_the_new_one`. `the_default_account_is_the_callers_own_unless_one_was_given`.
- **email/config.rs**: `an_accounts_password_is_never_printed`, in a config's `Debug` and in a map keyed by it.
- **skill_loader.rs**: `the_email_hint_names_only_a_pinned_default`.
- **skill_loader.rs**: `each_person_s_email_default_is_their_own`: Bob's and Ann's own defaults differ (with a shared default also set), and each one's `email.accounts` marks their own as the default, on one load made as Bob.
- **turn_loop/tests.rs**: `worker_preloads_only_read_only_service_adapters` runs on the real predicate `worker_reads()` that `ensure_worker_adapters_loaded_as` loads with.
- **turn_loop/tools.rs**: `a_whitelisted_turn_loads_the_tools_it_names_that_a_partial_skill_lacks`: a non-monitor job turn, whitelisting `email.read` and `email.search`, run as Bob from the setup-only state, is offered both. `a_tool_this_hub_never_registers_never_has_its_skill_loaded_again`: on a Desk config, a turn whitelisting `google` as Bob loads google once. `google.setup`, which never registers on Desk, does not load it again: nothing of google is missing (`missing_tools`, asserted directly, so the memory cannot hide a reload). A google tool that load did register going missing loads it again at once.
- **monitor/invoke.rs**: the existing failed-load tests run on the shared memory.
- **engine.rs**: `an_observations_item_is_given_as_fenced_data`. A realistic `email.inbox` item. Without placeholders, the trigger block has `Item:` with the uid, account, folder and preview, inside the fence. With `{{text}}` inlined, the item lines are still fenced. Either way the subject appears once. An item over the bound keeps `uid`, `account` and `folder`, and leaves out the long preview and the nested parts. A prompt inlining only `{{value}}` (an amount) keeps the subject in the item. Existing prompt tests keep passing unchanged.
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
