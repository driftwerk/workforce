# The person's words for a plan, and what waits on them (DW-984, DW-985)

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Rules for the implementation

- No TODOs and no partial implementations: both fixes ship whole, with their tests.
- No comments but the ones a reader truly needs; doc comments follow the codebase's plain-words style.
- No duplicated logic: one resolver names plans for every ask (end, remove, pause, resume), and one reader finds the person's words for every check.
- Functional style as the code around it: pure functions in `workforce_desk::goal` and `workforce_desk::plan`, effects in the hub.
- No migration, and no in-memory state: everything is a plan revision. A plan is written whole from one read, so every plan write holds a Postgres advisory lock in a transaction on a pooled connection (`DeskStore::hold_plan_writes`, taken by `Desk::plan_write` with the in-process lock; ended and the connection given back when the write is done, closed instead if it can't be ended), and a stale revision check holds across two or more hubs: no hub writes a plan over another's read.

## DW-985: adding 17 tickets applied as a "minor" change

### Cause

`plan::plan_change` classes a change as minor or scope. With `Covered` set, an added or dropped ticket was minor unless it was the goal's own ticket. `Desk::change_plan` passes `Covered` whenever `Plan::covered()` holds, which means the person agreed the goal (`agreed`) and it has a result. The plan in the report had an agreed goal, so the 17 added tickets were classed minor and applied at once. That contradicts `crew.plan_update`'s description, which says adding or dropping a ticket waits. An unbound boss is a different path: its change is still classed scope and applies as the person's would. The ticket's "minor" rules that path out.

**The 17 tickets should have been held.** An agreed goal says what done is. It never agreed to the work growing from five tickets to twenty-two.

### How a change is classed (the rule, stated plainly)

`plan_change(applied, next, started, goal_ticket)` compares the revision the runner follows (`applied`) with the new one (`next`).

**Minor, applying at once.** Inside what was approved:
- order, needs and titles;
- what a ticket says (its brief), all but the goal's own ticket's;
- a not-started ticket moved to an engine, folder, machine, model or repo the approved revision already uses;
- a lower limit;
- a budget set or lowered;
- where a result reads from (`same_but_address`).

**Scope, waiting for the person on the plan's card:**
- the goal or its result;
- **a ticket added or dropped, always**;
- what the goal's own ticket says;
- an engine, folder, machine or repo the approved revision doesn't use;
- a higher limit, or the limit taken off;
- a budget raised or taken off.

**Briefs, and the goal's own ticket.** Rewording a ticket's brief is wording within the approved work, so it applies at once: Desk never holds work up on it. The goal's own ticket stands for the goal, so its brief stays the person's, as the goal does. That replaces `Covered`: an agreed goal no longer changes how a change is classed, and `plan_change` takes the plan's `goal_ticket`:

```rust
let goal_said = goal_ticket.is_some_and(|g| {
    matches!((applied.ticket(g), next.ticket(g)), (Some(was), Some(t)) if was.body.trim() != t.body.trim())
});
let work = !next.added(applied).is_empty() || !next.dropped(applied).is_empty() || goal_said;
```

Dropping the goal's own ticket is a drop, so it is scope.

Who applies a scope change at once is unchanged. The person always does. An unbound boss's change applies as the person's would, because the person set it unbound. Every other boss's scope change waits, and so does every change at Suggest.

### The person's own words agreeing a ticket change

`crew.plan_update` gets one new field, `agreed_change: {person_said}`, built with `goal::said_schema`. It covers ticket changes only: `tickets` or `tickets_edit`, and only on a running plan (one with an approved revision).

1. **With a ticket change, and nothing waiting.**
   - The hub finds the words first, before anything is written.
   - `change_plan` writes the revision. If it is scope and waits, the hub approves exactly that revision (the number `change_plan` returned) on the words, through `Desk::approve_said`.
   - If another hub wrote a newer revision in between, the approval is refused as stale. The change then waits on the card, and the boss is told so in the tool's answer (`applied: false`, with why), not as an error.
2. **Alone (no other change), while a change waits.** The hub approves the waiting revision on the words. This covers the common case: the boss proposed, told the person, and the person said yes in the DM. Two rules keep it to what they agreed:
   - **Their words must be newer than the newest waiting revision** (`Revision::at`). Words from the morning never approve a proposal made in the afternoon.
   - **The waiting change may touch tickets only.** The approved and newest snapshots must be equal once their tickets are made equal (`only_tickets_wait`, built on the same `only_waits` helper as `only_goal_waits`). Otherwise, for example when a budget raise or a goal change waits with it, the person approves it on the card. A goal change is answered with `person_said`.
3. **Refused, with nothing written:**
   - with `goal`, `result`, `person_said`, `agreed`, `met`, `budget`, `parallel`, `board`, `new_board`, `group` or `start_now`;
   - on a draft (its changes apply at once, and `start_now` starts it);
   - at Suggest unless unbound;
   - with a ticket change while another change already waits (the person's yes would sweep in what it never saw);
   - alone with nothing waiting.

**How the words are found.** They go through the same reader as `agreed` (`CrewHub::agreed_at`), generalised into one private `words_at` that takes what the words must say:
- in the person's DM or its threads, within the last day;
- a short message ("yes go ahead") counts only if it came after the boss's newest DM message;
- the whole of a message counts, or at least 2 words and 6 characters of one.

Each message is read by the new `goal::agrees_to_change`:
- it counts only when it holds a yes word, a change's own verb (add, include, drop, remove, delete, cut, replace, swap, skip, change, and their -s, -ing and -ed forms) or phrase (pull in, bring in, throw in, take out, take off, get rid);
- read then like an ask, it says no when it has a refusing word other than those verbs, or "without"; it is unclear when it asks back or puts the change off;
- a request of the boss ("can you pull in the rest?", "could you pause the vellev plan?") is not asking back, for every ask read so.

"Take a look at the CI logs and put a note in the channel" agrees to nothing.

So "Yes, add those tickets", "yes add them" and "add the rest of the Vellev tickets" agree, while "Add them, but not the docs one", "don't add them" and "add them later" don't. `goal::change_agreed_by(messages, quote, since)` is `found(…, Said::Agreeing, &agrees_to_change)`. Words the person never wrote are never found.

**On the desk side**, `approve` takes the words as a `Words` value in place of today's `Option<(&str, DateTime)>`:

```rust
enum Words<'a> {
    Goal(&'a str, DateTime<Utc>),
    Change,
}
```

- `approve_agreed` passes `Words::Goal`, unchanged.
- The new `approve_said` passes `Words::Change`. It never records the words as the goal's agreement, so a "yes, add them" can't make a plan covered.
- The approval note carries the words (`By`'s reason: "The person said: “…”").

**What the boss is told.**
- `GoalEdit::asking` used to apply only to covered plans. It now applies to any running plan with a change waiting.
- It names the right field: `agreed_change`, alone, for a ticket change; `person_said` with the goal for a goal or result change.
- `UPDATE_DESCRIPTION` and `plan_change`'s doc state the rule above in the same words.

### A settled plan with work waiting on the person

When every ticket of a plan is settled and its goal isn't read met, its boss gets one turn to add the work the goal needs (`Closing::AfterTurn`). Then the plan finishes if nothing came of the turn. Before this fix, work added in that turn applied at once on an agreed goal. Now it waits on the person, so the plan would finish under them and drop the work.

`plan::closing` therefore returns `None` for such a plan while a change of it waits on the person (`Plan::awaiting`):
- **If they approve**, the new tickets run.
- **If they reject it**, the plan is back to settled and unmet, and closes after its boss's turn as before.

A plan without a goal still closes at once, as today.

Test: `plans_end_tests::a_plan_closes_once_its_work_is_done_and_after_its_bosss_turn_while_its_goal_isnt_met` gains two cases. A settled plan with an open goal and a waiting revision doesn't close. One without a goal does.

## DW-984: "End the Vellev plan" refused

### Cause

`goal::EndingOf::named` names a plan only in two ways:
- by its whole goal (at least 3 words, or a shorter one with the word "plan");
- by the bare word "plan", while it is the boss's one open plan.

The goal began "Finish vellev: …", and the boss had other plans. So "End the Vellev plan" named nothing, whether quoted as the whole sentence or as that clause alone. A finished plan whose goal is said whole could also count as "another plan" and refuse it. There was no pause or resume on `crew.plan_update` at all.

### Short names

Short names are tried only when the text says no plan's goal whole. If any plan's whole goal is said, today's rules decide, unchanged.

**A plan's vocabulary.** It is the content words of:
- its goal;
- its board's name and prefix.

Determiners and fillers are left out (a, an, the, this, that, my, our, your, its, whole, entire, current, of, for, to, and, on, in, plan, plans). Words are compared case-folded through `compared_words`, with a trailing `'s` taken off, so "Vellev's plan" reads as "vellev".

**A short name** sits next to a word "plan" outside any goal span:
- **before it:** the run of vocabulary words directly before it ("the vellev memory plan");
- **after it:** after "plan for / on / about / called / named", with a determiner skipped, the run directly after ("the plan for vellev").

Each plan's **score** is its longest run at any word "plan".

**Which plan it names.** Every plan is scored: this one, and each of the boss's others, finished ones too.
- This plan is named when its score is above 0, above every open other's, and at least every finished other's.
- The text names another plan when an open other scores at least as much (and above 0), or a finished other scores more.

A tie with an open plan is ambiguous, and the ask is refused with a message to name it more fully. A tie with a finished plan goes to the open one, because a finished plan can't be paused or ended. Then "end the vellev plan" can't end the wrong one, while "end the Mantis plan" with only a finished Mantis plan names Mantis. That refuses it: today's bare-"plan" rule would have taken it as the one open plan.

**An ending word inside the plan's name never governs it.** Take "Finish vellev plan" for the goal "Finish vellev: …". The run is "finish vellev", so "finish" is part of the name and asks nothing. The same holds inside a whole-goal span ("Finish vellev memory store plan is fine").

`EndingOf` becomes `PlanOf`:

```rust
pub struct Named<'a> { pub goal: &'a str, pub board: &'a [&'a str], pub open: bool }
pub struct PlanOf<'a> { pub plan: Named<'a>, pub others: &'a [Named<'a>] }
```

`alone` is derived from `others`. Its one `names_other` and its `named` both use the same `read`, so `asks_to` and `asked_by` can never disagree.

### End, remove, pause and resume: one ask

`goal::PlanAsk { End, Pause, Resume }` carries each ask's verbs:
- **End:** today's `ENDING` (remove uses End's verbs, as now);
- **Pause:** pause, pausing, suspend, halt, freeze, freezing;
- **Resume:** resume, resuming, continue, unpause, unfreeze, carry ("carry on with the vellev plan").

"stop" stays an end word. "hold" and "restart" are left out: "hold" refuses, and "restart" is unclear.

The functions take the ask:
- `asks_to_end(text, of)` becomes `asks_to(text, ask, of)`.
- `asked_by(messages, quote, since, of)` gets `ask`.
- `asks_now(text, verbs)` leaves the ask's own verbs out of its refusal check, as it does for `ENDING` today.

The floors stay the same: `Said::Asking`, at least 4 words and 15 characters of one message, said now.

**In the hub:**
- `crew.plan_update` gets `pause` and `resume` (`goal::said_schema`). `ENDING_ALONE` takes both. Exactly one of end, remove, pause or resume is allowed in a call of its own.
- `plan_ending` becomes `plan_asked`. It builds `PlanOf` from the boss's plans and their boards (each board read once), then checks the words with `asked_at(service, ask, of, quote)`. An unbound boss may act without words, as for end.
- **Pause** calls `pause_plan(id, Paused::Person, by)`. **Resume** calls `resume_plan(id, &[Paused::Person, Paused::NoBoss], by)`. Both mirror the person's own buttons in `plan_api`, and both answer `{plan_id, done}` in a sentence.
- The refusal text in `asked_at` and the naming rule in `UPDATE_DESCRIPTION` say how a plan is named: by its goal, by a short name next to the word plan that fits it and no other open plan, or by the word plan alone while it is the one open plan.

## Tests

### `workforce_desk::plan` (`plan_tests.rs`)

`a_covered_goal_s_own_work_is_minor` is rewritten as `the_goal_tickets_words_stay_the_persons`:
- added and dropped tickets are scope;
- a brief is minor, with or without a goal ticket;
- the goal ticket's brief, the goal, the result, a higher limit and a looser budget stay scope;
- order and titles stay minor.

### `workforce_desk::goal` (`goal_tests.rs`)

The ending test's cases are kept and ported to `PlanOf` and `asks_to`. New cases:
- **Short names:**
  - "End the Vellev plan" for the goal "Finish vellev: memory store", with another open plan;
  - "end the VELLEV plan" (case);
  - "please end the plan for vellev" (after);
  - "End Vellev's plan" (possessive);
  - the clause alone and the full sentence through `asked_by`;
  - the board name naming it.
- **Ambiguity:**
  - two open vellev plans refuse "end the vellev plan";
  - "end the vellev memory plan" picks the longer fit;
  - a finished vellev plan doesn't block;
  - a short name fitting only a finished plan names that plan, not the one open plan.
- **Names and verbs:**
  - "Finish vellev plan" asks nothing (the ending word inside the name);
  - "Finish the vellev plan" ends it.
- **Pause and resume:**
  - "Pause the vellev plan" and "Resume the vellev plan" ask their own action and not the others;
  - "don't pause the vellev plan" refuses;
  - "pause the vellev plan later" is unclear.
- **`agrees_to_change`:**
  - "Yes, add those tickets" agrees;
  - "Add them, but not the docs one", "don't add them" and "add them later" don't;
  - "yes" agrees through `plainly`;
  - "Take a look at the CI logs and put a note in the channel" doesn't.

### Hub (`tests/goals.rs`, `tests/plan_finish.rs`)

`an_agreed_goal_covers_work_added_toward_it_and_never_its_own_tickets_words` becomes `adding_tickets_to_an_agreed_plan_waits_unless_the_persons_words_agree`:
- adding a ticket waits;
- `agreed_change` alone with the person's "Yes, add the lint ticket" applies it;
- adding another with `agreed_change` quoting words they never wrote is refused, with nothing written;
- adding with their words applies at once;
- a title change, a brief change and a reorder apply at once;
- `agreed_change` alongside `goal` is refused;
- `agreed_change` with a ticket change while another waits is refused;
- the goal ticket's brief is still refused.

A new `the_boss_pauses_resumes_and_ends_a_plan_named_by_a_short_name` covers:
- two running plans ("Finish vellev: memory store" and "Mantis bugs");
- "Pause the Vellev plan" pauses only that one, as the person's pause;
- "Resume the vellev plan" resumes it;
- "End the Vellev plan" ends it, both as the full sentence and as the clause;
- words they never wrote are refused.
