-- Desk's helpers (DW-1231): how many times each was started. A helper is
-- ended only as it stood when its end was decided, so an end that comes
-- after it was started again leaves the new start alone. Every row reads
-- as never started.
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS starts bigint NOT NULL DEFAULT 0;
