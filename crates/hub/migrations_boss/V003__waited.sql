-- A session's question to its boss, looked past once: given to the person
-- after the boss left it unanswered too long, or found settled. Marked by
-- one conditional update, so only one replica ever gives it.
ALTER TABLE inbox ADD COLUMN IF NOT EXISTS waited_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS inbox_asks
    ON inbox (conversation, seq) WHERE kind = 'asked' AND waited_at IS NULL;
