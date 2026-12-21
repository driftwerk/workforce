-- Sealed memory (DW-965): what an agent keeps sealed to one person.
--
-- `root_wraps` holds the hub's one root key, wrapped under a key each vault
-- passphrase derives (Argon2id over the row's salt and cost): a rotation
-- adds a wrap, a retirement drops one. `data_keys` holds one data key per
-- person and agent, wrapped by the root key. `items` holds each item's
-- content sealed (AES-256-GCM) under its owner's data key, bound to its
-- key, owner, id and seal; deleting a data key deletes its items.
--
-- New tables and an index: no lock on anything that exists.

CREATE TABLE IF NOT EXISTS root_wraps (
    wrap_id    UUID PRIMARY KEY,
    salt       BYTEA NOT NULL,
    m_kib      INTEGER NOT NULL,
    t_cost     INTEGER NOT NULL,
    p_cost     INTEGER NOT NULL,
    nonce      BYTEA NOT NULL,
    wrapped    BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS data_keys (
    key_id      UUID PRIMARY KEY,
    identity_id TEXT NOT NULL,
    agent_id    TEXT NOT NULL,
    nonce       BYTEA NOT NULL,
    wrapped     BYTEA NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (identity_id, agent_id)
);

CREATE TABLE IF NOT EXISTS items (
    item_id     UUID PRIMARY KEY,
    key_id      UUID NOT NULL REFERENCES data_keys (key_id) ON DELETE CASCADE,
    identity_id TEXT NOT NULL,
    agent_id    TEXT NOT NULL,
    seal        TEXT[] NOT NULL,
    nonce       BYTEA NOT NULL,
    ciphertext  BYTEA NOT NULL,
    kept_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS items_owner ON items (identity_id, agent_id, kept_at DESC);
