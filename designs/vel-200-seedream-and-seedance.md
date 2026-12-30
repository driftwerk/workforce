# Seedream and Seedance (VEL-200)

Both are ByteDance's, on one kind of key (ModelArk). Seedream makes images and answers in one request. Seedance makes video as a job that takes minutes and is charged when it succeeds, so it must outlive the turn, and the hub, that started it.

## Seedream

One request, held open, through the shared connector layer. Accounts, live model list, default model, size and type checks and the once-only rule are the ones ElevenLabs and Fish Audio use. One image comes in the answer. A set is fetched image by image, so one that fails doesn't lose the others, and the answer says which weren't made.

## Seedance: the job

A row in `media.video_jobs` (Postgres) is written before anything is sent. The key is never in it: it holds the account's name, vault tier and region, and a fingerprint of the key.

| State | Meaning | Leaves it when |
| --- | --- | --- |
| `submitting` | Written down; the request is about to be sent or is on its way | An answer is saved, or its lease ends |
| `submitted` | The provider's job id is saved | The provider says how it ended |
| `made` | The video is saved as an artifact | Final |
| `failed` | The provider refused it or says it failed, in its words, its id or video address ran out, or the video can't be kept: too large, or no usable video | Final |
| `unknown` | It may have been made and charged for; no job id | A late job id arrives (`submitted`); otherwise final |

Telling the person is kept apart from the state, as `told_at`, for every final state. With `deliver: false` a made video is marked told without a message. A failure or an unknown outcome is still posted: where it was asked for, or, where nobody reads that (a scheduled run, a sub-agent), in the person's own Slack or Desk DM.

A hub with no database, or a turn with nowhere a person reads (a scheduled job or sub-agent with no channel or Desk conversation, unless `deliver` is false), is refused before anything is sent.

## Surviving a restart

- **Any hub instance can carry a job on.** Each runs a driver that claims due rows with `FOR UPDATE SKIP LOCKED` and a lease, as agent talks do. Every write names the lease it was made under, so an instance that lost its claim changes nothing.
- **Each step is saved before the next:** job id, then file, then `told_at`. A restart repeats at most the step it was in, and every step after submitting is free to repeat.
- **The request runs in a task of its own,** so stopping the turn doesn't lose the job id. If saving the id fails, or saving that the request was refused or never sent, the save is retried for half an hour, never the request. A refusal saved after the job became `unknown` corrects it, and the person is told. That save is held to the submission's own token, not the driver's lease, so an id that arrives after the job became `unknown` still brings it back.
- **The driver acts as who asked:** the agent, person, conversation and account are kept on the row, and the key is read from the vault each time.
- **Trouble while checking isn't a failed job.** A refused key, a missing task, a rate limit or a server error is retried with growing waits, and the person is told if it lasts. A step that runs out of time is trouble too, and counted. A finished video is fetched at once, as its address lasts 24 hours; one the provider won't hand over is asked for until those are over.
- **Checking ends.** A job id lasts seven days. After that the job is `failed`, and the message says the video may have been made and charged for. Once a finished video's address has run out, or when it can't be kept, the job is `failed` too, and the message says it was made and charged for. The row's `lost` says which of the two it is, so the person is told the same after a restart. Both are said in our own words, also where the reason is left out.

The table joins the records moved and erased with a person (`identity_lifecycle`, `schema_guard`).

## Never paying twice

1. The only code that sends a job is the tool call that wrote its row. The driver has no way to submit: it is given a client that can only read.
2. A timeout, dropped connection, server error or unreadable answer makes the job `unknown`. So does a `submitting` row whose lease ended, which is what a hub that died mid-request leaves. The lease is longer than the request may take.
3. While a job is `submitting`, `submitted` or `unknown`, the same request from the same person on the same account is refused, by a unique index. Requests are the same when they send the same: the model and the whole body, images included, with the defaults ByteDance publishes for its own ids filled in. The person is part of what is compared, so when two people are merged, a request of the one merged away can be sent again. Anything sent otherwise is a new request. The refusal says when it was sent. An `unknown` row stops blocking after a day. Letting the person approve a repeat is separate work.
   Seedance uses this row alone, not the `paid_requests` record the other connectors use. Two guards would disagree once a turn stopped.
4. A lost job can't be found again with certainty: the provider's list has no reference of ours, and its `safety_identifier` must stay the same for a person. So we say what is known and don't guess.
5. `duration` is always sent, because leaving it out can let the model choose the length, and so the price.

## Reaching the chat

- Only the driver posts, whether the video succeeded, failed or is unknown.
- **Desk:** a message whose id comes from the job, checked before it is posted, so it shows once even if the hub stops before `told_at` is saved.
- **Slack:** a message or a video can be posted twice, when Slack's answer is lost after it posted, a step's time runs out just after posting, the database can't save that the person was told, or a hub stops or restarts just then. That is better than losing a paid video, and never pays twice.
- **Desk and web chat** show one twice only if the conversation rolled over between the two.
- **Web chat:** the message is saved to the conversation, then announced, so a closed page or another instance still shows it.
- `seedance.status` gives the state and, once made, the artifact id. It can wait up to 60 seconds, so an agent can make several clips with `deliver: false` and join them with `compose_video`.
- Artifacts last a day, like any file made in a chat. The message says so.

ElevenLabs music has the same problem in a smaller form: a track can take up to 15 minutes, longer than a Codex coding round waits for a tool, so there it is refused unsent. Once this exists, music should run as a job too.

## Tests

All against a fake provider that counts requests; the store ones on real Postgres.

| Proves | Test |
| --- | --- |
| Survives a restart | A job is submitted and its driver dropped. A new driver on the same database finishes it: one submission in all, one file, one message. |
| | The same, stopped after each saved step in turn. |
| | The turn is stopped while the request is in flight, and the job id is still saved. |
| | A job id that arrives after the lease ended moves the job from `unknown` to `submitted`. |
| | The hub stops just before and just after telling the person: Desk shows one message, for a video, a failure and an unknown. |
| | Two drivers run at once and post one message. One whose lease ended changes nothing. |
| Never pays twice | A timeout, a dropped connection, a 500 and an unreadable answer each end `unknown` with one submission, however long the driver then runs. |
| | A `submitting` row with an ended lease becomes `unknown` with no request sent. |
| | The same request again is refused on a second instance, however it is asked for. |
| | A turn stopped after the job was submitted leaves nothing else blocking or paid. |
| Fails clearly | A failed job posts the provider's words and no file. A 401, 404 or 429 while checking doesn't fail the job. One past its seven days ends, and the person is told it may have been charged for. One made that can't be brought in is told of as made and charged for, with the reason left out too, and on a later try by another instance. |
| Accounts and keys | Two accounts run side by side on their own keys. No key or video address is in a row, log, error or answer. |

None of these reach the real provider. That needs a person's key and their yes to the cost.
