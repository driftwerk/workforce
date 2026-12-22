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
| `needs` | `TEXT` NULL | The Needs-you kind: `decision`, `approval`, `follow_up`, `promise`, `stalled` or `email`. NULL means the item does not wait on the person (the boss's own promises and orders, the watcher's raised marks). |
| `source` | `TEXT` NULL | Who it is from, in words: "the erasure session · Claude Code", "your chat at 06:40", "your inbox". |
| `option_notes` | `JSONB NOT NULL DEFAULT '{}'` | What happens if each option is picked, keyed by the option's label. It sits beside `options` so every existing reader is unchanged. |
| `snoozed_until` | `TIMESTAMPTZ` NULL | Snoozed until then. It is hub state, so every Mac and every nudge honours it. |
| `outcome` | `TEXT` NULL | Set as the item closes: `answered`, `dismissed`, `delegated` or `resolved`. |
| `result` | `TEXT` NULL | The one-line result the folded card shows: "You chose “Erase straight away”. Desk passed it on." |

Index: `boss_open_items_needs ON boss_open_items (needs, state) WHERE needs IS NOT NULL`.

The item's state as Needs you reads it is a pure function `needs_state(item, now)`:

| Row | State |
|---|---|
| open or parked, `snoozed_until > now` | `snoozed` |
| open or parked | `open` |
| closed, `outcome` set | that outcome |
| closed by session, boss, superseded or lapsed, no outcome | `resolved`: it resolved by itself |
| closed by the person, no outcome | `answered` |

### 1.1 The model (`workforce_desk::needs_you`)

A new module beside `open_item`. It contains only pure functions over `OpenItem`; there are no new store types.

```rust
text_enum!(NeedsKind { Decision => "decision", Approval => "approval", FollowUp => "follow_up",
                       Promise => "promise", Stalled => "stalled", Email => "email" });
text_enum!(Outcome { Answered => "answered", Dismissed => "dismissed",
                     Delegated => "delegated", Resolved => "resolved" });
text_enum!(NeedsState { Open => "open", Snoozed => "snoozed", Answered => "answered",
                        Dismissed => "dismissed", Delegated => "delegated", Resolved => "resolved" });

pub struct Choice { pub label: String, pub then: Option<String>, pub suggested: bool }

pub struct Need {                     // what the list and the card read, camelCase on the wire
    pub id: Uuid, pub boss: String, pub kind: NeedsKind, pub state: NeedsState,
    pub blocking: bool, pub title: String, pub what: String, pub why: Option<String>,
    pub holding_up: Option<String>, pub source: Option<String>, pub since: DateTime<Utc>,
    pub choices: Vec<Choice>, pub snoozed_until: Option<DateTime<Utc>>,
    pub result: Option<String>, pub anchor: Uuid, pub channel: String,
}

pub fn need_of(item: &OpenItem, full: bool, now: DateTime<Utc>) -> Option<Need>;
pub fn listed(items: Vec<Need>) -> Vec<Need>;          // ordered by cost
pub fn anchor_of(item: Uuid) -> Uuid;                  // Uuid::new_v5(&item, b"needs-you")
pub fn channel_of(title: &str) -> String;              // "needs-you-" + slug, at most 48 chars
pub fn snoozed_till(choice: Snooze, now: DateTime<Utc>, tz: &Tz) -> DateTime<Utc>;
pub fn kind_of(new: &NewItem) -> Option<NeedsKind>;    // the default kind of a new item
```

- `need_of` is `None` when `needs` is NULL.
- **Fields**:
  - `title` is `layout.question`, else the first line of `text` up to `QUESTION_CHARS`.
  - `what` is `text`.
  - `why` is `cant_decide`.
  - `blocking` is `holding_up.is_some()`.
- **Choices**:
  - `choices` come from `options` with `option_notes`, and the suggested choice is the one equal to `recommendation`.
  - At Act fully (`full`) nothing is marked suggested and `recommendation` is never offered. This matches `mention_at`: the boss recommends nothing at Act fully.
- **Order** (`listed`):
  1. open blocking items, longest waiting first;
  2. open follow-ups (everything not blocking), longest waiting first;
  3. snoozed items, soonest due first;
  4. items closed in the last 24 hours, newest first, so the folded result and Undo survive a reload.
- **Snooze** is `Snooze { Hour, Tomorrow, NextWeek }`:
  - `Hour` is now plus one hour;
  - `Tomorrow` is 08:30 local on the next day;
  - `NextWeek` is 08:30 local on next Monday.
  - "Tomorrow" asked between 00:00 and 08:30 means today at 08:30.
- **`kind_of`**:

  | New item | Kind |
  |---|---|
  | `line:` key, `waiting` key, or a `crew.ask_person` ask or confirm | `decision` |
  | `approval:` key | `approval` |
  | `Todo` | `follow_up` |
  | `Promise` or `Order` (owed by the boss), or not said (`said == false`) | `None` |

  `NewItem` gains `needs: Option<NeedsKind>`, `source: Option<String>` and `option_notes: BTreeMap<String, String>`. Its constructors set `needs` through `kind_of`, so every existing path files its items with no change at the call site. Sources that know better override it: `post_question` sets `source` to the asking session's name and engine, and `holding_up` to "<session> is idle until you answer".

### 1.2 Store functions (`open_item_store.rs`)

The new column list is added to `COLUMNS` and to `item()`. `item_open` writes `needs`, `source` and `option_notes`. On `Opened::Again` they are updated only when the new value is set, as `options` is today.

New functions:

| Function | SQL shape |
|---|---|
| `needs_listed(since: DateTime<Utc>) -> Vec<OpenItem>` | `WHERE needs IS NOT NULL AND (state <> 'closed' OR closed_at >= $1)` |
| `item_snooze(id, until) -> Option<OpenItem>` | `UPDATE … SET snoozed_until=$2, changed_at=now WHERE id=$1 AND state <> 'closed' RETURNING` |
| `item_settle(id, by, why, outcome, result) -> Option<OpenItem>` | `item_close` with `outcome` and `result` set in the same statement. `item_close` becomes `item_settle(id, by, why, None, None)`, so there is one close statement |
| `item_reopen(id)` | Also clears `outcome`, `result` and `snoozed_until` |

## 2. The hub flow (PR 1)

### 2.1 One entry: `CrewHub::needs_you(boss, &OpenItem)`

The interception point is the one place every source already ends: `CrewHub::card(boss, item_id, text, extras)` (`desk_crew/away.rs`) and `post_item`. When three things hold, they call `needs_you` instead of posting a full card:
- `item_id` names an item whose `needs` is set;
- the boss runs the conversation runtime (`!runs_classic`);
- the hub has a boss store (`bosses()`).

A classic boss, or an item that failed to be kept, takes the existing path unchanged.

`needs_you` does three things, each idempotent:

1. **The anchor row.**
   - It keeps the item's row in the boss's main DM, with message id `anchor_of(item.id)`, through `deliver_with_extras_as`.
   - The row is a short line, "Needs you: <title>". Its `Extras.item` is the existing `MentionedItem` (so an older Desk still shows the buttons it knows) plus `needs: true`.
   - The row is silent: `DeskMark.notify = false`. The popup is the alert, so the DM never alerts a second time.
   - `deliver_as` keeps a message once by id, so a repeat writes nothing.
   - This row is the parent the item's thread hangs on. `person.rs::beside` accepts a thread whose parent is a row of the DM, so the channel is open from the first moment, whatever the cadence holds.
2. **The popup.** `notices::send` from the boss agent to the person:

   | Field | Value |
   |---|---|
   | `key` | `needs:<item>` |
   | `title` | the title |
   | `body` | `holding_up`, else `why`, else empty |
   | `importance` | `important` when blocking |
   | `exempt` | `true`. The hourly limit never drops what waits on the person; mute and quiet hours still apply, and a held popup stays in History. |
   | `needs` | `Some(item.id)`. A new field on `Sending` and `NewNotice`, kept in the new `item` column (§2.3). |

3. **The signal.** `notices::changed(owner)` raises `DeskSignal::Notices`. `send` already raises it.

### 2.2 One exit: `CrewHub::settle_alerts()`

Every way an item closes must update every alert of it. There are many ways:
- answered, dismissed, delegated, done;
- answered by the session, settled in the session;
- superseded, lapsed, or swept at night;
- the boss closing it.

Closes happen in the store through several statements. So the rule is enforced by reconciling, not by remembering to call something at each close site:

```rust
pub(crate) async fn settle_alerts(&self) -> usize
```

1. It reads the person's notices of kind `needs_you` that are not yet acted on: `NoticeStore::open_items(owner) -> Vec<(notice_id, item_id)>`.
2. It reads those items with `open_items_of(ids)`.
3. For each notice whose item is closed, missing, or snoozed into the future, it acts on the notice with `Action::Dismissed` and `acted_on = "Desk"`.
4. If anything changed, it raises `DeskSignal::Notices` once.

`act` is first-wins, so two replicas settling at once change it once. `settle_alerts` runs:
- after every Needs-you route action (§2.4), so an answer closes every popup at once;
- after the line event that closes a question's item (`items_loop`), so the session answering closes the popup at once;
- at every minute's `look_at_items`, which catches every remaining path within a minute.

### 2.3 Notices migration

Notices migration **`crates/hub/migrations_notices/V004__needs_you.sql`**:

```sql
ALTER TABLE notices ADD COLUMN IF NOT EXISTS item UUID;
CREATE INDEX IF NOT EXISTS notices_open_items ON notices (owner, item)
    WHERE item IS NOT NULL AND state IN ('unseen', 'seen');
```

- `Kind` gains `NeedsYou => "needs_you"`. A notice with an `item` is of that kind, and `Notice` gains `item: Option<Uuid>`. The history routes return `item`, and Desk tags those rows **Needs you**.
- `DeskNotification` (`crates/core/src/desk.rs`) gains `#[serde(default, skip_serializing_if = "Option::is_none")] needs: Option<Uuid>`.
  - An older Desk ignores the field, so it keeps working.
  - The edit is one field, far from the lines DW-970 changes in that file.
- `workforce_build_support::track_dir("migrations_notices")` is added to `crates/hub/build.rs`. Without it, a new file there doesn't rebuild the embed.

### 2.4 Routes (`crates/desk/src/crew_api.rs`)

The item routes live beside `/api/desk/items/…`, behind the same `guard`. The `Crew` trait the router calls gains the matching methods, implemented by `CrewHub`.

| Route | Body | Does |
|---|---|---|
| `GET /api/desk/needs-you` | none | `{ items: [Need] }`, ordered by `listed` |
| `POST /api/desk/needs-you/{id}/answer` | `{ choice?: string, text?: string }` | `answer_item` with the choice's label, else the text. Exactly one must be given; an empty body is refused. Sets outcome `answered` and the result line |
| `POST /api/desk/needs-you/{id}/snooze` | `{ until: "hour" \| "tomorrow" \| "week" }` | `item_snooze`, then `settle_alerts` |
| `POST /api/desk/needs-you/{id}/dismiss` | none | `drop_item`, outcome `dismissed`, result "Marked as not needed. Desk stopped tracking it." |
| `POST /api/desk/needs-you/{id}/delegate` | none | See "You decide, Desk" below |
| `POST /api/desk/needs-you/{id}/undo` | none | See Undo below |

Every action returns the item's new `Need`, so Desk folds the card from the answer itself. A closed item returns `409`, which Desk reads as "settled elsewhere" (`settledAlready`).

**"You decide, Desk"** is the person handing the decision over. The boss never takes it.
- With a suggestion (a `recommendation`, which is never present at Act fully, §1.1): it is the person's answer with that choice. Outcome `delegated`; result "Desk went with its suggestion: “…”".
- With no suggestion: the item closes as the person's, outcome `delegated`. The boss's conversation gets a `person_elsewhere` notice: "The person left this to you to decide: <title>. Decide it and tell them what you chose."
  - For a session's question: the line ask is set back from `escalated` to `open` (`Desk::line_reopen`, a new one-statement transition that only an escalated ask passes). The boss can then answer it with `crew.send reply_to`.

Either way it is recorded as the person's decision (`ClosedBy::Person`), never as the boss's.

**Undo** reopens a closed item (`item_reopen`), then says it where the answer went:
- A session's question that was answered: the session gets a line `tell` from the person: "I take back my answer “…”; wait for my new one." The line has no way to withdraw a delivered answer, and this tell is how the person says it.
- An answer that went to the boss, or a delegation: a `person_elsewhere` notice to the boss conversation: "The person took back “…”."
- Dismiss and snooze: nothing more.

Undo is offered for 24 hours, which is how long closed items stay in the list.

### 2.5 The item's channel and the boss

- The thread's first turn is briefed with its parent row. That row's text is short, so `needs_you` also records a `handed` notice once, in the thread conversation, as soon as it exists. It holds the full item: title, What it is, Why it needs you, the options with what each does, and where the answer goes. `channels::thread` gains an `opening: Option<String>` that `begun` adds to the brief.
- When the person types their answer in the channel instead of using the form, the boss passes it on (`crew.send reply_to` for a session's question, which closes the item through the line). For anything else it settles the item with the new boss tool action `crew.work {needs: "<item>", answered: "<what they said>"}`. That action goes through `item_settle` with `ClosedBy::Person`, outcome `answered`, because the words are the person's. The boss can't close an item the person didn't answer: the action requires a person notice in this conversation after the item opened (`newer_word` already reads these).

### 2.6 Act fully

Nothing in this design gives the boss a new way to decide:
- Items are made only by the paths that already give the person what the boss couldn't decide.
- The boss's settle action requires the person's own words.
- Delegation is a button only the person presses.

A test pins it: at Act fully, an item with `cant_decide` closes only through a person action.

## 3. Desk (PR 1)

All colours come from tokens (`--surface`, `--raised`, `--card-fill`, `--border`, `--edge`, `--text`, `--muted`, `--faint`, `--signal`, `--on-signal`, `--signal-soft`, `--blocked`, `--blocked-soft`, `--done`, `--working`, `--radius-lg`). There are no literals.

### 3.1 Data (`src/needs/`)

- **`api.ts`**: `NEEDS_FEATURE = "desk.needs_you"`, the `Need` and `Choice` types, and `needsOf(hub)`, which returns `{ list, answer, snooze, dismiss, delegate, undo }` over `hubCall`.
- **`store.ts`**: `useNeedsYou` (zustand), holding `items: Record<hubId, Need[]>`.
  - `needsMoved(hub)` re-reads one hub.
  - `allNeeds()` merges the hubs, tagged with `hubId`, and keeps the hub's own order within each group.
  - `act(hubId, id, action)` applies the returned `Need` in place, or on a 409 re-reads the hub.
  - It reads on the `hello` of a hub that has the feature, on every `notices_changed` frame (the hub raises it on every item change, §2), on window focus, and once a minute.

### 3.2 Sidebar

- **`NeedsSection`** goes in `side-scroll`, before Grids. It uses `SideSection id="needs"` (`SectionId` gains `"needs"`), labelled "Needs you", with a `Badge tone="needs"` count of open items.
  - The count shows even while the section is open, because it is in the `label`.
  - The section is hidden when no hub has the feature, or when no items exist.
- Its groups:
  - **Blocking work** and **Follow-ups** each show a `.sec-label` and their rows.
  - A row shows the title and a meta line: source · "a session waits" or "Follow-up" · how long it has waited (`durationOf`).
  - **Snoozed** is a fold at the bottom, with "until 08:30" style meta.
- Picking a row opens the item: `useDesk.setView("needs")` with `useUi.needsOpen = {hubId, id}`. The view `"needs"` is added to `View`, to the `restore/ui.ts` whitelist and to the `App.tsx` switch.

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
  - the buttons are **Answer** (`btn-blocked` when important, else `btn-signal`) and **Snooze 1h**.
  - Answer opens the item view.
- `AlarmAction.act` gains `"snooze_item"`. `asked()` handles it by calling `needsOf(hub).snooze(id, "hour")`, then `answer(id, "dismissed")`.
- Open goes through `openNotice`, which with `needs` opens the item view instead of the agent DM.
- History: a row of kind `needs_you` shows a **Needs you** chip, and Open goes to the item.

## 4. Nudges, quiet hours and the roundup (PR 2)

### 4.1 Store

Desk migration **`V112__needs_you_nudges.sql`** adds:
- `nudges INT NOT NULL DEFAULT 0`;
- `next_nudge_at TIMESTAMPTZ`;
- `nudge_lease TIMESTAMPTZ`;
- index `(next_nudge_at) WHERE needs IS NOT NULL AND state <> 'closed'`;
- table `needs_you_roundups(boss TEXT, day DATE, slot TEXT, at TIMESTAMPTZ, PRIMARY KEY (boss, day, slot))`.

### 4.2 Nudge schedule

`needs_you::next_nudge(item, cadence, tz, now) -> Option<DateTime<Utc>>` is a pure function.
- **Blocking items**: after the opening popup, nudges come at +1h, +3h, +8h, +24h, then every 48h. This is the "slowing down" schedule, one popup each.
- **Follow-ups**: no individual nudge. They appear in the roundups (§4.4).
- **Quiet hours**: a time in the person's quiet hours moves to their end. The quiet hours are the boss cadence's `quiet_hours`, the person's own update setting (`[oversight.updates]`, overridable per person in `boss.update_settings`). They are the one source for Needs you, because "adjust in words through the boss" already edits them. The agent's notification prefs still apply to each popup (mute, quiet), and a popup they hold stays in History; no third setting is added.
- **Snooze**: a snoozed item's next nudge is its `snoozed_until`, which pops it again when it wakes.

### 4.3 Single taker

`items_nudge_due(now, lease, limit)` does:

```sql
UPDATE boss_open_items SET nudge_lease = $2
FROM (SELECT id FROM boss_open_items
      WHERE needs IS NOT NULL AND state <> 'closed'
        AND next_nudge_at <= $1 AND (nudge_lease IS NULL OR nudge_lease < $1)
      ORDER BY next_nudge_at FOR UPDATE SKIP LOCKED LIMIT $3) d
WHERE boss_open_items.id = d.id
RETURNING …
```

1. Each taken item sends its popup with key `needs:<item>:<n>`, so a replica that dies after sending and is retaken still notifies once.
2. It then calls `item_nudged(id, n, next)`, which advances `nudges`, sets `next_nudge_at` and clears the lease, `WHERE nudges = n`.
3. Before sending the new popup, the previous popups of the item are settled. There is only ever one live popup per item.

**Restating.** `resurface` (the DM restatement after `FIRST_RESTATE`) skips items with `needs` set, so an item is never both restated in the DM and nudged. The nightly sweep and parking are unchanged.

### 4.4 Roundups

**When.** Cadence gains `needs_you_at: Vec<(u8, u8)>`, default `[(8, 30), (15, 0)]`, in `[oversight.updates]` (`common/src/oversight.rs`) and in the per-person settings.
- The boss changes it by the existing preference card. The person can say "send my morning roundup at 9".
- An empty list turns roundups off.
- The morning slot is the first one.

**What it posts.** When a slot passes, its row in `needs_you_roundups` is taken (`INSERT … ON CONFLICT DO NOTHING RETURNING`; one taker). The hub then posts in the boss DM:
- "Good morning. 4 things need you today, 2 of them are holding up work." The afternoon slot says "Still waiting on you: …".
- One row per open item, linking to its channel (`Extras.needs_list = [item ids]`, which Desk draws as rows with Open ›).
- In the morning: "Done since yesterday without you: …". This comes from items resolved by themselves since the last morning slot, and from the boss's `work_items` closed since then. It is counted in words: "3 pull requests merged, 2 sessions finished".
- Follow-ups are listed in both slots. A slot with nothing open and nothing done posts nothing.

**The roundup popup.** The roundup gives one popup, "4 things need you today", key `roundup:<day>:<slot>`, which opens the boss DM at the roundup.

## 5. More sources (PR 3)

**A boss tool action**, `crew.work {needs: {kind, title, what, why, options: [{label, then}], suggested, check_in, source}}`. It extends `crew.work`, so no new tool name is added.
- It is for follow-ups and promises (things the person said they'd do or asked for) and for emails.
- It opens an item of that kind, keyed `follow:<normalised title>` or `email:<message id>`.
- `check_in` (ISO time) sets `snoozed_until`. The item waits hidden until its check-in, then pops or joins the roundup as its kind says.
- **Prompt line** in `boss/prompt.rs` `LOOP`: when the person says they'll do something, or asks for something not done now, keep it as a follow-up with a check-in time. The boss is told never to add one for what it can do itself.

**Stalled work** is found by the hub; no model is involved.
- A session the person drives qualifies when:
  - the wheel is the person's and it is not boss-run;
  - its last turn ended with work left, or it has an open PR or a ticket in Doing;
  - the person hasn't been in it for `stalled_after` (default 3h, in the cadence).
- It becomes a `stalled` item keyed `stalled:<session>`, holding up nothing. Options: "Carry on with it" (Desk resumes it), "Hand it to Desk", "Drop it".
- It closes by itself when the person returns to the session or the session ends.

**Important emails.**
- Where the boss agent has an email connection, the boss sets up its own standing monitor on new inbox mail, agent-first, with no step for the person. The monitor's `agent_task` asks the boss to judge each new mail. For the important ones the boss adds an `email` item with options "Draft a reply", "Research it first" and "I'll handle it myself".
- Picking "Draft a reply" makes a draft only. Sending stays behind the existing approval gate. Desk never sends without the person's approval.

## 6. Approvals and plans (PR 4, after DW-970 merges)

- **Approvals**: one item per DW-970 approval card, keyed `approval-card:<batch>`, kind `approval`. Its choices are the card's decisions. An answer goes through their decisions route, and their card's own state settles the item.
- **Session requests**: the requests left to the person (`approval_left_open`) already arrive as kind `approval` in PR 1.
- **Plans** waiting on the person (`Plan::awaiting`): an item keyed `plan:<id>:<revision>`, kind `approval`. It is answered with the plan decision, and it closes when the plan is approved, changed again or dropped.
- **Ordering**: this PR waits for DW-970 because both touch `desk_floor.rs`, the plan decide path, `approvals/*` and `core/src/desk.rs`. It is built on main after their merge, so their files are never edited in parallel.

## 7. Delivery

Stacked PRs. Each comes as a hub and Desk pair, with Desk's `hub.ref` pinned to the hub PR head.

| PR | Hub | Desk |
|---|---|---|
| 1 | V111, `needs_you` model, store functions, `needs_you`/`settle_alerts`, notices V004 and `needs`, routes, thread opening brief, `crew.work` settle, feature flag | Sidebar section, item view with the decision card, popup with Answer and Snooze 1h, History tag |
| 2 | V112, nudges, roundups, cadence `needs_you_at` | Roundup rows, Snoozed fold wake |
| 3 | `crew.work needs`, stalled sessions, email monitor setup, prompt lines | Kinds' pills and wording |
| 4 | Approval cards and plans as items | Approval and plan choices on the card |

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
- `next_nudge` across the schedule, quiet hours spanning midnight, and snooze;
- the single taker against Postgres with two takers;
- a crash between send and mark notifies once;
- the roundup slot is taken once by two replicas;
- the roundup's wording with and without blocking items and with nothing done;
- no restatement of a needs item.

**Hub, PR 3**:
- `crew.work needs` makes one item per title and per email;
- `check_in` hides it until due;
- stalled detection's every condition and its own close;
- the email item's draft path never sends.

**Hub, PR 4**:
- one item per approval card;
- its answer decides every request on the card;
- a plan's item closes on approval, on a new revision (replaced by the next one) and on drop.

**Desk**, vitest beside the source, and an e2e in the style of `channels.e2e.test.tsx`:
- the sidebar groups, order and count, and the count while the section is open;
- the decision card: radio, text overriding a choice, each button, the fold with Undo, Done for a no-choice item, no "You decide" without a suggestion;
- the popup's Answer opening the item and Snooze 1h snoozing on the hub and closing on every window;
- `notices_changed` re-reading the list;
- two hubs merged;
- the History chip;
- `restore/ui` keeping the `needs` view.
