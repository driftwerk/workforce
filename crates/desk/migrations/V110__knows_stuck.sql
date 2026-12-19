-- Why an agent's share can't go now (DW-937): its hub refusing the link's
-- token, no link at all, a hub out of reach, the day's limit. Kept from the
-- first pass that failed until one goes again, so "What they see" says it on
-- whichever hub is asked, and each change is warned of once. `relink`: what
-- would let it go again is a fresh link from the person's own Desk. Additive.
CREATE TABLE IF NOT EXISTS knows_stuck (
    agent  TEXT        PRIMARY KEY,
    why    TEXT        NOT NULL,
    relink BOOLEAN     NOT NULL,
    since  TIMESTAMPTZ NOT NULL
);
