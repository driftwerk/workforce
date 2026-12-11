-- A conversation whose turns keep failing waits before its next one, on
-- every replica: a pause of its own, lifted when its time comes.
ALTER TABLE conversations DROP CONSTRAINT IF EXISTS conversations_paused_why_check;
ALTER TABLE conversations ADD CONSTRAINT conversations_paused_why_check CHECK (paused_why IN
    ('stop', 'global_stop', 'config', 'plan', 'limit', 'budget', 'runaway', 'failing'));
