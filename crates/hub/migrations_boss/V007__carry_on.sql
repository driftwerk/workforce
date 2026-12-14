-- The person's asks are carried to their end: an ask left open with nothing
-- it waits on when a turn ends comes back to the boss as a `carry_on`
-- notice at `carry_at`, at most a few times (`carries`), each once however
-- many replicas sweep.
ALTER TABLE inbox DROP CONSTRAINT IF EXISTS inbox_kind_check;
ALTER TABLE inbox ADD CONSTRAINT inbox_kind_check CHECK (kind IN ('turn_end', 'asked', 'request',
    'failed', 'delivery', 'person_elsewhere', 'watch_end', 'limit', 'person', 'handed',
    'preference', 'due', 'quiet', 'carry_on'));

ALTER TABLE work_items
    ADD COLUMN IF NOT EXISTS carries  INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS carry_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS work_items_carry ON work_items (carry_at) WHERE carry_at IS NOT NULL;
