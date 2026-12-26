# A linked hub takes talks (DW-1252)

An agent on this computer's hub can't talk to one on a linked hub: the key Desk makes for itself there offers no agent chat, so every talk ends in "that agent isn't there for the person, or the hub doesn't offer agent.chat".

## Design brief (verbatim)

> Please design a full solution correctly and ensure you don't miss anything or cause any bugs and you handle any edge cases.
> Please design a robust, elegant, production quality engineering solution that employs idiomatic code using a functional programming style and follows the existing codebase tech patterns.
> Please make sure to design the most elegant and best solution possible from both a code and an architectural perspective
> Please ensure you specify that there should be no todos or partial implementations and make sure to design appropriate tests.
> Please ensure the design specifies to not write any comments that are not absolutely needed and to not create excess code duplication.

## Cause

- A talk calls `agent.chat` on the linked hub (`agent_talks/peers.rs`) with the token a paired device mints for itself.
- `remote_mcp/server.rs` narrows that token to the board sync's tools (`device_surface`). `agent.*` is left out on purpose: the turn it starts runs with the person's own role, an administrator's included.

Adding `agent.chat` to the device's tools would undo that limit, so it stays out.

## What the person is told, and so what must hold

1. They allow each conversation first (as today, on their own hub).
2. The talk has a member's powers, not an administrator's.
3. Anything there that needs an OK is refused.
4. It can't start work that carries on afterwards.

On for every hub once it is updated; a hub's admin switches it off with `[remote_mcp] talks = false`.

## Two gaps in the first design, and how they are closed

- **A. The administrator checks inside a turn.** Holding the token to a member holds only the call that starts the turn. Inside it, the hub looks up the person again, by identity, in several places: the capability matrix, the inline administrator checks, and whether they hold the hub. An administrator's talk would have had their own powers.
- **B. An agent that never asks.** "Refuse what needs an OK" does nothing for an agent set to act fully, to act on its own, or never to ask on its computer: nothing there asks, so everything would run.

The same holds for an answer the person saved earlier ("Always allow", a standing grant on the agent's computer, what it does there on its own): it lets a call run where it would have asked. In a talk it is as if they had never answered.

Both are closed the same way: what a talk may do is decided by **the turn being a talk**, read from its session, and never by who the person is or how the agent is set.

## How a talk is known

`agent_runtime::talk` reads the session key in scope. A talk's is `talk:<identity>:<id>`, with an id of its own.

| In scope | The turn is | What it may do |
| --- | --- | --- |
| any other key, or none | not a talk | as today |
| `talk:<identity>:<id>`, and that identity is the turn's person | a talk | held, as below |
| `talk:` with anyone else, nobody, or no id | unidentified | nothing: every tool is refused |

The key is the session's channel. It follows the turn into the tasks it spawns, into the gated MCP a Claude Code or Codex round calls through, and into a turn resumed after a restart. The person's other turns and Desk's own routes have other keys, or none, so they keep every power while a talk runs.

## What is held, and where

| Limit | Where | In a talk |
| --- | --- | --- |
| A member's powers | `CapabilityMatrix::decision` | the stricter of the person's role and a member |
| | the policy engine's answer (`dispatch::evaluated`) | the same, for rules about a role |
| | `authz::is_admin`, `make_admin_policy`, `identity.lifecycle` | no |
| | `holds_the_hub`, `holder_read` | no |
| | `identity.whoami` | says member, and what would ask as denied |
| Nothing is asked | the tool gate (`dispatch::gate_with`) | what would ask is refused: no card, no routed approval |
| | a WASM skill's own calls | the same, and nothing in Needs you |
| | acting fully, acting on its own, never asking | off, so what they skip is refused too |
| | a saved "Always allow" (`evaluate_without_saved_allows`) | left out; a saved ask or deny still holds, and rules that can't be read refuse |
| | grants and levels on the agent's computer (`HubComputerGate::facts`) | match nothing, so what they cover is refused |
| | a trust for the day | answers only a call that asks, and a talk's never does |
| Nothing carries on | the gate, and the turn's tool list | tools that start other work are left off, and refused if called |
| | `JobRunner` (`refusal`), `run_isolated` | every job and nested run is refused |
| | `carry_on::request` | a talk's turn takes no further passes by itself |

The tool gate is one function, called for the hub's own agents, for Claude Code and for Codex, so the refusal is the same for all three.

The tools left off are `talk::DELEGATING` (shared with boss conversations) and `talk::NEVER`: other agents, approvals, secrets and sign-ins, the person's Desk and devices, and what keeps running (environments, index passes, mail rules, refreshing feeds).

### Every caller of the holder check

"No" is the stricter answer at each. None was found where it isn't.

| Caller | In a turn? | "No" means |
| --- | --- | --- |
| `desk_board_sync`, `desk_browser` and `desk_chrome` routes, `desk_connections` (both route checks), `desk_driver` (both), `desk_floor`, `desk_knows/sync`, `desk_uplink`, `desk_surface/link`, `desk_phones` | no: no session is in scope, so a talk never changes them | turned away |
| `desk_browser` attended check | yes | the agent asks, and a talk's ask is refused |
| `desk_browser` holder judge (`the_holders_turn`, `on_its_own_turn`) | yes | the person's Chrome is refused |
| `desk_connections/setup` (both) | yes | the setup is refused |
| `desk_crew/updates` roundup | background | less is reported |

A test reads the source and fails when a person's role is read anywhere new.

## The tools

On the endpoint of the agent they reach (`/mcp/agents/{id}`), acting only on that agent:

| Tool | Takes | Gives |
| --- | --- | --- |
| `talk.send` | `message`, `session` (`new`, or a talk's), `wait_seconds` | the reply, or a `turn_id` |
| `talk.poll` | `turn_id` | where the turn stands |
| `talk.history` | `session_id` | that talk's messages |

- They are offered to any of the person's keys when talks are on, `tools_allow` admits `agent.chat`, and the person's own `agent.chat` to that agent would run now unasked. A hub that denies it or asks first isn't got round.
- Each talk is a session on a channel of its own. A person has one open session on a channel, so on a shared one a second talk would close the first and be given what it says next. `talk.*` can't read or continue an `agent.chat` session, nor the other way round.
- A command (`cmd:`) in a message isn't run.
- `GET /mcp/agents` says `talks: true` of each agent that takes them.
- More than one replica: a turn is polled wherever it runs, by an ask of its own (`poll_talk`). A replica from before this change asks only for `agent.chat` turns, and is told a talk's is unknown.

## The sending side

`HubPeers` calls `talk.*`, and never `agent.chat`, even where the key allows it: that turn would have all the person's powers. So the receiving and sending changes ship together. A hub not yet updated gives the same refusal as today, in clearer words, until it is.

Next: the sending hub says before asking the person whether an agent takes talks, and why not; then Desk shows that reason.
