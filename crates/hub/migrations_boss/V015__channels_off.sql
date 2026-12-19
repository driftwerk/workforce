-- A channel waits while its person has work channels off: a pause of its
-- own, apart from `config`, which readying a boss lifts. Widened as V002
-- widened it.
ALTER TABLE conversations DROP CONSTRAINT IF EXISTS conversations_paused_why_check;
ALTER TABLE conversations ADD CONSTRAINT conversations_paused_why_check CHECK (paused_why IN
    ('stop', 'global_stop', 'config', 'plan', 'limit', 'budget', 'runaway', 'failing',
     'channels'));
