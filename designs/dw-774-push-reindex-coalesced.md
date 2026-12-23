# DW-774 — GitHub pushes re-index only when signed, one pass per burst

## Already in place (DW-781, #548)

A delivery is verified before any work. A GitHub `push` re-indexes only when
its `X-Hub-Signature-256` verifies under a secret the operator holds; a bad or
missing signature gets `401`; with no secret held nothing is re-indexed.

## What was left

The webhook ran `run_pass` itself, on whichever replica the push reached:

- a push during a pass got `AlreadyInFlight` and was dropped, so its commit
  waited for the next scheduled pass, up to 4 hours;
- a replica that isn't leader wrote to the shared vector index, outside the
  slot that keeps passes to one across the fleet (DW-1004);
- pushes spaced out ran passes back to back, each holding a delivery permit.

## Design

The push requests a pass in DW-1004's slot and the leader's minute check runs
it. Telemetry migration V040 adds two counts to `knowledge_pass_slot`:
`requests`, one more per push, and `requests_served`.

- **request** adds one. It touches neither `not_before` nor `claimed_by`, so a
  running pass keeps its claim and a failed one its backoff.
- **claim** is also due when `requests > requests_served` and the last pass
  completed at least `REQUEST_SPACING` (5 min) ago. It returns `requests`.
- **completed** sets `requests_served` to the count its claim returned, so a
  push made during the pass stays requested. A failed, drained or killed pass
  serves none. Nor does a completed one that skipped a repo another run was
  indexing (a drained pass leaves its repo's lease fresh for up to 90 s), or in
  which a repo failed that hadn't in the last pass for the same requests: one
  more pass tries again. A repo that keeps failing is left to the scheduled passes, so it
  can't cause a pass every 5 minutes.

Counts, not times: neither clock skew between replicas nor two pushes in one
instant can lose a request. The spacing runs from the last pass, not the last
push, so steady pushes cannot put a pass off.

`SharedPassSchedule` opens the schedule once per hub, for the leader's check or
a push on any replica, whichever is first. Without Postgres the request is kept
in `pass_slot.json`; files written before this still read.

If the request can't be recorded the push logs a warning and the scheduled pass
covers it. Where no schedule is wired the service root is re-indexed as before.

## Tests

On the Postgres slot (two replicas) and the file slot: a burst on a non-leader
takes one spaced pass; a push mid-pass takes one more; a request outlives a
failed pass and waits out its backoff, a drained pass, a skipped repo and a
repo's first failure; a request neither breaks a claim nor
dies with it. File slot: a request survives a restart. Webhook: unsigned and
forged pushes request nothing, a signed one does.
