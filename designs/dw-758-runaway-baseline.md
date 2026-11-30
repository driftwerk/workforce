# A plan a boss is new on is no runaway, and a stopped boss is said and resumable (DW-758)

## Brief

Design brief, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

Implementation brief, verbatim:

> Please implement all changes correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please implement robust, elegant, production quality idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to implement the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you do not introduce todos or partial implementations and make sure to implement appropriate tests that all pass and the code all compiles and there are no fmt or linting/format/build issues.
> Please do not add any comments that are not absolutely needed and please make sure to not create excess code duplication.

Code rules: no TODOs, no partial implementations, no comment that isn't strictly needed, no duplicated code. Idiomatic, functional-style Rust in the code's own patterns. Every behaviour below has a test in "Tests".

G = `crates/hub-core/src/hub_core`, H = `crates/hub/src/desk_crew`.

## What happened

From 17:14 UTC on 24 Nov the plan guard stopped a Desk boss's own turns as a runaway, "about 62× its usual" of its weekly ChatGPT plan. The boss had just been switched from Claude to gpt-6.2-sol/astra. It stayed paused for hours.

## Root cause

Three faults, in G/plan_guard.rs and H/deliver.rs.

1. **The usual is one plan's share spread over every plan's hours.** `rate_from` takes the hour's plan and window (`of`: ChatGPT weekly) and sums the work's share of that window over the week before (`share_of(before)`). It divides that by `hours`: the hours the work began turns in, on any plan. A boss that ran on Claude for a week and on ChatGPT for an hour has its sliver of ChatGPT use spread over about 100 Claude hours, so its usual is close to zero and any ordinary hour reads as dozens of times it. A share of exactly zero would have gone to the new-work floor (`NEW_WORK_FLOOR`); the "62×" shows it was a small positive number. This lasts the whole week after a switch, not only its first hour.
2. **The person is told only by the check that happened to make the stop.** `Verdict::Stopped { first }` is `true` for the one `check` that records the stop. `held_by_plan` (a boss's own wake, a preflight) tells the DM only when it gets `first`. The boss's turn runs inside `within_opt(work, …)`, and every admission in it (`turn_loop::admit_turn_or_deny`, once per turn, per workflow step, per observe call, per subagent) checks the same work. Whichever of those makes the stop takes `first` and tells nobody (`Stopped { why: reason, .. }`). Every later wake gets `first: false`, so nothing is ever said.
3. **There is no way to resume a boss.** The notice ends "It goes on by itself in an hour, or when you say so." (`stopped_choices`), but nothing releases a boss's stop: `PlanGuard::release` is called only by tests, and `Work::boss` never carries `resumed_at`. After the hour's hold lapses the near-zero usual of (1) stops it again on its next busy hour, so it stays off hour after hour.

## Decisions

1. **A plan's usual is what the work uses in an hour it uses that plan.** The share usual divides the plan window's share by the hours that same plan and window was used in (the matched before-sum's own `hours`, capped at `USUAL_HOURS` as now), not by the hours of every plan's turns. The turns usual is unchanged: turns are the same whatever plan they run on, so it already is the work's usual across providers.
2. **A plan the work has barely used is new to it.** With fewer than `USUAL_MIN_HOURS` (3) hours of use on the hour's plan and window in the week before, the work has no usual there (`usual_share` 0), so it is judged as new work is: a runaway only past `NEW_WORK_FLOOR × runaway_min_percent` (9% by default) in the hour. A boss just switched to ChatGPT, or back, is held to that floor until it has a usual on its new plan. Its turns are still judged against its usual turns, so a real loop is caught at once.
3. **The hour's plan is chosen deliberately.** `of` is the hour's longest window, and of equal windows (two plans' weekly ones in the hour of a switch) the one the work used most of. Today the tie goes to whichever row was summed last. Its usual comes from (1) and (2).
4. **The stop is told from one place, once per stop, whichever check made it.** The guard exposes the stop itself: `pub struct Stop { at, until, why }` and `PlanGuard::stop_of(key, now) -> Option<Stop>`. The hub tells the person of a boss's stop by its identity, not by `first`: an ask keyed `runaway:{work.key}:{at}` (`at` in nanoseconds, so it names the stop exactly), opened only when no item ever had that key (`item_ever_keyed`). That is once per stop, across every path and restart. It is told in two places that both go through the same `CrewHub::tell_stopped`:
   - `held_by_plan`, on any `Admission::Stopped`, `first` or not.
   - `run_turn_with`, once the boss's own turn has run, however it ended: a stop that a check inside the turn made is said at once, not at the next wake.
5. **The person is asked, in plain words, with Resume.** The ask, posted to the DM through `post_item` with `needs_you`, as every needs-you is (right away by default):
   > Atlas's own turns used 4.2% of your weekly ChatGPT plan in the last hour, about 62× its usual. I've paused it. It goes on by itself at 18:14, or now if you resume it.

   Its one line (`layout.question`, as the DM shows asks in one line with the rest behind "more") is "I paused Atlas's own turns for using far more of your plan than usual." Its options are `Resume now` and `Leave it`. `cant_decide` is "Only you can resume work the plan guard paused.", so Act fully still shows the buttons and the boss never resumes itself. `holding_up` is "Atlas's check-ins, notices and wake-ups".
6. **Desk answers it, never the boss.** `answer_item` claims the item (`item_close`, which only one answer wins), then `runaway_answer`:
   - `Resume now`: `PlanGuard::release_stop(work.key, at)` releases the stop only if it is still the one asked about (`true`), so a stale button never lets go of a newer stop. Said: "Resumed: it goes on with its next check-in or notice." When it had already ended: "It had already gone on."
   - `Leave it`: nothing changes. Said: "Left paused: it goes on by itself at 18:14."
   - `goes_to_boss` is false for both.
   - Released, what the boss did before is not held against it (`release` stamps `released`).
7. **The ask closes when the stop ends.** `past()` gains `runaway_ask_past`, which the items loop runs over every open item each minute (`look_at_items`): an ask whose stop is no longer the guard's (it lapsed, was released, or the hub restarted) is closed `Lapsed`, "It went on by itself.", so its buttons go dead.
8. **Bosses only.** A job is turned off and told by the scheduler, a monitor by its engine, and each is resumed by turning it back on. Neither changes. `stopped_choices` loses its boss wording ("or when you say so"): only the ask says what a boss's person can do.

No Desk app change: an ask with options already shows its buttons in the DM (`Answers`). No migration: the ask lives in the open-item store and the stop in the guard's memory.

## Changes

### hub-core

- G/plan_guard.rs
  - `const USUAL_MIN_HOURS: u32 = 3`.
  - `rate_from`: `of` by (window minutes, share) from the hour, else the week before. `usual_share` is the matched before-share over its own hours (`min(USUAL_HOURS)`), or 0 with fewer than `USUAL_MIN_HOURS`. `hour_share`, `hour_turns`, `usual_turns` unchanged.
  - `Stop` becomes `pub` with `pub` fields, and derives `PartialEq`. `stopped` returns `Option<Stop>`; `check` and `is_stopped` read it.
  - `pub fn stop(&self, key, why, now) -> Stop` records a stop; `check` makes every stop through it.
  - `pub fn stop_of(&self, key: &str, now) -> Option<Stop>`.
  - `pub fn release_stop(&self, key: &str, at: DateTime<Utc>) -> bool`: `release` when the stop under `key` began at `at`.
  - `stopped_choices`: the `_` arm (heartbeats and others) says "It goes on by itself in an hour." The boss's words come from the ask.

### hub

- H/runaway.rs (new, `mod runaway;`) holds all of it, so no other module grows:
  - The key: `fn runaway_key(work_key, at) -> String`, `fn stop_asked(key) -> Option<(&str, DateTime<Utc>)>`.
  - `enum Answer { Resume, Leave }`, `fn answer_of(&OpenItem, &str) -> Option<Answer>` (only the item's own options), `pub(super) fn answers(&OpenItem, &str) -> bool`.
  - Words: `fn asked_words(&Stop, now, tz)`.
  - `CrewHub::tell_stopped(&self, service, work)`: reads `stop_of`; asks once by key. `tell_if_stopped(service, Option<&Work>)` for the end of a turn.
  - `CrewHub::runaway_answer(&closed, &str) -> Option<String>`.
  - `CrewHub::runaway_ask_past(&OpenItem) -> Option<Option<(ClosedBy, String)>>`.
- H/plan_limit.rs: `at_time` becomes `pub(super)`, shared.
- H/deliver.rs
  - `held_by_plan` calls `tell_stopped` on any `Stopped` and drops its own notice.
  - `run_turn_with` calls `tell_if_stopped` once the own turn has run (after `conduct`, as its admissions run inside it), and when it fails to start.
- H/items.rs: `answer_item` calls `runaway_answer` after `plan_limit_answer`; `goes_to_boss` is false for `runaway::answers`; `past` calls `runaway_ask_past` after `limit_ask_past`.
- docs/CONFIGURATION.md: the usual is per plan, over the hours it ran on it; a plan with under three hours of use is new; a stopped boss's person is asked to resume it.

## Edge cases

- **Switched mid-hour:** both plans in the hour; judged on the one with the longest window it used most of.
- **Switched back to a plan it had a usual on:** that plan's own usual, from its own hours, holds.
- **Sparse readings** (a plan that reports whole points moves in steps): the usual is over the hours it moved in, never under the real rate, so no false stop; the turns usual still catches a loop.
- **Stop made inside a turn:** said when that turn ends; a later wake finds the same key and says nothing more.
- **Two paths telling at once:** `item_open` dedupes by key (`Opened::Again`), so one post.
- **Resume pressed after the stop lapsed and a new one began:** `release_stop` refuses the newer stop; the older ask was closed by `past`, and the newer stop has its own ask.
- **Resume and Leave at once:** `item_close` lets one win; the other is "That was already settled."
- **Hub restart:** stops are in memory; the ask's stop is gone, so `past` closes it.
- **The person set an hourly limit** (jobs only): unchanged.
- **A boss with no plan login** (an API key): the share is not counted; turns still are; told the same way.

## Tests

hub-core `plan_guard`
- The DW-758 case: a week of hourly Claude share and turns for `Work::boss`, one small ChatGPT share earlier in the week, then 3.5% of the ChatGPT week in the last hour: no runaway, and `usual_share` 0 on ChatGPT. The same with 9.5% in the hour: a runaway, said without "×".
- After a switch with three or more hours on ChatGPT: the usual is ChatGPT's own per-hour share, so an ordinary hour proceeds and ten times it stops.
- A mixed hour picks the plan used most of.
- A loop of turns on a new plan is still a runaway.
- `stop_of` returns the stop, `release_stop` releases only the stop asked about, and a lapsed stop is gone.
- The existing tests (daily job's usual 3.5, "40× its usual", "33× its usual" turns, new work's floor, release) pass unchanged.

hub `runaway` units
- `answer_of` reads "Resume now" and "leave it", nothing else and no other item's options. The key round-trips. `asked_words` says the stop and its time.

hub `desk_crew/tests/runaways.rs` (a boss of a person of its own, so the hub's shared plan guard holds no other test's boss)
- A boss whose own turns are a runaway: its wake is held, one ask with `Resume now` / `Leave it` is in the DM, and a second wake opens no other.
- A stop made by another check (`PlanGuard::stop`, its `first` never seen by the wake) is still told, once.
- `Resume now` releases it: the next wake runs, the item is closed, and the answer never reaches the boss.
- `Leave it` keeps it stopped and says when it goes on.
- A lapsed or released stop's ask is closed by the sweep.

## Review fixes

- **Rare work keeps its usual.** Work is new on a plan only when it ran more on other plans: its hours on the plan are under `USUAL_MIN_HOURS.min(hours on other plans)`. A weekly or event-driven job on one plan keeps its usual (a weekly 0.5% run looping to 8% is stopped; a heavy 9% run proceeds); the DW-758 boss, a week on Claude and an hour on ChatGPT, is still new.
- **The usual is over the hours the work ran on the plan.** Turn rows now carry the plan the turn ran on (`WorkUseRow::turn(work, payer, plan, at)`, `PlanGuard::began(work, payer, plan)` from the admission's login), so the denominator is the work's turn-hours on that plan, not the hours the plan's reading moved (a plan reporting whole points moves in steps). Rows kept before this have no plan: their hours count as the plan's reading-moved hours and toward no other plan. The turns usual is over every plan's turn-hours.
- **Only the person settles it.** `crew.close_item` refuses a runaway, plan-limit or plan-ending ask: "Only the person settles this."
- `release_stop` compares and removes under one lock.
- A parked runaway or plan-limit ask closes when its stop or pause ends: `past` checks them before the parked short-circuit.
- An answer to an older stop while a newer one holds says so: "It's still paused, under a newer stop: it goes on by itself at …".
- `holding_up` is "Atlas's check-ins, notices and wake-ups".
- Tests: a stop made inside the boss's own turn is asked as the turn ends; a stop that lapses unanswered closes its ask and the boss goes on; the boss can't close any of the three asks; the rare-work and plan-hours cases in `plan_guard`.

## Re-review fixes

- The turns usual's hours are the most on any one plan, so an hour with turns on two plans (or a plan and an API key) counts once.
- `admit_turn_or_deny` on the turn host takes the call's model (`None`: the agent's default), so a turn admitted for a model is judged and its turn counted on that model's plan; the eval grader resolves its model first and passes it.
- Tests: a mixed-plan week keeps its turns usual; a turn admitted on a model is judged on its plan; parked runaway and plan-limit asks close `Lapsed` when what held them ends.

## Third review fixes

- The turns usual's hours are counted exactly: `TelemetryStore::work_turn_hours` counts the distinct clock hours a work's turns began in, across every plan (SQLite and Postgres, on the existing `work, at` index; no migration). Work that ran 100 hours on Claude and 68 on ChatGPT is held to 168 hours, and an hour on two plans still counts once. The in-memory `rate_of` counts the same way.
- The paused-goal test can no longer pass without the pause working: its stall window is three seconds, the pause lands before any stall is told (asserted), and the quiet after it outlasts the window.
- Tests: hopped work's usual over every hour, in memory and through the store; the store's count matches on SQLite and Postgres.
