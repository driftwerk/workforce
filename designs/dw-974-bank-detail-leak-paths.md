# Bank and financial details never reach plain text (DW-974)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Goal

Sealed memory (DW-965) gives bank and financial details a home that is encrypted at rest. Older paths, written before it, can still put those details into plain text. This design closes every one of them:
- one shared classifier and masker;
- every sink either routes the data to sealed memory or masks it;
- a job finds what was already written, and moves or masks it, reporting what it changed;
- it all holds with two or more hub replicas.

## Rules for the implementation

- No TODOs, no partial implementations.
- Idiomatic, functional Rust that follows the crate's patterns:
  - `redact::redact_spans` for span merging;
  - the `MemoryStore` decorators (`GroupTagged`, `ShadowedMemory`);
  - `session_redaction`'s sweep and its stats;
  - `workforce_agent::personal` for provenance;
  - `LeaderGate` for singleton work.
- No comment that isn't strictly needed.
- No duplicated code:
  - one classifier, used by every sink;
  - one provenance rule;
  - the existing secret catalogues extended by calling the classifier, never by copying its patterns.
- No new migration: the backfill is a job, and nothing new is stored.
- Tests for every path in the table below, and false-positive tests for the classifier.

## What counts as bank and financial data

There are two layers. Pattern matching alone can't tell a balance tied to an account from an invoice total, and the Driftwerk and Patchwork Slack talk about money all day. So identifiers are found by content, and balances and transactions by where they came from.

### Layer 1: identifiers, by content (`workforce_common::financial`)

These are strict detectors, each validated, so ordinary numbers never match:

| Kind | Label | Rule |
|---|---|---|
| IBAN | `IBAN` | Two letters, two check digits, then 11–30 alphanumerics in optional groups of four (spaces allowed). The length must match the country's IBAN length (the ISO 13616 registry table), and it must pass the mod-97 check. Lower or mixed case is accepted. |
| Card number | `CARD_NUMBER` | 13–19 digits, in one run or in groups split by single spaces or hyphens, with no digit or letter either side. It must have a card network's prefix (Visa 4, Mastercard 51–55 or 2221–2720, Amex 34/37, Discover 6011/644–649/65, JCB 3528–3589, Diners 300–305/36/38, UnionPay 62, Maestro 50/56–69). It must pass the Luhn check. |
| Sort code with account | `BANK_ACCOUNT` | A UK sort code (`NN-NN-NN`, `NN NN NN` or `NNNNNN`) followed within a few characters by an 8-digit account number, or either one after its keyword. |
| Account number | `BANK_ACCOUNT` | 6–17 digits within 24 characters after a keyword: "account number", "account no", "acct", "a/c", "acc no", "routing number" or "ABA". Words or punctuation may sit between them. |
| Sort code | `SORT_CODE` | `NN-NN-NN` or `NN NN NN` within 24 characters after "sort code" or "sort-code". A bare `NN-NN-NN` never matches, because dates look the same. |

Masking keeps the form the bank adapter already uses (`bank/model.rs` `masked`):
- an IBAN, card or account number becomes `•••• 1234`, its last four;
- a sort code becomes `••-••-••`.

This means:
- the person can still recognise which account is meant;
- a payment card shows only what PCI DSS allows, its last four digits;
- masking is idempotent, because `•••• 1234` and `••-••-••` match no detector. The adapter's own output is left as it is.

The API:

```rust
pub struct Finding { pub start: usize, pub end: usize, pub kind: Kind }
pub enum Kind { Iban, CardNumber, BankAccount, SortCode }
pub fn findings(text: &str) -> Vec<Finding>;
pub fn contains(text: &str) -> bool;
pub fn mask(text: &str) -> Cow<'_, str>;
pub fn mask_json(value: &mut Value) -> bool;
```

- `contains` is cheap: a byte pre-check for a run of six digits, or an IBAN's head, skips the regexes for most text.
- `mask_json` masks every string leaf, and also any number or string under a key that names an identifier: `iban`, `account_number`, `accountNumber`, `sort_code`, `sortCode`, `card_number`, `cardNumber`, `pan`, `routing_number`. JSON from a connector carries these as bare values with no keyword before them.

The string walk reuses `redact`'s JSON walk. That walk becomes `redact::map_json_strings(value, depth, f)`, and `redact_json_strings` is that walk with `redact_secrets`.

### Layer 2: balances and transactions, by provenance

A balance or transaction is bank data when it came from the bank:
- **A tool's answer.** It came from a personal connector's tool (`seal::scope_of_tool`).
- **A run's text.** It was produced in a run that read one (`workforce_agent::personal::read()`).
- **A session's text.** It was produced in a session marked `personal_read`.

One rule in `workforce_agent::personal` decides this:

```rust
pub const PRIVATE_TEXT: &str = "[private: read from the person's bank or sealed memory]";
pub fn shown(text: &str) -> Cow<'_, str>        // PRIVATE_TEXT in a read run, else financial::mask(text)
pub fn shown_for(read: bool, text: &str) -> Cow<'_, str>
pub fn tool_output_kept(tool: &str, output: &Value) -> Value   // a personal tool's answer whole, else mask_json
```

`shown` serves sinks inside the run. `shown_for` serves sinks outside it that know the session's flag.

**FreeAgent is not added to `PERSONAL`.** It is a business accounting tool that staff use outside Desk, and adding it would hide it there. Its account identifiers are masked by Layer 1 at every sink. Its balances and transactions are company books. People already share those with the agent in team places, so they stay readable where the tool is.

## Transcripts: what changes from DW-965's T22

DW-965 accepted that a private conversation's transcript holds what it read. DW-974 closes this:

1. **A personal connector's tool answer is never stored.** `SessionMessage::tool` keeps a bank tool's input, name, timing and success, but its `output` and `error` become:

   ```json
   {"sealed": "bank", "note": "<PRIVATE_TEXT>"}
   ```

   - The model saw the real answer inside the turn.
   - Tool rows are not replayed to the model in later turns (their content is the headline only).
   - A later turn that needs the figures calls the bank again, or recalls what it kept in sealed memory.
   - `message_scopes` still finds the bank from the row's `name`, so the session stays marked.

2. **Every other tool's answer and error** is stored through `financial::mask_json`.
3. **The person's and the agent's own words** in their private conversation stay readable, because it is their conversation and `personal_read` fences it from every other reader. Identifiers in those words are masked at rest:
   - assistant rows at write time, in `add_redacted_assistant_message` and the failure rows;
   - the person's rows by the sweep (below), once the session has been idle for `SCHEDULED_IDLE`. Masking the person's message while it is being written would hide from the model the IBAN they just asked it to use.
4. **Compaction and rollover summaries** are kept in the same, fenced session, and are masked at write time.

The agent keeps what it needs through sealed memory. `memory remember` with content holding an identifier is routed there (below).

## Every path, and what it does now

| # | Path | Chokepoint | What happens now | Test |
|---|---|---|---|---|
| P1 | Memory tool `remember`, and `pin` | `memory_tool::execute` | Content that `financial::contains` is a sealed keep (`seal_for_keep(true)`: the run's scopes plus `private`). Where it can't be sealed (no store, not a private place, the cap is reached), it is kept masked and the answer says why. | `remembering_an_iban_keeps_it_sealed`, `where_it_can_t_be_sealed_it_is_kept_masked` |
| P2 | Notes writes (`write_daily`, `append_memory`, `write_profile`, `write_human`, `write_technical`), and the flush and technical-log writers | `notes_tool::execute`, `DailyNotesMemoryWriter` | As P1: a sealed keep, else masked. In a read run every keep is sealed, and the flush and technical-log writers write nothing | `notes_with_an_iban_are_sealed_in_the_dm_and_masked_elsewhere`, `a_read_run_writes_no_note_in_plain_text` |
| P3 | Every other memory writer: passive extraction, lessons, preferences, consolidation, compaction flush, edge and sqlite moves, config-written memory, the vellev mirror | A new `Masked` `MemoryStore` decorator (`workforce_memory::masked`), wrapped by `state::resolve_memory_store_as` and the store `mcp_serving` builds | `remember` masks content and tags, and `update_tags` and `add_tag` mask tags. In a read run, `remember` is refused: everything such a run keeps goes through the sealed path | `the_store_never_keeps_an_identifier`, `a_read_run_keeps_nothing_plain_through_the_store` |
| P4 | Self-learning items and nodes | `self_learning::record`, `record_node` | The tool's input is masked before it is read, so the claim, title, body and the backing memory hold no identifier | `learned_knowledge_holds_no_identifier` |
| P5 | A bank tool's answer in history | `SessionMessage::tool` | Replaced whole (Transcripts 1) | `a_bank_answer_is_never_stored` |
| P6 | Any other tool's answer and error in history | `SessionMessage::tool` | `mask_json` | `tool_answers_are_stored_masked` |
| P7 | Assistant rows, failure rows, compaction and rollover summaries | `add_redacted_assistant_message`, `records.rs` failure rows, `compaction::produce_carryover_summary`'s row, `rollover::seed_summary` | Masked at write | `summaries_are_masked` |
| P8 | The person's rows, and what was written before this change | `session_redaction` sweep, generalised to `scrub_session` (below) | Secrets and identifiers masked. Bank tool answers replaced. Archives too | `the_sweep_masks_and_replaces_and_reports` |
| P9 | Floor turn log: task, step, wait, answer, question | `PgFloorStore::apply` (every op, `TurnOp::masked`), `floor::agents` steps, `desk_crew::observe` end | Every op is masked before it is written. A bank tool's step shows its name only. A turn that read something private ends with `PRIVATE_TEXT` as its answer (`personal::noting`, or the run's tool answers and the session's flag) | `ops_are_kept_with_identifiers_masked`, `the_floor_never_shows_a_read_turn`, `an_unread_turn_s_answer_is_kept_masked` |
| P10 | Floor gists and paragraph | `PgFloorStore::put_gist` (`Gist::masked`) and `put_summary` | Gists are written only from the turns stored under P9, so nothing private reaches the model. The written text is masked before it is put | `ops_are_kept_with_identifiers_masked` |
| P11 | Notices and popups, and their Slack copies | `notices::send::admitted` | Title and body masked. A notice sent from a read run is kept as "Something private from the agent" with the body "Open your conversation with them to read it", so neither the ledger nor the Slack copy holds it | `a_notice_from_a_read_run_says_nothing_private` |
| P12 | Needs-you items and approval cards | `runner::approval_detail` (every approval card, Slack and Desk), `sentinel_asks`, boss ask cards (`boss_links::asks`), Desk updates | The shown detail is built from a masked copy of the input, and the shown texts are scrubbed. The pending call's own input is kept verbatim, because it is the call that will run, and it is deleted when decided | `approval_detail_prefers_tool_summary_then_falls_back_to_shape` |
| P13 | Slack posts the hub makes itself | `slack_manager::sanitize_outbound` (and through it `boss_links`, `boss`), plus the callers that bypass it: `boss_links/slack.rs` `post`, `scheduler::slack_dm`, and Claude Code chat's `outbound` and `text_outbound` (every card, edit and answer) | Text masked, and blocks through `mask_json` | `slack_posts_mask_bank_details` |
| P14 | Email relays | None: the hub sends no email of its own. `email_journal` keeps message ids and folders, never bodies | Nothing to change | review |
| P15 | Logs, formatted | `logging::setup_logging`'s fmt writer, the `BufferLayer` | A `MaskingWriter` masks each formatted event, and the buffer masks each message | `logged_lines_are_masked` |
| P16 | Logs exported to Sentry and OTLP | `sentry::init`'s `before_send` (message, exception, extra, tags and the tracing fields `sentry-tracing` puts in `contexts`) and `before_breadcrumb`; a masking `LoggerProvider` wrapper the tracing bridge logs through (a `LogProcessor` can't change attributes); a masking `SpanExporter` for spans, whose events are the log lines inside them | Messages, bodies, attributes and span events masked | `sentry_events_are_masked`, `exported_logs_are_masked`, `exported_spans_are_masked` |
| P17 | Log lines carrying a turn's text | `turn_event::emit_line` (task, response), `advisor_loop` previews, vLLM's text-delta line | Through `personal::shown`, and a bank tool's preview through `tool_output_kept` | `a_read_turn_logs_nothing_it_read` |
| P18 | Execution traces | `runner::redacted_tool_result_trace`, and the rounds written at `write_round` | Rounds are masked too. Read runs are already skipped (`trace_writer`) | `trace_rounds_are_masked` |
| P19 | Artifact index | `artifact_index::indexed_text` | Masked before it is embedded or indexed | `the_artifact_index_holds_no_identifier` |
| P19b | Training chunks (ingested source documents) | `training::pipeline::chunk_body`, and the chunk's tags | Masked before they are hashed and kept, whatever memory store the hub or the CLI opened. The original upload stays where it was stashed, as the person's own file (P23) | `chunk_body_masks_bank_details` |
| P20 | Desk Memory, handoff, knows, sight | `HubRedactor::stored` (`desk_memory.rs`) | Its spans include `financial::findings` | `desk_memory_masks_identifiers` |
| P21 | Desk rooms, line (and its edits), boss outbox, ticket comments, Needs-you items, boss decisions, handed requests and their words owed, said-done, the boss inbox (hub-side Desk crate) | `rooms.rs`, `line_store.rs`, `boss_outbox.rs`, `ticket_comments.rs`, `open_item_store::item_open` (`NewItem::masked`, its key too), `decision_store`, `handed_store`, `said_done_store`, `boss/store/postgres::record_in` | Text masked at write | `desk_shared_places_mask_identifiers` |
| P21b | Boss conversations' CLI transcripts | `boss::transcript::KeptTranscripts::keep` | Masked before they are hashed, compressed and kept, so a conversation put back on another replica holds no identifier | review |
| P21c | Cost rows, the sentinel audit log | `CostTracker::record` (`description`), `sentinel_asks::AuditLog::ran` (`detail`) | Masked at write | review |
| P22 | Session and agent exports | `gateway::session_export`, `transfer::export` | The session export through `mask_json`; a bundle's transcripts through `scrub_jsonl` (the sweep's step), and its memories masked | covered by `scrub_message` tests |
| P23 | Attachments | `desk_attachments` | The person's own files in their own conversation, served only to them, for the retention period. They are not text the hub wrote. A file the agent makes in a read run is a tool call the person asked for in their private place (DW-719). Nothing to change | review |
| P24 | Digest, consolidation, extraction, experiential learning, `tool_session`, `sessions` read-back | Existing `personal_read` gates | Unchanged. P3 and P8 mask identifiers in unmarked sessions | existing |
| P25 | Desk app (`workforce-desk`) | None: it keeps no conversation text (only choices and digests in localStorage) | Nothing to change | review |
| P26 | Desk tickets and plans, workflow run state, decision records | None, by choice | Tickets and plans sync both ways with Linear and Jira, so a masked body would be written back over the tracker's. A workflow's variables are what its later steps run on. Decision records are kept only where an install turns them on, as evaluation data | review |

## The scrub: one sweep for secrets and identifiers

`SessionStore::redact_secrets_in_session` becomes `scrub_session`, with the same contract (in place, under the store's lock, idempotent, dry run). Its per-message step `redact_message_secrets` becomes `scrub_message`:

```rust
pub(crate) fn scrub_message(msg: &mut SessionMessage) -> bool
```

It does three things:
- `redact_secrets` on content and string leaves;
- `financial::mask` and `mask_json`;
- for a tool row whose `name` is a personal connector's, it replaces the output and error (P5).

It is the same function P5 and P6 use at write time, so stored rows and swept rows agree. `RedactionStats` gains `messages_masked`, which counts rows where an identifier or bank answer changed, beside the secrets count. The sweep's report and its `sentinel.audit` line say both.

### The backfill job (`crates/hub/src/financial_backfill.rs`)

The job is idempotent and reports what it changed. It runs:
- once at startup, under the `LeaderGate`, so one replica runs it at a time;
- on demand, through the manual sweep's admin route (`POST /api/sessions/redact`), which returns the report. The route refuses on an instance that isn't the leader.

| Store | What it does | Reported as |
|---|---|---|
| Sessions | Not this job: the scheduled scrub's cursor is renamed for the scrub that masks, so every agent's sweep starts again from the first session and drains its backlog in batches. The admin route's manual sweep does all at once | `messages_masked` in the sweep's report |
| Memories | Lists each person's memories with the agent (`identities`, then a list per identity). One whose content holds an identifier is kept sealed (`SealedMemory::keep` under `{private}`, its owner and agent), with each of its tags that holds one, then removed with `purge_memories`, which reaches Weaviate, pgvector and the vellev mirror. One whose tags alone hold it is sealed the same way, then only those tags are masked. Where the hub keeps nothing sealed, or the person keeps all they may, it is left whole. Memories kept for no person are no one's to seal, and are left | `memories_sealed`, `memories_left` |
| Notes files | A person's notes (`memory/users/<id>/…`, `users/<id>.md`): each line that masking the whole file changes is sealed to them, together with the line its label is on (or the words above, for one found without a label), then the file is rewritten masked, only if it still says what was read. Notes that are no one's (`MEMORY.md`, the agent's shared `memory/`) are left | `notes_sealed`, `notes_left` |
| Floor | Turns (task, doing, answer, question), gists and paragraphs, rewritten masked in place by `PgFloorStore::mask_stored` | `floor_rows_masked` |
| Desk shared places | Rooms, line, outbox and comments, rewritten masked in place | `desk_rows_masked` |

Seal-then-purge order means a crash in between leaves the item twice: sealed, and plain once more until the next run. It never leaves it lost. The next run finds the plain copy, seals it again and purges it. An item is sealed once per run. Sealed ids are random, so a second keep of the same content is a duplicate the person can forget. To avoid that, the job first recalls the owner's sealed items and skips a keep whose exact content is already sealed.

With two replicas:
- the leader gate means only one runs the job, at boot and on demand (the route refuses elsewhere);
- in that process, runs queue on one lock, so a boot run and an asked-for run never overlap;
- every step is idempotent, so a run interrupted by a leader change is finished by the next leader. Masked text matches no detector. A sealed keep is skipped when the same content is sealed already;
- floor and Desk rows are rewritten only if they still say what was read (compare and set), so a concurrent write is never lost;
- the per-agent scheduled sweep stays on every replica, as it is today, because its in-place step is idempotent under each store's row lock.

## Edge cases

- **Overlapping findings.** A card inside an IBAN-like run, or a secret beside an account number: `redact_spans` merges them, and a merged span is masked once. Secrets keep their `[REDACTED <LABEL>]` form, and the financial pass runs over the already redacted text.
- **Unicode.** Spans fall on char boundaries, because the detectors match ASCII only.
- **Grouped digits across lines.** These are not joined, so a card split over two lines is two non-matches. Risk accepted: no connector writes one that way.
- **Very long text.** Detectors are linear (`regex`). The validation work is bounded by the number of candidate runs.
- **JSON numbers.** Under an identifier key, a number is replaced by the masked string. Elsewhere numbers are left as they are, because amounts are Layer 2.
- **Idempotence.** Every masked form matches no detector, and a replaced bank answer is skipped by name.
- **No sealed store, or no identity.** P1 and P2 fall back to masked plain memory. The backfill never destroys what it can't seal first: it leaves it whole and counts it.
- **The person's live message.** It is never masked while the turn may still need it (Transcripts 3).

## False positives the tests pin

These never match:
- UUIDs and git SHAs;
- Unix timestamps in seconds and milliseconds;
- Slack `ts`;
- phone numbers (`+44 20 7946 0958`, `07700 900123`);
- order ids (`ORD-123456789`);
- ISO, UK and US dates (`12-05-24`, `2026-12-22`);
- version strings;
- a 16-digit number that fails Luhn;
- an IBAN-shaped string that fails mod-97 or has the wrong length for its country;
- amounts (`£1,234.56`);
- the masked `•••• 1234`.

## Changes, by file

| File | Change |
|---|---|
| `crates/common/src/financial.rs` (new) | The classifier and masker, with tests |
| `crates/common/src/redact.rs` | `map_json_strings` |
| `crates/common/src/session.rs`, `session_postgres.rs` | `scrub_message`, `scrub_session`, the masked tool row, `messages_masked` |
| `crates/common/src/logging/mod.rs` | Masking writer, buffer, Sentry hooks, OTLP processor |
| `crates/agent-runtime/src/personal.rs` | `PRIVATE_TEXT`, `shown`, `shown_for`, `tool_output_kept` |
| `crates/agent-runtime/src/turn_event.rs`, `runner.rs`, `compaction.rs`, `rollover.rs`, `llm/vllm.rs` | P7, P17, P18 |
| `crates/memory/src/masked.rs` (new) | The `Masked` decorator |
| `crates/hub/src/state.rs`, `mcp_serving.rs` | Wrap with `Masked` |
| `crates/hub/src/memory_tool.rs`, `notes_tool.rs` | P1, P2 |
| `crates/hub/src/self_learning/*` | P4 |
| `crates/hub/src/turn_loop/records.rs` | P7 |
| `crates/hub/src/floor/agents.rs`, `floor/gists.rs`, `floor/postgres.rs` | P9, P10, floor backfill |
| `crates/hub/src/notices/send.rs` | P11 |
| `crates/hub/src/approvals/*`, `sentinel_asks.rs` | P12 |
| `crates/hub/src/slack_manager.rs`, `boss_links/slack.rs`, `scheduler.rs` and the other bypassing callers | P13 |
| `crates/hub/src/advisor_loop.rs` | P17 |
| `crates/hub/src/artifact_index/mod.rs` | P19 |
| `crates/hub/src/desk_memory.rs` | P20 |
| `crates/desk/src/rooms.rs`, `line_store.rs`, `boss_outbox.rs`, `ticket_comments.rs` | P21 and their backfill |
| `crates/hub/src/gateway.rs`, `transfer/export.rs` | P22 |
| `crates/hub/src/session_redaction.rs`, `financial_backfill.rs` (new), `api.rs`, `serve/background.rs` | Sweep, job, report |

## Tests

Each row of the path table names its test. Beyond those:
- **Classifier:** every kind found and masked; every false positive above; idempotence; overlaps with secrets; `mask_json` by key and by leaf.
- **Provenance:** `shown` in and out of a read run; `tool_output_kept` for `bank.*` and for other tools.
- **Sweep:** an old session holding a bank answer, an IBAN in the person's row and a token is scrubbed in one pass. The report counts each. A second pass changes nothing.
- **Backfill:** a plain memory with a card and an identity is sealed, purged and recalled through `memory sealed` in the private place. One without an identity is masked. A second run changes nothing. The memory tests use `InMemoryStore`, and sealed memory uses the existing test rows.
- **Replicas:** two jobs over one store, one leader. A job stopped between seal and purge is completed by the next without a duplicate sealed item.
- **Agent use:** after `remember` of an IBAN in the Desk DM, `memory recall` in a new DM conversation returns it whole.

## Risks

- **Identifiers the detectors don't know**, such as a non-UK account number with no keyword. These are caught only where provenance applies: a bank tool or a read run.
- **Company books from FreeAgent** stay readable in team places by design, with their identifiers masked.
- **Text already sent to Slack, a model provider or a log aggregator** before this change can't be recalled from there.
