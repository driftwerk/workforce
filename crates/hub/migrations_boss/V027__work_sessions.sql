-- The sessions a request waits on while the work set going for it goes on
-- (DW-1308), each with whether its work ended and its outcome was told.
ALTER TABLE work_items ADD COLUMN IF NOT EXISTS work_sessions JSONB NOT NULL DEFAULT '[]'::jsonb;
