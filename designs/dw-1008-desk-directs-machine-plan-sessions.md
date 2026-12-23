# DW-1008: Desk directs the sessions of a plan on any machine

## What happened (23 Dec)

Desk, on Act fully, ran a plan whose tickets work on the devbox. Five of those sessions were stopped. Desk tried to start them again and message them. The devbox answered "suggested" each time, so Desk asked the person to type "carry on" into each one and to widen Desk's powers in settings.

## Cause

On the machine, the home's boss is decided by `served_act`. Three of its rules each turn a plan boss's restart or message into "the person's":

1. **Act fully is never unbound on a machine.** On the Mac, `gate()` runs every crew action for an unbound boss. On the machine, `served_act` always uses the bound gate, `gate_as(.., served = true)`.
   - There, `gate_charged` makes resume and restart of a session the boss runs always the person's: "starting it again loads whatever settings it changed".
   - Messages and restarts are also held by the `nudge` and `resume_restart` switches, which mean nothing at home on Act fully. The refusal says "this hub's person hasn't granted you …". That wording is where "widen what Desk may do on the devbox in settings" came from.
   - `gate_as` already has the right test, `own_full`: a `home/` boss with Act fully in force. It uses it only for hand-offs and ticket deletes.
2. **A plan grant's sessions lose their boss and never get it back.** When a plan ends, or its sessions move to another grant, the old `plan-<id>` grant goes. `served_settle` and the tick then release every charge it held, and a served release interrupts a working turn. That is how sessions get stopped.
   - Nothing charges them again when the new plan's grant names them. `create_held` charges only at launch.
   - `served_act` then says "you don't run this session; the person decides it".
   - `crew.take_on` is no way out either: `gate_as` reads any release as "the person took this session back".
3. Both releases are stored as `ReleasedBy::Boss`, so a lapse of the grant can't be told apart from the boss letting the session go.

## Design

**The person's approval of a plan hands its sessions to its boss, on any machine.** Act fully on a machine is the same as Act fully at home.

### Desk crate (the machine's engine)

- `ReleasedBy::Grant` (`"grant"`) marks a charge that its grant stopped letting its boss hold. The column is TEXT with no check, so no migration is needed. An older Desk reads it as `Boss`.
- `Desk::release_lapsed` releases a session as `Grant`.
- `charge::plan_takes(existing, asked)` is a pure function that says whether a plan's grant takes a session for its boss:
  - never a live charge, one the person took back, or one let go as done;
  - always one never charged or lapsed with a grant;
  - one its boss let go only when the boss itself asks (`asked`). That also covers sessions released before `Grant` existed, which are stored as `Boss`.
- `Desk::plan_take(id, asked)` charges `id` to the boss of the live plan grant that holds it, as `How::Handed`, by Desk, "the person approved its plan".
  - It applies only to a plan's grant (`grant::plan_of`), live, more than Watch, naming a `local:` boss.
  - It goes through `take_on`, so it never takes a session that isn't chargeable, an unsafe engine, or one launched outside Desk's closed check.
- `served_settle` releases lapsed charges with `release_lapsed`. It skips sessions still being placed, then takes every session a live plan grant holds where `plan_takes(.., false)` holds. It runs on every grant write, delete and stop.
- **A grant going never ends a turn.** A release as `Grant` only un-charges the session: its turn finishes, and the grant that holds it next takes it on. A boss letting a session go, or the person taking it back, still ends the turn its served boss set going. The hand-over check in `charge_api` releases as `Grant` too.
- **A plan proposed again hands its sessions over.** `grant::accept` lets a plan's grant take the members of another plan's grant naming the same boss, as it already takes born sessions; any other overlap is still refused. The charge stays live and moves to the new grant's group (`charge_regroup`), so nothing is released.

### Hub crate

- `take_on_all` (the tick) no longer has its own served-release loop. It calls `served_settle`, so lapse and retake are one rule.
- `served_act`:
  - Before the "you don't run this session" check, a session in the call's plan grant is taken for its boss with `plan_take(.., true)`.
  - A `crew.take_on` of a session the boss now runs says it is done.
- `gate_as`: once `own_full` holds (after `left_alone`, `denies_a_read`, `mode_hold`, `close_not_its` and the mode rule, before the hand-off rule), the gate returns `Run`, as `gate()` does for an unbound boss at home. Taking on again a session that was let go is still the person's. `never_said` is still checked in `served_act` before the gate, the scope checks (`in_grant`, the grant naming the boss) are unchanged, and approvals still go through the decision call.
- A session its grant let go (`Grant`) isn't "released" to `crew.take_on`: any grant that holds it next may take it on.
- `watch_machines` keeps what it read of a machine session (state, reply, misses) but takes its plan, ticket, boss and key from the plan that holds it now, so a session handed to a new plan is watched under it.

### Desk app (native)

- `local_bosses::plan`: a plan's grant no longer wanted whose sessions a wanted plan's grant names is deleted after the writes, not first, so the new grant takes them over on the machine. On an older engine that refuses the overlap, the new grant is written again once the old one is gone.

### Security

- A boss reaches only sessions of the grant its call is decided under.
- A plan grant exists only for a plan the person approved, and names only that plan's ticket sessions.
- One the person took back stays theirs.
- No other client's groups: a grant naming a boss on another hub is never a plan's, and `own_full` needs a `home/` boss.

### State and replicas

Every new fact lives in the machine's Desk store: charges, with `released_by`, and grants. Nothing is added to memory on any hub, so it holds on every replica.

### Desk app

- `ChargeView.releasedBy` gains `"grant"` (types only).
- `hub.ref` is pinned to the hub PR's head.

### Tests

- Desk: `plan_takes` for each charge state.
- Desk: `served_settle` takes a plan grant's lapsed members, and leaves one the person took back or one let go as done.
- Desk: a plan's grant proposed again takes its sessions over with no release; another boss's plan grant or a group's is refused; a grant deleted leaves a working session working.
- Desk app: a plan proposed again is written before the old plan's grant is deleted, on a new and an older engine.
- Desk: a release for a lapsed grant is stored as `Grant` and read back.
- Hub: a relayed home boss at Act fully resumes a stopped session it runs on a machine. While bound, the same call is still suggested.
- Hub: a session of an earlier plan, released when that plan's grant went, is taken by the new plan's grant and runs the boss's resume. A session the person took back is still left alone.
