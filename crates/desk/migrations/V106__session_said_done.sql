-- A boss's word that a session it runs finished its work (DW-860): the
-- closer reads it after the hub starts again, so a session judged done
-- just before a restart still closes. Kept only while the session hasn't
-- moved since the turn it was said of (`turn_at`, that turn's end).
-- Additive.
CREATE TABLE IF NOT EXISTS session_said_done (
    session_id UUID        PRIMARY KEY,
    boss       TEXT        NOT NULL,
    why        TEXT        NOT NULL,
    turn_at    TIMESTAMPTZ NOT NULL,
    said_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
