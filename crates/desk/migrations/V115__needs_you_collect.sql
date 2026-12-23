-- Needs you reads the person's mail, Slack, calendar and boards (DW-972,
-- PR 3). Each source is read by one replica at a time: `needs_you_polls`
-- keeps when it is read next, the lease of the replica reading it, its
-- failures in a row (each one waits longer) and the cursor it reads on
-- from. A source with no row is due now.
-- Additive: a new table.
CREATE TABLE IF NOT EXISTS needs_you_polls (
    source      TEXT PRIMARY KEY,
    next_at     TIMESTAMPTZ NOT NULL,
    lease_until TIMESTAMPTZ,
    failures    INT NOT NULL DEFAULT 0,
    cursor      JSONB NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(cursor) = 'object'),
    looked_at   TIMESTAMPTZ
);
