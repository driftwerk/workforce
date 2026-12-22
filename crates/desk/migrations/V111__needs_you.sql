-- What waits on the person, as Needs you lists it (DW-972): an open item
-- with a `needs` kind is in the list, has a popup and a channel of its own.
-- `source` says who it is from, in words; `option_notes` what happens if
-- each option is picked, keyed by the option; `snoozed_until` hides it and
-- its popups on every computer until then; `anchor` is the row of its boss's
-- DM its card was first posted as, which its channel is the thread on.
-- Additive: nullable or defaulted columns, and one partial index.
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS needs TEXT;
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS source TEXT;
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS option_notes JSONB NOT NULL DEFAULT '{}';
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS snoozed_until TIMESTAMPTZ;
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS anchor TEXT;
CREATE INDEX IF NOT EXISTS boss_open_items_needs ON boss_open_items (needs, state)
    WHERE needs IS NOT NULL;
