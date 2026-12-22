-- The item of the person's Needs you list a notification pops up (DW-972):
-- answered anywhere, every popup of it is settled. Additive: one nullable
-- column and one partial index.
ALTER TABLE notices ADD COLUMN IF NOT EXISTS item UUID;
CREATE INDEX IF NOT EXISTS notices_open_items ON notices (owner, item)
    WHERE item IS NOT NULL AND state IN ('unseen', 'seen');
