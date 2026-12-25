# Desk stays on top of 20–30 pieces of work and still answers the person in seconds, by voice too (DW-1180)

Follows DW-1163 (PR #834, which does not merge as it stands: what it got right is folded into PR 1 below).

## In plain words

**Today.** Desk talks to you in one long conversation. Beside it, each piece of work can get its own side conversation, called a work channel. But any session that isn't part of a planned piece of work reports straight into your conversation. With 20–30 sessions running, that is most of them. Each time a session finishes a step, its whole final message, up to about 24,000 characters, is pasted into Desk's conversation, and a second copy is kept for display. Within an hour that conversation grew four to fourteen times bigger. Every reply Desk gave you had to reread all of it, so answers took minutes or timed out. When Desk is busy, a small fast model can answer you after 15 seconds, but it reads only the last few messages, and those are often session reports it isn't allowed to read. The earlier fix (#834) cut each report to its last 4,000 characters. That is fast, but Desk would understand less.

**After this change.**
- Every time a session finishes a step, a small fast model, working off to the side, writes a short card about it: what happened, what it did, what it changed, any questions, blockers or failures, and what comes next. The full message is kept beside the card.
- The card goes to the work channel for that piece of work. Sessions with no channel go to one new side conversation that watches them all. Your conversation never fills up with routine progress.
- You hear about something only when it needs you or changes the plan: a question, a blocker, a failure, something finished, or anything you asked to be told about.
- Each time Desk answers you, it first looks at a fresh one-line-per-item list of all the work. So it always knows where everything stands without rereading the history.
- Desk can always open the full message, and you can ask "what exactly did X say?".
- Your conversation stays small, so typed answers should start within about 3 seconds and spoken ones within about 3–4. If Desk is mid-thought, the fast model answers first, using the same work list and cards.

---

## Brief

Design brief, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases. / Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns. / Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective / Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests. / Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

Code rules for every PR below: no TODOs, no partial implementations, no comment that isn't absolutely needed, and no duplicated code (reuse `regive`, `routed`/`acting_on`, `tell_main`, `child_on`/`ensured`, `reported`/`own`, the `spill` cap, the store's claim patterns). Write idiomatic, functional-style Rust and TypeScript in the code's own patterns: pure renderers and classifiers, with IO at the edges. Every behaviour has a test in §11. All Postgres changes are additive. No cargo or Docker on the Mac: builds and tests run on the devbox or CI.

B = `crates/hub/src/boss`, H = `crates/hub/src`, R = `crates/agent-runtime/src`, A = the Desk app (`workforce-desk`).

## 1. How it works today (facts from the code)

- **One conversation per boss, plus children.** `BossKey` → main `Conversation` (B/conversation.rs). Work channels (DW-927, B/channels.rs) are child conversations, each with its own inbox, turns and transcript. Up to `MAX_OPEN = 30` children are open at once, `CHANNELS_PARALLEL = 3` (max 8) of them run at a time, and main runs alone (`claimed`, slots 0). Threads are also children, with `item: None`.
- **Where notices go.** Desk writes each session change's notices in the change's own transaction (`workforce_desk::boss_notice`, `record_in(tx)`). `channels::routed` → `acting_on` sends a notice to the open child that a session, ask or item is charged to, and to main otherwise. `spread` opens a channel only for a top-level work item that a session holds. **So every session the person started themselves, or that sits on no work item, reports to main.** With 20–30 sessions, that is most of main's inbox.
- **What a turn-end notice holds.** `notices::turn_end` → `final_reply` quotes the session's final reply, past `REPLY_MAX = 24_000` characters cut to its end. `inbox::next_batch` gives up to `ROUND_NOTICES = 40` notices and `ROUND_CHARS = 120_000` characters per round. `Hands::show` (B/dm.rs) also keeps each notice as its own shown-only DM row in the same session, so every notice is stored twice. Turn ends `settle` for `settle_seconds` (default 20) to batch a burst.
- **What a channel tells main.** `tell_main`, with `Event::{Needs, Told, Closed, Failing, Says, Off, Wrote}`. These are Important, wake main and are one line of ≤200 characters (2,000 for `Says`). `Opened` is Routine. Main is given a `[Your channels]` block (`channels::index`) through `regive`, only when it changed, and the work list (`work::regiven`) on reseed.
- **The person mid-turn.** `person::take` records a `person` notice and kicks the runner. A turn running on this replica gets it as a follow-up (`Runner::follow_up` → stdin for Claude Code, at its next step). DW-979's `Liveness` cuts a turn whose person's words wait too long (`Cut::ToAnswer`). After `QUICK_AFTER = 15s` untaken, `quick_reply` answers on the light model from the last `CONVERSATION_CHARS = 16_000` characters of the boss session's messages. **It drops every message that carries a fence (`carries_fence`).** Every notice round is fenced, so a round that mixed the person's words with a session report is invisible to it. It knows almost nothing about the work.
- **Voice.** A (`src/voice/useVoice.ts`) sends the utterance as the person's words into the agent's DM, with a spoken-reply hint, and waits up to `reply_wait = 90s`. The cascade speaks the answer sentence by sentence. The realtime engines (GPT-Live / Gemini Live) talk at once and hand requests to `ask_agent`, whose answer is the same DM reply. `ack.ts` says a word at once for commands and lookups. So a voice request to Desk is exactly a typed one: it waits for main's turn.
- **Reading the whole.** `crew.read` routes to `crew.history` (a session's messages, by `session_id` or `message_id`) or to `inside` (folder/PR facets). Notices already say "crew.read gives the rest".
- **The measured growth (DW-1163).** Main went from about 55K to 230K–750K tokens within an hour. Turns hit timeouts, and compaction stalled at 262K (`keep_recent` counts messages, the progress check measured the wrong total, and the emergency prune touches only tool rows). Uncapped MCP results added to it in the CLI transcript, about 913 calls an hour.

**Weaknesses, plainly:** routine progress enters the person's own conversation. Every report is huge. The person's answer waits for Desk to reread everything. The fast fallback is blind. Nothing structured is kept about what each session did, so knowing "where everything stands" means rereading.

## 2. The shape of the solution

```
session turn ends ──(Desk tx)──▶ turn_digests row (whole reply + deterministic facts, state pending)
                                 + inbox notice (stub, digest FK) routed to its channel, or to the family's Watch
                                       │
                 Digester (any replica, SKIP LOCKED) ── light model ──▶ digest (headline, did, changed, asks, …)
                                       │
       channel / Watch round renders the digest (≤1.2K chars), not the reply; crew.read digest_id gives the whole
                                       │
        escalates? (pure: asks, blockers, failures, done, followed) ──▶ one-line tell_main into main
                                       │
 main ("front"): person's words + Desk's replies + escalations + a fresh situation board each round
 quick reply: board + recent exchanges + matching digests (not the last 16K of the session)
```

Three decisions carry it:

1. **The front conversation is main, kept for the person.** No new kind of conversation. Main already runs alone and already hears channels through `tell_main`. What changes is what reaches it.
2. **The management side is the existing work channels plus one new standing child per family, "Watch".** Watch takes every session notice that no channel acts on. It reuses `child_on`/`ensured`, its own inbox, its own turns, compaction and the channel slots. Per-session children are rejected: 30 more conversations, each with its own system prompt, would cost far more and fight the 30-open cap. A purely deterministic monitor with no model is also rejected: under Act fully, someone has to answer sessions' routine questions and drive their next step, and that is what a channel does today.
3. **The digest is the unit of knowing.** It is stored once in Postgres and shared by every boss that hears of the session. Rounds render it, the board takes its headline, and the quick reply reads it. The whole reply sits beside it, always reachable.

## 3. Turn digests (PR 2)

### 3.1 Storage: `migrations_boss/V020__turn_digests.sql` (additive)

```sql
CREATE TABLE IF NOT EXISTS turn_digests (
    id           UUID PRIMARY KEY,
    session      UUID NOT NULL,
    ended_at     TIMESTAMPTZ NOT NULL,
    outcome      TEXT NOT NULL CHECK (outcome IN ('finished', 'asked', 'failed', 'stopped')),
    reply        TEXT NOT NULL,
    reply_chars  INTEGER NOT NULL,
    facts        JSONB NOT NULL,
    digest       JSONB,
    state        TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'digesting', 'ready', 'plain')),
    claimed_at   TIMESTAMPTZ,
    attempts     INTEGER NOT NULL DEFAULT 0,
    recorded_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (session, ended_at)
);
CREATE INDEX IF NOT EXISTS turn_digests_due ON turn_digests (recorded_at)
    WHERE state IN ('pending', 'digesting');
CREATE INDEX IF NOT EXISTS turn_digests_latest ON turn_digests (session, ended_at DESC);
ALTER TABLE inbox ADD COLUMN IF NOT EXISTS digest UUID REFERENCES turn_digests (id) ON DELETE SET NULL;
```

- `id = Uuid::new_v5(&session, ended_at micros)`, written `ON CONFLICT DO NOTHING`. One digest serves every boss (and every remote outbox) that hears of the session, and a retried transaction never doubles it.
- `reply` is the whole reply (`SessionChange.reply`, else `view.last_reply`), passed through the same secret tokeniser #834 applies before any cut (`spill`'s credential-safe path, PR 1). That way no stored or rendered text holds a credential prefix no pattern knows.
- Pruned with the inbox (`KEPT_FOR = 30 days`, in `Runner::prune`).
- `BossStore` gains `digest(id)`, `digests_of(session, limit)`, `latest_digests(sessions)` (one query, `DISTINCT ON (session)`), `claim_digests(limit, stale)`, `finish_digest(id, Result<Digest, Plain>)`. Memory and Postgres implementations both exist, as for every store call (B/store/{memory,postgres}.rs).

### 3.2 Facts: deterministic, written in the transaction

`digest::facts(view, reply, ticket) -> Facts` is a pure function, kept in B/digest.rs.

```rust
pub struct Facts {
    headline: String,         // first non-empty sentence, ≤160 chars
    branch: Option<String>,
    ticket: Option<(String, String)>,
    prs: Vec<String>,         // github PR URLs and "#123" near "PR"
    tickets: Vec<String>,     // KEY-123 shapes
    files: Vec<String>,       // backticked paths with an extension, deduped, ≤20
    questions: Vec<String>,   // lines ending "?", ≤5, ≤300 chars each
    waits_on: usize,
    failure: Option<String>,  // view.failed for Failed/Stopped
}
```

`notices::session_drafts` writes the digest row on `tx` for `Happened::{Finished, Asked, Failed, Stopped}`, beside the notice, and sets `NewNotice.digest`. The notice's own `text` becomes the stub: the existing first lines of `turn_end` (name, folder, branch, ticket, waits on), plus `facts.headline` and "Whole reply: N characters, `crew.read` digest_id …". It no longer carries the reply. An older replica that renders `text` during a rolling deploy therefore still shows something true, and the way to the whole.

Asked keeps the question itself whole up to `ASK_MAX = 24_000`, never less than a reply gets, because the boss answers from it. The rest of the reply goes into the digest. The person's own words keep `OWN_MAX = 24_000`. `REPLY_MAX` and every tail cut of outside text go away.

### 3.3 The digest: light model, off the person's path

```rust
pub struct Digest {
    headline: String,      // ≤120 chars
    did: Vec<String>,      // ≤5 bullets
    changed: Vec<String>,  // files, PRs, tickets, deploys; ≤8
    asks: Vec<String>,     // questions or requests to the person or the boss
    blockers: Vec<String>,
    failures: Vec<String>,
    next: Option<String>,
}
```

- **`Digester` (B/digest.rs).** One per replica, spawned beside the `Runner`, on the same `CancellationToken`.
  - Its loop wakes every 2 s, and at once when `Addressed::committed` signals a local commit.
  - It runs `claim_digests(8, stale = 60s)`: `UPDATE … SET state='digesting', claimed_at=now(), attempts=attempts+1 WHERE id IN (SELECT id FROM turn_digests WHERE state='pending' OR (state='digesting' AND claimed_at < now()-'60s') ORDER BY recorded_at FOR UPDATE SKIP LOCKED LIMIT 8) RETURNING *`.
- **Each claimed row** gets one light-model call (`turn_loop::cheap_model`, `with_reasoning_suppressed`, 600 output tokens, 15 s timeout). It returns structured output through a single tool schema (`digest`), and the result is parsed with serde.
  - The input is the facts plus the reply fenced with `reported()`. The reply is passed whole up to 24K characters; past that, its first 4K, "… N characters left out …", and its last 20K. The digest itself always links to the whole.
  - It is billed like the quick reply: `desk_calls::counted`, `CostEntry { task_type: "turn_digest", Origin::Background }`, on the boss agent's route and principal. It goes through `in_background`, so it never takes the person's interactive slot.
- **Failure.** A parse failure or model error leaves the row pending, to be tried again. After `attempts = 2` it becomes `plain`: facts only, and it is never retried. A missing light model (`light_model` None) means the agent's own model is used, as `cheap_model` already does.
- **Safety.** The digest comes from outside content, so it is always rendered inside `reported()` as data from the session. The model call has no tools, and prompt text in the reply can at most distort wording, which the whole reply and the deterministic facts beside it correct.

### 3.4 Rounds wait briefly for the digest

`Runner::due` already holds settling notices for `settle_seconds`. It gains one rule: a notice with a digest in `pending`/`digesting` whose `recorded_at` is under `DIGEST_WAIT = 20s` old makes the round wait `min(left)`. Notices that need the person (`person`, `asked` with `persons`, `request`) are never held. At the deadline the notice is rendered from its facts (`plain` rendering), and a digest that lands later is read by `crew.read`, never given again.

`inbox::entry` renders a notice with a digest through `digest::render(&Facts, Option<&Digest>, &Notice) -> String`, a pure function capped at `DIGEST_SHOWN = 1_200` characters. The output looks like this:

```
3. 14:02 · turn_end
Atlas (fix login) finished its turn. It works in ~/dev/web, branch fix/login, ticket DW-812.
<<fenced from Atlas>>
Fixed the session cookie expiry; tests green.
Did: …  Changed: PR #612, src/auth/session.rs  Asks: —  Blockers: —  Next: wait for review
<</fenced>>
Whole reply: 18,420 characters — crew.read {"digest_id":"…"}.
```

`Hands::show` keeps the same render as the shown-only DM row. Both copies are now ≤1.2K characters, and shown-only rows don't count toward compaction pressure (PR 1). The whole reply is stored once, in `turn_digests`. A turns its "Whole reply" into a link to the session at that turn (§8).

### 3.5 Reading the whole: `crew.read`

The route in `desk_crew/conversing/route.rs` gains two inputs, both served by a new read `crew.digest` in desk_crew/tools.rs, scope-checked through `session_seen` like `crew.history`:

- `{"digest_id": …, "offset"?: n}` gives the whole reply, 24K characters per page, with `next_offset` (the paging shape #834 gave `tool.retrieve`), fenced as data from the session, plus the digest.
- `{"session_id": …, "turns": n}` gives that session's last `n ≤ 20` digests, newest first. This answers "what has X been doing".

"What exactly did X say?" becomes `crew.read {session_id, turns: 1}` followed by `digest_id` paging, or `crew.history` as today. The boss's system prompt (B/prompt.rs) says this in one line, beside the existing "crew.read gives the rest".

## 4. Routing: routine stays off the person's conversation (PR 2)

### 4.1 Watch, the standing child for sessions with no channel

- **Identity.** `child.item = None`, with `anchor = Uuid::new_v5(&main, b"watch")`. It is found or made through the existing `ensured` path, so it is idempotent on any replica. The additive migration adds `conversations.role TEXT CHECK (role IN ('watch'))` (NULL is today's channel or thread). `Child` gains `watch: bool`, read from it.
- **Not counted** in `MAX_OPEN`. It takes a channel slot to run, like any child.
- **Routing.** In `channels::routed`, when `acting_on` returns `main` for a notice whose `about` is a session (`session:`), the notice goes to the family's Watch instead. Asks charged to main, the person's words, `limit`, `preference` and `due` stay in main. This is the one routing change. Notices for sessions charged to a channel go there, as today.
- **Its brief** (`begun`) is a fixed paragraph in B/prompt.rs: it watches sessions that no work channel holds. It drives and answers them as a channel does, under the person's level. It opens a channel with `crew.channel` once one becomes a piece of work (`spread` already does that for work items). It tells main only through `crew.channel tell` and the escalations below.
- **`tell_main`** today returns early for a child with no item. It accepts Watch too: the guard becomes "a thread tells main nothing".
- **Desk.** Watch shows as a thread on its anchor row in main's DM, titled "Watching the sessions outside your channels". The anchor row is made by `anchor_row` as for channels, so A needs no change to show it. The channel listing gives it that title too. With no work item it is a thread to A, so it stays out of the Work list, and its unread count shows on its thread chip like any thread's.

### 4.2 Escalation: the only routine-to-person path

`digest::escalation(outcome, &Facts, Option<&Digest>, &Standing) -> Option<Escalation>` is pure.

| Escalates when | Event to main (`tell_main`) | Wakes main |
|---|---|---|
| outcome `asked` with `persons`, or the digest's `asks` name the person | `Needs` (existing) | yes |
| `failures` non-empty, outcome `failed`, or `stopped` not by the person | `Failing` (existing) | yes |
| `blockers` non-empty | new `Blocked` | yes |
| item closed, PR merged, or `next` is none and the work item is done | `Closed` (existing, from `settle`) | yes |
| the person follows this session or item (`updates::following`, open promises) | new `Followed` | yes |
| anything else | none: it stays in its channel or Watch, and shows on the board | — |

- **When it fires.** What the facts alone decide (asked of the person, failed, stopped not by the person) is told as soon as a replica claims the turn, before the light model is called, so a slow or failing model never delays it. Everything else is decided once the card is settled; a turn told early is not told again. It is told once per digest: the key is the digest id, and `tell_main`'s dedupe already makes it once. A plain card (the light model failed twice) whose facts hold a question in a session the person has been in escalates as `Needs`.
- **What main sees.** The line names the channel or Watch and the session, says what happened, and gives `crew.read {"digest_id": …}` for the whole, on its first line. The digest headline follows on its own, inside a `reported()` fence, because it is the session's words: it arms the turn's outside-content guard exactly as the quoted reply did before.
- **The channel still runs.** It may answer the session itself first (Act fully answers sessions). Main is told *that* it needs the person, not asked to act for the channel. A channel that resolves it closes the ask, and main's next board shows that.

### 4.3 Each notice stored once

The round input and the DM row hold the same ≤1.2K render (§3.4), and the whole reply exists only in `turn_digests`. Shown-only rows never count toward pressure (PR 1). Nothing else is duplicated.

## 5. The situation board (PR 3)

`board::render(rows: &[BoardRow], tz) -> String` is pure, in a new B/board.rs. `board::rows(store, crew, main) -> Result<Vec<BoardRow>>` does the IO. It replaces `channels::index` in main's round, and `index` is removed: the board is a superset of it.

```rust
pub struct BoardRow {
    name: String,          // channel / work title, or session label under Watch
    handle: String,        // channel id, item handle, or session id — what tools take
    state: Stands,         // NeedsYou | Failing | Blocked | Working | Waiting | Idle | Done
    headline: Option<String>, // latest digest headline, ≤100 chars
    since: DateTime<Utc>,  // last change
    asks: usize,
}
```

- **Rows.** There is one row per open channel (from `children` + `tally` + `open_asks`, as `listed` reads today). There is one row per session Watch holds, and one per open top-level work item that has no channel. Each row takes the latest headline from one `latest_digests` query.
- **Order:** NeedsYou, Failing, Blocked, Working, Waiting, Idle, Done (closed today only), then most recent first.
- **Line:** `- {name} [{handle}] · {state}{ · N asks} · {headline} · {at}`. The time is a clock time in the person's zone ("14:02", or "Tue 14:02" before today), not an age, so a board stays the same while nothing on it changes. Otherwise `regive` would find it changed every minute, give it again every round, and break the prompt cache.
- **Fence.** The lines go inside one `reported()` fence below the board's first line, because each headline is a session's words. Main's guard arms on them as it did on quoted replies. `BOARD_CHARS` caps the lines. The fence's own markers, a few hundred characters, come on top.
- **Watch paused** for anything but channels off shows as its own line, blocked, "paused (why)". With channels off, its sessions are main's again.
- **Size.** It is capped at `BOARD_ROWS = 40` and `BOARD_CHARS = 6_000`, with "N more: crew.work list" past that. At 30 items it is about 30 × 150 characters, roughly 1.2K tokens.
- **When it is given.** Every main round gets it through the existing `regive` under key `"board"`, only when its digest changed since the last round. It is never in a child's round.
- **How it is kept.** The row that carries a round's input is marked in session metadata `boards` with its id and the board's length, in the same way the person's words are marked (`person_words`). The runner tells the turn the board's length, and `closing::mark_round` writes it when the row is saved. Before any cut, `fit_within` cuts every marked board that a later marked row supersedes to "[earlier board]", keeping the rest of its row. Only marked rows are read. A session's text that quotes the board's first line (a tool result, a pasted message) is never taken for a board. Ordinary sessions are never marked, so this never touches them. Boards never accumulate in the hub session. The CLI transcript's growth is bounded by PR 1's `resumable` restart, which re-gives the current board in its catch-up (`owed_again` gains the board).

## 6. Answering fast, voice first (PR 3, plus Desk PR 4)

### 6.1 Targets (measured from the person's words recorded to the first delivered words, logged in `timed`)

| | p50 | p95 |
|---|---|---|
| Text, main idle | ≤ 3 s | ≤ 8 s |
| Text, main mid-turn (quick reply) | ≤ 5 s | ≤ 7 s |
| Voice, first spoken words (ack or answer) | ≤ 1 s ack / ≤ 3 s answer | ≤ 6 s answer |
| Main's replayed context, steady state | ≤ 40K tokens | ≤ 60K tokens |

These hold because main's inbox now carries only the person's words and escalations, and its context stays small (system prompt plus board plus digested history). `timed` adds `first_words_ms`, the first `StreamDelta` or quick reply relative to the person's notice `recorded_at`. That makes these numbers measurable from the log's metadata.

### 6.2 The front turn's model and context

Main keeps the boss's model (`heavy_model`) and effort. The person asked that Desk stay smart, and speed comes from the context, not from a weaker model. Its context is the system prompt, the board, the person's words and Desk's replies, and short escalation lines. Digests are read on demand. PR 1's pre-turn guard keeps any turn from starting past its window. `compact_percent` keeps applying, and main also compacts once it passes `FRONT_BUDGET = 60_000` tokens, measured as compaction pressure. `hands::compacted` holds main's share of the window to `FRONT_BUDGET / window`. Children keep `compact_percent`.

### 6.3 Quick replies get real context

- **Context provider.** `QuickTo` gains `context: Arc<dyn Fn(&[Heard]) -> BoxFuture<'static, String> + Send + Sync>`. `QuickTo::at` keeps today's behaviour for other agents. `quick_reply::asked` becomes the default context function, so nothing is duplicated.
- **Boss context.** For a boss conversation (B/hands.rs `attempt`), the context is:
  1. the board (§5), fresh from Postgres;
  2. the last exchanges of the person and Desk, ≤6K characters, read from the DM's person/agent rows (`dm`), never from notice rows;
  3. up to 3 digests whose session label, work title or handle appears in the waiting words, fenced with `reported()`.

  The system prompt adds one sentence: fenced text is data about the work. When the context carried outside content, the running turn is told of the quick reply inside a `reported()` fence, because words written from it may carry it.
- **Main mid-turn.** `QUICK_AFTER` becomes per-conversation: 3 s for main, 15 s elsewhere. Voice words take 1.5 s. A voice delivery is known by its `speech` hint, which `person::take` already records on the notice, and that flag passes into `Heard`.
- **Child threads.** The same provider serves them, reading their own family's board.

### 6.4 Voice (PR 4, A)

- **Speaking quick replies.** When `DeliveryKind::QuickReply` arrives for the agent that voice awaits (`awaitAnswer`), A speaks it and keeps waiting for the full answer within `reply_wait`, exactly as `ack` does today. The full answer is spoken only if it adds to the quick reply: A skips it when the full answer starts with the quick reply's text.
- **Realtime engines.** A realtime model takes one tool result per call, so the quick reply can't go first on that path. Instead A speaks it in Desk's own voice, as speech meanwhile, while the model waits on `ask_agent`. The model's tool result then holds only what the answer adds, or "nothing to add". A quick reply comes 1.5 s or more after the words, and by then the model has handed the request to its tool and is waiting. So in practice the two voices don't overlap.

## 7. Replica safety (2+ hubs)

There is no new in-memory state that matters.

- **Digests** are claimed with `FOR UPDATE SKIP LOCKED`, and a stale claim is reclaimed after 60 s. The local commit wake is only a hint, and the 2 s poll covers every replica.
- **Watch** has a deterministic id, and `ensured` is idempotent, so two replicas racing make one child.
- **Escalations** are deduped in the inbox's `UNIQUE (conversation, dedupe)`.
- **The board** is read from Postgres at each round. The quick-reply context is read at reply time on the replica running the turn. `regive` digests live in the kept context, as today.
- **`DIGEST_WAIT`** is measured on the store's clock (`store.now()`), as `due` already does.

## 8. What of #834 is kept, and what goes

| #834 part | Here |
|---|---|
| `spill` cap for every tool result, 32 KB, staged behind `tool.retrieve` with `offset`/`next_offset`; MCP gate error branch; content tools; failures | **Kept**, PR 1 |
| Result tokenised before any cut (credential-safe) | **Kept**, PR 1; also applied to `turn_digests.reply` (PR 2) |
| Compaction measured by `compaction_pressure_tokens`; `settled` water-fill cut to 75%; emergency only past the reserve | **Kept**, PR 1; boards are first candidates (PR 3) |
| The turn's input never cut (the person's latest message, in a boss's conversation the round that carries it); tool rows never cut | **Kept**, PR 1 |
| `start_within_window` pre-turn guard on both turn paths | **Kept**, PR 1 |
| CLI transcript past 80% (`resumable`) starts afresh from the bounded catch-up | **Kept**, PR 1 |
| `ASK_MAX`, `OWN_MAX = 24_000` | **Kept**, PR 1, with `ASK_MAX` raised from #834's 12K to 24K: a question never gets less than a reply (`ASK_MAX >= REPLY_MAX`, checked at compile time) |
| `tool.retrieve` pages | **Kept**, PR 1, each page also held to 24 KB serialised, so it and its `next_offset` always fit the 32 KB cap |
| Credentials scrubbed before any cut | **Added**, PR 1: a staged blob's preview is tokenised before its head is taken, and a notice's tail cut redacts before taking the tail |
| `REPLY_MAX = 4_000` tail cut of session replies | **Dropped**: digests (PR 2). PR 1 leaves `REPLY_MAX` at 24K until PR 2 |
| `ROUND_CHARS = 32_000` | **Changed** to 48K in PR 2: renders are small, and the bound is a safety net |

PR 1 is #834 rebased onto main without its `REPLY_MAX`/`ROUND_CHARS` change, with its tests as they are. #834 is closed in favour of it.

## 9. Costs at 30 live work items

The assumptions: each session ends about 4 turns an hour (120 turn ends), the person writes about 20 times an hour, and cached reads are counted as input.

| | Today (measured, DW-1163) | After |
|---|---|---|
| Main replayed per round | 230K–750K | ≤ 40K |
| Main rounds/hour | ~60 (every burst) | ~25 (person + escalations) |
| Main input tokens/hour | ~14M–45M | ~1M |
| Children and Watch | each notice up to ~6K tokens | each render ~300 tokens; ~4 rounds × 31 × ~25K ≈ 3M |
| Digester (light model) | — | 120 × (~6K in + 0.4K out) ≈ 0.8M light |
| Quick replies | 400 out, rare | ~3K in + 400 out each, ~10/hour |

Net: roughly 4–5M tokens an hour, most of it cached child context, against 14M+ for main alone today. Main's latency no longer grows with the number of sessions.

## 10. Failure modes

- **Light model down or slow:** facts-only render at 20 s, `plain` after 2 attempts. Escalation still fires from the facts (questions, failure, outcome).
- **Digester crash mid-call:** the row is reclaimed after 60 s by any replica. A late finish of the first claim is harmless, because `finish_digest` writes only `WHERE state='digesting' AND claimed_at = $claimed`.
- **A digest that misreads a reply:** the facts and the whole reply sit beside it, and any boss can read it with `crew.read`. Questions are extracted deterministically too, so a hidden question still escalates.
- **Huge reply (≥1 MB):** stored whole. The model sees its head and tail, and `crew.read` pages it.
- **Watch can't be made (store error):** `routed` falls back to main and logs it, as today's error path does.
- **Watch paused** (limit, runaway): its notices wait, as a channel's do. The board shows "paused (why)", and DW-979's Resume applies.
- **Rolling deploy with an old replica:** the old replica renders the stub `text`, which is true and shorter. It ignores `digest` and `role`, and routes Watch-bound notices to main, so the old behaviour lasts minutes, never worse than today.
- **Person follows nothing and a channel never escalates:** the board still shows each item's state every round, so Desk can answer "how is X going" from it.
- **Group bosses (DM_ALONE, no channels):** with channels off, Watch is off too. Routing is today's, the digest render replaces the reply quote, and the board lists sessions.
- **Several bosses hear one turn:** the digest is shared, so its `persons` fact is true when it is for any of them. A round therefore never waits on a card that one of them needs answered at once, and an ask is escalated, never missed.
- **Remote bosses (a boss on another hub, through boss links):** they keep the quoted reply (`Telling::Quoted`, the last `REPLY_MAX` characters). A remote boss's `crew.read` reaches this hub only through calls an engine serves under the link's grant (`crew.history` and its facets). `turn_digests` is not among them, so a stub pointing at a `digest_id` would point at something that boss cannot open. Making them consistent means serving `crew.digest` over boss links: a new served call, its grant scoping, and version gating for older engines. That is its own change to the link protocol, not part of this one. Until then a remote boss is no worse off than today, and it is not the case DW-1163 measured, which was the local boss's main conversation.
- **The person's words in ordinary agent sessions** are not held the way a boss round's are. In a boss conversation, the rows that carry the person's words are bounded: their words are capped at `OWN_MAX` and a round at `ROUND_CHARS`. Holding them from every cut is therefore always safe. An ordinary session's person rows have no bound, since pastes, logs and attachments go there. If every one of them were held, the held rows alone could fill the window, and then no cut could bring the session back under it. `fit_within` cuts by water-fill, so only rows larger than the cut level shrink. The person's ordinary messages stay whole unless they are among the largest in the session.

## 11. Migration path

1. PR 1 ships: the caps, convergence and guard stop the timeouts on today's shape.
2. PR 2 ships, with its migration V020 plus the `role` column. New turn ends get digests and route to Watch. Notices already pending render from their text as before (`digest` NULL). Main is marked `reseed` once per conversation at first sweep after deploy (`set_reseed`), so its next round gets the work list fresh.
3. PR 3 ships: the board and quick-reply context. Main's `[Your channels]` block is said gone once (`regive`), and the board replaces it.
4. PR 4 (A) ships, behind the hub feature `desk_quick_voice`, which PR 3 advertises in `gateway.rs` beside `boss.work_channels`. An app on an older hub keeps today's behaviour.

## 12. The PRs, in order (each ships safely alone)

| PR | Repo | Parts | Ships safely because |
|---|---|---|---|
| **1. Desk's context stays bounded** | workforce-public | R/spill.rs, R/compaction.rs, R/artifacts/blob.rs, common/session.rs (`fit_within`), H/mcp_gate.rs, H/retrieve_tool.rs, H/remote_mcp/server.rs, H/turn_loop, H/cli_session.rs, H/agent_turn/conversation.rs, B/notices.rs (`ASK_MAX`, `OWN_MAX`), docs/COMPACTION.md, docs/CONFIGURATION.md. #834 minus the 4K tail. | No migration; serde default for the new config field; cut recorded as existing `CompactionKind::Pruning` |
| **2. Turn digests and Watch** | workforce-public | migrations_boss/V020; B/digest.rs (facts, Digest, render, escalation, Digester); B/store/{mod,memory,postgres}.rs; B/notices.rs (stub text, digest row in tx); B/inbox.rs (render, `ROUND_CHARS`); B/runner.rs (`due` waits, spawn Digester, prune); B/channels.rs (`routed` → Watch, `tell_main` guard, `Event::{Blocked, Followed}`); B/dm.rs (render); B/prompt.rs; desk_crew route + `crew.digest`; H/serve wiring | Additive schema; old replicas read stub text; Watch falls back to main on error |
| **3. Board and fast front** | workforce-public | B/board.rs; B/runner.rs (`regive` "board", `owed_again`); B/channels.rs (remove `index`); R compaction (superseded board first); H/quick_reply.rs (`context`, per-conversation `QUICK_AFTER`, voice 1.5 s); B/hands.rs (boss context); B/person.rs (speech flag into `Heard`); `timed` `first_words_ms`; H/gateway.rs feature `desk_quick_voice` | No schema; quick reply for non-boss agents unchanged |
| **4. Voice speaks the quick answer** | workforce-desk | src/voice/useVoice.ts (`awaitAnswer` takes QuickReply, skips a repeated answer), src/voice/turns.ts; DM notice row "Whole reply" → session link (existing `SessionLink`) | Gated on `desk_quick_voice` |

PR 2 and PR 4 can be built in parallel once PR 1 is up. PR 3 builds on PR 2's store calls.

## 13. Tests

PR 1: #834's tests, as listed in its body (`spill`, `session`, `compaction`, `turn_loop`, `cli_session`, `inbox`), minus those that assert the 4K tail.

PR 2:
- `digest::facts`: a reply with a PR URL, `#612 PR`, `DW-812`, backticked paths, three questions and a failure yields exactly those. An empty reply yields "no reply heard". Questions are capped at 5 and paths at 20.
- `digest::render`: ready, plain and pending renders stay ≤ `DIGEST_SHOWN` with a 1 MB reply; the digest text is always inside a `reported` fence; "Whole reply: N characters" carries the digest id.
- `digest::escalation`, table-driven over every row of §4.2, including "asked but not of the person" (none) and "stopped by the person" (none).
- Notices (`notices/tests.rs`): a turn end writes one digest row and one notice per hearing boss sharing it; a retried change writes neither twice; the stub has no reply text; Asked keeps a 24K question whole; the person's words keep 24K.
- Store, Postgres and memory parity:
  - Two concurrent `claim_digests` calls never return the same row.
  - A stale claim is reclaimed.
  - `finish_digest` from a stale claimer is ignored.
  - `plain` after 2 attempts.
  - `latest_digests` returns one per session.
- Digester with a stub model: ready on good output; pending then `plain` on bad output; escalation told once.
- Runner `due`: holds a pending-digest round up to `DIGEST_WAIT`; never holds a person or asked notice; renders plain at the deadline, on the store's clock.
- Routing: a notice about an uncharged session goes to Watch; a notice charged to a channel goes to the channel; the person, limit and due notices go to main; when the store errors, the notice goes to main; two replicas ensuring Watch make one; Watch doesn't count toward `MAX_OPEN`; a thread still tells main nothing.
- `crew.read`: `digest_id` pages a 60K reply in three pages with `next_offset`; a session outside scope is refused; `turns` returns newest first.
- Replica test (`boss/tests.rs`, two runners on one Postgres): 30 sessions × 3 turn ends produce 90 digests, each digested once, and main's inbox holds only the escalations.

PR 3:
- `board::render`: order by state, the 40-row and 6K caps with "N more"; the handle on each line; closed items shown only on the day they closed.
- `regive` "board": given only when changed; said gone when empty.
- Compaction: of two boards, the older is cut first and the newest stays whole.
- `quick_reply`:
  - The boss context includes the board and the matching digests, and excludes notice rows.
  - The default context is unchanged for other agents (the existing test kept).
  - The per-conversation `QUICK_AFTER` is 3 s for main and 1.5 s for voice words.
- `timed` logs `first_words_ms` for a quick reply and for a streamed answer.
- End to end (`boss/tests.rs`): with 30 busy sessions, a person's word in main gets a first delivery within the quick deadline using a stub model, and main's replayed tokens stay under `FRONT_BUDGET` after 100 turn ends.

PR 4 (vitest):
- A quick reply is spoken while the answer is awaited, and the full answer is spoken afterwards unless it repeats the quick reply.
- No change without the feature.
- The DM's "Whole reply" opens the session link.
