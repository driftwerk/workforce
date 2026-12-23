ALTER TABLE feed_snapshots ADD COLUMN needs_grant text;

CREATE INDEX feed_snapshots_needs_grant ON feed_snapshots (needs_grant) WHERE needs_grant IS NOT NULL;
