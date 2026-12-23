-- The phones people paired with this computer, and the offers they are
-- paired from (DW-1074). A removed phone may do and sign nothing from that
-- moment. Its row and link key stay, so it is known as removed; its relay
-- pass goes once it has been told, or after 30 days. An offer keeps the key
-- its phone's handshake is made with, never the QR code's secret, and no
-- longer than until it is claimed or, expired and of no use, next swept.
-- Additive: new tables.
CREATE TABLE desk_phones (
    id           UUID        PRIMARY KEY,
    person       TEXT        NOT NULL CHECK (person <> ''),
    name         TEXT        NOT NULL CHECK (name <> ''),
    link_key     BYTEA       NOT NULL CHECK (octet_length(link_key) = 32),
    -- None on a phone with no passcode.
    approval_key BYTEA       CHECK (octet_length(approval_key) = 65 AND get_byte(approval_key, 0) = 4),
    pass_hash    BYTEA       CHECK (octet_length(pass_hash) = 32),
    -- Said by whoever pairs it, so no default.
    may_run      BOOLEAN     NOT NULL,
    paired_at    TIMESTAMPTZ NOT NULL,
    last_seen_at TIMESTAMPTZ,
    removed_at   TIMESTAMPTZ,
    -- When it was told, or was paired anew and has nothing to be told.
    told_at      TIMESTAMPTZ,
    CHECK (removed_at IS NULL OR (approval_key IS NULL AND NOT may_run)),
    CHECK (removed_at IS NOT NULL OR (pass_hash IS NOT NULL AND told_at IS NULL))
);
CREATE UNIQUE INDEX desk_phones_link_key ON desk_phones (link_key) WHERE removed_at IS NULL;
CREATE INDEX desk_phones_person ON desk_phones (person);

CREATE TABLE desk_phone_pairings (
    id          UUID        PRIMARY KEY,
    person      TEXT        NOT NULL CHECK (person <> ''),
    offer_key   BYTEA       CHECK (octet_length(offer_key) = 32),
    pass_hash   BYTEA       NOT NULL CHECK (octet_length(pass_hash) = 32),
    expires_at  TIMESTAMPTZ NOT NULL,
    claimed_at  TIMESTAMPTZ,
    paired_at   TIMESTAMPTZ,
    declined_at TIMESTAMPTZ,
    -- A newer offer took its place.
    ended_at    TIMESTAMPTZ,
    CHECK (offer_key IS NULL OR num_nonnulls(claimed_at, declined_at, ended_at) = 0),
    CHECK (paired_at IS NULL OR claimed_at IS NOT NULL),
    CHECK (num_nonnulls(paired_at, declined_at, ended_at) <= 1)
);
CREATE INDEX desk_phone_pairings_person ON desk_phone_pairings (person);

-- Each person's one switch over all their phones' `may_run`; with no row,
-- each phone's own applies.
CREATE TABLE desk_phone_switches (
    person  TEXT    PRIMARY KEY CHECK (person <> ''),
    may_run BOOLEAN NOT NULL
);
