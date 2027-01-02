# Workforce Gateway Protocol

WebSocket + REST protocol for client connections (Clawdy iOS, web UI, etc.).

## Connection

### WebSocket
```
ws://<host>:8091/ws?token=<auth_token>
```

### REST (fallback)
```
POST http://<host>:8091/api/chat
Authorization: Bearer <auth_token>
Content-Type: application/json

{"message": "Hello!", "channel": "clawdy"}
```

> **Production:** put the hub behind TLS and use `wss://<host>/ws` and `https://<host>/api/chat`. Plain `ws://` / `http://` only apply to local-loopback and private-network development.

## Authentication

All connections require a bearer token:
- **WebSocket**: Pass as `?token=<token>` query parameter
- **REST**: Pass as `Authorization: Bearer <token>` header

Token is configured via:
- `workforce.toml`: `[gateway] auth_token = "..."`
- Environment variable: `WORKFORCE_GATEWAY_TOKEN`
- Auto-generated on startup if neither is set

## WebSocket Message Format

### Client → Server

```json
{
  "type": "chat",
  "content": "Hello, how are you?",
  "session_id": "optional-session-id",
  "channel": "clawdy"
}
```

**Message types:**
| Type | Description |
|------|-------------|
| `chat` | Send a message for the agent to respond to |
| `cancel` | Stop the session's live turn (`session_id`) |
| `permission_response` | Answer a `permission_prompt` (`request_id`, `choice`) |
| `ping` | Keepalive ping (server responds with `pong`) |

A `chat` sent while the session's turn is still running is absorbed into it
(the server answers `injected`); once that turn's answer is out, it starts the
next turn instead. A `chat` with attachments during a live turn is refused with
an `error`; one sent once that turn's answer is out, or as it ends, waits up to
8 seconds for it to finish and starts the next turn. Set
`"answers_approvals": true` on a `chat` when the person can answer a
`permission_prompt` for it; otherwise tool calls needing approval are refused
at once.

`cancel` is fully handled before the next frame is read: the turn is stopped,
settled and released, so a `chat` sent right after it starts a fresh turn.
Nothing of the cancelled turn follows the `cancel` — no `stream_end` — so the
client finalizes it locally.

### Server → Client

```json
{
  "type": "message",
  "content": "I'm doing well! How can I help?",
  "session_id": "abc-123",
  "error": null
}
```

**Message types:**
| Type | Description |
|------|-------------|
| `connected` | Initial connection acknowledgement |
| `message` | Agent response |
| `typing` | Agent is processing (show typing indicator) |
| `stream_start` | Beginning of streamed response |
| `stream_delta` | Chunk of streamed response |
| `stream_end` | End of streamed response |
| `stream_discard` | The current model call's streamed text is void (`content`: `retry` or `interrupted`) |
| `injected` | A `chat` was absorbed into the running turn |
| `permission_prompt` | A tool call awaits the person's approval |
| `pong` | Response to ping |
| `error` | Error occurred |

A spoken turn's `stream_delta` and `message` frames may carry `speech` beside `content`: what to say for that
frame, with voice directions included (`"(excited) Found it."`), where it differs from what to show. `content`
never has directions. What a turn says is every frame's `speech`, else its `content`.

A declared Desk connection (`desk=1` on a Desk channel) gets `content` as written, the same text that is saved,
and `speech` as written too: markdown, code and all, for the client to make speakable. On Desk, speech differs from
the text only by its directions. It may get a frame with an empty `content` and some `speech`. Any other
connection gets `content` as it always has: made for speech, without directions or a lower-case word in brackets
that might be one, since it may say it. Its `speech`, where sent, is made for speech too. It's sent no frame with
an empty `content` that only had speech to carry.

## Streaming (future)

When streaming is enabled, responses arrive as chunks:

```json
{"type": "stream_start", "session_id": "abc-123"}
{"type": "stream_delta", "content": "I'm ", "session_id": "abc-123"}
{"type": "stream_delta", "content": "doing ", "session_id": "abc-123"}
{"type": "stream_delta", "content": "well!", "session_id": "abc-123"}
{"type": "stream_end", "session_id": "abc-123"}
```

Each model call opens with a `typing`. A `stream_discard` voids everything
streamed since the last `typing` — remove it; a replacement stream may follow.
`interrupted` means the provider broke off and the reply is being regenerated;
`retry` means the text was a malformed tool call. The discard itself ends the
voided text, whether or not a `stream_end` closed it first; a `stream_end`
arriving right after it closes nothing:

```json
{"type": "typing", "session_id": "abc-123"}
{"type": "stream_start", "session_id": "abc-123"}
{"type": "stream_delta", "content": "I'm do", "session_id": "abc-123"}
{"type": "stream_discard", "content": "interrupted", "session_id": "abc-123"}
{"type": "stream_start", "session_id": "abc-123"}
{"type": "stream_delta", "content": "I'm doing well!", "session_id": "abc-123"}
{"type": "stream_end", "session_id": "abc-123"}
```

## A Phone Hears an Agent (`/api/desk/dm/{agent}/listen`)

A phone paired with Desk hears its person's DM with one agent, as its turns
are written, on a WebSocket at `GET /api/desk/dm/{agent}/listen` over its own
link. Its optional query is `messages`: up to 50 `id`s the phone gave messages
of its own, comma-separated, to be told where they stand; any other value is
`400`. A hub that has it offers `desk.phone_listen` in the
`features` of the `hello` it says on that phone's `/ws/desk`; the same hub
takes `"spoken": true` in `POST /api/desk/dm/{agent}/say`. Without it, a
phone reads the conversation instead.

The socket only listens. The phone says and stops through
`/api/desk/dm/{agent}/say` and `/stop`; the one frame it may send here is
`{"type": "ping"}`, answered `{"type": "pong"}`, and any other does nothing.
Before the upgrade, a refusal is what those routes answer, and `429` is too
much open at once.

Each frame is an object with `type`, `content`, `session_id` and `speakable`
(the agent's words to the person, all but those of a session they muted and a
notice posted quietly that is of no talk, draft, channel or report), and those
of these that apply:

| Field | Meaning |
|-------|---------|
| `id` | The message the frame is of, as the conversation has it. On a turn's frames, the answer it is writing |
| `turn_ref` | The turn: for one a phone began, the `id` it gave its message |
| `answers` | The `id`s of the person's messages it answers or, where `answer` isn't set, is about; those that joined the turn included. A helper's answer that can't name one names the row it is under. Missing when it is about none. On `turn_snapshot`, `turn_alive`, `turn_end`, `message` and `image` |
| `answer` | `true` when the frame is the answer to `answers`, and not beside it. On `stream_delta`, `message` and `image` |
| `kind` | Why a message came outside the answer: `quick_reply`, `approval`, `reminder` and the like, or `note` for an agent's note to itself |

| `type` | When |
|--------|------|
| `connected` | First, with `features` and `messages` |
| `message_state` | One of the phone's messages stands otherwise now: its fields are those below |
| `turn_snapshot` | How the running turn stands: `text` so far, `status` and `since`. After joining, a message joining the turn, and `resync`. It replaces what was heard of the answer |
| `typing`, `stream_start`, `stream_delta`, `stream_end` | The answer as it is written, each `stream_delta` the next piece in `content` |
| `stream_discard` | What was streamed is taken back |
| `message`, `image` | A whole message; `image` has attachments, read in the conversation |
| `user_message` | What the person said, with its `author` |
| `tool_start`, `tool_end` | A tool, by its name alone in `content` |
| `compact_start`, `compact_end` | The conversation is being shortened |
| `permission_prompt` | The turn waits for an answer: `request_id`, `tool_name` |
| `connect_prompt` | The agent needs a sign-in, made on the computer: `connect_prompt` has `kind`, `agent_id`, `reason` and `resumes` |
| `error` | The turn failed |
| `turn_alive` | A turn without a stream of its own still runs, `since` then |
| `turn_end` | The turn is over; `id` is the answer as kept |
| `resync` | Some was missed: read the conversation again. It has `messages`. A running turn's `turn_snapshot` follows |
| `session_rollover` | The DM went on in the session in `content`: read the conversation again |

Text is as the conversation shows it on a phone, its secrets hidden, so a
word is told once it is whole. An agent that runs as one conversation
streams notes to itself (`speakable` is false) and answers in `message`s: the
words it ends a turn on are a note as they stream, and when they answer the
person they come whole in a `message`, to be said and shown from that alone.

Where each message the phone sent the agent stands is an object with its `id`,
`state`, `kept` (whether the conversation holds it), `by` (`person` or `hub`),
`why` in words, and `replies`, the `id`s of the conversation's messages that
answer it. `messages` has those the query named, those not over, and those
over in the last hour; a message sent again under its `id` stands as it was
sent last, whatever became of it before. A change is told within about two seconds, and for an
agent that streams its answer, after the `turn_end`.

| `state` | Meaning |
|---------|---------|
| `unknown` | The hub has no such message |
| `waiting` | It waits for its turn. While `kept` is false, say it again under the same `id` |
| `held` | It isn't answered until something lifts: `by` whose doing, and `why` |
| `answering` | A turn that has it runs, or, as `why` then says, a helper of the agent's is on it |
| `answered` | Its turn is over, and `replies` answer it |
| `unanswered` | Its turn is over and told the person nothing. A reply that comes later makes it `answered` |
| `failed` | Its turn failed. While `kept` is false it may be said again under the same `id`. An answer that comes after all makes it `answered` |
| `stopped` | The person stopped it, and nothing will answer it |

`POST /api/desk/dm/{agent}/stop` stops whatever turn runs in the DM.
`POST /api/desk/dm/{agent}/stop/{message id}` stops that message: one no turn
has is taken back, one not said yet is never said, and one in a turn stops that
turn. The answer comes once that is certain: `stopped`, false when the message
was answered or had failed already, and `message`, where it stands. A stop
never cuts a turn the person's newer words have started or joined, judged as it
is cut: it is given up, `stopped` false and the message still `answering`. A
turn stopped of an agent that runs as one conversation leaves the message
`held`, `by` `person`, or `stopped` when the person has said more since, which
it goes on to. A message a helper is on is not stopped: `stopped` is false, and
its answer still comes, once nothing holds the helper (`held` until then). Saying a stopped message again answers
`{"kept": false, "stopped": true}`.

While a hub of several copies is updated, a copy that doesn't know the stop of
one message refuses it with `403` and the code `phone_not_allowed`, and stops
nothing: the phone sends it again, as after a `503`.

The hub closes the socket with `1008` once the phone may no longer hear the
agent, and with `1013` when it is stopping or the phone can't keep up: the
phone connects again after a moment.

## A Phone Has a Learner Heard (`/api/desk/voices/hear`)

What someone learning a language says to an agent is heard far better by
OpenAI, told who is talking, than by the models on a phone. A phone paired
with Desk sends it to the hub over its own link, and the hub asks OpenAI with
its own key. A hub that has this offers `desk.phone_hearing` in the `features`
of the `hello` on `/ws/desk`; an older one refuses the route with `403` and the
code `phone_not_allowed`.

Which agents, and the language, are chosen in Desk and kept in its state as
`voice.hearing.<place>/<agent>`: `{"more": true, "learning": "pt-BR"}`. The
place is `computer` or a workspace's origin, as in `voice.agent.…`; `more` is
whether the agent is heard in more than English, and `learning` is `null` or
one of `pt-BR`, `pt-PT`, `es`, `fr`, `it`, `de`, `nl`, `ja`, `zh` and `ko`. A
language counts only while `more` is true. `GET /api/desk/voices` shows a phone
these choices, and `voices_changed` tells it to read them again:

| Field | Meaning |
|-------|---------|
| `hearing` | `place`, `agent`, `more` and `learning` of each agent with a choice kept; any other is heard in English. `learning` is `null` while `more` is false, and for a language the hub doesn't know |
| `hears` | Whether the hub has an OpenAI key for voices (`speech/openai/api_key`). One that only agents think with doesn't count |

`POST /api/desk/voices/hear?place=…&agent=…` takes the sound as `audio/wav`:
plain PCM of 16 kHz, one channel and 16 bits, 0.1 to 60 seconds of it. It
answers `{"text": "…"}`, empty when nothing was heard. The language is the one
the hub keeps, never one the phone names. OpenAI is given 4 seconds and a fifth
of the sound's length, at most 15 in all. A phone may be heard for 2 hours a
day (UTC), counted in every copy of the hub before OpenAI is asked. The hub
keeps and logs neither the sound nor the words.

A refusal has the person's words in `error`, and one of these in `code`:

| Status | `code` | Meaning |
|--------|--------|---------|
| `400` | `invalid` | The query names no agent |
| `400` | `bad_sound` | It isn't such a WAV, or is shorter than 0.1 seconds |
| `413` | `too_long` | It is over a minute |
| `409` | `not_learning` | No language is being learnt with the agent |
| `409` | `no_key` | The hub has no OpenAI key for voices |
| `409` | `no_access` | OpenAI refuses the key, or the key may not use the model |
| `409` | `no_credit` | The OpenAI account has no credit |
| `429` | `daily_limit` | The phone was heard for its 2 hours today |
| `429` | `busy` | The phone has two sounds on their way or being heard already, told before the third is read or anything else is looked at; or it has two requests to speech providers open, or OpenAI has too many |
| `502` | `unavailable` | OpenAI wasn't reached, took too long or answered something else, or the hub couldn't count it |
| `403` | `phones_only` | Something other than a phone asked |

The codes that begin with `phone_` are those of every route of a phone's. Two
refusals have no code: `413` for a body over 2 MiB, and `408` for one that
hasn't all come in 30 seconds.
Whatever the refusal, the phone hears the sound with its own model.

## A Phone Has the Voice Key (`/api/desk/voices/key`)

A phone paired with Desk asks Fish Audio for its agents' voices itself, so that
they speak while the computer is busy or away. For that the hub gives it its
key for voices (`speech/fish_audio/api_key`), and no other key. A hub that does
offers `desk.phone_voice_key` in the `features` of the `hello` on `/ws/desk`;
an older one refuses the route with `403` and the code `phone_not_allowed`.

`POST /api/desk/voices/key` is served over the phone's own link alone. It takes
`{"has": "…"}`, the SHA-256 of the key the phone has, in hex, or `null`. What
the phone may do is read anew each time. The answer isn't to be stored, and is
one of:

| Answer | Meaning |
|--------|---------|
| `{"state": "key", "provider": "fish_audio", "key": "…"}` | The phone has another, or none. Each one given leaves a row in the audit log, without the key |
| `{"state": "same"}` | It has that one already |
| `{"state": "none"}` | There is none: the phone deletes its own. One that only agents think with doesn't count |

A refusal has the person's words in `error`, and one of these in `code`:

| Status | `code` | Meaning |
|--------|--------|---------|
| `400` | `invalid` | The body can't be read |
| `403` | `key_not_yours` | The phone's person isn't the hub's one active administrator: the phone deletes its own |
| `429` | `busy` | The phone asked more than 20 times in a minute |
| `503` | `key_unread` | The key couldn't be read, or the audit row written: the phone keeps its own and asks again |

The codes that begin with `phone_` are those of every route of a phone's.
`phone_not_allowed` here doesn't say by itself that the key is gone, as an
older hub answers so too. A phone asks as it connects and after `voices_changed`.

## REST Endpoints

### POST /api/chat
Send a message and get a response (non-streaming).

**Request:**
```json
{
  "message": "What's the weather like?",
  "channel": "clawdy",
  "session_id": "optional"
}
```

**Response:**
```json
{
  "response": "I'd need to check a weather service...",
  "session_id": "abc-123"
}
```

### GET /api/sessions
List active sessions.

**Response:**
```json
{
  "sessions": [
    {
      "id": "abc-123",
      "label": "clawdy:user-1",
      "channel": "clawdy",
      "owner": "user-1",
      "messages": 42,
      "total_tokens": 15000,
      "updated_at": "2026-02-10T14:30:00Z"
    }
  ]
}
```

## Reconnection

1. Client connects to `/ws?token=<token>`
2. Server sends `{"type": "connected"}`
3. If connection drops, client reconnects with same token
4. Session state is preserved server-side
5. Client can resume by sending messages to same session

## Error Handling

Errors are sent as:
```json
{
  "type": "error",
  "content": "Error description",
  "error": "detailed_error_code"
}
```

Common errors:
- `401 Unauthorized` — Invalid or missing token
- `429 Too Many Requests` — Rate limit exceeded
- `500 Internal Server Error` — Agent processing failed
