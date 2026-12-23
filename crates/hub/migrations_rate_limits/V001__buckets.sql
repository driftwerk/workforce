-- What the sign-in and pairing limits hold against each key, shared by every
-- hub instance: one row per kind of limit and key. `key` is a keyed digest,
-- never the address, email or person it stands for. Moments are microseconds
-- since the epoch on this database's clock; a row past `expires_at` holds
-- nothing against anyone.
--
-- A new table and an index: no lock on anything that exists.

CREATE TABLE IF NOT EXISTS buckets (
    kind         TEXT NOT NULL,
    key          BYTEA NOT NULL,
    times        BIGINT[] NOT NULL DEFAULT '{}',
    strikes      BIGINT NOT NULL DEFAULT 0,
    locked_until BIGINT,
    expires_at   BIGINT NOT NULL,
    PRIMARY KEY (kind, key)
);

CREATE INDEX IF NOT EXISTS buckets_expires ON buckets (expires_at);
