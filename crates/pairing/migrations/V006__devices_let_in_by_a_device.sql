-- Pairing — which device let another in, and the invitations it gives.
--
-- A device may be let in by another of the same person's: `let_in_by` names
-- that device, whose revocation ends it, and `let_in_for` is an opaque key
-- for what it was let in as, the same each time. NULL for a device that was
-- approved itself, as every row before this column was.
--
-- An invitation is kept by the hash of a secret only the invited device
-- holds, and is into the account of `person_id`, whose device gave it. Used,
-- it keeps who used it, so a lost answer can be asked for again. One from
-- before a device was revoked (`revoked_at`) doesn't let that device in.
ALTER TABLE approved_devices
    ADD COLUMN IF NOT EXISTS let_in_by TEXT,
    ADD COLUMN IF NOT EXISTS let_in_for TEXT,
    ADD COLUMN IF NOT EXISTS revoked_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS idx_devices_let_in_by
    ON approved_devices (let_in_by) WHERE let_in_by IS NOT NULL;

CREATE TABLE IF NOT EXISTS device_invites (
    secret_hash TEXT PRIMARY KEY,
    let_in_by   TEXT NOT NULL,
    let_in_for  TEXT NOT NULL,
    person_id   TEXT NOT NULL,
    invited_at  TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    expires_at  TIMESTAMPTZ NOT NULL,
    client_id   TEXT,
    device_id   TEXT
);
