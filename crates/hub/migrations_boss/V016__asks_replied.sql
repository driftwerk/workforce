-- When the boss last replied to the person where they asked: an ask is
-- answered only once a reply reached them after they asked it.
ALTER TABLE work_items ADD COLUMN IF NOT EXISTS replied_at TIMESTAMPTZ;

-- The person's asks open before replies were kept close as they could then.
UPDATE work_items SET replied_at = updated_at
WHERE replied_at IS NULL AND source LIKE 'asked:%' AND state NOT IN ('done', 'dropped');
