# Today timeline and Activity log as built-in widgets (DW-1129)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Goal

Retiring the Floor (DW-1117) removes two views that nothing else shows:

- the **Today lanes**: one lane per agent or session across the day, showing when each worked and when something waited on the person;
- the Activity rail's **All log**: what happened on the hub, newest first.

This change makes both into widget views that any dashboard can show, adds a built-in feed and widget for each (as DW-980 did for the other Floor pieces), and puts both on the Overview. When it has merged, the Floor's removal no longer loses anything.

## Rules for the implementation

- **Complete work.** No TODOs and no partial implementations.
- **Existing patterns.** Follow the built-ins pipeline exactly as it stands:
  - `library/builtin.rs` holds `Stream`, its feed and widget, and the Overview;
  - `library/streams.rs` holds the live reads as the caller;
  - `library/widget.rs` validates views in step with `validateWidget` in `@workforce/rich`, held together by `fixtures/widgets`;
  - the rich package keeps logic in `widgetViews.ts` and drawing in `WfWidget.tsx`.
  - The `agenda` view from calendars stage 5 is the template for a new view kind.
- **Comments.** Write only the ones that are strictly needed.
- **No duplication.** Each new view reuses the rich helpers that already exist: `zoned`, `instant`, `useMinute`, `toneOf`, `firstOf`. Desk reuses `openTarget` and `openLink`. Activity reads go through `Desk::activity`, the function `/api/desk/activity` already uses.
- **Migrations.** Additive only. There is one new column, `crates/hub/migrations_library/V006__overview_edition.sql`, plus its `migrations.lock` line.
- **Replicas.** The hub holds nothing in memory: the feeds are read live, and the Overview's edition is a Postgres row changed under the owner's saver lock.
- **Calm UI.** Rows and lanes have fixed heights and scroll inside their area. Nothing changes size as data arrives. Every colour comes from a `--rich-*` variable.

## Two new widget views

Both are general: any feed whose columns fit can use them, so agents can build their own.

### `timeline`

```
{ kind: "timeline", lane, from, to?, label?, state?, tone?, link? }
```

- One row is one stretch of a lane.
- `lane` groups rows; it is required.
- `from` is required. `to` is optional; a null `to` means the stretch is still running.
- `label` names the lane and falls back to the `lane` value.
- `state` names the stretch in its tooltip and the legend.
- `tone` is one of the widget tones.
- `link` is where a click on the lane goes.

The view draws today in the viewer's time zone, from the local hour the first stretch began (never before local midnight) to now, as the Floor's Today did:

- Stretches are clipped to that window. Lanes with nothing in it are dropped.
- Lanes are ordered with the ones still running first, then by the latest end.
- At most `MAX_LIST` lanes are shown, with the usual "Showing the first …" note when more are cut.
- The axis has a tick on every even local hour, as the Floor's did, and a now line.
- The legend lists the states in the order of their tones, so it never reorders as lanes do, and keeps its row when empty.
- It re-draws each minute through `useMinute`, which already ticks for `agenda` and now ticks for `timeline` too.

### `log`

```
{ kind: "log", at, text, who?, detail?, tone?, link?, filter?, filters? }
```

- One row is one entry, drawn newest first by `at`.
- An entry shows its clock time, a dot in its tone, `who` in bold, then `text`, with `detail` faint below.
- When the day changes, a day heading such as "Yesterday" or "Mon 21 Dec" goes between entries.
- `filter` names the column that says which filter an entry belongs under. `filters` lists those filters in order. The view draws a segmented control of toggle buttons: "All", then each entry of `filters`. A chosen filter the view no longer offers counts as "All".
- `filter` and `filters` must be given together. The control is fixed, so it never jumps as data changes.
- `filters` has 1 to 6 labels. Each is non-blank, unique and at most `MAX_LABEL` characters, trimmed as `series_labels` are.
- At most `MAX_LIST` entries show under the chosen filter, with the note when more are cut.

### Links

A `link` cell is a URL. `WfWidget` takes an optional `open(link)` from its host. With `open`, a lane name or an entry is a button. Without it, nothing is clickable, and other hosts are unchanged. Only `desk:`, `http:` and `https:` links count. Anything else is treated as no link.

## Built-in streams

`Stream` gains `Timeline` and `Activity`:
- Feed ids are `…0006` and `…0007`; widget ids are `…0106` and `…0107`.
- `Stream::of`, `is`, `items` and `fixed` cover them unchanged.

| Stream | Feed | Widget | Signals |
|---|---|---|---|
| `timeline` | "Today's work" | "Today's timeline" | `Floor` |
| `activity` | "Activity" | "Activity log" | `Floor` |

Activity entries are mostly turns starting, finishing and asking. Those turns move the floor, so `Floor` re-reads Activity. A boss's own action that moves no turn shows at the next minute's watch read, the same as any watched feed. No new `DeskSignal` is needed.

### Timeline columns and read

- **Columns:** `lane`, `who`, `state`, `tone`, `from`, `to`, `link`.
- **Read:** a new `PersonFloor::lanes(now)` returns the lanes of `view_of(state, sources, caller, now - DAY_REACH, now)`.
  - The floor's `DAY_REACH` (25 hours) becomes `pub(crate)`.
  - The hub doesn't know the viewer's zone. It gives every stretch since the earliest midnight anywhere, and the view clips to the viewer's own midnight.
  - This is the read the Floor's own view makes, so groups, hand-off folding and scope are exactly the Floor's.
- **One row per span:**
  - `lane` is the subject's key: `session:<id>` or `agent:<id>`.
  - `who` is its name.
  - `state` and `tone`:
    - a working span that is still running is "Working", `accent`;
    - a working span that ended is "Done", `good`;
    - waiting is "Waiting on you", `warn`;
    - background is "Background work", `default`.
  - `link` is `desk://session/<id>` for a session and `desk://agent/<id>` for an agent or boss.

A session a hub ran one of its agents' turns as (named after its `at-dm-…` folder, as `Who::is_agent_turn` says, the test the floor's Right now already makes) is that agent's work, not the person's, so it gets no lane, as the Floor's Today drops it.

### Activity columns and read

- **Columns:** `at`, `who`, `text`, `reason`, `kind`, `tone`, `filter`, `link`.
- **Who may read it.** The Desk log isn't kept per person, and `/api/desk/activity` admits only the person who holds the hub's Desk. The stream mirrors that through `PersonFloor::activity()`. It reads only when `caller.personal` and the hub has a Desk. Anyone else is refused in plain words: "Activity is kept for the person whose Desk this hub is." Desk already hides one hub's refusal when another hub has data.
- **Read:** three pages of `ACTIVITY_READ` (100) newest entries each, under `Filter::All`, `Filter::NeedsYou` and `Filter::Manager`, merged by id and newest first. Each filter keeps entries even when the full log is busy.
- **Row:**
  - `who` is the lead as Desk's `lineOf` picks it:
    - the actor for the boss, the person ("You") or Desk itself, or when there is no subject;
    - otherwise the subject.
  - `text` is the entry's text, with " · " and whom it is about after it when it leads with someone else and doesn't name them, as `lineOf` does.
  - `reason` is the entry's reason.
  - `kind` is the entry's kind.
  - `tone` is Desk's `toneOf` in widget tones:
    - boss → `accent`;
    - waiting or paused → `warn`;
    - finished, answered, approved or replied → `good`;
    - failed, limit or denied → `bad`;
    - quiet, stopped, interrupted or the person's own → `default`;
    - anything else → `accent`.
  - `filter` is "Needs you" for `needs_you` and `question`, "Boss" when the actor is the boss, and null otherwise.
  - `link` is:
    - the room message (`desk://room/<room>/msg/<message>`) when there is one;
    - else the ticket (`desk://ticket/<id>`);
    - else the lead's session or agent link, else the subject's;
    - else none.

## The Overview

`overview()` becomes edition 2, which tiles the 12 × 12 grid like this:

| Area | Rect |
|---|---|
| sessions | 0,0 8×4 |
| needs | 8,0 4×4 |
| timeline | 0,4 8×4 |
| activity | 8,4 4×8 |
| plans | 0,8 4×4 |
| pipelines | 4,8 4×4 |

`builtin::shown(edition)` holds each edition's areas, and `overview()` and the renewal both read it.

### People who already have an Overview

- **Schema.** `dashboards_started` gains `overview integer NOT NULL DEFAULT 1`, which records the edition each person has been given. Existing rows are edition 1. Each insert writes `builtin::EDITION`, including the one a person's first save of their own makes, since they never get an Overview to renew.
- **New store method.** `LibraryStore::renew_dashboards(owner, edition, renew, at)`:
  - It takes the owner's saver lock and reads their edition.
  - When they have a row below `edition`, it hands their dashboards and old edition to `renew`, a pure function.
  - It keeps what `renew` returns at the dashboard's revision.
  - It marks them at `edition` either way, all in one transaction.
  - Postgres first reads the edition without the lock, so the usual case costs one indexed read.
  - The memory store does the same under its mutex.
- **When it runs.** `ops::dashboards_from_overview` calls it whenever it didn't just start the owner, including when they have no dashboards left, so that they're marked too and a dashboard they later name Overview is never given anything. When it renews one, it announces the change and lists again.
- **What `builtin::renewal(theirs, from)` does**, purely:
  - "The Overview" is their dashboard named `Overview`, case aside. If there is none (renamed or deleted), nothing is added.
  - If its areas and placements are exactly edition `from`'s, the person never changed it. It is laid out as the new edition, keeping its name and theme.
  - Otherwise each widget the new edition adds is put in a parked area, which Desk shows as **Kept aside** with Put back and Remove. That never disturbs the person's own layout. A widget is skipped when:
    - the dashboard already shows it;
    - or it would take the dashboard past `MAX_AREAS`.
  - A parked area's id is the stream's key, or a fresh `new_area()` when that id is taken.
  - If nothing changed, it returns nothing.
- **Deletion is respected.** A person is renewed once per edition, and the mark comes before anything they do afterwards. Removing a widget or the Overview is never undone, and a new edition adds only its own new widgets.
- **`reassign`** carries the mark as `GREATEST` of both, so a takeover never re-adds anything. **`forget`** removes the row, as it does today.

## Desk

- **`library/builtins.ts`:**
  - `BUILTIN_FEEDS` and `StreamKey` gain `timeline` and `activity`.
  - `TOGETHER` gains `tagged` (columns whose text takes " · hub", generalising `named`) and `link` (the column holding links).
  - Timeline tags `lane` and `who` so two hubs' lanes never merge. Activity tags nothing.
  - Neither sorts: both views order their own rows.
  - `Part` carries the hub's id as well as its name, so `composed` can rewrite another hub's links with `linkFrom(hubId, url)`.
- **`shell/links.ts`:**
  - `desk://session/<id>` opens that session, or says it isn't on this computer.
  - `desk://agent/<id>` opens the agent on this computer's hub; `desk://agent/<hub>/<id>` opens it on that hub.
  - `linkFrom(hubId, url)` keeps `http(s)` links and makes `desk://agent/<id>` into `desk://agent/<hubId>/<id>`. Other `desk:` links name this computer's things, so from another hub they become none.
- **`library/WidgetCard.tsx` and `AppView.tsx`** pass `open={openLink}` to `WfWidget`. A widget none of whose feeds has data, each saying why (refused, removed or out of reach), shows only those lines, so the Activity log read on a hub that isn't the person's Desk says so calmly instead of waiting for ever.
- **`hub.ref`** moves to this hub branch's head.

Add widget lists the hub's widgets, built-ins included, so both appear there without further change. Agents get both through `library.list`, `library.get` and `dashboard.*`, as they do the other built-ins. The library tools' description and `end-user-docs/concepts/library.mdx` describe the two views and the two feeds' columns.

## Tests

**Hub (Rust):**
- `widget.rs` and the fixtures:
  - `timeline.json`, `log.json`;
  - `error-timeline-no-lane`, `error-log-no-text`, `error-log-filters-without-filter`, `error-log-filters-blank`, `error-log-filters-repeated`, `error-log-too-many-filters`;
  - the two `error-view-*` fixtures updated for the new kinds.
- `streams.rs`:
  - lanes become rows with the right state, tone and link, a running span included;
  - activity names its lead as `lineOf` does, maps tones and filters, picks message, then ticket, then party links, and merges the three pages once each, newest first.
- `builtin.rs` through `tests.rs`:
  - the built-in list includes both;
  - a new person's Overview is edition 2 and tiles the grid;
  - `renewal`:
    - re-lays an untouched edition-1 Overview;
    - parks the new widgets on a changed one;
    - skips one already shown;
    - takes a fresh id when the key is taken;
    - stops at `MAX_AREAS`;
    - adds nothing without an Overview.
  - The store contract, run on memory and on Postgres with two replicas racing:
    - renews once;
    - never after a deletion;
    - not for a person at the current edition;
    - carries the mark through `reassign`.

**Rich:**
- `widgetViews.test.ts`:
  - the timeline clips to local midnight in a given zone, orders and caps lanes, and uses now for a running stretch;
  - the log orders newest first, puts in day headings and filters by the chosen label.
- `WfWidget.test.tsx`:
  - a lane and an entry call `open` with their link, and aren't buttons without `open`;
  - the filter control switches entries.
- Goldens are regenerated with `npm run goldens`.

**Desk:**
- `builtins.test.ts`: a timeline's lanes from two hubs stay apart, and another hub's links are rewritten.
- `links.test.ts`: session and agent links are parsed and `linkFrom` works.
- `WidgetCard` opens a widget's link from another hub as this computer opens it, and shows a refusal alone.
