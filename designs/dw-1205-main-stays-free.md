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
   - a channel's `crew.channel tell` lines that were news, not requests: of the 24 main turns from 13:50 to 14:12, about 11 began within 2 s of a channel's `crew.channel` call (the log names only the tool, not the action). A channel had one way to tell main anything, and that way always woke it, whether the news was "act on this now" or "for your information". The other turns began on what this design does not move: due times, asks, watches and the like.

   "A session the person follows finished" does need main, but it was told as plain "closed". Blockers, failures, closed work (main may be waiting on it) and turns of followed sessions are real reasons to wake main. But each one arrived alone, and each started its own turn.
2. **The ~95K opening is mostly the turn's own input.** It is the first model call's own context (`opened_tokens`, 94.8–99.6K on fresh transcripts), not a sum over calls. It is not tool schemas. Claude Code 2.1.358, run with the hub's flags in a plain shell (not the hub's environment), defers MCP tools behind ToolSearch, and only their names cost anything: about 7K tokens for 644 tools. The system prompt file is 54–65K characters, about 15K tokens. The rest is the fresh transcript's opening input:
   - the catch-up, up to 24K characters;
   - the whole work list, up to 32K characters;
   - the open watches and the promises, both uncapped;
   - the person's earlier words, 12K characters;
   - the board, 6K characters;
   - the round itself, up to 48K characters.

   These caps add up to well under the ~70K tokens left over, and the log does not size the parts, so a large share is still unexplained. The per-turn context the turn loop adds (daily notes, recall, lessons, the Desk work digest) is the next suspect. PR 2 logs each part's size before anything is cut.
3. **Setup was slowest around main's background compaction, but not always.** Main's 11.1 s setup and a channel's 9.0 s setup both began at 14:06:59, one second after main's compaction started; that compaction's memory flush and summary took 16 s. A 7.97 s setup at 14:07:37 began after it ended, so compaction explains only part of it.
4. **The quick reply only starts to be written once its wait is over.** `quick_reply::watch` waits 3 s, then builds its context and calls the light model. `waited_ms` is logged after delivery, so the light model's 3.5–5.7 s comes on top of the 3 s.

**After this change.**
- Main wakes only for:
  - the person's words, and questions to them;
  - blockers and failures;
  - what a channel asks main to act on (`crew.channel tell` with `wake: true`);
  - closed work, and work the person asked to hear about;
  - its own asks, due times and watches.
- What needs nothing of main waits in its inbox and comes with its next round, so main still knows it, and nothing is dropped. The person's words always start a round at once.
- Real escalations that come in bursts wait main's settling time, so a burst is one round.
- Every turn's log line, and each follow-up's, says which kinds of notice it ran on.
- The quick reply is written within its wait (PR 3), and each part of a boss turn's opening is sized in the log (PR 2) so the opening can be cut where it is large.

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
| B/channels.rs | It extends the existing rule (and the one "Desk's helpers" (DW-1231, hub #849) grows, with the same `unwoken` and `wakes`): a channel's routine-weighted lines ride along. A new event, `Notes` (`notes`), is routine, for what a channel tells main that it need not act on now. `Told` becomes routine: the person has read it already. `unwoken()` gives the `LIKE` patterns of every routine event, and `wakes(notice)` is false only for a routine channel line. `Event::settles`: `Failing`, `Closed`, `Says`, `Blocked` and `Followed` wait to batch. |
| B/channels/tool.rs `tell` | From a channel, `wake: true` tells main as `Says`, which wakes it; otherwise as `Notes`, which rides along. The tool, Watch's prompt and a channel's own prompt say when to wake main. |
| B/store `tally` | `pending` counts only the notices that wake, so main's banner and the board don't show main starting on what came in while riding notices wait. |
| B/notices.rs | `settles` also takes the channel events that settle. |
| B/runner.rs `due` | A round is owed only for the notices that wake. If none wakes, nothing is owed, except when a full page of riding notices could hide a waking one behind it: then a round drains them. Settling is judged on the waking notices alone. |
| B/store/postgres.rs `waiting` | Leaves out pending `channel` notices whose dedupe is `LIKE ANY(unwoken())`, as #849 does. The memory store already leaves out routine channel lines. |
| B/digest.rs `escalation` | `Followed` is checked before `Closed`, so finished work the person follows is told as such. |
| B/runner.rs `timed`, `follow_up` | Log `kinds`, for example `channel.needs=2,person=1`: kinds and event names only, never text. A follow-up logs "a boss turn was followed up". |

### What stays, and why that is safe

- Only `Told` changes weight, to routine, so main's DM shows "told the person" lines as routine rows. The person read those words in the channel already.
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
  - `what_needs_nothing_of_main_rides_along_with_its_next_round`: told, noted and opened lines start no round and no sweep wakes them. The person's words then start one round that carries all of them.
  - `what_a_channel_needs_of_main_wakes_it_and_a_burst_settles`: a blocked session waits out the settling time, and a question for the person starts a round at once, carrying the rest.
- runner, pure:
  - `wakes` over every event;
  - `settles` over every event;
  - `kinds` counts notices by kind, and a channel's by its event.
- channels: `a_channel_wakes_main_only_for_what_needs_it`. A told line and a noted line don't kick main, a question does, and all of them wait in main.
- crew tool: a channel's `tell` with `wake: true` is told as `tell_main`, and without it as `notes`, which doesn't wake main.
- store: `waiting` leaves out told, noted and opened lines, and still wakes main for a question. `tally` counts a noted line out of `pending`.
- digest: finished work the person follows escalates as `Followed`.

## PR 2: each part of a boss turn's opening is sized (shipped), then cut

Shipped: every boss conversation's CLI turn logs "a boss turn's opening" under `boss::timing`, with the characters of its system prompt, what a fresh transcript is owed whole, its catch-up, and each block of its task. The cuts below follow once that log says where the bulk is.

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

## PR 3: the quick reply is written within its wait, and setup is timed

- **The quick reply (shipped).** `quick_reply::watch` begins writing the reply `WRITE_AHEAD` before the words are owed one, which in main is as soon as they are seen. It sends the reply when they are owed, checked against the turn first, and drops the draft when the turn takes the words in. The light model's time runs inside the wait, so the reply lands at the later of 3 s and the light model's time (3.5–5.7 s on .302), not after both.
- **Setup.** `process_message_with_progress` logs how long each of its steps takes under `boss::timing`: loading the session, building the prompt, waiting for the session's claim, and seating the turn. Those timings show whether main's own compaction holds up the session's load. If it does, the compaction's memory flush runs off the session's claim.

**Tests:**
- A quick reply is written as soon as the words wait, and delivered once at its time.
- A turn that answers first cancels the reply.
- The setup timings are logged without any text.
