-- Why an agent's share can't go now, kept until one goes again (DW-937).
-- `relink`: a fresh link from the person's own Desk would let it go.
CREATE TABLE IF NOT EXISTS knows_stuck (
    agent  TEXT        PRIMARY KEY,
    why    TEXT        NOT NULL,
    relink BOOLEAN     NOT NULL,
    since  TIMESTAMPTZ NOT NULL
);
