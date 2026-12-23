# DW-1004 — the code indexing pass survives hub restarts

## Problem

The hub-wide knowledge maintenance pass (incremental code indexing) runs on a
plain `tokio::time::sleep(maintenance_interval_secs)` started at boot
(`crates/cli/src/main.rs`, the loop after the orphan prune). Nothing records
when a pass last ran, so every restart starts the 4-hour wait again; a replica
that is not leader when its sleep ends waits another full interval. On
23 Dec both prod replicas were replaced five times in 2½ hours and no hub
container logged a pass.

## Where the time lives

Prod's code graph is on **SQLite** (`[codegraph] backend = "sqlite"` in
driftwerk/infra `configs/prod/workforce.toml`), so the graph store is not
shared by the replicas and cannot hold it. The hub's `[postgres]` pool is
shared, and the **telemetry schema** already holds small singleton/slot state
for leader work (`monitor_source_state.next_due_at`, `memory_mirror_pending`).
One additive migration, `telemetry/V039__knowledge_pass_slot.sql`:

```sql
CREATE TABLE IF NOT EXISTS knowledge_pass_slot (
    only_one          INTEGER PRIMARY KEY CHECK (only_one = 1),
    last_completed_at TIMESTAMPTZ,            -- NULL: no pass has completed
    not_before        TIMESTAMPTZ NOT NULL,   -- claim lease, or failure backoff
    claimed_by        TEXT,                   -- the claim's token while running
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

Without `[postgres]` the hub is single-instance by construction; the same
slot is kept in memory and `last_completed_at` in
`{data_dir}/knowledge/pass_slot.json`, so a local hub's restarts don't put
indexing off either.

## The slot (one row, four statements)

All take `now` from the caller (deterministic tests; replicas are NTP-synced
and the margins are minutes).

- **claim(token, now, interval, lease)** — one upsert:
  `INSERT … ON CONFLICT DO UPDATE SET claimed_by = token, not_before = now + lease
   WHERE not_before <= now AND (last_completed_at IS NULL OR last_completed_at <= now - interval)
   RETURNING`. Row present → claimed; none → not due or someone is running.
  No row (first boot after deploy) → claimed: one pass soon after this ships.
- **renew(token, now, lease)** — `not_before = now + lease WHERE claimed_by = token`,
  every `lease / 5` while the pass runs.
- **completed(token, now)** — `last_completed_at = now`; clears `claimed_by`
  and sets `not_before = now` only if the claim is still ours.
- **released(token, retry_at)** — `claimed_by = NULL, not_before = retry_at WHERE claimed_by = token`.

## The schedule

`knowledge::pass_schedule::PassSchedule { slot, interval, lease, retry_after }`
with one step, `tick(is_leader, now, pass) -> Tick`:

1. not leader → `Tick::NotLeader`;
2. claim fails → `Tick::NotDue` (not due, backing off, or another replica's
   pass holds the lease);
3. run `pass` (the runner's blocking `run_pass(Incremental)`), renewing the
   lease alongside it;
4. `Completed(report)` → `completed` → `Tick::Completed(report)`;
   `Err` → `released(now + retry_after)` → `Tick::Failed` (not counted, retried
   after 30 min, capped at the interval);
   `AlreadyInFlight` (a `knowledge.refresh_index` pass on this process) →
   `released(now + CHECK_EVERY)` → `Tick::Busy`.

The loop in `main.rs` keeps its shape: `select!{ drain, sleep(CHECK_EVERY=60s) }`,
then `tick` with the leader flag, logging and calling
`know_how::stale::after_code_maintenance` on `Completed` as today. So the
leader checks a minute after boot and within a minute of taking leadership.
The Postgres slot is opened inside the task (its migrations run there); if it
can't be opened the tick is skipped with a warning and retried next minute —
never a fallback to per-process timing in a cluster.

### Failure, interruption, leadership

- Failed pass (`run_pass` `Err`): not completed; next try after
  `retry_after` — no tight loop. Per-target failures stay inside a
  `Completed` report, as today.
- Interrupted pass (process killed, container replaced): nobody renews, the
  lease (10 min) runs out, the next leader's check claims it. Not completed.
- Lost leadership mid-pass: the pass finishes (as today) and keeps renewing,
  so the new leader cannot start a second one meanwhile; its completion is
  recorded for the fleet.
- Restart with no pass due: the claim's `WHERE` refuses; nothing runs.

## Tests (two replicas = two `PassSchedule`s on one slot; Postgres in CI, plus
the file slot)

1. A restart doesn't put off a due pass: A completes at t0; a fresh B at
   t0 + interval + 1 min runs one (and at t0 + interval − 1 min doesn't).
2. A restart shortly after a pass doesn't start another: fresh B at t0 + 5 min → `NotDue`.
3. A change of leader doesn't skip one: A completes at t0 then loses
   leadership; at t0 + interval + 1 min A → `NotLeader`, B → `Completed`.
4. One at a time: while A's pass runs, B's tick → `NotDue`.
5. A failed pass doesn't count and doesn't retry at once: `NotDue` at
   t0 + 1 min, runs at t0 + retry_after + 1 s.
6. An interrupted claim (never finished) blocks until the lease runs out,
   then is claimed.

## Out of scope

Re-indexing on GitHub pushes (DW-774); persisting pass history for
`knowledge.status`; manual `knowledge.refresh_index` passes don't move the
slot.
