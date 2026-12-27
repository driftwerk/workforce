# A boss's update is posted once, whichever of a wake-up and a look reaches it first (DW-1231)

## What goes wrong

At Watch and Suggest, a crew wake-up's check-in is also the boss's update, sent as one
post (`watcher.rs` `wake`, via `update_for_wake`). The update look (`look_at_update` →
`update_of` → `resume` → `in_check_in`) sends the update as a check-in of its own when no
wake-up carries it. The two are kept apart by `CrewHub::updating`, an in-memory hold on
each boss's update.

The look kept that hold from its gather all the way through its own check-in, and that
check-in waits for the boss's mind. A wake-up that begins meanwhile holds the mind, finds
the update held, and `update_for_wake` returns None. The wake-up then posts its crew lines
without the update. Once the wake-up frees the mind, the look posts the update as a second
check-in, and the person gets two posts about the same news.

## Where it runs

The desk crew (`CrewHub::start` in `desk_driver::mount`) starts only on a hub with
`[desk] enabled`, the person's Desk hub. A boss hub without Desk returns before the crew
starts, so a desk store has one crew in one process. The holds are in memory, so the fix
rests on one `[desk]` hub per desk store: two replicas of a Desk hub on one store could
still post twice, as they could before this change. A rolling deploy that briefly runs
two `[desk]` processes on one store is such a case. `desk_crew::runs_for` says whether a
crew runs for a hub, and the test that a hub without Desk serves no line routes asserts
that it starts none.

## The rule

A pending update is posted exactly once. Its one owner is whoever holds the boss's update
(`CrewHub::updating`):
- a check-in that carries it (a wake-up's, or the look's own) holds it under the boss's
  mind;
- a look's `resume`, `send` and `catch_up` post under the hold alone, since they never
  wait for the mind.

The owner posts only what it reads afresh from Postgres under the hold: a pending update
that is not yet sent, isn't in the DM already, and whose check-in did not already answer
it (`posted_unmarked`). It marks the update sent (`answered`, `send`) before it lets go.

## Design

### 1. The look lets go before its check-in waits for the mind

`update_of` and `resume` return `eyre::Result<bool>`: whether the update is handed to a
check-in of its own. `resume` returns `true` where it used to run `in_check_in`. Every
other branch returns `false`, after the same work it does today.

`look_at_update` gathers under the hold as today, drops it, and only then runs
`in_check_in`. At most one handed check-in per boss is queued: `CrewHub::handing` is held
from the hand-off until `in_check_in` returns, and a look that finds it held leaves the
update for the queued check-in, exactly as the old hold made later looks skip.

### 2. The look's check-in takes the hold again, under the mind, and reads afresh

`in_check_in` yields to the person's own turn as `check_in_on` does, then runs under the
boss's mind (`with_mind`, which is reentrant). There it takes the hold again
(`updating_for`) and re-reads the update state. It works only on the pending update it
reads there, never on a copy from before the wait:
- If no handed update is pending, or it is already sent, a wake-up carried it, and the
  look posts nothing.
- If a check-in already answered it without its being marked told (a restart between, a
  failed mark), it marks it told (`answered`) and posts nothing.
- If the hour's check-ins are spent by now, it leaves the update, and the next look's
  `resume` sends it on its own.

Otherwise it runs its check-in. On a reply it calls `answered` with the fresh state, still
holding the update. With no reply, the update stays handed for the next look.

`posted_unmarked` is the one check for a handed update that went out but was never
marked told:
- **In the DM by its request id** (`away::posted_for`, which `send` uses too): a send whose mark
  failed. `send` then keeps the message it finds and tells the update.
- **Answered by the check-in that carried it:** the store's `answered_check_in` finds the
  latest answered check-in since the update was written (its `cutoff`) whose prompt
  carries the update's marker, whatever check-ins of
  other kinds (a heartbeat) answered since. Before the row keeps its answer (a stop
  between the check-in's post and its row), the DM still has it: the check-in's prompt
  carrying the marker, its turn ending on an answer of its own (`away::answered_after`).
  Desk's own posts after the prompt (a needs-you card, an update) are passed over, and a
  turn whose last row is a tool call is not taken as answered. A turn is kept in the
  session as it settles, so this reads what a finished turn left; it can't tell a turn
  whose answer was kept and whose run then failed from one that settled.
  `answered` then tells the update. A store or a DM that can't be read is an error, never
  "still to post".

`resume`, `in_check_in` and `update_for_wake` all use it before they hand or carry a
handed update. So a wake-up that comes first after a restart doesn't carry an answered
update again, and an update in the DM, or answered there, is not posted a second time.

### 3. A wake-up waits for a look's gather

`update_for_wake` takes the hold with `updating_for` instead of returning None when it is
held. `Hold` notifies a `tokio::sync::Notify` when it is dropped. The waiter makes its
`notified()` future before it tries `begin`, so it never misses a release. The wait is
bounded by `GATHER_WAIT` (2 minutes); past that, the wake-up carries nothing, as it does
today. The gather's writer is bounded so that this doesn't happen on a slow writer (5).

### 4. No deadlock

The hold is waited for only under the boss's mind, and nothing holding it waits for the
mind:
- a look's gather never needs the mind;
- the look's posting phase takes the mind first and the hold second.

Every wake-up runs under the mind. News of Desk's own, an assignment's (`wake_about`) or a
stall's, a due promise's or a close's (`wake_on`), is woken through one function,
`CrewHub::wake_on_its_own` in `watcher.rs` (6), as the wake loop's check-ins are. A wait
for a gather that runs out is logged.

### 5. A gather's writer is bounded within the wait

The update writer (the cheap model) is bounded, as a gather's slowest part. It is not its
only part that can be slow: a gather can also send held answers and restart a session
(`stalls.rs`, `held.rs`), and look up how the writer is billed, none of them bounded here.
A wake-up that waits for a gather past `GATHER_WAIT` goes without the update, as it did
before this change, says so in the log, and the update can then be a second post.
`composed` gives the writer one
deadline for an update, its re-ask included: `WRITE_WITHIN` (45 seconds), through
`write_by`. A call cut short counts as made, and only a failed call is given back.

A gather writes at most twice: a roundup with nothing to say, then the update. A constant
assertion keeps `2 * WRITE_WITHIN` below `GATHER_WAIT`. Past the deadline the writer has
failed, and the update is written plainly from the rows, as for any failed writer. It is
still pended and handed, so the look lets go well within the wait, and the waiting
wake-up carries it as the one post. A wake-up whose own writer runs out of time carries
it written plainly too. Nothing is dropped: neither a roundup the person asked for nor a
catch-up.

### 6. News of Desk's own outlasts the person's turn

No look finds an assignment's, a stall's, a due promise's or a close's news again, so it
must not be lost when the person's own turn starts while its wake-up waits for the update.
`wake_on_its_own(boss, what, trigger)` wakes the boss with it:
- at Act fully the trigger is a notice in the boss's running conversation, queued at once,
  with no wait for the person's turn or the mind;
- otherwise it yields to the person's turn and runs under the mind, as `woken`.

`woken` is `wake` that says why its turn gave no answer (`Unanswered`): the person stopped
it, it never ran because another turn held the DM (`session_turn_claim::held`, whose
claim-held error a crew turn now keeps by type), it never ran for another reason, or it
began and failed (`deliver::failed`). In the held case `after_the_dms_turn` waits for the
turn live in the DM to end (`live_turns.ended`), however long it runs, past the person's
yield too, and only then hands the trigger, marked `routine`, to the wake loop through
`wake_back`. The wake loop does the same with a check-in of its own that the DM refused:
its triggers go back as they were, their one retry unspent, so news is never dropped for a
DM held through several tries. A turn the person stopped is not tried again. The wake loop,
which tries a check-in that didn't run once more, no longer does so for one the person
stopped. A DM held by a turn on another hub process has no live turn here to wait for, and
is tried again at the loop's pace.

News whose turn failed, or never ran for another reason, waits in memory in the boss's own
queue (`news.rs`), wherever it was told: it is told again a minute later, then each half
hour, all that waits in one check-in, marked `routine`. It waits on while the person types
to the boss, Desk's breaker holds it or its check-ins are spent, and is let go once its
group is another boss's. What joins others that wait already goes when they do, not a
minute later. A turn that never ran counts for nothing, and has no limit on how often it is
tried again. One that began and failed may have acted, so news is told in three of those at
most, and each time after the first it says that an earlier check-in on it didn't finish
and to check what that did. A boss gone for a moment (its config reloading) is looked for
five times, a minute apart, then its news is let go. A hub restart loses what waits.

At Act fully this queue holds only what couldn't be queued as a notice (its boss gone, or
no Desk conversation yet). A notice whose turn failed stays in the boss's running
conversation, which tries it again with no limit (`run_notices`), and says as above whether
an earlier turn on it began.

Newer news about the same thing (its `about`) replaces the older. `woken` asks it with the
boss's mind held, and so does a notices turn at Act fully before it writes its prompt
(`still_news`; one with nothing left to tell starts no turn), so older news isn't told
after it wherever it waited, and the wake loop asks it of what is handed back, which so
never takes a newer one's place there. News that no longer holds (`still_holds`: a promise
closed, a session that ended or moved on, an assignment that went out or was closed) isn't
told either, the first time too; what can't be read counts as holding.

An assignment's news is about the assignment (`assignment:{id}`), so two assignments in one
session don't stand for each other. A close of a machine's sessions whose answer can't be
read is about those sessions (`closes_about`). News is in its session's group, else the
boss's own (`news_about`): a machine has no session of its own, and news handed back must
still be the boss's to see.

## Edge cases

- **Look first:** the look pends `p`, lets go of the hold and waits for the mind. The
  wake-up, which holds the mind, takes the hold, finds `p` handed and unsent, and carries
  it; `answered` marks it sent. The look then takes the mind and the hold, finds `p` gone
  or sent, and posts nothing. One post.
- **Wake-up first:** the wake-up holds the update and the mind, gathers `p` and carries it.
  A look meanwhile finds the update held and skips. Its next look finds nothing new. One
  post.
- **Looks every minute behind a busy mind:** only the first queues a check-in, and the
  rest leave the update to it.
- **No reply:** `p` stays handed and unsent, and the next look resumes it. It is never
  lost.
- **A restart:** nothing in memory survives, and nothing in Postgres is left held.
  Whoever comes first, a look (`resume`) or a wake-up (`update_for_wake`), finds an
  answered check-in by its marker and marks it told, or hands `p` again.
- **A failed mark:** a wake-up's check-in answered but `answered` failed to keep it told.
  A look queued behind the mind finds the answer by its marker, marks it told, and posts
  nothing.
- **A send whose mark failed:** with the check-ins spent, the update went out on its own,
  but `send` failed to keep it sent. The next look or wake-up finds it in the DM by its
  request id and tells it, rather than handing it to a check-in again.
- **A stop between a check-in's post and its row:** the DM has the check-in's prompt and
  the boss's answer, and the next look or wake-up tells the update from it. A stop after
  the prompt but before any answer leaves nothing in the DM, and the update is posted, once.
- **The person's turn holds the DM:** news of Desk's own goes to the wake loop and is told
  after their turn. The update the held check-in carried stays handed for the next look.
- **A writer slower than its bound:** the update is written plainly and pended within
  `GATHER_WAIT`. A waiting wake-up carries it, or else the look's own check-in does. One
  post.

## Not covered here

A wake-up about a session's turn end can still go out as a post of its own beside the
update about the same session:
- when it fires before the session's account (the update's news) is written;
- when the update's own check-in has already finished before the wake-up starts.

Fixing that means linking a wake-up's triggers to the sessions and accounts the update
tells (`Trigger` carries neither), and deciding when a turn-end wake-up should wait for the
account. That is a design change of its own.

News raised again in the same words while the first still waits elsewhere (for the DM's turn,
or for the boss's mind) isn't known as the same news, and can be told twice.

## Tests

`desk_crew::tests::updates`, at Suggest, drives a crew whose loops stop as they start, with
a writer that holds its first write until the test lets it go:
- **A look caught mid-gather while a wake-up runs:** the look gathers and waits in the
  writer, holding the update. A wake-up then begins under the mind. Once the writer is let
  go, the person has exactly one post, the only check-in is the wake-up's, it carries the
  update, and the update is told.
- **The reverse:** the wake-up gathers and waits in the writer, and a look meanwhile is
  turned away, finding the update held. Once the writer is let go, the person has exactly
  one post, carrying the update, and a look after adds none.
- **A wake-up with no reply:** the model refuses its check-in, the update stays handed, and
  the next look posts it once in a check-in of its own.
- **A wake-up first after a restart:** a check-in answered the handed update, but it was
  never marked told. The next wake-up marks it told and doesn't carry it again.
- **A heartbeat between:** as above, with a heartbeat answered after the unmarked
  check-in. The marker is still found.
- **An update in the DM but never marked sent:** the next look tells it, and the DM has it
  once.
- **A queued look after a failed mark:** a look's check-in is queued behind a busy mind
  when an answered check-in for its update is kept unmarked. Once the mind is free, the
  look marks the update told and adds no check-in.
- **A gather past its bound:** the look's writer fails, as one past its bound does, only
  once a wake-up waits for its gather. The look writes the update plainly and lets go, and
  the wake-up carries it as the one post.
- **A wake-up's own gather past its bound:** with no look running, the wake-up carries the
  update written plainly, and a look after adds nothing.
- **An update answered in the DM but never kept:** the check-in's prompt and answer are in
  the DM, its row has no reply. The next look tells it, and the DM has it once.
- **A failed check-in, then a card:** the DM has the prompt and then a needs-you card of
  Desk's own. The next look posts the update, once.
- **A check-in cut off by a restart, whose rerun failed too:** the DM has the prompt and
  then only the hub's apology, which is no answer. The next look posts the update, once.
- **An assignment's news** waits for the person's turn and then for the boss's busy mind
  before its check-in begins.
- **A wake-up under the boss's mind** takes the update a look handed to a check-in of its
  own; the look's check-in then has nothing to say. One post.
- **An assignment's or a stall's news outlasts the person's turn:** the person's turn
  starts while the news waits for the update. Its check-in finds the DM busy and runs
  nothing; once their turn is over the news is told, and told once.
- **News whose turn the person stopped** is not told again, whether stopped as it is first
  told or once the wake loop tells it.
- **News whose turns fail** is told in three of them, then let go. It isn't told again while
  the person types.
- **A boss gone for a moment** is told all that waited in one check-in, or by notices at Act
  fully; one gone for good has it let go. What waited of a group that became another boss's
  isn't told.
- **Older news** that waited, or is handed back late, is never told after newer news about
  the same thing.
- **A promise closed** while its news waited, for the person's turn, for the DM's or as a
  notice, isn't said to be due.
- **A DM held past the wake loop's tries:** a turn holds the DM, without the person's
  mark, through the wake loop's try and its retry. The news's check-in is tried once while
  it runs, and the news is told once after.
- **An update whose check-in never settled:** the DM ends on its tool call. The next look
  posts the update, once.
- **Looks behind a busy mind:** one look's check-in waits for the mind, a second look queues
  nothing more, and once the mind is free there is one post.
- `at_suggest_the_check_in_is_the_one_post` turns the quiet wake-up off
  (`wake = { quiet_minutes = 0 }`): its session never moves, so on a slow machine the boss
  was woken for it going quiet within the test's wait, which read as the update told twice.
  It no longer checks that a quiet wake-up and an update make one post.
- `a_hub_without_desk_serves_no_line_routes` asserts that no crew starts.

No TODOs or partial paths. Comments only where a reader needs the why.
