-- The phones a person paired with this computer, and the offers they are
-- paired from (DW-1074). A removed phone keeps its row and link key, so it
-- can be told it was removed; its approval key goes with the removal. A
-- phone with no passcode has no approval key. `may_run` is always said by
-- whoever pairs the phone, so it has no default. An offer keeps the hash of
-- its one-time secret, never the secret.
-- Additive: new tables.
CREATE TABLE desk_phones (
    id           UUID        PRIMARY KEY,
    person       TEXT        NOT NULL CHECK (person <> ''),
    name         TEXT        NOT NULL CHECK (name <> ''),
    link_key     BYTEA       NOT NULL CHECK (octet_length(link_key) = 32),
    approval_key BYTEA       CHECK (octet_length(approval_key) = 65 AND get_byte(approval_key, 0) = 4),
    pass_hash    BYTEA       NOT NULL CHECK (octet_length(pass_hash) = 32),
    may_run      BOOLEAN     NOT NULL,
    paired_at    TIMESTAMPTZ NOT NULL,
    last_seen_at TIMESTAMPTZ,
    removed_at   TIMESTAMPTZ,
    CHECK (removed_at IS NULL OR approval_key IS NULL)
);
CREATE UNIQUE INDEX desk_phones_link_key ON desk_phones (link_key) WHERE removed_at IS NULL;

CREATE TABLE desk_phone_pairings (
    id          UUID        PRIMARY KEY,
    person      TEXT        NOT NULL CHECK (person <> ''),
    secret_hash BYTEA       NOT NULL CHECK (octet_length(secret_hash) = 32),
    expires_at  TIMESTAMPTZ NOT NULL,
    claimed_at  TIMESTAMPTZ,
    paired_at   TIMESTAMPTZ,
    CHECK (paired_at IS NULL OR claimed_at IS NOT NULL)
);
