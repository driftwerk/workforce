-- What agents promised to tell people when it happens ("notify me when the
-- PRs are merged"): one row per promise, owned by the hub from the moment
-- it is made, so no model has to remember it. Every replica polls the
-- waiting ones: a pass takes those due with FOR UPDATE SKIP LOCKED and
-- leases them (`lease_until`), and a promise ends with an update that only
-- a waiting one passes, so exactly one replica ends it. Ended ones are kept
-- 30 days after `ended_at`, then deleted.
--
-- One new table: no lock on anything that exists.

CREATE TABLE IF NOT EXISTS promises (
    id           UUID PRIMARY KEY,
    owner        TEXT NOT NULL,
    agent_id     TEXT NOT NULL,
    title        TEXT NOT NULL,
    body         TEXT NOT NULL DEFAULT '',
    open         JSONB,
    importance   TEXT NOT NULL CHECK (importance IN ('normal', 'important')),
    condition    JSONB NOT NULL,
    target       JSONB,
    state        TEXT NOT NULL CHECK (state IN ('waiting', 'told', 'failed', 'cancelled')),
    outcome      TEXT,
    created_at   TIMESTAMPTZ NOT NULL,
    expires_at   TIMESTAMPTZ NOT NULL,
    next_at      TIMESTAMPTZ NOT NULL,
    lease_until  TIMESTAMPTZ,
    failures     INTEGER NOT NULL DEFAULT 0,
    notice_id    UUID,
    job_id       TEXT,
    ended_at     TIMESTAMPTZ
);

-- The same promise made twice while it waits is one.
CREATE UNIQUE INDEX IF NOT EXISTS promises_once
    ON promises (owner, agent_id, md5(title), md5(condition::text))
    WHERE state = 'waiting';
CREATE INDEX IF NOT EXISTS promises_due ON promises (next_at) WHERE state = 'waiting';
CREATE INDEX IF NOT EXISTS promises_by_owner ON promises (owner, agent_id, created_at DESC);
CREATE INDEX IF NOT EXISTS promises_ended ON promises (ended_at) WHERE state <> 'waiting';
