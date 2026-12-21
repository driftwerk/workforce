-- What a person's History holds besides `notify`'s notifications, and what
-- they took out of it. `kind` says whether a row is a notification or a
-- reminder that fired; every row before this is a notification. A row the
-- person deleted from their History keeps its place in the ledger until
-- it is pruned with the rest (`removed_at`), so the agent's hourly limit
-- and its own list of what it sent stay as they were.
--
-- Two new nullable or defaulted columns: no rewrite and no scan of what
-- exists.

ALTER TABLE notices ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'notification';
ALTER TABLE notices ADD COLUMN IF NOT EXISTS removed_at TIMESTAMPTZ;
