-- Things being made at a media provider by a job that outlives the turn that
-- asked. A row is written before its request is sent, and holds no key and
-- none of the words asked.
CREATE TABLE IF NOT EXISTS media.video_jobs (
    id           UUID        PRIMARY KEY,
    -- Saves what came of the request, however late it comes.
    token        UUID        NOT NULL,
    owner        TEXT        NOT NULL,
    agent        TEXT        NOT NULL,
    service      TEXT        NOT NULL,
    account      TEXT        NOT NULL,
    region       TEXT        NOT NULL,
    key_print    TEXT        NOT NULL,
    -- A digest of who asked what. While `blocking`, the same isn't sent.
    print        TEXT        NOT NULL,
    blocking     BOOLEAN     NOT NULL DEFAULT true,
    state        TEXT        NOT NULL DEFAULT 'submitting'
        CHECK (state IN ('submitting', 'submitted', 'made', 'failed', 'unknown')),
    tool         TEXT        NOT NULL,
    model        TEXT        NOT NULL,
    stem         TEXT        NOT NULL,
    deliver      BOOLEAN     NOT NULL,
    place        JSONB       NOT NULL,
    provider_id  TEXT,
    file         JSONB,
    why          TEXT,
    -- Of a failed one that may have been charged for all the same: whether it
    -- was made and couldn't be brought in, or its provider forgot it.
    lost         TEXT
        CHECK (lost IN ('made', 'forgotten')),
    -- The instance that follows it now, until then.
    lease        UUID,
    leased_until TIMESTAMPTZ,
    due_at       TIMESTAMPTZ NOT NULL,
    tries        INTEGER     NOT NULL DEFAULT 0,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    submitted_at TIMESTAMPTZ,
    ended_at     TIMESTAMPTZ,
    -- When the person heard that it can't be checked, and how it ended.
    warned_at    TIMESTAMPTZ,
    told_at      TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS video_jobs_print
    ON media.video_jobs (print) WHERE blocking;
CREATE INDEX IF NOT EXISTS video_jobs_due
    ON media.video_jobs (due_at) WHERE told_at IS NULL;
CREATE INDEX IF NOT EXISTS video_jobs_owner
    ON media.video_jobs (owner);
