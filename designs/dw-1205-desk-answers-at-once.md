# Desk answers at once, and still knows everything (DW-1205)

Follows DW-1180 (designs/dw-1163b-desk-stays-on-the-ball.md, hub #839–#841, Desk #645).

## In plain words

**What Kingsley saw.** He typed to Desk. The light stayed green and nothing happened for several seconds, then the answer took several more.

**Why.**
1. Desk on the Claude Code engine answers from Claude Code's own transcript of the conversation, not from the hub's copy. DW-1180 kept the hub's copy small, but the transcript only started afresh once it had doubled its opening size, and the 60K budget was a share of a window that was not the transcript's. So Desk reread about twice its opening every time, and from scratch whenever the prompt cache had gone cold.
2. A compaction runs beside Desk's turns, never in front of them. But when a turn trimmed an old row to fit while a compaction ran, the compaction's work was thrown away and done again. On 25 Dec 05:36–05:39 three of four compactions were lost this way, and the conversation stayed at 230–257K for ten minutes.
3. The quick answer only covered words sent while Desk was already in a turn. When Desk was idle, his words started the turn themselves, and nothing answered them early. Desk was told "typing" only once the turn was set up.
4. None of this could be measured: the hub's boss code logs at warning level only, so "a boss turn ended" and its timings never reached the log.

**After this change.**
- Main's transcript starts afresh at 60K tokens, whatever the window, and every restart frees at least a third of it, however large its opening.
- A compaction lands even when a turn trimmed rows to fit meanwhile. A real edit or redaction still makes it give way.
- Desk shows it is on the answer the moment his words are taken. If no words have reached him within 3 seconds (1.5 s for speech), the quick answer comes, whether Desk was idle or busy.
- Every turn logs how long each part took, and how big the transcript is and where it restarts.
- Nothing he said is lost. His own words and Desk's open promises are given again in full whenever the transcript starts afresh. Whatever leaves the front stays a pointer away.

## Brief

Design brief, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases. / Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns. / Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective / Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests. / Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

Rules for every PR: no TODOs, no partial implementations, no comment that is not absolutely needed, and no duplicated code. Write pure functions, with IO at the edges, in the code's own patterns. Nothing is held in memory that two hub replicas would disagree on. No migrations. Every test runs on the Claude Code boss path, the one Desk takes.

Kingsley's constraint: "without making Desk stupid and losing context".
- The person's own words, and Desk's own decisions and promises, are never summarised away.
- Whatever leaves the front can be read back on demand: cards and digests point to the whole reply and to `crew.read`.
- Compaction runs in the background, never on the person's turn, and the next turn swaps its summary in at once.
- The board is replaced each round, never appended.
- The front budget is kept by moving bulky session reports to cards, never by dropping recent conversation.

B = `crates/hub/src/boss`, H = `crates/hub/src`, C = `crates/common/src`.

## 1. Facts from the code and the log

| | Where | What it does |
|---|---|---|
| Transcript restart | B/hands.rs `outgrown`, `restart_at` | Past `share × ran_in(slot)` and never below `2 × opened_tokens`. `share = 60K / hub window`, but the CLI's window may differ (200K against 1M). |
| Boss rounds and compaction | H/turn_loop `stream_admitted` (`in_round`), B/runner.rs `holding` | A round never compacts inline. The runner spawns compaction under its own claim, between rounds and when idle. |
| Saving a compaction | C/session.rs `compaction_onto` | Gives way when a row it folded was changed since. `start_within_window` changes folded rows: it cuts boards and clips the largest. |
| Quick reply | H/quick_reply.rs `watch` | Watches `Untaken` only: follow-ups injected into a running turn. |
| Typing | B/hands.rs `attempt` | Said after `process_message_with_progress` returns, which is after the whole setup. |
| Log filter | C/logging `DEFAULT_FILTER` | `workforce_hub` is at warn. `timed` logs at info. |

From the log, on 25 Dec, metadata only:
- 8 compactions completed and 5 saved. The 3 lost ones each had a turn's "Cut the largest messages" inside them, and `message_count` kept rising: 542, 546, 553, 562.
- The compactions at 05:44, 05:52 and 06:02 have no threshold line, so they are summary passes triggered by an outgrown transcript, every 8–10 minutes.
- `tokens_after` in the cut warning was `estimated_total_tokens`, which counts rows never replayed. The replayed size after compaction was 13–21K.

## 2. PR 1: main holds its budget, compactions land, turns are timed

### 2.1 Main's transcript budget (B/hands.rs)

`restart_at(slot, model, percent, front)`:
- main (`front`): `min(percent of window, FRONT_BUDGET).max(opened × 1.5)`;
- a child: `max(percent of window, 2 × opened)`, as today;
- either way, never past `resumable(window)`.

The window is the transcript's own (`ran_in`), so the budget is absolute. The 1.5 × opened floor keeps a large opening from making main restart every few turns: a restart rereads its opening uncached, so each one frees at least a third of the transcript. The hub's own session threshold keeps `share_of`, since that one is measured in the hub's window.

### 2.2 A compaction lands over a turn's cuts (C/session.rs)

`SessionMessage::cut_from(read, board)` is true when a row is `read` as `cut_board`, `clip_to`, or both in that order, left it. The board's length comes from `read.boards()`, and the cut is replayed on a copy of `read`:
- every field but `content` and `tokens` is equal;
- and either:
  - the content is `read`'s, or `read`'s with its board cut, exactly; or
  - it is a head of either under `CUT_NOTE`, and the note's count is that source's whole length (`clipped`), and scrubbing that source at rest would not change it.

`compaction_onto` accepts a folded row that is a `cut_from` of what it read, because the summary was made from the fuller text. An edit, a redaction, a person's truncation, or any change to another field still makes the compaction give way, exactly as today.

### 2.3 Timings (C/logging, B/runner.rs, B/closing.rs, B/hands.rs)

- `boss::TIMING = "workforce_hub::boss::timing"` and `workforce_hub::quick_reply` join `DEFAULT_FILTER` at info.
- `timed` logs under it:
  - `waited_ms`: the person's words recorded → turn begun;
  - `built_ms`: round build → begun;
  - `set_up_ms`: begun → run handed to the engine (`BossTurn::ran_from`);
  - `first_call_ms`: begun → the first model reply (`LlmCall`);
  - `first_words_ms` and `took_ms`.
- `compacted` logs each CLI transcript: `opened_tokens`, `context_tokens`, `window`, `restart_at`, `restarting`, `replayed_tokens`.
- `start_within_window` cuts superseded boards first and warns only when real rows were cut, with `replayed_tokens`.
- A compaction given up because the session moved on is a warning.

## 3. PR 2: the person hears at once

- **Typing at once.** `attempt` says `Typing` on the conversation's session before the run is set up. If the setup fails, it says `TurnEnd`, so Desk never shows a turn that will not come. A setup that failed because another turn holds the session (`session_turn_claim::held`) says nothing: that turn is live, possibly on another replica, and ends itself in Desk.
- **The quick reply watch starts with the turn, not after its setup.** `attempt` runs `quick_reply::watch` from the moment the turn is live and hands the running watch to `conduct_handing_over`, which drops it the moment the run ends, as before. `conduct` starts its watch from its `QuickTo`.
- **A quick reply covers the words nobody has answered.**
  - `QuickTo` gains `held: Held`: the person's words the turn took in, its own input or a follow-up, that it has told them nothing since.
  - Only words that reach the person answer them: a successful `crew.tell_person` or `crew.react` (`TELLS`), heard as the turn's `ToolEnd`. On Claude Code that event comes from the MCP gate with the registry name. What the turn streams between its calls is a working note and answers nothing.
  - `BossTurn::waiting_words(person, untaken, now)` gives them: the opening words together, and each follow-up's by its id.
    - Each run counts from when its first words were said (`Heard.at`, from the notice).
    - Opening words are taken at the turn's start. A follow-up's are taken once `untaken` no longer holds them, so words taken after the last tell still wait.
    - Words an earlier turn was given too (`gives > 0`: cut, failed or lost with its replica) wait only while no quick reply came after them, read once from the DM (`quick_reply::last_replied`), so a turn given them again never replies twice.
  - A delivered quick reply sets `first_words` and the last quick reply, never the tell: the watch's own `replied` keeps it from replying to the same words twice.
  - `QuickTo::at` holds none, so other agents keep today's behaviour.
  - `waiting` merges what is held with what is untaken, oldest first. Words with a client id count once, whichever way they wait (`same`), so they are never replied to twice.
  - `owed` and `after` are unchanged. `after` reads `spoken_in(None)` for the opening too, so spoken words wait 1.5 s and typed ones 3 s in main.
  - The watch runs on the replica running the turn, and everything it reads is that turn's or the store's, so two replicas never both reply.
- **Logged.** Every quick reply owed logs, at info under `workforce_hub::quick_reply`, its `session_id`, `words`, `waited_ms` (from the words to the outcome) and `outcome`, and no words. The outcome is one of:
  - `sent`;
  - `skipped: no context`;
  - `skipped: no route`;
  - `skipped: no answer`;
  - `skipped: the turn answered first`;
  - `skipped: undeliverable`.
- A light model that fails logs at warn, its error's secrets redacted.

## 4. PR 3: context survives every restart

- **The person's own words.** `owed_again`, which every fresh context is given (the runner's reseed, and `KeptTranscripts::afresh` when a CLI transcript starts afresh), gains `own_again`. It is a pure renderer of the person's own words that turns were given in the last day (`person_words`, given ones only: pending ones are the round's own).
  - They are listed oldest first, headed `OWN_AGAIN_HEAD`, which says they are what the person said before, not new asks, and that the work list says what is still open.
  - The newest are kept within `OWN_AGAIN = 12_000` characters, each within `OWN_AGAIN_EACH = 4_000`.
  - A notice's text is stored fenced already (`quoted_own`, and a thread's message as outside data). One within `OWN_AGAIN_EACH` is given as stored. A longer one goes through `notices::refenced`: what it fences is unfenced, its secrets redacted, cut to its end by characters (never inside a credential or a multibyte character), and fenced again whole, as outside data when any of it was. No fence is ever cut open.
  - A count says how many earlier ones are not repeated, and where they are read: the conversation's summary, and each ask on the work list (`crew.work`) by its handle.
  - On `afresh` the words of the turn whose input holds them already (`given_turn` = the conversation's latest turn) are left out, so they are not given twice. Its follow-ups are kept. The runner's reseed runs before the turn begins, so it leaves none out.
- **Promises.** On the runner's path they are already given again whole on a fresh context, through `regive` "promises", since the mark changed. `afresh`, the CLI's own fresh start mid-turn, now adds them too (`promised`) beside `owed_again`, so they are never lost to a restart.
- **The work list and the board.** The work list is in `owed_again`. The board is given whole on any fresh context (`regive` starts empty when the mark changed), and otherwise only when it changed.
- **The limit.** A resumed Claude Code transcript only grows, so a board given there cannot be replaced in place. What bounds it is main's restart at `FRONT_BUDGET` (PR 1). The hub's own copy cuts every superseded board (`cut_superseded_boards`).

## 5. Tests

PR 1:
- `restart_at` through `outgrown`, table-driven:
  - main restarts past 60K in a 1M and in a 200K window;
  - never below 1.5 × its opening, in 1M and in 200K;
  - a lower set percent is kept;
  - children unchanged.
- On the Claude Code path (B/tests/transcripts.rs): a real CLI turn's reading (opened 30K, read 64K, window 1M) makes main's transcript outgrown, and a channel's not.
- `compaction_onto`:
  - lands over a clipped, re-clipped, board-cut, and board-cut-then-clipped folded row, with the turn's appended row kept after it;
  - gives way to a redaction, a redaction past the head then clipped, a person's truncation, a forged cut note, another field changed, or a board row reworded or its rest shortened.
- The default filter keeps `boss::timing` and `quick_reply` at info, and nothing else of the boss.

PR 2:
- `BossTurn::waiting_words`:
  - the opening words wait together, as of when the first was said;
  - a streamed note and a failed tell leave them waiting; a tell answers them;
  - a spoken follow-up waits as untaken until taken, then on its own, by its id;
  - a reaction answers it;
  - words given again wait only while no quick reply came after them.
- On the Claude Code path (agent_turn/tests.rs): a boss turn's CLI that only streams leaves the words waiting, and one that calls `crew_tell_person` over its MCP answers them.
- `quick_reply`:
  - words a turn holds unanswered get a quick reply after their wait, once;
  - words both held and untaken wait once;
  - a reply the turn overtook is skipped.

PR 3:
- `runner::tests::a_context_started_over_is_given_the_person_s_own_words_again`:
  - oldest first;
  - pending words left out;
  - beside the work list;
  - the budget and the earlier count, with where they are read;
  - a long one cut to its end and fenced whole;
  - the words of the turn a fresh transcript carries are left out.
- `boss::tests::transcripts::a_fresh_transcript_is_given_the_person_s_earlier_asks_in_their_own_words`, on the Claude Code path. A transcript the CLI cannot resume starts afresh, and its first call's input holds the person's earlier ask verbatim and the work list.
