-- The asks at Act fully checked against the person's own instructions
-- (DW-1308), by a hash of their boss and matter, and when last asked.
CREATE TABLE IF NOT EXISTS asks_checked (
    matter      TEXT PRIMARY KEY,
    checked_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS asks_checked_at ON asks_checked (checked_at);
