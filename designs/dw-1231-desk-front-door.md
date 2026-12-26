# Desk's front door works: it answers at once while all the work runs, one Needs you you can answer, live alerts that open the right thing (DW-1231)

Follows "Desk answers at once, and still knows everything" (DW-1205, designs/dw-1205-desk-answers-at-once.md) and "Desk stays on the ball" (DW-1180, designs/dw-1163b-desk-stays-on-the-ball.md). Builds on the boss overhaul (../designs/boss-is-a-claude-code-session.md), Needs you (designs/dw-972-needs-you.md) and work channels (../designs/work-channels.md).

## In plain words

**How Kingsley works.** He drops many messages at once into Desk's chat, about all his work: anelace, hoplon, mantis, patchwork, vellev and more. He wants what Claude Code gives him: "I can throw tons of stuff at you and it just handles it, you always respond pretty fast and you keep all the work going." Desk is set to Prefer sessions, but it should also do work itself: "receiving tons of requests from me and doing some things himself without blocking anything and answering fast, while handing other things off to sessions."

**Why it fails today.**
1. **Desk does everything in one line.** Its instructions say to act on every notice "now, yourself, to the end of the work". It has no way to start something in the background and stay free.
   - The Claude Code it runs on has its own background agents and tasks switched off.
   - The hub's helper tool can't report back to Desk's conversation.
   - Under Prefer sessions, capable helpers are refused anyway.
   - So one request's lookups hold up every other message. It answers your new words only between its own steps. The fast reply was a small model guessing at the answer.
2. **Needs you disappears on the Mac when its list is empty.** The Mac and the phone also read different lists: the phone adds the sessions' approvals and questions, the Mac doesn't. On the phone, each answer is two or three taps.
3. **A work channel shows only what its own conversation wrote.** The cards about its sessions' turns are never drawn, and nothing says what the work is or where it stands.
4. **Popups.**
   - Desk replays up to a day of them whenever it reconnects or wakes.
   - The hub lets reminders from quiet hours fall due together.
   - The Mac's own banners can't be clicked through to anything.
   - "Open" on a settled item shows a different item or an empty page.
5. **Notifications, Unread and Needs you** are three lists with three counts, and one approval can be in all three.

**After this change.**
- **Desk works like Claude Code.**
  - It answers your quick questions itself at once, from a board that is always current.
  - When something needs real work, it starts a **helper** and says so in a line: "On it: checking the vellev PRs." A helper is Desk itself, with Desk's tools, memory and context, working on that one request beside everything else.
  - Helpers run in parallel. Each answers under the message it is for, and Desk stays free for your next message.
  - Code changes still go to sessions, as Prefer sessions says.
  - Nothing you said is dropped, and no request holds up another.
- **One Needs you, on the Mac and the phone.**
  - It is always in the sidebar.
  - Each item says what is needed and why, in plain words.
  - Yes/no and choices are one click, right there. Open goes to the exact thing.
  - An item goes when it's settled, and stale ones drop off by themselves.
  - It replaces Notifications and the Unread page. Unread stays only as the dot on a conversation.
- **Alerts are live.**
  - A popup comes only for something that still needs you, at the moment it happens.
  - Several at once become one popup: "3 things need you".
  - Nothing old pops up after the Mac wakes.
  - A popup opens its exact target. If that's gone, the item goes too.
- **Work channels explain themselves.**
  - Each opens with what the work is, where it stands, its sessions and the latest cards about them.
  - The Work column and the Work list become one list.

## Brief

Design brief, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases. / Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns. / Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective / Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests. / Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

**Rules for every PR.**
- Code:
  - no TODOs and no partial implementations;
  - no comment that isn't absolutely needed;
  - no duplicated code.
- Write pure functions, with IO at the edges, in the code's own patterns: Rust in the hub, React/TypeScript in Desk.
- Nothing is held in process memory that two hub replicas would disagree on.
- Migrations are additive only.
- Every behaviour has a test (§9):
  - hub tests run on the Claude Code boss path, through the hub's test rig and its scripted `claude`;
  - Desk tests render the real components.
- No cargo or Docker on the Mac. Builds and tests run on CI.
- Changes to crates/hub/src/quick_reply.rs build on "a quick reply only acknowledges" (DW-1230, branch `dw-1230-quick-reply-never-denies`) once it has merged, never beside it.

Kingsley's constraints:
- "without making Desk stupid and losing context" (DW-1205);
- every message is answered within seconds;
- nothing is dropped, ignored or blocked.

Paths:
- B = `crates/hub/src/boss`
- H = `crates/hub/src`
- D = `crates/desk/src`
- A = the Desk app (`workforce-desk`)
- M = A's phone app (`workforce-desk/mobile`)

---

## 1. Audit: why each failure happens

Revisions checked:
- **.293:** Desk `3e6cd2bf`, which pins hub `5b75feb8` (the DW-1180 front).
- **main:** Desk `origin/main`, which pins hub `4c507aca`, so it carries the DW-1205 work.
- **Floor retirement:** Desk PR #626 (`origin/retire-floor`), and hub #819, merged.

The live evidence is metadata only, from `~/Library/Application Support/Desk/logs/hub.log`: timestamps, event names, ids and counts.

### 1.1 Slow, always "thinking", ignores him

| Cause | Evidence | Still on main? |
|---|---|---|
| Desk's instructions make every turn do all the work itself. "Then act on each notice now, yourself, to the end of the work" (rule 1). "Before you tell the person something is done, check it with your tools" (rule 4). Nothing says to hand long work off and end the turn. | B/prompt.rs `LOOP` | yes |
| Main runs one turn at a time, and everything is in it: his words, escalations, roundups and its own checks. Children (channels, Watch, threads) run beside it in up to 3 slots, but main never hands its own work to them. | B/runner.rs `claimed`: `slots = 0` for main, `CHANNELS_PARALLEL` for children | yes |
| The Claude Code round has no background mechanism. It runs with `--tools ToolSearch` alone, so the CLI's Agent tool, `run_in_background` and its task notifications don't exist. Every tool is a hub MCP call that holds the turn until it returns. The process is also ended when its turn ends: once the stdin keeper says the run is over and its grace has passed, the hub kills the whole process group. So CLI-side background work could not outlive the turn. | H/agent_turn/round.rs `config` (`Contained { tools: [TOOL_SEARCH] }`); H/claude_code.rs `--tools`; H/claude_code.rs `await_exit` → `kill_and_reap(Ended::AfterResult)` (~2603–2630); log: "claude's run is over but it did not exit — killing its process group" ×10 | yes |
| The hub's `subagent` tool can't report back to a boss. Its result is injected only into a runner still live in the same process (`active_runners`). A boss turn is not one of them, and once the turn ends there is nowhere to deliver it. `NoticeKind` has no kind for a helper's result. | H/serve/compose.rs `JobSessionInjector`; B/store.rs `NoticeKind` | yes |
| Prefer sessions refuses capable helpers. It lets commands run, but `Doing::Helper` is refused for every style but Do it myself, so only the read-only cheap "worker" profile is allowed. | H/sessions_only.rs `refusal_for` (`PreferSessions => doing != Doing::Command`) | yes |
| New words mid-turn are **not** dropped and don't cut the turn. They join it as a follow-up at its next step (stdin, proven by the H2 spike). A long call, though, holds them until it returns. | B/runner.rs `follow_up`; B/liveness.rs header (DW-1098); ../designs/boss-h2-stdin-spike.md | yes, by design |
| The early reply was a light model guessing at the answer from the last 16K characters. At 15 s by default and 3 s in main, it answered rather than acknowledged, which is why he found it "utterly useless". | H/quick_reply.rs `SYSTEM` | fixed on the DW-1230 branch, not merged |
| On .293, three signals are missing: "typing" said only after the turn's setup; no quick reply at all when Desk was idle; no turn timings in the log. | hub 5b75feb8 has neither DW-1205 PR 1 nor PR 2; hub.log has no `boss::timing` or `quick_reply` lines | fixed on main, not installed |
| One reply can answer for several requests. `crew.tell_person done: true` closes every ask given in that turn. The quick-reply watch counts any tell as answering every held word. So answering A can close B, or silence B's acknowledgement. | B/prompt.rs rule 2; H/quick_reply.rs `waiting_words` | yes |
| A turn that hears nothing for 3 minutes, with no tool running, is cut as stalled. Main was cut so twice on 25 Dec (01:32, 08:12). | B/liveness.rs `STALL`; B/hands.rs `watch` | yes, a safety net, and rare |
| The 13 "went silent and was cut" lines of 23–24 Dec were from the older rule that cut a turn for the person's waiting words. That rule was removed by "typing to a working agent never stops it" (DW-1098, `c4a0dfaed`), which .293 carries. They aren't today's behaviour. | `git merge-base --is-ancestor c4a0dfaed 5b75feb8`; main's B/hands.rs has no such line | no |

**About the tool counts in the ticket.** Between 09:20 and 09:46 on 25 Dec, Desk made 264 `crew.*` calls, 70 `exec.*` and 54 `github.*`. The policy log lines have no session id, so these counts cover main **together with** its channels, Watch and threads, not main alone. Over the whole log, `crew.work` (5,334), `crew.read` (2,791), `crew.channel` (2,040) and `crew.send` (1,729) far outnumber lookups. So keeping turns short is not only about moving lookups away: main's own bookkeeping must leave its turn too (§2.5).

### 1.2 Needs you is missing on the Mac

| Cause | Evidence |
|---|---|
| The section is mounted at the top of the sidebar, but it renders nothing when no item is open or snoozed. Three cases look the same to him: an empty list, a hub without `desk.needs_you`, and a failed read, which only goes to `console.warn`. | A src/needs/NeedsSection.tsx:91; src/needs/store.ts:40–53 (all three revisions) |
| The Mac reads only `GET /api/desk/needs-you`. The phone merges that list with the sessions' approvals and questions from `/api/desk/floor`. So the phone shows items the Mac never lists. | M src/waiting.ts:14–36 (`waitingOn`, `sameThing`) |
| On the phone, a card is a button that opens a detail page. | M src/screens/Needs.tsx:76 |
| On the detail page, Allow is disabled until scrolled to the end. | M src/screens/Need.tsx:162 (.293), :149 (main) |
| A question's options are plain `<li>` and can't be tapped. | M Need.tsx:94 (.293), :81 (main) |
| A list item is a radio button, then Answer. | M src/ItemAnswers.tsx:48, :71 (main) |
| Items with a session, approval, plan, talk or draft say "Answer this in Desk". | M ItemAnswers.tsx:37–42 |
| The hub lets phones answer. The limits above are only the phone's UI. | H/desk_phones/routes.rs:82 (`always POST /api/desk/needs-you/{id}/{act}`) |
| A terminal question's options can't be answered anywhere but the terminal. The hub's decide takes Allow, Deny, Allow for session or Cancel, and no option. | H/desk_floor.rs:1003 `Choice`; A src/ui/OptionChips.tsx:2 |
| The Floor retirement leaves `src/needs/` alone, so the section still vanishes when empty. It removes the Dashboard row and its count of session needs, which were his only global count of them. | `origin/retire-floor` |

### 1.3 Work channels are empty and unexplained

| Cause | Evidence |
|---|---|
| A channel's body is only what its child conversation wrote into its thread, plus the hub's pointer lines. Its brief goes to the child's inbox, not the thread. | A src/rooms/ChannelPane.tsx:202 (`DmThreadBody`); B/channels.rs `begun` |
| The per-turn session cards (digests) are rendered into the child's round and kept as a notice row, but Desk has no card view for them. Routine notes fold into "N working notes" under the default "important". | B/digest.rs; A src/chat/DmThread.tsx:419, src/crew/cadence.ts:199 |
| The header shows a title, a state chip, and facts only when it has them. Nothing says what the work is or where it stands. `WorkChannel` has no detail field. | A ChannelPane.tsx:53, :167; src/chat/channels.ts:27 |
| The row line falls back to "N sessions at work" or "nothing running". | A src/rooms/workList.ts:107–125 |
| The Work column (channels) and the Work list (every work item) are two unlinked lists of the same work. After the Floor retirement, both show above main. | A src/rooms/WorkChannels.tsx, src/floor/BossWork.tsx:191; retire-floor Rooms.tsx:649 |
| Watch, the child for sessions outside every channel, has no item. It shows only as a thread on a row of main. | B/channels.rs `WATCH_TITLE`; A workList.ts:36–38 |

### 1.4 Popups: bursts, stale, empty pages

| Cause | Evidence |
|---|---|
| Desk has two separate popup systems: macOS banners (`notify.ts`) and Desk's own alarm windows (`src/alarms`). | A src/shell/notify.ts:44–46; src/alarms/Alarms.tsx |
| macOS banners carry only a title and body, and nothing handles a click. A click just brings Desk forward on whatever page was open. They skip the ledger. | A notify.ts; no `onAction` or deep link anywhere in `src` or `src-tauri` |
| A Desk that reconnects or wakes drains every changed conversation. Any notification up to 24 hours old pops up again, silently once past 30 minutes. | A src/hubs/follow.ts:70–77, :261 (`catchUp`); src/alarms/store.ts:46 `MISSED_MS`, :181 |
| `restoreAlarms` raises kept popups again with no age check. | A store.ts:139 |
| Dedupe is in memory only, so a restart forgets it. Nothing is coalesced. | A src/unread/notices.ts:46 `sent`; store.ts:61 `rung` |
| On the hub, items that come due in quiet hours are all moved to the end of quiet hours. A look then sends up to 20 at once. | D/needs_you/nudge.rs:118–122; H/desk_crew/needs_nudge.rs:23 `NUDGES_AT_ONCE` |
| Roundups that are late are posted 20 a sweep. | B/roundup.rs `PER_SWEEP` |
| A popup's open state is checked only by `settleNotices`, which drops rows the hub no longer calls unseen. If that read fails, they all ring. | A store.ts:209–224 |
| "Open" on a Needs you item whose item has settled or isn't listed falls back to `picked ?? first`: another item, or "Nothing needs you". | A src/needs/NeedsView.tsx:259–265 |
| An item with no anchor yet shows only "Its chat with Desk opens once…". | A NeedsView.tsx:241 |
| "Open" on a session looks it up by its raw id. Other machines' sessions are keyed `machine/id`, so they fall back to the DM. | A src/alarms/open.ts:29–31; src/hub/machines.ts:224 |
| "Open" never opens a channel or a thread. | A open.ts:53 |
| An agent missing from the roster shows an empty Rooms page. | A src/rooms/Rooms.tsx:418–426 |
| **Not measurable today.** No log line records a popup being emitted, its item's age or its target. So the bursts are proven from code, not counted. §8 adds that logging. | grep of hub.log, hub.log.1, desk.log, desk.log.1 |

### 1.5 Notifications, Unread and Needs you

| | What it is in code | Its count | How it clears |
|---|---|---|---|
| **Unread** | The sessions' approvals and questions, unread DMs and stuck drafts | A src/unread/badges.ts:153 | Reading. Needs clear only by settling, or by a Mac-local "seen" (`needsSeen.ts`) the phone never hears of |
| **Needs you** | The hub's list (D/needs_you.rs `NeedsItem`) | Its open items | Answer, snooze, dismiss or done |
| **Notifications** | The hub's notice ledger (H/notices) | `unseen` (A src/notices/sync.ts:42) | Seen, opened, dismissed, Mark all seen |

- One approval can be in Unread (as a session need), on the Dashboard badge, in Needs you (synced in as a list item) and in Notifications (its popup is a `needs_you` notice).
- Each count leaves out what another one includes.

---

## 2. Part one: Desk works like Claude Code

### 2.1 The decision: Desk's helpers are its own child conversations, not CLI background tasks

**What he asked to mirror.** A Claude Code main session works like this:
1. New messages join the running turn at its next tool step.
2. The turn does quick things itself.
3. Anything long goes to a background agent or task, and the turn ends.
4. The background work notifies main when it is done, and main relays it in a short turn.
5. Main's context stays lean, because long work's transcripts live elsewhere.

Desk's boss already has (1), through stdin follow-ups. This design adds (2) to (5).

**Using the CLI's own Agent tool and `run_in_background` is rejected.** That is the obvious way to mirror it, but it fails on four counts:
- A boss turn is one `claude -p --resume` process, and the hub ends it when the turn ends. Background agents and tasks inside it would die with it, or would pin the turn open and so block the conversation, which is the very failure here.
- A background task inside one process lives on one replica. A restart or failover loses it silently. That breaks the two-replica rule.
- CLI subagents and background Bash would sidestep the hub's gate: policy, audit, the work-style refusals, Sentinel and the person's directives. Desk's own built-in Bash is off for exactly that reason.
- Codex and runner-model bosses have no such tools, and the boss runtime is one runtime for every engine.

**The hub's `subagent` jobs are rejected as the vehicle**, but their shape is kept. Their results reach only a live in-process runner, and they have no inbox, no follow-ups and no Desk view. Making them durable and routable would rebuild what boss child conversations already are.

**Chosen: a helper is a child conversation of main for one of the person's asks.** Everything it needs exists already:
- a durable inbox in Postgres;
- a fleet claim per child, so any replica runs it and only one at a time;
- follow-ups into its running turn;
- compaction and digests;
- Desk's thread view on a row of main's DM;
- `tell_main` to report back.

It is Desk itself:
- the same agent, model, tools, vault and memory;
- the same system prompt and the same work style;
- briefed with main's recent conversation, the board, the person's own words and Desk's open promises.

Its tool calls are the same MCP calls main makes, so everything the hub enforces still applies. This mirrors the CLI's background agents (start returns at once, completion is a notification, `SendMessage` to steer one) through the hub's own durable mechanisms. That is the only way it can outlive a turn, a restart and a replica.

### 2.2 What a helper is

- **Identity.** A helper is a `Child` whose `item` is a work item of kind `ask`. The person's every message is already an ask on main's work list, by its handle (B/work.rs). So a helper needs no new table and no column.
  - It is the thread child on its anchor, found or made by `child_on`. Its id is the thread session's, as every child's is.
  - The existing unique index `conversations_child_item (parent, item)` makes one helper per ask across replicas.
  - When a thread already exists on that row (the person or Desk talked there), `start` adopts it. `BossStore::set_child_item(child, ask)` runs `UPDATE … SET item = $2 WHERE id = $1 AND item IS NULL`, so the thread's history is the helper's and nothing is made twice.
  - `Child::helps()` is `item` of kind `ask`.
  - `BossStore::children` already joins the item, and gains its `kind` in the same query.
  - Today, `spread` can open a channel for an ask a session holds. Under this change, a child for an ask is always a helper, and `spread` opens channels only for `goal` and `task` items.
- **Its anchor** is the DM row of the person's words it answers: `person::row_id(main, words.id)`, read from the ask's `source`. Its Desk view is therefore the thread under his own message, which Desk already draws (§6.3).
  - Words said in a thread, or in Slack, have no row of their own in main's DM. Their helper hangs on the row of main's acknowledgement on that ask, which rule 1 makes main send first. If none is there, `start` is refused with "tell the person you're on it first".
- **Where helpers exist.** In every family's main conversation. Helpers are threads, and "threads of the DM are children whatever the channels setting says" (B/channels.rs `FEATURE`), so the channels setting doesn't gate them.
- **How Desk lists them.** The channel listing (B/channels.rs `listed`) sends a helper with `item: null` and a new `helps: ‹ask›`.
  - Every Desk's `isChannel` (A src/rooms/workList.ts:36) therefore keeps it out of the Work column, and an older Desk draws it as the ordinary thread it is.
  - A newer Desk draws the helper chip (§6.3).
- **Its brief** (`begun`), all through the existing renderers:
  - the ask's words verbatim, fenced as the person's (`quoted_own`);
  - `said(…, SeedScope::Main)`: main's recent conversation;
  - the board (`board::render`);
  - `owed_again`: the person's own words of the last day, and the work list;
  - Desk's open promises.

  It then gets one fixed paragraph, `prompt::HELPER`: it is Desk working on this one request beside its other work. It answers the person with `crew.tell_person` on that ask. It may start sessions as the work style says. It tells main, with `crew.channel tell`, only what changes other work. It ends once the ask is answered.
- **Same tools, same rules.** It runs the boss's toolset at the person's level. `sessions_only::refusal_for` applies to its calls exactly as to main's.

**What each work style allows a helper:**

| Style | A helper may | Goes to a session |
|---|---|---|
| Only in sessions | read and look up; start, drive and answer sessions | every command, build and code change |
| Prefer sessions (Kingsley) | everything main may: checks, lookups and ops (ssh, gh, logs, a quick command); start sessions | changing code, long builds |
| Do it myself | anything | nothing is forced |

`crew.helper` is never a `Doing::Helper` refusal. That refusal stays for the `subagent` tool's "full" profile, which works outside the boss's gate.

- **Slots.** Helpers have their own pool, `HELPERS_PARALLEL = 4` (the config key `[oversight.updates] max_helpers`, from 1 to 8), apart from the channels' `max_parallel`.
  - Their claim key is `helper:{family}:{n}` beside the channels' `{family}:{n}` (B/hands.rs `claim_in`), so busy channels never starve the person's requests, and the other way round.
  - A helper waiting for a slot is woken by `freed`, as a waiting channel is.
  - Helpers count toward `MAX_OPEN` only while open. A closed helper is archived at once, not after `ARCHIVE_AFTER`, because its whole history is the thread under the message.

### 2.3 The tool: `crew.helper`

One tool with four calls, in the shape of the CLI's Agent tool:

| Call | Input | Result, at once |
|---|---|---|
| `start` | `ask` (the handle), `brief` (what to do, in Desk's words), `title` (≤ 60 chars) | `{helper, ask, title, running: true}`. "It runs beside you and answers the person under their message; you'll hear when it ends." |
| `tell` | `helper`, `text` | Recorded as a `channel` notice on the helper and given to its running turn as a follow-up: `{told: true}` |
| `stop` | `helper`, `why` | The helper is paused and closed. Its ask goes back to main, open. `{stopped: true}` |
| `list` | none | Every open helper: title, ask, state, since, last line |

- `start` is idempotent per ask. A second start, or a race between replicas, finds the same helper through `child_on` and the `(parent, item)` index.
- Starting hands the ask to it (`store.hand(ask, helper)`), so the board shows the ask as being worked by it.
- It is refused when main has `MAX_OPEN` children (`FULL`), or when the ask is already done.
- It routes through `desk_crew/conversing/route.rs` like `crew.channel`, with `own_fields`, and is advertised to main only. A helper never starts helpers: the tool is absent from its round's tool list.

### 2.4 Answers are tied to the request they answer

- `crew.tell_person` gains `ask`: the handle or handles it answers.
  - **In a helper,** `ask` defaults to its own.
  - **In main,** `ask` defaults to the asks given in this turn when there is exactly one; otherwise it must be named.
  - `done: true` closes only the asks it names. A tell with `done` and no ask, when several are open in the turn, is refused with the list of handles, so one answer never closes another request.
- **Where it shows.**
  - A helper's tell is posted in main's DM as a reply to the person's message (the existing `DeskMark.in_reply_to` = the ask's row, crates/core/src/desk.rs), with the helper's title as its label.
  - It is also kept in the helper's thread, so both views read the same answer.
  - It goes through the same delivery path as main's (B/deliver.rs), so the person's update settings and the newer-word check apply.
- **The newer-word check** (B/newer_word.rs) for a helper reads the person's words in its own thread, and those main forwarded with `crew.helper tell`. Words in main that are about something else don't hold a helper's answer back.
- **Acknowledgements** (H/quick_reply.rs, after DW-1230). `BossTurn::waiting_words` keys the words it holds by ask: a tell answers the words of the asks it names, and no others. The 3 s acknowledgement (1.5 s for speech) then covers each unanswered request on its own, never twice.
- **Back to main.** When a helper's tell closes its ask, `tell_main` sends the new `Event::Answered`, with one line: "Helper ‹title› answered ‹ask›: ‹first sentence›". The line is fenced as the helper's words, and `crew.read` gives the rest.
  - It is Routine: it updates main's board and context but doesn't wake main.
  - Main relays nothing. The person already has the answer under their message. This is the "short turn" of the Claude Code model, made shorter.
  - Main's context stays lean: the helper's tool results and transcript live in the helper.

### 2.5 Main stays free

1. **The loop is rewritten** (B/prompt.rs `LOOP`, rules 1, 2 and 4, plus a new rule 13 `HELPERS`). Main answers the person first, and:
   - answers itself what the board, the work list, a card or a quick read (one or two fast calls) can answer;
   - for anything that needs more (several lookups, a command, a check across systems, a fix), says "On it: …" in a tell on that ask and starts a helper with `crew.helper start`, or a session when the work style sends it to one, then ends its turn;
   - never runs more than a few calls of its own in a turn;
   - hands a notice that needs work to a helper, or to its channel, rather than working it;
   - gives every request its own helper, and steers a running one with `crew.helper tell` when the person adds to it.

   "Before you tell the person something is done, check it with your tools" stays, and moves to the helper's paragraph: the helper checks before it answers.
2. **Main does quick work itself, and long work can't hold it.** The MCP gate (H/mcp_gate.rs, where the boss's toolset is served) weighs each call of main by a pure classifier, `front::weigh(tool, input) -> Weight`, in a new B/front.rs. Helpers and channels are never weighed.
   - **`Quick`** runs as today: reads, `crew.*`, single `github.*`, `linear.*` or `memory.*` lookups, and the like.
   - **`Capped`** runs under `FRONT_CALL = 20 s`. This covers `exec.*` (a quick command, as Prefer sessions allows), `github.*` listing or search calls, and `web.*` fetches. A call still running at the cap is ended through the tool's own cancellation (exec's process-group kill, as its timeout does), and its result says: "This ran past 20 s in your front, so it was stopped: give it to a helper with crew.helper start."
   - **`Long`** is refused at once with that wording: `code.*` and `coding.*` working calls, `investigate`, `research_report`, `subagent` and `web.research`. These never finish in seconds.
   - Under Only in sessions, the work-style refusal (`refusal_for`) still comes first, as today.
3. **Main's bookkeeping leaves its turn.**
   - A roundup's notice goes to Watch, which already holds the sessions it reports on, wherever the family has Watch, and to main only where it hasn't. The hub's plain roundup (B/roundup.rs `assemble`, posted by `sweep`) stays the fallback when it isn't written in time. Watch's `crew.tell_person kind: roundup` posts in main's DM as today.
   - Routine escalations (`Event::Answered`, `Opened`) update the board without waking main.
   - Session notices stay with Watch and the channels (DW-1180).
4. **A turn that runs long is told so, never cut.** When main's turn has run `FRONT_SOFT = 45 s` since its last tell, the runner gives it one follow-up through the existing `follow_up` path: "You have been on this turn 45 s. Hand what is left to a helper and end the turn." `STALL` stays as the safety net.
5. **Main's own claim is unchanged:** one turn at a time on any replica. That is safe because its turns are now seconds long, and everything long runs in helpers beside it.

### 2.6 Live knowledge: the board

- Main already gets the situation board each round it changed (B/board.rs, DW-1180), read from Postgres.
- The board gains a row per open helper: `- ‹title› [helper ‹id›] · working · for ‹ask› · since 14:02`, ordered after NeedsYou, Failing and Blocked. So "what's going on with vellev" is answered from it at once, including the requests being worked right now.
- A helper's round gets the same board, so lanes never disagree about the state of the work.
- The quick acknowledgement's context reads the same board (DW-1205), so even "On it" names the right thing.

### 2.7 Edge cases

| Case | What happens |
|---|---|
| Two messages about the same thing, a second apart | Main sees both in one round, or the second as a follow-up. It starts one helper and tells it the second with `crew.helper tell`. The second ask is closed by the helper's tell naming both handles. |
| The person writes in the helper's thread | Their words go to the helper, as a thread's do today (`person::take`, `Via::Thread`). |
| The person says "stop the vellev check" | Main calls `crew.helper stop`. Only that helper is paused and closed, its ask reopens in main, and nothing else is touched. |
| A helper fails or stalls | `Event::Failing` wakes main, with why. Main tells the person on that ask, and may start it again. The ask is back with main, open. |
| A helper with no turn and an open ask for 10 min | The sweep's `quiet` notice goes to the helper, as for any child (B/runner.rs). On a second quiet, the ask goes back to main with `Event::Failing`. |
| A helper starts a session | The session is held by the helper (`Holder::Session` under its ask). Its notices route to the helper (`acting_on`). When the helper closes, its open sessions and items are handed back to main and routed to Watch, as a channel's are on close (`kept_in_main`). |
| Plan limit or budget | Helpers are boss turns, so `before_round` holds them as it holds channels, and the hub says so plainly. Main still answers from the board. |
| Replica dies mid-helper | Its claim lapses. Any replica's sweep takes the helper's pending notices and resumes its transcript, as for any child. |
| Desk on an older hub | `crew.helper` is advertised with the hub feature `boss.helpers`. A Desk that doesn't know it draws the helper's thread as an ordinary thread, which is true. |
| Codex or runner-model boss | Helpers are child conversations, so they work on every engine. Codex takes follow-ups when its run ends, as it does today. |

---

## 3. Part two: one Needs you

### 3.1 The list (hub)

`CrewHub::needs_listed` (H/desk_crew/needs_you.rs) becomes the one list of everything waiting on the person, for the Mac and the phone alike.
- **The sessions' approvals and questions join it as stored items**, kept in step the way approval cards already are (H/desk_crew/needs_approvals.rs `sync_approvals`).
  - A new `sync_session_needs` keeps a `boss_open_items` row with `needs` set for each session prompt that waits on the person and has none. It closes each one whose prompt no longer waits, and settles its popups.
  - The rows are keyed `session-need:{machine}/{session}:{prompt}`.
  - Their kind is `approval` for a permission, or `question`, a new `NeedsKind` value (`needs` is free text, so no migration is needed).
  - Their choices are Allow / Don't allow, or the question's options as text. `session` is set.
  - Stored rows get everything list items have:
    - snooze, dismiss and "you decide, Desk", settled on the hub, so the Mac and the phone agree;
    - nudges and their one live popup (H/desk_crew/needs_nudge.rs);
    - the popup when the item opens (H/desk_crew/needs_you.rs `popup_key`).
  - That popup is now how a session's approval or question alerts him, in place of the Mac-only banner.
  - Prompts a boss answers itself (at Act fully) never wait on the person, so they get no row, as the Floor shows them today.
  - The sync runs in the same sweep as `sync_approvals`, reads Postgres alone, and is idempotent across replicas.
- **Duplicates.** An approval card already synced into the list (DW-972 §6) and its session need are one item. The rule is the phone's `sameThing`, moved to the hub as `needs_you::same(&NeedsItem, &NeedsItem)`. M's `waitingOn` then reads the hub's list alone, and the duplicate code goes.
- **Notifications that need no answer ("to know").** An unseen `notify` notice that isn't a Needs you item's popup joins the list as kind `notice`.
  - It has no choices, and its `open` is the notice's own.
  - It expires `NOTICE_KEPT = 24 h` after it was sent, or when it is opened, seen or dismissed.
  - The ledger (H/notices) stays the store, and its states keep their meaning: `seen` is the person's, never the popup's (§4.1 rule 6).
  - Only its separate Desk list goes away.
  - "X is done" is no longer a Mac-local banner. Finished work reaches him as the boss's `crew.tell_person kind: finished` (sent at once by his settings), which pops up as an answer does (§4.1 rule 7).
- **Every item's target is resolved on the hub,** by a pure `needs_you::target(&NeedsItem, &Lookup) -> Option<Target>`:
  - `Thread { conversation, anchor }` for its channel or thread;
  - `Session { machine, id }`;
  - `Channel { conversation }`;
  - `Message { conversation, id }`.

  It is sent with the item. An item whose target no longer exists (session closed, row gone) is settled by `settle_alerts`, not listed.
- **The answer route** stays `POST /api/desk/needs-you/{id}/{act}`. For a session approval item, `answer` maps to the hub's decide (`desk_floor::answer`), so one route answers everything, on the Mac and on the phone.
  - **A question's options can't be answered from here today.** Neither the hub's decide (`Choice` is Allow, Deny, Allow for session or Cancel, H/desk_floor.rs:1003) nor Desk has a path that answers a session's question option, and the terminal is the only place that can (A src/ui/OptionChips.tsx:2).
  - This design doesn't invent one. A question item's one click is Open, which goes to the session's terminal at that prompt, and the item says so: "Answer it in its terminal on ‹machine›".
  - Its options are shown as text, so he can decide before he gets there.

### 3.2 On the Mac (A)

- **The sidebar section is always there,** at the top. That replaces `return null` (NeedsSection.tsx:91).
  - With nothing open, it is one muted line: "Nothing needs you".
  - When its read failed, it shows "Couldn't read Needs you from ‹hub›" with Try again, through the existing `needsMoved`. That replaces the bare `console.warn`.
  - Its groups stay: Blocking work, Waiting on you, To know (new), Snoozed.
- **Each row answers in one click,** with a new `NeedRowActions` built from the existing pieces:
  - choices are buttons (the suggested one primary);
  - Allow / Don't allow on approvals, from `NeedRow`'s;
  - a choice with `then: "words"` opens an inline composer in the row;
  - plans, talks, drafts and card batches show their primary action, with the full card one click away in `NeedsView`.

  A click calls `actOnNeed` and removes the row at once. On failure, the row comes back with the refusal's words. Undo shows for 10 s, where `undo` is true.
- **Open goes to the exact target,** through one pure `targetRoute(target) -> Route | null`:
  - a session by its `machine/id` key;
  - a channel's pane;
  - a thread under its row;
  - a message with `showAround`.

  `null` (gone) removes the item and shows nothing. `NeedsView` never falls back to `first`: a picked item that isn't listed closes the view to the list.
- **Unread is folded in.**
  - The sessions' approvals and questions leave the Unread total: they are Needs you items now.
  - Unread stays as the dot and count on each conversation row.
  - The Unread page goes, and with it the Mac-local `needsSeen`. Settling is done on the hub, so the phone sees it too.
- **Notifications are folded in.**
  - The Notifications row and its `unseen` count go. Their unseen items are in To know.
  - History stays reachable from To know's "Earlier".
- **Styling.** It uses `src/styles/needs.css` and the theme tokens of `src/theme/builtin.ts` alone, with no colour literals. It follows the sidebar Needs you of ../designs/work-channels-mock/1-main-day.html and the item view of the DW-972 design.

### 3.3 On the phone (M)

- **The Needs list cards carry their answers inline:** `ItemAnswers` moves onto the card (Needs.tsx). The card body still opens the detail page.
- **Approvals** are one tap: Allow once / Don't allow on the card. Scroll-to-end stays only for requests longer than the card shows (`Need.tsx` `long`), and the card then says "Read it first".
- **Question items** say "Answer it in its terminal on ‹machine›", with their options as text (§3.1).
- **Session approvals, and plan, talk and draft items,** answer on the phone through the same route as on the Mac, which already lets phones post it (H/desk_phones/routes.rs:82). "Answer this in Desk" stays only for questions.
- It follows ../designs/desk-mobile-mockups/needs.dc.html, with the answer row of decision.dc.html put on the card.

---

## 4. Live alerts

### 4.1 Rules

1. **An alert is sent only for an item that waits on the person at that moment.** `send` (H/notices/send.rs), for a `Sending` with an `item`, checks `needs_shown(item).state == Open` in the same call. A settled, snoozed or gone item sends nothing.
2. **Nothing is batched for a time.**
   - Nudges that fall in quiet hours no longer pile up at the end of them. At quiet end, the due items of one person become **one** alert, "‹n› things need you", that opens Needs you. `nudge.rs` gains `coalesced(due) -> Vec<Alert>`, and `needs_nudge` sends what it returns.
   - Roundups are posted as one message and never pop up per item.
3. **Deduplicated on the hub,** by the ledger's key. `popup_key(item)` is already one per item, and a nudge reuses it. So an item has one live popup, which a nudge raises again rather than adding a second.
4. **Coalesced on Desk.** Popups that arrive within `COALESCE_MS = 3_000` of each other become one: "3 things need you". It lists the titles, and each title opens its own target.
5. **Only live on Desk.** A popup is raised one by one only when:
   - its notification is younger than `LIVE_MS = 120_000` when Desk hears of it; and
   - its item is open in the list read at that moment.

   Anything older is in Needs you and does not pop. `MISSED_MS` and the "silent missed" popups go. `restoreAlarms` applies the same check.
   **On wake or reconnect**, Desk never replays the backlog. It reads the list and raises **one** popup, "While you were away: ‹n› things need you", built from the items open now that are blocking or loud and were not raised before. Each title opens its own target. A blocking item that came while the Mac slept therefore still reaches him, and nothing settled does.
6. **Dedupe that survives a restart.** A raised popup is marked on the hub by a new ledger column, `notices.raised_at` (migrations_notices V005, additive: `ALTER TABLE notices ADD COLUMN IF NOT EXISTS raised_at TIMESTAMPTZ`), through a new `Action::Raised`. The first mark wins, so every replica and every Desk knows it rang. `seen` stays the person's own, so To know still lists what popped. `rung` stays only as the in-flight guard of one drain.
7. **One path.** Desk's own alarm windows are the only popups. Besides Needs you items and `notify` notices, one more kind pops: an answer to the person's own message (a delivery whose `in_reply_to` is theirs, from main or a helper), when Desk's window isn't in front. It says "Desk answered: ‹first line›", opens the reply, and coalesces like any other. That keeps today's DM banner for answers (A src/hubs/follow.ts:141–151) without its noise.
   - The macOS banner path (`src/shell/notify.ts`, and `notifyPlace` for session states) goes. Session states that matter (blocked, asking) are already Needs you items with their own alert, and "X is done" is a To know item.
   - An alarm window shows over other apps, so nothing is lost when Desk isn't in front.
8. **Exact target.** The popup's Open calls `targetRoute`. When the target is gone, the item is settled and the popup closes, with no page opened. A popup's choices are its one-click answers, as in the sidebar.

### 4.2 Replicas

- The live check reads Postgres in the sending call.
- Coalescing at quiet end is taken by one replica, through the existing `NUDGE_LEASE` and step guard.
- The ledger's `seen` is in Postgres.
- Desk's `COALESCE_MS` window is per Desk window and touches no hub state.

---

## 5. Work channels: kept, each explains itself, one list

**The decision: keep channels, and fold the two lists into one.**
- A channel is more than a list row. It is a conversation that runs beside main: you can talk to the work, and its turns run in parallel. The work list can't do that, so folding channels into it would remove the part that works.
- What fails is that a channel doesn't say what it is, and that the same work is in two places. So:

1. **The channel header is a card at the top** (A ChannelPane.tsx), made of:
   - the work item's title and detail, which `WorkChannel` gains as `detail`;
   - where it stands, in a plain line from the board row (state, and the latest card's headline);
   - its sessions, each a link by `machine/id`;
   - its ticket and PR, as links with the PR's status;
   - when it opened.

   The hub sends these on the channel listing (B/channels.rs `listed`), from the board row it already builds.
2. **Cards about its sessions' turns are drawn.** The notice row that carries a digest gains, in `DeskMark`, `card: Option<CardView>`:
   - `headline`, `did`, `changed`, `asks`, `blockers`, `next`;
   - `session`, `digest_id`.

   It is serde-additive, so an older Desk shows the text as today. A renders it as `TurnCard` (headline, then folded bullets, then "Whole reply" opening the session at that turn). Cards are never folded into working notes.
3. **One list.**
   - The Work column becomes the one work list. Each top-level work item is a row, and its channel, when it has one, is what the row opens.
   - Items with no channel open their place on the board in main.
   - `BossWorkLists` above main goes, its rows being the same items.
   - Helpers are not in it: they are the threads under the person's messages (§6.3). Watch is one row at the end, "Watching the other sessions", opening its thread.
4. **Empty state.** A channel whose child hasn't written yet shows its header card and "‹Desk› is starting on this", never a bare "No replies yet".

---

## 6. Desk-side details (A)

### 6.1 The ready light

On main's hub, "typing" is said as soon as the person's words are taken (DW-1205 PR 2). With helpers, main's turns are seconds long. The light then reads honestly:
- **ready:** main is free, even while helpers work;
- **"Desk is on it · 2 helpers working":** a new line in `ActivityLine`, from the board's helper rows that `listed` sends.

### 6.2 Quick replies

A quick reply keeps its badge. It is never a banner (rule 7 above).

### 6.3 Helper threads

A helper's thread hangs on the person's own message row. Its chip shows the helper's title and state (working, answered, stopped), and its answer is shown under the message (`in_reply_to`). This is the existing thread chip, given the helper's state from the channel listing.

---

## 7. Two replicas, migrations, rollout

**State, piece by piece:**

| State | Where |
|---|---|
| Helpers | `conversations` and `work_items` rows; a deterministic id, idempotent `ensured` |
| Helper claims | The fleet claim in the session store |
| Answers | DM rows |
| Escalations | Inbox notices deduped by `UNIQUE (conversation, dedupe)` |
| Derived Needs you items | Computed per read |
| Alert liveness | Read in the send |
| Ledger `seen` | Postgres |

Nothing new lives in one process.

**Migrations:** one, additive: `crates/hub/migrations_notices/V005__raised.sql` adds `notices.raised_at`.
- Helpers reuse `conversations` and `work_items`.
- Session needs reuse `boss_open_items`; `needs` is free text.
- `CardView` and `Target` travel in JSON.

**Features**, advertised in H/gateway.rs beside `boss.work_channels`:
- `boss.helpers`
- `desk.needs_one` (the merged list with targets)
- `desk.alerts_live`
- `boss.channel_cards`

A Desk on an older hub keeps today's behaviour, and an older Desk on a newer hub sees true text.

---

## 8. How we verify on Kingsley's Mac, from log metadata

The new log lines are at info, metadata only, with no words:

| Target | Event | Fields |
|---|---|---|
| `workforce_hub::boss::timing` (exists on main) | a boss turn ended | `conversation`, `role` (main, helper, channel, watch), `waited_ms`, `first_words_ms`, `took_ms`, `tools`, `long_refused` |
| `workforce_hub::boss::helpers` | helper started / answered / stopped / failed | `main`, `helper`, `ask`, `ms_since_words` |
| `workforce_hub::quick_reply` (exists on main) | quick reply owed | `session_id`, `asks`, `waited_ms`, `outcome` |
| `workforce_hub::alerts` | alert sent / held / skipped | `item`, `kind`, `age_ms`, `target` (kind only), `coalesced`, `why` (settled, snoozed, gone, quiet) |
| `desk_lib::alerts` (new Tauri command `log_alert`, called by A) | popup raised / opened / gone / skipped | `item`, `age_ms`, `target` kind, `outcome`, `coalesced` |

Checks, run read-only after he installs the build:

```sh
S='s/\x1b\[[0-9;]*m//g'; L=~/Library/Application\ Support/Desk/logs
# main's turns: p50/p95 took_ms, and how long his words waited
LC_ALL=C sed "$S" "$L/hub.log" | grep 'boss::timing' | grep 'role="main"' | grep -o 'took_ms=[0-9]*' | cut -d= -f2 | sort -n | awk '{a[NR]=$1} END{print "p50",a[int(NR/2)],"p95",a[int(NR*.95)]}'
LC_ALL=C sed "$S" "$L/hub.log" | grep 'boss::timing' | grep 'role="main"' | grep -o 'first_words_ms=[0-9]*' | cut -d= -f2 | sort -n | tail -5
# helpers run beside main: starts per hour, and overlap
LC_ALL=C sed "$S" "$L/hub.log" | grep 'boss::helpers' | grep -o 'helper [a-z]*' | sort | uniq -c
# no stale or burst alerts: the oldest alert age, and the largest batch
LC_ALL=C sed "$S" "$L/hub.log" | grep 'workforce_hub::alerts' | grep -o 'age_ms=[0-9]*' | cut -d= -f2 | sort -n | tail -1
LC_ALL=C sed "$S" "$L/desk.log" | grep 'desk_lib::alerts' | grep -o 'coalesced=[0-9]*' | sort | uniq -c
# popups that found nothing to open
LC_ALL=C sed "$S" "$L/desk.log" | grep 'desk_lib::alerts' | grep -c 'outcome="gone"'
```

**Done when, over a working day:**
- main's `took_ms` has p95 ≤ 20 s;
- `first_words_ms` has p95 ≤ 5 s;
- `long_refused` keeps falling as the prompt takes;
- no alert has `age_ms` > 120,000;
- no popup has `coalesced` > 1 without being one popup;
- every `outcome="gone"` has its item settled the same second.

Kingsley then reviews the Needs you section and channels on screen, and they are compared with the mockups.

---

## 9. Tests

### 9.1 Hub

All boss tests run on the hub's test rig with its scripted `claude` (`hub(claude_first)`, `claude_login`, as B/tests/transcripts.rs does), so they cover the Claude Code boss path.

**PR 1: helpers.**
- `front::weigh`, table-driven:
  - Long: code working calls, investigate, research_report, subagent and web.research;
  - Capped: exec, a paged github listing and a web fetch;
  - Quick: a crew call, a single github read, linear and memory.
- On the CLI path (B/tests/helpers.rs, new):
  - **Main stays free.** Main's scripted CLI, given "check the vellev PRs", calls `crew_tell_person` ("On it") and `crew_helper start`, then ends. Main's turn ends before the helper's first call. The helper's scripted CLI calls `github` three times and `crew_tell_person` with `done`. The answer row is a reply to the person's message, the ask is closed, and main's inbox gets one Routine `channel` notice and no turn.
  - **Two helpers run at once.** Two asks a second apart start two helpers. Both run in parallel on distinct helper slots. A slow first (its tool blocks) never delays the second's answer, and each tell closes only its own ask.
  - **No starvation either way.** With three busy channels holding every channel slot, a helper still starts. With four helpers running, a channel still starts.
  - **Steering and stopping.** `crew.helper tell` reaches a running helper's turn as a follow-up. `stop` closes it alone, and its ask is open in main again.
  - **Failure.** A helper whose CLI fails sends `Failing` to main, which wakes. Its sessions go back to main.
  - **Long and capped calls.**
    - Main's `investigate` is refused with the helper wording and runs nothing.
    - Main's quick `exec.run` (1 s) runs and returns.
    - Main's `exec.run` of 60 s is ended at 20 s, its process group gone, with the helper wording.
    - A helper's same calls run to the end.
  - **The soft limit.** A main turn past `FRONT_SOFT` is given the hand-over follow-up once and is not cut.
- **Answers keyed to asks.** `done` with two asks open in the turn and none named is refused with both handles, and naming one closes only that one.
- **Two replicas** (B/tests.rs, two runners on one Postgres). Racing `crew.helper start` for one ask makes one helper. A helper whose replica dies resumes on the other from its transcript, and answers once.
- **Prompt.** The `LOOP` tests assert the quick-inline and helper rules. A helper's brief holds the ask verbatim, the board, the person's earlier words and the promises.

**PR 2: acknowledgements per ask** (after DW-1230 merges). `waiting_words` keys by ask:
- a tell on ask A leaves B's words waiting, and B is acknowledged once after its wait;
- words named in two tells are never acknowledged twice;
- spoken words wait 1.5 s.

**PR 3: one list and live alerts.**
- `sync_session_needs`:
  - opens one item for a waiting approval and one for a question;
  - makes none for a prompt the boss answers;
  - closes both, and settles their popups, once the prompts are gone;
  - opens one item when two replicas sync at once;
  - lets a snoozed or dismissed session item stay so on the next sync.
- `same` dedupes a synced card against its session need.
- `target` resolves every kind, and returns `None` for a closed session or a missing row.
- `needs_listed` includes session needs and unseen notices, and expires notices after 24 h.
- The answer route answers a session approval through decide. A question item offers Open alone, its target the session at its prompt.
- `send` with a settled, snoozed or gone item sends nothing and logs `why`.
- Ten items due in quiet hours make one alert at quiet end, taken by one of two replicas.
- `Action::Raised` is idempotent and leaves `seen` unset, so a raised notice stays in To know.
- On reconnect, the list read builds one "while you were away" alert from open, unraised, loud items only.

**PR 5: channels.** `listed` carries `detail`, the stand line, sessions and PR state. A digest notice row's `DeskMark.card` equals the digest's fields. `spread` opens no channel for an ask.

### 9.2 Desk (vitest, real components)

**PR 4: the Mac.**
- `NeedsSection` renders "Nothing needs you" when empty, and the read error with Try again. A row's choice button posts the answer and the row leaves at once, then comes back with the refusal on failure. Approvals answer in one click.
- `targetRoute` handles each target, including `machine/id`, and `null` removes the item.
- `NeedsView` never shows another item for an unlisted pick.
- `Alarms` and `AlarmWindow`:
  - a 3-minute-old notification doesn't pop;
  - one whose item settled doesn't pop;
  - three in 3 s make one coalesced popup whose titles each open their own target;
  - Open on a gone target settles it and opens nothing;
  - a restart doesn't ring again what was raised;
  - a wake with a blocking item still open, and two settled, raises one "while you were away" popup naming only the open one;
  - an answer delivery replying to the person's message pops "Desk answered" only while the window isn't in front;
  - no `sendNotification` is called anywhere (`notify.ts` is gone).
- Unread totals exclude session needs. The Notifications row is gone, and To know lists unseen notices.

**PR 5: channels.** `ChannelPane` renders the header card from a listing, `TurnCard` from a `DeskMark.card`, and the empty state with the header. The work list shows one row per item, opening its channel.

**PR 6: helper threads.** A helper's thread chip shows its state. The reply shows under the person's message. `ActivityLine` shows "2 helpers working" while main is ready.

**PR 7: the phone** (M, vitest).
- A Needs card answers a list item and an approval in one tap.
- A question card shows its options as text and opens nothing but its terminal's place.
- A terminal menu says where to answer.
- `waitingOn` reads the hub list alone.

---

## 10. PRs, ordered so the biggest relief ships first

| # | Repo | What | Relief |
|---|---|---|---|
| 0 | workforce-desk | The next nightly pins hub main, which carries DW-1205 (typing at once, the quick reply when idle, turn timings), with DW-1230 once merged. No code. | The ready light stops lying, and acknowledgements say "On it" |
| 1 | workforce-public | **Helpers**: `crew.helper`, B/front.rs (`long`), the `LOOP` rewrite and `HELPERS`, `tell_person ask`, `Event::Answered`, helper slots, the board's helper rows, the roundup off main, `FRONT_SOFT`, `boss::helpers` logs, feature `boss.helpers`. Then a Desk `hub.ref` bump to it, shipped in the next nightly. | **Desk stays free and works in parallel** |
| 2 | workforce-public | Acknowledgements per ask in H/quick_reply.rs, after DW-1230 merges | Each request gets its own "On it" |
| 3 | workforce-public | **One list and live alerts**: `same`, `target`, `sync_session_needs`, the To know notices, the `raised_at` migration and `Action::Raised`, the live check in `send`, quiet-end coalescing, `workforce_hub::alerts` logs, features `desk.needs_one` and `desk.alerts_live` | The hub half of Needs you and alerts |
| 4 | workforce-desk | **One Needs you on the Mac, and live popups**: the section always shown, one-click rows, `targetRoute`, Unread and Notifications folded in, `notify.ts` removed, live-only and coalesced popups, `log_alert`. Built on #626. | Needs you appears and can be answered; no stale bursts; Open always lands |
| 5 | both | **Channels explain themselves**: listing fields and `DeskMark.card` on the hub; the header card, `TurnCard` and the one work list on Desk | Channels are understandable |
| 6 | workforce-desk | Helper threads under messages, and `ActivityLine` helpers | He sees what Desk is doing for each request |
| 7 | workforce-desk (mobile) | One-tap answers on the phone | Yes/no in one tap |

- PR 1 and PR 3 can be built in parallel. PR 4 needs PR 3, and PR 6 needs PR 1. PR 5 and PR 7 are independent of the others once PR 3 is up.
- Each PR is reviewed once with Kingsley's three prompts and merges on green CI.
- Each hub PR reaches his Mac only through a Desk `hub.ref` bump, so every hub PR is followed by one, in the next nightly. A Desk PR that needs a hub PR (4 needs 3, 6 needs 1) pins it in the same change.
- Each Desk PR ships in a nightly. Installing it on his Mac is asked first, never done unasked.
