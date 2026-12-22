-- The batch of routed approvals an approval delivery's card asks, as its
-- Desk delivery marks it ({id, since, card}).
ALTER TABLE room_messages ADD COLUMN IF NOT EXISTS batch JSONB;
