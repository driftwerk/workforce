-- When Desk saw a clean review's head green on GitHub (DW-812): a
-- session merges its pull request, pinned to that head, only once it is
-- set. A verdict recorded again at that head that isn't clean clears it.
-- Additive.
ALTER TABLE pr_reviews ADD COLUMN IF NOT EXISTS cleared_at TIMESTAMPTZ;
