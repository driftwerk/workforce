-- A session's question to its boss, looked past once: given to the person
-- after the boss left it unanswered too long, or found settled. One replica
-- claims it (`wait_claimed_at`, by one conditional update) before giving it,
-- and marks it once given; a claim its replica never marked lapses, so a
-- restart mid-give loses nothing.
ALTER TABLE inbox ADD COLUMN IF NOT EXISTS waited_at TIMESTAMPTZ;
ALTER TABLE inbox ADD COLUMN IF NOT EXISTS wait_claimed_at TIMESTAMPTZ;

-- The questions asked before this rule ran were the classic look's.
UPDATE inbox SET waited_at = now() WHERE kind = 'asked' AND waited_at IS NULL;

CREATE INDEX IF NOT EXISTS inbox_asks
    ON inbox (conversation, seq) WHERE kind = 'asked' AND waited_at IS NULL;
