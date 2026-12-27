# Agents talk to agents directly, and to people over Slack (DW-1020)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Implementation brief (verbatim, for every phase)

> Please implement all changes correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases. Please implement robust, elegant, production quality idiomatic code using a functional programming style and follows the existing codebase tech patterns. Please make sure to implement the most elegant and best solution possible from both a code and an architectural perspective Please ensure you do not introduce todos or partial implementations and make sure to implement appropriate tests that all pass and the code all compiles and there are no fmt or linting/format/build issues. Please do not add any comments that are not absolutely needed and please make sure to not create excess code duplication.

## Goal

Today, when Desk (the person's boss agent on this computer's hub) needs something from an agent on another hub, it opens Slack in Desk's Chrome and types. That is slow and fragile, the person can't see it well, and anyone reading the Slack message can't tell it is from an agent.

1. **Agents talk to agents directly**, hub to hub. The first contact between two agents asks the person first. The conversation shows in the boss chat, and the person can step in or stop it.
2. **Slack is connected to this computer's hub by signing in**: no keys to paste. Agents read the person's direct messages, mentions and chosen channels. They send only with the person's OK (by default), and every message says "Desk, on <name>'s behalf".
3. **Chrome is the last resort.** Desk uses a connection first, then the other agent directly, and Chrome only for an app with neither. When it does use Chrome, it says so and offers to connect the app.

Approved mockups: <https://claude.ai/artifact/5CPvNvXqP8ZXQfxvKSmXyp>, screens A to G. Their colours are placeholders: Desk's theme tokens are used. "Kingsley" in the mockups stands for the account's display name.

## Rules for every phase

- No TODOs and no partial implementations. Every PR ships whole and tested.
- Idiomatic, functional Rust and TypeScript that follow the patterns named below. No comment that isn't strictly needed. No duplicated code.
- Migrations are additive: a new schema in a new `migrations_<name>/` directory, or new nullable or defaulted columns. An applied migration is never edited. `migrations.lock` only gains lines.
- Every piece of state lives in Postgres. No in-memory queue, waiter or lease carries anything that matters, so every flow works on two or more hub replicas. Background work is claimed with a lease row (the `needs_you_polls` pattern).
- Secrets are never logged, put in events or shown, and never put in Postgres. Tokens stay in the vault. Errors are logged with their words redacted (`redact_secrets`).
- No write calls against real Slack in tests. Every provider is reached through a trait with a fake in tests.
- Plain words everywhere the person reads. No bare ids.

## What exists, and what this reuses

| Need | Existing piece |
| --- | --- |
| Reach an agent on another hub as the person | **Linked hubs** (`desk_board_sync.rs`, `sync_hubs`): the local hub keeps the person's `wfr_` remote MCP token for each linked hub in its vault at `users/<person>/desk/hubs/<hub>/remote_mcp`, and calls that hub's `/mcp` with `HubRemote`. Desk mints and keeps that token itself (`hub_io.rs`, `MINT_PATH`), with no pasting. |
| Talk to an agent there | The remote hub's `agent.chat`, `agent.poll` and `agent.history` (`remote_mcp/agent_tools.rs`), the same tools `wf.*` reaches from Claude Code. |
| Tell the person's Desk something changed | `DeskSignal` and the hub link (`desk_surface/link.rs`), relayed to every replica by `session_push`. |
| Put a card in the boss chat whose state is read live | `DeskMark.batch` (an id only, read live at `GET /api/approvals/batches/{id}`). |
| Wake a boss with something to act on | The boss inbox (`boss/store.rs` `NewNotice`, `BossBus::kick`). |
| Fence outside text for a model | `wrap_external_content` (`agent-runtime/src/security/external_content.rs`). |
| Ask before writing somewhere, with "Always allow" per destination | The surface gate (`apply_surface_gate`) and its allow list (`surface_allows.rs`, schema `surface`, `GET|DELETE /api/desk/allows`). |
| Sign in to a service on the person's own app | Connections (`desk_connections/app.rs`): PKCE, loopback callback, state checked, tokens in the vault. |
| Read Slack as the person | The Slack adapter's per-user tokens, `users/<id>/skills/slack/<workspace>/user_token`, and Needs you's Slack source (DW-972 §5.6). |

## Part 1: agents talk to agents

### 1.1 Words

- A **talk** is one conversation between a local agent (`agent`, Desk's boss or any agent on this hub) and an agent on a linked hub (`peer`), for one person, about one purpose.
- A **pair** is (person, agent, hub origin, peer). The origin is the linked hub's `scheme://host[:port]`, read from `sync_hubs.url` when the person allows the talk. It is never `hub_id_for_url`, which is lossy. A linked hub whose address changes is a new pair, so it asks again.
- A **grant** is the person's OK for a pair: `once` (this talk only), `always`, or `until` a time.

### 1.2 Who decides (anti-forgery)

- A model can only make a **request**: a talk in `asking`. No tool, no agent text, no remote reply and no `approval.decide` can move a talk out of `asking`.
- Allow once, Allow for this pair and No are recorded only by `POST /api/desk/agent-talks/{id}/decide`. That route is authenticated as the talk's person: their identity, or their paired device, as `surface_allows::reader` resolves it. A request for anyone else's talk is a 404.
- The chat row carries only the talk's id (`DeskMark.talk`). Desk reads the talk's live state from the hub. Nothing in any message's text can act as a decision.
- The remote agent's words are kept as `peer` messages and are given to the local model fenced with `wrap_external_content`, from "agent <peer> on <hub>". They are never the person's words. The person's own words (stepping in) are kept as `person` messages and given as theirs.
- The remote hub only ever sees the person's own `wfr_` token. The talk can reach nothing there that the person can't.
- A grant is revocable at once (§1.6). Revoking stops that pair's open talks in the same transaction.
- A `No` holds for a day: the same pair can't ask again within 24 hours (`REFUSED_FOR`).

### 1.3 State (schema `talks`, `crates/hub/migrations_talks/V001__talks.sql`)

```sql
CREATE SCHEMA IF NOT EXISTS talks;
CREATE TABLE talks.grants (
    id          UUID PRIMARY KEY,
    person      TEXT NOT NULL,
    agent       TEXT NOT NULL,
    hub         TEXT NOT NULL,
    origin      TEXT NOT NULL,
    peer        TEXT NOT NULL,
    scope       TEXT NOT NULL CHECK (scope IN ('once', 'always', 'until')),
    until       TIMESTAMPTZ,
    talk        UUID,
    created_at  TIMESTAMPTZ NOT NULL,
    revoked_at  TIMESTAMPTZ,
    CHECK ((scope = 'until') = (until IS NOT NULL)),
    CHECK ((scope = 'once') = (talk IS NOT NULL))
);
CREATE UNIQUE INDEX grants_pair ON talks.grants (person, agent, origin, peer)
    WHERE revoked_at IS NULL AND scope <> 'once';
CREATE TABLE talks.talks (
    id            UUID PRIMARY KEY,
    person        TEXT NOT NULL,
    agent         TEXT NOT NULL,
    hub           TEXT NOT NULL,
    origin        TEXT,
    peer          TEXT NOT NULL,
    purpose       TEXT NOT NULL,
    shares        JSONB NOT NULL DEFAULT '[]',
    state         TEXT NOT NULL CHECK (state IN ('asking', 'open', 'declined', 'lapsed',
                      'stopped', 'ended', 'failed')),
    why           TEXT,
    grant_id      UUID,
    ends_at       TIMESTAMPTZ,
    created_at    TIMESTAMPTZ NOT NULL,
    updated_at    TIMESTAMPTZ NOT NULL
);
CREATE TABLE talks.messages (
    talk     UUID NOT NULL REFERENCES talks.talks (id) ON DELETE CASCADE,
    seq      INT NOT NULL,
    speaker  TEXT NOT NULL CHECK (speaker IN ('agent', 'peer', 'person', 'hub')),
    text     TEXT NOT NULL,
    state    TEXT NOT NULL CHECK (state IN ('queued', 'sent', 'kept', 'dropped')),
    at       TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (talk, seq)
);
CREATE TABLE talks.settings (
    person              TEXT PRIMARY KEY,
    stop_after_minutes  INT CHECK (stop_after_minutes IS NULL OR stop_after_minutes BETWEEN 5 AND 1440),
    tell_on_start       BOOLEAN NOT NULL DEFAULT TRUE,
    show_in_chat        BOOLEAN NOT NULL DEFAULT TRUE,
    own_hubs_free       BOOLEAN NOT NULL DEFAULT FALSE,
    own_hubs            TEXT[] NOT NULL DEFAULT '{}'
);
```

The driver's columns come with it in `V002__driver.sql` (phase 1b), all additive:

```sql
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS boss UUID;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS remote_session TEXT;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS remote_turn TEXT;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS next_at TIMESTAMPTZ;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS lease_until TIMESTAMPTZ;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS failures INT NOT NULL DEFAULT 0;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS waiting_said BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX IF NOT EXISTS talks_due ON talks.talks (next_at)
    WHERE state = 'open' AND next_at IS NOT NULL;
```

`waiting_said` keeps the line "<peer> is waiting for your OK on <hub>" to once per wait.

Plus the indexes the queries need: talks by person, by pair and by grant (V001), and talks due (`next_at` where state is `open`, V002).

- `boss` is the boss conversation the talk was asked from, when it was a conversing boss's turn (`boss::this_turns`). Replies wake it (§1.8).
- `remote_session` is the remote `agent.chat` session the talk continues; `remote_turn` the remote turn still running, if any.
- `ends_at` is when an open talk stops by itself: `stop_after_minutes` after it opened, and an `until` grant's date at the latest; none when both are off. A pair grant that replaces another takes over its talks (`grant_id`), so revoking it stops them all.
- Messages: `queued` (an agent's or the person's, not yet sent), `sent`, `kept` (a peer's reply or a hub line, never sent), `dropped` (queued when the talk stopped).
- A missing settings row is the defaults: stop after 30 minutes, tell on start, show in chat, every new pair asks.

**Talk states.**

```
asking --decide once|pair--> open --stop--> stopped --resume--> open
asking --decide no--> declined          open --end (agent)--> ended
asking --24 h unanswered--> lapsed      open --ends_at passes--> stopped (why "time")
                                         open --grant revoked--> stopped (why "revoked")
                                         open --hub unlinked, token refused, 5 failures--> failed
```

`resume` is allowed only for a talk the person stopped, while its grant still covers the pair (a once grant does, for its own talk).

### 1.4 Pure logic (`crates/hub/src/agent_talks/mod.rs`)

Functions over values, tested without Postgres:
- `Scope::of(choice, until, now)`: the grant a decision makes. `until` in the past or more than a year ahead is refused.
- `Grant::covers(&self, now)`: active, and `always` or `until > now`. A once grant never covers a new talk.
- `Limits`: per person at most `OPEN_MAX = 5` talks open or asking, `ASKING_MAX = 3` asking, `STARTS_PER_HOUR = 20` new talks; per talk at most `MESSAGES_MAX = 60` messages; per message at most `TEXT_MAX = 8000` characters; purpose 200; at most 10 shares of 200 each. `Limits::refusal(counts) -> Option<&'static str>` says the first one exceeded, in words.
- `outbound(text, speaker, display_name)`: what the remote agent is sent. A local agent's message reads "From Desk, <display name>'s agent, on their behalf:\n\n<text>". The person's reads "From <display name>, stepping into this conversation:\n\n<text>". Both have their secrets redacted first (`redact_secrets`). The display name is the account's (`desk_surface::person_name`). Without one, "the person".
- `fenced(peer, hub, text)`: what the local model reads of a reply.

### 1.5 Routes (`crates/hub/src/agent_talks/routes.rs`)

All are the person's own and merged in `desk_driver::mount` through `hardened`. A hub without Postgres answers 404 `no_talks`.

- `GET /api/desk/agent-talks?open=true`: the person's talks, newest first, each with its last message and its counts.
- `GET /api/desk/agent-talks/{id}?after=<seq>`: one talk and its messages after `seq`.
- `POST /api/desk/agent-talks/{id}/decide` `{choice: "once"|"pair"|"no", until?}`. Allowing needs the hub linked with a token (`409 hub_not_linked`, so Desk links it first), and the agent there to take talks (`409 talks_not_offered`, with a `reason`, and words for the person as `said`; the talk still asks). It needs the talk still `asking` (`409 decided`, with its state). In one transaction it fixes the talk's `origin`, makes the grant, opens the talk (`ends_at`, `next_at = now`), and queues the first message that was kept with the request.
- `POST /api/desk/agent-talks/{id}/say` `{text}`: the person steps in. Only on an open talk. Queued for the peer and given to the local agent.
- `POST /api/desk/agent-talks/{id}/stop` and `/resume`.
- `GET /api/desk/agent-grants`: the person's pairs, each with what they talked about (the purposes of its last three talks) and when they last talked.
- `DELETE /api/desk/agent-grants/{id}`: revoke, or remove a once grant. Stops that pair's open talks.
- `POST /api/desk/agent-grants/{id}/restore`: Settings' Undo, within 10 minutes of a revoke (`RESTORE_WITHIN`). The grant is active again as it was, unless its date has passed or the pair has been allowed anew since (422, in words). The talks the revoke stopped stay stopped.
- `GET|PUT /api/desk/agent-talks/settings`.

Every change sends `DeskSignal::Talks` ("talks_changed", feature `desk.talks`, personal) to the person's links on every replica. The hello declares `desk.talks` when the store is installed, and `desk.talks_held` with it on a hub that sends every talk through `talk.send` (DW-1252).

### 1.6 The tool (`agents.talk`, `crates/hub/src/agent_talks/tool.rs`)

Registered for every agent on a `[desk]` hub with Postgres. Actions:
- `peers`: the linked hubs and, for each, the agents the person may reach there and whether each takes talks (`listed_agents`), or why they can't be listed, with which pairs are already allowed.
- `start {hub, peer, purpose, shares[], message}`: opens a talk. An agent on a linked hub that takes none is refused here, with why, and the person isn't asked. When a grant covers the pair (or the person frees their own hubs and this is one), the talk opens at once and the first message is sent. Otherwise it is kept `asking`, and its card is posted in the agent's Desk DM with the person: a `DeliveryKind::Notice` row whose `DeskMark.talk` is the talk's id (`Delivery::talk`), which Desk renders live from the route. A talk that opens at once posts the same row when the person's `tell_on_start` is on. Returns `asking` and tells the agent to tell the person and end its turn.
- `say {talk, message}`: the next message. Refused unless the talk is open.
- `read {talk, after?}`: the talk's messages after `after`, peers' fenced.
- `end {talk}`: the agent ends the talk.

`start` and `say` wait up to `WAIT = 45 s` for the reply, polling the talk's row. They return it if it came, else `waiting`. The reply wakes the agent later either way (§1.8).

### 1.7 The driver (`crates/hub/src/agent_talks/driver.rs`)

One loop per replica, every 2 s and at once when kicked locally. Each pass:
1. **Claims** due talks: `UPDATE … SET lease_until = now() + 300 s, held_lease = <the same> WHERE state = 'open' AND next_at <= now() AND (lease_until IS NULL OR lease_until < now()) … FOR UPDATE SKIP LOCKED LIMIT 8 RETURNING`. A trigger skips a claim without `held_lease`, an older replica's (DW-1252).
2. Each claimed talk is stepped once in a task of its own, so a slow hub holds up no other talk, and within 270 s, so no step outlives its lease and no second replica steps the same talk meanwhile:
   - past `ends_at`: stops it ("time").
   - a remote turn running: `agent.poll`. If done, the reply is kept as a `peer` message. If the turn is unknown (the remote replica restarted), it reads `agent.history` on `remote_session` and keeps its last reply when that differs from the last one kept; otherwise a `hub` line says the reply was lost. If it is waiting on an approval on the remote hub, a `hub` line says so once ("Lattice is waiting for your OK on Patchwork"), and the poll waits.
   - no remote turn and a queued message: sends it with `agent.chat {agent_id: peer, message: outbound(..), session: remote_session or "new", wait_seconds: 20}`, then marks it `sent` and keeps `remote_session` and `remote_turn`.
   - nothing to do: `next_at` becomes `ends_at` (none without one), so an idle talk is stepped once more when its time runs out, and its lease ends. A message queued meanwhile is sent on the next pass.
3. **Every write checks the state and the lease** (`… WHERE id = $1 AND state = 'open' AND lease_until IS NOT DISTINCT FROM <the claimed lease>`). A Stop or revoke that lands while a call is in flight wins: the late reply is not kept. A step that outlives its lease (a stalled replica, clock skew) writes nothing, and a resume ends the lease, so a stop and resume during a call keeps that call's reply out too. Delivery is at least once: a replica that dies after sending and before keeping what it heard leaves the message queued, and the next holder sends it again.
4. Failures back off (`next_at = now() + 2^failures s`, at most 5 minutes). A missing link, a refused token, or a call the linked hub parks for the person's OK (`approval_pending`, which every retry would ask again) fails the talk at once, with why. Five failures in a row fail it too. The why and the `hub` line are always in this hub's own words: a linked hub's error text is outside data, so it is logged (redacted) and never put where a model reads it. A talk that fails, or whose time runs out, keeps a `hub` line saying why, and that line is told to its agent (§1.8), so a boss that asked and ended its turn learns the talk is over. Every read also stops what is past its time, as a backstop. A peer's reply is kept clipped to `TEXT_MAX`.

The transport is a trait, so tests use a fake:

```rust
#[async_trait]
pub trait Peers: Send + Sync {
    async fn chat(&self, at: &Linked, peer: &str, message: &str, session: Option<&str>) -> Result<Turn, PeerError>;
    async fn poll(&self, at: &Linked, turn: &str) -> Result<Turn, PeerError>;
    async fn last_reply(&self, at: &Linked, session: &str) -> Result<Option<String>, PeerError>;
}
```

`HubPeers` builds a `HubRemote` from the linked hub and the person's kept token. `HubRemote::new` gains its caller mark as an argument (`Caller::BoardSync` / `Caller::Agent`). Agent talk is not marked as the board sync, so the remote hub never offers it a program's tools. Nothing new is minted: the token Desk keeps for the linked hub is reused (minting a new device token would revoke the board sync's).

### 1.8 Telling the local agent

When a reply is kept:
- if the talk has a `boss` conversation, a `NewNotice { kind: Talk, source: "talk", about: "talk:<id>", dedupe: "talk:<id>:<seq>", text }` is recorded and the bus kicks it. The text names the peer, the hub and the talk, and fences the reply. The boss answers with `agents.talk say` or `end`.
- otherwise a `Notice` row carrying `DeskMark.talk` is delivered to the agent's Desk DM with the person. It says who replied and points at `agents.talk read`; it never holds the remote words, because a delivery is saved as the agent's own (assistant) message, and outside text must never be. The agent reads the reply, fenced, with `read` on its next turn.
- the person's step-in is given the same way, unfenced, as the person's words.

`NoticeKind::Talk` ("talk", weight Routine: the talk's own card shows it live, so the DM row doesn't ring) is added. `boss/migrations_boss/V017__talk_notices.sql` widens `inbox_kind_check` to accept `talk`, `NOT VALID`, exactly as V007, V008, V013 and V014 did. It only accepts more, rewrites nothing, and an older replica never reads a kind it doesn't know (`pending` filters on `NoticeKind::TEXTS`).

### 1.9 Desk (phase 2)

- **The card** (screen A) is the talk's row in the chat, rendered from `GET /api/desk/agent-talks/{id}` whenever `talks_changed` arrives:
  - `asking`: "<agent> wants to talk to <peer> on <hub>", with the purpose, what it will share (the shares), what it won't share (fixed text: other chats, files and memory; keys and sign-ins; other workspaces), and Allow once / Allow for this pair / No.
  - When the hub isn't linked yet, Allow first links it through the existing native mint-and-keep (`hub_io` `MINT_PATH`, `PUT /api/desk/sync-hubs/{id}`), then decides. A hub Desk isn't paired to offers only No, and says why.
  - After a choice the card folds to one line (screen A, right).
- **Needs you.** Each `asking` talk is also a hub Needs you item (key `agent-talk:_<id>`, source Agents). The item only turns it down: No is its one answer, and any other is refused and leaves it asking, whether it comes from the list, a chat card, a roundup, a phone, Slack or typed words. The request is allowed only on its own card, by `POST /api/desk/agent-talks/{id}/decide`, because only that card says what the other agent may do (DW-1252). An item opened with all three answers, by an older hub or replica, is read with No alone. `sync_approvals` keeps it in step from Postgres on every look and whenever the person decides, so 2+ replicas open it once; it closes saying what came of the request. While Needs you carries Agents the request's DM line is posted quiet, so the item's popup is the one alert. A boss's own request is the item's anchor; another agent's gets the item's card in its boss's DM. Its words say to open the request to allow it. Desk draws the item with the talk's card.
- **The thread card** (screen B) is the same row once the talk is open: a fold-out with the last three messages, the working line, Open full view and Stop.
- **The full view** shows both sides, every message, what was shared, the live working line, Stop / Let them carry on, and a box to step in ("What you write here goes to both Desk and <peer>, marked as from you").
- **Settings → Agents** (screen C): "Agents Desk may talk to" from `GET /api/desk/agent-grants`, with each pair's scope, what they talk about and when they last talked, plus Revoke / Remove / Undo. Below it are the settings (§1.3). Desk keeps `own_hubs` as the person's machines' hubs.
- The Desk store (`src/talks/`) follows `src/hubs/surface.ts`. Data comes only from the hub; nothing is kept in the app.

### 1.10 A remote agent asks first (phase 6)

A local hub is usually not reachable from the remote one, so the request travels the other way:
- On the remote hub (same code), the agent calls `agents.talk start` with `peer: "desk"`. Its hub keeps an `asking` talk whose person is the one it works for, and whose agent is the asker. Its link tells that person's Desk (which is paired with it) `talks_changed`. Desk shows "<peer> on <hub> wants to talk to Desk" from that hub's route.
- On Allow, Desk decides on the remote hub, then asks the local hub to open the mirror talk with the request's purpose (`POST /api/desk/agent-talks/accept {hub, talk}`). The local hub reads the request through `talks.inbound` on the remote MCP and opens a covered talk whose first message is "Desk here: go ahead". From then on the exchange is the same as any talk: the local hub sends and the remote agent replies.

### 1.11 Tests (phase 1)

- Pure: scopes, coverage, limits, outbound attribution and redaction, fencing.
- Store (`with_test_pool`):
  - ask / decide (each choice);
  - a second decide refused;
  - a once grant covers only its talk;
  - a pair grant covers the next talk;
  - an until grant lapses;
  - revoke stops open talks;
  - a No blocks the pair for a day;
  - limits counted in Postgres;
  - two stores on one pool (two replicas) never both claim a talk, and a Stop between a claim and its write keeps the late reply out.
- Routes: someone else's talk is a 404; deciding needs a link; each route's shape.
- Link: `talks_changed` is heard by its person's links alone.
- Driver with a fake `Peers`: send then poll; an unknown turn falls back to history; an approval on the remote hub gives one hub line; backoff; failure after five; the boss notice recorded once per reply.

## Part 2: Slack, connected to this computer's hub

### 2.1 What changes, and why it is a redesign

Connections today keeps Slack as **one shared bot token** at the Global tier ("Slack holds one connection"), pasted by hand. `app::Kind` knows only Google and FreeAgent. Signing in per person, sending under the person's display name, and holding several workspaces all need that model changed:
- a Slack connection becomes **one per workspace**, named by its team, instance id `team-<id>`;
- each connection holds two tokens, both from one sign-in (`oauth.v2.access`):
  - the person's user token, at `users/<person>/skills/slack/<team>/user_token` (the adapter already reads per-user tokens here);
  - the workspace's bot token, at `skills/slack/<team>/bot_token`;
- an existing pasted bot token stays the `default` connection, untouched.

### 2.2 Signing in (phase 3)

- `app::Kind::Slack` joins Google and FreeAgent. Its scopes:
  - bot: `chat:write`, `im:write`, `users:read`;
  - user: `im:history`, `mpim:history`, `channels:history`, `groups:history`, `search:read`, `users:read`.
- Desk ships no Slack app, as for Google: the person's own app is used. **The agent sets it up**: Desk's agent opens `api.slack.com/apps?new_app=1&manifest_json=…` in Desk's Chrome with Desk's manifest. The person presses Create, and the agent keeps the client id and secret through the existing `POST /api/desk/connections/slack/app`. No keys are pasted.
- Phase 3 starts by checking Slack's current rules for loopback redirect URLs. If Slack refuses `http://127.0.0.1`, the manifest's redirect is a static HTTPS page in the docs site that forwards `code` and `state` to the loopback. The code is useless without the secret in the vault, and the state is checked.
- "Add another workspace" runs the same sign-in again. Disconnect removes that workspace's tokens alone.

### 2.3 Reading (phase 3)

- What agents may read is kept per person in `slack.reading` (schema `slackrules`, `migrations_slack_rules/V001`): DMs on/off, mentions on/off, and the chosen channels per workspace.
- Every read tool (`slack.search_messages`, `slack.history`, `slack.thread`) is checked against it in one place, `slack_rules::readable(person, workspace, channel, kind)`. A channel not chosen is refused in words, even one the person can see.
- Needs you's Slack source (DW-972 §5.6) reads through the signed-in user token, per workspace, with the same rules.
- **Politeness**:
  - one replica reads a workspace at a time (a lease row);
  - each look is at most once a minute;
  - `Retry-After` on a 429 is obeyed;
  - failures back off;
  - user names are cached for an hour;
  - only DMs, mentions and chosen channels are ever asked for.
- Answers in chat (screen F) are the messages themselves, each with Open in Slack (`chat.getPermalink`).

### 2.4 Sending (phase 4)

Phase 3 kept only the person's read sign-in and hid the shared bot token from Connections. Phase 4 has two ways to post, and each post says which it uses:

| Voice | Token | Shows in Slack as | For |
| --- | --- | --- | --- |
| `person` | the person's own user token (`chat:write`, `im:write` added to the sign-in) | the person, with a context block "Desk, on <display name>'s behalf" | replying in the person's DMs, threads and channels |
| `agent` | the agent's own Slack bot (the app `slack.connect` keeps per agent, or the bot token pasted before) | the agent's bot, with a context block "For <display name>, from Desk" | an agent speaking as itself |

**Why the person's user token, not a shared bot, carries "on my behalf".** A reply lands where the conversation is: in the thread, the DM or the channel, with no bot to invite. Nobody else's token is ever used, because each draft is sent with its own person's token, which is read from their own tier when they press Send and never kept anywhere else. The attribution block is added on the hub, so a post is never unmarked. A bot token is shared by everyone on the hub by design, so it posts only as the agent, never as a person.

**What changes, and how.**

- **Scopes.** `chat:write` ("sending messages") and `im:write` ("starting direct messages") join `SLACK_USER_SCOPES` and Desk's manifest. Whether the person's workspace can send is read from the scopes its sign-in granted. `GET /api/desk/slack` says `sends` per workspace.
- **Approving again is one click.** A workspace that can't send shows **Let Desk send** in Connections → Slack, which runs the existing Approve again. Slack doesn't document what it does with a user scope that the app's settings don't list. If the scopes granted still lack sending, the row says so and offers **Ask Desk to update the app**: Desk's agent adds the scopes on the app's page, as at setup. It never ends in a note.
- **Connections → Slack shows two things.**
  - **You**: the person's sign-ins, with reading (phase 3) and sending.
  - **Agents' Slack bots** (`GET /api/desk/slack/bots`): each agent on this hub with the workspaces its bot is connected to (`SlackControl::status`), and whether a bot token pasted before is kept (`slack.bot_token`, read by the old connector as before). Existing keys show as connected and are never entered again. An agent without a bot offers **Ask <agent> to set up its Slack bot**: the agent makes the app from its manifest and connects it with `slack.app_scaffold` and `slack.connect`, so nothing is pasted.
- **One tool, `slack.draft`** `{voice, workspace?, channel? | to?, thread_ts?, text}`. Its name is not a send verb, and it never collides with the old connector's `slack.send`, which is unchanged.
  - It declares `SurfaceEffect::Writes` on Desk with no destination and `Reach::Stays`. What the call itself does is keep a draft in Desk.
  - The surface gate and the content guard don't ask before it, so the draft card is the one ask. Under a "Send without asking" rule it posts only as the checks below allow.
  - `slack.draft` is in `connector::OWN`: it keeps state on the hub, and the person's route makes the change.
- **One way to post a message from Desk.** The old connector's `slack.send` isn't registered on a hub, and a skill's Slack post from a Desk turn is refused already. `messaging.send` with `platform: "slack"` from a Desk turn on a hub that keeps drafts asks to post as `slack.draft` does, in the agent's voice (`slack_reading::drafting` wraps it): the same card, rules, `never` and attribution. Its gates see it as `slack.draft` (`Writes` on Desk, `Reach::Stays`). Off a Desk turn it posts as before. The agent's voice reaches the workspaces its own bot is in and those whose bot every agent shares, as the agent's Slack setup serves them. A surface "Always allow" for a Slack place no longer covers it: the first post to each place asks on the card, and a job's post waits on its draft. Files (`messaging.send_file`) still ask through the surface gate, so this is one way to post a message.
- **Slack's names don't reach a model.** What an agent is told of a draft's place (the tool's result, the card's line, what came of it) names a person by their Slack id and a channel by the characters Slack allows in its name, never by a display name anyone in the workspace can set. The person sees the real names on the card.
- **A card can say never.** "Never post to X" keeps a `never` rule for that place and puts the draft away: Settings lists only rules already kept, so this is where a `never` for a new place is made.
- **Rules** (`slackrules.sending`, per person, workspace, target and voice): `ask` (no row, the default), `send` or `never`. The target is a channel id (`C…`/`G…`), or for a DM the other person's user id.
  - A call posts at once only when all three hold: the rule is `send`; the turn has a content guard (`caller_content_guard()`); and that guard is not armed, so no outside content (Slack included) steered the turn.
  - Every other case keeps a draft: no guard, an armed turn, or the rule `ask`. This is checked inside the tool on every turn, attended or not, boss or not, Act fully or not.
  - `never` refuses, in words.
- **Drafts** (`slackrules.drafts`): `held → sending → sent`, `held → discarded` (and back, with Show it again), and `unsure`.
  - The send is claimed with `UPDATE … SET state = 'sending' WHERE id = $1 AND person = $2 AND state IN ('held') RETURNING`, so two clicks or two replicas send it once.
  - What happens when Slack answers:
    - Slack refuses: the draft is held again, with why in this hub's own words.
    - Slack can't be reached, or answers with an error after which part of the call may have gone (`internal_error`, `fatal_error`, `service_unavailable`, `request_timeout`): the draft is `unsure`, "may have been sent, check Slack", and is never sent again.
    - A `sending` row older than two minutes reads as `unsure`.
  - The agent's text is kept with its secrets redacted (`redact_secrets`), and Slack's broadcast mentions (`<!here>`, `<!channel>`, `<!everyone>`) are defused. The person's own edit is sent as they wrote it.
- **The card** (screen E) is a `Notice` row in the agent's Desk DM with the person, carrying `DeskMark.draft`. It is read live from `GET /api/desk/slack/drafts/{id}`, which gives the draft, its target, its voice, and the message it replies to when it was read (`slackrules.quotes`).
  - Send `POST …/{id}/send {text?, always?}`: `always` sends, then keeps the rule `send` for that target and voice.
  - Don't send `POST …/{id}/discard`, and Show it again `POST …/{id}/restore`.
  - Only the draft's person's route acts on it. Anyone else gets a 404.
  - Every change sends `DeskSignal::Drafts` (`drafts_changed`, feature `desk.slack_drafts`, personal).
  - The card and Needs you answer through one path (`Reader::answer`): the conditional move, then the audit, the signal, the Needs you sync and the agent told, only on the replica whose move took.
- **Needs you.** Each held draft is a hub Needs you item (key `slack-draft:_<id>`, source Agents), decided only by Send or Don't send as the person; editing is on the card. `sync_approvals` keeps it in step from Postgres on every look and on every move, so 2+ replicas open it once; a draft being sent still waits, and the item closes saying it was sent, not sent, may have been sent, or is gone. Show it again opens a new item. While Needs you carries Agents the card's line is posted quiet. A boss's own draft anchors its item on the card; another agent's gets the item's card in its boss's DM. Send from a phone needs Face ID. A Send Slack refuses says why and the item stays.
- **The agent is told** what the person did (sent, edited and sent, didn't send, Slack refused, may have been sent). A draft made in a boss conversation (`drafts.boss`) records a `NoticeKind::Draft` notice (Routine; `boss/V020` widens `inbox_kind_check` `NOT VALID`) and kicks it; the person's edit is in it as their own words. Any other agent gets a quiet line in its Desk DM, which never holds the text.
- **Rules routes:** `GET /api/desk/slack/sending` lists the person's rules, and `PUT` sets one (`ask` removes it).
- **Attribution** is built on the hub: section blocks of at most 3000 characters each, plus a `plain_text` context block, so a name can't inject markup. The fallback `text` ends with the same line, because notifications show it. A message is at most 12,000 characters.
- **Audit.** Every post is audited in the hub's audit log (`slack.sent`): who, which voice, the workspace, the channel and the length, never the text. A post that may have gone is audited with the outcome `error`.
- **Slack's API** gains `post` (a JSON body). `chat.postMessage`, `conversations.open` and `chat.getPermalink` use the same `rests` as reads, so a 429 waits on every replica and the draft stays held, with words. Posts as the agent go through the bot's own surface (`SlackControl::bot_post`), behind a `Bots` trait so that tests use a fake.
- **Sign-out and identity removal** take the person's drafts and rules with their reading.

### 2.5 Tests (phases 3 and 4)

- A fake `SlackApi` for:
  - sign-in exchange;
  - several workspaces;
  - reading rules (a channel not chosen is refused);
  - 429 backoff;
  - the lease;
  - drafts held and sent once, by two replicas too;
  - an edited draft;
  - "don't ask again";
  - attribution always present, in both voices;
  - "never send";
  - an armed turn, or one with no guard, keeps a draft under a "send" rule;
  - an unsure send is never sent again;
  - each draft is sent with its own person's token alone;
  - the gates let `slack.draft` run without asking (one ask: the card).
- No test reaches real Slack.

## Part 3: Chrome is the last resort (phase 5)

- **The order**: the boss prompt (`boss/prompt.rs`) and the Chrome tool's description say it: a connection first, then the agent directly (`agents.talk`), then Chrome.
- **The hint**: when an agent drives Desk's Chrome (`desk_chrome`) to a host the catalog knows as an app that isn't connected (`teams.microsoft.com` → Teams), the hub records the use in `fallbacks.uses` (`migrations_fallbacks/V001`). It then posts one card per turn, carrying `DeskMark.fallback {app, connector}`: "Desk used Chrome because <app> isn't connected", with Connect it / Not now / Don't suggest for <app>. "Don't suggest" is kept per person and app.
- Settings shows "Desk used Chrome this week" from `GET /api/desk/fallbacks`.
- For an app with no connector at all, the card says "no connection exists" and offers no Connect.
- Tests: host mapping, one card per turn, "don't suggest" holds, the weekly count.

## Phases (small PRs, in order)

1. **Hub: agent talks, grants and approvals.** Two stacked PRs, both into main:
   - **1a**: the `talks` schema; the pure logic of §1.4; the store; the routes of §1.5; `DeskMark.talk` and `DeskSignal::Talks`. Tests of §1.11 for these.
   - **1b**: the `agents.talk` tool, `Delivery.talk`, the transport over linked hubs, the driver and the boss notice (§1.6 to §1.8). The driver tests of §1.11.
2. **Desk**: the approval card, the thread card and full view, step in and Stop, Settings → Agents, linking a hub on Allow (§1.9). `hub.ref` pinned to phase 1.
3. **Hub**: Slack signed in per person on the local hub, several workspaces, reading rules and politeness, Needs you over it; Desk's Connections page for Slack (screen D).
4. **Hub and Desk**: sending with asks, the editable draft card, per channel or person rules, attribution (screen E); the agents' Slack bots beside the person's sign-in (§2.4).
5. **Hub and Desk**: the Chrome fallback hint and the order (screen G).
6. **Hub and Desk**: a remote agent asks first (§1.10).
