-- A reply in a talk between agents wakes the boss that asked for it
-- (DW-1020): `talk` joins the kinds, the check widened as V014 widened it.
-- NOT VALID: no row is read, and every row it held still holds.
ALTER TABLE inbox DROP CONSTRAINT IF EXISTS inbox_kind_check;
ALTER TABLE inbox ADD CONSTRAINT inbox_kind_check CHECK (kind IN ('turn_end', 'asked', 'request',
    'failed', 'delivery', 'person_elsewhere', 'watch_end', 'limit', 'person', 'handed',
    'preference', 'due', 'quiet', 'carry_on', 'roundup', 'plan', 'channel', 'talk')) NOT VALID;
