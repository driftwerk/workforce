-- What agents notified people of with `notify`, and how each person wants
-- each agent's notifications. One row per notification: who it was for,
-- which agent sent it, what happened to it (held back and why, opened,
-- dismissed, seen) and when. Kept 30 days, then deleted.
--
-- `notice_keys` makes a notification sent twice one: the same key, while
-- it holds (`until`), is taken once, by whichever replica gets there first.
--
-- `notice_prefs` holds what the hub must enforce for every computer: the
-- mute, quiet hours, the hourly limits and the Slack and voice copies. No
-- row is the defaults.
--
-- Three new tables: no lock on anything that exists.

CREATE TABLE IF NOT EXISTS notices (
    id          UUID PRIMARY KEY,
    owner       TEXT NOT NULL,
    agent_id    TEXT NOT NULL,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL DEFAULT '',
    open        JSONB,
    importance  TEXT NOT NULL CHECK (importance IN ('normal', 'important')),
    held        TEXT CHECK (held IN ('quiet', 'muted', 'limited')),
    state       TEXT NOT NULL CHECK (state IN ('unseen', 'seen', 'opened', 'dismissed')),
    acted_at    TIMESTAMPTZ,
    acted_on    TEXT,
    session_id  TEXT,
    message_id  TEXT,
    created_at  TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS notices_by_owner ON notices (owner, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS notices_by_agent ON notices (owner, agent_id, created_at DESC);
CREATE INDEX IF NOT EXISTS notices_by_age ON notices (created_at);

CREATE TABLE IF NOT EXISTS notice_keys (
    owner      TEXT NOT NULL,
    agent_id   TEXT NOT NULL,
    key        TEXT NOT NULL,
    notice_id  UUID NOT NULL,
    until      TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (owner, agent_id, key)
);

CREATE INDEX IF NOT EXISTS notice_keys_by_until ON notice_keys (until);

CREATE TABLE IF NOT EXISTS notice_prefs (
    owner                    TEXT NOT NULL,
    agent_id                 TEXT NOT NULL,
    muted                    BOOLEAN NOT NULL DEFAULT false,
    slack_copy               BOOLEAN NOT NULL DEFAULT false,
    voice_copy               BOOLEAN NOT NULL DEFAULT true,
    quiet_from               TIME,
    quiet_until              TIME,
    quiet_important_through  BOOLEAN NOT NULL DEFAULT false,
    per_hour                 INTEGER NOT NULL DEFAULT 10,
    important_per_hour       INTEGER NOT NULL DEFAULT 3,
    time_zone                TEXT,
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (owner, agent_id)
);
