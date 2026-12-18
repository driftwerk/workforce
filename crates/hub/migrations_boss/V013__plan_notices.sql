-- A boss that runs as one conversation hears of its Desk plans moving on
-- as `plan` notices: the inbox's kinds widened by one as V008 widened them.
ALTER TABLE inbox DROP CONSTRAINT IF EXISTS inbox_kind_check;
ALTER TABLE inbox ADD CONSTRAINT inbox_kind_check CHECK (kind IN ('turn_end', 'asked', 'request',
    'failed', 'delivery', 'person_elsewhere', 'watch_end', 'limit', 'person', 'handed',
    'preference', 'due', 'quiet', 'carry_on', 'roundup', 'plan'));
