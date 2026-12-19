-- A request of an agent that acts on its own: reminded until it is answered,
-- each notice counted here so only one replica sends it, and declined, said,
-- when it lapses; or, declined, offered again (`redo`) to be done now.
CREATE TABLE IF NOT EXISTS pending_approval_reminders (
    request_id  UUID PRIMARY KEY REFERENCES pending_approvals (request_id) ON DELETE CASCADE,
    redo        BOOLEAN NOT NULL DEFAULT FALSE,
    reminded    INTEGER NOT NULL DEFAULT 0
);
