-- Needs you follows up by itself (DW-972, PR 2). An item of the list is
-- reminded of on a slowing schedule: `nudges` counts what was sent,
-- `next_nudge_at` is when it is looked at next, and `nudge_lease` holds it
-- for the one replica that took it. `needs_you_roundups` keeps each boss's
-- morning roundup, one a day however many replicas look.
-- `needs_you_sources` is where the list looks, as the person set it; a
-- source with no row is at its default.
-- Additive: defaulted or nullable columns, one partial index, new tables.
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS nudges INT NOT NULL DEFAULT 0;
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS next_nudge_at TIMESTAMPTZ;
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS nudge_lease TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS boss_open_items_nudge_due ON boss_open_items (next_nudge_at)
    WHERE needs IS NOT NULL AND state <> 'closed';

CREATE TABLE IF NOT EXISTS needs_you_roundups (
    boss TEXT NOT NULL,
    day  DATE NOT NULL,
    at   TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (boss, day)
);

CREATE TABLE IF NOT EXISTS needs_you_sources (
    kind       TEXT PRIMARY KEY,
    enabled    BOOLEAN NOT NULL,
    loudness   TEXT NOT NULL CHECK (loudness IN ('right_away', 'roundup', 'ask')),
    scope      JSONB NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(scope) = 'object'),
    changed_at TIMESTAMPTZ NOT NULL,
    changed_by TEXT NOT NULL CHECK (changed_by IN ('desk', 'chat'))
);
