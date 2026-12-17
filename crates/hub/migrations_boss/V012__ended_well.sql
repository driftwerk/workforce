-- Whether the watch a `watch_end` notice ends ended as it was waited for:
-- its row in the boss's DM is weighed by it (DW-871). Unsaid on every other
-- notice, and on those recorded before.
ALTER TABLE inbox ADD COLUMN IF NOT EXISTS ended_well BOOLEAN;
