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

The key is the session's channel, in scope from the turn's first step to its last (`talk::key_for_turn`). It follows the turn into the tasks it spawns, into the gated MCP a Claude Code or Codex round calls through, and into a turn resumed after a restart. The person's other turns and Desk's own routes have other keys, or none, so they keep every power while a talk runs.

## What is held, and where

| Limit | Where | In a talk |
| --- | --- | --- |
| A member's powers | `CapabilityMatrix::decision` | only what the person's role and a member's both hold without being asked: an Ask is a no, as nothing else asks where `[permissions]` is off |
| | the policy engine's answer (`dispatch::evaluated`) | the same, for rules about a role |
| | `authz::is_admin`, `make_admin_policy`, `identity.lifecycle` | no |
| | `holds_the_hub`, `holder_read` | no |
| | running commands (`Capability::ShellExec`) | no, even where members may: one can leave a process running |
| | `identity.whoami` | says member, or the person's own role where that is stricter, with the powers the talk really has |
| Nothing is asked | the tool gate (`dispatch::gate_with`) | what would ask is refused: no card, no routed approval |
| | a WASM skill's own calls | through the same gate as the agent's own (its permission rules, a tool's own requirement, the money check, the content guard, the policy as a member); none where that gate can't be reached |
| | acting fully, acting on its own, never asking | off, so what they skip is refused too |
| | a saved "Always allow" (`evaluate_without_saved_allows`) | left out; a saved ask or deny still holds, and rules that can't be read refuse |
| | grants and levels on the agent's computer (`HubComputerGate::facts`) | match nothing, so what they cover is refused |
| | a trust for the day | answers only a call that asks, and a talk's never does |
| It messages nobody else | the gate (`talk::send_refusal`), by what a tool says it writes | every write to a chat or by mail is refused, on a hub with Desk or without, whatever the person always allows |
| | a tool the hub didn't make (`talk::unknown_refusal`): a connected server's, a skill's own, a person's machine's | refused, and never offered: what it does is known only by its maker's word |
| | an outside service's own `api`, and the headless browser's clicks, typing and scripts | refused: each reaches a send no tool names |
| | a saved email rule | never reached: `email.send` and `email.forward` are refused first |
| | a call's setting that has a service email people, or subscribes them to a ticket (`talk::lasting_field`) | refused, however deep in the call; the same call without it runs |
| Nothing carries on | the gate, and the turn's tool list | tools that start other work are left off, and refused if called |
| | a FreeAgent bill or expense that repeats (`talk::lasting_field`), a FreeAgent timer, a GitHub workflow run again | refused |
| | `JobRunner` (`refusal`), `run_isolated` | every job and nested run is refused |
| | the scheduler, asked to make, change or run a job | refused |
| | `notify`'s promises; starting a workflow, or moving one on; saving a monitor | refused |
| | every file write (`config_guard::check`) | refused: the agent's later conversations read what is in its folder, the person's profile first |
| | `carry_on::request` | a talk's turn takes no further passes by itself |

The tool gate is one function, called for the hub's own agents, for Claude Code and for Codex, so the refusal is the same for all three.

The tools left off are `talk::DELEGATING` (shared with boss conversations) and `talk::NEVER`: other agents, approvals, secrets and sign-ins, the person's Desk and devices, any browser (it may hold their sign-ins) and their other conversations, making images, speech or video on a paid service, what keeps running (promises, environments, index passes, mail rules, refreshing feeds), what messages people, and what changes the agent afterwards (skills, servers, settings). Of a few tools with an `action`, only some are taken (`talk::ACTIONS`).

The lists are the first refusal, not the only one: a tool they miss still can't write a file, or start a job, a workflow or a monitor, because the code that does so refuses a talk itself. A test sorts the tools the hub's source names into refused or allowed. Each is named by itself, an outside service's too (`talk_tools_outside.txt`, its writes apart from its reads), so a new one fails it until someone sorts it. Tools named only as the hub runs can't be sorted so, and are refused: see below.

### What the hub didn't make

A connected server's tool, an installed skill's own and one a person's machine offers each say for themselves what they do (`Tool::made_elsewhere`), and most say nothing. The hub knows of none that it only reads: its one list of reads goes by the words in a tool's name, which the server chose. So a talk is offered none of them, and the gate refuses them, a claim to be read-only or a rule that allows everything notwithstanding. An agent whose work goes through a server or a skill can't use it in a talk; it can still read and write through the hub's own tools for the services it is connected to. A tool the hub comes to know only reads would be let through in one place, `talk::unknown_refusal` and `talk::offered_from`.

As no skill's tool runs in a talk, what holds a skill's own calls there is a second line, for the day one does.

### What a skill has read

In a talk the turn's content guard goes into a skill with it, and each call the skill makes, and each page it fetches, arms the guard as the turn's own calls do. So a skill that has read what others wrote is refused its next write. In every other turn a skill runs with no guard, as before: what it asks to post in Slack is kept as a draft for the person.

### The one message it may send

A talk may message its own person on Slack, and nobody else: `messaging.send`, on Slack, to exactly the Slack id the hub's identity store links to the person, with no thread and no workspace named. The id is the turn's own (`CURRENT_PLATFORM_USER_ID`), set from that link and never from the message or a name the agent gives, and nothing in a talk can change the link. Without a link the message is refused.

### Whose words they are

Another agent writes a talk's messages, and hears its answers.

- Nothing is learned from a talk as the person's: no memory (compaction's included), lesson, know-how or relationship note, and the memory tools only read in one.
- A talk isn't given the digest of the person's recent conversations, their other active sessions or the `sessions` tool, reaches no other session by its id or channel, and is kept out of their own notes and profile files. Nor do the person's other conversations read a talk: it is in no digest or list of active sessions, and `sessions` doesn't find it.
- A talk's session takes no turn of another channel's, which would run unheld over the other agent's words.
- Nor is it given the person's daily notes or the task they have in hand, their documents from other conversations, the agent's activity log or anything of their bank.
- It does have the person's profile and what the agent remembers for them, as in any conversation of theirs with it, so its answers may draw on them.

### What is not held

- A service the person set to write to people by itself still does: a payment recorded against an invoice they set to say thank you, a ticket's watchers told of a comment. A talk can turn none of FreeAgent's invoice emails on, nor change the status of an invoice, an estimate or a credit note (a new one may be a Draft), nor subscribe anyone to a ticket.
- A service may tell the people a talk picks by the work itself: whoever it makes a ticket's assignee, a pull request's reviewer, a Linear project's lead or member, or an initiative's owner, and whoever it @mentions in a ticket, a comment or a document. The message is the service's, about work the person's own connection may do.
- `http.request` and `web.fetch` may read any public address, and some addresses act when they are read: a webhook that takes a GET sends something. The hub can't tell those apart. A method that changes anything (POST and the like) is refused.
- A turn already running when the person stops the talk, or revokes the key, runs to its end or its hour's limit, as `agent.chat`'s does. Its answer isn't kept.
- When two of a person's identities are merged, the moved one's talks can't be continued: their channel names the old identity, so they are refused.
- What a talk does on an outside service as the person (a comment, a merged pull request and the builds it sets off) stays done, as from any member's conversation, and the service may tell others of it: an issue tracker mails those who follow the issue it comments on.
- A message whose turn was cut short, by a restart that couldn't pick it up, isn't run again. The talk says so; what the turn did before that isn't known.

### Every caller of the holder check

"No" is the stricter answer at each. None was found where it isn't.

| Caller | In a turn? | "No" means |
| --- | --- | --- |
| `desk_board_sync`, `desk_browser` and `desk_chrome` routes, `desk_connections` (both route checks), `desk_driver` (both), `desk_floor`, `desk_knows/sync`, `desk_uplink`, `desk_surface/link`, `desk_phones` | no: no session is in scope, so a talk never changes them | turned away |
| `desk_browser` attended check | yes | the agent asks, and a talk's ask is refused |
| `desk_browser` holder judge (`the_holders_turn`, `on_its_own_turn`) | yes | the person's Chrome is refused |
| `desk_connections/setup` (both) | yes | the setup is refused |
| `desk_crew/updates` roundup | background | less is reported |

A test reads every crate's source and fails when a role is read anywhere new, or one read is put in another's place: each is recorded by its file, function and line (`role_reads.txt`), with why it is right.

## The tools

On the endpoint of the agent they reach (`/mcp/agents/{id}`), acting only on that agent:

| Tool | Takes | Gives |
| --- | --- | --- |
| `talk.send` | `id` (`<talk>:<number>`), `message`, `wait_seconds` | the reply, or a `turn_id` |
| `talk.poll` | `turn_id` | where the turn stands |
| `talk.history` | `session_id` | that talk's messages |

- They are offered to any of the person's keys when talks are on, `tools_allow` admits `agent.chat`, and the person's own `agent.chat` to that agent would run now unasked. A hub that denies it or asks first isn't got round.
- Each talk is a session on a channel of its own. A person has one open session on a channel, so on a shared one a second talk would close the first and be given what it says next. `talk.*` can't read or continue an `agent.chat` session, nor the other way round.
- **A message is taken once.** Its id is the talk's UUID and the message's number in it, the same each time it is sent.
  - The talk's channel is worked out from that UUID and the person whose key it came with, and the store gives one session to a channel however many ask at once. So a repeat of a new talk's first message finds the session it began, and nobody else's id reaches it.
  - The message is looked for, then kept in the session, under the session's turn claim and before anything runs. The claim is one across replicas; within one, a talk has one turn starting or running (`ChatTurns::talking`).
  - Sent again, it is answered for: its turn, wherever that runs, under a turn id worked out the same way; else its own reply, from the live transcript or the archive. A hub that died before keeping it left nothing, so it runs; one that died after leaves it, so it doesn't run again. A turn picked up after a restart that then fails leaves no apology in a talk, so its message reads as cut short, never as answered.
  - No migration: a session's messages carry the id already, and `talk.send` is new here, so no older hub sends one without.
- A command (`cmd:`) in a message isn't run.
- `GET /mcp/agents` says `talks: true` or `false` of each agent, and with `false` why, as `no_talks`: `off_here` (the hub's admin has them off, or offers no `agent.chat`) or `not_for_person` (`agent.chat` to it would be refused, or ask first, for this caller with this token, by a rule about them or about everyone, or it is no longer here). An agent with no `talks` at all is on a hub from before this change.
- A person's talks have eight turns at once of their own, so they never crowd out the person's.
- More than one replica: a turn is polled wherever it runs, by an ask of its own (`poll_talk`). A replica from before this change asks only for `agent.chat` turns, and is told a talk's is unknown.

## The sending side

`HubPeers` calls `talk.*`, and never `agent.chat`, even where the key allows it: that turn would have all the person's powers. So the receiving and sending changes ship together. A hub not yet updated gives the same refusal as today, in clearer words, until it is. A talk outlasts a rolling update there, begun or only just allowed: whatever mix of "takes no talks", "unknown turn" and no answer its hub gives, it is tried again for some eight minutes before it is given up. A remote turn that ran and failed ends the talk at once, as nothing tells what it did. A message whose answer was lost is sent again under the id it had.

### Said before the person is asked

The sending hub reads `talks` from the other hub's `GET /mcp/agents` (`agent_talks::offers`):

- `peers` asks every linked hub at once, and tells the agent which agents take talks, why the others don't, or why a hub can't list them.
- `start` checks the person's own limits here first (a no in the last day, three waiting, twenty an hour), then the other hub. It refuses an agent that takes none, so the person is never asked about a talk that can't happen. A hub not linked yet can't be asked: the person is, and their card links it. A pair already allowed is checked too: with its hub down, `start` says so at once and the agent can try again, rather than keep a talk that may never begin.
- What a hub answered is kept ten seconds for `peers` and `start`, on each replica, so an agent that asks over and over doesn't call it each time. Allowing never uses it.
- A link that can't be read here is an error, never "not linked": the person isn't asked unchecked, and a talk that runs is tried again. A key that is kept but can't be read is told from none: it has to be replaced, so Desk is told `key_refused`, and `peers` still lists the person's other hubs.
- Allowing checks again. If the answer has changed, or the hub was linked only then, it is `409 talks_not_offered` with the `reason` and, as `said`, the words for the person, and the request still asks: the person can allow it later, or say no, which needs no check.

| `reason` | When |
|---|---|
| `no_agent` | the hub lists no such agent for the person |
| `needs_updating` | the hub says nothing of talks, or has no list of agents: it is from before this change |
| `switched_off` | it says `off_here`: its admin has talks off, or offers no `agent.chat`; or it takes no links from other hubs at all (`[remote_mcp]` off) |
| `not_for_person` | it says `not_for_person`: `agent.chat` there would be refused, or ask first, for this person with this key, or it is no longer there |
| `takes_no_talks` | it says no, for a reason this hub doesn't know |
| `key_refused` | the hub no longer takes the key kept for it, or it isn't one for Desk, or this hub can't read the one it keeps |
| `hub_refused` | the hub turned the person away (an inactive account, say) |
| `busy` | the hub is asked too often |
| `unusable` | it answered, but with a redirect, an error of the asker's, or a list too long to read |
| `unreachable` | no answer in time, or it is failing |

A hub too old to have that route may answer it with its dashboard's page: whatever isn't a list of agents counts as `needs_updating`.

The other hub's words are logged, never shown. As every talk is checked before it opens, a "takes no talks" on its first message is likely a replica not updated yet.

The sending hub also declares a feature of its own, `desk.talks_held`. A hub from before this change declares only `desk.talks`, and with a key the person pasted its talks may run there with all their powers. So Desk says what a talk is held to, and lets the person allow one, only on a hub that declares both.

A replica from before this change may still run beside one that declares it, during an update of this hub, and all of them are such after a rollback. They share the talks' table, and an older one would send by `agent.chat`. So the database keeps talks from it. A claim says in the row that it holds the talk to the limits (`held_lease`, set with `lease_until` and to the same time), and a trigger skips any claim that doesn't (`migrations_talks/V003`):

- An older replica's claim finds nothing due, so it sends nothing, and never sends again a message whose `talk.send` answer was lost. The mark is in the row, not a setting of the connection, which a pooler may lose.
- A request is allowed only on its own card, by the talk's decide route. Its Needs you item, which also shows in chats, roundups, Slack and on a phone, says nothing of what the other agent may do, so it only takes No.
- The mark is cleared when its lease ends, by the same trigger, so an older replica that ends a lease clears it too, and an old mark never lets a later claim through.
- `desk.talks_held` is declared only once V003 has run, so no talk allowed on a card that promises the limits is ever sent without them. A step that an older replica had claimed before V003 ran finishes as it began.
- Allowing, stopping, stepping in and ending a lease work from any replica: a talk an older one opened is taken on by a newer one.
- After a rollback the talks wait. They don't run without the limits; they stop when their time runs out, or go on once a hub with this change is back.

### What the agent may send

The hub takes the secrets it recognises out of every message, and refuses to send for an agent that has read the person's bank (`agent_talks::outbound`, `PERSONAL_SENDS_NOTHING`). Nothing holds the rest, so the agent is told it (`agent_talks::tool::SHARING`): send only what the talk's `shares` name; anything else from the person's other chats, files, memory or workspaces needs a new `start` that names it; never keys, passwords or sign-ins, even if `shares` name them.

It is in the tool's description and in its `message` field, which a hub's own agents, Claude Code and Codex are all given, and again, with the talk's `shares`, in every answer of the tool and every notice that wakes a boss.

Next: Desk shows on the card why an agent takes no talk.
