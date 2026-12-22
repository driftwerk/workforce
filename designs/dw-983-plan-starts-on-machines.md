# DW-983: a running plan always starts its tickets, or says why it doesn't

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases. / Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns. / Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective / Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests. / Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## What happened (22 Dec)

The main boss's plan for five devbox tickets (VEL-9, 13, 15, 16, 22) was Running, approved at revision 6 and not paused. It had five ready tickets and free slots, yet Desk started none of them and said nothing anywhere.

### Root cause

`run_plans` asks `runs_plan` about each running plan and skips it with a bare `continue` when the answer is no (crates/hub/src/desk_crew/plan.rs). Since 18 Dec (DW-925 review, a15b2f984), `runs_plan` says yes for a conversing boss only when `plan.created_at >= conversation.created_at` (plan_conversing.rs).

- The main boss became a conversation on 11 Dec. The Mac hub.log has the classic-to-conversation import at 2026-12-11T20:04:53Z.
- The plan existed by 6 Dec. Hub.log has "a plan's ticket didn't start" for it at 2026-12-06T16:33.

So the runner left it alone on every pass, while the boss and the person both saw it as Running.

### Evidence that the runner never tried a start

If `plan_start` had reached the devbox and come back "grant not held", the runner would have retried every other pass:

1. `plan_waits` marks the ticket not ready.
2. `plan_prepare`, for a ticket with no repo, returns `Ok`, so the ticket is ready again.
3. `plan_start` tries again.

With passes every 30 s, that would have left a `status="refused"` relayed call to devbox in Desk's log about once a minute. Since 19:16 UTC there were exactly two, at 19:16:13 and 20:44:41. Each lines up with the boss's own `crew.plan`/`crew.machines` calls. There were also no runner log lines for the plan.

The devbox hub logs nothing for relayed calls, including the thousands that succeeded, so its silence was never evidence.

### Silent paths found on the way

These are not tonight's cause, but they share its class: something that stops starts and stays silent.

1. **Waits told once only.** A start that waits (its plan's grant not yet on the machine, a clone under way) is told to the boss once and never logged. `plan_waiting` keeps the reason, so a wait that never changes is silent forever.
2. **Unbounded reads in a pass.** The next pass waits for the last one. `watch_machines` reads each machine's sessions one after another with no bound of its own. A run of slow relayed reads (up to 30 s each) holds every plan's starts, and nothing says a pass is long.
3. **Grant delivery unlogged.** Whether a machine should hold a plan's grant changes silently, so a grant that never arrives leaves no trace on this computer.

## Design

### 1. Which plans the runner runs (plan_conversing.rs)

The DW-925 rule stays: a classic boss's plan, brought onto a new conversation's work list, never starts by surprise. What changes is the moment a plan becomes the conversation's own: when it was made since the conversation began, **or when the person approved it since then** (or its boss did on their own words). Starting an old plan starts sessions, so only the person's go-ahead adopts it; a change of the boss's alone that applies without them never does.

- **When it was approved.** Plans gain `approved_at` (additive migration `V113__plan_approved_at`, null on every plan there is). `Desk::approve` stamps it where it moves `approved_revision`, and nothing else does:
  - the person's approval on the plan's card, with or without a budget;
  - a boss's approval on the person's own words (`approve_agreed`, an unbound boss's `start_now`, and DW-985's `approve_said`, which all go through `approve`);
  - never the edit path. So a minor change, or an unbound boss's change that applies as the person's would, doesn't adopt it, and neither does the person turning a change down (`reject_plan`).
- `plan_conversation` keeps `conversation_of_plan` and filters it: `p.created_at >= c.created_at || p.approved_at >= c.created_at`. That needs no read beyond the plan, and once adopted, a later minor change keeps it adopted.
- No state in memory, so the rule holds on every replica.

#### A plan the runner leaves is said

In `run_plans`, a running plan the runner leaves goes to `plan_left(p)`. Nothing is told while its boss has no conversation.

`plan_left` does two things, once per plan:

- **Logs** `tracing::info!(plan, "a plan from before its boss's conversation is left to the boss")`, once per process. The plans already said live in memory, pruned to running plans each pass.
- **Records a plan notice** in the boss's conversation, with dedupe `plan_left:{id}`. `BossStore::record` with a dedupe is first-wins in Postgres (`Ok(None)` for a duplicate, with no kick), so the boss is told exactly once, across replicas and restarts. The text says, in Desk's voice:
  - the plan, by goal and id, is left to the boss because it was made before the boss ran as one conversation;
  - its tickets start only as the boss hands them out;
  - to have Desk start them it needs the person's go-ahead: a change proposed with `crew.plan_update` that waits on them, or a new plan taking on its open tickets. A change that applies without them doesn't.

  The existing `in_its_words` keeps the tool names right.

### 2. Lasting waits are logged and told again (plan.rs)

`plan_waiting`'s tuple becomes a named struct:

```rust
pub(crate) struct Waiting { plan: Uuid, why: String, ready: bool, since: Instant, told: Instant }
```

`plan_waits(plan, ticket, why)` becomes one decision, `Waiting::wait(prev, plan, why, now, retell) -> (Option<String>, Waiting)`, a pure function that returns the line to tell and the wait as it stands:

- **New or changed `why`:** tell `why`; `since` and `told` are now.
- **Same `why`, and `told` at least `WAIT_RETOLD` ago:** tell `"{why} It has waited {n} minutes."`; `told` becomes now. `n` is the whole minutes since `since`.
- **Otherwise:** nothing.

`WAIT_RETOLD` is 30 × `timing.minute`.

Every line told is logged with `tracing::info!(plan, ticket, waited_minutes, why, "a plan's ticket waits to start")`. `ready` is set false on every wait, as now.

The other places that read or write the tuple move to the struct:

- `run_plan`'s retain and filter;
- the `ready` flip after `plan_prepare`;
- `forget_plan`.

### 3. Passes are bounded (plan.rs)

- **Machine reads in `watch_machines`.** Each `desk.sessions` read goes through `machine_sessions_within`, which `watch_ungrouped` now shares: the call under the 5 s `MACHINE_READ_WITHIN`, a timeout read as `Unreached`. The reads run concurrently with `join_all`. A dropped call is forgotten by the relay's own guard.
  - A read that fails or times out changes nothing of `machine_seen` or `machine_plans`, which the plans' grants are made of: a slow machine never takes a grant away.
  - A read that times out counts as a failed read: `machine_down`, and the "can't read" line after `MACHINE_DOWN_SAID`.
  - So that whole phase is bounded by about 5 s, however many machines there are.
- **Starts are never cut.** A start may already have reached a machine; each relayed call in it is bounded by the relay wait.
- **A long pass is said.** `plan_loop` keeps when its pass began. A pass still running after `PASS_LONG` (4 × `timing.tick`) is logged once: `tracing::warn!(seconds, "the plan runner's pass is still running: no plan starts a ticket until it ends")`. The warning is logged again only for a later pass.

### 4. Grant delivery is visible (machine_grants.rs)

`machine_grants` already computes, per machine, which plan grants it should hold. `CrewHub` gains `plan_grants_said: Mutex<BTreeMap<String, BTreeSet<String>>>`. After each computation, the plan-grant keys per machine are compared with what was last said. Each added or removed key is logged once:

- `tracing::info!(machine, grant, "a machine should now hold a plan's grant")`
- `"... no longer hold ..."` for one removed.

The map is only for logging, so it holds on any number of replicas: each replica logs its own view.

Together with the re-told wait, a grant that never arrives now shows up in this computer's own logs: wanted since T, start waiting since T.

### 5. A grant on its way is said plainly and comes sooner

Tonight's new plan showed the delivery lag. All five starts first came back "doesn't hold its plan's grant", then started by themselves within about 2 minutes. The lag comes from three steps in a row:

- the plan's machine grants are only read again once the machine watch's 15 s gate has passed;
- the native side reads `machine-grants` only every 30 s;
- the native side then writes the grant.

Two changes:

- **The wait is said plainly (desk, plans.rs).** A start refused `NotHeld` waits, and is said by one pure function, `waits_for_grant(key, machine, why)`: "VEL-15 waits for devbox to receive its plan's permission from Desk on this computer, which usually takes under a minute; it starts by itself then." Only when the machine said more than "not here yet" (the text after `: `, such as a stop made there) does that follow, as "devbox says: …".
- **Sooner (hub, plan_loop).** A `DeskEvent::Plan` whose plan's state, approved revision or pause changed clears the machine watch's plans gate (`machine_read[""]`). The very next pass then puts the plan in `machine_plans`, and the native side's next poll carries the grant. Other plan events leave the gate alone, so a busy plan doesn't re-read every plan each pass.
- **Sooner still (workforce-desk).** Only Desk's native side may write machines' grants (remote bosses §4.3). Desk's page hears the same plan event, and on such a change wakes the native side's grant keeping (`local_bosses::WAKE`), which reads the wanted grants after its 5 s floor, past the hub's next pass.

## Edge cases

- **Plan approved before the conversation, changed after but not yet approved:** it stays left.
- **Plan made before; the boss changes it, and the change applies without the person:** it stays left, and its boss isn't told again.
- **Plan made before; the person turns down a change:** it stays left.
- **Plan made before; the person approves a change after:** it runs from the next pass, and a later minor change keeps it running.
- **An unbound boss's change:** it applies through the edit path, not an approval, so it doesn't adopt the plan; the unbound boss's `start_now` on the person's words is an approval only for a draft.
- **Classic boss, or a conversing boss with no conversation yet:** unchanged.
- **Wait reason flips between two reasons:** each change is told, as now.
- **Ticket leaves To do:** its `Waiting` goes in the same retain as now.
- **Restart:** `plan_waiting` starts empty, so the first wait after a restart is told again. That is correct after a restart.
- **Machine read times out:** treated as unread, so what was seen is kept, as for any failed read.

## Tests (crates/hub/src/desk_crew/tests)

1. conversing_plans.rs: `a_plan_from_before_its_conversation_is_said_left_once_and_runs_once_the_person_approves_it_since`
   - An old plan is left, and its boss gets exactly one `plan_left` notice, even over two passes.
   - A minor change of the boss's alone applies and leaves it left, with no second notice.
   - A change the person turns down leaves it left.
   - A change the person approves makes `runs_plan` true, and a later minor change keeps it so.
2. The existing `a_plan_made_before_its_conversation_began_is_left_to_it_and_one_made_since_runs` keeps passing unchanged.
3. plan.rs unit tests for the pure `Waiting::wait`:
   - new `why` is told;
   - same `why` within `WAIT_RETOLD` says nothing;
   - same `why` after it is told with its minutes;
   - changed `why` is told at once.
4. plans tests: a machine plan whose relayed start is refused `NotHeld`:
   - is told once;
   - is told again with its minutes after `WAIT_RETOLD`, using `timing.minute` shrunk as the tests already do;
   - still makes no start.
5. A machine whose `desk.sessions` never answers keeps the pass within `MACHINE_READ_WITHIN`. Plans of other machines still start in that pass.
6. machine_grants: the plan-grant change log fires once per change. Asserted on the pure diff function `grant_changes(prev, now) -> (added, removed)`.
7. desk plans_tests: `waits_for_grant` says the wait plainly. It adds the machine's words only when they say more than "not here yet".

## Rules for the implementation

- No todos and no partial implementations.
- No comments beyond the ones that are absolutely needed. Existing doc comments are updated where behaviour changes.
- No duplicated code. The wait decision and the grant diff are each one pure function, used from one place.
- Follow the crate's patterns: `parking_lot::Mutex` state on `CrewHub`, `timing` for every duration, and plan notices through `BossStore::record` with a dedupe.
- One additive migration: `plans.approved_at`.
- Replicas: adoption reads Postgres alone, and the boss notice is deduped first-wins in Postgres. The re-told waits' pacing is in memory, as the plan runner's waits always were: Desk's crew runs in the one hub of the person's computer (`[desk] enabled`), never on a hub with replicas, and two runners on one Desk would race their starts long before their telling.

## Tonight, without a build

The boss itself can make the plan the conversation's own, through Desk's tools alone:

1. End the old plan. `end_plan` leaves its tickets as they are.
2. Propose a new plan that takes on the five tickets on devbox.
3. Have it approved.

A plan made now is newer than the conversation, so the runner runs it. Its plan grant goes to the devbox within about 30 s, and its tickets start.

Not safe: anything that edits the live database, the grants, or the hubs by hand.
