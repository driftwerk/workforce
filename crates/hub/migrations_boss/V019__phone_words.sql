-- The phone a notice's words came from (DW-1074): the turn given them is
-- held to what that phone may do. Additive: none is anything else.
ALTER TABLE inbox ADD COLUMN IF NOT EXISTS phone UUID;
CREATE INDEX IF NOT EXISTS inbox_phone ON inbox (conversation) WHERE phone IS NOT NULL;
