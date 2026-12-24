# Calendars in Desk (DW-981)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Goal

Desk gets a **Calendars** section in the sidebar, beside Boards and Grids. A person can:
- start a new Desk calendar;
- bring in calendars they already have, from several places and several accounts at once;
- see them all together in one view (day, week, month or agenda), each with its own colour and an on/off tick;
- keep saved views such as "Everything", "Work only" and "Family";
- find a free time across everything shown, and across teammates;
- let agents read the combined calendar, find free time, and hold or create events with the person's go-ahead.

The approved mockup (four artboards: Main, AddCalendar, Month, Chat) is the reference for every screen. The ask-first step uses Desk's **real** approval card (`chat/BatchCard`), not the mockup's amber card.

## Rules for the implementation

- **Complete PRs.** No TODOs and no partial implementations. Every PR ships something whole and usable.
- **Code style.** Idiomatic, functional Rust and TypeScript that follow the patterns already there:
  - the Library (`crates/hub/src/library`): an async store trait with memory and Postgres backends, `install()`, `ops.rs` shared by tools and routes, `take_due … FOR UPDATE SKIP LOCKED` leases and `settle`;
  - the feed runner's `GovernedInvoker` path for every unattended read of a connector;
  - the `DeskSignal` push and the `desk.*` link features;
  - Desk's Needs you (`src/needs`): `api.ts`, a Zustand `store.ts`, a section and a view.
- **Comments.** Write only the ones that are strictly needed.
- **No duplicated code.** One combined-calendar service serves the routes, the tools and (phase 5) the feed. One recurrence expander serves Desk events, ics and CalDAV. One free-time function serves the UI, the tools and the chat card. One `When` type and one serialiser in each language.
- **Migrations.** Additive only, in the store's own folder `crates/hub/migrations_calendars/` (schema `calendars`), with a `track_dir` line in `build.rs` and a line in `migrations.lock`. Its own folder never races other stores' version numbers.
- **Replicas.** Everything works with two or more hub replicas. Nothing that matters is held in one process.
- **Plain words.** Every message a person reads, and every tool result an agent reads, is in plain words. Ids appear only inside brackets.
- **Tests use fakes.** No test reads a real calendar, triggers a real EventKit prompt, or writes to a real Google account.

## Concepts

### Calendars, sources and where they live

A **calendar** is a row the person keeps on their **own local hub** (the hub Desk runs), the way dashboards are. It has:
- an owner (a person);
- a **source**: where its events come from;
- a name, a **colour slot** (1–8) and whether it is **shown**;
- the **agent** whose tools read it (for Google: the agent whose Google connection it uses; for the others: the agent that added it);
- a position.

| Source | Events kept where | Reads | Writes | Phase |
|---|---|---|---|---|
| `desk` | Postgres, `calendars.events` | the store | straight away | 1 |
| `google { account, calendar }` | Google; nothing cached | `google.calendar.events` through the feed runner's `GovernedInvoker`, as the owner | ask first | 1 (reads, agent writes), 4 (UI writes) |
| `ics { url, every_secs }` | Postgres, `calendars.ics_snapshots` (parsed) | the snapshot, refreshed on a schedule under a lease | never: read-only | 1 |
| `mac { source, calendar }` | Postgres mirror, `calendars.mirrored` | the mirror; kept by Desk.app over its native link | ask first, relayed to Desk.app | 2 |
| `caldav { account, calendar }` | Postgres, `calendars.ics_snapshots` (parsed) and `calendars.caldav_items` | the snapshot, refreshed every 15 minutes under the ics lease | ask first, `PUT`/`DELETE` over the version read | 3 |

Why Google is read through and not cached: it is fast, a cache would be one more copy of personal data to keep correct, and read-through holds on any number of replicas with no state. ics needs a cache (a link is fetched on a schedule, not per view). Mac needs a mirror because only Desk.app can read EventKit (see phase 2), and agents must see Mac calendars while Desk's window is closed. CalDAV is cached like ics (see phase 3): iCloud is slow to answer a whole-calendar `REPORT`, sync tokens only help when the last state is kept, and the ics lease already makes one replica at a time read each calendar.

Calendar **colour** is a slot, not a hex. Slot *n* renders as Desk's `--series{n}` token, so every theme colours calendars its own way. A calendar imported from Google takes the slot nearest Google's own colour on first add; the person can change it.

Desk shows Calendars when its local hub declares the `desk.calendars` feature on its link.

### Events and time

```rust
enum When {
    Timed { start: DateTime<Utc>, end: DateTime<Utc>, zone: Option<Tz> },
    AllDay { start: NaiveDate, end: NaiveDate },   // end exclusive, floating
}
```

- Timed events are instants. `zone` is the zone they were made in, which matters for recurrence (a 09:00 weekly meeting in London stays at 09:00 London across daylight-saving changes) and for showing "09:00 London" to a viewer elsewhere.
- **All-day events are floating dates.** They never shift with the viewer's zone. A window `[from, to)` includes an all-day event when its dates overlap the window's dates in the viewer's zone (`zone`, sent by Desk and by tools).
- An event with `end <= start` is refused on save. An all-day event with no end lasts one day.
- In JSON a `When` is `{ "start": "<RFC3339>", "end": "<RFC3339>", "zone"?: "Europe/London" }` or `{ "date": "2026-12-25", "until": "2026-12-26" }`. One serde shape, mirrored by one TypeScript type.

An **occurrence** is what a view shows: an event, or one instance of a recurring one.

```json
{ "calendar": "<uuid>", "id": "<source event id>", "occurrence": "<RFC3339 original start>"?,
  "title": "Team standup", "when": {...}, "location"?: "...", "notes"?: "...",
  "busy": true, "recurring": true, "attendees"?: [{ "email": "...", "name"?: "...", "response"?: "accepted" }],
  "link"?: "https://...", "editable": true }
```

`busy` is false for events marked free (Google `transparency: transparent`, ics `TRANSP:TRANSPARENT`) and for declined invitations. Free time ignores events that are not busy.

### Recurrence

- One expander, `calendars::recur::expand(event, window, zone) -> Vec<Occurrence>`, uses the `rrule` crate with `RRULE`, `RDATE`, `EXDATE` and overridden instances (`RECURRENCE-ID`). It serves Desk events, ics and (phase 3) CalDAV.
- Expansion is in the event's own zone, so local times hold across daylight saving. A rule with no zone is expanded in UTC.
- Expansion is bounded: at most 1000 occurrences per event per window, and windows are at most 92 days. A rule that would exceed the bound yields the first 1000 and the result says it was cut.
- An unparseable rule shows the first instance only and the calendar's problem line says which event's rule couldn't be read.
- Google is asked with `single_events=true`, so Google expands its own and returns instance ids that edit "this one".
- **Editing recurring Desk events** (agents in phase 1, the UI in phase 4) takes `scope: "this" | "following" | "all"`:
  - `this` writes an override row (`series`, `occurrence`) or, for a delete, adds the occurrence to `skipped`;
  - `following` ends the series before the occurrence (`UNTIL`) and starts a new series from it with the change, carrying what is left of a `COUNT`; following from the first occurrence is `all`;
  - `all` changes the series; when its time or rule changes, its overrides and skips go (their keys no longer name occurrences), otherwise they stay.
- Every change to a series moves the series' `revision`; occurrences carry it, so a stale edit of any occurrence is refused (409) and Desk re-reads.

### The combined calendar

`calendars::combined::read(parts, owner, Ask { from, to, zone, calendars }) -> Combined { occurrences, problems, cut }`:
1. Takes the owner's calendars (a saved view's, or every shown one).
2. Reads each source concurrently (`futures::future::join_all`), each with a 20 s timeout.
3. Expands recurrence where the source didn't.
4. Removes duplicates (phase 2): a Mac event and a Google event with the same iCalendar UID and start show once, from the Google calendar, which says "also on this Mac".
5. Sorts by start, all-day first on each day.

A source that fails never fails the read: its calendar gets a **problem** in plain words ("Google said the work account needs signing in again. Ask Desk to reconnect it."), and the others still show. Windows over 92 days are refused ("Ask for at most 92 days at a time.").

### Free time

`calendars::free::find(busy, Ask { from, to, minutes, day: (start, end), days, zone }) -> Vec<Slot>` is pure:
- busy intervals are the shown calendars' busy occurrences, all-day busy events included as whole days, plus teammates' busy times (from `google.calendar.freebusy`);
- it merges them, inverts them within each day's working hours (default 09:00–17:00 in `zone`, weekdays) and keeps the gaps at least `minutes` long;
- it rounds starts up to the next quarter hour;
- a slot is given only when the person and every teammate asked about are free.

The UI's "Find a free time" draws the same slots on the grid. The chat card (phase 5) draws them as the day strip.

### Privacy

Calendar contents are personal, the same as mail.
- Calendars, events, snapshots, views and mirrors are the owner's alone. Every store call takes the owner; every route and tool uses the turn's or request's person. Nothing is ever shared with another person, and no route serves one person's calendar to another.
- The mockup's "Who can see it" select becomes the fixed line "Only you can see it". There is no team sharing; imported calendars are never shared either.
- `calendar.events`, `calendar.free_time` (it returns event titles of the person's own) and the Google reads they make declare `reads_outside_content`, so a turn that reads them is guarded against invitations that try to steer it, as with mail.
- The Library refuses `shared: true` for a feed whose tool is `calendar.*` or `google.calendar.*`, beside the refusal it already makes for `email.` (one predicate, `library::tools::reads_the_persons_own`).
- Calendars are not added to `connector_binding::PERSONAL`: that would switch on bank masking everywhere. Their privacy comes from being owner-only.
- iCloud's app-specific passwords (phase 3) are kept in the person's own tier of the hub's vault, one for each Apple ID (`users/{person}/calendars/icloud/{apple_id}`), never in Postgres and never given to an agent: the agent vault tools refuse `calendars/icloud/` on every tier (`AgentReadDenial::CalendarLogin`).

### Asking before writes

- **Desk calendars** save straight away, with Undo in the UI (phase 4 adds Undo to moves; phase 1 has Undo for quick-create and delete).
- **Agents** writing to a connected calendar go through the normal tool dispatch. `calendar.create_event`, `update_event` and `delete_event` hold a call to a connected calendar for the person with `Tool::approval_requirement_for`, which the gate composes last, so no policy or saved allow can skip it. `Tool::approval_view` renders it on the real card in plain words ("add an event to Work (Google, work account)", with Title, When, Calendar, Guests). After the go-ahead, the tool runs the source's own write (for Google, `google.calendar.create|update|delete` from the agent's registry, in the same turn and as the same person).
- **The Google tools' own card.** `google.calendar.create`, `update` and `delete` get `ViewSpec`s in `tool_helpers::VIEWS`, so an agent calling them directly also gets a plain-words card.
- **The person in the UI** (phase 4): moving, resizing, creating or deleting on any calendar they can write to posts to `POST /api/desk/calendars/act`. A Desk calendar's change is made at once. A connected calendar's is checked up front (Google's "this and following" is refused in words before anything is asked), then filed as a real approval on the person's Floor card (origin `calendars.act`, no chat message), which Desk shows beside the grid as a `BatchCard`. The decision or lapse is taken out of `resume_turn` before any agent turn: the replica that claims an approval runs the matching `calendar.*` call as the person through the full tool path, so nothing waits in memory. Each change keeps its inverse in `calendars.undo` for 10 minutes for Undo (`POST /api/desk/calendars/acts/{id}/undo`): revision-guarded writes on a Desk calendar (409 when it changed since), a new asked change on a Google one. Mac and iCloud changes are asked and made through the same path but keep no inverse, so they offer no Undo. `GET /api/desk/calendars/acts/{id}` says where a change stands.

### Calendar refs

Tools name a calendar by its `ref`, `<kind>:<id>` (`desk:…`, `google:…`, `ics:…`, `mac:…`, `caldav:…`), as `calendar.list` gives it. `Tool::approval_requirement_for` is sync and reads only the call's input, so the ref's kind decides whether a write waits: a `desk:` ref saves at once, any other ref (or a bare id) waits for the person. The tool then checks the claimed kind against the stored calendar and refuses a mismatch, so a `desk:` ref on a Google calendar can never skip the card.

Google accounts are listed with the existing `google.workspaces` read (no new Google tool), and each account's calendars with `google.calendar.calendars`; `accessRole` owner or writer makes a calendar writable, and its colour maps to the nearest of the eight slots by hue.

### Agent-first setup

- `calendar.connect` adds a Google calendar of a connected account, an ics link, a new Desk calendar, (phase 2) a Mac calendar, or (phase 3) an iCloud calendar of a connected Apple ID (`account` picks one when there are several), all without the person typing an id. The agent never handles the iCloud password: with none in the vault, `{icloud}` answers with the steps to add it in Desk.
- When the Google account isn't connected yet, it answers with the next step in words: "Your personal Google account isn't connected. I can start its sign-in with `connection.setup`; you'll pick the account in your browser." The agent then runs the existing connection setup; nothing new is needed for sign-in.
- The AddCalendar sheet's "Or ask Desk" box sends the text to the boss chat with a calendars hint, and the reply's changes show live by the `calendars_changed` signal.

## Storage

`crates/hub/migrations_calendars/`, schema `calendars`:

```sql
-- V001__calendars.sql (phase 1)
CREATE TABLE calendars (
    id uuid PRIMARY KEY,
    owner text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('desk', 'google', 'ics', 'mac', 'caldav')),
    account text NOT NULL DEFAULT '',
    remote text NOT NULL DEFAULT '',
    name text NOT NULL,
    colour smallint NOT NULL CHECK (colour BETWEEN 1 AND 8),
    shown boolean NOT NULL DEFAULT true,
    writable boolean NOT NULL,
    agent text NOT NULL,
    every_secs integer,
    position integer NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE UNIQUE INDEX calendars_source ON calendars (owner, kind, account, remote) WHERE kind <> 'desk';
CREATE INDEX calendars_owner ON calendars (owner, position);

CREATE TABLE events (
    id uuid PRIMARY KEY,
    calendar uuid NOT NULL REFERENCES calendars (id) ON DELETE CASCADE,
    series uuid REFERENCES events (id) ON DELETE CASCADE,
    occurrence timestamptz,
    title text NOT NULL,
    notes text NOT NULL DEFAULT '',
    location text NOT NULL DEFAULT '',
    starts_at timestamptz,
    ends_at timestamptz,
    start_date date,
    end_date date,
    zone text,
    busy boolean NOT NULL DEFAULT true,
    rrule text,
    skipped timestamptz[] NOT NULL DEFAULT '{}',
    revision integer NOT NULL DEFAULT 1,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    CHECK ((starts_at IS NOT NULL AND ends_at > starts_at AND start_date IS NULL AND end_date IS NULL)
        OR (start_date IS NOT NULL AND end_date > start_date AND starts_at IS NULL AND ends_at IS NULL)),
    CHECK ((series IS NULL) = (occurrence IS NULL))
);

CREATE INDEX events_calendar ON events (calendar, starts_at, start_date) WHERE series IS NULL;
CREATE UNIQUE INDEX events_changed ON events (series, occurrence) WHERE series IS NOT NULL;

CREATE TABLE ics_snapshots (
    calendar uuid PRIMARY KEY REFERENCES calendars (id) ON DELETE CASCADE,
    events jsonb,
    fingerprint text,
    error text,
    failures integer NOT NULL DEFAULT 0,
    etag text,
    modified text,
    fetched_at timestamptz,
    next_at timestamptz NOT NULL,
    lease_until timestamptz
);

CREATE INDEX ics_snapshots_due ON ics_snapshots (next_at);

CREATE TABLE views (
    id uuid PRIMARY KEY,
    owner text NOT NULL,
    name text NOT NULL,
    calendars uuid[] NOT NULL,
    position integer NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE UNIQUE INDEX views_name ON views (owner, lower(name));
```

- Only `calendars.owner` and `views.owner` name people; both are claimed by a new `Calendars` identity category in `schema_guard`.
- The Library's and the calendars' stores share one `identity_lifecycle::OwnedRows` supertrait (`people`, `held`, `reassign`, `forget`), and one `records::ByOwner` holding serves both categories, so the merge and delete code isn't copied.
- **Phase 2:** `V002__mirrored.sql` adds `mirrored (calendar, key, uid, occurrence, event jsonb, starts_at, ends_at, PRIMARY KEY (calendar, key))` and `mirror_state (calendar, synced_from, synced_to, synced_at, fingerprint)`. A send replaces a calendar's rows in one transaction; the fingerprint says whether what it shows changed, so only a real change signals.
- **Phase 3:** `V003__caldav.sql` adds `caldav_items (calendar, href, etag, uid, unknown, PRIMARY KEY (calendar, href))`: each resource's version, for deltas and `If-Match`, and the time zones it names that the hub doesn't know, so the calendar says them as a link does even when only some resources are read again. An iCloud calendar's events, sync token (`etag`) and `getctag` (`modified`) live in its `ics_snapshots` row, so `take_due`/`settle` serve both.
- **Phase 4:** `V004__undo.sql` adds `undo (id, calendar → calendars ON DELETE CASCADE, call jsonb, state, inverse jsonb, said, created_at, done_at, undone_at)`. Its owner is its calendar's, so identity moves and erasure follow the calendar.
- **Identity merge and delete:** `reassign(from, into)` moves calendars and views (renaming a clashing view "Name (2)"); `forget(owner)` deletes them (events and snapshots cascade); suspend changes no rows, and reads as a suspended person stop because the runner asks `held` first.
- **Pruning:** ics snapshots of deleted calendars cascade; phase 4's undo rows older than a day are pruned hourly on every replica (by age, so twice is harmless), and a change still asking long after its approval lapsed (the hub stopped first) is ended as not made.

## ics subscriptions

- `webcal://` and `webcals://` become `https://`. Only `https` (and `http` to a public address) are fetched.
- Every fetch goes through the agent runtime's SSRF guard (`workforce_agent::security::ssrf`: `check_url_for_ssrf` and `ssrf_safe_client`, the ones `http.*` and the web tools use): private, loopback and link-local addresses are refused, including after redirects (at most 5).
- A response over 10 MiB, or that isn't `text/calendar` or parseable ics, fails with words ("That link didn't give a calendar.").
- `If-None-Match` / `If-Modified-Since` are sent from the last fetch; a 304 keeps the snapshot and moves `next_at`.
- Refresh choices: every 15 minutes, every hour (default) or every day. A failure backs off `min(every × 2^failures, 1 day)` and keeps the last good events with the error beside them.
- The refresh loop runs on every replica every 30 s and takes due snapshots with `FOR UPDATE SKIP LOCKED`, limit 8, a 2-minute lease; `settle` writes the result and, when the fingerprint changed, signals `DeskSignal::Calendars` to the owner. A new ics calendar is due at once.
- Parsing uses the `icalendar` crate (parser): `VEVENT`s with `UID`, `SUMMARY`, `DTSTART`/`DTEND`/`DURATION` (with `TZID`, `VALUE=DATE` and floating times), `RRULE`, `RDATE`, `EXDATE`, `RECURRENCE-ID`, `LOCATION`, `DESCRIPTION`, `URL`, `TRANSP`, `STATUS:CANCELLED` (dropped). Unknown `TZID`s fall back to UTC and are named in the problem line. At most 20 000 events are kept per link.

## Agent tools

`calendar.*` is registered like `library.*` on every agent, added to the remote MCP `DEFAULT_TOOLS_ALLOW` and `FAMILY_TOPICS`, and has an end-user docs page (`concepts/calendars`).

| Tool | Does | Effect | Phase |
|---|---|---|---|
| `calendar.list` | The person's calendars (source in words, colour, shown, writable, any problem) and saved views. | reads | 1 |
| `calendar.events` | The combined calendar for a window (`from`, `to`, `view` or `calendars`, `search`), at most 92 days. | reads; outside content | 1 |
| `calendar.free_time` | Free slots of at least `minutes` across the shown calendars, within working hours, optionally with teammates (`people`: emails, read with `google.calendar.freebusy` on a work account). | reads; outside content | 1 |
| `calendar.connect` | Adds a Google calendar of a connected account (`google: {account, calendar?}`; with no calendar it lists that account's calendars), an ics link, or a new Desk calendar. Phase 2 adds `mac`, phase 3 `icloud`. | none | 1 |
| `calendar.change` | Renames, recolours, shows, hides or removes a calendar; saves, renames or removes a view. | none | 1 |
| `calendar.create_event` | Creates an event, a hold (`hold: true`: busy, titled "… (hold)", no guests) or an invite (`attendees`, Google sends the invitations). Desk calendars at once; connected ones ask first. | Desk: none; connected: held for the person | 1 |
| `calendar.update_event` | Changes an event; `scope` for recurring ones. | same | 1 |
| `calendar.delete_event` | Deletes an event; `scope` for recurring ones. | same | 1 |
| `calendar.show` | The line that shows a free-time day strip inline in the reply. | none | 5 |

- Every call is the turn's person's (`desk_jobs::current_person()`), on their own calendars.
- `reach()` is `Reads` for list, events and free_time; `effect()` is `Effect::None` for all (they don't touch the computer); the hold for connected calendars is `approval_requirement_for`, tested.
- A Google call needs the agent to have the Google tools; when it doesn't, the answer says which agent has the account ("Your work Google account is connected for Desk, not for this agent.").
- Times in and out are RFC3339; a bare local time is read in `zone` (default: the hub's zone setting for the person, else UTC).

## REST, for Desk

Merged in `desk_routes`, authenticated by `HubConversations::person`, on the person's own hub.

| Route | Does |
|---|---|
| `GET /api/desk/calendars` | `{ calendars, views, sources: { mac, caldav } }` |
| `POST /api/desk/calendars` | Body `{desk:{name,colour}}`, `{google:{account,calendar,name?,colour?}}`, `{ics:{url,name,every_secs}}`, `{mac:{calendar,name?,colour?}}` or `{caldav:{calendar,name?,colour?}}`. `{ calendar }` |
| `PATCH /api/desk/calendars/{id}` | `{name?, colour?, shown?}` → `{ calendar }` |
| `DELETE /api/desk/calendars/{id}` | Removes it (a Desk calendar's events with it). |
| `GET /api/desk/calendars/google` | `{ accounts: [{ account, problem?, calendars: [{ id, name, colour, writable, primary, added? }] }] }`: each Google connection the boss agent can use, and its calendars. |
| `GET /api/desk/calendars/mac` | Phase 2: `{ access, calendars: [{ id, name, source, kind, colour, writable, added? }] }`, asked of Desk.app; refused on a hub that isn't Desk's on a Mac. |
| `GET/POST/DELETE /api/desk/calendars/icloud` | Phase 3: `{ accounts: [{ account, problem?, calendars: [{ id, name, colour, writable, added? }] }] }`. `POST {apple_id, password}` checks them with iCloud and keeps them beside any other Apple ID; a refusal is a 400 in words. `DELETE ?account=` forgets that Apple ID. |
| `GET /api/desk/calendars/mac/relay` | Phase 2, Desk.app's native side with the hub's own token: up to 25 s for `{ calls: [{ id, leftMs, op, … }] }`. |
| `POST /api/desk/calendars/mac/relay/{id}` | `{ok: …}` or `{error: "words"}` → 204, or 410 when nothing waits. Up to 16 MiB. |
| `POST /api/desk/calendars/mac/changed` | Desk.app saw `EKEventStoreChangedNotification`: every Mac calendar is sent again. 204. |
| `GET /api/desk/calendars/events?from&to&zone&view?` | `{ occurrences, problems: [{calendar, said}], cut }` |
| `POST /api/desk/calendars/free` | `{ from, to, zone, minutes, day_start?, day_end?, weekends?, view? }` → `{ slots }` |
| `POST /api/desk/calendars/{id}/events` | Create on a Desk calendar. `{ occurrence }` |
| `PATCH /api/desk/calendars/{id}/events/{event}` | `{ title?, when?, notes?, location?, busy?, rrule?, scope?, occurrence?, revision }`, compare-and-swapped on `revision`. |
| `DELETE /api/desk/calendars/{id}/events/{event}?scope&occurrence&revision` | Delete on a Desk calendar. |
| `POST /api/desk/calendars/{id}/events/{event}/restore` | `{ occurrence }`: brings back one occurrence deleted on its own (Undo). |
| `POST /api/desk/calendars/views`, `PATCH/DELETE …/views/{id}` | Saved views; a PATCH changes only the `name` or `calendars` it gives. |
| `POST /api/desk/calendars/act` | Phase 4: a UI write to a connected calendar. |

Every write signals `DeskSignal::Calendars` (`calendars_changed`, feature `desk.calendars`) to the owner, through `session_push` over NATS to every replica's `/ws/desk` links. Desk reads the window again on that signal, on focus, and every 60 s while Calendars is open (Google and CalDAV changes made elsewhere have no push).

## Module layout (hub)

```
crates/hub/src/calendars/
  mod.rs        types (Calendar, Source, Colour, View), the CalendarStore trait, install(), changed()
  when.rs       When, Occurrence, window overlap, JSON shape
  recur.rs      RRULE/RDATE/EXDATE/override expansion
  ics.rs        ics parsing into events; fetching through the URL guard
  memory.rs     MemoryCalendars
  postgres.rs   PostgresCalendars (schema calendars, take_due / settle for ics)
  sources.rs    reading each source: desk, google (through the Runner), ics snapshot
  combined.rs   the combined read and dedup
  free.rs       free time
  refresh.rs    the ics and CalDAV refresh loop on every replica
  mac.rs        the Mac's calendars through Desk.app: the asks, the mirror, writes
  caldav.rs     CalDAV as iCloud speaks it: discovery, reports, sync, versioned writes
  icloud.rs     iCloud calendars: the login in the vault, refresh into the snapshot, writes
  ops.rs        what tools and routes both do
  tools.rs      calendar.* tools
  routes.rs     /api/desk/calendars…
  tests.rs      store contract (memory; Postgres in CI), recurrence, ics, combined, free, tools, routes
```

The Google reads use `library::refresh::Runner`'s production `HubRunner` path, generalised to a `ToolRunner` trait both modules use (`run(agent, owner, tool, args) -> Result<(Value, scopes), String>`), so there is one unattended gauntlet path. The feed runner keeps its feed-specific steps (inputs, select) on top of it.

## Desk (workforce-desk)

- **Views and sidebar.** `View` gains `calendars`; `restore/ui.ts` lists it. The sidebar gains a Calendars section (`calendars/CalendarsSection.tsx`, through `SideSection`): "Everything", each saved view, then "+ Add or new calendar".
- **Store.** `calendars/store.ts` (Zustand): the local hub's calendars, views, the open view, the visible range and mode, and the occurrences per range, read again on `calendars_changed`, on focus and every 60 s while open. `calendars/api.ts` mirrors the routes.
- **Pure layout.** `calendars/layout.ts`: week and day columns (overlapping events in lanes), month cells (four chips and "+n more"), agenda days, the now line, all-day rows, and conversion of `When` into the viewer's zone. Unit tested without React.
- **Components** (matching the mockup, on Desk's tokens: `--surface`, `--raised`, `--sunken`, `--border`, `--text`, `--muted`, `--faint`, `--signal`, `--on-signal`, `--signal-soft`, `--done`, `--blocked`, `--series1..8`):
  - `CalendarsView`: header (title, range, Today, Day/Week/Month/Agenda, Find a free time, + New event), the aside (mini month, calendars grouped by where they come from with ticks), and the grid;
  - `WeekGrid` (day and week), `MonthGrid`, `AgendaList`, `MiniMonth`;
  - `EventPopover`: title, when, "From *Work* · Google · work account", notes, Edit and Ask Desk;
  - `QuickCreate`: title, from/to, which calendar; Desk calendars save at once with Undo; connected calendars arrive in phase 4 with the real `BatchCard`;
  - `AddCalendar`: the sheet with Google (accounts and their calendars as toggles, "Connect another account" through Connections' sign-in), Calendar link, New Desk calendar, and (phase 2/3) This Mac and iCloud, plus "Or ask Desk".
- Calendars shows only when the local hub declares `desk.calendars`.

## Phase 2: every calendar on the Mac (EventKit)

**Which process holds the permission.** The hub runs in **Desk Helper** (`desk-hubd`), started at login by `SMAppService` from the LaunchAgent `xyz.driftwerk.desk.helper`. A launchd-started program is its own *responsible process* for TCC; being inside Desk.app's bundle doesn't make it Desk, so a prompt from the hub would be attributed to "Desk Helper", a background program that may not be able to prompt at all, and would need its own usage string. Desk Agents and Desk Memory are the helper's children and inherit that. So:

- **EventKit lives in Desk.app's own process** (the Tauri app), through `objc2-event-kit`. Desk.app is the foreground app the person sees, so the one prompt ("Desk would like to access your calendars") comes from Desk, once, when the person picks "Calendars on this Mac".
  - Info.plist gains `NSCalendarsFullAccessUsageDescription` (macOS 14+) and `NSCalendarsUsageDescription` (macOS 13, Desk's minimum): "Desk shows your calendars beside your other ones, and adds events when you say so."
  - `entitlements/Desk.entitlements` gains `com.apple.security.personal-information.calendars`, the hardened runtime's calendar resource access (Desk already carries `com.apple.security.device.audio-input` the same way). It is signed onto Desk.app only, not the helpers.
  - It asks with `requestFullAccessToEventsWithCompletion:` on macOS 14+ and `requestAccessToEntityType:completion:` on 13, and reads `authorizationStatusForEntityType:` first so it never asks twice. Denied says "Calendar access is off for Desk. Turn it on in System Settings › Privacy & Security › Calendars," with a button opening that pane (`privacy::Pane::Calendars`); macOS 14's "Add Events Only" (write-only) says to choose Full Access there. Each read checks access again after it, so access revoked mid-read is said, never kept as an empty calendar.
- **The native link** is the one the crew relay already uses, not a new socket: Desk.app's native side long-polls `GET /api/desk/calendars/mac/relay` on the local hub through `Broker::relay_local` (the hub's own token), runs each ask against EventKit on its own thread, and posts the answer to `…/relay/{id}`. The asks are `calendars`, `events {calendar, from, to}`, `save {calendar, event?, occurrence?, starts?, span, title?, when?, notes?, location?}` and `remove {calendar, event, occurrence?, starts?, span}` (`span` is EventKit's this / future; `starts` is where the mirror last saw an occurrence that was moved off its date, so Desk.app looks for it there as well as a day either side of its date). On `EKEventStoreChangedNotification` it posts `…/changed`, and the hub sends every Mac calendar again (one resend at a time; changes during one make one more after it). The asks wait in `desk_pickup::Pickup`, the same in-process queue the crew relay uses.
- **The mirror.** The hub keeps Mac events in `calendars.mirrored` for a rolling window (30 days back, 400 days ahead), sent on add, on `changed`, after each write, and at least daily while Desk is there (a 15-minute check). Reads (UI, agents, feeds) come from the mirror, so agents see Mac calendars while Desk's window is closed; each Mac calendar says when it was last sent if that is more than an hour ago, or that it hasn't been sent yet.
- **Writes** are relayed to Desk.app while the link is up, after the same ask-first; with no link they're refused in words ("Open Desk on your Mac to change its calendars."). Moving every occurrence of a repeating Mac event is left to Calendar on the Mac (EventKit only moves this one or this and the future ones); new repeating events and invitations are left to Calendar and Google, in words.
- **Dedup.** An event several calendars share, by iCalendar UID and start, or by the same title, time and guests organised alike (DW-1103: the same organiser, or one unknown where the event has guests or is all-day), shows once, from a calendar you can write to, then one read directly (Google, iCloud, a link) before the Mac's, then the calendars' order. It lists the others in `Occurrence.elsewhere` and says "Also on …" in `Occurrence.also`. A writable copy is preferred so Edit stays; among those, the direct source, because it is current without Desk and writes go straight to it.
- **Replicas.** The Mac source exists only on the hub Desk runs on a Mac (macOS with `[desk]` started), which is one process by construction, so the in-memory pickup holds. Elsewhere `sources.mac` is false, Desk.app's relay routes answer 404, and every ask (offer, add, write, resend) is refused before anything is queued. The mirror is in Postgres, so nothing is lost on a restart.
- Tests: the link protocol against a fake EventKit; Desk's TS for the permission states; no test triggers a real prompt.

## Phase 3: iCloud by CalDAV

- **The login.** Desk's iCloud pane takes the Apple ID and an app-specific password (with the steps to make one at account.apple.com), `POST /api/desk/calendars/icloud` checks them with a principal `PROPFIND`, and only then keeps them in the person's own vault tier. A person may connect several Apple IDs; each calendar reads with its own, and each can be disconnected alone. A refusal says "Apple didn't accept that Apple ID and app-specific password…". It is not a Connections connector: those are agents' tools, and no agent gets this password.
- **Discovery:** `current-user-principal` → `calendar-home-set` → the calendars (`displayname`, `calendar-color`, `supported-calendar-component-set` with `VEVENT`, write privilege), each address resolved against the URL that answered. Credentials go only over https to `*.icloud.com`; redirects are followed by hand and checked each hop.
- **Reads** are cached like ics, in the snapshot, fetched every 15 minutes by whichever replica takes the lease. With a sync token, `sync-collection` gives the changed and removed resources and a multiget reads only the changed ones; a stale token (`valid-sync-token`) reads the whole window again. Without one, a same `getctag` reads nothing, and a new one lists the window's etags and reads only those that differ. The first read is `REPORT calendar-query` with a time range (90 days back, 400 ahead). Each resource's events are parsed by `ics.rs` and expanded by `recur.rs`.
- **Writes** go through the same ask-first. The resource is read again by its href and must still be the version kept; the change is made by `ops::edits` / `ops::removals` (the Desk rules for this / following / all) and written back onto the resource's own components, keeping their time zone and the rest of the iCalendar; then `PUT` with `If-Match`, or `DELETE`, and a new series split off is `PUT` with `If-None-Match: *`. A 412 says "It changed in iCloud since it was last read, so nothing was changed…". After a write the calendar is due at once.
- **Replicas.** Nothing is held in memory: the login is in the vault, the state in Postgres, and the ics lease gives each calendar to one replica at a time.
- The AddCalendar "iCloud by password" pane, and `calendar.connect { icloud }` once the password is in the vault.

## Phase 4: moving and editing with ask-first and Undo

- Drag to move and drag the bottom edge to resize in day and week; drag between days in month. A focused event moves the same way from the keyboard: Alt+arrows move it (a quarter hour up or down, a day across, a week up or down in month), and Alt+Shift+arrows pull its end (a quarter hour up or down, a day across). Every change posts `POST /api/desk/calendars/act`: Desk calendars save straight away; connected ones show the real `BatchCard` beside the grid while it asks.
- Undo for 10 minutes (`calendars.undo`) on every change to a Desk or Google calendar, unless the event changed since (a Desk event's revision, a Google event's `updated`); a removed repeating Google event and Mac and iCloud changes offer none.
- Recurring edits ask "This event / This and following / All events".
- The quick-create popover offers every writable calendar.

## Phase 5: the free-time card in chat, the agenda widget and Needs you

Re-checked before it started: the widgets (DW-980 phase 2), widgets in chat (phase 5) and the built-in feeds (phase 6a: `library::builtin`, a `Stream` the hub serves live as the reader) are on main. So the agenda is a built-in stream, not the `calendar.agenda` tool first planned: a tool-backed feed is fetched on a schedule by the feed runner as its owner and kept, which would keep a copy of the person's calendar in `library.snapshots`; a stream is read live as whoever looks, keeps nothing, and is identical on every replica. Agents already read the same events with `calendar.events`.

The approved mockup's Chat artboard is the reference: the boss's answer to "When am I free Thursday for an hour with the team?" with the day strip under it, and the Home dashboard's "Today" agenda beside it. The mockup's amber "Needs your OK" card is replaced by Desk's real `BatchCard`, as in phase 4. The mockup's "leave by 10:40" is left out: no source knows travel time.

### The free-time card

**The tool.** `calendar.show` (`Op::Show`) takes what `calendar.free_time` takes (`from`, `to`, `zone`, `minutes`, `day_start`, `day_end`, `weekends`, `view`, `calendars`, `people`, `account`) plus `calendar` (the ref Hold and Send invite write to) and `title` (what a hold or invite is called). It checks them as `free_time` does, with the same `window()`, `Wanted::checked` and `Teammates::checked`, and refuses more than 7 days ("Show at most 7 days at a time; calendar.free_time reads longer.") and a `calendar` that isn't the person's or can't be written to. Then:
- in Desk (`workforce_agent::runner::current_desk()`), it answers `{ line, said }` where `line` is the directive, with every value quoted:
  `::calendar[Free time, Thursday 24 December]{from="2026-12-24T00:00:00Z" to="2026-12-25T00:00:00Z" zone="Europe/London" minutes="60" day_start="09:00" day_end="17:00" people="sam@example.com,lee@example.com" calendar="google:<uuid>" title="Team time"}`,
  and `said` tells the agent to put it on a line of its own, as `library.show` does. It reads nothing: the card reads live.
- anywhere else (Slack, email), the line is the slots in words, found with `ops::free` ("Free for everyone on Thu 24 Dec: 10:00–11:00, 14:00–15:00."), so no channel shows a raw directive.

The label is the window's days in the zone ("Free time, Thursday 24 December", "Free time, Mon 21 – Fri 25 December"). A title loses `"` and line breaks and is cut to 200 characters, so it always fits in a quoted attribute. `reach()` is `Reads`, `effect()` is `Effect::None`, and like `free_time` it reads outside content.

**Teammates, checked once.** `Teammates::checked` (in `ops`, used by `free_time`, `show` and the route) refuses more than 20 people and anything that isn't an address ("\"sam\" isn't an email address."), and drops repeats.

**One free-time read.** `ops::free` returns `Free { slots, read, teammates }`, where each `Teammate { email, busy: Vec<Slot>, problem: Option<String> }` is in the order asked. Google's free/busy answer names an error for a calendar it can't see (`errors: [{ reason: "notFound" }]`); that person's `problem` says "Google can't see when sam@example.com is busy, so they aren't counted.", rather than counting them free without saying so. `combined::busy` is rewritten over `combined::busy_occurrences(&Combined, &Window) -> impl Iterator<Item = (&Occurrence, Slot)>`, so the person's own busy spans and their titles come from the one rule (busy only, all-day as whole days in the zone). `free::find` is unchanged and stays the one function that finds slots.

**The route.** `POST /api/desk/calendars/free` gains `people` and `account` in its body, and answers
```json
{ "slots": [{ "start", "end" }], "day_start": "09:00", "day_end": "17:00",
  "busy": [{ "start", "end", "title", "calendar" }],
  "teammates": [{ "email", "busy": [{ "start", "end" }], "problem"? }],
  "problems": [{ "calendar", "said" }] }
```
`slots` keeps its shape, so Find a free time is unchanged; `day_start` and `day_end` are the hours the hub used, so Desk never keeps its own defaults. The route reads teammates with the boss agent, as `calendar.free_time` does with the turn's agent.

**Hold and Send invite go through phase 4's path.** `acts::Act::Create` gains `hold: bool` and `invite: Vec<String>` (both `serde(default)`, left out when empty, so changes already kept still read). `acts::act` applies them before anything else:
- `hold` turns the fields into a hold with the same function the tool uses: `tools::held` is split so its pure part, `hold(Fields) -> Fields` (busy, "… (hold)", "Hold" when untitled), serves both. A hold with guests is refused in the tool's words.
- `invite` on a Desk calendar is refused in the tool's words (one `const`), before anything is made; on a Mac or iCloud calendar the tool's own check refuses it before the person is asked. On Google, `Act::call` passes it as the tool's `invite`, so the card lists the guests and Google sends the invitations.
Desk calendars save at once with Undo; every other calendar is asked on the real card, with Undo on Google as in phase 4.

**Desk.**
- `rooms/Message.tsx` composes one host directive from Library's and Calendars': `calendar` goes to `calendars/FreeCard`, `widget` and `app` to `libraryDirective` as now (`directiveNames` both lists).
- `calendars/freeTime.ts`, pure and tested (`freeCard.ts` would differ from `FreeCard.tsx` only in case):
  - `cardAsk(attributes)` reads the directive's attributes strictly: instants that parse, `to` after `from`, at most 7 days; a zone `Intl` knows; whole minutes 5–1440; `HH:MM` hours; at most 20 addresses; a `kind:<uuid>` calendar; a title of at most 200 characters. Anything else is said in words ("This free-time card can't be drawn: …"). The attributes are the agent's words, so nothing else is believed, and the hub checks them all again.
  - `scopeOf(ask, calendars, views)` is the calendars the card reads, chosen as the hub chooses them: the ones it names, else its saved view's shown ones, else every shown one.
  - `strips(ask, answer, scope, now)` lays out one strip per day shown (weekdays unless `weekends`): hour ticks over `day_start`–`day_end` in the card's zone, a row for you (busy spans coloured by their calendar's `--series{n}`, titled) and one per teammate (busy spans in `--faint`, "Busy"), and the day's slots as buttons placed as `left`/`width` percentages, using `layout.ts`'s `wall`, `instantOf`, `minutesOf` and `freeOn`. A span is clipped to the day; one outside it isn't drawn.
  - `pickedSpan(slot, minutes)`: what Hold and Send invite make, `minutes` from the slot's start.
  - `targetOf(calendars, wanted)`: the calendar written to: the directive's if it is writable, else the first writable shown Google calendar, else the first writable one.
- `calendars/FreeCard.tsx` draws it as the artboard does, on the theme's tokens, in a `section` named for its day: the header ("Thursday 24 December · 09:00–17:00", and "times in Europe/London" when that isn't the viewer's zone), the strips, a legend of the calendars and "Teammates' busy time" and "Free for everyone", then Hold, Send invite (only with teammates; enabled on a Google calendar, otherwise "Invitations go from a Google calendar"), "on" a select of writable calendars, and Open in Calendars (that day's week with Find a free time on).
  - It reads `calendarsOf(calendarsHub).free(...)` when shown, again on `calendars_changed` (a `seen` count the store bumps in `calendarsMoved`), and every 60 s while mounted. A card whose days are over says "This was for Thursday 24 December, which has passed." and reads nothing. Without Desk's own hub, or one that keeps no calendars, it says so.
  - Calm chat: the strip area's height is fixed by the rows the directive names (you plus each teammate, per day), so the card is the same height while it reads, when it's drawn, and when it fails.
  - Hold and Send invite post `act` through one `useCardAct` hook in `calendars/cardAct.ts`: made at once says "Held Thursday 14:00–15:00 on Personal." with Undo; asked shows the real `BatchCard` under the card, and on `calendars_changed` the hook reads `acts/{id}` and says how it ended, with Undo while it can be taken back. The card holds its own act state, so it never touches the Calendars view's notice.
  - Old messages re-read whenever they're drawn: the card always shows the calendar as it is now.

### The agenda widget

**The stream.** `library::builtin::Stream` gains `Agenda`, with its own fixed feed and widget ids (`…0005`, `…0105`), feed "Your calendars", widget "Agenda" ("Today and the next few days, from every calendar you show."), and `signals() = [DeskSignal::Calendars]`.
- `HubStreams::frame(Agenda)` reads `calendars::ops::agenda(parts, person, now)`, with `Parts::of_hub()` and the caller's person, as the calendar routes use them. It covers today and the next 3 days in the hub's zone (`hub_zone()`: Desk's own hub is the person's computer, so its zone is theirs), the shown calendars, through the one combined read.
- Columns: `start` and `end` (dates), `all_day` (yes/no), `title`, `calendar` (its name), `colour` (its slot, 1–8), `location`. An all-day event's dates are its floating dates at midnight UTC; the view reads them back as dates, so they never shift.
- A hub that keeps no calendars answers "This hub keeps no calendars." A read where every calendar failed answers their problems in words; otherwise the events that did read show.
- Not added to the Overview: people already have theirs, and a person adds the agenda from the Library or asks Desk to pin it ("Pin today's agenda to my Home dashboard.").

**The `agenda` view.** Widgets have no view that draws an agenda (a `table` loses the colours and what's past), so `@workforce/rich` and `library::widget` gain one, for any feed:
```json
{ "kind": "agenda", "start": "start", "end": "end", "title": "title",
  "all_day": "all_day", "label": "calendar", "colour": "colour" }
```
`start` and `title` are required; the rest are optional columns, checked like every view's. `validateWidget` and `widget::validate` accept and refuse the same documents (new goldens: one agenda, one without `start`).

`widgetViews.ts` decides what it shows, pure and given `now` and the viewer's zone:
- Rows grouped by day, "Today", "Tomorrow", else "Thu 24 Dec". All-day rows first in each day, saying "All day". An event that began before today and is still on shows under today.
- Times in the viewer's zone. Rows that have ended are faded. A `colour` of 1–8 colours its dot `--rich-series-n` (Desk sets these from `--series1..8`, so it matches the calendar); any other value uses the accent.
- The next event that hasn't started gives the "Next" line: "Next: Dentist at 11:00." with ", in 25 minutes" within the hour, and "It overlaps Design review by 30 minutes." when it overlaps another timed event.
- The first 50 events, saying so when there are more. A frame with none, or none with a start and a title, shows the empty state every view has.
- A part with an agenda moves on each minute while it's drawn, so what's past fades and the Next line counts down without a re-read.

`WfWidget` draws it as `WfAgenda`, in `styles.css` with the `--rich-*` tokens.

**Desk.** `library/builtins.ts` knows the agenda stream. Its rows come from Desk's own hub only, since calendars are kept there, so `composed` adds no other hub's rows to it. `hubs/follow.ts` reads the feeds `calendars_changed` moves (`readMoved`) beside `calendarsMoved`. The minute's re-read of watched feeds already rolls the agenda over at midnight and catches Google and iCloud changes, which push nothing. `hub.ref` moves to the hub commit with the new view.

### Needs you

Invitations that need an answer become Needs you items in Needs you part 3, where the calendar source's stored settings (from part 2) are read. They are left out of this ticket's phases because part 3 owns the item kinds and their answers.

### Replicas

Nothing in this phase is held in a process. The card's reads and the agenda are computed per request from Postgres and the sources; a change asked on the card is the phase 4 act, kept in `calendars.undo` and claimed by whichever replica wins the go-ahead; `calendars_changed` reaches every replica's links through `session_push` over NATS. No migration is needed.

## Edge cases

| Case | Behaviour |
|---|---|
| A Google account is disconnected or its token revoked. | That calendar's problem says so with the fix; the rest show; the calendar stays so reconnecting restores it. |
| A Google calendar is unsubscribed or deleted at Google. | 404 → problem "Google says this calendar isn't there any more. Remove it?" |
| The agent a calendar reads with is removed. | Problem "The agent this calendar reads with is gone. Ask Desk to take it over." `calendar.connect` again moves it. |
| The same calendar added twice. | Refused by the unique source index: "Work is already in your calendars." |
| An ics link that redirects to a private address, is huge, or isn't ics. | Refused with words; the snapshot keeps the last good events. |
| An ics link that stops updating. | Kept, with "Last updated 3 days ago" after three failed refreshes. |
| A recurring rule with no end. | Expanded only within the window, bounded. |
| An all-day event across a daylight-saving change or seen from another zone. | Floating dates; never shifts. |
| A timed event that spans midnight. | Shown in both days' columns, clipped. |
| Two people's views. | Owner-only everywhere; another person's id is "There's no such calendar of yours." |
| Two saves of one Desk event. | `revision` compare-and-swap; the loser gets the current event and "It changed meanwhile; here it is now." |
| A hub restart mid-refresh. | The lease lapses after 2 minutes; any replica takes it again. |
| A replica on the previous build gets `Relayed::Signal{calendars}`. | It drops the unknown variant, as old relays do. Tested. |
| A memory hub (no Postgres). | The memory backend behaves the same within the process; the contract tests run against both. |
| A window over 92 days, or `to <= from`. | Refused in words. |
| An event with `end <= start`. | Refused in words. |
| Zone names Desk sends that the hub doesn't know. | Refused: "That isn't a time zone I know." |

## Tests

**Phase 1, hub:**
- **Store contract** against `MemoryCalendars` and, in CI, `PostgresCalendars`: add, list in order, change, remove (with cascade); the unique source; Desk events create, update with revision, delete; overrides and skips; views create, rename, unique names; ics `take_due` gives a snapshot to one taker, the lease lapses, `settle` backs off and keeps the last good events; `reassign` and `forget`; owner-only reads.
- **When:** all-day overlap in different zones, timed overlap, midnight spans, the JSON shape both ways.
- **Recurrence:** weekly across a daylight-saving change in London stays 09:00 local; `EXDATE`, `RDATE`, overrides, `UNTIL` and `COUNT`; the 1000 bound with `cut`; a broken rule yields the first instance and a problem.
- **ics:** parse a fixture with `TZID`, `VALUE=DATE`, floating times, `DURATION`, `RECURRENCE-ID`, `STATUS:CANCELLED`, `TRANSP`; `webcal` mapping; the URL guard refuses private addresses and redirects to them; size and type refusals; 304 keeps the snapshot.
- **Combined:** sources in parallel; a failing source becomes a problem and the others still show; a view's calendars only; hidden calendars left out; sorting; the 92-day limit.
- **Free:** merging, working hours, weekends, rounding, all-day busy, free events ignored, teammates' busy times, a slot at the very end of the window.
- **Google source:** over a fake `ToolRunner`: the call made (`account`, `calendar_id`, `time_min/max`, `single_events`), mapping of `dateTime`/`date`/`transparency`/`responseStatus`, and errors in words.
- **Tools:** each tool's success and refusals in words; another person's calendars are invisible; `reach()` and `effect()` as declared; `approval_requirement_for` holds a connected-calendar write and not a Desk one; `approval_view` says what the write does; a write after the go-ahead calls the Google tool with the right arguments (fake registry).
- **Routes:** list, add (each source), change, remove, events, free, Desk event writes with revision, views; another person's id is not found; the signal goes to the owner.
- **Signals:** a write signals the owner; an old-build relay drops `calendars` cleanly.
- **Library:** a `calendar.*` or `google.calendar.*` feed can't be shared.

**Phase 1, Desk:** `layout.ts` (lanes, month cells, agenda grouping, the now line, zones and all-day), the store (reads on signal, per-range keeping), the sidebar section, the view's modes and show/hide, the popover, quick-create with Undo, the AddCalendar sheet's Google, link and new panes, and Find a free time drawing slots.

**Phase 2:** the mirror's store contract (memory and Postgres); the native link's protocol with a fake Desk taking the asks; reads from the mirror while the link is down, and the stale and never-sent words; writes refused without a link, and the spans they relay; dedup with Google; denied and restricted access in words; Desk's fake EventKit layer and its permission states (not asked, granted, denied with the System Settings button).

**Phase 3:** against a fake CalDAV server: discovery, a wrong password in words, the first read, the sync-token delta, a stale token, the ctag and etag path, `If-Match` writes, a skip, a create, and the 412 path; the resources' store contract (memory and Postgres).

**Phase 4:** drag and resize maths; act as a click-go-ahead; the `BatchCard` when it asks; Undo within and after the window; "this / following / all".

**Phase 5, hub:**
- `calendar.show`: the directive line in Desk (quoted values, the label in the zone, a title with quotes and line breaks taken out and cut), the slots in words elsewhere, and its refusals (over 7 days, a calendar that isn't the person's or is read-only, bad people); `reach()` and `effect()`.
- `Teammates::checked`: the 20 bound, addresses only, repeats dropped.
- `ops::free`: teammates in the order asked, each with their busy spans; one Google can't see has a problem and isn't counted; the person's busy spans carry title and calendar; free events and hidden calendars stay out.
- The `free` route: `people` read through the boss agent with the fake registry, the answer's shape with `day_start`/`day_end`, and Find a free time's `slots` unchanged.
- `act` with `hold` on a Desk calendar makes "Team time (hold)", busy, with Undo; `hold` with guests and `invite` on a Desk calendar are refused in words and make nothing; `invite` on Google reaches the card's Invites and, after the go-ahead, Google's `attendees`; an act kept before this reads.
- `Stream::Agenda`: its frame from a memory store with a Desk calendar and a fake Google one (timed, all-day as floating dates, a hidden calendar left out, colour and name), no calendars in words, every calendar failing in words; its ids and signals; its widget validates and names only its stream's columns.
- `widget::validate` and the goldens: the agenda view accepted, and refused without `start`.

**Phase 5, Desk and rich:**
- `freeCard.ts`: `cardAsk` for good attributes and each refusal; `strips` (ticks, clipping, spans outside the day, teammates in grey, slots placed, weekends left out); `pickedSpan`; `targetOf`.
- `FreeCard`: draws the strip from a fake hub answer, picks a slot, Hold on a Desk calendar says it's done with Undo, Hold on Google shows the real `BatchCard` and says how it ended on `calendars_changed`, Send invite only with teammates and only on Google, a card for past days reads nothing, no calendars hub in words, and the same height loading and drawn.
- The composed host draws `calendar`, `widget` and `app` directives.
- `widgetViews.ts`' agenda: grouping and day names, all-day first and floating, ongoing from yesterday under today, faded past rows, colours, the Next line with "in N minutes" and the overlap, the 50-row cap; `WfAgenda` draws it.
- `builtins.ts`: the agenda's rows only from Desk's own hub; `calendars_changed` reads the agenda again.

## Phases (stacked PRs, each shippable)

1. **Calendars, combined (hub + Desk).** Hub: the `calendars` module, V001, the Desk/Google (multi-account)/ics sources, recurrence, ics refresh, the combined read, free time, the `calendar.*` tools, the routes, the signal and feature, identity lifecycle, the Google `ViewSpec`s, the Library share refusal and the docs page. Desk: the sidebar section, the Calendars view (day, week, month, agenda, mini month, now line, show/hide, colours, saved views), the popover, quick-create on Desk calendars with Undo, Find a free time, and the AddCalendar sheet for Google, links and new Desk calendars.
2. **Every calendar on the Mac.** EventKit in Desk.app, the native link, the mirror (V002), dedup, the This Mac pane.
3. **iCloud by CalDAV.** The login, the source (V003), the iCloud pane.
4. **Editing and moving with ask-first and Undo** (V004), recurring edit choices, quick-create on every writable calendar.
5. **The free-time card in chat, and the agenda widget**: `calendar.show`, the `calendar` directive's card with Hold and Send invite through `act`, the richer `free` route, `Stream::Agenda`, and the `agenda` widget view.
