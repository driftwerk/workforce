-- Who posts a boss's pending update (a wake-up's check-in or the update's
-- own look): the one whose claim took it, until it is let go or runs out.
ALTER TABLE boss_update_state ADD COLUMN IF NOT EXISTS pending_claim UUID;
ALTER TABLE boss_update_state ADD COLUMN IF NOT EXISTS pending_claimed_until TIMESTAMPTZ;
