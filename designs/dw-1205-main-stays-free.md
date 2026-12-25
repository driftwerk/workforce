# Desk's main conversation stays free for the person (DW-1205, follow-up)

Follows "Desk answers at once" (designs/dw-1205-desk-answers-at-once.md). Sits beside "Desk's helpers" (DW-1231, hub #849), which moves main's own long work out to helpers. This design moves out what other conversations send it.

## In plain words

**What the .302 log showed** (metadata only, 25 Dec 14:01–14:08 UTC):
- Main ran eight turns back to back, every one on a single notice and none on the person's words. They took 18–132 s each, so the person's words waited behind them.
- Each fresh transcript opened at about 95K tokens.
- Setting a turn up took 2–11 s, and the first model call came 3–12 s after the turn began.
- The quick reply came 6.5–8.7 s after the words.

**Why.**
1. **Every notice in main's inbox starts a turn of main's,** whatever it is, except "a channel opened". That includes notices that need nothing of main:
   - "the channel told the person …": the person has already read it;
   - "the channel closed its work": the board shows it;
   - "a session the person follows finished": this one does need main, but it was told as plain "closed".

   Blockers, failures, `crew.channel tell` lines and turns of followed sessions are real reasons to wake main. But each one arrived alone, and each started its own turn.
2. **The ~95K opening is mostly the turn's own input.** It is not tool schemas: Claude Code 2.1.358 defers all 644 MCP tools behind ToolSearch even with the hub's flags, and only their names cost anything, about 7K tokens. The system prompt file is 54–65K characters, about 15K tokens. The rest is the fresh transcript's opening input:
   - the catch-up, up to 24K characters;
   - the whole work list, up to 32K characters;
   - the open watches and the promises, both uncapped;
   - the person's earlier words, 12K characters;
   - the board, 6K characters;
   - the round itself, up to 48K characters.

   All of it is dense with ids and handles, which cost far more tokens per character than prose.
3. **Setup was slowest just when main's background compaction ran.** Main's 11.1 s setup and a channel's 9.0 s setup both began at 14:06:59, one second after main's compaction started. That compaction's memory flush and summary took 16 s.
4. **The quick reply only starts to be written once its wait is over.** `quick_reply::watch` waits 3 s, then builds its context and calls the light model. `waited_ms` is logged after delivery, so the light model's 3.5–5.7 s comes on top of the 3 s.

**After this change.**
- Main wakes only for:
  - the person's words, and questions to them;
  - blockers and failures;
  - what a channel asks of main;
  - work the person asked to hear about;
  - its own asks, due times and watches.
- What needs nothing of main waits in its inbox and comes with its next round, so main still knows it, and nothing is dropped. The person's words always start a round at once.
- Real escalations that come in bursts wait main's settling time, so a burst is one round.
- Every turn's log line says which kinds of notice it ran on.
- Main's fresh opening is cut to well under 30K tokens (PR 2), the quick reply is ready by its 3 s (PR 3), and setup is timed step by step (PR 3).

## Brief

Design brief, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases. / Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns. / Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective / Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests. / Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

**Rules for every PR.**
- No TODOs, no partial implementations, no comment that isn't absolutely needed, and no duplicated code.
- Pure classifiers and renderers, with IO at the edges.
- Nothing is held in memory that two replicas would disagree on.
- No migrations.
- Tests run on the Claude Code boss path.

**Kingsley's rule:** "without making Desk stupid and losing context". The person's words and Desk's promises are never dropped, and whatever leaves main stays one call away.

B = `crates/hub/src/boss`.

## PR 1: main wakes only for what needs it

### What changes

| Where | Change |
|---|---|
| B/channels.rs | `Event::wakes`: every event but those in `RIDING` (`Opened`, `Told`, `Closed`). `Event::settles`: `Failing`, `Says`, `Blocked` and `Followed` wait to batch. `wakes(dedupe)` reads a notice's event. `tell_main_as` kicks main only for an event that wakes it. `unwoken()` returns the riding events' names. |
| B/notices.rs | `wakes(notice)`: false only for a channel notice whose event rides along. `settles` also takes the channel events that settle. |
| B/runner.rs `due` | A round is owed only for the notices that wake. If none wakes, nothing is owed, except when a full page of riding notices could hide a waking one behind it: then a round drains them. Settling is judged on the waking notices alone. |
| B/store/postgres.rs `waiting` | Leaves out pending `channel` notices whose event, `split_part(dedupe, ':', 3)`, is one of `unwoken()`. The memory store does the same through `channels::wakes`. |
| B/digest.rs `escalation` | `Followed` is checked before `Closed`, so finished work the person follows wakes main. Finished work that no one follows is told as `Closed`, which rides along. |
| B/runner.rs `timed` | Logs `kinds`, for example `channel.needs=2,person=1`: kinds and event names only, never text. |

### What stays, and why that is safe

- `weight` is unchanged, so the DM shows rows exactly as before.
- A riding notice is still recorded, shown in main's DM, and given to main's next round, whether that round is a turn or a follow-up. So main knows every line it knew before, just later.
- Nothing is dropped:
  - The person's words never wait.
  - Questions to the person (`Needs`), the person writing while channels are off (`Wrote`), and a channel paused with channels off (`Off`) wake main at once.
  - Asks, due times, watches, limits, requests and failures are not channel notices, so they wake main as before.
- **Replicas.** Both checks read the store and the notice's own dedupe, so every replica decides the same way.
- **Edge cases.**
  - A dedupe that names no event (`channel:brief`) wakes main, as before.
  - An old replica during a rolling deploy wakes main for everything, as today, and is never worse.

### Tests

- runner, on both stores:
  - `what_needs_nothing_of_main_rides_along_with_its_next_round`: told, closed and opened lines start no round and no sweep wakes them. The person's words then start one round that carries all of them.
  - `what_a_channel_needs_of_main_wakes_it_and_a_burst_settles`: a blocked session waits out the settling time, and a question for the person starts a round at once, carrying the rest.
- runner, pure:
  - `wakes` over every event;
  - `settles` over every event;
  - `kinds` counts notices by kind, and a channel's by its event.
- channels: `a_channel_wakes_main_only_for_what_needs_it`. A told line and a closed line don't kick main, a question does, and all of them wait in main.
- store: `waiting` leaves out told, closed and opened lines, and still wakes main for a question.
- digest: finished work the person follows escalates as `Followed`.

## PR 2: main's opening under 30K tokens

Each part of the fresh opening is measured and cut. None of it is removed outright: what goes stays one call away.

| Part | Today | After |
|---|---|---|
| Work list on a fresh start | up to 32K characters, every open item | up to 6K characters for main: the items that need the person or are working, then "N more: `crew.work list`" |
| Open watches | uncapped | up to 2K characters, then "N more: `crew.watches`" |
| Promises | uncapped | up to 2K characters, then "N more" with where to read them. A promise is never cut inside. |
| Catch-up | 24K characters | 12K characters, the newest first. The summary and the person's own words already carry what came before. |
| Person's earlier words | 12K characters | unchanged: this is Kingsley's rule |
| System prompt, "Your Preferences" (16K characters) | whole, every turn | the 20 most recent, then a line saying `crew.preferences` gives the rest |

Every turn logs each part's size in characters, and never its text, under `boss::timing` as "a boss opening".

**Tests:**
- Each cap holds, and says where the rest is read.
- On the Claude Code path, a fresh transcript's first input keeps the person's earlier ask verbatim and keeps the work list's handles.

## PR 3: the quick reply is ready by its 3 s, and setup is timed

- **The quick reply.** `quick_reply::watch` starts writing the reply when the words are first seen waiting, not once they have waited. It delivers the reply when `after` passes, and drops it when the turn answered first. The light model's time runs inside the wait, so the reply lands at about 3 s.
- **Setup.** `process_message_with_progress` logs how long each of its steps takes under `boss::timing`: loading the session, building the prompt, waiting for the session's claim, and seating the turn. Those timings show whether main's own compaction holds up the session's load. If it does, the compaction's memory flush runs off the session's claim.

**Tests:**
- A quick reply is written as soon as the words wait, and delivered once at its time.
- A turn that answers first cancels the reply.
- The setup timings are logged without any text.
