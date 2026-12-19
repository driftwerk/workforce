-- When the boss last replied to the person where they asked: an ask is
-- answered only once a reply reached them after they asked it.
ALTER TABLE work_items ADD COLUMN IF NOT EXISTS replied_at TIMESTAMPTZ;
