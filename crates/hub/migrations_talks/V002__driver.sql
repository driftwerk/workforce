-- What the talks' driver keeps (DW-1020, PR 1b): the boss conversation a
-- talk was asked from, which its replies wake; the remote session it goes
-- on in and the remote turn still running; when it is next looked at, the
-- lease of the replica looking, its failures in a row, and whether the
-- person was told it waits on an approval there. Additive: new columns
-- and one index.
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS boss UUID;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS remote_session TEXT;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS remote_turn TEXT;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS next_at TIMESTAMPTZ;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS lease_until TIMESTAMPTZ;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS failures INT NOT NULL DEFAULT 0;
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS waiting_said BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX IF NOT EXISTS talks_due ON talks.talks (next_at)
    WHERE state = 'open' AND next_at IS NOT NULL;
