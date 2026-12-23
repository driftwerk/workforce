# DW-968 + DW-970: grouped approval cards in plain words, and where asks with no conversation go

## Brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Problems

1. **DW-970: cards are unreadable and come one per request.** An agent explaining 12 bank transactions makes 12 cards. Each one says "`robin` wants to run `freeagent.bank_transaction_explanation_create`" plus an id, so the person approves blind, one card at a time.
2. **DW-968: asks with no conversation are invisible in chat.** Some asks come from work with no Desk conversation behind it: a scheduled job, a monitor, a webhook-started workflow, a resume, or a remote caller. These reach the Floor (only when the agent acts on its own) and Slack, but never a chat. Workflow steps run in-process deliver nothing at all.

One model solves both. A **batch** is the pending requests of one person, for one agent, one action and one connection, in one place. Each batch has one live card. The card is rendered from the durable rows, so new requests join it without any message being edited. A per-agent setting decides where a batch from unattended work opens.

## 1. Plain descriptions: `ApprovalView`, one mechanism for every tool

In `workforce_agent::tools` (agent-runtime), beside the existing `approval_detail`:

```rust
pub struct ApprovalView {
    pub action: ActionWords,
    pub connection: Option<String>,
    pub fields: Vec<ViewField>,
    pub undo: Undo,
}
pub struct ActionWords { pub one: String, pub many: String, pub service: String }
pub struct ViewField { pub label: String, pub value: String, pub kind: FieldKind }
pub enum FieldKind { Text, Mono, Amount, Date, Tag, Full }
pub enum Undo { Undoable, Irreversible, Payment, Delete }
```

- `one` and `many` are phrases such as "explain a bank transaction" and "explain {n} bank transactions". `service` is "FreeAgent".
- `connection` is the connection or target the call acts on (a FreeAgent connection, a GitHub repo, a Linear team, a computer folder). It is shown as words, never as an id alone.
- `FieldKind::Full` means the value is never truncated. It is used for commands.

How views are produced:

- **Tool hook.** `Tool::approval_view(&self, input: &Value) -> Option<ApprovalView>` defaults to `None`.
- **One entry point.** `approval_view(tools, tool_name, input) -> ApprovalView` calls the hook and falls back to `ApprovalView::from_schema(name, description, schema, input)`.
  - The fallback names the action from the tool's words, for example `linear.issue_update` → "update an issue in Linear".
  - Its fields are the input's key arguments, in schema order, labelled by schema `title`, else the humanised key. Values longer than 120 characters are cut with "…".
  - An id is shown only when no name, title, subject or summary is in the input.
  - Its undo class is `Delete` or `Payment` when the tool's name or description says delete/remove/trash/destroy or pay/payment/transfer, and `Irreversible` for sends. Otherwise it is `Undoable`.
- **Declarative adapter views.** Skill adapters declare views for their write tools in their existing tool definitions: action words, field pointers (JSON pointer + label + kind), connection pointer and undo class. One interpreter turns a declaration into an `ApprovalView`, so there is no per-tool code. Declarations ship for the commonly used write tools:
  - **FreeAgent:** bank transaction explanations (date, statement line, amount, category, note), invoices, bills, contacts.
  - **Linear:** issues, comments, labels, projects.
  - **GitHub:** PRs, merges, issues, comments.
  - **Jira:** issues, transitions, comments.
  - **HubSpot:** contacts, companies, deals, notes.
  - **Email and messaging sends:** Gmail/email, Slack, messaging.
- **Hand-written views** for the person's computer and browser. These keep their existing safety framing:
  - file write (path, size), delete and trash (path, `Delete`);
  - command (the whole command, `FieldKind::Full`, `Irreversible`);
  - session start (folder, engine);
  - browser/Chrome actions (site, action).
- **Everywhere else.** MCP and plugin tools get the schema fallback.
- **The existing `approval_detail` stays the one-line summary,** built from the view (`fields` joined), so Slack and the Floor keep a single source.

## 2. The row: source, batch, card (one migration)

`V007__approval_batches.sql` adds three nullable columns. The SQLite store gets the same columns through its column loop. `SELECT_COLS`, parsing, insert, `postgres_migrate` and `migrations.lock` are updated to match.

```sql
ALTER TABLE pending_approvals ADD COLUMN IF NOT EXISTS source TEXT;  -- JSON {kind, id, name}
ALTER TABLE pending_approvals ADD COLUMN IF NOT EXISTS batch TEXT;   -- batch id
ALTER TABLE pending_approvals ADD COLUMN IF NOT EXISTS card TEXT;    -- JSON {agent, owner, channel, message_id}
CREATE INDEX IF NOT EXISTS pending_approvals_batch ON pending_approvals (batch, status);
```

**Source.**
- A task-local `workforce_agent::runner::CURRENT_RUN_SOURCE: RunSource { kind, id, name }` is set where unattended work starts:
  - the scheduler's `execute_job_inner` sets `job` with the job's name;
  - `MonitorTurn::run` and the Desk monitor turn set `monitor`;
  - the workflow `execute_loop` sets `webhook` / `monitor` / `workflow` with the trigger kind and the workflow's name;
  - heartbeats, approval resumes (copied from the row) and boss wakes set theirs.
- The value is copied into `PendingApprovalCore.source` wherever a core is built: the runner's `route_approval`, the CLI gate and `remind`'s `offer_again`. It is stored on the row. It is never parsed back out of `session_key` and never looked up in a scheduler or monitor cache, so it is right on every replica.

**Batch.**
- The batch id is `hex(sha256(person ␟ agent ␟ tool ␟ connection ␟ place))[..32]`, where `place` is the card's `agent:channel`, or `floor`.
- It is set when the request is delivered: `PendingApprovalStore::set_batch(request_id, batch, card)`.
- `PendingApprovalStore::batch(batch, approver, since) -> Vec<PendingApproval>` returns the batch's rows for that approver created at or after `since`, pending or resolved, oldest first.

## 3. Opening and joining a card (replica-safe, no in-memory state)

`approvals::card::ask(svc, store, row, view, place)` is the one function every delivery path calls for a Desk person.

1. **Floor first.**
   - Record the person as a target only if they are not one already. `add_target` upserts `slack_user_id`, so writing `""` over a Slack approver would take away their buttons.
   - Then call `approvers_changed`.
2. **Claim or join the batch's card, first-wins in the shared store.**
   - A table `approval_cards (batch TEXT PRIMARY KEY, card TEXT NOT NULL, since TIMESTAMPTZ NOT NULL, posted BOOLEAN NOT NULL DEFAULT FALSE, tried TIMESTAMPTZ NOT NULL)` is added in `V007`, plus a SQLite equivalent.
   - `PendingApprovalStore::claim_card(batch, card, since) -> Card` inserts the row.
   - The insert also replaces a row whose batch has no pending request left. That card has folded, so a new epoch starts.
   - Either way it returns the card that now stands, in one statement: `INSERT … ON CONFLICT (batch) DO UPDATE … WHERE NOT EXISTS (pending in batch) RETURNING`, and the same done in one SQLite transaction.
3. **Join.**
   - If the standing card is another request's, copy it onto this row with `set_batch(request_id, batch, card)` and call `approvers_changed`.
   - Nothing is posted: the open card reads the batch live, so the new row appears on it.
4. **Open.** If this request won the claim:
   - Post one Desk message with the deterministic id `uuid_v5(batch ␟ since)`:
     - `DeliveryKind::Approval`, with `request_id` so older Desks still show a card;
     - `DeskMark.batch: Option<DeskBatch { id, since }>`, a new optional field;
     - plain text such as "Robin wants to explain a bank transaction in FreeAgent.", plus where it came from (`source`).
   - Then store the card on the row, and mark the card `posted`.
   - `save_on_head` keeps a message once by id, so a repeat delivery is a no-op.
5. **Post again.** A card left unposted (its post failed, or the hub stopped between the claim and the post) would leave the requests that joined it on the Floor alone.
   - The approvals sweeper, on every replica, takes each card still unposted two minutes after it was last `tried` that a pending request is on: `UPDATE … SET tried = now WHERE NOT posted AND tried < stale RETURNING`, so one replica takes each.
   - It posts the card under the same message id, for its oldest pending request.

There is no buffer or in-process map, and no timer beyond the sweeper's post again. Two replicas raising the first two requests of a batch at once get one card, because the loser of the claim joins the winner. A burst becomes one card however it arrives: one run, many runs of a monitor, or both delivery paths.

## 4. Reading and deciding a batch

**`GET /api/approvals/batches/{batch}?since=`** is for an approver. Others get 404.

```json
{ "agent": {"id", "name"}, "action": {"one", "many", "service"}, "connection": "…",
  "source": {"kind", "name"}, "columns": ["Date", "On the bank statement", …],
  "requests": [{ "request_id", "status", "fields": [...], "created_at", "resolved_by", "resolved_at" }],
  "trustable": true, "trusted_until": null, "place": {"agent", "channel"} }
```

- `requests` covers the card's epoch: rows from `since` on. When none is pending, the card folds to "You approved 10 and denied 2 at 06:29".
- `GET /api/approvals/{id}` answers a single request's status for older cards.

**`POST /api/approvals/decisions`** takes `{decisions: [{request_id, choice}], trust_today?: {batch, time_zone}}` and answers each request's outcome (`approved` | `denied` | `already_resolved`).
- Each decision is claimed through the existing first-wins `store.claim` (`approvals::decide`), so every request resolves exactly once on 2+ replicas, however many places decide it.
- **One resume per run, not one per request.**
  - The requests a single batch decision resolved are grouped by `(agent, session_key, requester)`.
  - Each group starts one resume turn. `CURRENT_PREEXECUTE` carries an ordered list of the approved calls. The runner pre-executes each once, seeds every result, and the directive also names the denied calls.
  - Single decisions keep today's one resume each.
  - `decide` is split into `claim_decision` (pure claim plus rewrite) and `launch_resume`, so the batch route and the single route share it.
- The single-request route stays as it is.

**"Don't ask again today when Robin wants to explain bank transactions in FreeAgent".**
- The box reads the card's own action words after "wants to", so it needs no third-person form of `ActionWords` (a deliberate change from the mockup's "explains").
- It is offered only when the person is the batch's only approver.
- A new store table `approval_trust (person, agent, tool, connection, until, created_at)` holds it: in `V008` for Postgres, and as the SQLite equivalent.
- **Who can trust:** only tools whose view is **explicitly declared** `Undoable`, through an adapter declaration or a hand-written view.
  - The schema fallback is never trustable, so MCP and plugin tools are never trustable.
  - Neither is anything on the never-without-you list (`workforce_core::never`), and so never deletes, payments, sends, commands or irreversible computer actions.
- **Only the person's own approval.** Trust never applies when the routing rules name anyone besides the person (four-eyes, designated approvers): the person can't waive another approver's say.
- `until` is the next local midnight in the person's time zone.
- Each grant is kept in the audit log (`approvals.trust_today`).
- `HubApprovalRouter::route` checks it after the rules. While a trust for (person, agent, tool, connection) is live, and only when the route would ask the person alone, the call runs without asking.
  - This goes through a new `ApprovalDecision::Trusted`, which the runner and the CLI gate treat as allowed and audit (`approvals.trusted_call`).
  - The undo class and the never list are checked again at call time.
  - It stands in only for an ask the permissions, or this computer's gate about a write to a connected service, raise (`GateOutcome::RequireApproval { trustable }`). Never for one the computer gate raises about what a call does here or on a browser's site, nor for a credential in the call, the content guard or a post off Desk. And only where no routing rule names anyone for the tool.
  - The connection comes from the call's view, so `ApprovalRouteCtx` gains the call's input. `cargo check --workspace` covers every match.

**The Floor groups the same way.**
- `routed_needs` folds the caller's pending rows by `batch` into one `Need` each.
  - The `ask` is the action in words with its count ("explain 12 bank transactions in FreeAgent").
  - `who` is the agent's display name.
  - `place` is the card's place, for "Review in chat".
  - The answer is `DecideRef::Batch { batch, request_ids }`.
- Rows with no batch (older ones) stay single needs.
- The Floor's decide route handles `Batch` by deciding each request.
- There is no control that approves across batches: each card and each Floor row approves only its own batch.

**Deciding anywhere updates everywhere.** Every decision and every join runs `approvers_changed`, which signals every replica's links. Open cards and the Floor read again, and a card resolved elsewhere folds.

## 5. Where a batch opens (DW-968): `[sentinel] asks_in`

This extends the existing `[sentinel]` grammar:

```toml
[sentinel]
asks = "dangerous"
asks_in = "boss"     # boss (default) | agent
```

**Reading the setting.**
- `workforce_common::sentinel_asks` gets `AsksIn { Boss, Agent }` (default `Boss`; a bad value resolves to `Boss`, said in words). It also gets `Sentinel { asks, asks_in }`, resolved by the same `from_value` / `resolve` / `of_config`.
- `SentinelConfig.asks_in` is the hub default.
- `crate::sentinel_asks` caches the whole `Sentinel` per config revision and adds `sentinel_in(service, store)`. `asks_in` is defined through it, so hot reload and 2-replica reads go through the shared revision history as today.
- `changed_by` compares the whole `Sentinel`, so the agent's own config tool still can't change any of `[sentinel]`.

**Changing it.**
- `sentinel_switch`: `Shown` gains `asks_in`. `flip(service, store, Change { asks, asks_in }, by)` writes only the keys given (`with_sentinel`) under the same owner/admin rule, save path and audit.
- `GET/PUT /api/agents/{id}/sentinel-asks` carries `asks_in`. The hub declares `desk.approvals_place`.
- In words through the boss: `crew.agent_asks_in {agent, asks_in}` changes an agent in the boss's scope (`boss_may_change`) or the boss itself. It works only in a turn answering the person's own message (`persons_turn`), and it saves through `sentinel_switch::flip` as that person with `via: "boss"`. With nothing given, it says where the agent's asks go now. It is registered beside `crew.updates_cadence`.
- The classic hub boss runs the same tool, on the person's own word (`updates::heard`). A remote boss of a Desk elsewhere answers `crew.preferences {of: "approvals", agent, asks_in}` on the person's own message, for any agent that person may change (`may_flip`), saved as them: the same reach the person has in the agent's settings.

**The place** comes from a pure `approvals::place::place(facts) -> Place`:

```rust
pub(crate) enum Place {
    Conversation(DeskTarget),
    Chat { outbox: Arc<AgentService>, target: DeskTarget, boss: bool },
    Floor,
}
```

1. **A live, attended Desk turn:** its conversation, whatever the setting.
2. **`asks_in = boss` and the person asked has a boss on this hub:**
   - **Desk crew boss:** `CrewHub::boss_for(person, agent)` applies when `person` is the crew's person. It picks the overseer whose scope holds the agent, else the ungrouped overseer, and the target is its DM with them.
   - **Hub boss:** otherwise, a boss reached through the person's live boss links (`DeskBoss` tokens → `DeskLink { agent_id, group_key }`). Prefer the link whose group's conversation was used last. The target is that boss conversation (`boss_channel(group_key)`, owner = person). This covers hubs with 2+ replicas, where there is no `CrewHub`.
3. **Otherwise, on a hub with Desk (`config.desk.enabled`, true on every hub Desks pair with):** the agent's own chat. That is the conversation an unattended scope reports to (a job set up in a room or thread), else the agent's DM.
4. **Otherwise:** Floor only.

**Who is asked.** `asked(row, approvers, owner)` picks the requester when they are an approver and a person (identity UUID). Otherwise it picks the agent's owner when they are an approver, which covers jobs that run as no one and are routed to the owner by `for_on_its_own`. Otherwise there is no Desk card.

**In the boss's chat.** The card's text names the agent, the job, monitor or webhook (`source`), the action in words and why (`reason`). It ends with "Only you can decide this; {boss} won't decide it for you."
- The boss is not woken.
- The message notifies as the boss's needs-you cadence weighs it: quiet hours mean no notification. It is always posted, because the card is the ask itself.
- A boss on Act fully cannot decide it:
  - the only Desk approver is the person, and `decide` takes approvers only;
  - no crew or boss tool reaches the pending-approval store, since the decide loop reads Desk sessions' own requests;
  - the HTTP decision routes require a person's identity.

**Slack is unchanged.** `ask_on_desk` asks on Desk and returns who is left for Slack. The person is left out of Slack exactly when the run had a Desk conversation, as today. With no conversation, everyone who got a Slack DM before still does, and designated approvers always do.

## 6. Every path an ask takes

| Path | Turns | Change |
|---|---|---|
| `slack::deliver_routed_for_invocations` | in-process jobs, monitor tasks, heartbeats, resumes, boss wakes, `process_turn` | `place` then `card::ask` per row |
| `slack::spawn_routed_delivery` → `deliver` | CLI rounds (Claude Code / Codex) of any turn, parked calls, remote MCP agent turns | same; `RoutedApproval` carries `source` |
| workflow step progress | in-process workflow steps (webhook, monitor, API) | routed `ApprovalRequired` events are split off before `consume_step_progress`'s early returns and handed to the routed queue with the run's Desk scope |
| Slack progress consumer | live Slack turns | unchanged (a conversation) |
| reminders | asks kept reminded | unchanged, plus `source` on re-offers |

## 7. Desk

**`RoutedApproval` becomes `BatchCard`.**
- It reads `GET /api/approvals/batches/{batch}?since=` and reads again on each Floor signal from that hub.
- It shows:
  - the sentence "Robin wants to explain 12 bank transactions in FreeAgent";
  - a header line naming what it changes, with "new requests from Robin join this card";
  - a table of `columns`, with a tick box per row and select all;
  - six rows, then "Show n more";
  - the controls Deny all, Approve selected (n) and Approve all n;
  - the optional trust tick box, when `trustable`.
- A single request shows its fields as one line with Deny / Approve.
- After a decision it folds to "You approved 10 and denied 2 at 06:29."
- A message with only `requestId` (older hubs) keeps today's single card, which reads `GET /api/approvals/{id}` to fold when it is answered elsewhere.

**Floor.** A batch need renders one row: the agent's display name, "wants to {action}", where it came from, and Review in chat / Deny all / Approve all n.

**Agent settings.** A new section "Approvals from its jobs and monitors" sits after Notifications.
- It is a `seg` radiogroup with "Your boss's chat" / "This agent's chat", plus a sub line on the fallbacks.
- It is gated like `ActsOnItsOwn` (`hub && !hub.machine`) and on `desk.approvals_place`. It is disabled with "Only its owner or an admin can change this." when `can_change` is false.
- It uses existing tokens and classes only (`src/theme/builtin.ts`, `agent-section`, `ability-head`, `seg`, `ability-card`). The card and table use the existing chat tokens (`dm-action`, `btn`, `btn-approve`, `btn-ghost`). Any new class uses tokens only, with no literal colours.

## 8. Edge cases

- **Rows not pending, or no Desk person:**
  - a row no longer pending is skipped;
  - with no Desk person to ask, Slack and the Floor work as today.
- **Missing places and setting:**
  - with no boss, the batch opens in the agent's chat;
  - with no Desk, Floor only, still grouped by batch;
  - an agent that is itself the boss gets its own chat either way;
  - a deleted room reroutes to the DM, as `desk_surface::deliver` does today;
  - an unreadable setting means `Boss`.
- **Batches and cards:**
  - a batch spanning a card's fold opens a new card (`since` = the new opener);
  - requests already answered on another card show as answered;
  - two cards of one batch both show the batch;
  - a request decided twice gets `already_resolved`, and the run resumes once.
- **Trust today:**
  - it never applies across agents, actions, connections or people;
  - it lapses at local midnight;
  - it is never offered for irreversible actions, and the request is refused server-side even if a client asks.
- **Very long values:** truncated except `Full`. Commands are always whole.

## 9. Tests

1. **Views:**
   - generic fallback (labels, truncation, no bare id when a name is present, undo heuristics);
   - declarative views for FreeAgent bank explanations, Linear, GitHub, Jira, HubSpot and email/Slack sends;
   - computer views (command shown in full and `Irreversible`, delete as `Delete`);
   - an MCP tool through the fallback.
2. **Batches:**
   - three requests from one job run make one card message, and its batch read lists three;
   - a later request joins with no new message;
   - after all are decided, a new request opens a new card;
   - requests in a different place, action or connection make separate batches;
   - repeat delivery posts nothing new.
3. **Exactly once:**
   - a batch decision through `POST /api/approvals/decisions` and a Floor decision of the same request: one wins and the other gets `already_resolved`;
   - two stores over one Postgres decide concurrently and each request resolves once;
   - the run resumes once per request.
4. **Trust today:**
   - granted only for `Undoable`, audited, and lapses at midnight in the given zone;
   - the router's `Trusted` runs the call without a row;
   - a delete or command is refused server-side.
5. **Floor:** pending rows fold by batch into one need with the action and count, and a `Batch` decide resolves each.
6. **Routing (DW-968):**
   - a job's ask opens in the boss chat by default and in the agent's chat with `asks_in = "agent"`, on both paths;
   - an attended Desk turn's ask stays in its conversation with `asks_in = "boss"` (DW-967's test kept);
   - fallbacks: no boss → agent chat, no Desk → Floor only, an owner approver for a no-one requester;
   - a hub boss through a boss link;
   - workflow steps' routed asks are delivered.
7. **Act fully:** an Act-fully boss with the card in its chat. Running its decide pass leaves the row pending. The text names the agent, the job, the action in words and why. Only the person's decision resolves it.
8. **Slack:** a designated approver still gets their DM, the person keeps theirs when there was no conversation, and their Slack id is never overwritten by the Desk target.
9. **Setting:**
   - `AsksIn` parse, default and fallback;
   - `with_sentinel` keeps the rest of the file;
   - `flip` audits;
   - the agent's own config tool is refused;
   - `crew.agent_asks_in` works only on the person's word and in scope.
10. **Desk:**
    - BatchCard: table, select, show more, approve selected/all, deny all, trust box only when trustable, fold line, folds when resolved elsewhere;
    - the Floor batch row;
    - the settings section: reads, saves, refuses, hidden without the feature;
    - an older single card.

## 10. Rules

- No todos, no partial implementations, no stubs.
- No comments except where absolutely needed. Doc comments follow the codebase's plain-words style.
- No duplicated code:
  - `approval_view`, `card::ask`, `place`, `asked` and the batch read are single implementations shared by every path;
  - Desk has one table component, used by every card.
- Functional style: pure decisions (`from_schema`, `place`, `asked`, batch id, fold summary), with effects at the edges.

## Verified facts this rests on

- **Desk hubs.** `config.desk.enabled` mounts `/api/desk`, which every Desk pairing and conversation needs. Hubs Desks pair with have it on, and it is the same gate `desk_surface::notice` already uses for the agent's DM.
- **Who can call `decide`.** Its only callers are the Slack button, `POST /api/approvals/{id}/decision`, `prompt_answer::answer` (the `/ws` card and `POST /api/desk/needs/decide`, both resolving a person's identity) and the Floor's decide route. No agent tool, crew action, `relayed_decide` or `remote_decide` reaches it. They decide Desk sessions' own requests.
- **Older Desks.** `DeskMark.batch` is an optional field, and older Desks ignore unknown fields. The Floor's new `DecideRef::Batch` is read by older Desks through the type's `#[serde(other)]` fallback, which is added if missing, and they then show the need without quick buttons.

## Delivery

Stacked PRs, each fully tested and green:
1. **hub PR 1 + Desk PR 1 (DW-970):** views, batches, the card claim, the batch read and decide with grouped resumes, and the Floor; Desk cards and Floor rows.
2. **hub PR 2 + Desk PR 1 additions (DW-970):** trust today and its tick box.
3. **hub PR 3 + Desk PR 2 (DW-968):** `asks_in`, place, boss chats (crew and links), workflow steps, the crew tool; Desk's settings section.
