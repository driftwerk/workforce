-- When the boss last replied to the person where they asked: an ask is
-- answered only once a reply reached them after they asked it.
ALTER TABLE work_items ADD COLUMN IF NOT EXISTS replied_at TIMESTAMPTZ;

-- The person's asks open before replies were kept close as they could then,
-- but for those whose words a turn still holds: that turn owes them a reply.
UPDATE work_items w SET replied_at = w.updated_at
WHERE w.replied_at IS NULL AND w.source LIKE 'asked:%' AND w.state NOT IN ('done', 'dropped')
AND NOT EXISTS (
    SELECT 1 FROM inbox n JOIN conversations k ON k.id = n.conversation
    WHERE (k.id = w.conversation OR k.parent = w.conversation)
    AND n.kind = 'person' AND w.source = 'asked:' || n.dedupe AND n.state <> 'done'
);
