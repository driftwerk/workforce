-- Which copy of the relay each computer is connected to. `epoch` rises with
-- every connection of any computer, so the newest of one room always wins.
-- Anyone can make a room by making a key, so one is kept long only when a
-- phone has come to it: `admitted`.
CREATE SEQUENCE relay_epochs AS BIGINT;

CREATE TABLE relay_rooms (
    room        BYTEA       PRIMARY KEY CHECK (octet_length(room) = 32),
    copy        TEXT        NOT NULL,
    epoch       BIGINT      NOT NULL,
    lease_until TIMESTAMPTZ NOT NULL,
    admitted    BOOLEAN     NOT NULL DEFAULT FALSE
);

CREATE INDEX idx_relay_rooms_lease ON relay_rooms (admitted, lease_until);

-- The hashes of the passes that open a room. An offer's expires, and is used
-- once: used or removed, it is kept as `used` for an hour past its time. After
-- that only its computer knows that it is over, and doesn't register it again.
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

-- What was tried until the end of a minute, an hour or a day. `subject` is a keyed hash
-- of an address or a room. Losing these in a crash costs that count.
CREATE UNLOGGED TABLE relay_attempts (
    subject  BYTEA       NOT NULL,
    until    TIMESTAMPTZ NOT NULL,
    attempts INTEGER     NOT NULL,
    PRIMARY KEY (subject, until)
);

CREATE INDEX idx_relay_attempts_until ON relay_attempts (until);
