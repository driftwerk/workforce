# A call to a tool that doesn't exist fails fast and names the real ones (DW-803)

## Brief

Design brief, verbatim:

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

Implementation brief, verbatim:

> Please implement all changes correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please implement robust, elegant, production quality idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to implement the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you do not introduce todos or partial implementations and make sure to implement appropriate tests that all pass and the code all compiles and there are no fmt or linting/format/build issues.
> Please do not add any comments that are not absolutely needed and please make sure to not create excess code duplication.

Code rules: no TODOs, no partial implementations, no comment that isn't strictly needed, no duplicated code. Every behaviour below has a test.

R = `crates/agent-runtime/src`.

## What happened

Between 19 Nov and 4 Dec (all the Datadog retention there is), two PW agents, `lattice` and `bernard`, both on Sonnet 5.5 on Bedrock, called about 230 tools that don't exist: `metabole_placeholder`, `metabert_placeholder`, `metabite_placeholder_skip`, `metabaseDummy`, `metabollect`, `metabrecords`, and also `repo_find_placeholder` and `read_placeholder_skip`. They arrive in the same second as real `metabase.dataset_query_native` calls: the model puts a made-up name into a batch of parallel calls. About 50 were held by the outside-content guard as `Unvetted`, and the person was asked to Allow a tool that doesn't exist.

### Where the names come from

Nothing in the code produces them. No tool, skill doc, prompt, catalogue line, deferral block or name rewriter contains `placeholder`, `Dummy` or a `metab…` stem other than `metabase`. The names change from call to call (`metabole`, `metabolic`, `metabolase`, `metabchampionship`), which a fixed string would not do. They come from the model.

The code then made them worse in two ways:

1. **Order.** The runner checks that a tool exists only for calls made through `tool_call` (`via_call && self.tools.get(..).is_none()`, in both loops in R/runner.rs and in R/chat.rs). A direct call to a name that isn't registered goes through policy, then the capability, cascade, surface and argument gates, then the content guard. Once outside content has entered the turn, the guard can't place an unknown name as a read, so it holds it as `Unvetted`, and the call becomes an approval card. Only after the person allows it does `execute_gated` find there is no such tool.
2. **No way back.** `tool_not_found_message` only suggests tools whose first `_` segment matches. `metabole_placeholder` has the namespace `metabole`, and `metabaseDummy` and `metabollect` have no `_` at all, so every name seen in production got a bare `Tool 'x' not found`. The model had nothing to correct towards and tried another variant.

## Decisions

1. **Every loop checks the name before gating.** The existing `tool_call` check becomes a check on every call, in the same place, before `ToolStart` and the gates: `!self.tools.has(&tool_name)`. This applies in both runner loops and in the chat loop. A call through `tool_call` is still recorded as `tool.call`, and a direct call is recorded under the name the model used. Both get the same message. So a name that isn't registered never reaches policy, the guard or an approval card. The gate (`gate_tool_call`) stays unchanged. Its other callers don't take a name from a model's turn: `mcp_gate` is handed the `Arc<dyn Tool>`, `program` refuses a name the registry lacks, and `monitor::invoke` calls the tool its monitor names, unattended, so an unregistered one is never put to a person and fails in `execute_gated`.

2. **One message for a missing tool.** `unknown_call_message` is folded into `turn_tool_not_found_message(name, registry, access)`, which every call in a turn uses (both runner loops, the chat loop, `seed_call` and `execute_gated`), so the paths can't drift apart. `tool_not_found_message(name, registry)` stays for callers outside a turn (the advisor loop, the hub's MCP server):
   - The opening line is `Tool 'x' not found`. In a turn limited to a whitelist (`tool_whitelist()`), the opening line instead says that `x` isn't one of the tools this run was given, and that the run's `tools` would have to name it. Callers outside a turn never say this, since their tool set isn't the run's `tools`.
   - Then comes the hint, which is the first of these that applies: the actions of an action-dispatch tool with that namespace, as today; the same-namespace tools, as today; or, new, the closest registered names.

3. **Closest names by the prefix the name kept.** The made-up names keep the start of a real one (`metab…`, `metabase…`) and invent the rest, often a long tail like `_placeholder`. An overall similarity score is swamped by that tail: Jaro-Winkler gives its prefix boost only above a Jaro of 0.7, which `metabchampionship_placeholder` doesn't reach. So candidates are the registered LLM names that share at least `CLOSEST_TOOL_PREFIX` (4) leading characters with the missing name, compared in lower case. They are ranked by:
   1. the longest shared prefix;
   2. then `strsim::jaro_winkler`, so `metabse_search` offers `metabase_search` first;
   3. then the name.

   The list is capped at `TOOL_NOT_FOUND_SUGGESTIONS`. `strsim` 0.11 is already in `Cargo.lock` through `clap`. It is added as a workspace dependency, so no third hand-written string distance is added beside `sift::suggest` and `workflow_runtime::levenshtein`. Names are compared in lower case on both sides and offered as registered. A name that shares no such prefix (`invented_tool`) still gets the bare message. Suggestions come from the caller's registry, which is the run's own tools in a whitelisted run, filtered by the same check that decides what the turn is offered (`permits`: not blocked by the turn's access snapshot, which also blocks program-only tools, and not a dormant MCP workspace member). This applies to all three hints, so they only name tools the model can call. If a suggested tool is in the catalogue but not loaded, calling it loads it, as it does today.

## Not changed

- `failed_tools::unrecovered_failures` still reports a phantom call that failed. It was something the model tried and that didn't happen, which is what the notice is for, and it reported these before the guard existed.
- The guard (`monitor::assess`) keeps judging only names it is given. With decision 1, an unregistered name never reaches it from a turn.

## Tests

- R/runner.rs, the `tool_not_found_message` unit tests:
  - `metabole_placeholder`, `metabaseDummy` and `metabollect` against a registry with `metabase.*` and unrelated tools: each message names `metabase_` tools only, longest shared prefix first, capped;
  - `invented_tool` with nothing close stays bare;
  - the existing namespace, action and cap tests still pass;
  - in a whitelisted scope, the turn's opening line names the run's tools and the access-free form does not;
  - a tool blocked by the turn's access or in a dormant MCP workspace is never offered, as a sibling, a closest name or an action tool;
  - a registered name in mixed case is matched.
- R/runner.rs, a runner test with the content guard armed: a scripted provider makes a direct call to `metabole_placeholder` after outside content. The turn gets the not-found result naming `metabase_…`, no approval is asked, the guard records no hold, and the turn goes on to its next round.
- The existing `tool_call` unknown-name tests now expect the unified message.
- The runner's approval-routing and capability-gate tests called tools they never registered (`bulk_rows`, `gated_tool`), so they relied on an unknown name reaching the gates. They now register the tools they call.
- R/chat.rs: a direct unknown call is answered with the not-found message and never asks for approval under a policy that would require it.
