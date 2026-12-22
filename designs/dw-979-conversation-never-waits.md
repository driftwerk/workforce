# The person's message never waits behind a silent turn, and no channel stays paused with no way on (DW-979)

## Brief

Design brief, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

Implementation brief, verbatim:

> Please implement all changes correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases. Please implement robust, elegant, production quality idiomatic code using a functional programming style and follows the existing codebase tech patterns. Please make sure to implement the most elegant and best solution possible from both a code and an architectural perspective Please ensure you do not introduce todos or partial implementations and make sure to implement appropriate tests that all pass and the code all compiles and there are no fmt or linting/format/build issues. Please do not add any comments that are not absolutely needed and please make sure to not create excess code duplication.

Code rules: no TODOs, no partial implementations, no comment that isn't strictly needed, no duplicated code. Idiomatic, functional-style Rust and TypeScript in the code's own patterns. Every behaviour below has a test in "Tests". No migration: nothing new is stored.

B = `crates/hub/src/boss`, A = the Desk app (`workforce-desk/src`).

## What happened (22 Dec)

- 14:35 a boss turn of the main conversation began on the Claude Code route. Its model went silent. The person typed: `person::take` recorded their `person` notice and kicked the conversation; the runner, running the turn on that replica, gave it as a follow-up (`Runner::follow_up` → `Turns::follow_up` → the CLI's stdin). Claude Code reads stdin only between steps, and a stuck model call never ends a step. Nothing else looked at the turn until `agent_turn::pulse::SILENCE` (10 min) cut the round at 14:45:23. `Ended::Failed` released the follow-up's notices to pending and paused the conversation `Failing` for 30 s. Only then did a turn answer them.
- Desk showed "thinking" all along. A boss's own turn is begun with no Desk turn context (`begin_live_turn(sid, …, None)`), so it sends no turn card, and Desk's card treats a turn with no card as never stuck (`turnStatus.ts` `quietFor` is null).
- Paused channels: the log shows the cost governor stopping the family's coordination as a runaway at 19 Dec 18:50 and 20 Dec 13:17 (`Background work stopped as a runaway work=boss:desk:…`). `Limits::weigh` paused the child whose round it was and its main `Runaway`, and asked the go-on card in main. At 20 Dec 13:25 every login was spent until 25 Dec: the next weigh paused main `Plan`. `PauseWhy::over` lets an equal-rank pause replace another, so main's `Runaway` became `Plan`. Today #737 lifted main's `Plan`, and `Limits::lift` closed every go-on card of main ("It's back."). The children kept `Runaway`:
  - `Limits::sweep` never lifts `Runaway` (`lifts` → false), whatever the governor says. The governor's stop lasted one hour (`plan_guard::RUNAWAY_HOLD`), was held in memory, and was gone after Desk's restarts.
  - The channel's Resume (`state/channels.rs::resume`) lifts `Stop` and `Failing` alone.
  - Desk offers Resume only for `stop` and `failing` (`bossState.ts` `RESUMED`), and the channel's chip says "Paused" with no reason.

  So each such channel holds a pause nothing lifts. Its card is gone, and it has no reason shown and no Resume. The same hole is open for `Limit`, `Plan` and `Budget` on a channel: the sweep lifts them, but the person has no way to ask for it sooner and is never told why.

## Decisions

### 1. A turn knows how alive it is: `Liveness` on `BossTurn`

`BossTurn` (B/closing.rs) already hears every progress event of its turn (`Hearing::tap` in `turn_loop`, `BossTurn::hear`). It gains `liveness: Mutex<Liveness>`, a new pure value type in a new B/liveness.rs. It is not `agent_turn::pulse::Pulse`: that one is one CLI round's, `Instant`-based, and only answers "stalled for 10 minutes?" for every agent's turn. `Liveness` is the boss turn's view across its rounds: what the person waits on, and what Desk is shown, on the wall clock Desk reads. It counts tools the same way (`ToolStart`/`ToolEnd`), and adds that a model call ends them.

```rust
pub(crate) struct Liveness {
    heard: DateTime<Utc>,
    said: DateTime<Utc>,
    tools: Vec<(String, DateTime<Utc>)>,
    waiting: Option<DateTime<Utc>>,
}
```

- `heard`: the last progress event of any kind. A `RateLimited { wait_secs }` puts it `wait_secs` ahead, since the turn is known to wait that long.
- `said`: the last words the person could read (`StreamDelta`, `Response`).
- `tools`: the tools in flight, each with when it started: pushed on `ToolStart`, the first of that name removed on `ToolEnd`. All are cleared on `LlmCall`, since a model call follows its tools' results. So a tool a cut round abandoned never holds the turn alive for ever.
- `waiting`: since when the person's words have waited on the turn. It is set when a follow-up carrying a `person` notice is given (`BossTurn::followed_up`) and cleared when the turn takes input (`InjectedMessage`). That event is new from the contained Claude Code stream: `StreamCapture::record` returns nothing for a replay today. From now on, for a round of the `Turn` shape, it returns `InjectedMessage { count: 1 }` for each stdin follow-up the CLI echoes back as taken (`is_replay`). The round's first replay is its opening input and is skipped, as `answered_follow_ups` counts them. With no `InjectedMessage` (Codex takes no mid-run input), the words wait until the turn ends.

The CLI retrying a model call is not silence. Claude Code writes `{"type":"system","subtype":"api_retry",…}` on each retry, and `TurnStream::progress` drops every `system` event today. It maps `api_retry` to `RateLimited { wait_secs: ⌈retry_delay_ms / 1000⌉, attempt }`, the fields read leniently (absent → 0). The turn is then heard while it backs off, and Desk shows "Rate limited" rather than "stuck".

`Pulse::hear(&mut self, event, now)` folds an event, and `Pulse::given(now)` marks words waiting. Two pure readings:

```rust
pub(crate) enum Cut { ToAnswer, Stalled }
pub(crate) fn cut(&self, now) -> Option<Cut>
pub(crate) fn doing(&self, now) -> Option<Doing>
```

- `cut`: never while a tool is in flight, since a tool answers to its own timeout and reports its own progress. Otherwise, with quiet = `now - heard`: `ToAnswer` when words wait and quiet ≥ `ANSWER_QUIET` (60 s), else `Stalled` when quiet ≥ `STALL` (3 min). 60 s is well past a cached model call's first token. The rule applies only once the turn is already silent and the person waits. 3 min is Desk's own "looks stuck" (`STALL_MS`), so the hub restarts what Desk calls stuck.
- `doing`: what the turn is doing once it has said nothing the person could read for `SHOW_QUIET` (2 min); `None` before. `Doing` is serialised `{ "kind": "tool" | "thinking" | "quiet", "tool"?: name, "since": time }`:
  - `tool`: the newest tool in flight, since it started.
  - `thinking`: heard within the last 30 s (`THINKING`), since the later of `said` and the last tool's end or `LlmCall`, tracked as `busy`.
  - `quiet`: since `heard`.

The constants live in B/liveness.rs. `Liveness` holds no clock: every method takes `now`, so it is tested with no clock.

### 2. The watchdog cuts a silent turn: hands' `attempt`

In B/hands.rs `attempt`, beside `shown.alive(…)`, one task ticks every `WATCH` (5 s) while the turn is live. It reads `turn.cut(Utc::now())`. On `Some(cut)` it records it on the turn (`BossTurn::cut_for(cut)`, set once), then cancels the live turn (`live.cancel_token().cancel()`), unless the token is already cancelled (a person's Stop wins). The task ends with the turn (`AbortOnDropHandle`, as `alive`).

`attempt` maps the ending through the cut with one pure `fn ended_by(ending, cut) -> Ended` arm: `Ending::Stopped` with a recorded cut is `Ended::Interrupted` (`ToAnswer`) or `Ended::Stalled`; with none, `Ended::Stopped` as now. The watchdog's step is a pure function too, `fn watched(turn, token, now) -> Option<Cut>`, which records and cancels only an uncancelled token. Remote hands run their turns through the same `Turns::run` → `attempt`, so they are watched too. The watchdog runs on the replica that runs the turn, the only one that hears it. It keeps nothing a lost replica would drop: the turn's notices stay in the store, given to the turn, and the sweep's `waiting` releases them as today.

The alive beat says what the turn is doing. `Shown::alive` takes `beat: impl Fn() -> Beat` (`Beat { thread, doing }`) in place of `thread`. `ChatProgress::Alive` and `BroadcastMessage` gain `doing: Option<Doing>` (skipped when `None`), and `turn_alive` frames carry it. Slack's caller passes `Beat::default`. `Doing` is defined once in `workforce_core::desk`, beside `TurnProgress`, and used by the bus, the broadcast and the boss.

### 3. The runner answers the person after a cut (B/runner.rs)

`Ended` gains `Interrupted` and `Stalled`. In `ran`, both release what the turn was given (as `Cut`), so the person's words are pending again, first in the next round.

`turn` returns whether the conversation goes on at once (`Ended::goes_on`): `Kept`, `Interrupted`, and a `Stalled` that is not backed off. So `holding` runs the next round straight away, with no wait for a kick or the sweep:

- `Interrupted`: the person is told "Stopped what I was doing to answer you." (`INTERRUPTED`), in the thread their waiting words were in (`turn.thread()`), as an answer (`deliver::answering(turn.heard_at(), now)`), event `interrupted:{turn}`. It is not a failure.
- `Stalled`: it counts as a failure (`store.failed`). The first in a row restarts at once. Past that, it backs off as any failure does (`back_off`, the tail of today's `failed`, split out so both share it). Each time the person is told "That turn went 3 minutes without a word, so I stopped it and started again." or, backing off, "…, so I stopped it. I'll try again at 14:52; Resume tries now." (`stalled_words(failures, until)`), event `stalled:{turn}`, saying `Stopped`. The tell after `SAY_FAILING_AT` failures stays as today.
- `closed` (the answering turn) treats `Interrupted` and `Stalled` as `Cut`: its words are pending again and answered next.

### 4. The person's words lift a failing pause

`conversation::person_spoke` lifts `[Stop, Failing]` (it lifts `Stop` today). Writing is asking: a conversation backing off after failures tries again as soon as the person writes, so their words never wait out a back-off. `Limits::person_wrote` keeps its handling of `Plan`, `Limit` and `Runaway`.

With 3 and 4, a failed, cut or stalled turn leaves nothing behind. `ran` releases what it was given to pending (never withdrawn, never settled), and the next round takes the person's words first (`next_batch` gives person notices first today). That round runs at once (interrupted, first stall), or when the person writes, or when its back-off lapses (`lapsed`), or within the sweep's `waiting` window on any replica if the replica died.

### 5. Every pause is re-checked on the sweep, children included

- `limit::lifts` gains `PauseWhy::Runaway => !matches!(r.admitted, Admission::Stopped { .. })`. The pause mirrors the governor's stop. Once the governor no longer stops the family's coordination (its hold lapsed, or the person let it go on, on any replica, since `keep_work_resumed` is shared), the pause lifts by itself on the next sweep, a child as well as main. While the governor still judges it a runaway (its rate, read from the shared store, is still high), it holds.
- The rest already have a lifter that runs every sweep, on every replica: `Plan`, `Limit` and `Budget` in `Limits::sweep` (every conversation of every conversing boss, children included); `Failing` by `lapsed`; `Config` by `conversation::readied` (main and children); `Channels` by `channels::switched`. `Stop` and `GlobalStop` are the person's own and lift by their word. `PauseWhy::lifted_by` makes this one exhaustive `match`, so a new pause kind can't be added without saying what lifts it:

```rust
pub enum Lifter { Person, GoOn, Recheck, Retry, Setting }
```

`Person`: Stop and GlobalStop. `GoOn`: Runaway and Limit. `Recheck`: Plan and Budget. `Retry`: Failing. `Setting`: Config and Channels.

### 6. Every pause says why, and Resume works for each the person may lift (B/resume.rs)

One `resume(bosses, limits, c) -> Result<Resumed>` serves both routes: the banner's `POST /api/desk/boss/{agent}/resume` (main and its children) and a channel's `POST …/channels/{conversation}/resume`.

```rust
pub(crate) enum Resumed { Lifted(PauseWhy), Stays(String), Running }
```

By `lifted_by` of the pause:

- `Retry` and `Person` (Stop): `store.resume(id, [why])`.
- `GoOn` (Runaway, Limit): `Limits::go_on(id)`, the go-on card's own path. It lets the family go on past the limit or after the runaway and lifts the family's pause.
- `Recheck` (Plan, Budget): `Limits::recheck(c)`, which reads it now and lifts it if `lifts` says it is over, else `Stays(still_words)`. It replaces `recheck_spent`, generalised from Plan to Budget, and `person_wrote` uses it too.
- `Setting` and GlobalStop: `Stays(words)`, which says where it is changed. Resume never lifts the person's stop of everything. The banner route still lifts a Stop or failing pause kept beneath it, as today; a channel's Resume leaves it, as today.
- No limits on this hub (a group's boss hub without a Desk): `GoOn` and `Recheck` stay, said so.

A sweep that lifts a runaway says "Back: my turns are back to their usual rate.", never "going on, as you said", which stays the go-on's words (`LiftedBy`).

Every conversation of the family that was lifted is kicked. The banner route returns `{ "resumed": [{ scope, why }], "stays": [{ scope, said }] }`. The channel route returns `{ conversation, resumed: why | null, said: text | null }`.

Why it is paused, in words, is `state::pause_words(pause, failures, at)`, factored out of `said` (the banner's words), so the banner and the channel list say a pause the same way. `PauseWhy::resumable()` is `lifted_by` ∈ {Person (Stop only), GoOn, Recheck, Retry}.

- `Standing` gains `resumable: bool`.
- `ShownChannel` gains `paused_said: Option<String>` and `resumable: bool`.

### 7. Desk (A)

- `turn_alive` keeps `doing` on the conversation (`ownDoing`, with when it was heard); a beat without it clears it. `Live` gains `doing`, set for a boss's own turn. `turnStatus` is `stuck` once a `quiet` doing has lasted `QUIET_STUCK_MS` (60 s; the hub only says `quiet` after 30 s unheard, and cuts soon after). `heartbeatOf` says, after 2 min:
  - "Running crew.sessions · 2m 14s"
  - "Thinking · 2m 14s"
  - "No word from the model · 2m 14s", with detail "It stops and starts again by itself if it stays quiet"

  The time is counted on from `since` with the clock, as `quietFor` does.
- The channel pane says the reason (the hub's `paused_said`) under the title, in the existing `channel-done small` line with a `dot-blocked`, with a Resume link beside it where Resume lifts it. The row line names every pause (runaway, limit, budget too). Resume shows when the hub says `resumable` (else the old stop/failing set, for an older hub). What Resume says back when nothing was lifted is the hub's `said`, else `STAYS_PAUSED`. `resumeChannel` returns any `why` the hub lifted.
- The banner's Resume shows on `standing.resumable` when the hub sends it. `liftsPause` remains the fallback for an older hub.
- No new styles: the existing `status-chip`, `channel-facts` and turn card classes, so the current theme tokens apply.
- `hub.ref` pinned to the hub PR head.

## Edge cases

- **The person writes while a tool runs:** no cut. The words go in at the next step, and Desk shows "Running X · 2m" once it has run for 2 min. A tool's own timeout bounds it.
- **The person writes while the turn streams words:** it is heard, so no cut, and it steers at the next step.
- **The person writes after the answer settled:** `LiveTurns::inject` winds the turn up and the follow-up is withdrawn (today's path). The next round answers.
- **A person's Stop racing the watchdog:** the watchdog cuts only an uncancelled token, so the Stop pauses as today.
- **The turn ends on its own between the verdict and the cut:** cancelling a settled token does nothing, and `drive` has ended. A cut recorded on a turn that ended `Finished` is ignored: only `Ending::Stopped` reads it.
- **Repeated stalls:** the first restarts at once, then the back-off doubles (`backoff`), and the person is told each time and at `SAY_FAILING_AT`. The person writing lifts the back-off (4).
- **Two replicas:** the claim keeps one turn fleet-wide, and the watchdog runs where it does. Kicks reach every replica, and the one running the turn gives the follow-up; a missed kick is caught by the sweep's `waiting` within `SWEEP + WAITING`. Pauses, failures and notices are all in the store. `Runaway` lifts by the governor's shared resume and shared rate. A replica that never saw the stop judges the rate itself, so it holds while the rate does.
- **A child on `Runaway` whose main was handed the person's go on:** `go_on` lifts the family, as today. A child whose main's `Runaway` was replaced lifts once the governor admits (5), and Resume on it is `go_on` (6).
- **Codex:** no mid-run input, so the words wait for the run's end unless the turn goes silent for 60 s, when it is cut to answer them.

## Tests

Rust (targeted, run on the devbox):

- B/liveness.rs unit tests, no clock:
  - silent with words waiting → `ToAnswer` at 60 s, not before;
  - silent alone → `Stalled` at 3 min;
  - a tool in flight holds both off, however long;
  - `LlmCall` clears tools;
  - `InjectedMessage` clears waiting;
  - `doing` is `None` before 2 min, then `tool`, `thinking` and `quiet` as defined.
- `claude_code`: a replayed follow-up yields `InjectedMessage`, and the opening input's replay does not; `api_retry` yields `RateLimited`, and a retry heard puts the stall off by its wait.
- B/hands: `ended_by` for every ending with and without a cut; `watched` records and cancels on a silent turn, and leaves a cancelled token (the person's Stop) and a lively turn alone.
- B/runner tests, on the memory and Postgres stores like their neighbours (scripted `Turn::Interrupted` and `Turn::Stalled`):
  - an interrupted turn says `INTERRUPTED` in the words' thread, and the next turn runs at once and is given the person's words, with nothing left pending;
  - a first stall restarts at once and says so; a second backs off `Failing` and says when;
  - after a failed turn the person writing lifts `Failing` and their words are answered; none are dropped (every notice of the cut turn settles in a later turn).
- B/limit tests: a child paused `Runaway` lifts on the sweep once the reading no longer says `Stopped`, and holds while it does. The banner says "Back" once, in main. Several stale children lifting on one sweep don't stop the family again on the next weigh.
- B/resume tests: Stop and Failing are lifted; Runaway and Limit go on for the family; Plan lifts when a route serves, else `Stays` with why; Config, Channels and GlobalStop `Stays` with their words; `lifted_by` and `resumable` cover `PauseWhy::ALL`.
- B/state tests: `Standing.resumable` and `ShownChannel.paused_said` / `resumable` are serialised.
- `gateway` frame test: `turn_alive` carries `doing`.

Desk (vitest):

- conversation: `turn_alive` with `doing` keeps it, and one without clears it.
- turnStatus: a boss's own turn with `quiet` doing is `stuck`, and heartbeat words for `tool`, `thinking` and `quiet`.
- ChannelPane: the reason is shown, and Resume shows for `resumable` and says the hub's `said` when it stays.
