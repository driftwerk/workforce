# Dashboards, widgets, apps and feeds (DW-980)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Goal

Desk gets three new sidebar entries next to Boards and Grids: **Dashboards**, **Apps** and **Library**. Agents build the things in them, and the person lays them out:
- a **feed** is a named, live source of data;
- a **widget** shows feeds;
- an **app** is a widget with actions;
- a **dashboard** arranges widgets and apps on a 12-column grid.

Any agent can make them and show them inline in the chat:
- the boss Desk;
- the person's other local agents;
- remote agents on hubs the person talks to through Desk, such as a team hub's agents or a hub boss link.

The approved mockup is the reference for every screen. It has four artboards: Main (a dashboard with Edit layout), Library, App, and Chat inline.

The Floor stays until Dashboards can replace all of it. The last phase turns its pieces into built-in widgets and retires it.

## Rules for the implementation

- **Complete PRs.** No TODOs and no partial implementations. Every PR ships something whole and usable.
- **Code style.** Idiomatic, functional Rust and TypeScript that follow the patterns already there:
  - the `notices` store (async trait, memory and Postgres backends, `install()`, Desk routes);
  - the `take_due … FOR UPDATE SKIP LOCKED` lease;
  - the `DeskSignal` push;
  - the `desk_themes` tool family;
  - the monitors' `GovernedInvoker` gauntlet;
  - `@workforce/rich`'s validators and renderers;
  - Desk's `grids/engine.ts`.
- **Comments.** Write only the ones that are strictly needed.
- **No duplicated code.**
  - There is one validator per spec in each language. Rust and TypeScript are held equal by a golden corpus under `fixtures/widgets/`, the way `fixtures/charts/` holds the chart validators equal.
  - There is one feed runner, used by the refresh loop, the preview tool and the read route alike.
  - Desk has one layout engine, `grids/engine.ts`, for both Grids and dashboards.
- **Migrations.** Additive only, in the store's own folder `crates/hub/migrations_library/`, and each gets its line in `migrations.lock`. Its own folder and schema mean it never races the version numbers of other stores' migrations.
- **Replicas.** Every part works with two or more hub replicas. No state that matters is held in one process.
- **Plain words.** Every message a person reads, and every tool result an agent reads, is in plain words. Ids appear only inside brackets.

## Concepts

### Where things live

| Thing | Lives on | Owned by |
|---|---|---|
| Feed, widget, app | The hub of the agent that made it: the local hub for the boss and the person's local agents, the team hub for a team agent. | The person the agent made it for. |
| Feed snapshot (the cached data) | The same hub, in Postgres, shared by its replicas. | The feed. |
| Dashboard and its placements | The person's own local hub, which Desk runs. | The person. |

A dashboard may place items from several hubs. A placement names the item's hub by its **stable hub identity**, which is the hub's `hub_id` from its `hello` frame, and never by Desk's local account id. Desk resolves that identity to a paired hub at render time. When no paired hub has it, the area says "This is on a hub Desk isn't linked to any more" and offers Remove.

### Feed

A feed has:
- a name and a description;
- an owner (a person);
- an **agent**: the hub agent whose tools it runs with;
- a **source**;
- a **select** that turns the source's answer into a frame;
- a **refresh**.

**Source.** One shape covers connectors, wasm skills and combinations:

```json
{ "tool": "datadog.metrics_query", "args": { "query": "sum:hub.errors{*}.as_count()", "from": "-1h" },
  "inputs": { "invoices": "<feed id>" } }
```

- `tool` is any tool in the agent's registry that only reads. Connector reads and wasm skill tools are both tools, so they need no separate source kinds.
- `inputs`, when given, names other feeds of the same owner on the same hub. Their current frames are passed to the tool as `args.inputs.<name>`. This covers "FreeAgent → skill: cashflow" and combinations such as Slack data shaped by code.
  - A cycle is refused, and so is a chain deeper than 3. Two inputs may share an input of their own.
  - Saving checks the chain, and so does publishing a version, since the version that runs may read other feeds than the one it replaces.
  - Reading a feed watches its inputs too, so they refresh on their own schedule. A refresh hands on the inputs' frames as they are kept at that moment.

**Reads only.** A feed refreshes unattended and often, so its tool must never change anything. The define step refuses a feed whose tool isn't a known read, and every run asks again, because a skill can be updated or a tool re-registered after the feed was saved. One predicate, `library::feed::reads_only(tools, skills, name, args)`, decides this, and it holds when any of these is true:
- `Tool::reach(args)` is `Some(Reach::Reads)` for this call's own arguments;
- the tool **always reads**, whatever it's asked:
  - the name is one of an adapter's `READ_TOOLS` (`read_only_adapter_tools()` plus the bank, GitHub, email and Notion read lists, gathered in one new `workforce_skills::adapters::feed_read_tools()`); or
  - it is a wasm skill tool whose manifest has no `allowed_hosts`, asks for no capability but `http` (which reaches nowhere without hosts), `config` and `tools`, and whose every `permissions[].tool` always reads by this same rule. `store`, `memory`, `vault`, `nats` and `artifacts` can all keep something, so a skill with any of them is refused.

A skill's permitted tools are never judged by `reach`: the skill calls them with arguments of its own, and a tool that reads for one call can write for another (`view_attachment` with `save_to`). The Library's own tools, and the families no skill may be granted (`vault.`, `system.`, `exec.` and the rest of `DENIED_TOOL_PREFIXES`), are refused outright.

The refusal names the tool and says why: "A feed only reads, and datadog.monitors_mute changes things. Use a read such as datadog.monitors_list, or make an app action for it."

**Select.** This is how the source's JSON becomes a **frame**: `{ columns: [{ key, label, type }], rows: Cell[][] }`, with `type` one of `text`, `number`, `date` or `bool`.

```json
{ "rows": "/series/0/pointlist", "columns": [ { "key": "at", "label": "Time", "type": "date", "at": "/0" },
                                               { "key": "errors", "label": "Errors", "type": "number", "at": "/1" } ] }
```

- `rows` is a JSON pointer to the array of rows. Each column's `at` is a pointer within one row.
- With no select, the answer must already be a frame, as a wasm skill that shapes data returns it.
- Cells that don't match their type become `null`; they never fail the feed. The frame counts how many it nulled, and the preview tool reports that count.
- **Limits:** 40 columns, 2000 rows (the same as `@workforce/rich`'s `MAX_COLUMNS` and `MAX_ROWS`), and 512 KiB once serialized. Over a limit, the rows are cut and the frame says `cut: true`, which widgets show as "Showing the first 2000 rows".

**Refresh.**

| Mode | Meaning | Interval |
|---|---|---|
| `live` | Refreshed every `every_secs` while someone watches it. | Default and minimum 15 s. |
| `every` | Refreshed every `every_secs` while it's watched or placed on a dashboard. | Default 1 h, minimum 60 s. |
| `on_open` | Refreshed when someone opens it and it's older than `max_age_secs`. | Default 5 min, minimum 60 s. |

- A feed nobody watches or has placed never refreshes by itself.
- A feed whose input has no data yet looks again in 15 s, saying "Its input 'x' has no data yet; it's waiting for it." Waiting isn't a failure, so it doesn't lengthen a later backoff.
- A feed whose input was removed fails, saying "Its input 'x' was removed from the Library; give it another input.", and backs off.
- A suspended owner's feed waits, looking again every 5 minutes, and runs nothing until they're back. Waiting isn't a failure, so it resumes at once.
- A failure backs off: the next try is at `min(every × 2^failures, 1 h)`. The last good frame stays, with the error beside it in plain words, such as "Datadog said the API key is wrong (at 14:02). Showing what it had at 13:47."

**Personal data.**
- A refresh runs inside `workforce_agent::personal::scoped_with(∅, …)`, and the snapshot keeps the run's `scopes()` (DW-965) as `sealed_scopes`.
- A feed whose snapshot carries sealed scopes, such as a bank feed:
  - is readable only by its owner;
  - can't be shared (`shared: true`);
  - hands its sealed scopes on to any feed that takes it as an input;
  - is never served to a caller other than its owner.
- The run goes through `execute_gated`, which marks the run with the scopes of what it read (`personal::calling` and `personal::answered`). A refresh of a bank tool is sealed by that call itself.
- Once the bank-detail redaction paths (DW-974) land, they apply to the tool's output before the frame is taken, because the runner goes through the same tool execution.

### Snapshot cache, across replicas

`library.feed_snapshots` holds one row per feed (it's created with the feed, due at once):
- `frame`, `fingerprint` (a sha256 of the canonical frame), `fetched_at`, `error`, `failures`, `sealed_scopes`, `next_at` and `lease_until`;
- `version`, the feed version it was made from. A new published or draft version makes the row stale at once.

Nothing is cached in process.

- **Refresh loop.** Every replica runs `library::refresh::run` every 5 seconds. It takes due feeds with the `take_due` pattern:
  - `next_at <= now`;
  - the lease is free;
  - watched (a watch row whose `until > now`) or placed;
  - `FOR UPDATE SKIP LOCKED`, limit 8, lease 2 minutes.

  Exactly one replica fetches a feed at a time, so Datadog is never asked twice. After the run, `settle` writes the frame or the error, clears the lease and sets `next_at`.
- **On open.** A read is a watch, so a stale feed someone opens is taken by the next pass (within 5 s) under the same lease. The read returns the current frame with `refreshing: true`, and the push tells Desk when the new one lands.
- **Push.** When `settle` changes the fingerprint, the hub signals `DeskSignal::Library` to each person watching the feed. The signal travels through `session_push` over NATS to every replica's `/ws/desk` links. Desk then reads again, asking only for the feeds it watches and sending the fingerprints it has, and gets back only the frames that changed.
- **The Library itself.** Saving, publishing or removing an item signals `DeskSignal::Library` to its owner too, so every Desk of theirs reads their Library list again (phase 2).
- **Watch.** A read is a watch: `POST /api/desk/library/feeds/read` upserts `(feed, person, until = now + 2 min)`. Desk reads every 60 s while a feed is on screen, so a closed screen stops the refreshing within 2 minutes.

### Widget

A widget is presentation only. Its spec is a small declarative document that Desk renders with its own components. Agent-written code never runs in Desk's page.

```json
{ "title": "Cash in and out, last 6 months",
  "parts": [ { "feed": "<feed id>", "view": { "kind": "chart", "chart": "bar", "x": "month", "y": ["in", "out"],
                                             "series_labels": ["Money in", "Money out"] } } ] }
```

**Views.** A view names frame columns and never holds data. Each one maps to a `@workforce/rich` renderer, or to a new small widget view in the same package.

| View | Columns it names | Renders with |
|---|---|---|
| `stat` | `value`, `delta?`, `tone?` (from the first row), `unit?` | New `WfStat`, as on the mockup's money tiles. |
| `chart` | `chart` (pie, bar, line, area or scatter), `x`, `y[]`, `stacked?`, `horizontal?` | `WfChart`, with the spec built from the frame. |
| `table` | `columns[]` (key, label, format, unit) | `WfTable`, inline mode. |
| `bars` | `label`, `value`, `max?` | New `WfBars`, for "Work right now" and "Who pays late". |
| `chips` | `label`, `tone?` | New `WfChips`, for the Slack themes. |
| `text` | `text` (from the first row) | `RichMarkdown`, with no rich blocks. |
| `stages` | `name`, `state`, `order?` | `WfDiagram` flow (direction right; state maps to tone: passed→good, running→accent, failed→bad, waiting→default), for live CI and pipelines. |
| `flow` | `from`, `to`, `label?`, `tone?` | `WfDiagram` flow, for any graph a skill computes. |
| `custom` | `html` | The sandboxed frame (see below). |

**Tones.** `good`, `warn`, `bad`, `accent` and `default` map to Desk's tokens (`--done`, `--working`, `--blocked`, `--signal`, `--muted`). The diagram's tone names are reused.

**Drawing a view from a frame** (`widgetViews.ts`, pure and tested, so `WfWidget` only draws):
- `stat` takes the first row; a numeric `delta` is signed and takes the `unit`.
- `chart` plots the first `MAX_POINTS` rows; empty or non-numeric cells plot as 0, and a scatter skips rows without numeric x and y. Series are named by `series_labels`, else their column's label.
- `bars` and `chips` show the first 50 rows and say so when there are more. A bar's length is its value over its row's `max`, else over the largest value.
- `stages` sorts by `order` (numbers numerically), and each step reads "Build (running)", so the state isn't told by colour alone.
- `flow` makes a node per distinct `from`/`to` value, and a row's `tone` colours the node it points at. Both diagrams stop at the diagram limits and say how much they show.
- A part with no frame yet says "Waiting for its data…"; one whose feed has no rows says so; a `custom` part says it's made with custom code until phase 4 draws it.

**Validation.** `library::widget::validate(&Value) -> Result<WidgetSpec, String>` in Rust, and `validateWidget` in `@workforce/rich`, accept and refuse the same documents. The golden corpus `fixtures/widgets/*.json` is generated from the TypeScript validator (`npm run goldens`) and run by both, as `fixtures/charts` already is for charts.
- At most 12 parts. A part's `feed` is a hyphenated feed id, kept lower-case.
- A column a view names is a key as feeds make them: letters, digits and `_`, at most 64.
- Optional labels (`title`, `unit`, `series_labels`, a table column's `label`) are trimmed and cut to `MAX_LABEL` characters, as diagram labels are; unknown fields are dropped. A chart keeps `stacked` and `horizontal` only where they mean something (not on a pie or scatter; `horizontal` only on a bar).
- A `custom` view's `html` is at most 65536 characters.
- Every `feed` must name a feed of the owner on the same hub.
- Every column a view names must be in that feed's current schema. This is checked at save time against the feed's latest frame (when it was made from the version the feed runs), else the columns its `select` takes; a feed with neither (a skill that answers a frame, never fetched) is checked when it has data, and the save says so. It's checked again at render time; a missing column renders "This widget needs the column 'month', which its feed no longer has."
- A shared widget shows its feeds to everyone on the hub, so saving one with `shared: true` is refused while any of its feeds isn't shared. Publishing a version checks its feeds again, as saving does.
- Optional labels are trimmed as JavaScript trims, in Rust too, so both sides drop the same ones. A `text` view's markdown draws a remote image only as a link, whatever the host allows.
- Labels follow the rich limits (`MAX_LABEL`).

**Custom code, the escape hatch.** A `custom` view is HTML that an agent wrote. It is rendered only inside `<iframe sandbox="allow-scripts" srcdoc=…>`:
- no `allow-same-origin`, so it can't touch Desk, its storage or its cookies;
- a CSP meta of `default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:`, so it has no network at all;
- data comes in only by `postMessage({frames, theme})` from Desk, and goes out only as `{height}` for sizing;
- the theme arrives as the resolved token values, so custom views follow the theme too.

A widget with a custom view shows "Made with custom code" in the Library. Custom views ship in phase 4.

**Theme.** Every view reads Desk's CSS variables (`--surface`, `--border`, `--text`, `--muted`, `--signal`, `--series1..8`, `--rich-*`), so a widget follows whatever theme is on its container. Nothing in a spec names a colour.

### App

An app is a widget spec plus `actions`:

```json
{ "actions": [ { "name": "explain", "label": "Explain picked lines in FreeAgent", "tool": "freeagent.explain_bank_transaction",
                 "for": "picked", "args": { "id": "{row.id}", "category": "{row.category}" },
                 "undo": { "tool": "freeagent.unexplain_bank_transaction", "args": { "id": "{row.id}" } } } ] }
```

- `for` decides what the action's templates bind to:
  - `none`: a button;
  - `row`: per row;
  - `picked`: the rows the person ticked in a `table` view, which then shows checkboxes;
  - `form`: a `WfForm` the app declares, with its fields bound as `{form.x}`.
- Templates only substitute cell and field values into JSON strings. There are no expressions.

**Running an action.**
- Desk calls `POST /api/desk/library/apps/{id}/act` on the app's own hub, with the version it showed, the action name and the bound values.
- That hub runs the tool as the person (`CURRENT_USER_ID`) in the app's agent, through the full tool path. Nothing is bypassed: the capability gate, policy and the approval router all apply.
- **The person's click is the go-ahead.** The request carries the app version it was shown. When the action is in that version as published, the hub records the click as the approval for exactly that call (DW-970's "your click is the approval"). An action in a draft, or one whose version no longer matches, goes through the normal approval path and lands in Needs you.
- **Undo.** A successful action keeps its undo call in `library.action_log` for 10 minutes. The toast's Undo runs that call the same way. An action with no `undo` says "This can't be undone" before the click.
- **Remote apps.** A remote app's actions always run on the app's own hub, through that hub's approval path. Desk only relays the click.

### Dashboard

A dashboard is stored on the person's local hub (`library.dashboards`). It has:
- a name;
- a layout of areas, as `Rect`s in twelfths exactly as `grids/engine.ts` keeps them;
- placements `{ area, hub, item, follow: "published" | "<version>" }`;
- `theme: "desk" | <theme id>`.

Layout presets reuse `PRESETS` (one, halves, thirds, quarters, focus) and add the mockup's "Sidebar + main" and "Big view + strip". Areas resize by their splitters (`moveSplitter`), and dropping between areas splits one (`split`).

**Theme override.** The dashboard container gets `cssVariables(derive(spec))` from the chosen theme and sets `data-theme`. Then it calls `refreshRichTheme()`, because charts only watch `html` and `body`. A theme that no longer exists falls back to Desk's theme and says so in the header.

Changes are compare-and-swapped on `revision`. A stale save gets the current dashboard and "Someone changed this dashboard meanwhile; here it is now".

### Library

The Library lists widgets, apps and feeds, filtered by kind, by status (All, Published or Draft) and by search over name, description, source tool and column names. `library.list` and `GET /api/desk/library` give each item `mine` (the reader owns it, so may publish, change or delete it), its `wired` (a feed's tool and refresh and its inputs; a widget's feeds, each with its name, tool and refresh, or a null name once removed) and its `used_by` (the reader's items that read it: widgets and feeds that take a feed as an input; dashboards join in phase 3). The route also gives each item's live `spec`, for the cards; `GET /api/desk/library/{id}` gives the same `wired` and `used_by` on its `entry`. Each item shows:
- what it's wired to: its feeds, their tools and their refresh, and an app's actions;
- where it's used: the dashboards that place it, counted from placements on the person's own hub;
- its look: "Follows the dashboard's theme".

The aside shows a widget live (`WfWidget`, its feeds watched through `useFeeds` while it's open; the owner sees their newer draft), and a feed's latest rows. Cards carry a small decorative strip drawn from their views' kinds, not a live render, so a Library page watches only the feeds of the item that's open.

### Versions and drafts

- `library.entries` holds one row per item, with `head` (the latest version) and `published` (a version, or null).
- `library.versions` is append-only: `(item, version, spec, note, agent, made_at)`.
- **Status.** An item is **Draft** while `published` is null, and **Published** otherwise. A published item whose head is newer shows "Published, with draft changes".
- **Saving** always appends a version. **Publishing** points `published` at a version. **Back to draft** clears it.
- **What renders.** Dashboards and other people see the published version. The owner's own inline view of a draft shows the head.
- **Deleting** is soft (`deleted_at`). Placements of a deleted item render "This was removed from the Library" with Remove.

### Inline in chat, local and remote

- `library.show` gives the agent a line to put in its reply: `::widget{id=<id> v=<version>}` or `::app{…}`.
- Desk draws it with a `RichHost.directive` for `widget` and `app` in the message host (`rooms/Message.tsx`). This is the path ticket directives already use, so `@workforce/rich` doesn't change for it.
- Slack and other channels show the directive's fallback text, which is the item's name and its Library link.
- **The owning hub is the conversation's hub, never an attribute.** Desk resolves the id against the hub the message came from. A directive has no `hub` attribute, and one is ignored if present.
  - So a remote agent's message can only ever show that remote hub's items, fed by that hub's feeds, and act through that hub's approval path.
  - A remote agent can't point a widget at the person's local feeds, and it can't make the person's click a go-ahead for a local write.
- Desk fetches the spec and the frames from that hub through `pairedHub`, as the person. Permissions are that hub's own, and no credentials travel: the token stays on Desk's native side, and connector credentials never leave the owning hub.
- **Live.** The remote hub's `/ws/desk` link carries its `library_changed` signal. When that hub can't be reached, the inline card keeps the last frame, greys it, and says "Can't reach the team hub right now. Showing what it had at 14:02." It recovers by itself when the link returns.
- **Place.** "Add to a dashboard" on an inline card makes a placement `{hub: <that hub's id>, item}` on the person's own hub. Remote agents can't place anything themselves.
- **Copy.** "Copy to my Library" copies the spec into the person's own Library as a draft. Its feeds become **linked feeds** on the person's hub: `source: { linked: { hub, feed } }`.
  - The person's hub never fetches them.
  - Desk reads a linked feed straight from its hub, as it does for inline cards.
  - So no hub ever reads another hub's data.

**Security rules, all tested:**
- A remote hub never reads the person's local feeds. Desk only sends feed reads to the hub that owns the feed, and specs from hub X bind only hub X's feeds, or linked feeds once copied to the person's own hub.
- Specs are validated on save (Rust) and again on render (TypeScript). Anything invalid renders as the plain fallback, never as a crash.
- Custom code runs only in the sandboxed frame.
- No credentials ever travel. Feeds run on their own hub with that hub's vault.

### Agent tools

`library.*` covers the Library and `dashboard.*` covers placing. Both are registered like `theme.*` on every agent, are added to the remote MCP `DEFAULT_TOOLS_ALLOW` and `FAMILY_TOPICS` (so Claude Code and other remote MCP clients get them too), and have an end-user docs page (`concepts/library`).

| Tool | Does | Effect | Phase |
|---|---|---|---|
| `library.list` | Lists items by kind, status and search, with where each is used. | none | 1 |
| `library.get` | One item: its head and published versions, what it's wired to, and for a feed its latest frame's schema and first rows. | none | 1 |
| `library.define_feed` | Creates a feed, or a new draft version of one. Checks reads-only, inputs and select. | none | 1 |
| `library.preview_feed` | Runs a feed definition once without saving, and returns its schema, the first 20 rows, nulled cells and any error. | none | 1 |
| `library.publish` | Publishes a version, or takes an item back to draft. | none | 1 |
| `library.delete` | Soft-deletes an item. Refused while dashboards place it, unless `force`. | none | 1 |
| `library.save_widget` | Creates a widget, or a new draft version of one. Validates the spec against its feeds. | none | 2 |
| `library.save_app` | Creates an app, or a new draft version of one. Validates the spec, the actions and their tools. | none | 4 |
| `library.show` | The line that shows an item inline in this conversation. | none | 5 |
| `dashboard.list` | The person's dashboards. | none | 3 |
| `dashboard.save` | Creates a dashboard, or renames it, sets its layout preset or its theme. | none | 3 |
| `dashboard.place` | Places an item in an area, a new area or the first free area. | none | 3 |
| `dashboard.remove` | Removes a placement. | none | 3 |

- Every call is the turn's person's (`desk_jobs::current_person()`), and only their items are visible.
- `effect()` is `Effect::None` and `reach()` is `Reads` for list, get and preview, tested as `desk_themes` does. They only touch the Library, so nothing asks.
- `library.get` and `library.preview_feed` return rows a connector held, so they say they read outside content, and the content guard weighs them as it does the connector's own reads.
- A refresh runs only while the agent's access policy still admits the owner, as a workflow step does.
- `library.define_feed` with `shared: true` is refused when the tool is a private connector's (`bank`) or the person's mail (`email.`), or when the feed, or anything it reads through, carries sealed scopes. A sealed feed's data is never served to anyone but its owner, even if it was shared before it read sealed data.
- A new version keeps the description and sharing the feed had, unless the call changes them.

### REST, for Desk

These are merged in `desk_routes` and authenticated by `HubConversations::person`.

| Route | Does |
|---|---|
| `GET /api/desk/library?kind&status&q` | Lists items (with used-by counts). |
| `GET /api/desk/library/{id}` | One item, with its published and head specs. |
| `POST /api/desk/library/feeds/read` | Body `{ feeds: [{ id, fingerprint? }] }`. Watches them, and returns the frames whose fingerprint differs, with error and `refreshing`. |
| `POST /api/desk/library/{id}/publish` | Body `{ version? }`, or `{ draft: true }`. |
| `DELETE /api/desk/library/{id}` | Soft delete. |
| `POST /api/desk/library/apps/{id}/act` | Phase 4. |
| `POST /api/desk/library/undo/{action}` | Phase 4. |
| `GET/PUT /api/desk/dashboards…` | Phase 3, compare-and-swapped on revision. |

The hub declares the `desk.library` feature on its link. Desk shows the Library entries only for hubs that declare it, and Dashboards only when the local hub does.

## Storage

`crates/hub/migrations_library/`, schema `library`:

```sql
-- V001__library.sql (phase 1)
CREATE TABLE entries (id uuid PRIMARY KEY, owner text NOT NULL, kind text NOT NULL CHECK (kind IN ('feed','widget','app')),
  name text NOT NULL, description text NOT NULL DEFAULT '', shared boolean NOT NULL DEFAULT false, agent text NOT NULL,
  head integer NOT NULL, published integer, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL, deleted_at timestamptz);
CREATE UNIQUE INDEX entries_name ON entries (owner, kind, lower(name)) WHERE deleted_at IS NULL;
CREATE TABLE versions (entry uuid NOT NULL REFERENCES entries ON DELETE CASCADE, version integer NOT NULL, spec jsonb NOT NULL,
  note text NOT NULL DEFAULT '', agent text NOT NULL, made_at timestamptz NOT NULL, PRIMARY KEY (entry, version));
CREATE TABLE feed_snapshots (feed uuid PRIMARY KEY REFERENCES entries ON DELETE CASCADE, version integer NOT NULL, frame jsonb,
  fingerprint text, error text, failures integer NOT NULL DEFAULT 0, sealed_scopes text[] NOT NULL DEFAULT '{}',
  fetched_at timestamptz, next_at timestamptz NOT NULL, lease_until timestamptz);
CREATE TABLE feed_watches (feed uuid NOT NULL REFERENCES entries ON DELETE CASCADE, person text NOT NULL, until timestamptz NOT NULL,
  PRIMARY KEY (feed, person));
```

`shared` (rather than a `scope` column) keeps the identity schema guard's naming rule: only `entries.owner` and `feed_watches.person` name people, and both are claimed by a new `Library` identity category.

- **Phase 3:** `V002__dashboards.sql` adds `dashboards(id, owner, name, layout jsonb, theme, revision, …)` and `placements(dashboard, area, hub, item, follow)`. The refresh loop's "or placed" clause then joins placements made on this hub.
- **Phase 4:** `V005__actions.sql` adds `action_log(id, owner, app, version, action, call jsonb, undo jsonb, done_at, undone_at)`.

**Identity merge and delete.** A new `Library` category in the identity lifecycle calls `reassign(from, into)` and `forget(owner)`:
- merge moves the items, renaming a clashing name to "Name (2)", with both people's save locks held;
- delete erases them;
- suspend changes no rows. The runner asks `AgentService::suspended(owner)` before every refresh, so a suspended person's feeds stop at the next pass, even ones others still watch.

`schema_guard` claims both personal columns.

**Pruning.** Watches older than a day, and action log rows older than a day, are pruned hourly on every replica. Pruning deletes by age, so running it twice is harmless.

## Module layout (hub)

```
crates/hub/src/library/
  mod.rs        types (Item, Kind, Status, Version, Scope), the LibraryStore trait, install(), changed()
  memory.rs     MemoryLibrary
  postgres.rs   PostgresLibrary (schema library, take_due / settle)
  frame.rs      Frame, Column, Select (JSON pointer extraction), limits, fingerprint
  feed.rs       FeedSpec, Source, Refresh, validate, reads_only, the runner
  refresh.rs    the refresh loop on every replica
  ops.rs        what tools and routes both do: list, view, read feeds, publish, delete
  tools.rs      library.* tools
  routes.rs     /api/desk/library…
  tests.rs      store contract (memory; Postgres in CI), runner, tools, routes
```

Phase 2 adds `widget.rs`, phase 3 `dashboard.rs`, and phase 4 `app.rs` and `act.rs`.

**The runner.** A feed reads with a connector's tool directly, with no agent turn, as the person. So it faces the whole gauntlet an agent's call faces, the one monitors already use: `monitor::GovernedInvoker`. `feed::run(invoker, skills, owner, spec, inputs, sealed) -> Result<Ran, String>` does this:
1. It merges the inputs' frames into `args.inputs`.
2. It finds the tool on the agent, loading its skill as the owner if the agent hasn't yet, as after a restart.
3. It asks `reads_only` again, and refuses the Library's own tools and the never-grantable families.
4. Inside `personal::scoped_with` and a one-minute timeout, it calls `GovernedInvoker::invoke_fenced_by_caller` as the owner. That covers `unattended_refusal`, the policy engine, the capability and cascade gates scored against the owner, argument validation, the computer gate's unattended decision, the tool access snapshot, and `execute_gated` with the tool's deadline. The caller fences off its own families in step 3, so the person's own bank tools stay readable, where monitors refuse them.
5. It applies `select`, and returns the frame and the run's scopes.

The refresh loop and the preview tool reach it through one `Runner` trait, `HubRunner` over the hub's `AgentRegistry`. Tests run the same `feed::run` over a test registry and a `GovernedInvoker` of their own.

## Desk (workforce-desk)

- **Views.**
  - `View` gains `dashboard`, `apps` and `library`, and `restore/ui.ts` lists them.
  - The sidebar gains a Dashboards section (each dashboard, then "+ New dashboard"), an Apps section (published apps, drafts marked "draft", then "All apps in the Library") and a Library row.
  - The existing `floor` view stays as it is until phase 6.
- **Stores.** Zustand stores follow `useFloor`'s multi-hub model:
  - `useLibrary`: items per hub;
  - `useFeeds`: frames per `(hub, feed)`, with fingerprints and watch reads;
  - `useDashboards`: on the local hub.
- **Live.** `HubLink`'s `CHANGED` gains `library`. On `library_changed`, Desk reads the watched feeds of that hub again. When a link is down, `useFeeds` marks that hub's frames unreachable, and every card says so.
- **Components.**
  - `Library`: the tabs, search, status filter, cards and the details aside, as on the mockup.
  - `WidgetCard`: header, source chip and parts, which renders `WfWidget` from `@workforce/rich` with frames from `useFeeds`.
  - `DashboardView`: header, theme select and Edit layout. In edit mode it shows the drawer and the layout presets, and the grid uses `grids/engine.ts` Rects, splitters and drop targets.
  - `AppView`: the app's widget, plus action bars, checkboxes and the undo toast.
- **Drag and drop.** Library cards drag onto areas with the grid drag (`grids/drag.ts`), extended with a `library` content kind, so one drag model serves Grids and dashboards.

## Edge cases

| Case | Behaviour |
|---|---|
| A feed's tool is uninstalled, or its connector loses credentials. | The snapshot keeps the last frame. The error says which tool and what to do, e.g. "Datadog isn't connected for you any more. Ask Desk to connect it again." |
| A feed's agent is deleted. | Refreshes fail with "The agent this feed runs as was removed. Ask an agent to take it over." `library.define_feed` with a new agent takes it over. |
| A feed's input feed is deleted. | Its refresh fails, naming the missing input. |
| A select points at nothing. | The frame is empty, and preview says which pointer matched nothing. |
| The schema changes under a widget. | The parts whose columns went missing say which column. The rest render. |
| Two agents save the same item at once. | Versions are appended under a per-item `pg_advisory_xact_lock`, so neither save is lost. |
| A name is taken. | `define_feed` with an existing name and no `id` refuses: "There's already a feed called X; pass its id to change it." |
| A huge answer. | The frame is cut to the limits, with `cut: true`. A source answer over 8 MiB is refused before the select runs. |
| Hub restart mid-refresh. | The lease lapses after 2 minutes, and any replica takes the feed again. |
| A replica on the previous build gets `Relayed::Signal{library}`. | It fails to parse the unknown variant and drops the frame, with a debug log, as untagged relays already do. Tested. |
| A person with no Postgres (a memory hub). | The memory backend behaves the same within the process, and the contract tests run against both. |
| Sealed bank data. | Owner only, never shared, and its scopes pass to any feed that reads it. Tested. |
| Remote hub offline. | Last frame, greyed, "Can't reach …". Actions are disabled with the same words. |

## Tests

**Phase 1, hub:**
- **Store contract**, run against `MemoryLibrary` and, in CI, against `PostgresLibrary`:
  - create, version append, publish and back to draft, soft delete and unique names;
  - the list filters (kind, status, search);
  - `take_due` gives a feed to one taker only, a watch makes a feed due, an unwatched feed is never due, the lease lapses, and `settle` backs off;
  - fingerprint changes only when the frame changes;
  - `reassign` and `forget`.
- **Frame:** pointer selects, type coercion to null with a count, the row, column and byte limits with `cut`, and a canonical fingerprint that ignores key order.
- **Feed validation:**
  - reads-only accepts a read and refuses a write, with the message;
  - the wasm skill rule: refused with `allowed_hosts`, or with a write permission;
  - inputs: a cycle is refused, depth above 3 is refused, and an input must be the owner's;
  - the refresh minimums.
- **Runner:**
  - it runs with the owner and agent in scope, and the gates refuse what they refuse;
  - input frames reach the args;
  - sealed scopes are kept and passed on through inputs, and a sealed feed refuses `shared` and refuses to be read by someone else.
- **Tools:**
  - each tool's success and refusal in plain words;
  - preview saves nothing;
  - another person's items are invisible;
  - `effect()` and `reach()` as declared.
- **Routes:**
  - the read route watches, returns only the frames that changed, and refuses another person's feed;
  - publish and delete.
- **Signals:** a changed fingerprint signals each watcher, and an unchanged one signals no one. An old-build relay drops `library` cleanly.
- **Gauntlet:** a refresh asks again whether its tool only reads, is refused what its owner may not call, waits without failing for a suspended owner, and is sealed by a bank read itself.

**Phase 2:** the widget validator's goldens, run in both Rust and TypeScript; the renderers for each view, theme tokens included; the Library UI (filters, search, details, publish).

**Phase 3:** dashboard compare-and-swap, presets, splitter resize, drag from the drawer, theme override and fallback, placements counted in used-by, and a placed feed being refreshed.

**Phase 4:** an action as a published click goes ahead; a draft action goes to Needs you; undo within and after the window; template binding; a remote app's action runs on its own hub; the custom frame is sandboxed (no same-origin, no network, postMessage only).

**Phase 5:**
- a remote widget shows inline from its own hub;
- a `hub` attribute is ignored;
- a remote feed going offline shows "Can't reach" and recovers;
- a remote app's action runs through the remote hub's approval path;
- a remote spec can't bind a local feed;
- copying a remote widget makes linked feeds that the local hub never fetches.

**Phase 6:** the built-in widgets match the Floor's data, and nothing references the Floor after it's retired.

## Phases (stacked PRs, each shippable)

1. **Feeds and the Library store (hub).** The `library` module, migrations V001, the frame and select, the feed validation and runner, the cross-replica refresh, the `DeskSignal::Library` push and `desk.library` feature, the `library.{list,get,define_feed,preview_feed,publish,delete}` tools, the read, publish and delete routes, and the docs page. Agents can define and preview feeds, and Desk-side readers can fetch frames live.
2. **Widgets and the Library UI.**
   - Hub: `widget.rs`, `library.save_widget`, and the golden corpus.
   - `@workforce/rich`: `validateWidget`, `WfWidget`, `WfStat`, `WfBars` and `WfChips`.
   - Desk: the Library view, `useLibrary` and `useFeeds`, and the live `library_changed` signal.
3. **Dashboards.** Hub V002 and the `dashboard.*` tools and routes. Desk: the sidebar section, `DashboardView`, layout presets, the edit drawer, drag and drop and the theme override.
4. **Apps and actions.** Hub V005, `library.save_app`, the act and undo routes, and the click-as-go-ahead with Undo. Desk: the Apps section, `AppView` and the sandboxed custom view.
5. **Inline in chat.** `library.show`, the `widget` and `app` directives in Desk, remote resolution from the message's hub, the offline state, Add to a dashboard and Copy to my Library with linked feeds.
6. **The Floor's pieces as built-in widgets, then the Floor retired.**
   - Built-in `stream` feeds, served by the hub itself rather than a tool: sessions right now, plans and usage, approvals and needs you, pipeline runs.
   - A default dashboard made from them.
   - Then `src/floor`, the `floor` view and the Floor routes that are no longer read are removed, in the last PR.
