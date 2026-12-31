-- How many times a request's work wait was changed (DW-1308): a change
-- made from a read before the last is refused.
ALTER TABLE work_items ADD COLUMN IF NOT EXISTS work_rev BIGINT NOT NULL DEFAULT 0;
