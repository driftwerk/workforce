-- Where a request came from (`{kind, id, name}`), the batch it was delivered
-- in, and the Desk card that batch is asked on (`{agent, owner, channel,
-- place, message_id, opener, since}`).
ALTER TABLE pending_approvals ADD COLUMN IF NOT EXISTS source TEXT;
ALTER TABLE pending_approvals ADD COLUMN IF NOT EXISTS batch TEXT;
ALTER TABLE pending_approvals ADD COLUMN IF NOT EXISTS card TEXT;
CREATE INDEX IF NOT EXISTS pending_approvals_batch ON pending_approvals (batch, status);

-- The card each batch is asked on now: claimed first-wins, and replaced once
-- no pending request is on it. Whether its message was posted, and when its
-- posting was last tried, so a card left unposted is posted again once.
CREATE TABLE IF NOT EXISTS approval_cards (
    batch   TEXT PRIMARY KEY,
    card    TEXT NOT NULL,
    since   TIMESTAMPTZ NOT NULL,
    posted  BOOLEAN NOT NULL DEFAULT FALSE,
    tried   TIMESTAMPTZ NOT NULL
);
