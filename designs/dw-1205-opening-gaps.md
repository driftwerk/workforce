# Main's opening: what PR 4 left (DW-1205, PR 5)

Follows `designs/dw-1205-opening-diet.md` (hub #853) and closes the gaps listed under its "Not in this PR".

## Rich output on demand

- **Where it is read.** The whole Rich output section is read from the tool a boss really has. It is given for the conversation the call is made in: the features the agent has on (`[rich]`), intersected with what the client renders, and on a spoken turn only what works heard.
  - A conversation boss, main among them, has its 18 boss tools. It reads the section with `crew.read` and `rich_output: true`.
  - A classic boss, such as a Desk group's, reads it with the new crew read tool `crew.rich_output`.
- **One source.** The prompt and the read both get their features from `turn_loop::rich_taught`, so they cannot drift.
- **What a boss conversation's prompt carries.** When its turn is offered either tool, it carries a short `## Rich output` block instead of the whole section:
  - the fences it may write;
  - how to call the tool it has;
  - the rule for writing numbers in prose.
- **Everyone else is unchanged.** Every other conversation, and a boss offered neither tool, is still taught the section whole.
- **Why no existing loader.** The know-how and skills loaders hold other things, so neither could carry this.
- **Tests.** Both reads are tested from the boss's own tools and through the MCP route a Claude Code boss calls them by, each in the conversation's own session. A prompt test covers main and a group boss.

## Per-turn parts held in a boss conversation

These holds apply to a boss conversation's rounds, main's among them: the session carries the boss mark or claims a Desk boss. Each part is held only when the tool that reads the rest is on the agent's surface. When that tool is missing, the part stays whole.

| Part | Held to | Where the rest is read |
|---|---|---|
| Recalled memories | each one's first 500 characters (still at most 8) | `memory` with action `recall` |
| Daily notes | each day's newest 2,000 characters, from a whole line | `notes` with action `read_daily` and the date |
| Desk work digest | its first lines within 4,000 characters, never ending inside a fence | `desk_work.overview` |

These parts are already bounded, so they are not held again here:
- **Already bounded where they are built:**
  - lessons, by the inject limit;
  - self-learned knowledge, by `recall_top_k`;
  - deep expertise, by its node and body budgets;
  - other sessions, by 10 sessions with 3 tasks each;
  - the crew block, by 12,000 characters.
- **Fixed in size:** the runtime and voice blocks.

The person's words and Desk's promises are never in a held part.

## Main's catch-up pointer

The catch-up of main keeps 12K characters and says that `crew.read` with the boss's own agent_id reads the rest. That read gives the newest 20 messages unless asked for more. Twenty short messages can fall inside what the catch-up already holds, so the pointer now says to ask for up to 100. A test shows the boss is allowed this read of its own Desk DM, and that it returns the oldest message the catch-up left out, on both engine paths.

## Main's catch-up gives the person's words once

On a fresh main, the person's words of the last day are given whole in their own block, and its catch-up used to give them a second time. Both blocks hold the same messages:
- **The person's own block** is built from their notices. Each notice is keyed by its words' id: `dm:<id>` for a Desk DM.
- **The catch-up** is built from the DM's rows, and each row's id is `row_id(conversation, <id>)` (`boss::person::row`).
- The DM session's id is the conversation's id.

`owed_again` now returns the rows of the words it gives whole. The turn carries them, and the catch-up leaves those rows out, matching by id only and never by text. In their place it says the words are given below, whole.

How the catch-up handles its budget:
- The left-out rows still count against its 12K, so it covers the same stretch of conversation as before, only without the copies.
- It never keeps less than what else was said since the oldest of them, so Desk's own replies always stay.
- A resumed transcript, or any conversation that is not given those words, is unchanged.

## Setup step by step

- **Marks.** A boss turn notes each step its setup reaches: `live`, `admitted`, `claimed`, `context`, `tools`, `system`, each named context part, `prompt`, `chain` and `compacted`. On the Claude Code engine it also notes `engine_auth`, `engine_tools` and `engine_started`.
- **Where they are logged.** "a boss turn ended" carries them as two fields:
  - `set_up_steps`: each step up to the run being set up, timed from the turn's start;
  - `first_call_steps`: each step after that, until the model's first call.
- **What is logged.** Step names and milliseconds only.

## Under 30K tokens

`a_fresh_opening_of_main_stays_under_30k_tokens_beside_its_tool_names` builds a fresh opening of main from fixtures, with every source full. It covers:
- the real system prompt and turn context of a boss conversation;
- 30 long preferences;
- the held parts at their holds;
- the crew block at its cap;
- the boss's channel prompt;
- the owed blocks;
- the board;
- a catch-up of a compacted conversation;
- a round of notices.

It asserts the total is under 30,000 tokens with the DM's rows as they are on a real main, the same messages as the person's own block, and that the person's newest words appear once. With none of the rows alike (the worst case, every part full and nothing shared), it measured 31,719 tokens before this change; the test holds that case under 32,500. The tool names are left out of that total, because Claude Code defers them. It also checks that these survive:
- the person's newest words;
- the promises;
- every pointer to where the rest is read.

## Not done

- **Tool names.** Serving bosses fewer tools is still a change of its own.
