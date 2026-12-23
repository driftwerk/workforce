# DW-982 — Desk answers a simple question in seconds

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases. / Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns. / Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective / Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests. / Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## What was measured

All figures come from metadata only: the live hub log, and the timestamps, token counts and tool names in the boss's Claude Code transcripts. No message text was read.

**Window:** 22 Dec, 14:00–20:50. The boss's conversation is on the claude-code route, running `claude-opus-5-6`.

**Where a reply's time goes.** Each person message was timed from when it arrived to the boss's first `crew.tell_person`:

| Stage | Resumed transcript | Fresh transcript |
|---|---|---|
| Arrival → turn starts | 15–60 s, or 4–6 min behind a running turn | same |
| Turn start → first tell | median ~17 s (6–59 s) | median ~42 s (4–98 s) |
| Model calls in the turn | 2–9 | 7–16, plus several `ToolSearch` rounds |
| Tool calls in the turn | 3–21 | 13–105 |

A single model call takes about 1.5–2.7 s whether the context is 50k or 300k tokens. Model speed is not the cause.

The cause is how often a turn starts on a fresh transcript. A fresh transcript costs:
- about 50k tokens of cache to create;
- the deferred tools found again;
- the work list and watches given again whole (`owed_again`);
- the boss getting its bearings again.

On a fresh transcript, the boss sweeps the crew before it answers.

**Why nearly every turn starts fresh: the restart storm.**
- `boss::hands::outgrown` restarts the CLI transcript once it is past `compact_percent` (60) of `cli_window(model)`.
- `cli_window` says 200k for any model without `[1m]`, so the limit is 120k.
- Claude Code reports `contextWindow: 1000000` for `claude-opus-5-6`, checked with `claude -p --output-format json`. The transcripts reached 277k with no CLI compaction.
- A fresh transcript opens at 68–79k: system prompt, tools and the opening. Almost any turn crosses 120k.
- When it does, the hub summarises the session: a memory flush plus a summary, 15–20 s of the person's plan. The next turn then starts a fresh transcript. This happened 112 times in the log.
- The logged thresholds (3.7k–10.6k) are `summarising()`'s 0.9 × current pressure, not a wrong reserved floor.

**Why the transcript grows ~25–30k tokens a turn with no tool calls:**
- Every boss turn re-sends the hub's per-turn context block: profile, notes, memories, runtime, goals, channel context and check-in. That is 63–115k characters.
- 57k of the 72k characters in long passages are identical to the previous turn.
- `agent_turn::conversation::answered` keeps the passages a transcript holds, to leave them out next time, only for `is_crew_channel`.
- When this was written (DW-731), boss conversations lived on `desk:checkin:*`. Since DW-868, the boss's one conversation is the person's Desk DM, channel `desk`. It never keeps them, and zero "Unchanged since…" lines were sent.

**The summarising pass fell through to emergency** (20:27:45).
- The pass meant to summarise once, so the CLI can restart, ran through `compact_if_needed`.
- Its single pass moved 25,268 → 24,696 tokens, which was still above its 0.9 × threshold.
- So it ran an emergency compaction too: a second flush and summary.

**Not causes:**
- The "no identity in scope" login warnings stopped on 20 Dec, and there are none today.
- The `haiku` calls, about 100–300 an hour, are Desk's YES/NO reply readings (`desk_crew::reading`), gists and know-how intents. They run off the boss's turn, and per-call latency shows no throttling.
- The stale-baseline metadata discards on the session come from compaction racing turns. They fall away with the storm.

## Design

### 1. A boss's own conversation leaves out what its transcript holds
- `answered` takes whether the conversation keeps passages, not a channel.
- `conversation::keeps_passages(session)` is true for `session.is_boss_conversation() || is_crew_channel(&session.channel)`. This mirrors `Transcript::of`, which already treats a boss conversation first.
- Everything else about holds is unchanged:
  - holds are dropped when the CLI compacted or the size fell or is unknown;
  - goals are always given whole;
  - a fresh transcript is given everything.

### 2. The window a transcript runs in is the one the CLI reports
- `ClaudeCodeResult::context_window` is read from the result's `modelUsage`: the served model's `contextWindow` only (its keys are the served model ids, checked with `claude -p --output-format stream-json`). It is 0 when the served model has none, as with Codex or an older CLI; a helper model's window is never taken for it.
- `EngineSlot::window` (`#[serde(default)]`, 0 = unknown) keeps the last non-zero report, and `EngineSlot::window_model` the model the turn that said it asked the CLI for.
- `cli_session::ran_in(slot, model)` is the window the transcript last ran in: `slot.window`, or `cli_window(model)` when unknown. The boss's `outgrown`, which runs right after a turn, uses it.
- `cli_session::transcript_window(slot, model)` is the window for a turn about to ask for `model`: `ran_in` while `model` is the one that said it, else `cli_window(model)`. The crew's rotation in `Transcript::of` uses it, and so does the switch guard (below).
- No config grammar changes. `compact_percent` keeps its meaning: a share of the model's real window.
- Crew channels' size rotation now also sees the real window: their cap is `min(crew_rotate_after_context_tokens (200k), 60% of the window)`, so on a 1M model they rotate at 200k instead of 120k, which a fresh crew transcript (~70k) no longer crosses within a turn or two.

### 2b. A model or login switch never resumes a transcript past its window
- `cli_session::outruns(slot, model)`: the window for `model` is smaller than the one the transcript ran in, and its size is past `resumable` (80%) of it. A boss's `Transcript::of` starts a fresh one then, before the CLI is asked to resume it.
- A switch that can't be seen ahead (same model name, a login whose plan runs it in less) is caught as it happens: a resumed round the CLI fails with a context overflow (`ClaudeCodeResult::lost_transcript`, the CLI's own error read by `failover::classify_error`) starts a fresh transcript once, as `--resume` finding none already did.

### 3. A restart must free at least half the transcript
- `EngineSlot::opened_tokens` (`#[serde(default)]`) records what the transcript's first model call read. It is set once, on the slot's first turn, from `ClaudeCodeResult::opened_tokens` (the first call of the round).
- `outgrown` restarts past `min(max(share × window, 2 × opened_tokens), 80% × window)`.
- This keeps a model with a genuinely small window from storming, because the floor a fresh transcript opens at can't trigger its own restart, and the cap keeps the restart short of where the CLI compacts the transcript itself (which would drop passages a turn had left out) or errors.
- `opened_tokens` comes from the turn's first round that said a call, a round the person stopped included (`RoundEnd::Stopped` carries its `Reading`).

### 4. The restart's summary is one summary
- `CompactionEngine::summarise(session)` runs one full compaction when at least `min_messages_to_compact` messages can be summarised. It never prunes and never falls through to emergency. It returns whether it summarised.
- `turn_loop::Compactor::compact_restarting` takes a `Pass`:
  - `Pass::IfNeeded(ReservedContext)`, which is today's `compact_if_needed`;
  - `Pass::Summary`.
- `hands::compacted` picks `IfNeeded` when the session itself needs compaction. Otherwise, when a transcript is outgrown, it picks `Summary`.
- `summarising()` and its threshold arithmetic are removed.

### 5. The person first
- Rule 1 of `boss::prompt::LOOP` says: when the person's own words are among the notices or reach you mid-turn, answer them first with `crew.tell_person`, before acting on any other notice. Give the answer, or say what you are checking and when they will hear.
- Rule 7 already asks for the answer "as soon as you have it". Rule 1's "act on each notice now… to the end of the work", over oldest-first notices, sent the boss sweeping first.
- Follow-ups already reach a busy Claude Code turn between its steps (mid-run input), where this rule applies.
- A busy turn that steps on without taking them is cut (`boss::liveness`): once a step begins `ANSWER_QUIET` (60 s) after the person's words were given and they are still untaken, the turn is cut at that step boundary (never while a tool runs or it compacts), and the next turn answers them with DW-979's hand-over. This is what a Codex boss, which takes no input mid-run, did for a whole run before.
- So that this never cuts a turn that has the words, `agent_turn::cli` says `InjectedMessage` when it takes follow-ups into a round's opening input (the first round's, or the next round's), as the CLI's replay already says of those it takes mid-run.

### 6. Timing in the log
- `agent_turn::cli` logs each served CLI turn at info, `a CLI turn was served`, with:
  - agent and route;
  - whether its transcript was resumed;
  - rounds and tool calls;
  - opening, final context and window tokens;
  - duration.
- `boss::runner::turn` logs `a boss turn ended`, with:
  - the conversation;
  - notices and how many were the person's words;
  - how long the oldest of the person's words waited before the turn began;
  - how long the turn took;
  - how it ended.
- The compaction trigger log adds `pressure_tokens`, the figure actually compared with the threshold.

## Edge cases
- **Slots saved before this change** have `window = 0` and `opened_tokens = 0`. They fall back to `cli_window` and no floor, which is today's behaviour, until their next turn records both.
- **A round that reports no `modelUsage`** keeps the slot's last window.
- **A CLI compaction mid-turn** drops holds as today. `opened_tokens` is not reset, because the floor belongs to the transcript.
- **A fresh slot made on `SessionNotFound` recovery or `Kept::Outgrown`** starts at zero and records its own opening.
- **Two or more replicas:** all new state is on the session's engine slot, saved with the turn as today. Nothing is held in memory; the liveness reading is per live turn, on the replica running it, as in DW-979.
- **A model switch** with a different name for the same model (an alias) starts one fresh transcript at most, if it is past 160k, then records the window under the new name.
- **No migration:** session metadata is JSON.

## Tests
- `conversation`:
  - a boss conversation on the `desk` channel keeps and leaves out its passages;
  - the person's own web chat still doesn't;
  - existing holds tests are kept on the new signature;
  - the crew rotation uses the learned window.
- `cli_session`: `transcript_window` prefers the slot's reported window only for the model that said it; `outruns` only for a smaller window.
- `conversation`: a boss transcript past resuming in a switched model's window starts afresh; `Reading::then` opens at the first round and ends at the last.
- `agent_turn::tests`: a resumed transcript the CLI says is too long starts afresh once, caught up.
- `liveness`: a busy turn stepping on without taking the words is cut at its next step; taken words, or a step before them, never cut it.
- `hands`:
  - `outgrown` uses the reported window and the opening floor (120k/200k storms before, and not with 1M or a high floor);
  - the summary pass makes exactly one summary, with no emergency, even when it barely shrinks the session.
- `compaction`: `summarise` summarises once, never runs emergency, and declines too few messages.
- `claude_code`:
  - `context_window` reads the served model's `contextWindow`, and 0 when it has none;
  - `lost_transcript` for a gone transcript or a resumed one past its window;
  - `opened_tokens` is the first call's read.
- `prompt`: the loop tells the boss to answer the person first.

No todos, no partial implementations, no comments beyond what is absolutely needed, and no duplicated logic. The window and floor live in one place each.
