-- The boss as one continuous conversation per (agent, person, scope): the
-- conversation itself, its durable inbox of notices, the waits it started,
-- its work list and its kept CLI transcript, read and written by every hub
-- replica.
--
-- New tables and indexes: no lock on anything that exists.

-- `id` is the hub session the conversation runs in. The pause, the failure
-- streak, the owed re-seed and the "go on" lift are here so a change to one
-- is a single conditional update whichever replica makes it.
CREATE TABLE IF NOT EXISTS conversations (
    id           UUID PRIMARY KEY,
    agent        TEXT NOT NULL,
    person       TEXT NOT NULL,
    scope        TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    turns        BIGINT NOT NULL DEFAULT 0,
    paused_why   TEXT CHECK (paused_why IN
        ('stop', 'global_stop', 'config', 'plan', 'limit', 'budget', 'runaway')),
    paused_at    TIMESTAMPTZ,
    paused_until TIMESTAMPTZ,
    go_on_until  TIMESTAMPTZ,
    failures     INTEGER NOT NULL DEFAULT 0,
    last_failure TEXT,
    reseed       BOOLEAN NOT NULL DEFAULT FALSE,
    imported_at  TIMESTAMPTZ,
    UNIQUE (agent, person, scope),
    CHECK ((paused_why IS NULL) = (paused_at IS NULL))
);

CREATE INDEX IF NOT EXISTS conversations_person ON conversations (person);
CREATE INDEX IF NOT EXISTS conversations_lapsing
    ON conversations (paused_until) WHERE paused_until IS NOT NULL;

-- One row per notice, given oldest first. `dedupe` makes a notice recorded
-- twice one row; `gives` counts how often a turn was given it.
CREATE TABLE IF NOT EXISTS inbox (
    seq          BIGSERIAL PRIMARY KEY,
    conversation UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    kind         TEXT NOT NULL CHECK (kind IN ('turn_end', 'asked', 'request', 'failed',
        'delivery', 'person_elsewhere', 'watch_end', 'limit', 'person', 'handed',
        'preference', 'due', 'quiet')),
    source       TEXT NOT NULL,
    about        TEXT,
    dedupe       TEXT NOT NULL,
    text         TEXT NOT NULL,
    at           TIMESTAMPTZ NOT NULL,
    recorded_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    state        TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'given', 'done')),
    given_turn   TEXT,
    given_at     TIMESTAMPTZ,
    gives        INTEGER NOT NULL DEFAULT 0,
    done_at      TIMESTAMPTZ,
    note         TEXT,
    UNIQUE (conversation, dedupe)
);

CREATE INDEX IF NOT EXISTS inbox_pending ON inbox (conversation, seq) WHERE state = 'pending';
CREATE INDEX IF NOT EXISTS inbox_given ON inbox (conversation, given_turn) WHERE state = 'given';
CREATE INDEX IF NOT EXISTS inbox_person
    ON inbox (conversation, seq) WHERE kind IN ('person', 'person_elsewhere');
CREATE INDEX IF NOT EXISTS inbox_done ON inbox (done_at) WHERE state = 'done';

CREATE TABLE IF NOT EXISTS watches (
    id           UUID PRIMARY KEY,
    conversation UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    kind         TEXT NOT NULL CHECK (kind IN ('pr', 'run', 'branch', 'time')),
    repo         TEXT,
    number       BIGINT,
    run_id       BIGINT,
    branch       TEXT,
    until_merged BOOLEAN NOT NULL DEFAULT FALSE,
    note         TEXT NOT NULL DEFAULT '',
    session      UUID,
    item         UUID,
    created_at   TIMESTAMPTZ NOT NULL,
    due_at       TIMESTAMPTZ,
    expires_at   TIMESTAMPTZ NOT NULL,
    next_poll_at TIMESTAMPTZ NOT NULL,
    polled_at    TIMESTAMPTZ,
    failures     INTEGER NOT NULL DEFAULT 0,
    ended_at     TIMESTAMPTZ,
    outcome      TEXT
);

CREATE INDEX IF NOT EXISTS watches_due ON watches (next_poll_at) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS watches_conversation ON watches (conversation);
CREATE INDEX IF NOT EXISTS watches_ended ON watches (ended_at) WHERE ended_at IS NOT NULL;

-- What the boss owes. `source` names the classic row an item was imported
-- from, so an import runs once; `due_told_at` says its `due` notice went.
-- A parent is an item of the same conversation.
CREATE TABLE IF NOT EXISTS work_items (
    id           UUID PRIMARY KEY,
    conversation UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    parent       UUID CHECK (parent <> id),
    position     INTEGER NOT NULL DEFAULT 0,
    kind         TEXT NOT NULL CHECK (kind IN ('goal', 'task', 'ask', 'promise')),
    title        TEXT NOT NULL,
    detail       TEXT NOT NULL DEFAULT '',
    state        TEXT NOT NULL CHECK (state IN ('open', 'doing', 'waiting', 'done', 'dropped')),
    holder       TEXT NOT NULL,
    ticket       TEXT,
    pr           TEXT,
    watch        UUID,
    waits_on     TEXT,
    due_at       TIMESTAMPTZ,
    due_told_at  TIMESTAMPTZ,
    evidence     TEXT,
    source       TEXT,
    created_at   TIMESTAMPTZ NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL,
    done_at      TIMESTAMPTZ,
    UNIQUE (conversation, source),
    UNIQUE (conversation, id),
    FOREIGN KEY (conversation, parent) REFERENCES work_items (conversation, id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS work_items_open
    ON work_items (conversation) WHERE state NOT IN ('done', 'dropped');
CREATE INDEX IF NOT EXISTS work_items_children
    ON work_items (conversation, parent) WHERE parent IS NOT NULL;
CREATE INDEX IF NOT EXISTS work_items_due
    ON work_items (due_at) WHERE due_at IS NOT NULL AND state NOT IN ('done', 'dropped');

-- The CLI's own transcript file, compressed, per conversation and engine.
-- `turn` is the conversation's turn that kept it: an older turn never
-- overwrites a newer copy.
CREATE TABLE IF NOT EXISTS transcripts (
    conversation UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    engine       TEXT NOT NULL CHECK (engine IN ('claude_code', 'codex')),
    thread       TEXT NOT NULL,
    body         BYTEA NOT NULL,
    sha256       BYTEA NOT NULL,
    size         BIGINT NOT NULL,
    turn         BIGINT NOT NULL,
    kept_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (conversation, engine)
);
