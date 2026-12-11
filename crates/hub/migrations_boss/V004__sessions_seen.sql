-- The sessions known to run, stamped by whoever runs them: each replica its
-- own Desk's, the Mac each machine's from its relay takes. Any replica
-- reads them; a stamp no one renews ages out, as a session no one runs.
CREATE TABLE IF NOT EXISTS sessions_seen (
    session UUID PRIMARY KEY,
    holder  TEXT        NOT NULL,
    seen_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS sessions_seen_at ON sessions_seen (seen_at);
