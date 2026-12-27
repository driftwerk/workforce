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
still post twice, as they could before this change. `desk_crew::runs_for` says whether a
crew runs for a hub, and the test that a hub without Desk serves no line routes asserts
that it starts none.

## The rule

A pending update is posted exactly once. Whoever holds the boss's update under its mind,
and finds the pending row in Postgres still this update and not yet sent, posts it. It
marks the update sent (`answered`) before it lets go.

## Design

### 1. The look lets go before its check-in waits for the mind

`update_of` and `resume` return `eyre::Result<Option<Handed>>`, where `Handed { owner, p }`
is an update handed to a check-in of its own. `resume` returns `Some(Handed)` where it used
to run `in_check_in`. Every other branch returns `None`, after the same work it does today.

`look_at_update` gathers under the hold as today, drops it, and only then runs
`in_check_in`. At most one handed check-in per boss is queued: `CrewHub::handing` is held
from the hand-off until `in_check_in` returns, and a look that finds it held leaves the
update for the queued check-in, exactly as the old hold made later looks skip.

### 2. The look's check-in takes the hold again, under the mind, and reads afresh

`in_check_in` yields to the person's own turn as `check_in_on` does, then runs under the
boss's mind (`with_mind`, which is reentrant). There it takes the hold again
(`updating_for`) and re-reads the update state:
- If the pending update is no longer `p`, or `p` is already sent, a wake-up carried it,
  and the look posts nothing.
- If the hour's check-ins are spent by now, it leaves `p`, and the next look's `resume`
  sends it on its own.

Otherwise it runs its check-in. On a reply it calls `answered` with the fresh state, still
holding the update. With no reply, `p` stays handed for the next look.

### 3. A wake-up waits for a look's gather

`update_for_wake` takes the hold with `updating_for` instead of returning None when it is
held. `Hold` notifies a `tokio::sync::Notify` when it is dropped. The waiter makes its
`notified()` future before it tries `begin`, so it never misses a release. The wait is
bounded by `Timing::gather` (2 minutes); past that, the wake-up carries nothing, as it does
today.

### 4. No deadlock

The hold is waited for only under the boss's mind, and nothing holding it waits for the
mind:
- a look's gather never needs the mind;
- the look's posting phase takes the mind first and the hold second.

Every wake-up runs under the mind. The one wake-up that didn't, in `assignments.rs`
(`wake_about`), now does, as `stalls.rs` and the wake loop already did; it still yields to
the person's own turn first. A wait for a gather that runs out is logged.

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
  `resume` finds an answered check-in by its marker, or hands `p` again.
- **A gather longer than `Timing::gather`:** the wake-up goes on without the update, as
  before this change.

## Not covered here

A wake-up about a session's turn end can still go out as a post of its own beside the
update about the same session:
- when it fires before the session's account (the update's news) is written;
- when the update's own check-in has already finished before the wake-up starts.

Fixing that means linking a wake-up's triggers to the sessions and accounts the update
tells (`Trigger` carries neither), and deciding when a turn-end wake-up should wait for the
account. That is a design change of its own.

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
- **Looks behind a busy mind:** one look's check-in waits for the mind, a second look queues
  nothing more, and once the mind is free there is one post.
- `at_suggest_the_check_in_is_the_one_post` is unchanged.
- `a_hub_without_desk_serves_no_line_routes` asserts that no crew starts.

No TODOs or partial paths. Comments only where a reader needs the why.
