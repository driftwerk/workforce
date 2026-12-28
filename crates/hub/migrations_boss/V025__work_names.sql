-- A piece of work's short name in plain words (DW-1231 §2.2), kept apart
-- from its title, which holds the person's own words and is never
-- overwritten. A new column, NULL on every row there: an item without one
-- is shown by its title.
ALTER TABLE work_items ADD COLUMN IF NOT EXISTS name TEXT;
