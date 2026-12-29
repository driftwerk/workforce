# Plan usage meters refresh themselves (DW-976)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## The problem

Desk's Claude meters change only when a running Claude Code session sends a reading through its `DeskUsage` hook, or when the hub's own call on a login reports one.

So an account with no session on it keeps its last reading. If the provider resets the limits early, the account stays "full until" the old reset:
- in Desk's account standing;
- in the hub's in-process cooldown;
- on the header cards and the plans board.

Rollover and the boss skip it for the whole of that time.

The hub's ChatGPT logins have the same gap. Their readings come only from the response headers of calls that run on them.

## Rules for the implementation

- No TODOs and no partial implementations.
- Idiomatic, functional Rust and TypeScript, following each crate's patterns:
  - the `Standing` merge rules;
  - `report_usage_at` → `PlanSink::local_at` → `Plans`;
  - the probe in `service/failover.rs`;
  - `LeaderGate` for hub singletons;
  - the floor store for anything shared between replicas.
- No comment that isn't strictly needed.
- No duplicated code:
  - one probe, used both by a move and by a usage read;
  - one filing path for readings;
  - one conversion from Claude's event to the shape Desk's plugin reports.
- Desk needs no migration: a standing is kept in Desk's state JSON (serde defaults), and backoff lives in memory.
- Tests for every behaviour in the test list below.

## Which read

- **Claude: the CLI's own `rate_limit_event`.**
  - Claude Code reports the plan's windows (`unifiedWindows`: `five_hour` and `seven_day`, each with its utilisation and reset) on every call, allowed or not.
  - The hub already parses this event (`limits::claude_usage`).
  - Desk already runs a one-word Haiku probe on an account's token before a move (`failover.rs`).
  - The probe switches to `--output-format stream-json --verbose`. One call then gives both:
    - the windows, from the event;
    - the verdict (serves, full or refused), from the final `result` line.
  - A full account refuses the call only while extra usage is off. With it on, the call is served and charged, and nothing Desk has says for certain which it is. So a login that may be at its limit is never called without the person's yes (VEL-208).
  - The account endpoint (`/api/oauth/usage`) is not used, because the subscription token is used only through the CLI.
- **ChatGPT, on this Mac: Codex's own `account/rateLimits/read`.**
  - Desk already sends it to a running session's app-server.
  - A one-off `codex app-server` over stdio answers it with no model call.
- **ChatGPT, the hub's vault logins: `GET {backend}/wham/usage`.**
  - This is the endpoint Codex itself reads for its status line.
  - It goes to the ChatGPT backend the hub already calls directly, with the login's access token and its `chatgpt-account-id`.
  - It answers `rate_limit.primary_window` and `.secondary_window`, each with `used_percent`, `limit_window_seconds` and `reset_at`.

## When a login is read

All of these rules are pure functions over what is already kept, so they are tested without a clock.

- **Due** (`common::usage::read_due`, shared by Desk and the hub): each read of a plan with room costs a real call, so only logins whose meters can be wrong are read. A login is due when:
  - nothing has ever been heard of it (or nothing since it was signed in again);
  - it is full, nearly full (a plan window at `NEARLY_FULL`, 80%, the plan guard's threshold), or stopped, and nothing has been heard of it for `READ_EVERY` (15 minutes). A Claude login that may be at its limit is the exception: it is left alone until its reset, so a provider resetting it early shows when a session on it reports room, or when the person presses Check anyway;
  - a reset it was waiting on (a full or nearly full window's `resets_at`, or the reset a stop said) passed `RESET_GRACE` (one minute) ago with nothing heard since.

  "Heard" means its last reading (`read_at`), its last successful call (`ok_at`), or Desk's own last read that answered. A login with room is left alone: the app already shows a window as empty once its reset passes.
- **Idle only:** a Claude login with a session working on it is never probed; its turns report the plan as they end.
- **At sign-in:** an account is read once as soon as it is added or signed in again.
- **On Check now:** every login (of one kind, when the route is given `?kind=`) is read at once, and the backoff is ignored, except a Claude login that may be at its limit: it is said as last heard, that it wasn't checked and why, with `askAnyway`. A login heard within the last minute, Claude or Codex, is not read again; its last reading is reported.
- **On Check anyway:** `POST /api/desk/accounts/check` reads one named login at its limit once, whether or not its reset is known, on the yes of the person who holds the hub, warned that it may be charged.
- **Not read:**
  - a Claude login that may be at its limit: a window last read at 100%, or a stop, until a minute after its reset, or until a later reading shows room;
  - a Claude login whose last read didn't answer (in time), or served without saying the plan's windows: with extra usage on it may have been charged, so the timer doesn't repeat it until a session on the login reports its plan, a later check says how it stands, or it is signed in again. Check now does read it;
  - an account whose sign-in is gone;
  - an account the provider turned away, until its re-check time (`REFUSED_RECHECK`). Check now does try it.
  - an account whose backoff has not run out.
- **Backoff:** each failed read (a printed error, an unreadable sign-in, a CLI that couldn't run) doubles the wait: 15 minutes, 30 minutes, 1 hour, 2 hours, then capped at 4 hours. A read that answers resets it.
- **A failed read hides nothing:** only a move's own probe holds a login back from moves when it doesn't answer, or marks a sign-in it couldn't read. A background read or Check now that fails only backs off; a real refusal still marks the account turned away.
- **A move's own check waits longer each time too:** after a call that didn't answer, or served without saying the plan's windows, the check before a move that isn't the person's own (Desk's or a boss's) waits 10 minutes, then 20, 40 and so on, up to 4 hours. The two are counted apart, and only those checks count.
  - A login that didn't answer is left out of those moves while it waits. A turn served there ends the wait and its count.
  - A login that served is moved to on that answer for `READ_EVERY` (15 minutes), as long as a reading stands. Then it is left out until its next check is due.
  - An answer that says the windows, a reading or a new sign-in ends the wait.
  - A check that fails any other way (a printed error) leaves the login out for 10 minutes; after a call that taught nothing it waits and counts as one that didn't answer.
  - When a wait ends, a read's too, the loop has Desk look at the needs again, once, which may lead to a check. It does so only while Desk is in front of the person, a login never read since its sign-in too, though the timer reads such a login with nobody there. A wait that ends while the login may be at its limit, or is passed over, is kept until that ends. A wait that ends with nobody there is kept until they are back, so sessions that all stopped can stay so until then or until something else has Desk look.
  - A move by hand still checks.
- **One call at a time on each plan:** a move's check and a read of the same plan, on an account or on this computer's sign-in when it is known to be that account, wait for each other, and the one that waited goes by what the other found. When that call taught nothing of the plan, the plan's other sign-in isn't called either.
- **One read at a time:** a single `usage_reads` lock is held over each round. Inside a round, every due login is read at once, at most eight per engine. If Check now arrives while the loop is mid-round, it waits for that round to finish and then reads only what is still stale.

## What a read does

`Desk::read_login(side)` replaces the body of `verify_login`'s probe, so a move's check and a usage read are the same code. It returns a `UsageCheck`. The verdict decides what is kept:

- **Serves.**
  1. The windows are filed through `report_usage_on(raw, limits, at, Writer::Pool)`. This is the body of `report_usage_at` from the point where the raw sign-in is known, so the probe's reading lands on the same plan card, the same plan-guard book and the same `Standing`.
  2. `ok_seen(raw, at)` is called. It sets `ok_at` and therefore `cleared_at`. Through that:
     - Desk's "full until…" stops counting, as does a refusal heard before the read;
     - the hub's `pooled()` drops the account's cooldown (`clear_since`) and its turned-away mark (`clear_dead_since`) on the next resolve;
     - a boss paused on a spent plan is lifted by the next sweep, within 30 seconds;
     - auto-switch (`accounts_moved`) runs, which asks "switch back?" for sessions that were moved off.

  This holds even when the reset time didn't move, which is how an early reset looks.
- **Full.** The windows are filed. A served answer whose windows are at 100% counts as full for moves and reads too: extra usage paid for it. An account with no window at 100% is marked stopped as before. Nothing moves to it.
- **Refused.** It is marked turned away until the re-check, as before.
- **Failed.** It is not marked. The backoff grows, and the reason is reported in plain words. An unreadable sign-in says: "Desk couldn't read Work's sign-in just now".

`common::usage::claude_event_limits(event)` turns a `rate_limit_event` into the `[{kind, percentUsed, resetsAt}]` shape Desk's plugin sends. So `claude_mod_usage(claude_event_limits(e)) == limits::claude_usage(e)`, and `limits::claude_usage` becomes that composition, with no second parser.

## Check now

- **Route:** `POST /api/desk/usage/check`, beside `GET /api/desk/usage` in the hub's `desk_floor.rs`, with the same caller rules (`reader`).
- **What it reads:**
  - for the person's own hub with Desk: `Desk::check_usage()`, which covers the Claude accounts, this Mac's Claude Code sign-in, and this Mac's Codex sign-in;
  - the hub's own ChatGPT logins.
- **Answer:** `{"checks": [UsageCheck]}`, where a `UsageCheck` is:

  ```json
  { "kind": "claude" | "chatgpt", "name": "Work", "state": "room" | "full" | "refused" | "unread",
    "said": "Work has room: 5-hour 12%, weekly 40%", "windows": [LimitWindow], "until": "…" | null }
  ```

  `said` is the plain sentence the app shows.
- **Effect on the cards:** the readings themselves reach the header cards and the plans board through the existing `usage_changed` push, so the app only refetches what it already shows.

## The hub's ChatGPT logins

- **Where:** `hub/src/floor/plan_reads.rs`, which is `PlanReads`.
- **Which logins:** the ChatGPT logins in the vaults `gateway::login_vaults` lists. These are the logins the plans board shows.
- **One replica reads:** the loop runs only on the leader (`LeaderGate`), every minute, after the boot wait. It reads nothing while the install's direct ChatGPT calls are off.
- **Due-ness:** whether a login is due is decided by the same `read_due` rule from the reading the floor store keeps (`observed_at`, shared), never from memory, with the login's cooldown as its stop. So a failover or a restart reads nothing twice.
- **Backoff:** kept in memory on the leader. A new leader starts with none, so at most one extra read happens after a failover.
- **What a read does:**
  1. It calls `ChatGptBackend::usage(login)`, which takes the login rather than its auth because a refresh is stored back in the login's vault slot.
  2. A 401 refreshes the token once, through `TokenRefresher`, as calls do.
  3. The windows are filed through `Login::observe_usage`, the same path response headers take. So the reading reaches the floor store and the plan guard.
  4. A reading with room in every plan window, taken after the login's cooldown was noted, clears the cooldown (`CooldownStore::clear_since`).
- **Check now on the hub** reads only the logins the caller may see on the plans board (`plan_scope`).
- **Every replica honours a fresh reading:**
  - `resolve`, `login_state` and `pool_listing` ask `PlanGuard::room_since(login, noted)`. That is backed by the store, and each replica reads it again at most every 30 seconds.
  - So a cooldown on any replica ends once any replica, or Desk, has stored a reading with room taken after that cooldown was noted.
  - For a ChatGPT login only that login's own readings count, because members of one workspace each have their own limits.

## The app

- **Settings → Engines → Claude (`settings/Accounts.tsx`):** a **Check now** button under the accounts, styled with Desk tokens.
  - While the check runs, the button says "Checking…".
  - When it finishes, each login's `said` is shown under it for a minute.
- **Plans board (`floor/PlanCards.tsx`):** the same button in the board's heading, giving the same result.
- **Header cards:** no change. `widgets()` already reads the readings the push brings.

## Edge cases

- **An account with sessions running:** never probed. Its hook readings are newer than 15 minutes.
- **A reset that didn't move the reset time:**
  - a serving probe clears the stop through `ok_at`;
  - a passive reading alone keeps today's rule.
- **Two computers holding the same accounts:** readings and successes are shared through `learn_standing`, so a read on one computer makes the other's "heard" fresh. They do not both probe.
- **A probe that answers with no event** (an older CLI): the verdict still counts, but no windows are filed.
- **A removed account:** it is gone from the side list before the next round, and a read already running files nothing for it.
- **A sign-in that changes during a read:** the probe's raw sign-in is captured before the call, as a session's is, and filed to that raw.
- **Desk with no accounts store, or no plans sink:** no loop runs.
- **The hub with no leader election:** `LeaderGate` reports leader, so a single-replica hub reads.

## Tests

- **`engine_accounts`:**
  - `read_due` covers each of these: nothing heard; heard recently; heard 15 minutes ago; a reset passed with nothing heard since; a reset passed with something heard since; inside backoff; past backoff.
  - The backoff doubles from 15 minutes and is capped at 4 hours.
- **`common::usage`:** `claude_event_limits` matches `limits::claude_usage` on the captured `allowed` and `rejected` events, and gives nothing for any other event.
- **The probe reader:** a stream-json transcript gives both the verdict and the limits. Missing events and broken lines are handled.
- **Desk service** (test Desk with a fake `claude` program):
  - a serving read clears "full until…" whose reset didn't move, sets `ok_at`, files the reading on the account's plan card, and makes `pool_accounts` report no `full_until`;
  - a full read keeps the account full;
  - a failed read backs off;
  - Check now reads every login at once and reports them in plain words;
  - the loop skips an account with a fresh reading.
- **Hub:**
  - `pooled()` drops a cooldown once Desk reports the account cleared;
  - `PlanReads` reads only on the leader and only due logins, files through `observe_usage`, and backs off on errors;
  - `room_since` clears a cooldown on a second, in-process hub instance sharing the store;
  - the `POST /api/desk/usage/check` route answers checks and refuses callers without access.
- **App:**
  - the Check now buttons call the route, show "Checking…", then show each line;
  - an error is shown in plain words.
