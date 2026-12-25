# Main's opening: what PR 4 left (DW-1205, PR 5)

Follows `designs/dw-1205-opening-diet.md` (hub #853) and closes the gaps listed under its "Not in this PR".

## Rich output on demand

- **New tool.** `crew.rich_output` is a crew read tool. It returns the whole Rich output section for the conversation it is called in: the features the agent has on (`[rich]`), intersected with what the client renders, and on a spoken turn only what works heard.
- **One source.** The prompt and the tool both get their features from `turn_loop::rich_taught`, so they cannot drift.
- **What a boss conversation's prompt carries.** When its turn is offered the tool, it carries a short `## Rich output` block instead of the whole section:
  - the fences it may write;
  - that the tool gives their syntax;
  - the rule for writing numbers in prose.
- **Everyone else is unchanged.** Every other conversation, and a boss not offered the tool, is still taught the section whole.
- **Why no existing loader.** The know-how and skills loaders hold other things, so neither could carry this.
- **Tests.** The tool is tested both from the boss's own tools and through the MCP route a Claude Code boss calls it by, each in the conversation's own session.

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

The fence check that held the preferences block to 20 never matched during setup. Neither did the one that logged the context sizes. Both now go by the session instead.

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

It asserts the total is under 30,000 tokens. The tool names are left out of that total, because Claude Code defers them. It also checks that these survive:
- the person's newest words;
- the promises;
- every pointer to where the rest is read.

## Not done

- **Tool names.** Serving bosses fewer tools is still a change of its own.
