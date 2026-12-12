-- What this engine owes each boss on another hub it is linked to (DW-868,
-- H11): one row per notice, written with the change it reports, sent up the
-- link's uplink as a `notice` frame until the boss hub acks it. `id` is the
-- frame's, the same however often one notice is recorded. `sees` is the
-- grant's Sees it was written under: it goes only while the grant shows as
-- much. Additive.
CREATE TABLE IF NOT EXISTS boss_outbox (
    seq      BIGSERIAL   PRIMARY KEY,
    id       UUID        NOT NULL UNIQUE,
    link     UUID        NOT NULL,
    kind     TEXT        NOT NULL,
    about    TEXT,
    text     TEXT        NOT NULL,
    sees     TEXT        NOT NULL,
    at       TIMESTAMPTZ NOT NULL,
    made_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    tries    INTEGER     NOT NULL DEFAULT 0,
    next_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    acked_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS boss_outbox_owed ON boss_outbox (link, seq) WHERE acked_at IS NULL;
CREATE INDEX IF NOT EXISTS boss_outbox_made ON boss_outbox (made_at);
