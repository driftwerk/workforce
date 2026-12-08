-- When Desk handed a cleared review's merge to whoever merges it (DW-819):
-- the session whose work it is, told or resumed, a session started for the
-- merge, or the person. Until it is set, each look tries again. Reviews
-- cleared before it count as handed. Additive.
ALTER TABLE pr_reviews ADD COLUMN IF NOT EXISTS handed_at TIMESTAMPTZ;
UPDATE pr_reviews SET handed_at = cleared_at WHERE handed_at IS NULL AND cleared_at IS NOT NULL;
