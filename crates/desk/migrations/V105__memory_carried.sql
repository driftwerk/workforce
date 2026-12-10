-- What a machine's hub has carried of its sessions' exchanges to the
-- person's own computer (DW-857): NULL, not yet; reset when an exchange
-- changes, so the change is carried too. Unused on the person's own
-- computer. Additive.
ALTER TABLE memory_exchanges ADD COLUMN IF NOT EXISTS carried_at TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS memory_exchanges_to_carry
    ON memory_exchanges (session, seq) WHERE carried_at IS NULL AND ended IS NOT NULL;
