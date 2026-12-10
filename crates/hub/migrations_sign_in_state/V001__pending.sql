-- What a sign-in keeps between sending the person to a provider and the
-- provider's callback, which may land on any hub instance: one row per kind
-- of sign-in and `state`, taken once. `sealed` is the payload sealed under a
-- key every instance derives from the vault's master key over `key_salt`'s
-- one salt, bound to its kind and state.
--
-- New tables and an index: no lock on anything that exists.

CREATE TABLE IF NOT EXISTS key_salt (
    one  BOOLEAN PRIMARY KEY DEFAULT true CHECK (one),
    salt BYTEA NOT NULL
);

CREATE TABLE IF NOT EXISTS pending (
    kind       TEXT NOT NULL,
    state      TEXT NOT NULL,
    sealed     BYTEA NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (kind, state)
);

CREATE INDEX IF NOT EXISTS pending_expires ON pending (expires_at);
