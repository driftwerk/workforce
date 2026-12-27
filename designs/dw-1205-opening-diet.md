# Main's opening is cut (DW-1205, PR 4)

Follows `designs/dw-1205-main-stays-free.md` (hub #850), whose PR 2 table it carries out.

## What the first call holds, from the code

These are the Claude Code boss path's parts, with each one's bound before this change.

| Part | Where it is built | Bound before |
|---|---|---|
| System prompt: identity, skills, rich output, preferences | `turn_loop` → `--system-prompt-file` | none in total; 54–65K characters on .302 (Preferences 16K, Rich output 11K) |
| Tool names (deferred behind ToolSearch) | Claude Code | about 7K tokens for 644 tools |
| Per-turn context: relationship, temporal, daily notes, sign-ins, Desk work, lessons, training, self-learned, deep expertise, recalled memories, other sessions, runtime, crew block, voice | `turn_loop` (the first task block) | daily notes 8K + 4K characters, crew block 12K, recalled memories 8 entries of any length, the rest unbounded |
| Catch-up: the latest compaction summary, then history | `agent_turn::conversation::catch_up` | summary whole, history 24K characters |
| Owed whole on a fresh context: work list, watches, the person's words of the last day | `runner::owed_again` | 32K, unbounded, 12K |
| Board, promises | `runner::turn` | 6K; at most 20 promises, titles at most 120 characters |
| Round | `inbox::laid_out` | 48K |

## The cuts

Kingsley's rule holds throughout. The person's words of the last day (12K), the open promises and the compaction summary are kept whole. Every cut keeps the most relevant and says where the rest is read, with a tool the boss has.

| Part | After |
|---|---|
| Work list | 6K characters. Items are kept by urgency: first the person's asks, promises to them and what waits on them, then what is being done, then the rest, each rank in list order. What is kept is shown as a tree in list order; an item kept without its parent stands as a root of its own, so it never reads as another's. Then "N more open items not shown: crew.work list reads them." |
| Watches | 2K characters, the newest first, then "N more open: crew.watch with action list lists them all." |
| Promises | kept whole: at most 20 lines of about 260 characters. |
| Catch-up history of a fresh transcript of a boss conversation in its Desk DM | 12K bytes, the newest first, then a line saying crew.read with its own agent_id reads its Desk DM further back. A resumed transcript, which is not given its work list again, and conversations elsewhere keep 24K. |
| Preferences in a boss conversation's prompt | the newest 20, then a line saying `remember_preference` with action `list` reads them all. Other conversations show all those injected, up to 30. |

A boss conversation is told by its session's mark (`BOSS_KEY`), read in the prompt's assembly itself, so it holds on the hub turn loop and the claude-code CLI round alike: the streamed path assembles the prompt before the turn's memory fence is in scope.

The boss's own blocks and the catch-up now stay within 12K tokens even when every source is full (`a_fresh_opening_s_own_blocks_stay_small_however_full_their_sources`).

## Named sizes

Every boss turn logs "a boss turn's context" under `boss::timing`. It gives the bytes the whole per-turn context took, and the bytes each named part took: `relationship`, `notes`, `desk_work`, `lessons`, `training`, `self_learned`, `deep_expertise`, `memories`, `other_sessions`, `runtime`, `crew` and `voice`. Sizes only, never text.

## Not in this PR

- **Rich output (11K characters)** stays whole. A boss has no tool that reads a format's guide on demand, so cutting it would cost Desk its tables, forms and charts. A guide-reading tool is a PR of its own.
- **The per-turn context's unbounded parts.** The named sizes say which part to bound first.
- **Tool names.** Claude Code lists every MCP tool's name. Serving bosses fewer tools is a change of its own.
