-- The Slack thread a boss's conversation is had in beside Desk, in its
-- person's DM with the boss's agent: one per conversation, and a thread is
-- one conversation's. A row with no `ts` yet is one a replica is opening
-- now: claimed by one conditional insert, so two replicas never post two
-- threads, and a claim its replica never finished lapses.
--
-- A new table: no lock on anything that exists.
CREATE TABLE IF NOT EXISTS slack_threads (
    conversation UUID PRIMARY KEY REFERENCES conversations (id) ON DELETE CASCADE,
    workspace    TEXT NOT NULL,
    channel      TEXT NOT NULL,
    ts           TEXT,
    claimed_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    opened_at    TIMESTAMPTZ,
    CHECK ((ts IS NULL) = (opened_at IS NULL))
);

CREATE UNIQUE INDEX IF NOT EXISTS slack_threads_thread
    ON slack_threads (workspace, channel, ts) WHERE ts IS NOT NULL;
