# Main's opening: what PR 4 left (DW-1205, PR 5)

Follows `designs/dw-1205-opening-diet.md` (hub #853) and closes the gaps listed under its "Not in this PR".

## Rich output on demand

- **Where it is read.** The whole Rich output section is read from the tool a boss really has. It is given for the conversation the call is made in: the features the agent has on (`[rich]`), intersected with what the client renders, and on a spoken turn only what works heard.
  - A conversation boss, main among them, has its 18 boss tools. It reads the section with `crew.read` and `rich_output: true`.
  - A boss on the classic crew tools reads it with the new crew read tool `crew.rich_output`.
  - A Desk group's conversation boss, whose `crew.read` reaches a Desk elsewhere, has `rich_output: true` answered on the hub, for the conversation the call is made in.
  - A Desk group's classic boss is offered neither on its turn's surface, so it is still taught the section whole.
- **One source.** The prompt and the read both get their features from `turn_loop::rich_taught`, so they cannot drift.
- **What a boss conversation's prompt carries.** When its turn is offered either tool, it carries a short `## Rich output` block instead of the whole section:
  - the fences it may write, each with when it is used (a table for any tabular result of 3 or more rows, a form for input needed before acting, and so on);
  - how to call the tool it has;
  - the rule for writing numbers in prose.
- **Everyone else is unchanged.** Every other conversation, and a boss offered neither tool, is still taught the section whole.
- **Why no existing loader.** The know-how and skills loaders hold other things, so neither could carry this.
- **Tests.** Both reads are tested from the boss's own tools and through the MCP route a Claude Code boss calls them by, each in the conversation's own session. A prompt test covers main with each read, and a Desk group's boss on its real turn surface.

## Per-turn parts held in a boss conversation

These holds apply to a boss conversation's rounds, main's among them: the session carries the boss mark or claims a Desk boss. Each part is held only when the tool that reads the rest is on the agent's surface. When that tool is missing, the part stays whole.

| Part | Held to | Where the rest is read |
|---|---|---|
| Recalled memories | each one's first 500 characters (still at most 8) | `memory` with action `recall` |
| Daily notes | each day's newest 2,000 characters, from a whole line | `notes` with action `read_daily` and the date |

These parts are already bounded, so they are not held again here:
- **Already bounded where they are built:**
  - lessons, by the inject limit;
  - self-learned knowledge, by `recall_top_k`;
  - deep expertise, by its node and body budgets;
  - other sessions, by 10 sessions with 3 tasks each;
  - the crew block, by 12,000 characters;
  - the Desk work digest, by 6,000 characters. It is fenced as the person's Desk's data, and a cut of the fenced block would leave its fence open.
- **Fixed in size:** the runtime and voice blocks.

The person's words and Desk's promises are never in a held part.

## Main's catch-up pointer

The catch-up of main keeps 12K characters and says that `crew.read` with the boss's own agent_id reads the rest. That read gives the newest 20 messages unless asked for more. Twenty short messages can fall inside what the catch-up already holds, so the pointer now says to ask for up to 100. A test shows the boss is allowed this read of its own Desk DM, and that it returns the oldest message the catch-up left out, on both engine paths.

## Setup step by step

- **Marks.** A boss turn notes each step its setup reaches: `live`, `admitted`, `claimed`, `context`, `tools`, `system`, each named context part, `prompt`, `chain` and `compacted`. On the Claude Code engine it also notes `engine_auth`, `engine_tools` and `engine_started`.
- **Where they are logged.** "a boss turn ended" carries them as two fields:
  - `set_up_steps`: each step up to the run being set up, timed from the turn's start;
  - `first_call_steps`: each step after that, until the model's first call.
- **What is logged.** Step names and milliseconds only.

## How big a fresh opening of main is

`a_fresh_opening_of_main_is_held_beside_its_tool_names` builds a fresh opening of main from fixtures, with every source full. It covers:
- the real system prompt and turn context of a boss conversation;
- 30 long preferences;
- the held parts at their holds, and the Desk work digest at its cap;
- the crew block at its cap;
- the boss's channel prompt;
- the owed blocks;
- the board;
- a catch-up of a compacted conversation whose rows are as a real main's: the person's DM rows shown only, the rounds that gave them, and Desk's replies;
- a round of notices.

Lessons, training, self-learned knowledge, deep expertise and other sessions are bounded where they are built, and are empty in it. The tool names are left out of the total, because Claude Code defers them.

It is measured on two days of the person's words:
- **an everyday day:** 40 messages of a few lines, one long spec among the newest. About 33,300 tokens, held under 33,500.
- **the worst case:** 40 messages, each past the 4,000 characters their block gives whole, so nothing is left out of the catch-up. About 32,400 tokens, held under 33,000.

Both are over the 30,000 aimed at. Giving the person's words once frees room in the catch-up, but older lines fill it, so the size stays the same. The everyday day comes out bigger only because its words fill the person's own block, where the long ones leave room unused.

It also checks that these survive:
- the person's newest words;
- Desk's newest reply;
- the promises;
- every pointer to where the rest is read.

## The person's words given once

A fresh main is given the person's words of the last day in their own block. Its catch-up replays the rounds that gave them. Their DM rows are shown only and never replayed, but the rounds carry the same words.

- **Where the words sit.** A round's input is laid out with where each of the person's words in it sits (`inbox::laid_out`). The turn's row keeps that beside its mark as holding their words: for each, the key of the notice that gave them, how long they are, how many bytes of the row follow them, and their hash (`Session::words_at`). Follow-ups are marked the same way.
  - The place is counted back from the row's end. Cutting a superseded board, which sits before the notices, leaves it right.
  - The hash means a row that changed since is never cut where the words no longer are. Such a row stays whole.
- **What is given whole.** The owed block (`owed_again`) says which of the person's words it gives whole, by notice key, with the time it shows each under. Words over 4,000 characters are cut to their end there, and words past its 12,000-character total are left out, so neither is given whole. The runner keeps this list on the turn. A transcript that lost its place gets it with its `afresh` block.
- **The catch-up.** In a row of the catch-up, each of the person's words that the turn gives whole again stands as `[their words: given whole again with what the person said to you in the last day, under Thu 14:02]`. Everything else in the row stays: the entry's head, its ask handle, the other notices, and Desk's replies and tool rows. It matches by notice key only, never by text.
  - Words no longer than that line stay as they are: standing for them would cost more than they do.
  - A turn given no owed block leaves out nothing.
  - Rows kept before this change carry no places, so they stay whole.
- **The budget.** The 12K budget counts only what the catch-up carries, so what the left-out words free goes to older lines: more of Desk's replies.

## Not done

- **The size.** The opening is still over 30,000 tokens. What is left:
  - the catch-up's 12K budget, now that its rounds carry no repeated words: less of it is about 1,000 tokens for each 4K;
  - the tool names, which Claude Code defers.
- **The person's words from elsewhere.** What the person did in another place (`person_elsewhere`) is in their own block, but a round's entry of it is not placed, so the catch-up still gives it in full there too. Nothing is lost; it is given twice.
- **An earlier opening's own block.** When a CLI compacts its transcript, the next round is owed the blocks again. If a later transcript then starts from the same summary, the catch-up replays that round's copy of the person's words. Cutting a board that sits after the copy moves its place, so that copy is still given whole.
