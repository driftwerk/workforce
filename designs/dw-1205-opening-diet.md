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
| Board, promises | `runner::turn` | 6K, unbounded |
| Round | `inbox::round` | 48K |

## The cuts

Kingsley's rule holds throughout. The person's words of the last day (12K) are kept, and so is the compaction summary. Every cut says where the rest is read.

| Part | After |
|---|---|
| Work list | 6K characters. What presses comes first: the person's asks, promises, what is being done and what waits on the person. Then come the rest, shown in list order, then "N more open items not shown: crew.work list reads them." |
| Watches | 2K characters, then "N more open: crew.watches lists them all." |
| Promises | 2K characters, then "N more open: notify's promises gives them all." The hub still tells each promise, whether it is shown or not. |
| Catch-up history in a boss conversation | 12K characters, the newest first. Other conversations keep 24K. |
| Preferences in a boss conversation's prompt | the first 20, then a line saying `remember_preference` with action `list` reads them all |

The boss's own blocks and the catch-up now stay within 12K tokens even when every source is full (`a_fresh_opening_s_own_blocks_stay_small_however_full_their_sources`).

## Named sizes

Every boss turn logs "a boss turn's context" under `boss::timing`. It gives the characters each named part of the per-turn context took: `notes`, `desk_work`, `lessons`, `training`, `self_learned`, `deep_expertise`, `memories`, `other_sessions`, `runtime`, `crew` and `voice`. Sizes only, never text.

## Not in this PR

- **Rich output (11K characters)** stays whole. A boss has no tool that reads a format's guide on demand, so cutting it would cost Desk its tables, forms and charts. A guide-reading tool is a PR of its own.
- **The per-turn context's unbounded parts.** The named sizes say which part to bound first.
- **Tool names.** Claude Code lists every MCP tool's name. Serving bosses fewer tools is a change of its own.
