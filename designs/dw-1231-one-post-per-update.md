# A boss's update is posted once, whichever of a wake and a look reaches it first (DW-1231)

## What goes wrong

At Watch and Suggest, a crew wake check-in is also the boss's update, sent as one post
(`watcher.rs` `wake`, via `update_for_wake`). The update look
(`look_at_update` → `update_of` → `resume` → `in_check_in`) sends an update as a check-in
of its own when no wake carries it. The two are kept apart by `CrewHub::updating`, an
in-memory set taken with `Updating::begin`.

The look keeps `updating` from its gather all the way through its own check-in. That
check-in waits for the boss's mind. A wake that begins meanwhile holds the mind, finds
`updating` taken, and `update_for_wake` returns None. The wake then posts its crew lines
without the update, and the look, once the wake frees the mind, posts the update as a
second check-in. The person gets two posts about the same news.

`desk_crew::tests::updates::at_suggest_the_check_in_is_the_one_post` fails this way in
CI, with either post first. Examples are runs 51897254761, 51942920687 and the run on
PR #892.

## Where it runs

The desk crew loop (`CrewHub::start` in `desk_driver::mount`) runs only on a hub with
`[desk] enabled`: the person's Desk hub, which also holds their sessions' terminals. A
boss hub without Desk returns before the crew starts, so one crew loop works on a given
desk store. Even so, who posts is decided in Postgres, on the pending row itself. That
makes the answer the same whether one process or several reach it, and it still holds
past the mind's `WAIT_MAX` bound, when two stretches may run at once.

## The rule

A pending update is posted exactly once. A wake in flight either carries it or leaves it
to the look, never both and never neither. The post belongs to whoever claims the pending
update in Postgres.

## Design

### 1. A claim on the pending update (desk store)

Migration `V121__boss_update_claim.sql` (additive):

```sql
ALTER TABLE boss_update_state ADD COLUMN IF NOT EXISTS pending_claim UUID;
ALTER TABLE boss_update_state ADD COLUMN IF NOT EXISTS pending_claimed_until TIMESTAMPTZ;
```

This mirrors `boss_held_cards.claimed_until` and `card_take`.

New calls in `update_store.rs`:

- `update_claim(boss, pending, claim, until) -> bool`. It sets the claim only while
  `pending_id = pending`, the update is not yet sent (`pending->>'sent' IS NULL`), and
  nobody holds a live claim (`pending_claimed_until IS NULL OR pending_claimed_until <
  now()`). It returns whether this claim took it.
- `update_unclaim(boss, pending, claim)`. It lets go of this claim alone, when what took
  it couldn't post.

`update_pend` keeps the claim when it saves the same update again, as `answered` does
when it marks the update sent. Any other update it puts in place starts unclaimed. A
claim can only ever take the current pending id, so a claim left beside a cleared row
(after `update_sent` or `update_unpend`) holds nothing, and those calls stay as they are.

A claim runs until `now + timing.turn`, the longest a check-in turn runs.
This way a process that stopped mid-turn never strands an update. A restart's `resume`
already finds an answered check-in by its marker.

### 2. The look lets go of `updating` before its check-in waits for the mind

`update_of` and `resume` return `eyre::Result<Option<Handed>>`, where `Handed { owner,
state, p }` is an update handed to a check-in of its own. `resume` returns
`Some(Handed)` where it now calls `in_check_in`. Every other branch returns `None`, after
the same work it does today.

`look_at_update` runs the gather under `updating` as today, drops the guard, and only
then runs `in_check_in(handed)`. `updating` therefore never spans a wait for the mind, so
a wake that holds the mind can wait for `updating` without deadlock.

`in_check_in` yields to the person's own turn as `check_in_on` does, then runs under the
boss's mind (`with_mind`, which is reentrant). Under the mind it takes `updating` again
(`updating_for`) and claims `p`:
- Holding `updating` again keeps its check-in and `answered` serialised with any other
  look's `resume`, exactly as before. A second look can therefore never answer, send or
  mark the same update told beside it.
- If the claim fails, a wake carried the update, or is carrying it, and the look posts
  nothing.

Otherwise it runs its check-in. On a reply it calls `answered` as today. If there is no
reply, it lets go of the claim so the next look resumes the update.

`updating` is awaited only under the mind, and no holder of `updating` waits for the
mind. The posting phase holds both, but it takes the mind first, so the wait can't
deadlock.

### 3. A wake waits for a look's gather, then claims

`update_for_wake` takes `updating` with a wait (`CrewHub::updating_for`) instead of
returning None when it is held. `Updating` notifies a `tokio::sync::Notify` on drop, and
the waiter registers with `notified()` before trying `begin`, so no release is missed. The
wait covers only a look's gather, which never needs the mind (step 2). It is bounded by
`timing.turn`; past that, the wake carries nothing, as it does today.

With `updating` held, the wake picks its update as today:
- a pending update handed and not sent;
- or, when none is pending, one gathered and pended now.

It then claims the update. If the claim fails, a look's check-in holds it, and the wake
carries nothing. The wake returns `(p, handing, guard, claim)`. After its check-in, the
wake does one of two things:
- on a reply, it calls `update_answered` as today;
- if there is no reply, it lets go of the claim.

### Why not only the mind

The mind serialises check-ins. However, `answered` and `told` run after the mind is free,
and the mind goes on without the lock past `WAIT_MAX`. The claim covers both gaps,
without extra locking.

## Edge cases

- **Look first:** the look pends `p`, drops `updating` and waits for the mind. The wake,
  which holds the mind, gets `updating`, claims `p` and carries it. The look's claim then
  fails, so there is one post.
- **Wake first:** the wake holds `updating` and the mind, gathers `p`, claims it and
  carries it. A look meanwhile finds `updating` held and skips, as today. Its next look
  finds nothing new. One post.
- **Two looks:** after the first drops `updating`, a second may resume the same handed
  `p`. Both wait for the mind; each takes `updating` again before posting, and only the
  one whose claim succeeds posts. With check-ins spent, the second sends `p` under
  `updating`, and the first's claim then fails on the sent update.
- **The claimant's turn fails:** the claim is let go, and the next look resumes `p`. It is
  never lost.
- **A restart mid-turn:** the claim goes stale after `timing.turn`. `resume` then finds an
  answered check-in by its marker, or hands `p` again.
- **Check-ins spent (`Budget` not open):** `resume` sends `p` on its own as today. No
  check-in runs, so no claim is taken.
- **Away, or held while the person types:** unchanged. Those branches return before
  anything is handed.

## Tests

- `update_store` (desk crate, Postgres):
  - a claim is taken once, and a second claim fails;
  - letting go of one claim lets another take it, and letting go of another's claim
    changes nothing;
  - a stale claim is taken over;
  - a sent update can't be claimed;
  - pending a different update clears the claim, and saving the same update again keeps
    it;
- `desk_crew::tests::updates`, at Suggest, with a writer that holds its first write until
  the test lets it go:
  - **A look caught mid-gather while a wake runs:** the look gathers and waits in the
    writer while holding `updating`. A wake then begins under the mind. Once the writer is
    let go, the person has exactly one post, one check-in carries the update's marker, and
    it is the wake's.
  - **The reverse:** the wake gathers and waits in the writer. A look meanwhile finds
    `updating` held. Once the writer is let go, the person has exactly one post, carrying
    the update, and the look adds none.
  - `at_suggest_the_check_in_is_the_one_post` passes unchanged.

No TODOs or partial paths. Comments only where a reader needs the why. The pend, claim
and unclaim paths share the store calls above rather than repeating SQL.
