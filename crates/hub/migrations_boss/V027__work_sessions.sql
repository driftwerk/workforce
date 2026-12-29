-- The sessions a request waits on while the work set going for it goes on
-- (DW-1308), each with when it was set going, how its work ended and
-- whether its outcome was told.
ALTER TABLE work_items ADD COLUMN IF NOT EXISTS work_sessions JSONB NOT NULL DEFAULT '[]'::jsonb;
