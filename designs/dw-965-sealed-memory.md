# Sealed memory (DW-965)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Goal

DW-719 keeps the person's bank inside the one conversation that read it: no memory, notes or sends.
An agent that manages the person's money therefore relearns everything each time.

This design adds **sealed memory**. An agent keeps information sealed to a sensitive scope, and it comes back only where that scope may be read. It is:
- a general feature, not specific to finance;
- on by default, on every hub (local Desk, Driftwerk, Patchwork and the rest);
- owned by one person and one agent;
- encrypted at rest;
- listable and deletable by the person, and forgotten by the agent on request.

## Rules for the implementation

- No TODOs, no partial implementations.
- Idiomatic, functional Rust that follows the crate's patterns: the `sign_in_state` store, `notices` routes, the `personal_access` checks, the `workforce_agent::personal` run flag.
- No comment that isn't strictly needed.
- No duplicated code: one keep path for memory and notes, one readability rule for every caller.
- Migrations are additive and in their own directory. Every applied migration stays untouched.
- Tests prove each leak path in the threat model is closed. They also prove that sealed recall works in the private place, across conversations, and for unwatched work that names the scope's tools.

## Concepts

### Scopes and seals

A **scope** names what makes information sensitive:
- `bank`: data from a personal connector. One scope per connector in `connector_binding::PERSONAL`. Today that list is `bank`, which BankSync serves. A connector added to `PERSONAL` gets its scope with no other change.
- `private`: what the person marked private ("keep this between us"), and topics the agent judges sensitive (health, HR, legal, personal relationships).

A **seal** is a non-empty set of scopes. An item sealed to several scopes is readable only where every one of them is readable.
- The strictest scope wins, so mixed sources never weaken the rule.
- An item may carry both `bank` and `private`, for example a health cost the agent saw in the bank. It is then readable only where the bank is readable, and never in a Slack DM.

The vocabulary lives in `workforce_common::seal`, a new module beside `connector_binding`:
- `PRIVATE`;
- `SEALED_SCOPES_KEY` (`"sealed_scopes"`);
- `scope_of_tool(tool)`, the personal connector a tool belongs to;
- `is_scope(name)`.

`Session` gains two methods. Both persist under `SEALED_SCOPES_KEY`, beside the existing `personal_read` flag, and a successor carries them:
- `read_scopes()`: the set saved in metadata. A session marked `personal_read` with no set returns every `PERSONAL` connector. Before this change, only a personal connector set that flag.
- `mark_read_scopes(scopes)`: adds to them, and sets `personal_read`.

### How a seal is chosen

The keep path computes the seal for every write. The agent never picks a scope that is weaker than the turn's:

`seal = run.scopes() ∪ ({private} if the agent asked for it, or nothing else applies)`

- **Derived from the run.** If the turn read a personal connector, or recalled a sealed item, the run's flag already carries those scopes, and every keep in that run includes them. Writing bank data tagged only as "health" is impossible.
- **Explicit.** `memory remember` with `sealed: true`, used when the person says "keep this between us" or the agent judges the topic sensitive, adds `private`.
- **Automatic.** `memory remember` and the `notes` writes (`write_daily`, `append_memory`, `write_profile`) in a run that read sealed data are kept sealed instead of refused.
  - Today they fail with `PERSONAL_KEPT_NOTHING`.
  - Now they return `status: "sealed"` and the scopes.
  - Layer, visibility, tags, lessons and team sharing do not apply to a sealed item, and the result says so. A sealed item is never a team, organisation or lesson memory.

### The run flag carries scopes

`workforce_agent::personal::RunPersonal` gains `scopes: Mutex<BTreeSet<String>>` beside `read`.

| Function | Behaviour |
|---|---|
| `calling(tool)` | Marks `scope_of_tool(tool)`. |
| `answered(output)` | When `personal_read` is true, marks the output's `sealed_scopes`, or every `PERSONAL` connector when the output lists none (a session read back from before this change). |
| `mark_scopes(scopes)` | Marks the run and its parents; no scopes, no mark. Used by a sealed recall and keep. |
| `scopes()` | The run's scopes: those marked, or every `PERSONAL` connector when the run is read but carries none. |
| `scoped_with(scopes, fut)` | Seeds a run from a session's saved scopes. `scoped(read, fut)` remains for its callers. |

`agent_turn` seeds the turn with `scoped_with(session.read_scopes(), …)`.

`turn_loop::extraction::note_personal_read` saves the run's scopes into the session's metadata. It uses the same patch it uses today, so a later turn of the conversation starts with them.

## Where a scope may be read: the private place

One fail-closed rule in `personal_access`:
- `seal_refusal(seal) -> Option<&'static str>`: why not every scope of `seal` may be read here, `None` when they may;
- `readable_scopes()`: every scope that may be read here. An item is recalled only when its seal is a subset, and where the set is empty nothing is read from the store at all.

Every sealed read and write calls it. Nothing else decides.

**A personal connector's scope** (`bank`) is readable exactly where the connector itself may be read, by DW-719's existing `why_not`:
- the person's own Desk DM (or a thread on it) or call, watched;
- work nobody watches, answering in that DM, whose `tools` name the connector and hold nothing that could carry the data on.

DW-719 keeps the bank to Desk, so a bank seal never surfaces in Slack.

**`private`** is readable in **the person's private place**, which is exactly one of these:
1. **Their own Desk DM (or a thread on it) or call** with the agent, watched. "Watched" means `attended`, not `relayed` by the overseer, and not descending from automation (`automated_origin()` is `None`).
2. **Their Slack 1:1 DM with the agent**, on any hub (local, Driftwerk, Patchwork). All of these hold:
   - no Desk scope;
   - `CURRENT_CHANNEL_ID` is an IM channel (`D…`). Slack only gives 1:1 IMs that prefix: multi-person DMs and channels are `G…` or `C…`;
   - `CURRENT_WORKSPACE_ID` is set, so the turn is of a message Slack delivered to the agent. A slash command carries none: it can be typed in a DM between two people (also `D…`) and answers `in_channel`, where the other person sees it;
   - `CURRENT_CHAT_ORIGIN` is true, so a person's message started this turn;
   - no automated origin;
   - no voice channel. A satellite speaker is in a room others share.

   An unset or empty channel id is **not** private. This deliberately differs from `classify_context_type`, which treats a missing id as a DM.
3. **Unwatched work answering in their Desk DM** (a job, a workflow it set up, a heartbeat, the overseer's relayed turn) whose `tools` name `memory` and nothing else. This is DW-719's rule with `memory` as the scope's tool: a bank query beside it would carry what it asks to the bank's service, so work naming the bank and `memory` recalls what is sealed to the bank alone.

Everywhere else, `private` is not readable:
- rooms and legacy rooms;
- shared and Slack channels, Slack threads in channels, multi-person DMs;
- monitors and webhooks;
- MCP turns (`mcp_turn`, `mcp_serving`), the coding worker and the CLI;
- other people's conversations;
- the overseer's own conversations (`memory_fence::in_boss_conversation()`), and its relays unless named;
- email;
- any surface this list does not name.

Ownership is checked separately. Every sealed row is keyed by `(identity_id, agent_id)`, which come from `user_config::current_identity_id()` and the tool's own agent, so a run only ever sees the seals the person in scope made with that agent. Another person, another agent, the boss or a sub-agent of another agent holds a different key and finds nothing.

### "Nothing beside the bank" admits `memory`

`beside_the_bank` (used by `why_not` and `job_refusal`) treats a `memory` entry (`memory` or `memory.<action>`) as safe beside the bank:
- its recall is hub-local;
- in a read run, its writes are sealed;
- its sends do not exist.

Without this, a job naming `bank` could never recall what it sealed. Every other tool is still refused beside the bank: `notes`, `messaging`, any connector, web, http, MCP.

## Storage

### A store of its own

Sealed items never enter `MemoryStore`. A new Postgres schema `sealed_memory`, with migrations in `crates/hub/migrations_sealed_memory/` and a `migrations.lock` entry, holds them.

Because they are absent from the memory store, every existing reader of memory is closed by construction:
- Weaviate and pgvector and their embeddings;
- the vellev mirror and read shadow (`memory_mirror`, `memory_shadow`, DW-676);
- consolidation, passive extraction, lessons;
- `count`, `overview`, `timeline`, `fetch_source`, the plain recall's search;
- `mcp_serving`, the preferences tool, the edge memory move, memory backups and exports.

```sql
CREATE TABLE root_wraps (
    wrap_id    UUID PRIMARY KEY,
    salt       BYTEA NOT NULL,
    m_kib      INTEGER NOT NULL,
    t_cost     INTEGER NOT NULL,
    p_cost     INTEGER NOT NULL,
    nonce      BYTEA NOT NULL,
    wrapped    BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE data_keys (
    key_id      UUID PRIMARY KEY,
    identity_id TEXT NOT NULL,
    agent_id    TEXT NOT NULL,
    nonce       BYTEA NOT NULL,
    wrapped     BYTEA NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (identity_id, agent_id)
);
CREATE TABLE items (
    item_id     UUID PRIMARY KEY,
    key_id      UUID NOT NULL REFERENCES data_keys (key_id) ON DELETE CASCADE,
    identity_id TEXT NOT NULL,
    agent_id    TEXT NOT NULL,
    seal        TEXT[] NOT NULL,
    nonce       BYTEA NOT NULL,
    ciphertext  BYTEA NOT NULL,
    kept_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX items_owner ON items (identity_id, agent_id, kept_at DESC);
```

What is visible in the clear:
- whose items they are;
- the seal's scope names;
- when each was kept.

These are needed to filter, list and erase without decrypting. The content is never visible in the clear. Neither is its topic, which lives inside the content.

An insert locks its data key's row (`FOR UPDATE`), then counts and inserts in the same transaction. Keeps of one person with one agent therefore go one at a time and never pass the cap. A keep that races a delete-all on another replica finds its key gone and retries once under a fresh key; the `items → data_keys` foreign key with `ON DELETE CASCADE` backs this, so an item never outlives its key.

### Encryption at rest (required)

The scheme reuses `workforce_crypto`, the vault's crate, with the vault's master key as the source. There are three tiers:

1. **KEK.** Argon2id derives it from the vault master key (`Vault::read_master_key`: `WORKFORCE_VAULT_KEY` or the key file), over a salt kept in `root_wraps`. This is how `sign_in_state` derives its key.
2. **Root key.** A random 32-byte key, generated once per hub, wrapped by the KEK into a `root_wraps` row. AAD: `workforce-sealed-memory/root/v1`.
3. **Data key (DEK).** One `workforce_crypto::Dek` per `(person, agent)`, wrapped by the root key (`MasterKey::wrap_dek`, bound to its key id) into `data_keys`.

Each item is AES-256-GCM under its owner's DEK:
- a fresh random 96-bit nonce per row;
- AAD = `wfsm1 ‖ key_id ‖ len‖identity ‖ len‖agent ‖ item_id ‖ len‖seal joined ‖ kept_at (µs)`.

A row copied to another person, agent, seal or key, or redated, therefore fails to open. Lowering a row's seal in the database (`{bank}` → `{private}`) breaks its tag, so a database writer can't widen where an item is read. A row that fails to open is skipped and logged without content, and never returned.

**Why a root key, not the KEK directly.** The vault's passphrase can rotate (`workforce vault rotate-key`). Data wrapped straight under a passphrase-derived key would be lost at `retire-key`. With a root key, rotation is one new wrap row, not a re-encryption.

### Startup, replicas and rotation

**Startup** (`sealed::open(config)`, beside `sign_in_state::open`):
1. Run migrations.
2. Under `pg_advisory_xact_lock(hashtext('sealed_memory.root'))`, try each `root_wraps` row with the current passphrase. Argon2 runs per distinct salt, in `spawn_blocking`.
3. If none exist, generate the root key and insert its first wrap inside the same lock. If data keys are stored while no wrap is, it refuses: a new root would open none of them.

A failure to open (Postgres unreachable at boot) is retried in the background with backoff, so no replica stays without sealed memory while another has it. A vault key that opens no root is not retried.

With 2+ replicas the lock means exactly one root key is ever made. Every replica derives the same KEK from the same passphrase and the same salt, and unwraps the same root. No state is held in memory but the root key:
- DEKs are read and unwrapped per request, never cached, so a delete-all on one replica is in force on every other at once;
- a keep's DEK is made with `INSERT … ON CONFLICT (identity_id, agent_id) DO NOTHING` followed by a read, so two replicas racing for a person's first item agree on one key.

If wraps exist but none opens with this passphrase, the store is **unavailable**. It never makes a second root:
- it logs one error naming the cause (the vault key changed without `rotate-key`);
- every sealed action is refused with words to that effect.

**Rotation:**
- The `--data-dir` branch of `rotate-key` rotates a file vault without a config, so it can't reach Postgres. A hub that keeps a file vault but sealed memory in Postgres must rotate with `--config`. Otherwise its root stays closed (never replaced), and nothing is lost until it is.
- `workforce vault rotate-key --config` with a new passphrase first calls `sealed::postgres::rotate(config, new_passphrase)`, then rotates the vault. That inserts a wrap of the same root key under the new passphrase's KEK, on a fresh salt. A failure there leaves the vault as it was.
- `retire-key` first calls `sealed::postgres::retire(config)`, which deletes the wraps the configured passphrase can't open. It refuses if none would remain, before the vault retires anything.
- The `--data-dir` branch prints that a hub keeping sealed memory in Postgres must rotate with `--config`.

The root key itself is never rotated: compromise of the database alone yields nothing.

**Crypto-shredding.** Deleting everything a person sealed with an agent deletes their `data_keys` row, and the cascade removes the items. After that, any copy of the ciphertext anywhere (backups, WAL, a replica) needs a DEK that no longer exists in the live database. Backups taken before the delete still hold the wrapped DEK until they age out. The same is true of the vault and of Weaviate's backups, and the runbook already says so.

### No Postgres or no vault key

- The local Desk hub runs embedded Postgres with `[postgres] enabled` and its vault in Postgres (`desk-hubd`'s config).
- Driftwerk and Patchwork run Postgres.

A hub without Postgres, or without a vault master key, has nowhere to keep a seal safely. It keeps today's behaviour: the keep is refused with `SEALED_NOWHERE` ("nothing is kept from this conversation: this hub has nowhere to keep it sealed"), and sealed recall returns nothing. No file or in-memory fallback is offered, because neither is shared across replicas and the file would hold the data key beside the data.

## Recall

**No embeddings.** Embedding sealed text sends it to an embedding service and stores a vector that leaks its meaning. Recall instead reads the owner's rows, opens those whose seal is readable here, and ranks them in process:
- the case-folded query words are scored against each item's words. Words under three letters and common words (`the`, `what`, `about`…) are dropped, so a recall about something else never brings a sealed item into the turn, nor marks it;
- ties go to the most recent;
- a blank query lists most recent first, for the `sealed` action only. A plain `recall` with a blank query adds nothing sealed.

One person's items with one agent are few. A keep past `SEALED_MAX` (2,000) is refused with words that ask the agent to forget older ones first, so the read stays bounded.

**Memory actions:**

| Action | Behaviour |
|---|---|
| `recall` | As today. Where any sealed item is readable and matches, it adds `sealed: [{id, content, scopes, kept_at}]`. |
| `sealed` (new) | Lists every sealed item readable here (matching `query` when given), newest first. Refused, with why, where nothing sealed may be read. |
| `forget` with a `sealed-<uuid>` id | Deletes that item. Allowed where its seal is readable, by its owner only. |
| `forget_sealed` (new) | Deletes everything the person sealed with this agent, in every scope. This is crypto-shredding. It can't be undone, so it is allowed only with the person there (`attended_refusal`): their watched Desk DM or call, or their Slack DM; never work nobody watches, where injected text could ask for it. |

**Every sealed keep or read marks the run.** A keep, or a `recall` or `sealed` that returns sealed items, calls `personal::mark_scopes(their scopes)`, and its output carries `personal_read: true` and `sealed_scopes`. CLI-engine turns, whose calls pass through `mcp_gate`'s `answered`, are marked the same way.

The whole DW-719 fence then applies to the conversation, with no new code:
- plain memory, notes and workflow and playbook saves become sealed keeps or stay refused;
- `agent_message` sends are refused;
- trace capture skips it;
- the session is saved `personal_read` with its scopes, so it is kept from the digest, consolidation, passive extraction, experiential learning, the serve feed, `tool_session` and other sessions' reads.

**Recall is through the tool only.** Nothing sealed is put into a prompt by the hub, so nothing reaches a turn that didn't ask in a place that may read it.

## The person in control

**In conversation**, in any private place, the person can ask:
- "what do you keep sealed about me?" → `memory sealed`;
- "forget that" → `forget` with the item's id;
- "forget all of it" → `forget_sealed`.

**In Desk**, new owner-only routes mirror `notices/routes.rs`. The caller is `HubConversations::person` and the agent is checked by `HubConversations::agent`:

| Route | Returns |
|---|---|
| `GET /api/desk/agents/{agent}/sealed` | `{ items: [{ id, content, scopes, kept_at }], full }`, every scope, opened for the person. This is the person's own app, signed in as them. `full` says the cap is reached, so Desk tells the person too. |
| `DELETE /api/desk/agents/{agent}/sealed/{id}` | `{ forgotten: 1 }`, or 404 when it isn't theirs or is gone |
| `DELETE /api/desk/agents/{agent}/sealed` | `{ forgotten: n }` |

There is no admin route, and no parameter names another person. An admin can erase a person (below) but never read their seals. A hub with the store installed says `desk.sealed` on its Desk link, and Desk shows the section only for such a hub.

**Desk** (`workforce-desk`) gets a **Sealed memory** section in the agent's settings (`src/crew/AgentSettings.tsx`), next to the agent's other per-agent records. It is built from the existing settings rows and the design tokens, with no new colours:
- it lists each item's text, its scopes in words ("Bank", "Private"), and when it was kept;
- each item has a Forget button;
- **Forget all** asks for confirmation;
- an empty state, a "full" note at the cap, and an "isn't kept on this hub" state for a hub that answers 404/405. A hub that doesn't say `desk.sealed` shows no section.

Remote hubs' agents appear in Desk the same way, so the same section serves them.

**Erasure and merges.** `identity_lifecycle`'s `Memories` holding covers sealed items beside memories:
- **Owners and held:** count them per agent (`identity_counts`), so orphan clean-up and the admin's preview see them. Only counts, never content.
- **Delete:** deletes the person's `data_keys` rows on every agent, which cascades to their items (`erase_identity`).
- **Merge** (one person's two names): opens each item under the old name, seals it afresh under the new name's key (keeping its seal and when it was kept), and only then deletes it under the old name; at the end it shreds the old key. A merge stopped part way (the new name full) leaves nothing twice and picks up where it stopped. The AAD binds the owner, so a rename in place could never open.

## What stays blocked

- `agent_message` sends in a run that read sealed data, as today.
- Outward tools (Slack posts, email, web) in a **watched** private place are as DW-719 decided for the bank: the person is there, and asked. Unwatched work that recalls anything names nothing outward (the unwatched rule), and a sealed item never surfaces in a Slack channel turn, because a channel is not a private place.
- Plain memory, team and organisation memory, lessons, and notes into plain storage, from such a run. Writes there become sealed keeps.
- Workflow and playbook saves from such a run (`PERSONAL_KEPT_NOWHERE`), as today.
- The bank tools anywhere but Desk, as today.
- Desk Memory (session notes, gists, its vellev index) harvests Claude Code and Codex sessions only, never hub agents' conversations. Nothing changes there.

The messages are reworded from "the person's bank" to "the person's private data" where they now cover both. The bank-specific texts in `personal_access` stay.

## Threat model

| # | Path | How it is closed | Test |
|---|---|---|---|
| T1 | Recall in a room, a shared or Slack channel, a channel thread, a multi-person DM | `readable` refuses: not a private place | `sealed_items_never_come_back_outside_the_private_place` |
| T2 | Recall by a monitor, webhook, heartbeat, job or workflow that doesn't name the scope's tools | Unwatched rule (DW-719) | `unwatched_work_recalls_only_naming_the_scope` |
| T3 | Unwatched work naming the scope plus an outward tool | `beside_the_bank` still refuses everything but personal tools and `memory` | same |
| T4 | Other people's conversations | Rows keyed by `current_identity_id()`, AAD bound to it | `another_person_never_sees_or_forgets_them` |
| T5 | Other agents, sub-agents of other agents | Rows keyed by the tool's own `agent_id`, AAD bound to it | `another_agent_never_sees_them` |
| T6 | The overseer (boss) conversation, its relayed turns | `in_boss_conversation()` and `relayed` refuse `private`, and bank as DW-719 does | `the_boss_never_recalls_them` |
| T7 | `count`, `overview`, `timeline`, plain recall search, `fetch_source`, pin | A separate store. These never read it | `a_sealed_keep_never_reaches_the_memory_store` (a recording `MemoryStore` sees no call) |
| T8 | Consolidation into plain memory, passive extraction, lessons, digest, experiential learning | The separate store, plus a sealed read marks the session `personal_read`, which each already skips | `a_sealed_recall_marks_the_run_and_session` |
| T9 | vellev mirror and read shadow (DW-676) | They mirror `MemoryStore` writes only, and sealed items never are those | covered by T7 |
| T10 | Embeddings and semantic search | Sealed items are never embedded. Recall is keyword over opened rows | T7 |
| T11 | Laundering: recall sealed, then write plain memory or notes, or send | Recall marks the run, and memory and notes writes become sealed keeps with the recalled scopes. `agent_message` is refused | `recalled_then_kept_stays_sealed_to_the_same_scopes`, `recalled_then_sent_is_refused` |
| T12 | Downgrade: bank data kept as "health" to surface in Slack | The seal always includes the run's scopes, and `{bank, private}` needs both readable | `a_bank_read_run_can_t_seal_below_the_bank` |
| T13 | Database reader, backups, exports, WAL | AES-256-GCM under a per-owner DEK wrapped by a root key wrapped by the vault KEK. Raw rows hold no plaintext | `rows_hold_no_plaintext` |
| T14 | Database writer widening a seal or moving a row | AAD binds seal, owner, agent, id and key, so it fails to open and is skipped | `a_row_moved_or_resealed_does_not_open` |
| T15 | Delete leaves data behind | Delete removes the row. Delete-all removes the DEK, and the cascade removes items, so remaining copies are unopenable | `forget_all_shreds_the_key` |
| T16 | Replica keeps decrypting after delete | DEKs are never cached | `a_delete_on_one_replica_holds_on_the_other` |
| T17 | Two replicas make two root keys or two DEKs | Advisory lock for the root, `ON CONFLICT` for a DEK | `replicas_share_one_root_and_one_key` |
| T18 | Passphrase rotation loses data | One root wrap per passphrase. `rotate` adds, `retire` prunes and refuses to strand | `rotation_keeps_seals_readable`, `retire_refuses_to_strand` |
| T19 | Admins | No admin route. The Desk routes serve only the caller's own. Erasure deletes without reading | `routes_serve_only_the_caller_s_own` |
| T20 | Logs | No sealed content or key is logged. Errors name ids and causes only. `workforce_crypto` errors carry no material | review plus `failures_name_no_content` |
| T21 | MCP serving, coding worker, CLI tools | Not a private place: no Desk scope, and not a Slack DM chat turn | T1 |
| T22 | Transcripts | The private conversation's transcript holds what was said and recalled in it, as today for bank reads. It is marked `personal_read`, and every reader of other sessions skips it | existing DW-719 tests plus T8 |
| T23 | Workflow outputs, scheduler results posted to channels | A job reading sealed data must answer in the person's DM (`job_refusal`) and name nothing outward | existing `job_refusal` tests plus T3 |
| T24 | A hub without Postgres or vault key | Refused (`SEALED_NOWHERE`), never a weaker store | `a_turn_that_read_the_bank_remembers_nothing_on_a_hub_without_sealed_memory` |
| T25 | A slash command typed in a DM between two people (`D…`, answered `in_channel`) | No workspace on the turn: not the person's Slack DM | `sealed_items_never_come_back_outside_the_private_place` |
| T26 | A recall about something else matching on `the`/`on` and pulling bank data into an unrelated turn, marking it for good | Short and common words are dropped; a blank plain recall adds nothing sealed | `a_recall_about_something_else_brings_nothing_sealed_and_marks_nothing`, `ranking_prefers_the_most_words_shared_then_the_newest` |
| T27 | Root wraps deleted while data keys remain: a new root silently made | Refused while data keys are stored | review |
| T28 | A merge stopped at the cap duplicating items on retry | Each item is deleted under the old name once kept under the new | `a_merge_moves_every_item_sealed_afresh_and_counts_follow` |
| T29 | A recall that finds nothing sealed marking the run read, and so sealing all it keeps to the bank | Marking no scopes marks nothing | `a_recall_about_something_else_brings_nothing_sealed_and_marks_nothing`, `a_run_keeps_the_scopes_it_read_and_hands_them_up` |
| T30 | Outward tools (Slack posts, email, web) in a watched private place after a sealed recall | As DW-719 (`designs/robin-personal-banking.md`): bank data goes nowhere but the person's own turn, and a watched turn is the person's to direct. Unattended work that reads anything sealed names nothing outward, and delivers only in their Desk DM | `unwatched_work_recalls_only_naming_the_scope_and_nothing_outward`, existing `job_refusal` tests |
| T31 | Reading back a conversation that read only `private` marking the run `bank` | `sessions` read-back carries the session's scopes and is found only where they are readable | `a_conversation_sealed_private_is_found_only_where_private_is_read` |
| T32 | An injection in unwatched work shredding everything sealed | `forget_sealed` needs the person there | `forgetting_is_the_person_s_where_the_seal_may_be_read_and_forget_all_reaches_every_scope` |

## Changes, by file

| File | Change |
|---|---|
| `crates/common/src/seal.rs` (new) | Scopes, `SEALED_SCOPES_KEY`, `scope_of_tool` |
| `crates/common/src/session.rs` | `read_scopes`, `mark_read_scopes` |
| `crates/agent-runtime/src/personal.rs` | Scopes on the run flag |
| `crates/hub/src/personal_access.rs` | `seal_refusal`, `readable_scopes`, the private place, `memory` beside the bank |
| `crates/hub/src/sealed/mod.rs` (new) | `SealedMemory` (keep, items, forget, forget_all, erase), `SealedRows`, ranking, install |
| `crates/hub/src/sealed/keys.rs` (new) | Root key: open, rotate, retire |
| `crates/hub/src/sealed/postgres.rs` (new) | `SealedRows` on Postgres, migrations |
| `crates/hub/src/sealed/turn.rs` (new) | The keep and read path in a turn: seal choice, readability, run marking |
| `crates/hub/src/sealed/routes.rs` (new) | Desk routes |
| `crates/hub/src/memory_tool.rs` | `sealed` param, sealed recall, `sealed` and `forget_sealed` actions |
| `crates/hub/src/notes_tool.rs` | Writes in a read run become sealed keeps |
| `crates/hub/src/turn_loop/extraction.rs` | Saves scopes |
| `crates/hub/src/agent_turn/mod.rs` | Seeds scopes |
| `crates/hub/src/identity_lifecycle/conversations.rs` | Counts, merges and erases seals |
| `crates/cli/src/main.rs`, `gateway.rs` | Open and install at startup, routes, the `desk.sealed` feature |
| `crates/cli/src/main.rs` (vault commands) | Rotate and retire hooks |
| `migrations.lock` | New migration |
| `workforce-desk` `src/crew/SealedMemory.tsx`, `src/crew/sealed.ts`, `src/crew/AgentSettings.tsx` | The Desk section, with tests |

## Tests

Each threat-model row names its test. Beyond those:

- **Across conversations.** Turn A in the person's Desk DM reads the bank and keeps "rent is due on the 3rd". Turn B in a new DM conversation recalls it.
  - A Slack DM can't recall it, because its seal is `{bank}`.
  - A `private` item kept in a Slack DM is recalled in the person's Desk DM.
- **Unwatched.** A job in the person's DM naming `bank` and `memory` recalls the bank seal. One naming `memory` alone recalls `private` seals. One naming `memory` and `slack.post_message` recalls nothing.
- **Notes.** `append_memory` in a bank-read run returns `status: sealed` with scope `bank`, and `memory recall` in a later DM finds it.
- **Postgres store**, using `with_test_pool`: round trip, raw rows hold no plaintext, AAD binding, cascade on delete-all, cap, two instances (root, DEK, delete visibility), rotation and retirement, a foreign passphrase making the store unavailable.
- **Routes**: list, delete one, delete all, another person's id doesn't delete, an unknown agent is a 404, an older hub without the store returns `Unavailable`.
- **Desk**: the section lists, forgets one, confirms and forgets all, and renders the empty and unavailable states, all in tokens.

## Risks

- **Transcripts stay plaintext.** A private conversation's transcript holds what was recalled into it, as DW-719's bank reads do today. The seal protects the long-term store and everything derived from it, not the conversation's own record. That record is fenced by `personal_read`.
- **Backups before a delete-all** still hold the wrapped DEK and ciphertext until they age out, as with the vault and Weaviate.
- **A file-vault hub rotated with `--data-dir`** leaves sealed memory closed until the old key is put back, as above.
- **A Slack DM is private only as far as Slack is.** Slack workspace admins with export rights can read DMs. This is the same trust the hub already gives Slack DMs for relationship tracking.
