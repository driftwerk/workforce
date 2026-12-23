-- Which copy of the relay each computer is connected to. `epoch` rises with
-- every connection of any computer, so the newest of one room always wins.
CREATE SEQUENCE relay_epochs AS BIGINT;

CREATE TABLE relay_rooms (
    room        BYTEA       PRIMARY KEY CHECK (octet_length(room) = 32),
    copy        TEXT        NOT NULL,
    epoch       BIGINT      NOT NULL,
    lease_until TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_relay_rooms_lease ON relay_rooms (lease_until);

-- The hashes of the passes that open a room. An offer's expires, and is used
-- once: it is kept, used, until it is swept, so registering it again can't
-- renew it.
CREATE TABLE relay_passes (
    room       BYTEA       NOT NULL REFERENCES relay_rooms (room) ON DELETE CASCADE,
    kind       TEXT        NOT NULL CHECK (kind IN ('phone', 'offer')),
    id         UUID        NOT NULL,
    pass       BYTEA       NOT NULL CHECK (octet_length(pass) = 32),
    expires_at TIMESTAMPTZ,
    used       BOOLEAN     NOT NULL DEFAULT FALSE,
    PRIMARY KEY (room, kind, id),
    CHECK ((kind = 'offer') = (expires_at IS NOT NULL))
);

CREATE INDEX idx_relay_passes_expiry ON relay_passes (expires_at) WHERE expires_at IS NOT NULL;

-- Connection attempts this minute. `subject` is a keyed hash of an address or
-- a room. Losing these in a crash costs a minute's count.
CREATE UNLOGGED TABLE relay_attempts (
    subject  BYTEA       NOT NULL,
    minute   TIMESTAMPTZ NOT NULL,
    attempts INTEGER     NOT NULL,
    PRIMARY KEY (subject, minute)
);

CREATE INDEX idx_relay_attempts_minute ON relay_attempts (minute);
