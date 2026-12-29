-- The asks at Act fully checked against the person's own instructions
-- (DW-1308), by a hash of their boss and matter, and when last asked:
-- kept here, not in one hub's memory, so an ask again on another replica
-- is not checked twice. A new table: nothing there reads it before.
CREATE TABLE IF NOT EXISTS asks_checked (
    matter      TEXT PRIMARY KEY,
    checked_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS asks_checked_at ON asks_checked (checked_at);
