# A wake-up repeats no session news the boss's update already told (DW-1231)

## Prompts

Design, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

Implementation, verbatim:

> Please implement all changes correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please implement robust, elegant, production quality idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to implement the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you do not introduce todos or partial implementations and make sure to implement appropriate tests that all pass and the code all compiles and there are no fmt or linting/format/build issues.
> Please do not add any comments that are not absolutely needed and please make sure to not create excess code duplication.

Review, verbatim (backend only; this change has no frontend):

> First, backend: Please review all backend changes to make sure we have implemented this correctly, and we didn't miss anything or cause any bugs, and we have handled any edge cases.
> Please check that all the code is production quality idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please check that this is the most elegant and best solution possible from both a code and an architectural perspective
> Please check there are no todos or partial implementations and there are appropriate tests that all pass and the code all compiles and there are no fmt or linting/format/build issues.
> Please remove any comments that are not absolutely needed and please check that we don't have any excess code duplication.

## What goes wrong

At Watch and Suggest the boss's update is one post. Its wake-up check-in carries the update
(`update_for_wake`), and #894 makes a pending update go out exactly once. Two posts about
the same news can still reach the person:

1. **The update went first.**
   - A look's own check-in tells the update. The update says what session S's account
     says, or lists S's question as waiting on the person.
   - A wake-up then begins, either about S's turn end (`Kind::Finished`) or about S's
     question. It posts S's news again, as a second message.
2. **The wake-up went first.**
   - A session's turn end wakes the boss before Desk has written S's account for that turn.
   - The wake-up posts its line. S's account lands seconds later as news for the next
     update, and that update tells S again.

## Where it applies

It applies at Watch and Suggest with updates on, for a boss that runs the old way and not
as one conversation (`!level.acts() && o.updates.enabled && !orchestrates`). That is the
only case where a wake-up's check-in and the update are the same kind of post.
- At Act and Act fully, wake-ups are notices or acts, and nothing changes there. They never
  wait.
- A session the boss runs (`work_line`) wakes its own work turn on the session's line, not
  a DM post, so it is unchanged.

## Design

### 1. A trigger says whose news it is

`Trigger` gains `news: Option<News>`:

```rust
/// A session's turn end, which its account tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct News {
    pub session: Uuid,
    pub at: DateTime<Utc>,
}
```

`event_trigger` sets it for a `Kind::Finished` event whose subject is a session. Every other
construction site sets `news: None`:
- the needs-you, quiet and working sweeps;
- undelivered messages;
- the regular sweep;
- `Trigger::line`;
- the board, stalls and assignments;
- the orchestrator's `into_trigger`.

`RETRIED` copies keep it, through `..t.clone()`. A question's subject is already on the
trigger: `about` (its question key) and `group`.

### 2. Desk says when a turn end's account has caught up

The turn end is recorded first, and the harvest runs after it on the ledger worker:
`spend_read_ending` → `read_spend_held` → `account_turn_ended` → `account_refresh(TurnEnd)`.
A refresh that finds nothing new writes nothing, so the stored account can't say that it
caught up. Desk keeps that in memory, on the turn-end path only (a read's catch-up may start
before the turn is harvested):

- `turn_caught: Mutex<HashMap<Uuid, DateTime<Utc>>>`: per session, the newest turn end
  (its `crew::now()` at the harvest, after the event) whose refresh succeeded. It is set in
  `account_turn_ended`'s task on `Ok`. A failure sets nothing.
- `settled: tokio::sync::Notify`: notified when each turn-end refresh ends, whether it
  succeeded or failed.

There are two new public methods:

```rust
/// Whether session `id`'s account has caught up with a turn that ended
/// at `at`.
pub fn account_caught_up_with(&self, id: Uuid, at: DateTime<Utc>) -> bool
/// The same, waited for at most `within`: false past it, and at once for
/// a session that keeps no account.
pub async fn account_settled(&self, id: Uuid, at: DateTime<Utc>, within: Duration) -> bool
```

`account_settled` makes its `notified()` before each check, so it misses no notification.

A session that emits `Finished` but never reaches `account_turn_ended` either keeps no
account (`account_kept_for` is false: no wait), or has no records (`read_spend_held`'s early
returns), and then the bound applies.

### 3. A turn-end wake-up settles its accounts first, outside the mind

There is one way in for a wake-up with news, called by both the wake loop and the tests:

```rust
pub(super) async fn wake_settled(self: &Arc<Self>, service, o, triggers) -> bool
```

- **Where updates apply:** it awaits `settle(&triggers)` first. That is every distinct
  `News` waited for together with `account_settled`, under one `timing.gather` deadline,
  and it returns the set of sessions that settled. Only then does it take the mind and run
  `wake(service, o, triggers, &settled)`.
- **Elsewhere:** it takes the mind and runs `wake` with an empty set, as today.

A batch that mixes a turn end with other triggers waits as one. The wait is bounded, and
the batch's `w.firing` slot is taken meanwhile, as it is during the check-in itself.

`Timing` gains `gather: Duration`: 2 minutes by default, and short in the tests' `FAST`.
#894's `GATHER_WAIT` becomes `timing.gather`, so there is one bound. stalls.rs and
assignments.rs have no `News`, so they call `wake` under the mind with an empty set.

### 4. Under the hold, a wake-up drops what the update tells

Where updates apply, `update_for_wake` runs first, under the update's hold. It returns the
carried pending update and the state it read. A trigger is dropped from the lines when
`told(t, settled, carried, &state)` holds:

- **Turn end** (`news: Some(n)`): `settled` contains `n.session`, and either:
  - the carried update names it (`p.update.sessions`);
  - or nothing is carried, and `state.last_update_at >= n.at` (an update went out after this
    turn end, with its account caught up).
- **Question** (`about: Some(key)`): an ask the update put to the person covers it, unless
  the trigger is a reminder (section 5).

`UpdateState::told` is not used as evidence: routing and regathering advance it without a
post.

What is left:
- **Lines left, or an update carried:** the check-in runs as today, over the lines left.
  Approvals and `hop` come from all the triggers.
- **No lines and no update:** no check-in runs, and `wake` returns true, so nothing is
  retried. The dropped triggers carry no approvals:
  - a `Finished` trigger has none;
  - a raised question's request is already on the person's card.
- **No lines but an update carried:** the check-in carries the update alone. The prompt says
  "Nothing else happened on the crew since you last looked." in place of the empty list.

### 5. An update that lists a question raises it

When an update is told, its `waiting` and `needs_you` items are recorded as the boss's told
asks, by their items' keys: `told_asks`, kept until the next update. This happens in
`told`, the one place all three ways an update goes pass through (a look's check-in, a
wake-up's, one sent on its own).

A wake-up drops a question trigger (`about`) that one of those asks covers, or that the
update it carries covers:
- **A request:** the same key (`approval:{session}:{request}` on both).
- **A session's question:** an item keyed `waiting:{session}:…`, for a trigger keyed
  `asked:`, `needs:` or `waiting:` about the same session. Those keys differ by
  construction: the item's names when it began waiting, and the trigger's names what was
  asked. A session waits on one question at a time.

A reminder (`REMINDER`, said once `remind_minutes` passed) still goes.

The wake loop's own `raised` marks are left as they are: the loop already marks a question
raised as its wake-up fires, so the drop above settles it.

### 6. When the account doesn't settle in time: the line goes, and is never repeated

The wake-up goes on after `timing.gather` and posts its line once. Losing information is
worse than a second post, so the late account is still told, but only what it adds beyond
the line:

- **Keep what was lined.** The crew keeps `lined: Mutex<HashMap<(String, Uuid), Lined>>`,
  per boss and session, with `Lined { at: n.at, told: Option<Told> }`. `told` is the session's
  `Told` in the update state when the line went. An entry is set for every turn-end line
  whose session hadn't settled and that the wake-up posted (its check-in answered). A newer
  line about the same session replaces it.
- **Fold it in before a batch.** Before `batch` (in `update_of` and `update_for_wake`, one
  helper `fold_lined`), each entry of the boss's whose account has caught up
  (`account_caught_up_with(session, lined.at)`) is folded into the update state's `told`:
  - `done_at` becomes the newest done line of the account now, so the line stands for what
    the turn did;
  - `next` and `waiting_on` stay as `lined.told` had them.

  This is written with a new `update_told(boss, told)` store call. The entry is then
  removed.
- **What the batch then tells.** `changed` sees only what the account adds: a new next step,
  or a new wait (`Change::Small`). If it adds nothing beyond the line, it is `Change::None`:
  marked told silently.
- **Entries that never settle.** They are replaced by the session's next line, and dropped
  after a day (`LINED_FOR`).
- **A restart** loses the entries. The late account is then told in full once, which is the
  pre-change behaviour and loses nothing.

### Ordering, case by case

- **Update first, then a turn-end wake-up:** an update went out after S's turn end, with S's
  account caught up, so S's line drops. With nothing else, nothing is posted. One post.
- **Update lists S's question, then a wake-up about it:** the ask covers it, so its line
  drops. One post.
- **Turn-end wake-up first, account not yet written:** `settle` waits outside the mind until
  the account catches up. The carried update names S, so S's line drops and the update says
  it. One post.
- **Account late:** the line posts once. The next update tells only a new next step or wait,
  or nothing.
- **News newer than the last update:** the line stays, and posts once.
- **Several sessions in one wake-up:** only the told lines drop.

## Tests

Hub tests, `desk_crew::tests::updates`, at Suggest, with the crew's loops stopped as in
#894. The desk is built with a fake `Accountant` that holds each answer until the test
releases it, so the turn-end refresh is real.

The test says when an account caught up, with a `test-support` hook:
```rust
#[cfg(feature = "test-support")]
pub fn account_turn_caught_now(&self, id: Uuid)
```
It records what a turn end's refresh that came through records (`account_turn_caught`, the
one helper both use) and wakes the waiters. Hub dev-dependencies already enable
`test-support`, and the real refresh path is the desk tests' to prove. The desk is built
with an accountant (`NoModel`, never reached) so that its sessions keep accounts. Each test
calls `wake_settled`.

- `a_turn_end_wake_up_after_the_update_told_it_posts_nothing`: one post in all, one
  check-in, and `true`.
- `a_wake_up_about_told_news_and_more_posts_only_the_more`: two check-ins, and the second
  prompt holds the other line but not S's.
- `a_turn_end_wake_up_waits_for_its_account_then_posts_once`: while S's refresh is held, the
  mind stays free. Once it is released, one post carries the update naming S, without S's
  line.
- `a_late_account_adds_only_its_next_step_after_the_line`:
  1. S is told by an earlier update.
  2. The refresh is held past `gather`, and the wake-up posts S's line.
  3. The refresh lands with new done lines and a new next step.

  Expected: the next look's update tells S's next step and none of the done lines.
- `a_late_account_adding_nothing_beyond_the_line_is_told_silently`: as above, but the
  account's next step and wait are unchanged. Expected: the next look posts nothing about S.
- `a_wake_up_about_a_question_the_update_listed_posts_nothing`: an update listing S's
  waiting item is told (`asks_told`), then a wake-up about S's question runs. Expected: no
  post and no check-in.
- `an_act_level_wake_up_never_waits_for_an_account`: at Act fully, with the refresh held,
  the notice is given at once.

Desk tests, `service::session_account_tests`:
- `account_settled` is false while the turn end's refresh runs, and true once it comes
  through.
- It is not settled by a read's refresh after that.
- It is false at once for a session that keeps no account.

Unit tests, `told_news::tests`, cover `told` and `covers`:
- a turn end is told only once settled and with an update after it;
- a question matches by its key, or by its session's waiting item;
- a reminder still goes;
- another session's question, or a request, isn't matched.

`at_suggest_the_check_in_is_the_one_post` and #894's tests stay unchanged.

## Rules

- No TODOs, partial paths or migrations. Everything is in memory, on the one `[desk]` hub per
  desk store that #894 rests on.
- Comments only where a reader needs the why.
- No duplicated logic:
  - `told` is the single test of "already told";
  - `settle` is the single wait;
  - `wake_settled` is the single way in for a wake-up with news;
  - `fold_lined` is the single way a line enters `told`;
  - `Timing::gather` is the single bound.
