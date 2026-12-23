-- Agents talking to agents on other hubs, for a person, with their OK
-- (DW-1020). `grants` are the person's OKs for a pair (their agent here, an
-- agent on a linked hub by its origin); `talks` each conversation, from its
-- request on; `messages` what was said in it, in order; `settings` how the
-- person wants new pairs asked about and talks run. A new schema.
CREATE SCHEMA IF NOT EXISTS talks;

CREATE TABLE IF NOT EXISTS talks.grants (
    id          UUID        PRIMARY KEY,
    person      TEXT        NOT NULL,
    agent       TEXT        NOT NULL,
    hub         TEXT        NOT NULL,
    origin      TEXT        NOT NULL,
    peer        TEXT        NOT NULL,
    scope       TEXT        NOT NULL CHECK (scope IN ('once', 'always', 'until')),
    until       TIMESTAMPTZ,
    talk        UUID,
    created_at  TIMESTAMPTZ NOT NULL,
    revoked_at  TIMESTAMPTZ,
    CHECK ((scope = 'until') = (until IS NOT NULL)),
    CHECK ((scope = 'once') = (talk IS NOT NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS grants_pair ON talks.grants (person, agent, origin, peer)
    WHERE revoked_at IS NULL AND scope <> 'once';
CREATE INDEX IF NOT EXISTS grants_person ON talks.grants (person, created_at DESC)
    WHERE revoked_at IS NULL;

CREATE TABLE IF NOT EXISTS talks.talks (
    id          UUID        PRIMARY KEY,
    person      TEXT        NOT NULL,
    agent       TEXT        NOT NULL,
    hub         TEXT        NOT NULL,
    origin      TEXT,
    peer        TEXT        NOT NULL,
    purpose     TEXT        NOT NULL,
    shares      JSONB       NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(shares) = 'array'),
    state       TEXT        NOT NULL CHECK (state IN ('asking', 'open', 'declined', 'lapsed',
                    'stopped', 'ended', 'failed')),
    why         TEXT,
    grant_id    UUID,
    ends_at     TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS talks_person ON talks.talks (person, state, created_at DESC);
CREATE INDEX IF NOT EXISTS talks_pair ON talks.talks (person, agent, hub, peer, state);
CREATE INDEX IF NOT EXISTS talks_grant ON talks.talks (grant_id) WHERE grant_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS talks.messages (
    talk     UUID        NOT NULL REFERENCES talks.talks (id) ON DELETE CASCADE,
    seq      INT         NOT NULL,
    speaker  TEXT        NOT NULL CHECK (speaker IN ('agent', 'peer', 'person', 'hub')),
    text     TEXT        NOT NULL,
    state    TEXT        NOT NULL CHECK (state IN ('queued', 'sent', 'kept', 'dropped')),
    at       TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (talk, seq)
);

CREATE TABLE IF NOT EXISTS talks.settings (
    person              TEXT    PRIMARY KEY,
    stop_after_minutes  INT     CHECK (stop_after_minutes IS NULL
                                    OR stop_after_minutes BETWEEN 5 AND 1440),
    tell_on_start       BOOLEAN NOT NULL DEFAULT TRUE,
    show_in_chat        BOOLEAN NOT NULL DEFAULT TRUE,
    own_hubs_free       BOOLEAN NOT NULL DEFAULT FALSE,
    own_hubs            TEXT[]  NOT NULL DEFAULT '{}'
);
