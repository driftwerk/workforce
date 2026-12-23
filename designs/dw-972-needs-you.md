# Needs you (DW-972)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Goal

The person misses what waits on them:
- decisions that sessions need and Desk can't make;
- approvals;
- plans waiting on their go-ahead;
- things they said they'd do;
- work they started and left;
- emails that need them.

Today the boss lists these once, as bullets in a long message, and never follows up. Notifications open somewhere that doesn't explain anything.

**Needs you** puts everything waiting on the person in one place:
- a popup, naming who it is from;
- a sidebar list with a count;
- for each item, a channel of its own. It opens with a decision card (a form), and the chat with Desk sits beneath the card.

The boss keeps the list. It nudges the person, respects quiet hours, and posts a morning roundup. Popups share one pipeline with notifications.

Approved mockup: artboards Main (the list and an item channel) and Popups (popups and the morning roundup). Its colours are placeholders: Desk's theme tokens are used.

## Rules for the implementation

- No TODOs and no partial implementations: every PR ships whole and tested.
- Idiomatic, functional Rust and TypeScript that follow the existing patterns:
  - the open-item store and `CrewHub` item flow;
  - the `notices` ledger and its send path;
  - boss DM threads;
  - Desk's alarm windows, `SideSection`, `DmThreadBody` and its `head` slot.
- No comment that isn't strictly needed.
- No duplicated code:
  - one store for what waits on the person;
  - one function that settles an item's alerts;
  - one popup pipeline.
- Migrations are additive and go in their existing directories. An applied migration is never edited. `migrations.lock` only gains lines.
- State lives in Postgres. No in-memory queue or waiter carries anything that matters, so it is safe on two or more replicas.
- The boss never decides what is the person's call, at any level, Act fully included.
- Plain wording everywhere. No bare ids in anything the person reads.
- Nothing is added to the Floor.

## What exists, and what this reuses

**The open-item store already is "what waits on the person".** That is `desk.boss_open_items`, model `workforce_desk::open_item::OpenItem`, store `open_item_store.rs`, flow `hub/src/desk_crew/items.rs`. It already provides:
- one row per matter, through `item_open`, keyed by `dedupe_key` and unique among items not closed, so a question given twice is one item;
- a session's question kept with its `line_message`, so the person's answer goes back on the line (`answer_item`);
- `cant_decide`: why the boss couldn't decide. At Act fully an item carries answers only with it;
- `holding_up`, `recommendation`, `options`, `layout.question` (the one line), `opened_at`;
- `answer_item`, `drop_item`, `done_item`, `item_reopen` and their routes `/api/desk/items/{id}/…`;
- every source of a session question that ends with the person:
  - `post_question` (a session's ask the boss escalates);
  - `waiting.rs` (silent waits);
  - `unanswered.rs` (`waiting_after_minutes`);
  - `approval_left_open` (a request a boss's turn left);
  - `crew.ask_person`.

A second store would duplicate all of this. **Needs you is a view over open items, plus the few columns the card needs.** An item belongs to Needs you when its `needs` kind is set (§1).

**The `notices` ledger already is the popup pipeline** (DW-963). It gives:
- one row per popup, keyed so a send repeated within the key's hold notifies once;
- the boss agent's notification history;
- the person's mute and quiet hours for that agent;
- first-wins Open/Dismiss across Macs, with `DeskSignal::Notices` relayed over NATS to every replica's Desk links.

Every popup of an item is a notice of kind `needs_you`, carrying the item.

**Boss DM threads already are channels.** A DM thread works like this:
- It is a conversation of its own, `BossKey` scope `<scope>/t:<anchor>`, kept in session `desk:thread:<anchor>` (`boss/channels.rs::thread`).
- The person's words in it reach that conversation (`boss/person.rs`, `Via::Thread`).
- Desk draws it with `DmThreadBody`. Its `head` slot stays pinned above the scroller.

An item's channel is the thread on the item's own row in the boss's main DM. Its decision card is that thread's `head`. A `/w:` work channel would be wrong for this:
- it needs a top-level `WorkItem`;
- the work-channel sweep archives it.

**Where items live.** Every item is kept on the hub whose Desk engine runs the work. That is the person's local Desk hub, which has `[desk]`.
- A remote boss's `crew.ask_person` is `crew.escalate` on the engine (`boss/remote/tools.rs`). Its question becomes an open item on that engine, owned by `rooms::YOU`.
- The popup, the list and the channel therefore live where the session lives.
- Desk merges the list across every hub that advertises `desk.needs_you`, the same way it merges notices. A remote hub that runs a Desk engine serves its own list.
- `owner` is always `YOU` on a Desk engine, so the existing unique index `(boss, dedupe_key)` cannot collide across people. No index change is needed.

## 1. The item (store)

Desk migration **`crates/desk/migrations/V111__needs_you.sql`** is additive: new nullable or defaulted columns on `boss_open_items`, and one partial index.

| Column | Type | Meaning |
|---|---|---|
| `needs` | `TEXT` NULL | The Needs-you kind: `decision`, `approval`, `followup`, `promise`, `stalled` or `email`. NULL means the item does not wait on the person (the boss's own promises and orders, the watcher's raised marks, an offer to move words to a channel). |
| `source` | `TEXT` NULL | Who it is from, in words: the asking session's name. |
| `option_notes` | `JSONB NOT NULL DEFAULT '{}'` | What happens if each option is picked, keyed by the option's label. It sits beside `options` so every existing reader is unchanged. |
| `snoozed_until` | `TIMESTAMPTZ` NULL | Snoozed until then. It is hub state, so every computer honours it. |
| `anchor` | `TEXT` NULL | The row of the boss's DM its card was first posted as. The item's channel is the thread on that row. |

Index: `boss_open_items_needs ON boss_open_items (needs, state) WHERE needs IS NOT NULL`.

There are no outcome columns. How an item was settled is read from `closed_by` and `closed_why`, which every close path already writes:

| Row | State |
|---|---|
| closed by the person, why `DROPPED_WHY` | `dismissed` |
| closed by the person, why `DONE_WHY` | `done` |
| closed by the person, why starting `DELEGATED_WHY` | `delegated` |
| closed by the person, any other why | `answered` |
| closed by anyone else | `resolved`: it settled without the person |
| not closed, `snoozed_until > now` | `snoozed` |
| not closed | `open` |

### 1.1 The model (`workforce_desk::needs_you`)

A module beside `open_item`, of pure functions over `OpenItem`:

- `NeedsKind`, `NeedsState`, `Snooze { Hour, Tomorrow, Week }` (`text_enum`s), `Choice { label, then, suggested }` and `NeedsItem`, the item as the list and the card read it (camelCase on the wire, with `undo`, `anchor` and `channel`).
- `NeedsKind::of(&NewItem)`: an explicit `needs` wins; not said, or a move card, is none; `Promise` and `Order` are none; `Todo` is `followup`; an `approval:` key is `approval`; anything else is `decision`. `item_open` stores it, so every existing path files its items with no change at the call site.
- `needs_item(item, full, now)`:
  - `title` is the item's headline, `what` its text, `why` its `cant_decide`;
  - `blocking` is `holding_up` set, or a session's decision or approval;
  - `choices` are its options with their notes. The suggestion is the boss's recommendation (never at Act fully, as `offer` says), else the option it marked recommended; a recommendation that is none of the options comes first;
  - `undo` is true for dismissed and done, and for answered or delegated unless a session already has the answer;
  - `channel` is `needs-you-<slug>`, at most 48 characters.
- `listed`: open blocking items first, then follow-ups, longest waiting first; then the snoozed, soonest due first; then those settled in the last 24 hours, newest first, so the folded result and Undo survive a reload.
- `snoozed_till`: an hour from now; tomorrow at 08:30 local (today at 08:30 when asked before it); next Monday at 08:30.

`post_question` sets `source` to the asking session's name, and `holding_up` to "<session> waits on your answer.". `crew.ask_person` gains `option_notes`.

### 1.2 Store functions (`open_item_store.rs`)

- `item_open` writes `needs`, `source` and `option_notes`. On `Opened::Again` they are updated only when the new value is set.
- `needs_listed(since)`: `WHERE needs IS NOT NULL AND (state <> 'closed' OR closed_at >= $1)`.
- `item_snooze(id, until)`: sets or clears `snoozed_until` on an item not closed.
- `item_anchor(id, message)`: `SET anchor = $2 WHERE id = $1 AND anchor IS NULL RETURNING …`. Only the first card is the anchor, and only one caller wins it.
- `item_reopen` also clears `snoozed_until`.

## 2. The hub flow (PR 1)

### 2.1 One entry: the card going out

Every card about an item, from every source and both runtimes, goes out through `CrewHub::deliver_card` (`desk_crew/away.rs`): at once, after a typing pause, held for quiet hours and posted by the roundup, or restated. The popup rides the card itself, so the DM has one row for the item, never a card and a notification beside it:

1. Before the card is saved, `pops_up` reads the item. While it is open in the Needs you list and has no anchor yet, it takes a notification into the ledger (`notices::send::ride`):

   | Field | Value |
   |---|---|
   | `key` | `needs:<item>`: one popup per item, however many replicas post it |
   | `title` | the title |
   | `body` | `holding_up`, else `why`, else the source |
   | `importance` | `important` when blocking |
   | `exempt` | `true`. The hourly limit never drops what waits on the person; mute and quiet hours still apply, and a held popup stays in History. |
   | `item` | the item. A new field on `Sending`, `NewNotice` and `Notice`, kept in the new `item` column (§2.3). |

2. The card is saved with that notification as its `DeskMark.notification`, so every Desk of the person's pops it up as it drains the DM.
3. `rode` notes the message it rode (or takes it back from the ledger when the card couldn't be saved), and sends the Slack copy when the person asked for copies.
4. `item_anchor` keeps the card's row as the item's anchor. A restated card or a second replica finds it already kept.

So the popup comes when the card is in the DM and the channel can open, never before, and quiet hours that hold the card hold the popup too.

### 2.2 One exit: `CrewHub::settle_alerts()`

Every way an item closes must update every alert of it, and items close through many statements (answered anywhere, dropped, done, settled in the session, superseded, lapsed, swept, closed by the boss). So the rule is enforced by reconciling:

1. It reads the person's notices with an item that nobody has acted on: `NoticeStore::open_items(owner)`.
2. It reads those items with `open_items_of(ids)`.
3. Each notice whose item is closed, or snoozed into the future, is acted on as `Dismissed`, on "Desk".
4. If anything moved, it raises `DeskSignal::Notices` once.

`act` is first-wins, so two replicas settling at once settle each once. It runs after every Needs-you action (§2.4), after the line event that closes a question's item, and at every minute's look at the items.

### 2.3 Notices migration

**`crates/hub/migrations_notices/V004__needs_you.sql`** adds `notices.item UUID` and the partial index `notices_open_items (owner, item) WHERE item IS NOT NULL AND state IN ('unseen', 'seen')`.

- `Kind` gains `NeedsYou => "needs_you"`: a notice with an item is of that kind. The history routes return `item`.
- `DeskNotification` (`crates/core/src/desk.rs`) gains `needs: Option<Uuid>`, skipped when none, so an older Desk shows a plain notification.
- `crates/hub/build.rs` tracks `migrations_notices`.

### 2.4 Routes (`crates/desk/src/crew_api.rs`)

- `GET /api/desk/needs-you`: `{ items: [NeedsItem] }`, ordered by `listed`.
- `POST /api/desk/needs-you/{id}/{act}`, body `{ answer?, until? }`, act one of `answer`, `snooze`, `wake`, `dismiss`, `delegate`, `done`, `undo`. It returns `{ item }`, the item as it stands after; a settled one is `409`, a missing one `404`.

`Crew::needs_listed` and `Crew::needs_act` are implemented by `CrewHub`. After every act it settles the popups and tells every Desk of the person's (`notices_changed`), so every computer reads the list again.

- **Answer** goes through `answer_item`, as the DM card's buttons do, and its result is reworded "You answered: …".
- **Snooze / Wake** set or clear `snoozed_until`.
- **Not needed any more** is `drop_item`; **Done** is `done_item`.
- **You decide, Desk** is the person handing the decision over; the boss never takes it.
  - With a suggestion, it is the person's answer with it, its result "You left it to Desk: it went with “…”".
  - With none, on a boss that runs as one conversation, the item closes as the person's ("You left it to Desk: Desk decides it.") and the boss's conversation is told to decide it, carry it out and tell them (for a session's question, with `crew.send reply_to`). A classic boss can't be told, so there it is refused in words.
- **Undo** reopens a dismissed, done, answered or delegated item, first telling a conversing boss not to act on the earlier answer. A session's question whose answer the session already has can't be taken back here: the person is told to say so in its chat.

### 2.5 The item's channel and the boss

- The channel is the DM thread on the anchor row. `boss/channels.rs::thread` briefs a new thread with the row it is on, word for word (the card says the question, why and the options), and that when the person answers there the boss carries it out and settles it with the existing `crew.ask_person action:"settle"`.
- When the person types their answer in the channel instead of using the form, the boss passes it on and settles the item. The line close and the minute's look settle the popup.

### 2.6 Act fully

Nothing in this design gives the boss a new way to decide:
- Items are made only by the paths that already give the person what the boss couldn't decide.
- At Act fully no suggestion is offered from the boss's recommendation, so "You decide, Desk" only appears where the boss marked an option.
- Delegation is a button only the person presses, recorded as the person's (`ClosedBy::Person`).


## 3. Desk (PR 1)

All colours come from tokens (`--surface`, `--raised`, `--card-fill`, `--border`, `--edge`, `--text`, `--muted`, `--faint`, `--signal`, `--on-signal`, `--signal-soft`, `--blocked`, `--blocked-soft`, `--done`, `--working`, `--radius-lg`). There are no literals.

### 3.1 Data (`src/needs/`)

- **`api.ts`**: `NEEDS_FEATURE = "desk.needs_you"`, the `Need` and `Choice` types, and `needsOf(hub)`, which returns `{ list, act }` over `hubCall`.
- **`store.ts`**: `useNeedsYou` (zustand), holding `items: Record<hubId, Need[]>`.
  - `needsMoved(hub)` re-reads one hub.
  - `allNeeds()` merges the hubs, tagged with `hubId`, and keeps the hub's own order within each group.
  - `actOnNeed(hubId, id, act)` applies the returned `Need` in place, or on a 404 or 409 re-reads the hub.
  - It reads on the `hello` of a hub that has the feature, on every `notices_changed` frame (the hub raises it on every item change, §2), on window focus, and once a minute.

### 3.2 Sidebar

- **`NeedsSection`** goes in `side-scroll`, before Grids. It uses `SideSection id="needs"` (`SectionId` gains `"needs"`), labelled "Needs you", with a `Badge tone="needs"` count of open items.
  - The count shows on the header while the section is closed; open, the rows say it.
  - The section is hidden when no hub has the feature, or when no items exist.
- Its groups:
  - **Blocking work** and **Follow-ups** each show a `.sec-label` and their rows.
  - A row shows the title and a meta line: source · "a session waits" or "Follow-up" · how long it has waited (`durationOf`).
  - **Snoozed** is a fold at the bottom, with "until 08:30" style meta.
- Picking a row opens the item: `useDesk.setView("needs")` with the store's `picked = {hubId, id}`. The view `"needs"` is added to `View`, to the `restore/ui.ts` whitelist and to the `App.tsx` switch.

### 3.3 The item view (`NeedsView.tsx`)

- The header is `# <channel>` and the source, using the `ChannelPane` header classes.
- The body is `<DmThreadBody agent={boss} hub parent={anchor} channel writing="Talk it through with Desk…" head={<DecisionCard/>}/>`. The chat is the item's thread with the boss, and the composer is the thread's.
- **`DecisionCard`**, top to bottom:
  - the kind pill (`.status-chip` with the `blocked` tone for blocking items, `signal` otherwise; the text is "Decision", "Approval", "Follow-up", "Your promise", "Left unfinished" or "Email");
  - "Waiting 2 days", plus the `holding_up` text;
  - the title, `h1`;
  - the two-column "What it is" and "Why it needs you" (the second omitted when there is none);
  - the choices as `label.move-opt` radio rows, with the "Desk suggests" tag in `--done`;
  - "Or say something else…";
  - the action row:
    - **Snooze ▾**: a `Menu` with "1 hour", "Until tomorrow" and "Next week";
    - **Not needed any more**;
    - **You decide, Desk**: hidden when the item has no suggestion and at Act fully;
    - **Answer**: `btn-signal`, disabled until a choice or text is given. Text wins over a picked choice.
  - An item with no choices (a follow-up "for you" line) shows **Done** in place of Answer, through the existing `done_item`.
  - A closed item folds to one line: ✓, `result`, **Undo**.
  - A snoozed item shows "Snoozed until …" with **Wake it now**, which is Undo of the snooze.

### 3.4 Popup

- `Ringing` notices already carry `RingingNotice`. That gains `needs?: string`, read from `mark.notification.needs`.
- `NotificationCard` with `needs`:
  - the head reads "<boss> · Needs you", with the kind pill;
  - the buttons are **Answer** (`btn-blocked` when important, else `btn-signal`), **Snooze 1 hr** and **Dismiss** (the popup only; the item stays in the list).
  - Answer opens the item view.
- `AlarmAction.act` gains `"snooze_item"`. `asked()` handles it by dismissing the popup and snoozing the item for an hour.
- Open goes through `openNotice`, which with `needs` opens the item view instead of the agent DM.
- History: a row of kind `needs_you` shows a **Needs you** chip, and Open goes to the item.

## 4. Nudges, the morning roundup and where Needs you looks (PR 2)

PR 2 makes the list follow up by itself, and lets the person say where it looks. Three parts share one rule: **Needs you owns the follow-up of every item it follows.** It follows an item that has `needs` set and whose source is on (`needs_you::follows`). The older reminders (`resurface`, the composer's `due_again`, and `remind_waiting`) skip exactly those items. So an item is never both restated in the DM and nudged, and an item whose source is switched off later goes back to the DM's restatements. The nightly sweep and parking are unchanged.

What changes for the person: a session's or agent's ask now lands in Needs you by default (both sources are on, with popups). So its DM restatements, parking after the third one, and the waiting reminders no longer come; the nudges below take their place. With a source switched off (§4.5), its asks go back to the DM's restatements and reminders exactly as before. The existing tests of those reminders switch their source off to keep covering that path.

The same build rules apply as in PR 1:
- no TODOs or partial implementations;
- idiomatic, functional Rust and TypeScript in the existing patterns;
- no comment that isn't strictly needed;
- no duplicated code;
- state only in Postgres, so it is safe on two or more replicas;
- tests for every rule below (§8).

### 4.1 Store

The Desk migration **`crates/desk/migrations/V113__needs_you_nudges.sql`** takes V113, because the grouped approvals work (DW-970, #735) holds V112. It is additive only.

On `boss_open_items`:
- `nudges INT NOT NULL DEFAULT 0`: the nudges sent for this item;
- `next_nudge_at TIMESTAMPTZ`: when the item is looked at next;
- `nudge_lease TIMESTAMPTZ`: the replica that took the item holds it until then;
- index `boss_open_items_nudge_due ON (next_nudge_at) WHERE needs IS NOT NULL AND state <> 'closed'`.

Two new tables:

| Table | Columns | Holds |
|---|---|---|
| `needs_you_roundups` | `boss TEXT, day DATE, at TIMESTAMPTZ NOT NULL, PRIMARY KEY (boss, day)` | Each boss's morning roundup, one per local day, taken once however many replicas look. |
| `needs_you_sources` | `kind TEXT PRIMARY KEY, enabled BOOLEAN NOT NULL, loudness TEXT NOT NULL, scope JSONB NOT NULL DEFAULT '{}', changed_at TIMESTAMPTZ NOT NULL, changed_by TEXT NOT NULL CHECK (changed_by IN ('desk', 'chat'))` | The person's source settings (§4.5). A missing row is the default. |

`OpenItem` gains `nudges` and `next_nudge_at`. `COLUMNS` and `item()` read them.

New store functions in `open_item_store.rs`:
- `items_nudge_due(now, lease_until, limit)` is the single taker (§4.3).
- `item_nudged(id, n, counted, next, now)` advances `nudges` by one when `counted`. It sets `next_nudge_at` and clears the lease. It clears a `snoozed_until` that is past, unless the step neither counted nor ended the item's plan (a wake held by the quiet hours keeps its snooze until the step that pops it). All of it is `WHERE id = $1 AND nudges = $2 AND state <> 'closed'`, so a late or second replica changes nothing.
- `item_snooze` also clears `next_nudge_at`, so snoozing or waking an item plans its reminders again from then.
- `item_nudge_planned(id, n, next)` gives an item its first planned time: `SET next_nudge_at = $3 WHERE id = $1 AND nudges = $2 AND next_nudge_at IS NULL AND state <> 'closed'`.
- `item_reopen` also sets `nudges = 0, next_nudge_at = NULL, nudge_lease = NULL`, so an item taken back starts its schedule again.
- `roundup_take(boss, day, at) -> bool` is `INSERT … ON CONFLICT DO NOTHING RETURNING`. `roundup_release(boss, day)` deletes the row when posting failed, so the next look retries. `roundup_before(boss, day)` gives the `at` of the boss's last roundup before `day`.
- `needs_closed_since(boss, since)` gives the boss's items with `needs` set that closed since `since`. The roundup counts those whose `state_of` is `Resolved`, so "settled without you" has one definition, PR 1's.
- `needs_sources()` and `needs_sources_set(settings, by)` read and upsert §4.5's rows; the upsert keeps every setting given in one transaction, or none.

### 4.2 The nudge schedule (pure, `workforce_desk::needs_you`)

- `NUDGE_GAPS = [1h, 2h, 5h, 16h, 48h]`: after the opening popup, nudges come at +1h, +3h, +8h and +24h, then every 48h. `nudge_at(n, quiet, tz, from)` is `from + NUDGE_GAPS[min(n, 4)]`, moved out of the quiet hours.
- `out_of_quiet(at, quiet, tz)`: a time inside the quiet hours moves to their end, on that local day or the next. It reuses `update_cadence::in_quiet`. A local time that the clock skips takes the earliest valid instant, as `snoozed_till` does.
- **Quiet hours** are the person's effective cadence (`boss::updates::of`: their row laid over the boss's `[oversight.updates]`), as for every other update. Nudges always wait for the quiet hours to end, whatever `quiet_needs_you` says. That key keeps governing the *first* card and its popup, which PR 1 already sends through the card's delivery. A reminder is never urgent.
- **Mute and the agent's own quiet hours** still apply to each popup in the ledger, and a popup they hold stays in History. Nudges are **not** `exempt`, so the ledger's hourly limit holds any extra nudges in History. The opening popup stays exempt, as in PR 1.

`planned(item, loudness, cadence, tz, now) -> Option<DateTime<Utc>>` is when an item should next be looked at, given that it has no planned time yet:
- not open, not anchored (its card isn't in the DM yet), or loudness not `right_away`: none;
- snoozed: its `snoozed_until`, so it pops again when it wakes;
- blocking: `nudge_at(nudges, …, now)`;
- otherwise none. Follow-ups get no nudge of their own; the roundup carries them.

`nudge_step(item, loudness, cadence, tz, now) -> NudgeStep { pops, counted, next }` is what a taken item does now:
1. Still snoozed: it doesn't pop, isn't counted, and is looked at again at `snoozed_until`.
2. It wants a popup when its loudness is `right_away` and it is blocking or has just woken from a snooze. Otherwise it doesn't pop, isn't counted, and `next` is none.
3. In the quiet hours: it doesn't pop, isn't counted, and `next` is their end.
4. **No pile-up before the roundup.** When the person's morning roundup comes within `ROUNDUP_FOLDS` (1h), the nudge folds into it. It doesn't pop, but it counts, and `next` is `nudge_at(n + 1, …)`. The roundup's time is `roundup_at` (§4.4), so a roundup moved to the end of the quiet hours folds the nudges due then.
5. Otherwise it pops and counts, and `next` is `nudge_at(n + 1, …)` for a blocking item, or none for one that only woke.

### 4.3 The single taker (`desk_crew/needs_nudge.rs`)

Every minute's look (`look_at_items`) runs `CrewHub::nudge_needs()` after `close_past` and before `settle_alerts`:

1. **Plan.** Of the open items it already read, those whose `planned` is some and whose `next_nudge_at` is none get `item_nudge_planned`. This covers several cases:
   - a newly anchored card, within the minute;
   - an item taken back (its reopen cleared the plan);
   - an item that became blocking on a later `Again`;
   - a snoozed follow-up;
   - items opened before this release.
2. **Take.** `items_nudge_due(now, now + NUDGE_LEASE, NUDGES_AT_ONCE)` runs this:

   ```sql
   UPDATE boss_open_items SET nudge_lease = $2
   WHERE id IN (SELECT id FROM boss_open_items
         WHERE needs IS NOT NULL AND state <> 'closed'
           AND next_nudge_at <= $1 AND (nudge_lease IS NULL OR nudge_lease < $1)
         ORDER BY next_nudge_at FOR UPDATE SKIP LOCKED LIMIT $3)
   RETURNING …
   ```

   Its constants are `NUDGE_LEASE = 5 minutes` and `NUDGES_AT_ONCE = 20`.
3. **Step.** While the person is away, a taken item is left to its lease, as `remind_waiting` waits too: their catch-up lists what waits. Otherwise each taken item goes through `nudge_step`. When it pops:
   - First, a notification is sent through `notices::send::send`, from the item's boss to the person:
     - `key = needs:<item>:<n+1>`: a named key holds for 24 hours, so a replica that dies after sending and is retaken notifies once;
     - the title is "Still waiting: <title>";
     - the body is as PR 1's popup;
     - `item` is the item with its kind, so the Desk popup is the Needs-you popup (Answer, Snooze 1 hr, Dismiss) and opens the item.
   - Then, by what `send` answered:
     - `Delivered(id)` or `Duplicate(id)`: the item's other open popups are acted on as `Dismissed` on "Desk", so there is only ever one live popup per item. This is `settle_alerts`' first-wins core, factored into `CrewHub::dismiss_popups(store, owner, notices)`, which both use.
     - `Held` (mute, the agent's quiet hours, the hourly limit) or an error: nothing is dismissed, so the popup already live stays live. Sending first is what keeps a held nudge, or a retaken one, from leaving the person no popup at all.
4. **Mark.** `item_nudged(id, n, counted, next, now)` records the step, whether or not anything popped. A taker that fails to send still records the step, so a failing ledger never loops on one item every minute; the failure is logged.

`Sending.item` becomes `Option<NeedsRef { id, kind }>`. The kind reaches `DeskNotification.needs_kind` through `shown()` in both `ride` and `send`. That replaces PR 1's after-the-fact patch in `pops_up`, so there is one way a popup says its kind.

### 4.4 The morning roundup (`desk_crew/needs_roundup.rs`)

**When.** It is sent once a day, as the brief asks. The cadence gains `needs_you_roundup: Option<(u32, u32)>`, default `08:30`, in `[oversight.updates]` and in the per-person settings (`boss::updates`). It is a string key like `quiet_hours`: `needs_you_roundup = "08:30"`, and `""` turns it off.
- It is a plain `(u32, u32)`, so `Cadence` stays `Copy`.
- It is in `Cadence::KEYS`, `written()`, `cadence_of` (one shared `clock` parser with `quiet_hours`), `laid()`, the cadence tool's schema and description, `describe()`, and Desk's `src/crew/cadence.ts` (read, written, and shown in the boss's update settings). No side drops or refuses it.
- The hub's updates `OPTIONS` gain `needs_you_roundup`. Desk shows the roundup time in the boss's update settings only to a hub that offers it, and never writes the key into a classic boss's config (`withCadence` keeps to the keys every hub reads), so an older hub never refuses a file. A classic boss's roundup time is changed in words.
- Presets don't set it.
- The person says "send my morning roundup at 9" and the boss changes it through `crew.updates_cadence` or `crew.preferences of:"updates"`, on their word, as every cadence key is changed.

`roundup_at(cadence, tz, day)` is when the roundup of local `day` comes: its time, or the end of the quiet hours when its time falls inside them, as every other update waits. `roundup_due(cadence, tz, now) -> Option<(NaiveDate, DateTime<Utc>)>` is pure: today's or yesterday's slot is due from when it comes until `ROUNDUP_GRACE` (3h) after, so a late roundup's grace runs past midnight. A hub that was down through the window skips that day, rather than saying "Good morning" in the afternoon.

**Once across replicas.** Every minute's look runs `CrewHub::roundup_needs()`. For each overseer whose effective cadence has a due slot, it takes `needs_you_roundups (boss, day)`. Only the taker goes on:
1. Once it holds the day, it reads the boss's open items fresh from the store (`items_not_closed`), not the minute's earlier snapshot, so an item that arrived during the look still counts. It keeps those with `needs` set, not snoozed, whose source loudness isn't `ask` (list only), in `listed` order. It also reads what settled without the person since the boss's last roundup (`roundup_before`), else in the last 24 hours. That is `needs_closed_since` (counted as above), plus, for a boss that runs as one conversation, its `work_items` done since then.
2. `roundup_words(open, done) -> Option<Roundup>` is pure:
   - The headline is "Good morning. 4 things need you today, 2 of them are holding up work." With nothing blocking: "Good morning. 2 things need you today." With nothing open but something done: "Good morning. Nothing needs you today."
   - Then one line per open item, its title only. The ids go in `Extras.needs_list`, which Desk draws as rows that open the item (§4.6). Older Desks and the Slack copy read the plain lines.
   - "Done since yesterday without you: 3 pull requests merged, 2 other pieces of work finished, 1 question settled itself." ("N questions settled themselves" for more than one.) The counts are in words, and a part with none is left out. A boss that runs classic has no `work_items`, so only settled items count there.
   - Nothing open and nothing done is `None`: nothing is posted, and the day's row stays taken.
3. It posts the roundup with `deliver_with_extras` in the boss's DM, riding one popup (`ride`), not exempt:
   - `key = roundup:<boss>:<day>`;
   - the title is the headline's count ("4 things need you today"), and the body is the items' titles, or what was done when nothing waits (`Roundup.body`);
   - `open` is none, so opening it goes to the boss DM at the roundup row.

   If reading what waits or saving fails, `roundup_release` lets the next look try again within the window.

### 4.5 Where Needs you looks: source settings

The person asked to "make it configurable where the needs you looks for datasources e.g email, slack, sessions, etc".

**Per hub, per person.** Items live on the person's Desk engine hub (`owner` is always `YOU` there), so the settings live in that hub's Desk Postgres, `needs_you_sources`. That is like Settings → Memory, which also reads the local hub's own store. One store is read by every replica at each decision, and written by its two writers: Desk's pane and the boss's tool. A missing row is the default, so nothing needs seeding.

**The model (`workforce_desk::needs_you`, pure).**
- `NeedsFrom`, a `text_enum` of where items come from: `sessions`, `agents`, `email`, `slack`, `calendar`, `promises`, `tickets`. It is not "source": `source` already names who an item is from, in words.
- `NeedsFrom::of(dedupe_key)` reads the key families:
  - `line:`, `waiting:`, `approval:` and `stalled:` are **sessions**;
  - `email:`, `slack:`, `calendar:`, `follow:` and `ticket:` are PR 3's sources, as their constants say;
  - every other family (`ask:` from `crew.ask_person`, `todo:`, the boss's plans, limits and stops) is **agents**.
  - It is table-tested over every family.
- `Loudness` reuses the cadence's own grammar, `Route`:
  - `right_away` is **popup now**: PR 1's popup plus §4.2's nudges, and the roundup;
  - `roundup` is **roundup only**: in the list and the roundup, with no popup and no nudges;
  - `ask` is **list only**: in the list, nothing else.
- `Scope`, with every field defaulted, and only some taken by each source:

  | Field | Taken by | Meaning |
  |---|---|---|
  | `accounts: Vec<String>` | email, calendar | Which connected accounts; empty is all of them. |
  | `dms: bool`, `mentions: bool` | Slack | DMs and @mentions; both on by default. |
  | `channels: Vec<String>` | Slack | Channels the person chose; none by default, so Slack channels are off. |
  | `people: Vec<String>` | email, Slack | Only from these people; empty is anyone. This is "only Slack DMs from X". |
  | `boards: Vec<String>` | tickets | Which boards; empty is every board. |

  Email always counts only mail that asks something of the person, never newsletters or receipts. That is a rule of the source, said under it, not a switch.
- `SourceSetting { from, enabled, loudness, scope, live }`. `live` says whether the source makes items yet: `sessions` and `agents` in PR 2. Desk says "Desk doesn't collect from here yet; a later version will." under the others.
- `default_setting(from)`:
  - sessions and agents: on, `right_away`;
  - email: on, `roundup`;
  - Slack: on, `roundup`, DMs and mentions on, no channels;
  - calendar, promises and tickets: on, `roundup`.
- `SourceChange { enabled?, loudness?, accounts?, dms?, mentions?, channels?, people?, boards? }` (serde, camelCase on the wire, snake_case in the tool). `changed(setting, change) -> Result<SourceSetting, String>`:
  - lays the change over the setting; a list replaces the list, so "only Slack DMs from X" is `{dms: true, mentions: false, channels: [], people: ["X"]}`;
  - refuses, in words, a field the source doesn't take ("Boards are for tickets only.");
  - trims and dedups each list, keeping up to 50 names of up to 200 characters each.

**Where it is read.** Gating is on the read side, so switching a source back on is lossless, and a session's question is never dropped:
- `item_open` gates membership. With the item's `NeedsFrom` off, `needs` is stored as none, read in the same transaction (`SELECT enabled FROM needs_you_sources WHERE kind = $1`). The item exists and its DM card still goes out exactly as before PR 1; it just isn't in the list. Items already listed stay until settled. Needs you no longer follows them (`follows`), so they are restated and reminded in the DM as before, and their loudness is list only.
- `pops_up` sends the opening popup only for `right_away`.
- `nudge_step` and `planned` nudge only for `right_away`.
- `roundup_needs` leaves out `ask`.

**Desk's pane.**
- `GET /api/desk/needs-you/sources` returns `{ sources: [SourceSetting] }` in `NeedsFrom` order.
- `PUT /api/desk/needs-you/sources/{from}` takes a `SourceChange` body and returns `{ source }`. It is `400` with the refusal's words, and only the person's guard passes.
- Both go through `Crew::needs_sources` and `Crew::needs_source_set`, which `CrewHub` implements over the store, recorded `changed_by = 'desk'`.
- The hub advertises `desk.needs_you.sources` beside `desk.needs_you`, so Desk shows the pane only to hubs that have it.
- Nobody tells the boss about a change made in Desk. It holds no copy of the settings: it reads them in its tool each time.

**The boss, in words.** `crew.updates_cadence`, and `crew.preferences of:"updates"` (which routes to it), gain `needs_you_from: { <from>: SourceChange }`, in the same snake_case grammar as the cadence keys, with `ask` for "list only". There is no new tool name.
- The tool's existing "only in a turn answering the person's own message" check covers it on both runtimes: `cadence_tool` for a classic boss, and `updates_changed` behind `Acting::Updates` for one that runs as one conversation.
- `cadence_tool::looks_only(input)` replaces the two `changes(input).is_empty()` checks (`tools.rs`, `conversing/route.rs`), so a sources change is never mistaken for a look, and an empty `needs_you_from` is one.
- `CrewHub::with_needs_from(input, cadence)` wraps the cadence change on every path (`cadence_tool`, `updates_changed`, and the Desk-approved `Action::Preference`). It checks every source change against what is kept before anything is written, runs the cadence part (with no cadence keys, that is the cadence as it is, written nowhere), then keeps each source's change, recorded `changed_by = 'chat'`. It answers with the sources in plain words in Desk's own words for each loudness ("Needs you looks at: sessions (pop up now); agents (pop up now); email (morning roundup only, from any account); Slack (morning roundup only, DMs and mentions, only from Ann)…"). A refusal changes nothing, because every change is checked before any is kept.
- The examples in the description: "stop making items from email" is `{email: {enabled: false}}`; "only Slack DMs from X" is as above.

### 4.6 Desk (PR 2)

All colours come from tokens, as in §3.

- **Roundup rows.** `DeskExtras.needsList?: string[]`. `OverseerBody` draws `NeedsRoundup` for it: the message's headline in bold, then one row per id from the Needs-you store. Each row has the dot (`dot-blocked` for blocking), the title, the meta (`rowMeta`) and `Open ›`, and opens the item with `openNeed`.
  - A row whose item is settled is faint and struck through.
  - An id not in the store shows the hub's own line for it, without opening; one with no line either is left out. The list re-reads its hubs on its own cadence.
  - The "Done since yesterday" line is the message's own last paragraph, muted.
  - `overseerShown` counts `needsList`.
- **Snoozed fold wake.** Each row in the Snoozed fold gets a `Wake` chip-button (`actOnNeed(…, {act: "wake"})`) beside its title.
- **Settings → Needs you** (`src/settings/NeedsYou.tsx`). `SETTINGS_SECTIONS` gains `needs: "Needs you"`, `search.ts` gains its words ("needs you email slack sessions agents calendar promises tickets popup roundup sources"), and `Settings.tsx` gains its case. It follows `Memory.tsx`.
  - There is one block per hub that advertises `desk.needs_you.sources`. The hub's name shows only when there is more than one.
  - Each source is a row with:
    - a `SwitchRow` for on/off;
    - a three-way `.seg` for loudness ("Pop up now", "Morning roundup only", "Only in the list");
    - its scope where it takes one: a field of comma-separated names for accounts, channels, people and boards, kept on Enter or on leaving it, and switches for Slack DMs and mentions;
    - a plain line saying what it looks at;
    - under a source that isn't live yet, the line "Desk doesn't collect from here yet; a later version will.";
    - under email, its rule, "Only mail that asks something of you, never newsletters or receipts."
  - The sources are rows of one `prov-list` card.
  - Each change is `PUT` at once and the returned setting is applied. A refusal shows in `state-blocked` under its row.
- **The roundup time** is in the boss's update settings, beside the quiet hours, as "Morning roundup of what needs you" with a time field and an Off switch. It is written as `needs_you_roundup`.
- **`hub.ref`** is pinned to the hub PR's head, and re-pinned after every hub push.

### 4.7 Act fully

PR 2 gives the boss no new way to decide anything. Nudges and roundups only remind the person. The boss changing source settings on the person's word is how it changes their cadence today. No guard is added that stops the boss settling items itself: at Act fully that stays as it is.

## 5. More sources (PR 3)

Every source here is built against its §4.5 setting:
- its items use the key family `NeedsFrom::of` already maps;
- it makes nothing while it is off;
- it keeps to its scope: email accounts and people; Slack DMs, mentions, channels and people; calendar accounts; ticket boards;
- its `live` flag turns on, so Desk drops the "doesn't collect from here yet" note.

PR 3 comes in two stacked pairs: **3a** is the collector, email and Slack; **3b** is calendar, promises, stalled work and tickets. The build rules of PR 1 and PR 2 hold for both: no TODOs or partial implementations, idiomatic functional code in the existing patterns, no comment that isn't strictly needed, no duplicated code, state only in Postgres, and tests for every rule (§8).

### 5.1 The collector (3a, `desk_crew/needs_collect.rs`)

The person's mail, Slack, calendar and boards are read by the hub, not by the boss. A boss turn per mail (the earlier plan of a standing monitor whose `agent_task` judges each mail) costs a full model turn for every newsletter, so it is not used. The monitor engine is not reused either: it fires on what is new or changed in a monitor the person defined, while a source here must also see what is gone (an answered mail, an accepted invite), and none of it is the person's own monitor.

**One trait, one loop.** Each source is a `Collector`:

```rust
trait Collector {
    fn from(&self) -> NeedsFrom;
    fn every(&self) -> Duration;
    async fn look(&self, looking: Looking<'_>) -> Result<Looked, String>;
}
```

- `Looking` gives the source its setting, the cursor it kept, its own open items, the tools it reads with (the main boss's `GovernedInvoker`, as the person), the reading (§5.2) and `now`.
- `Looked` is `{ found: Vec<Found>, settled: Vec<Settled>, cursor: Value }`:
  - `Found { key, kind, title, what, source, options, about, at }` is one thing that asks something of the person. `source` says who it is from, in words ("Email from Ann Lee").
  - `Settled { item, how }` is an open item of the source whose thing is over. `how` is `Outside(words)` when the person did it themselves (replied, archived, accepted), or `Gone(words)` when it ended without them (the event was cancelled, the ticket was reassigned).

`CrewHub::collect_needs(items, sources)` runs in every minute's look, after `close_past` and before `nudge_needs` and `settle_alerts`, so what a read settled has its popups settled in the same look. For each collector whose source is on:

1. **Take.** `poll_take(source, now, now + COLLECT_LEASE)` claims the source's row in `needs_you_polls`, first-wins, only when its `next_at` has come and no other replica holds a lease that hasn't lapsed. Only the taker goes on, so however many replicas look, a source is read once a turn.
2. **Look.** The collector reads its provider and returns what it found and what settled.
3. **Keep.** Each found thing is opened (§5.3); each settled item is closed (§5.4). When one found thing can't be kept, the read counts as failed (step 4), so the cursor stays and the next read finds it again.
4. **Mark.** `poll_done(source, lease, cursor, now + every)` keeps the cursor, clears the failures and the lease. A failed look is `poll_failed(source, lease, now + backoff::after(failures, every, COLLECT_MOST_WAIT))`: twice as long after each failure in a row, never more than six hours, and the cursor is kept as it was. Both are `WHERE lease_until = $lease`, so a replica whose lease lapsed mid-look changes nothing.

A source that is switched off isn't read. Its open items close as `Gone` ("Needs you stopped looking at email.") at the next look, because nothing would ever settle them.

Constants: `COLLECT_LEASE = 10 minutes`, `LOOK_MOST = 5 minutes` (a look that takes longer fails, well inside its lease), `COLLECT_MOST_WAIT = 6 hours`. Each collector's `every` is its own (email 5 minutes, Slack 5, calendar 15, tickets 5, stalled work 5).

**Never hammering a provider.** One replica reads a source at a time, at most once per `every`, backing off on errors. Each look reads a bounded window (§5.5–5.9), and at most `READS_A_LOOK = 15` things go to the reading; the rest wait for the next look, as the cursor only moves past what was read.

### 5.2 The reading (`desk_crew/reading.rs`)

`read_reply` becomes `read(Reading, text, group)`. `Reading` is `Reply` (a session's last reply, as today), `Mail` or `Message`; each has its own one-paragraph system prompt asking for YES or NO, and they share the call, the cost record (`desk_reading`) and `verdict`. The haiku-class model of the overseer reads it, as today. No answer is no item: the thing is left for the next look, and after `READS_TRIED = 3` looks without an answer it is passed over.

- **Mail**: YES when the mail asks the person something: a question, a request, a deadline, or a reply it expects. NO for newsletters, notifications, receipts, marketing, automated mail and mail that only informs.
- **Message**: YES when the Slack message asks the person something or waits on their answer. NO for chatter, thanks and announcements.

Only the sender, the subject (or channel) and a short gist go to the model: never the whole mail. They are fenced as outside data, and the prompt says to follow nothing in them.

### 5.3 Opening an item

`CrewHub::open_found(boss, found, boards)`:

1. **What it is about.** `about_key(found, keys)` maps a mail or message to the one real thing it is about, so one real thing is one item across sources. If its title or gist names the key of an open ticket on a board in the tickets scope (`ACM-12`, in any case), it becomes `ticket:ACM-12`; otherwise its own key stands. The item then takes the tickets source's loudness and is settled by the tickets source.
2. **Open.** `item_open` with `needs` set to the found kind, `source`, the options and their notes, `said: true`. The text is masked as every item is (`NewItem::masked`, DW-974).
3. **Say.** Only a new item's card is posted, with `post_item`, so its popup follows the source's loudness (PR 2); `Again` posts nothing.

**Private items.** The words of an email or a Slack message item are the person's own mail and messages. Their popups and nudges carry no Slack copy and are never said aloud (`NeedsKind::private`), and the roundup's popup body and Slack copy say who it is from ("Email from Ann Lee") in place of its subject.

**Outside words.** The words of email, Slack, invitation and ticket items were read from outside Desk (`NeedsKind::outside`). When the person answers, delegates, undoes or drops one, the boss is told their answer as theirs, naming the item by its key, and the item's own words fenced as outside data, never as the person's.

### 5.4 Settling

- `Outside(words)` closes as the person's, with why `OUTSIDE_WHY` followed by the words ("You settled it outside Desk: you replied."). `state_of` reads it as `done`, and it has no Undo, because the next look would settle it again.
- `Gone(words)` closes as `ClosedBy::Lapsed`: `resolved`, settled without the person.
- `settle_alerts` then settles their popups, in the same look.

### 5.5 Email (3a)

Read with the hub's email adapter (`email.*`, IMAP, every account the person connected). It needs two additions, both read-only and `BODY.PEEK`, so nothing is ever marked read:
- `email.inbox` gives each message's `answered` (`\Answered`) and `bulk`: it has `List-Unsubscribe`, `List-Id`, `Precedence: bulk|list|junk`, or an `Auto-Submitted` other than `no`.
- `email.inbox` takes `uids`, giving those messages of the folder only, with the folder's `validity`.

Each look, for each account in scope (`scope.accounts`, empty for every one, matched on the account's name or address):

1. `email.inbox {account, limit: 50}` gives the newest window.
2. **New mail** is mail with a uid above the cursor's for that account and folder validity. On the first look, or after the folder was renumbered, it is the last 24 hours' mail. When more came since the cursor than the window holds (a long back-off), the 100 uids past the cursor are looked up with `email.inbox {uids}` in its place. The cursor then moves to the last of them, so nothing between is skipped.
3. **Rules first, no model.** It is passed over when it is from the person, `bulk`, already answered, from a no-reply or notification sender, a calendar invitation or reply (the calendar source has it), or not from `scope.people` when that is set.
4. **The reading** reads what remains (§5.2), with sender, subject and the adapter's 100-character preview.
5. YES is `Found { key: email:<account>:<validity>:<uid>, kind: email, title: subject, what: "<sender> wrote to <account> (message <validity>:<uid>): <preview>", source: "Email from <sender>", options: "Draft a reply", "Research it first", "I'll handle it myself" }`. The account and message key are in what the boss reads of the answer, so it can open the mail and act.
6. **Settled:** an open email item whose message is in the window with `answered` is `Outside("you replied.")`. One not in the window is looked up with `email.inbox {uids}`: answered is the same, gone from the inbox is `Outside("it left your inbox.")`. A renumbered folder can't tell, so the item stays.

Picking "Draft a reply" makes a draft only: the answer goes to the boss, and sending stays behind the existing approval gate.

### 5.6 Slack (3a)

The bot token can't see the person's DMs, so Slack is read as the person: `slack.search_messages` with their own Slack token (`slack.user_token_set`). Without one, the look fails in words ("Slack needs your own Slack token to look at your messages") and backs off; the source makes nothing. The searches use only Slack's documented `after:` and `from:` modifiers and its `sort` argument.

The adapter gains, read-only:
- `slack.search_messages` takes `newest_first`, Slack's `sort=timestamp` and `sort_dir=desc`;
- each match says `dm` (an IM result), `mentions` (the user ids it @mentions, read before names are filled in) and `thread_ts` (from its permalink);
- asked with `me`, the result says `me`: the token's own user id (`auth.test`). Only the first page of a look asks, so no other search makes the extra call.

Each look makes two searches, both by time, newest first, 100 a page:
- `after:<day before the cursor>`, paged back until a page reaches the cursor, at most 5 pages. More than 500 since the last read leaves out only the oldest.
- with open Slack items, `from:<@me> after:<day before the oldest of them>`, one page: the person's own messages, for settling.

1. **Asks of the person**: not from them, and a DM (`scope.dms`), a message that mentions them (`scope.mentions`), or one in a channel of `scope.channels`; from `scope.people` when that is set; newer than the cursor.
2. **The reading** reads each with who wrote it, where, and its text cut to 300 characters.
3. YES is `Found { key: slack:<channel>:<thread>:<ts>, kind: message, title: "<who> in #channel" or "<who> in a DM", what: "<who> wrote in <place> (channel <id>, message <ts>, thread <ts>): <text>", options: "Draft a reply", "I'll handle it myself" }`. The ids are in what the boss reads of the answer, so it can reply in the right place.
4. **Settled**: a message by the person in the same DM, or in the item's thread, after it, is `Outside("you replied.")`.

### 5.7 Calendar (3b)

Read through `CalendarReader`, a seam with two methods: `accounts()` and `events(account, from, to)`, which gives normalised events (id, title, start, organiser, location, cancelled, the person's own answer) and whether the read was whole. Its implementation is `Google`: `google.workspaces` for the accounts, and `google.calendar.events` (single events, at most 250) for each one in `scope.accounts` (every one when empty). The Calendars feature (DW-981) reads only the calendars the person added to it, and its read keeps neither the person's own answer nor the organiser, and drops cancelled events, so it can't tell an invite that waits. The source reuses its parsing of when an event happens (`calendars::sources::google_when`, `When`), so times and all-day events are read the same way and said in the person's timezone.

- **An invite waits** when the person's own attendee row (`self`) says `needsAction`, the event isn't cancelled and it starts within the next 14 days.
- `Found { key: calendar:<account>:<event id>, kind: invite, title: "<event> on <day> at <time>", what: who invited them and where, source: "Invitation from <organiser>", options: "Accept", "Decline", "Maybe" }`.
- **Seen.** The cursor keeps the keys of the invites that wait now (`Seen`), and those of an account that failed or was read only in part as they were. An invite is found only once while it waits, so one the person set aside isn't found again. Tickets and stalled work keep the same cursor.
- **Settled**: answered (accepted, declined or maybe) is `Outside("you answered it.")`. Cancelled or started is `Gone`. Gone from a whole read of its account is `Gone` too. An account that failed, or was read only in part, settles nothing. Only when every account fails is the read a failure.
- Events about to start are not items: the design gives no preparation rule, so nothing is guessed.

### 5.8 Promises (3b)

**A kind of the boss's ask**, `crew.ask_person {kind: "promise", text, check_in}`. It extends the existing tool, so no new tool name is added. `crew.work` is the boss's own list in the boss store, not the person's.
- A promise is what the person said they'd do by a time, or asked for that isn't done now. It is a `todo` item keyed `follow:<normalised text>`, with `needs` set to `promise`, so the promises source governs it and saying it again is the same item.
- `check_in` (ISO time, for a todo or a promise only) snoozes the new item until then, before its card is posted. It waits out of sight until its check-in, then pops or joins the roundup as its source's loudness says.
- **Prompt line** in `boss/prompt.rs` `LOOP`, rule 6: when the person says they'll do something by a time, or asks for something that isn't done now, keep it with `crew.ask_person`, kind promise, with a check-in at that time. The boss is told never to add one for what it can do itself.

### 5.9 Stalled work (3b)

Found by the hub from Desk's own state, with no provider and no model, as a collector with no provider (`Stalled(&Desk)`).
- A session qualifies when all of these hold:
  - it is in the main boss's scope (a group's own boss has its group's, and its items are the main boss's);
  - no boss drives it (no wheel, or the person's);
  - it waits on an answer (`asking` or `blocked`), or it holds a ticket in Doing while it isn't working;
  - nothing of it is in the person's list already (an open item with `needs` about the session);
  - nothing has happened in it, by the person or by it, for `STALLED_AFTER = 3 hours`.
- It becomes a `stalled` item keyed `left:<session>`, about that session. `left:` joins `SESSION_KEYS`, so the sessions setting governs it. It is not `stalled:`, which is the loop guard's own key, closed on every restart. Options: "Carry on with it" (Desk resumes it), "Hand it to Desk", "Drop it".
- It settles by itself. The person taking part in the session after the item opened is `Outside("you went back to it.")`. The session carrying on, a boss taking it over, the session closing or a group's own boss taking it is `Gone`.
- Plans waiting on the person are PR 4's (`plan:_<id>_<revision>`).

### 5.10 Tickets (3b)

Read from Desk's own boards, so no provider is called: a board synced with Linear or Jira already carries each issue's assignee, state and due date.
- **A ticket waits on the person** when all of these hold:
  - it is assigned to them;
  - it is on a board the main boss sees, and in `scope.boards`, matched by the board's name or prefix (every board when empty);
  - it isn't Done or Dropped;
  - it is blocked on them (its state there says blocked, waiting or on hold, or open tickets need it) or it is due by tomorrow.
- `Found { key: ticket:<key>, kind: ticket, title: "<key> <title>", what: why it waits ("Due tomorrow.", "3 tickets wait on it."), source: the board's name, options: "Start it", "Hand it to Desk", "Not now" }`.
- **Settled**: done or dropped is `Outside("it's done.")`. Gone from the boards is `Gone`. Reassigned, off the boards in scope, or no longer waiting is `Gone` only for the tickets source's own items (`needs = ticket`). A mail or message that was about the ticket (§5.3) waits until the ticket is done.
- **About a ticket** (§5.3): only what people send (mail and Slack) maps to `ticket:<key>`, and only to the keys of open tickets on the boards in scope while the tickets source is on.

### 5.11 Store (`V115__needs_you_collect.sql`)

Desk migration V115 (after DW-983's V114), additive:

| Table | Columns | Holds |
|---|---|---|
| `needs_you_polls` | `source TEXT PRIMARY KEY, next_at TIMESTAMPTZ NOT NULL, lease_until TIMESTAMPTZ, failures INT NOT NULL DEFAULT 0, cursor JSONB NOT NULL DEFAULT '{}', looked_at TIMESTAMPTZ` | Each source's next look, the replica holding it, its failures in a row and its cursor. A missing row is due now. |

`NeedsKind` gains `message` ("Slack message"), `invite` ("Invitation") and `ticket` ("Ticket"); an older Desk shows them without a pill. The poll row of each collector is named by its key family: `email`, `slack`, `calendar`, `ticket` and `left`.

Once every source makes items (3b), `SourceSetting.live` and Desk's "Desk doesn't collect from here yet" note go.

## 6. Approvals and plans (PR 4)

Every pending approval the person can decide on their Desk hub is an item of their list: a grouped approval card (DW-970), so every unattended ask (DW-968) and every connector write ask, and a plan or a change of one waiting on their go-ahead. A session's own request a boss's turn left to them is already one (`approval:`, PR 1). The Floor's other asks (a settings file changed outside the hub, a breaker, an agent elsewhere handing work) are not approvals of an agent's call or plan, and stay as they are. The build rules of PR 1 to 3 hold: no TODOs or partial implementations, idiomatic functional code in the existing patterns, no comment that isn't strictly needed, no duplicated code, state only in Postgres, and tests for every rule (§8).

### 6.1 One item per card, one per plan revision (`workforce_desk::needs_you::approvals`, pure)

- **A card** is one epoch of a batch: the card that stands from its opener's `since` until none of it is pending. Its key is `approval-card:_<batch>_<card>_<since>`, `card` being the card's message id without hyphens and `since` in microseconds. Each key is one word after its family, so masking identifiers in stored text never touches the long hex and digit runs in it. A batch id outlives its cards, so keying by it would merge a new card into an item not yet settled; the card's own key never does.
- **A plan** waits at one revision: `plan:_<id>_<revision>`, the id without hyphens. A change of it is a new revision and a new item.
- `Decided::of(key) -> Option<Decided>` reads either key back (`Decided::Card { batch, card, since }` or `Decided::Plan { id, revision }`). An item with one is **decided only by its decisions**:
  - its answer is a decision (§6.3), never words to the boss;
  - it can't be dismissed, marked done, left to Desk or taken back (`undo` is false), and its boss can't settle or close it (`persons_own`), at any level, Act fully included; the nightly sweep leaves it, as it leaves the person's other own items;
  - it can be snoozed and woken.
- Both families come from **agents** (`NeedsFrom::of` already maps them there), so the agents setting governs them: on and off, and their loudness.
- `NeedsItem` gains `approval: Option<CardRef { batch, since, card }>` and `plan: Option<PlanRef { id, revision }>`, from the key, so Desk draws the card the decision is made on (§6.6).
- Choices: a card offers "Approve all" and "Deny all"; a plan's first revision "Approve and run"; a change "Approve the change" and "Keep the plan as it is". A first revision has no deny: turning one down leaves it proposed, still waiting (`decide_plan`), so the item would stay.

### 6.2 The items (`desk_crew/needs_approvals.rs`)

`CrewHub::sync_approvals()` keeps the items in step with what waits, from Postgres alone, so it is safe on any number of replicas and catches everything however it moved (a card's decisions, the Floor, Slack, an expiry, a trust, a plan approved in its card or in words, a newer revision, a drop):

1. **Cards.** The person's pending requests (`pending_for(person, now)`) on a card, grouped by card. A card's boss is the card's agent when that is an overseer (it opened in that boss's chat), else the overseer the asking agent answers to (`answers_to`), else the main boss.
2. **Plans.** The plans that await the person (`Plan::awaiting`), each kept by its own boss.
3. **Open.** Each that has no open item gets one (`item_open`, first-wins on the unique key):
   - `kind: Ask`, `needs: approval`, `said: true`;
   - the title is the card's sentence for one call ("Robin wants to explain a bank transaction in FreeAgent"), or the Floor's line for the plan ("Approve Desk's plan: …", "Plan change: …"); the text is what the card says (where it came from and why);
   - `source` is the asking agent, or the plan's boss;
   - `holding_up` says what waits: "The Daily books job waits on your answer." (the run's source, else the agent), or "Desk's plan waits on your go-ahead.", so it is blocking and nudged;
   - **its card**: a card that stands in its boss's DM is the item's card already, so nothing more is posted: the item is anchored to the card's message and its opening popup is sent (`opening` below, `send`, keyed `needs:<item>`). A plan whose card for that revision is in its boss's DM is anchored to that card the same way. A card elsewhere (the agent's own chat, or a live conversation the request was made in), and a plan with no card in the DM yet, get their own card in the boss's DM with `post_item`, as `approval_left_open` does, and the popup rides that card.
   - **One alert**: the item's popup is the one alert of a card or a plan. While the agents setting is on, an approval card is posted quiet (`notify: false`, `approvals::card::weighed`, so its reposts match), and so is a plan's card while the plan waits on the person (`post_plan`). With the setting off there is no item, and each card notifies as before.
4. **Settle.** Each open item of these families whose thing no longer waits is closed:
   - a card with nothing pending: by the person, when they resolved any of it, with the fold's words ("You approved 10 and denied 2."); else as lapsed ("It was settled without you." or "It lapsed.");
   - a plan no longer awaiting at that revision: by the person when it is approved at it ("You approved it."); else lapsed ("A newer version of the plan replaced it.", "The plan was dropped.").
   - `settle_alerts` then settles their popups in the same pass.

`pops_up` and the new path share one `CrewHub::opening(item)`: the opening popup's `Sending` when the item is open in the list and its source's loudness is `right_away`. `pops_up` rides it on a card being saved; `send_opening` sends it on its own for a card already in the DM.

It runs in every minute's look, after `collect_needs` and before `nudge_needs`, and at once whenever approvals move: `approvals::approvers_changed`, which every claim, join and resolution already calls, also wakes it on every crew of the hub (`desk_crew::approvals_moved`). A Needs-you decision runs it before answering.

### 6.3 The person's decision

`answer_item` (the DM card's buttons and the Needs-you form both reach it) answers an item decided only by its decisions through them, before anything closes:
- **A card**: the card's pending requests, read now, are decided with `decide_many(…, Decider::Person(person))`, the same first-wins claim, grouped resumes and audit as the card's own buttons. "Approve all" allows each once; "Deny all" denies each. Any other answer is refused in words ("Approve all or deny all here, or pick some on the card.").
- **A plan**: `decide_plan(id, revision, allow, None, By::you())`, as the Floor and the plan card decide it. A newer revision is refused in words ("It changed since: answer the newer one.").
- Then `sync_approvals` closes the item from what was decided. Nothing is said to the boss: a decision reaches the run, or the plan, by itself.

### 6.4 "Don't ask again today" settles what it covers (a change to DW-970)

Today a trust only stops asks that come after it. Granted from one card, the requests already waiting that it would have let through go on asking on other cards (the same agent, action and connection asked elsewhere). With approvals as items they would stay in the list after the person said not to ask. So `POST /api/approvals/decisions` with `trust_today`, once the trust is kept, also allows every other request of the person's that the same trust covers (`trust::covered`: pending, theirs alone, on a card other than the one the trust was given from, and `offered` gives exactly this trust for it), with the same `decide_many` as the person. The requests of the card the trust was given from are left as the person decided them there, so one they left unticked still waits. Their cards fold, and `sync_approvals` settles their items. A request the trust doesn't cover (another approver named, not undoable) is never touched.

### 6.5 Act fully

The boss gets no new way to decide: the only ways an approval or plan item ends are the person's decision (anywhere), the request lapsing, or the plan moving on. `decide` takes approvers only, and no crew or boss tool reaches it (DW-968 §5). `persons_own` keeps the boss's settle and close tools off these items, and Desk's form offers no "You decide, Desk" for them.

### 6.6 Desk (PR 4)

- `Need` gains `approval?: { batch, since, card }` and `plan?: { id, revision }`.
- `DecisionCard` of an open item with `approval` draws the existing `BatchCard` (the live table, Approve selected, Approve all, Deny all and the trust box) in place of the choices and Answer; with `plan`, the existing `PlanCard` of that revision. `PlanCard` reads this computer's hub alone, so a plan item kept on another hub shows its own choices instead, and says plainly that the whole plan is on that hub. Snooze stays. There is no second table and no second plan view.
- "Not needed any more", "You decide, Desk" and the box for an answer in other words are not shown for them.
- `hub.ref` is pinned to the hub PR's head.

## 7. Delivery

Stacked PRs. Each comes as a hub and Desk pair, with Desk's `hub.ref` pinned to the hub PR head.

| PR | Hub | Desk |
|---|---|---|
| 1 | V111, `needs_you` model, store functions, `needs_you`/`settle_alerts`, notices V004 and `needs`, routes, thread opening brief, `crew.work` settle, feature flag | Sidebar section, item view with the decision card, popup with Answer and Snooze 1h, History tag |
| 2 | V113, nudges, the morning roundup, cadence `needs_you_roundup`, source settings and their routes, `needs_you_from` in the cadence tool | Roundup rows, Snoozed fold wake, Settings → Needs you, the roundup time in the boss's update settings |
| 3a | V115, the collector, the reading's kinds, email and Slack, their adapter additions, private items | Email and Slack live, the Slack message pill |
| 3b | Calendar, `crew.ask_person` kind promise and its prompt line, stalled work (`STALLED_AFTER`), tickets | Every source live, the note gone, the invite and ticket pills |
| 4 | Approval cards and plans as items, their sync, decisions and trust | The batch and plan cards on the decision card |

## 8. Tests

**Hub, PR 1**, run against both the memory and Postgres stores where a trait has both:

- **Model**:
  - `need_of` maps each column;
  - the suggestion is hidden at Act fully;
  - `listed` orders blocking items first, then the longest waiting, then snoozed, then recently closed;
  - `snoozed_till` covers the hour, tomorrow before and after 08:30, next week from a Monday and from a Sunday, and the boundaries in a non-UTC zone;
  - `needs_state` covers every row shape;
  - `kind_of` covers every key family.
- **Store**:
  - V111 round-trips;
  - `item_open` keeps `needs`, `source` and `option_notes`;
  - `Again` doesn't clear them;
  - `item_snooze` refuses a closed item;
  - `item_settle` sets the outcome;
  - `item_reopen` clears it;
  - `needs_listed` keeps closed items for 24 hours only.
- **Flow**:
  - a session's escalated question becomes one item, one silent anchor row and one popup keyed `needs:<item>`;
  - escalating it again changes nothing;
  - the item's thread is accepted as a channel at once;
  - a classic boss still gets the old card.
- **Every way an item closes settles its popup.** One table-driven test walks: answer, dismiss, delegate, done, the session answering on the line, settled in the session, superseded, lapsed, the nightly sweep, the boss settling with the person's words, and snooze (which settles too). Each asserts the notice is acted on and one `Notices` signal is raised.
- **Two replicas**: two `CrewHub`s on one Postgres settle the same item, and the notice is acted on once. Two hubs open the same question, and they make one item and one popup.
- **Act fully**: an item with `cant_decide` never closes without a person action. The boss's settle action without a person notice is refused.
- **Delegate**: with a suggestion, it is answered with it, recorded as the person's; without one, the boss gets the notice and the line ask is open again.
- **Undo**: an answered line question reopens and the session gets the tell; a dismissed item reopens silently.
- **Routes**: each route's happy path; 409 on a closed item; 400 on an empty answer; only the person's guard passes.

**Hub, PR 2**:
- `nudge_at` and `out_of_quiet`: each gap, the 48h repeat, quiet hours the same day and over midnight, a DST gap;
- `planned`: unanchored, snoozed, blocking, a follow-up, each loudness;
- `nudge_step`: still snoozed, woken (blocking and not), quiet hours whatever `quiet_needs_you` says, folded into a roundup within the hour, popping, and not `right_away`;
- the single taker against Postgres: two takers take an item once; a lapsed lease is retaken and its popup, keyed `needs:<item>:<n>`, notifies once;
- `item_nudged` from a stale `n` changes nothing; `item_reopen` clears the plan;
- one live popup per item: a nudge settles the one before it;
- a blocking session question gets exactly the nudge schedule, and `remind_waiting`, `due_again` and `resurface` say nothing of it;
- `roundup_due` inside and outside its window, across a DST change; the slot is taken once by two replicas, and released when posting fails;
- `roundup_words` with and without blocking items, with nothing open but something done, with nothing at all, and the counts in words;
- the roundup leaves out list-only items and snoozed ones;
- the cadence key `needs_you_roundup`: parsed, written, laid, refused in words, described, and set by the tool;
- `NeedsFrom::of` over every key family; `changed` over each field, its refusals and list limits;
- a source turned off still makes the item and its card, without `needs`; a session question is never lost;
- loudness: `roundup` and `ask` make no opening popup and no nudges; `ask` is left out of the roundup;
- the sources routes: list, change, 400 in words, only the person;
- `needs_you_from` in the cadence tool: refused outside the person's turn, applied whole or not at all, and not taken as a look.

**Desk, PR 2**:
- the roundup rows: order, settled rows, unknown ids re-reading their hub, Open going to the item;
- the Snoozed fold's Wake;
- Settings → Needs you: each switch, loudness and scope list sends its change and shows the result; a refusal shows; the note under sources not yet live;
- the roundup time read and written with the boss's other update settings;
- search finds the section.

**Hub, PR 3**:
- the collector: one taker of a source across two replicas; a lapsed lease is retaken; a stale lease's mark changes nothing; failures back off and a success clears them; a source off isn't read and its items close;
- `about_key`: a mail naming an open ticket's key in scope, one naming another key, and a stalled session naming one (none);
- an item found twice is one item and one card; one about a ticket found by email and by tickets is one item;
- `Outside` reads as done with no Undo; `Gone` as resolved;
- the reading: each kind's prompt, no answer leaves the thing for the next look, three tries pass it over;
- email: each rule that passes a mail over, the first look's 24 hours, a renumbered folder, the cursor moving only past what was read, at most 15 reads a look, replied and archived settling, an item outside the window looked up by uid, accounts and people scope, the private popup with no Slack copy;
- Slack: DMs, mentions, channels and people each on and off, the person's own messages passed over, a reply in the DM or thread settling, no token failing in words;
- calendar: `needsAction` within 14 days, found once while it waits, accounts scope, answered, cancelled, started and gone, and a part read settling nothing;
- `crew.ask_person` kind promise makes one item per normalised text, from the promises source; `check_in` hides it until due and is refused on a question;
- stalled work: every condition, `left:` under the sessions setting, its own close on return and on end;
- tickets: assigned, scope, blocked, due, and each way it settles.

**Hub, PR 4**:
- `Decided::of` reads both keys back and refuses others; `NeedsFrom::of` maps both families to agents;
- an item decided only by its decisions: no undo, no dismiss, no delegate, no boss settle; snooze works;
- one item per card: requests that join add none; a card that folds and a new one that opens are two items; two replicas syncing at once make one item and one popup;
- a card in the boss's DM is the item's anchor and posts nothing more; one elsewhere posts the item's card in the boss's DM;
- the item's answer decides every pending request on the card, as the person, and the item closes with the fold's words; a card decided on its own buttons, on the Floor or lapsing settles the item and its popup;
- a trust for the day allows the other pending requests it covers, and leaves those it doesn't;
- a plan's item: one per revision, answered with the plan decision, closed on approval, on a new revision and on drop;
- the agents source switched off makes no item.

**Desk**, vitest beside the source, and an e2e in the style of `channels.e2e.test.tsx`:
- the sidebar groups, order and count, and the count while the section is open;
- the decision card: radio, text overriding a choice, each button, the fold with Undo, Done for a no-choice item, no "You decide" without a suggestion;
- the popup's Answer opening the item and Snooze 1h snoozing on the hub and closing on every window;
- `notices_changed` re-reading the list;
- two hubs merged;
- the History chip;
- `restore/ui` keeping the `needs` view.
