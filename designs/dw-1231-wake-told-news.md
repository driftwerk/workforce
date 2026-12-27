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

The turn end is recorded, and the harvest then runs on the ledger worker:
`spend_read_ending` → `read_spend_held` → `account_turn_ended`, which marks the account
behind (`ended`) → `account_refresh(TurnEnd)` → `account_caught_up`.

A refresh that finds nothing new writes nothing, so the stored account can't say that it
caught up. Desk keeps that in memory instead:
- **What it keeps.** `turn_caught: Mutex<HashMap<Uuid, VecDeque<DateTime<Utc>>>>`: per
  session, when each turn-end refresh came through, the newest last, at most `TURNS_CAUGHT`
  (8). It is recorded only on the turn-end path's success; a read's refresh may start before
  the turn is harvested.
- **While the records are read.** The harvest takes the turn end off `ending` before
  anything else, even a session it then passes over, and marks a session that keeps an
  account behind (`ended`) before it reads the records. So the turn is pending at every point
  until its refresh comes through.
- **How waiters hear of it.** `turn_settled: Notify` is notified when each turn-end refresh
  ends, whether it came through or not.

Two new public methods:

```rust
/// When session `id`'s account caught up with a turn that ended at `at`:
/// the first of its turn ends' refreshes to come through since.
pub fn account_caught_up_with(&self, id: Uuid, at: DateTime<Utc>) -> Option<DateTime<Utc>>
/// The same, waited for at most `within` while a turn end's refresh is
/// under way: none past it, nor at once with no account or none coming.
pub async fn account_settled(&self, id: Uuid, at: DateTime<Utc>, within: Duration) -> Option<DateTime<Utc>>
```

A turn's account has caught up once a turn-end refresh comes through at or after the turn
ended, and no turn end from then on still waits: neither one whose records are still to be
read (the ledger's `ending`), nor one harvested at or after it whose refresh hasn't come
(`ended`). Comparing the refresh's completion, not the harvest's start, holds whichever came
first: the turn-end event, or the harvest (Codex queues its harvest before the event). The
waiting turn ends keep a refresh for an earlier turn, finishing late, from counting for a
newer one it never read.

`account_settled` returns at once in two cases:
- **No account:** the session keeps none (`account_kept_for`).
- **Nothing coming:** no turn end waits for its records to be read (`ending`) or for its
  refresh (`ended`). This covers an engine whose turn ends aren't harvested.

A line said without waiting is still never repeated (section 6). `account_settled` makes its
`notified()` before each check, so it misses no notification.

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

`Timing` gains `gather: Duration`: 2 minutes by default, and 30 seconds in the tests' `FAST`.
#894's `GATHER_WAIT` becomes `timing.gather`, so there is one bound. stalls.rs and
assignments.rs have no `News`, so they call `wake` under the mind with an empty set.

### 4. Under the hold, a wake-up drops what the update tells

Where updates apply, `update_for_wake` takes the update's hold and reads the update state
there, with section 6's fold applied. It returns a `ForWake`:
- `state`: what the person was told;
- `carried`: the update it carries as its one post (handed already, or written now from what
  changed). The hold is kept with it until the update is told.

The wake-up drops a trigger when `Telling::tells` holds, on evidence of what was told:
- **Turn end** (`news: Some(n)`): the session settled, the update names it, and says what its
  account says now (`Told::of(account)`):
  - with an update carried, it names S (`p.update.sessions`) and `p.told[S]` matches;
  - with none, the last update told named S, `state.told[S]` matches, and
    `state.last_update_at >= n.at` (it was told by an update after the turn ended, not only
    routed).

  `told` alone isn't enough: a batch copies it for every session, so a session whose account
  added nothing matches it without the update saying a word of it.
- **Question** (`about: Some(key)`): an ask still put to the person covers it, and the
  trigger is no reminder (section 5).

What is left:
- **Lines left, or an update carried:** the check-in runs as today, over the lines left.
  Approvals and `hop` come from all the triggers.
- **No lines and no update:** no check-in runs, and `wake` returns true, so nothing is
  retried. The dropped triggers carry no approvals:
  - a `Finished` trigger has none;
  - a question that still waits is already on the person's card.
- **No lines but an update carried:** the check-in carries the update alone. The prompt says
  "Nothing beyond your update, below." in place of the list.

### 5. An update that lists a question raises it

When an update is told, what it told is kept as the boss's `LastTold`, until the next update:
the sessions it named, and the ids of its `waiting` and `needs_you` items. This happens in
`told`, once `update_sent` keeps it, the one place all three ways an update goes pass
through. A restart loses it, and a wake-up then says its lines.

At wake time, the asks still open (the told ones and the carried update's, read with
`open_items_of`, closed ones left out) give their keys. A question trigger is dropped when
one covers it:
- **The same key:** a request's `approval:{session}:{request}`.
- **A session's question:** an item keyed `waiting:{session}:…` covers an `asked:` or
  `waiting:` trigger about the same session. Those keys differ by construction (the item
  names when it began waiting, the trigger what was asked), and a session waits on one
  question at a time.

A `needs:` event (a request) is matched only by its own key, so it is always said. A
reminder (`Trigger::reminder`, set by `fresh`) still goes, retried or not. An answered ask
no longer covers a new question of its session.

### 6. A turn end said by its line is never told again

Every turn-end line a wake-up says, settled or not, is kept: `lined`, by boss and session,
holding when the turn ended. It is kept only for sessions that keep accounts. A newer line
replaces it, and it is dropped after a day (`LINED_FOR`).

`fold_lined(boss, told)` folds into a `told` map each entry whose account caught up with
its turn (`account_caught_up_with(session, at)` gives when):
- `done_at` becomes at least the newest done line written by then, so that turn's done lines
  count as told, and a later turn's don't;
- `next` and `waiting_on` stay as the map has them (what the person last heard), defaulting
  to nothing for a session never told.

It is applied:
- **Before every batch** (`update_of`, `update_for_wake`): on the state, kept
  (`update_told`) only when it moved what the person was told. With no update pending, the
  entries it folded go: every later batch starts from that state.
- **As an update is told** (`told`): on a copy of its `told`, so that an update written before
  the account came doesn't put it back. The entries it folded go once `update_sent` keeps
  it.

An entry goes only while it still holds the turn end that was folded, so a newer line of the
same session stored meanwhile stays.

What the batch then tells of the session is only what the account adds beyond the line: a
new next step, or a new wait. If it adds nothing, nothing is said. That holds for a roundup
too: with finished work for the roundup, a turn end a wake-up's check-in already posted at
Watch or Suggest isn't listed again. A restart loses the
entries, and the late account is then told in full once, as before this change.

### Ordering, case by case

- **Update first, then a turn-end wake-up:** an update went out after S's turn end, with S's
  account caught up, so S's line drops. With nothing else, nothing is posted. One post.
- **Update lists S's question, then a wake-up about it:** the ask covers it, so its line
  drops. One post.
- **Turn-end wake-up first, account not yet written:** `settle` waits outside the mind until
  the account catches up. The carried update tells S's account, so S's line drops and the
  update says it. One post.
- **Account late:** the line posts once. The next update tells only a new next step or wait,
  or nothing.
- **News newer than the last update:** the line stays, and posts once.
- **Several sessions in one wake-up:** only the told lines drop.

## Tests

Hub tests, `desk_crew::tests::updates`, at Suggest, with the crew's loops stopped as in
#894. The desk keeps accounts (`NoModel`, an accountant never reached), and its boss tells
finished work and progress at once, with no quiet hours, so nothing depends on the hour.

`test-support` hooks stand in for the harvest and the refresh:
- `account_turn_harvested_now`: a turn end is harvested, its refresh to come;
- `account_turn_caught_now`: that refresh came through.

The real path is the desk tests' to prove. Each test calls `wake_settled`. Times come from
`crew::now()`, which keeps microseconds, as events do.

- `a_turn_end_wake_up_after_the_update_told_it_posts_nothing`
- `a_wake_up_about_told_news_and_more_posts_only_the_more`
- `a_turn_end_wake_up_waits_for_its_account_then_posts_once`: the mind stays free while it
  waits.
- `a_late_account_adds_only_its_next_step_after_the_line`
- `a_late_account_adding_nothing_beyond_the_line_is_told_silently`
- `a_caught_up_turn_end_said_beside_a_busy_update_is_not_told_again`: the update's hold is
  taken, so the line goes beside it; the update after tells only the next step.
- `an_update_sent_after_a_lines_account_came_keeps_it_told`: an update written while the
  mind is busy, before the line's account came, is sent after it, and nothing is told again.
- `a_wake_up_about_a_question_the_update_listed_posts_nothing`
- `a_question_after_the_one_the_update_listed_was_settled_is_said`
- `an_act_level_wake_up_never_waits_for_an_account`: at Act, with a refresh pending and a
  30-second bound.

`FAST.gather` is 30 seconds, so the tests that wait for a gather don't race a loaded CI;
only the busy-update test, which waits it out, takes 1 second.

Desk tests, `service::session_account_tests`:
- `account_settled` waits while the turn end's refresh runs and gives when it came through;
- a read's refresh after that doesn't count as a turn end's, nor a refresh while a later turn
  end waits;
- it returns at once with nothing coming, or with no account kept.

Unit tests, `told_news::tests`:
- `Telling::tells` with the update carried and with it gone;
- an unchanged account the update doesn't name;
- an older account told;
- an update told before the turn ended;
- an account late;
- a question matched by key or by session;
- a reminder, retried or not;
- another session's question, and a request.

`at_suggest_the_check_in_is_the_one_post` and #894's tests stay unchanged.

## Rules

- No TODOs, partial paths or migrations. Everything is in memory, on the one `[desk]` hub per
  desk store that #894 rests on.
- Comments only where a reader needs the why.
- No duplicated logic:
  - `settle` is the single wait;
  - `wake_settled` is the single way in for a wake-up with news;
  - `fold_lined` is the single way a line enters `told`;
  - `Telling::tells` is the single test of whether a trigger is told;
  - `Timing::gather` is the single bound.
