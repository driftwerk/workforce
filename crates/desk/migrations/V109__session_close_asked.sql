-- A close the person asked a boss for, of a session in the middle of a
-- turn (DW-868): it closes once that turn ends, on whichever hub sees it
-- first, and a restart never drops it. Additive.
CREATE TABLE IF NOT EXISTS session_close_asked (
    session_id UUID        PRIMARY KEY,
    boss       TEXT        NOT NULL,
    why        TEXT        NOT NULL,
    asked_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
