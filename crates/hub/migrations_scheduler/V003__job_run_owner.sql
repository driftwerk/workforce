-- Whose job it was when the run started: its output is theirs, and stays so
-- when the job passes to someone else. Null for a job nobody owns, and for a
-- run kept before this was recorded.
ALTER TABLE job_runs ADD COLUMN owner TEXT;
