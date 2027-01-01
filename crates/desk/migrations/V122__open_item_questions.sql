-- A form's questions (crew.ask_person with questions): each with its key,
-- question, options and whether several may be picked, answered together
-- on the item's one card.
-- Additive: older rows ask none.
ALTER TABLE boss_open_items ADD COLUMN IF NOT EXISTS questions JSONB NOT NULL DEFAULT '[]';
